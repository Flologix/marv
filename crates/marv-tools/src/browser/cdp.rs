//! A Chrome DevTools Protocol connection (#320): commands with ids answered by the browser, and the events the tool
//! keeps (console messages, page errors, network requests) until a `console` or `network` call reads them.
//!
//! One WebSocket to the browser's endpoint, with page commands sent on the page's session (`Target.attachToTarget`
//! with `flatten: true`): one connection, no per-target WebSocket to find through the `/json` HTTP list.
//!
//! - Every command has a time limit ([`CALL_TIMEOUT`]): a hung browser fails the call, never the turn.
//! - The kept events are capped ([`MAX_EVENTS`] each, oldest dropped and counted), so a page logging in a loop can't
//!   grow Marv's memory.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::ws;

pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Console entries and network requests kept, each.
pub const MAX_EVENTS: usize = 500;
/// The longest console text kept per entry.
const MAX_ENTRY_CHARS: usize = 2_000;

/// A console message or an uncaught page error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleEntry {
    /// `error`, `warning`, `info`, `log`, `debug`.
    pub level: String,
    pub text: String,
    /// `url:line` when the browser said where.
    pub at: Option<String>,
}

/// A request the page made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkEntry {
    pub method: String,
    pub url: String,
    pub status: Option<u16>,
    /// Why it failed without a response (`net::ERR_CONNECTION_REFUSED`).
    pub failed: Option<String>,
}

impl NetworkEntry {
    pub fn is_failure(&self) -> bool {
        self.failed.is_some() || self.status.is_some_and(|s| s >= 400)
    }
}

/// What the page did since the last read.
#[derive(Debug, Default)]
pub struct Events {
    pub console: VecDeque<ConsoleEntry>,
    pub console_dropped: usize,
    pub network: VecDeque<NetworkEntry>,
    pub network_dropped: usize,
    /// Requests seen but not finished, by request id: where their response or failure goes.
    open: HashMap<String, usize>,
    /// The index the next network entry gets, counting dropped ones (so `open` stays right after a drop).
    network_base: usize,
}

fn cut(text: &str) -> String {
    if text.chars().count() <= MAX_ENTRY_CHARS {
        return text.to_string();
    }
    let mut out: String = text.chars().take(MAX_ENTRY_CHARS).collect();
    out.push('…');
    out
}

impl Events {
    fn push_console(&mut self, entry: ConsoleEntry) {
        if self.console.len() == MAX_EVENTS {
            self.console.pop_front();
            self.console_dropped += 1;
        }
        self.console.push_back(entry);
    }

    fn network_mut(&mut self, request: &str) -> Option<&mut NetworkEntry> {
        let index = *self.open.get(request)?;
        index.checked_sub(self.network_base).and_then(|i| self.network.get_mut(i))
    }

    /// Applies one event; anything the tool doesn't keep is ignored.
    pub fn apply(&mut self, method: &str, params: &Value) {
        let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
        match method {
            "Runtime.consoleAPICalled" => {
                let level = match params["type"].as_str().unwrap_or("log") {
                    "error" | "assert" => "error",
                    "warning" => "warning",
                    "info" => "info",
                    "debug" => "debug",
                    _ => "log",
                };
                let text = params["args"]
                    .as_array()
                    .map(|args| args.iter().map(remote_text).collect::<Vec<_>>().join(" "))
                    .unwrap_or_default();
                let frame = &params["stackTrace"]["callFrames"][0];
                let at = frame["url"]
                    .as_str()
                    .filter(|u| !u.is_empty())
                    .map(|u| format!("{u}:{}", frame["lineNumber"].as_u64().unwrap_or(0) + 1));
                self.push_console(ConsoleEntry { level: level.into(), text: cut(&text), at });
            }
            "Runtime.exceptionThrown" => {
                let details = &params["exceptionDetails"];
                let text = details["exception"]["description"].as_str().map(String::from).unwrap_or_else(|| s(&details["text"]));
                let at = details["url"]
                    .as_str()
                    .filter(|u| !u.is_empty())
                    .map(|u| format!("{u}:{}", details["lineNumber"].as_u64().unwrap_or(0) + 1));
                self.push_console(ConsoleEntry { level: "error".into(), text: cut(&format!("Uncaught {text}")), at });
            }
            "Log.entryAdded" => {
                let entry = &params["entry"];
                let level = match entry["level"].as_str().unwrap_or("info") {
                    "error" => "error",
                    "warning" => "warning",
                    "verbose" => "debug",
                    _ => "info",
                };
                let at = entry["url"].as_str().filter(|u| !u.is_empty()).map(String::from);
                self.push_console(ConsoleEntry { level: level.into(), text: cut(&s(&entry["text"])), at });
            }
            "Network.requestWillBeSent" => {
                let request = &params["request"];
                let url = s(&request["url"]);
                // data: URLs are the page's own bytes, not requests.
                if url.starts_with("data:") {
                    return;
                }
                if self.network.len() == MAX_EVENTS {
                    self.network.pop_front();
                    self.network_dropped += 1;
                    self.network_base += 1;
                }
                let index = self.network_base + self.network.len();
                self.network.push_back(NetworkEntry {
                    method: s(&request["method"]),
                    url: cut(&url),
                    status: None,
                    failed: None,
                });
                self.open.insert(s(&params["requestId"]), index);
                if self.open.len() > MAX_EVENTS * 2 {
                    let floor = self.network_base;
                    self.open.retain(|_, i| *i >= floor);
                }
            }
            "Network.responseReceived" => {
                let status = params["response"]["status"].as_u64().and_then(|v| u16::try_from(v).ok());
                if let Some(entry) = self.network_mut(&s(&params["requestId"])) {
                    entry.status = status;
                }
            }
            "Network.loadingFailed" => {
                let id = s(&params["requestId"]);
                let error = s(&params["errorText"]);
                if let Some(entry) = self.network_mut(&id) {
                    entry.failed = Some(if error.is_empty() { "failed".into() } else { error });
                }
                self.open.remove(&id);
            }
            "Network.loadingFinished" => {
                self.open.remove(&s(&params["requestId"]));
            }
            _ => {}
        }
    }

    /// Takes the console entries (and how many were dropped), leaving none.
    pub fn take_console(&mut self) -> (Vec<ConsoleEntry>, usize) {
        (self.console.drain(..).collect(), std::mem::take(&mut self.console_dropped))
    }

    /// Takes the network entries (and how many were dropped), leaving none. Requests still open keep being matched
    /// to nothing: their response arrives after they were read.
    pub fn take_network(&mut self) -> (Vec<NetworkEntry>, usize) {
        let taken: Vec<NetworkEntry> = self.network.drain(..).collect();
        self.network_base += taken.len();
        (taken, std::mem::take(&mut self.network_dropped))
    }
}

/// A console argument as text: its value for primitives, its description for objects.
fn remote_text(arg: &Value) -> String {
    match &arg["value"] {
        Value::String(s) => s.clone(),
        Value::Null => arg["description"].as_str().or(arg["unserializableValue"].as_str()).unwrap_or("undefined").to_string(),
        other => other.to_string(),
    }
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// An open CDP connection. Dropping it closes the connection (its tasks end).
pub struct Cdp {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next: AtomicU64,
    pub events: Arc<Mutex<Events>>,
    closed: CancellationToken,
    /// The page's session id, once attached: page commands go on it.
    session: Mutex<Option<String>>,
}

impl Drop for Cdp {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Cdp {
    /// Opens the WebSocket at `path` on `stream` and starts reading. `host` goes in the `Host` header.
    pub async fn connect<S>(mut stream: S, host: &str, path: &str) -> Result<Self, String>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        tokio::time::timeout(CALL_TIMEOUT, ws::handshake(&mut stream, host, path))
            .await
            .map_err(|_| "the browser didn't answer the connection".to_string())?
            .map_err(|e| e.to_string())?;
        let (mut read, mut write) = tokio::io::split(stream);
        let (out, mut outgoing) = mpsc::unbounded_channel::<String>();
        let (pong_tx, mut pongs) = mpsc::unbounded_channel::<Vec<u8>>();
        let pending: Pending = Arc::default();
        let events: Arc<Mutex<Events>> = Arc::default();
        let closed = CancellationToken::new();
        // The writer: commands and pongs, in order.
        let stop = closed.clone();
        tokio::spawn(async move {
            loop {
                let sent = tokio::select! {
                    () = stop.cancelled() => return,
                    text = outgoing.recv() => match text {
                        Some(text) => ws::write_frame(&mut write, ws::OP_TEXT, text.as_bytes()).await,
                        None => return,
                    },
                    ping = pongs.recv() => match ping {
                        Some(payload) => ws::write_frame(&mut write, ws::OP_PONG, &payload).await,
                        None => return,
                    },
                };
                if sent.is_err() {
                    stop.cancel();
                    return;
                }
            }
        });
        // The reader: answers to their callers, events into `events`. When it ends, every waiting call fails.
        let (answers, kept, stop) = (pending.clone(), events.clone(), closed.clone());
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    () = stop.cancelled() => break,
                    m = ws::read_message(&mut read) => m,
                };
                match message {
                    Ok(ws::Incoming::Text(text)) => {
                        let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                        if let Some(id) = value["id"].as_u64() {
                            if let Some(tx) = lock(&answers).remove(&id) {
                                let result = match value.get("error") {
                                    Some(err) => {
                                        Err(err["message"].as_str().unwrap_or("the browser refused the command").to_string())
                                    }
                                    None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
                                };
                                let _ = tx.send(result);
                            }
                        } else if let Some(method) = value["method"].as_str() {
                            lock(&kept).apply(method, &value["params"]);
                        }
                    }
                    Ok(ws::Incoming::Ping(payload)) => {
                        let _ = pong_tx.send(payload);
                    }
                    Ok(ws::Incoming::Closed) | Err(_) => break,
                }
            }
            stop.cancel();
            for (_, tx) in lock(&answers).drain() {
                let _ = tx.send(Err("the browser closed the connection".into()));
            }
        });
        Ok(Self { out, pending, next: AtomicU64::new(1), events, closed, session: Mutex::new(None) })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
    }

    /// Page commands go on this session from now on.
    pub fn set_session(&self, id: String) {
        *lock(&self.session) = Some(id);
    }

    /// A browser-level command (no session).
    pub async fn browser_call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.send(method, params, None).await
    }

    /// A command to the page (its session, once attached).
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let session = lock(&self.session).clone();
        self.send(method, params, session).await
    }

    async fn send(&self, method: &str, params: Value, session: Option<String>) -> Result<Value, String> {
        if self.is_closed() {
            return Err("the browser closed the connection".into());
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut message = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        if self.out.send(message.to_string()).is_err() {
            lock(&self.pending).remove(&id);
            return Err("the browser closed the connection".into());
        }
        match tokio::time::timeout(CALL_TIMEOUT, rx).await {
            Ok(Ok(result)) => result.map_err(|e| format!("{method}: {e}")),
            Ok(Err(_)) => Err("the browser closed the connection".into()),
            Err(_) => {
                lock(&self.pending).remove(&id);
                Err(format!("the browser didn't answer {method} within {} s", CALL_TIMEOUT.as_secs()))
            }
        }
    }
}

#[cfg(test)]
pub mod fake {
    //! A fake browser for the tests: a WebSocket server that answers each command from a table and can push events.

    use super::*;
    use tokio::io::AsyncWriteExt;

    /// Answers a command (`method`, `params`) with a result, or `None` for "unknown method".
    pub type Answer = Arc<dyn Fn(&str, &Value) -> Option<Value> + Send + Sync>;

    /// The commands the fake got, in order, as (method, params, sessionId).
    pub type Log = Arc<Mutex<Vec<(String, Value, Option<String>)>>>;

    /// Serves one connection on `stream`: answers commands with `answer`; `events` are sent (as CDP events) after the
    /// first command that names them in `after` arrives.
    pub async fn serve<S>(mut stream: S, answer: Answer, log: Log, events: Vec<(String, String, Value)>)
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        if ws::server::accept(&mut stream).await.is_err() {
            return;
        }
        loop {
            let Ok(ws::Incoming::Text(text)) = ws::read_message(&mut stream).await else { return };
            let value: Value = serde_json::from_str(&text).unwrap();
            let method = value["method"].as_str().unwrap().to_string();
            let session = value["sessionId"].as_str().map(String::from);
            lock(&log).push((method.clone(), value["params"].clone(), session));
            for (after, name, params) in &events {
                if *after == method {
                    let event = json!({"method": name, "params": params}).to_string();
                    let _ = ws::server::send_text(&mut stream, &event, 1 << 16).await;
                }
            }
            let reply = match answer(&method, &value["params"]) {
                Some(result) => json!({"id": value["id"], "result": result}),
                None => json!({"id": value["id"], "error": {"code": -32601, "message": format!("'{method}' wasn't found")}}),
            };
            let _ = ws::server::send_text(&mut stream, &reply.to_string(), 1 << 16).await;
            let _ = stream.flush().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn commands_are_answered_by_id_and_page_commands_carry_the_session() {
        let (client, server) = tokio::io::duplex(1 << 20);
        let log: fake::Log = Arc::default();
        let answer: fake::Answer = Arc::new(|method, params| match method {
            "Target.createTarget" => Some(json!({"targetId": "T1"})),
            "Runtime.evaluate" => {
                Some(json!({"result": {"type": "number", "value": params["expression"].as_str().unwrap().len()}}))
            }
            _ => None,
        });
        tokio::spawn(fake::serve(server, answer, log.clone(), vec![]));
        let cdp = Cdp::connect(client, "127.0.0.1:1", "/devtools/browser/x").await.unwrap();
        assert_eq!(cdp.browser_call("Target.createTarget", json!({})).await.unwrap()["targetId"], "T1");
        cdp.set_session("S1".into());
        let value = cdp.call("Runtime.evaluate", json!({"expression": "1+1"})).await.unwrap();
        assert_eq!(value["result"]["value"], 3);
        let err = cdp.call("Nope.method", json!({})).await.unwrap_err();
        assert!(err.contains("Nope.method") && err.contains("wasn't found"), "{err}");
        let log = lock(&log).clone();
        assert_eq!(log[0].2, None);
        assert_eq!(log[1].2.as_deref(), Some("S1"));
    }

    #[tokio::test]
    async fn a_closed_browser_fails_waiting_and_later_calls() {
        let (client, mut server) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            ws::server::accept(&mut server).await.unwrap();
            let _ = ws::read_message(&mut server).await;
            drop(server);
        });
        let cdp = Cdp::connect(client, "h", "/").await.unwrap();
        let err = cdp.browser_call("Browser.getVersion", json!({})).await.unwrap_err();
        assert!(err.contains("closed"), "{err}");
        assert!(cdp.browser_call("Browser.getVersion", json!({})).await.is_err());
    }

    #[test]
    fn console_and_network_events_are_kept_capped_and_taken_once() {
        let mut events = Events::default();
        events.apply(
            "Runtime.consoleAPICalled",
            &json!({"type": "error", "args": [{"type": "string", "value": "boom"}, {"type": "number", "value": 2}],
                    "stackTrace": {"callFrames": [{"url": "http://localhost:5173/app.js", "lineNumber": 9}]}}),
        );
        events.apply(
            "Runtime.exceptionThrown",
            &json!({"exceptionDetails": {"text": "Uncaught", "exception": {"description": "TypeError: x is undefined"}}}),
        );
        events.apply(
            "Network.requestWillBeSent",
            &json!({"requestId": "1", "request": {"method": "GET", "url": "http://localhost:5173/api"}}),
        );
        events.apply(
            "Network.requestWillBeSent",
            &json!({"requestId": "2", "request": {"method": "POST", "url": "http://localhost:5173/save"}}),
        );
        events.apply(
            "Network.requestWillBeSent",
            &json!({"requestId": "3", "request": {"method": "GET", "url": "data:image/png;base64,x"}}),
        );
        events.apply("Network.responseReceived", &json!({"requestId": "1", "response": {"status": 404}}));
        events.apply("Network.loadingFailed", &json!({"requestId": "2", "errorText": "net::ERR_CONNECTION_REFUSED"}));
        let (console, dropped) = events.take_console();
        assert_eq!(dropped, 0);
        assert_eq!(
            console[0],
            ConsoleEntry { level: "error".into(), text: "boom 2".into(), at: Some("http://localhost:5173/app.js:10".into()) }
        );
        assert_eq!(console[1].text, "Uncaught TypeError: x is undefined");
        let (network, _) = events.take_network();
        assert_eq!(network.len(), 2, "data: URLs aren't requests");
        assert_eq!(network[0].status, Some(404));
        assert!(network[0].is_failure() && network[1].is_failure());
        assert_eq!(network[1].failed.as_deref(), Some("net::ERR_CONNECTION_REFUSED"));
        assert!(events.take_console().0.is_empty() && events.take_network().0.is_empty());
        // A response after its request was read goes nowhere (and breaks nothing).
        events.apply("Network.responseReceived", &json!({"requestId": "1", "response": {"status": 200}}));
        for i in 0..MAX_EVENTS + 3 {
            events.apply("Runtime.consoleAPICalled", &json!({"type": "log", "args": [{"value": format!("line {i}")}]}));
        }
        let (console, dropped) = events.take_console();
        assert_eq!((console.len(), dropped), (MAX_EVENTS, 3));
        assert_eq!(console[0].text, "line 3");
        for i in 0..MAX_EVENTS + 2 {
            events.apply(
                "Network.requestWillBeSent",
                &json!({"requestId": format!("r{i}"), "request": {"method": "GET", "url": format!("http://x/{i}")}}),
            );
        }
        events.apply(
            "Network.responseReceived",
            &json!({"requestId": format!("r{}", MAX_EVENTS + 1), "response": {"status": 500}}),
        );
        let (network, dropped) = events.take_network();
        assert_eq!((network.len(), dropped), (MAX_EVENTS, 2));
        assert_eq!(network.last().unwrap().status, Some(500), "the index survives dropping the oldest");
    }
}
