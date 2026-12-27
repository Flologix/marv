//! `marv serve` (#315) end to end, against the oracle's fake provider on an ephemeral port (the door's guards are in
//! `tests/guards/tests/serve.rs`): a session driven over HTTP. A question and an approval arrive as events and are
//! answered over the API, a turn ends in stream-json's `result`, an interrupt refuses what waits, closing the session
//! ends its stream, and it can be resumed.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use marv_oracle::script::Reply;
use marv_oracle::server::FakeServer;
use serde_json::{Value, json};

struct Dirs(PathBuf);

impl Dirs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("marv-serve-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["proj", "home", "config", "run"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        Self(dir.canonicalize().unwrap())
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The server process, killed when dropped.
struct Served {
    child: Child,
    port: u16,
    token: String,
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(dirs: &Dirs, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_marv"));
    cmd.arg("serve")
        .args(args)
        .current_dir(dirs.path().join("proj"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dirs.path().join("home"))
        .env("MARV_CONFIG_DIR", dirs.path().join("config"))
        .env("XDG_RUNTIME_DIR", dirs.path().join("run"))
        .env("MARV_GITHUB", "off")
        .stdin(Stdio::null());
    cmd
}

fn start(dirs: &Dirs) -> Served {
    let mut child = command(dirs, &["--port", "0"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let listening: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
    let port = listening["port"].as_u64().unwrap() as u16;
    let token_file = PathBuf::from(listening["token_file"].as_str().unwrap());
    assert_eq!(token_file, dirs.path().join("config/serve-token"), "the token lives in MARV_CONFIG_DIR");
    let token = std::fs::read_to_string(token_file).unwrap().trim().to_string();
    Served { child, port, token }
}

/// One raw HTTP/1.1 request; headers as given (so a test controls Host, Origin and the token). Returns status and body.
fn raw(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&Value>) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let mut head = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    stream.write_all(format!("{head}\r\n{body}").as_bytes()).unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).unwrap();
    let status = out.split_whitespace().nth(1).unwrap().parse().unwrap();
    let (_, rest) = out.split_once("\r\n\r\n").unwrap();
    (status, serde_json::from_str(rest).unwrap_or(Value::Null))
}

impl Served {
    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
    fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let auth = format!("Bearer {}", self.token);
        raw(self.port, method, path, &[("Host", &self.host()), ("Authorization", &auth)], body.as_ref())
    }
    /// The session's event stream, read line by line on a thread; events arrive on the channel.
    fn events(&self, id: &str) -> std::sync::mpsc::Receiver<Value> {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        let head = format!(
            "GET /sessions/{id}/events HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\r\n",
            self.host(),
            self.token
        );
        stream.write_all(head.as_bytes()).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                // Chunked framing lines and comments are skipped; each `data:` line is one event.
                if let Some(data) = line.strip_prefix("data: ")
                    && let Ok(event) = serde_json::from_str::<Value>(data)
                    && tx.send(event).is_err()
                {
                    break;
                }
            }
        });
        rx
    }
}

fn wait_for(rx: &std::sync::mpsc::Receiver<Value>, kind: &str) -> Value {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let left = until.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(event) if event["type"] == kind => return event,
            Ok(_) => {}
            Err(e) => panic!("no {kind} event: {e}"),
        }
    }
}

fn reply(value: Value) -> Reply {
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_session_is_driven_over_http_with_questions_and_approvals_answered_by_the_client() {
    let dirs = Dirs::new("flow");
    let replies = vec![
        reply(json!({"tool_calls": [{"id": "c1", "name": "ask_user", "arguments": {"questions": [
            {"question": "Which database?", "header": "Database", "options": [
                {"label": "Postgres", "description": "a server"}, {"label": "SQLite", "description": "a file"}]}]}}]})),
        reply(json!({"tool_calls": [{"id": "c2", "name": "web_fetch", "arguments": {"url": "https://example.com/"}}]})),
        reply(json!({"text": "Done."})),
        // The second turn: a fetch that's interrupted while it waits.
        reply(json!({"tool_calls": [{"id": "c3", "name": "web_fetch", "arguments": {"url": "https://example.com/two"}}]})),
    ];
    let fake = FakeServer::start(replies, Vec::new()).unwrap();
    let settings = Value::Object(marv_oracle::runner::default_config(&fake.base_url()));
    std::fs::write(dirs.path().join("config/config.json"), settings.to_string()).unwrap();
    let served = start(&dirs);

    let (status, created) = served.call("POST", "/sessions", Some(json!({})));
    assert_eq!(status, 201, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["cwd"], json!(dirs.path().join("proj")));
    let events = served.events(&id);

    let (status, _) = served.call("POST", &format!("/sessions/{id}/messages"), Some(json!({"text": "set up storage"})));
    assert_eq!(status, 202);
    assert_eq!(wait_for(&events, "user")["text"], "set up storage");

    let question = wait_for(&events, "question");
    assert_eq!(question["questions"][0]["question"], "Which database?");
    let qid = question["id"].as_str().unwrap();
    let (_, pending) = served.call("GET", &format!("/sessions/{id}/pending"), None);
    assert_eq!(pending["questions"][0]["id"], qid, "listed while it waits");
    let (status, _) = served.call("POST", &format!("/sessions/{id}/messages"), Some(json!({"text": "again"})));
    assert_eq!(status, 409, "one turn at a time");
    let (status, _) = served.call("POST", &format!("/sessions/{id}/questions/{qid}"), Some(json!({"answers": [["SQLite"]]})));
    assert_eq!(status, 200);

    let approval = wait_for(&events, "approval_request");
    assert_eq!(approval["tool"], "web_fetch");
    let aid = approval["id"].as_str().unwrap();
    let path = format!("/sessions/{id}/approvals/{aid}");
    let (status, _) = served.call("POST", &path, Some(json!({"decision": "no", "reason": "use the docs folder"})));
    assert_eq!(status, 200);
    let (status, _) = served.call("POST", &path, Some(json!({"decision": "yes"})));
    assert_eq!(status, 404, "answered once");
    assert_eq!(wait_for(&events, "approval_resolved")["decision"], "no");

    let result = wait_for(&events, "result");
    assert_eq!(result["reply"], "Done.", "{result}");
    assert!(result["reason"] == "end" || result["reason"] == "stop", "{result}");
    let bodies: Vec<String> = fake.requests().into_iter().filter(|r| r.method == "POST").map(|r| r.body).collect();
    assert!(bodies[1].contains("SQLite"), "the model got the answer");
    assert!(bodies[2].contains("use the docs folder"), "the model got the reason");

    // An interrupt answers what waits, and the turn ends.
    let (status, _) = served.call("POST", &format!("/sessions/{id}/messages"), Some(json!({"text": "fetch more"})));
    assert_eq!(status, 202);
    wait_for(&events, "approval_request");
    let (status, _) = served.call("POST", &format!("/sessions/{id}/interrupt"), None);
    assert_eq!(status, 200);
    assert_eq!(wait_for(&events, "approval_resolved")["decision"], "interrupted");
    let result = wait_for(&events, "result");
    assert!(result["reason"] != "end" && result["reason"] != "stop", "{result}");

    let (_, listed) = served.call("GET", "/sessions", None);
    assert_eq!(listed["sessions"][0]["id"], id.as_str());
    let (status, _) = served.call("DELETE", &format!("/sessions/{id}"), None);
    assert_eq!(status, 200);
    wait_for(&events, "closed");
    let (_, listed) = served.call("GET", "/sessions", None);
    assert_eq!(listed["sessions"], json!([]));
    // Saved, so it can be resumed.
    let (_, saved) = served.call("GET", "/sessions/saved", None);
    assert!(saved["sessions"].as_array().unwrap().iter().any(|s| s["id"] == id.as_str()), "{saved}");
    let (status, resumed) = served.call("POST", "/sessions", Some(json!({"resume": id})));
    assert_eq!(status, 201, "{resumed}");
    assert_eq!(resumed["id"], id.as_str());
}

/// The fake provider's settings in `dirs`' config, with `more` on top.
fn configure(dirs: &Dirs, fake: &FakeServer, more: Value) {
    let mut settings = marv_oracle::runner::default_config(&fake.base_url());
    settings.extend(more.as_object().cloned().unwrap_or_default());
    std::fs::write(dirs.path().join("config/config.json"), Value::Object(settings).to_string()).unwrap();
}

impl Served {
    fn create(&self, body: Value) -> String {
        let (status, created) = self.call("POST", "/sessions", Some(body));
        assert_eq!(status, 201, "{created}");
        created["id"].as_str().unwrap().to_string()
    }
    fn post(&self, id: &str, what: &str, body: Value) -> (u16, Value) {
        self.call("POST", &format!("/sessions/{id}/{what}"), Some(body))
    }
}

/// The main agent starts a background subagent, then both ask for a fetch (whichever request comes first). Returns the
/// session, its events and the subagent's approval, both requests waiting.
fn with_a_background_subagent_asking(dirs: &Dirs) -> (FakeServer, Served, String, std::sync::mpsc::Receiver<Value>, Value) {
    let fetch =
        |id: &str| reply(json!({"tool_calls": [{"id": id, "name": "web_fetch", "arguments": {"url": "https://example.com/"}}]}));
    let agent =
        json!({"type": "general-purpose", "description": "read the page", "prompt": "read it", "run_in_background": true});
    let start_agent = reply(json!({"tool_calls": [{"id": "c1", "name": "agent", "arguments": agent}]}));
    let fake = FakeServer::start(vec![start_agent, fetch("c2"), fetch("c3")], Vec::new()).unwrap();
    configure(dirs, &fake, json!({}));
    let served = start(dirs);
    let id = served.create(json!({}));
    let events = served.events(&id);
    assert_eq!(served.post(&id, "messages", json!({"text": "read the page"})).0, 202);
    let asked = [wait_for(&events, "approval_request"), wait_for(&events, "approval_request")];
    let subagents = asked.iter().find(|a| a["agent"].is_string()).unwrap_or_else(|| panic!("{asked:?}")).clone();
    assert!(asked.iter().any(|a| a["agent"].is_null()), "{asked:?}");
    (fake, served, id, events, subagents)
}

/// #362: an interrupt is the turn's. The subagent isn't part of it, so its question isn't answered "no" for the person.
#[test]
fn an_interrupt_leaves_a_background_subagents_question_waiting() {
    let dirs = Dirs::new("background");
    let (_fake, served, id, events, asked) = with_a_background_subagent_asking(&dirs);
    assert_eq!(served.post(&id, "interrupt", json!({})).0, 200);
    let resolved = wait_for(&events, "approval_resolved");
    assert_eq!(resolved["decision"], "interrupted");
    assert_ne!(resolved["id"], asked["id"]);
    wait_for(&events, "result");
    let (_, pending) = served.call("GET", &format!("/sessions/{id}/pending"), None);
    assert_eq!(pending["approvals"], json!([asked]), "still there to answer");
    let (status, _) = served.post(&id, &format!("approvals/{}", asked["id"].as_str().unwrap()), json!({"decision": "no"}));
    assert_eq!(status, 200);

    // It ends between turns, with no message sent: the clients are told, and see it no longer runs.
    let notice = wait_for(&events, "notice");
    assert!(
        notice["text"].as_str().unwrap().contains("agent-1") && notice["text"].as_str().unwrap().contains("finished"),
        "{notice}"
    );
    let (_, info) = served.call("GET", &format!("/sessions/{id}"), None);
    assert_eq!((&info["busy"], &info["subagents"][0]["running"]), (&json!(false), &json!(false)), "{info}");
}

/// A client sees the background subagents as they work, and can stop one (`/agents stop`).
#[test]
fn a_client_sees_and_stops_a_background_subagent() {
    let dirs = Dirs::new("stop");
    let (_fake, served, id, events, _) = with_a_background_subagent_asking(&dirs);
    let (_, info) = served.call("GET", &format!("/sessions/{id}"), None);
    let shown = &info["subagents"][0];
    assert_eq!(
        (&shown["id"], &shown["running"], &shown["background"]),
        (&json!("agent-1"), &json!(true), &json!(true)),
        "{info}"
    );
    assert_eq!(shown["label"], "general-purpose · read the page");
    assert_eq!(served.post(&id, "subagents/agent-9/stop", json!({})).0, 404);
    assert_eq!(served.post(&id, "subagents/agent-1/stop", json!({})).0, 200);
    while wait_for(&events, "subagents")["subagents"][0]["running"] == json!(true) {}
    assert_eq!(served.post(&id, "subagents/agent-1/stop", json!({})).0, 404, "it's over");
}
