//! `marv serve` (#315): a long-lived session server, so a web chat, a mobile app and Marv OS share one backend instead
//! of each wrapping `marv -p --output stream-json`. marv-rs only. The API is in `docs/SERVE.md`.
//!
//! - HTTP/1.1 (hyper's server half; hyper is already built for reqwest). JSON in, JSON out.
//! - Streaming is Server-Sent Events, not WebSockets: the stream only goes one way (everything a client says is a
//!   plain POST), SSE is plain HTTP that curl, `fetch()` and every mobile HTTP stack read, reconnects with
//!   `Last-Event-ID`, and needs no extra crate or upgrade handshake.
//! - The events are stream-json's lines (`headless::Collector::event`), plus `user`, `approval_request`/`_resolved`,
//!   `question`/`_resolved`, `warning` and `closed` (`live`). A turn ends with stream-json's `result` line.
//! - Who may call it is `guard`'s: loopback unless `--allow-remote`, a bearer token from a 0600 file on every request,
//!   `Host` and `Origin` checked.
//! - Sessions are built like `marv -p`'s (the user's config, user + project sources, saved so they can be resumed),
//!   but with a person at the other end: what the TUI would ask goes to the clients (`live::ServeApprover`,
//!   `live::ServeAsker`), the web tools are offered, and there's no unattended-run note in the system prompt.
//! - SIGTERM, SIGHUP or Ctrl-C stops the turns and closes every session (each saved), then exits.

mod guard;
mod live;

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use http_body_util::{BodyExt, Full, Limited, StreamBody, combinators::BoxBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::{Method, Request, Response, StatusCode, header};
use marv_core::printable;
use marv_session::MarvSession;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::headless::Collector;
use live::{AnswerError, Live, Logged};

type Body = BoxBody<Bytes, Infallible>;

/// The default port.
pub const DEFAULT_PORT: u16 = 4096;
/// The largest request body read.
const MAX_BODY: usize = 1024 * 1024;
/// Connections served at once.
const MAX_CONNECTIONS: usize = 64;
/// How long a client has to send its request head.
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// A comment line on an idle event stream this often, so a dead connection is noticed (and proxies keep it open).
const PING: Duration = Duration::from_secs(15);

/// `marv serve`'s flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeOptions {
    pub host: String,
    pub port: u16,
    pub allow_remote: bool,
    pub allow_origins: Vec<String>,
    pub approval_timeout: Option<u64>,
}

struct Server {
    token: String,
    port: u16,
    remote: bool,
    origins: Vec<String>,
    timeout: Option<Duration>,
    /// Where a session starts when the request names no folder: where `marv serve` was started.
    default_cwd: PathBuf,
    sessions: Mutex<BTreeMap<String, Arc<Served>>>,
    /// One session built at a time, so two resumes of one saved session can't both go live.
    creating: tokio::sync::Mutex<()>,
    /// Sessions a client closed that haven't finished it yet (a slow sessionEnd hook): the server's exit waits for them.
    closing: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

/// How long a request waits for a session to close.
const CLOSE_WAIT: Duration = Duration::from_secs(2);

struct Served {
    session: MarvSession,
    live: Arc<Live>,
    cwd: PathBuf,
}

impl Server {
    fn get(&self, id: &str) -> Option<Arc<Served>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned()
    }
}

/// Runs the server until a signal. Returns the exit code.
pub async fn run(options: ServeOptions, quit: crate::signals::Quit) -> i32 {
    if let Some(why) = guard::bind_refusal(&options.host, options.allow_remote) {
        eprintln!("{why}");
        return 1;
    }
    let ip = match guard::bind_ip(&options.host) {
        Ok(ip) => ip,
        Err(e) => {
            eprintln!("marv: {}", printable(&e));
            return 1;
        }
    };
    let env: marv_session::config::Env = std::env::vars().collect();
    let config_dir = marv_session::config::default_config_dir(&env, &marv_session::paths::home_dir());
    let token = match guard::load_or_create_token(&config_dir).await {
        Ok(token) => token,
        Err(e) => {
            eprintln!("marv: couldn't write {}: {e}", guard::token_path(&config_dir).display());
            return 1;
        }
    };
    let listener = match tokio::net::TcpListener::bind((ip, options.port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("marv: couldn't listen on {ip}:{}: {e}", options.port);
            return 1;
        }
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(options.port);
    let default_cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("marv: {e}");
            return 1;
        }
    };
    let url = format!("http://{}:{port}", if ip.is_ipv6() { format!("[{ip}]") } else { ip.to_string() });
    let token_file = guard::token_path(&config_dir);
    // One JSON line on stdout for whoever started it (`--port 0` picks a free port), the rest for a person on stderr.
    println!("{}", json!({"type": "listening", "url": url, "port": port, "token_file": token_file}));
    eprintln!("marv serve: listening on {url}. Send the token in {} as \"Authorization: Bearer <token>\".", token_file.display());
    if options.allow_remote && !ip.is_loopback() {
        eprintln!("marv serve: --allow-remote: anyone who reaches this port with the token can run commands as you.");
    }
    let server = Arc::new(Server {
        token,
        port,
        remote: options.allow_remote,
        origins: options.allow_origins,
        timeout: options.approval_timeout.map(Duration::from_secs),
        default_cwd,
        sessions: Mutex::default(),
        creating: tokio::sync::Mutex::new(()),
        closing: Mutex::default(),
    });
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            () = quit.arrived() => break,
            _ = tokio::signal::ctrl_c() => break,
        };
        let Ok((stream, _)) = accepted else { continue };
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        let server = server.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |req| handle(server.clone(), req));
            let _ = hyper::server::conn::http1::Builder::new()
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(HEAD_TIMEOUT)
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                .await;
            drop(slot);
        });
    }
    let all: Vec<Arc<Served>> =
        std::mem::take(&mut *server.sessions.lock().unwrap_or_else(|e| e.into_inner())).into_values().collect();
    let hurry = quit.signal().is_some();
    futures::future::join_all(all.iter().map(|served| async move {
        served.stop();
        served.session.close_on_exit(hurry).await;
        served.end_streams();
    }))
    .await;
    let closing = std::mem::take(&mut *server.closing.lock().unwrap_or_else(|e| e.into_inner()));
    let _ = tokio::time::timeout(CLOSE_WAIT, futures::future::join_all(closing)).await;
    0
}

impl Served {
    /// Stops the session's turn and refuses what waits.
    fn stop(&self) {
        self.session.interrupt();
        self.live.refuse_all();
    }

    fn end_streams(&self) {
        self.live.publish(json!({"type": "closed"}));
        self.live.closed.cancel();
    }
}

impl Server {
    /// Closes a session: the client waits [`CLOSE_WAIT`] at most, the closing goes on to its end.
    async fn close(&self, served: &Served) {
        served.stop();
        let session = served.session.clone();
        let mut closing = tokio::spawn(async move { session.close().await });
        if tokio::time::timeout(CLOSE_WAIT, &mut closing).await.is_err() {
            let mut all = self.closing.lock().unwrap_or_else(|e| e.into_inner());
            all.retain(|task| !task.is_finished());
            all.push(closing);
        }
        served.end_streams();
    }
}

/// A response sent instead of going on (boxed: a `Response` is too big to be a cheap `Err`).
type Refusal = Box<Response<Body>>;

fn full(status: StatusCode, body: Value) -> Response<Body> {
    let mut response = Response::new(Full::new(Bytes::from(body.to_string())).boxed());
    *response.status_mut() = status;
    response.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/json"));
    response
}

fn error(status: StatusCode, message: &str) -> Response<Body> {
    full(status, json!({"error": message}))
}

async fn handle(server: Arc<Server>, req: Request<Incoming>) -> Result<Response<Body>, Infallible> {
    let text = |name: header::HeaderName| req.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let origin = text(header::ORIGIN);
    if !guard::host_allowed(text(header::HOST).as_deref(), server.port, server.remote) {
        return Ok(error(StatusCode::FORBIDDEN, "This server answers only to localhost (the Host header names another)."));
    }
    if !guard::origin_allowed(origin.as_deref(), &server.origins) {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "Requests from web pages are refused unless marv serve --allow-origin names the page.",
        ));
    }
    let mut response = if origin.is_some() && req.method() == Method::OPTIONS {
        // A browser's preflight carries no token; it only learns which headers it may send.
        let mut r = Response::new(Full::new(Bytes::new()).boxed());
        *r.status_mut() = StatusCode::NO_CONTENT;
        let h = r.headers_mut();
        h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, header::HeaderValue::from_static("GET, POST, DELETE"));
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            header::HeaderValue::from_static("authorization, content-type, last-event-id"),
        );
        h.insert(header::ACCESS_CONTROL_MAX_AGE, header::HeaderValue::from_static("600"));
        r
    } else if !guard::token_matches(text(header::AUTHORIZATION).as_deref(), &server.token) {
        let mut r =
            error(StatusCode::UNAUTHORIZED, "Send the token from marv serve's token file as \"Authorization: Bearer <token>\".");
        r.headers_mut().insert(header::WWW_AUTHENTICATE, header::HeaderValue::from_static("Bearer"));
        r
    } else {
        route(&server, req).await
    };
    if let Some(origin) = origin.and_then(|o| header::HeaderValue::from_str(&o).ok()) {
        let h = response.headers_mut();
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        h.insert(header::VARY, header::HeaderValue::from_static("Origin"));
    }
    Ok(response)
}

async fn read_json<T: for<'de> Deserialize<'de>>(req: Request<Incoming>) -> Result<T, Refusal> {
    let bytes = match Limited::new(req.into_body(), MAX_BODY).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(_) => return Err(Box::new(error(StatusCode::PAYLOAD_TOO_LARGE, "The request body is too large (1 MiB at most)."))),
    };
    let bytes = if bytes.is_empty() { Bytes::from_static(b"{}") } else { bytes };
    serde_json::from_slice(&bytes).map_err(|e| Box::new(error(StatusCode::BAD_REQUEST, &format!("Not the JSON expected: {e}"))))
}

/// `a=1&b=2`, percent-decoded.
fn query(req: &Request<Incoming>) -> BTreeMap<String, String> {
    let Some(q) = req.uri().query() else { return BTreeMap::new() };
    q.split('&').filter_map(|pair| pair.split_once('=')).map(|(k, v)| (decode(k), decode(v))).collect()
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                match std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn route(server: &Arc<Server>, req: Request<Incoming>) -> Response<Body> {
    let path = req.uri().path().trim_end_matches('/').to_string();
    let parts: Vec<&str> = path.split('/').skip(1).collect();
    let method = req.method().clone();
    match (&method, parts.as_slice()) {
        (&Method::GET, ["version"]) => full(StatusCode::OK, json!({"marv": env!("CARGO_PKG_VERSION")})),
        (&Method::GET, ["sessions"]) => {
            let list: Vec<Value> = server.sessions.lock().unwrap_or_else(|e| e.into_inner()).values().map(|s| info(s)).collect();
            full(StatusCode::OK, json!({"sessions": list}))
        }
        (&Method::POST, ["sessions"]) => match read_json::<CreateBody>(req).await {
            Ok(body) => create(server, body).await,
            Err(r) => *r,
        },
        (&Method::GET, ["sessions", "saved"]) => saved(server, query(&req).get("cwd")).await,
        (_, ["sessions", id, rest @ ..]) => {
            let Some(served) = server.get(id) else {
                return error(
                    StatusCode::NOT_FOUND,
                    "No live session has that id (POST /sessions with \"resume\" opens a saved one).",
                );
            };
            session_route(server, &served, method, rest, req).await
        }
        _ => error(StatusCode::NOT_FOUND, "No such endpoint (see docs/SERVE.md)."),
    }
}

async fn session_route(
    server: &Arc<Server>,
    served: &Arc<Served>,
    method: Method,
    rest: &[&str],
    req: Request<Incoming>,
) -> Response<Body> {
    match (&method, rest) {
        (&Method::GET, []) => full(StatusCode::OK, info(served)),
        (&Method::DELETE, []) => {
            let id = served.session.id();
            server.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            server.close(served).await;
            full(StatusCode::OK, json!({"closed": id}))
        }
        (&Method::POST, ["messages"]) => {
            #[derive(Deserialize)]
            struct Message {
                text: String,
            }
            match read_json::<Message>(req).await {
                Ok(m) => send(served, m.text),
                Err(r) => *r,
            }
        }
        (&Method::POST, ["interrupt"]) => {
            // Interrupt first, so the refused approvals count as the stop they are, not as a "no" the model reads.
            served.session.interrupt();
            served.live.refuse_all();
            full(StatusCode::OK, json!({"interrupted": true}))
        }
        (&Method::GET, ["events"]) => {
            let after = req
                .headers()
                .get("last-event-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
                .or_else(|| query(&req).get("after").cloned())
                .and_then(|n| n.trim().parse().ok())
                .unwrap_or(0);
            events(served.live.clone(), after)
        }
        (&Method::GET, ["pending"]) => full(StatusCode::OK, served.live.pending()),
        (&Method::GET, ["conversation"]) => full(StatusCode::OK, json!({"conversation": served.session.conversation()})),
        (&Method::POST, ["approvals", id]) => {
            #[derive(Deserialize)]
            struct Answer {
                decision: String,
                reason: Option<String>,
            }
            match read_json::<Answer>(req).await {
                Ok(a) => answered(served.live.answer_approval(id, a.decision.trim(), a.reason.as_deref())),
                Err(r) => *r,
            }
        }
        (&Method::POST, ["questions", id]) => {
            #[derive(Deserialize)]
            struct Answer {
                answers: Option<Vec<Vec<String>>>,
                #[serde(default)]
                dismiss: bool,
            }
            match read_json::<Answer>(req).await {
                Ok(Answer { dismiss: true, .. }) => answered(served.live.answer_question(id, None)),
                Ok(Answer { answers: Some(answers), .. }) => answered(served.live.answer_question(id, Some(answers))),
                Ok(_) => error(StatusCode::BAD_REQUEST, "Send \"answers\" (one list per question) or \"dismiss\": true."),
                Err(r) => *r,
            }
        }
        _ => error(StatusCode::NOT_FOUND, "No such endpoint (see docs/SERVE.md)."),
    }
}

fn answered(result: Result<(), AnswerError>) -> Response<Body> {
    match result {
        Ok(()) => full(StatusCode::OK, json!({"ok": true})),
        Err(AnswerError::Unknown) => {
            error(StatusCode::NOT_FOUND, "Nothing waits under that id (answered already, or never asked).")
        }
        Err(AnswerError::Invalid(why)) => error(StatusCode::BAD_REQUEST, &why),
    }
}

fn info(served: &Served) -> Value {
    let (provider, model) = served.session.provider_and_model();
    json!({
        "id": served.session.id(),
        "cwd": served.cwd,
        "busy": served.session.busy(),
        "provider": provider,
        "model": model,
        "mode": served.session.mode().as_str(),
    })
}

/// `POST /sessions`' body.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    /// The project folder (absolute); default: where `marv serve` started.
    cwd: Option<String>,
    /// `"latest"` or a saved session's id.
    resume: Option<String>,
    /// `"default"` or `"plan"`.
    mode: Option<String>,
}

fn project_dir(server: &Server, cwd: Option<&String>) -> Result<PathBuf, Refusal> {
    let dir = match cwd {
        None => server.default_cwd.clone(),
        Some(given) if std::path::Path::new(given).is_absolute() => PathBuf::from(given),
        Some(_) => return Err(Box::new(error(StatusCode::BAD_REQUEST, "\"cwd\" must be an absolute path."))),
    };
    dir.canonicalize().map_err(|e| Box::new(error(StatusCode::BAD_REQUEST, &format!("\"cwd\": {e}"))))
}

async fn saved(server: &Server, cwd: Option<&String>) -> Response<Body> {
    let dir = match project_dir(server, cwd) {
        Ok(dir) => dir,
        Err(r) => return *r,
    };
    let env: marv_session::config::Env = std::env::vars().collect();
    let config_dir = marv_session::config::default_config_dir(&env, &marv_session::paths::home_dir());
    let store = marv_session::sessions::SessionStore::new(config_dir.join("sessions"));
    let list: Vec<Value> = store
        .list(&dir)
        .await
        .into_iter()
        .map(|s| json!({"id": s.id, "title": s.title, "updated_at": s.updated_at, "messages": s.messages, "model": s.model}))
        .collect();
    full(StatusCode::OK, json!({"cwd": dir, "sessions": list}))
}

async fn create(server: &Arc<Server>, body: CreateBody) -> Response<Body> {
    let cwd = match project_dir(server, body.cwd.as_ref()) {
        Ok(dir) => dir,
        Err(r) => return *r,
    };
    let mode = match body.mode.as_deref().map(|m| (m, marv_session::session::SessionMode::parse(m))) {
        None => marv_session::session::SessionMode::Default,
        Some((_, Some(mode))) => mode,
        Some((name, None)) => {
            return error(StatusCode::BAD_REQUEST, &format!("No mode named \"{}\" (default or plan).", printable(name)));
        }
    };
    let _one_at_a_time = server.creating.lock().await;
    if let Some(id) = body.resume.as_deref().filter(|r| *r != "latest")
        && server.get(id).is_some()
    {
        return error(StatusCode::CONFLICT, "That session is live already: use its id.");
    }
    let live = Live::new(server.timeout);
    let session = match build_session(&cwd, body.resume.as_deref(), mode, &live).await {
        Ok(session) => session,
        Err(e) => return error(StatusCode::BAD_REQUEST, &e),
    };
    let id = session.id();
    if server.get(&id).is_some() {
        let _ = tokio::time::timeout(CLOSE_WAIT, session.close()).await;
        return error(StatusCode::CONFLICT, &format!("Session {id} is live already: use its id."));
    }
    session.run_start_hooks();
    let served = Arc::new(Served { session, live, cwd });
    server.sessions.lock().unwrap_or_else(|e| e.into_inner()).insert(id, served.clone());
    full(StatusCode::CREATED, info(&served))
}

/// A session as `marv -p` builds one (the user's config, user + project sources, saved), with a person at the clients.
async fn build_session(
    root: &std::path::Path,
    resume: Option<&str>,
    mode: marv_session::session::SessionMode,
    live: &Arc<Live>,
) -> Result<MarvSession, String> {
    use marv_session::config::{ConfigStore, default_config_dir, resolve_config};
    let env: marv_session::config::Env = std::env::vars().collect();
    let home = marv_session::paths::home_dir();
    let config_dir = default_config_dir(&env, &home);
    let file =
        ConfigStore::new(&config_dir).load().map_err(|e| format!("{e}. Fix the file, or delete it to run setup again."))?;
    let config = resolve_config(file.as_ref(), &env);
    let provider = crate::headless::provider_option(&config)?;
    // The config's pre-approved scopes (#98) seed "always"; an unknown name is left out, as the TUI does.
    let seeds: Vec<String> = config
        .approve
        .iter()
        .filter(|name| marv_session::approvals::parse_approvals(std::slice::from_ref(name)).is_ok())
        .cloned()
        .collect();
    let (writable, problems) = marv_sandbox::resolve_writable(
        &config.writable,
        &home,
        root,
        &marv_sandbox::runtime_paths(&marv_sandbox::runtime_env()),
        Some(&config_dir),
    );
    for problem in problems {
        live.publish(json!({"type": "warning", "text": problem}));
    }
    let mut builder = marv_session::SessionBuilder::new(root.to_path_buf(), provider)
        .sources(&[marv_session::sources::Source::User, marv_session::sources::Source::Project])
        .max_steps(config.max_steps)
        .yolo(config.yolo)
        .persist(marv_session::sdk::Store::Default)
        .trajectories(if config.trajectories { marv_session::sdk::Store::Default } else { marv_session::sdk::Store::Off })
        .pre_approve(&seeds)
        .writable(writable)
        .approve(Arc::new(live::ServeApprover(live.clone())));
    if let Some(target) = resume {
        builder = builder.resume(if target == "latest" {
            marv_session::ResumeTarget::Latest
        } else {
            marv_session::ResumeTarget::Id(target.to_string())
        });
    }
    let user_config = ConfigStore::new(&config_dir).path;
    let o = &mut builder.options;
    o.ask = Some(Arc::new(live::ServeAsker(live.clone())));
    o.mode = mode;
    (o.sandbox, o.thinking, o.diagnostics, o.checks, o.mcp_tools) =
        (config.sandbox, config.thinking, config.diagnostics, config.checks, config.mcp_tools);
    o.config_dir = Some(config_dir);
    o.compact_tokens = config.compact_tokens;
    (o.compaction, o.compact_tail_tokens) = (config.compaction, config.compact_tail_tokens);
    o.reasoning_effort = config.reasoning_effort;
    // A person reads the replies here, as in the TUI.
    o.answer_checkpoint = config.answer_checkpoint.unwrap_or(marv_agent::agent::DEFAULT_ANSWER_CHECKPOINT);
    o.style = config.style.clone();
    o.image_model = config.image_model.clone();
    o.images = config.images;
    o.formatter = config.formatter;
    o.checkpoints = config.checkpoints;
    // A fetch is asked of the person each time, as in the TUI.
    o.web = true;
    // Hooks from the user's own config file only (#108, #304); a project's are never run.
    let refused;
    (o.hooks, refused) = marv_session::hooks::session_start_hooks(root, &user_config, file.as_ref());
    o.event_hooks = marv_session::hooks::event_hooks(&user_config, file.as_ref());
    if let Some(refused) = refused {
        live.publish(json!({"type": "warning", "text": refused}));
    }
    o.notify = config.notify.clone().map(|settings| marv_session::notify::Notifier::new(settings, false));
    let warn_to = live.clone();
    o.on_warning = Some(Arc::new(move |text: String| warn_to.publish(json!({"type": "warning", "text": text}))));
    builder.build().await.map_err(|e| format!("Couldn't create the session: {e}"))
}

/// Starts a turn on its own task; its events go to the session's log.
fn send(served: &Arc<Served>, text: String) -> Response<Body> {
    let before = served.session.usage().totals;
    let mut turn = match served.session.send(&text, marv_session::SendOptions::default()) {
        Ok(turn) => turn,
        Err(marv_session::session::SessionError::Busy) => {
            return error(StatusCode::CONFLICT, "A turn is running: wait for its result, or interrupt it.");
        }
        Err(e) => return error(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    // Every client sees what was sent, whichever one sent it.
    served.live.publish(json!({"type": "user", "text": text}));
    let served = served.clone();
    tokio::spawn(async move {
        let mut collector = Collector::default();
        while let Some(event) = turn.next().await {
            if let Some(line) = collector.event(&event) {
                served.live.publish(line);
            }
        }
        let mut result = collector.result(&before, &served.session.usage().totals);
        if let Some(usage) = &mut result.usage {
            usage.context = Some(served.session.context_breakdown());
        }
        let mut value = serde_json::to_value(&result).unwrap_or_default();
        if let Value::Object(map) = &mut value {
            map.insert("type".into(), "result".into());
        }
        served.live.publish(value);
    });
    full(StatusCode::ACCEPTED, json!({"accepted": true}))
}

/// `GET /sessions/{id}/events`: the logged events after `after`, then each new one, as Server-Sent Events.
fn events(live: Arc<Live>, after: u64) -> Response<Body> {
    struct Stream {
        missed: bool,
        backlog: VecDeque<Logged>,
        rx: tokio::sync::broadcast::Receiver<Logged>,
        last: u64,
        live: Arc<Live>,
        ping: tokio::time::Interval,
        done: bool,
    }
    fn frame((n, event): &Logged) -> Bytes {
        Bytes::from(format!("id: {n}\ndata: {event}\n\n"))
    }
    let live::Subscription { missed, backlog, rx } = live.subscribe(after);
    let mut ping = tokio::time::interval(PING);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let state = Stream { missed, backlog: backlog.into(), rx, last: 0, live, ping, done: false };
    let stream = futures::stream::unfold(state, |mut s| async move {
        if s.done {
            return None;
        }
        if std::mem::take(&mut s.missed) {
            // No `id`: it isn't one of the log's, and mustn't move the client's Last-Event-ID.
            return Some((Bytes::from_static(b"data: {\"type\":\"reset\"}\n\n"), s));
        }
        if let Some(entry) = s.backlog.pop_front() {
            s.last = entry.0;
            return Some((frame(&entry), s));
        }
        loop {
            use tokio::sync::broadcast::error::RecvError;
            tokio::select! {
                biased;
                received = s.rx.recv() => match received {
                    Ok(entry) if entry.0 <= s.last => continue,
                    Ok(entry) => {
                        s.last = entry.0;
                        return Some((frame(&entry), s));
                    }
                    // Too slow a reader: the stream ends, and a reconnect with Last-Event-ID picks up from the log.
                    Err(RecvError::Lagged(_)) => {
                        s.done = true;
                        return Some((Bytes::from_static(b": behind; reconnect with Last-Event-ID\n\n"), s));
                    }
                    Err(RecvError::Closed) => return None,
                },
                () = s.live.closed.cancelled() => return None,
                _ = s.ping.tick() => return Some((Bytes::from_static(b": ping\n\n"), s)),
            }
        }
    });
    let body = BodyExt::boxed(StreamBody::new(stream.map(|bytes| Ok::<_, Infallible>(Frame::data(bytes)))));
    let mut response = Response::new(body);
    let h = response.headers_mut();
    h.insert(header::CONTENT_TYPE, header::HeaderValue::from_static("text/event-stream"));
    h.insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-cache"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_values_are_percent_decoded() {
        assert_eq!(decode("%2Fhome%2Fme%20x+y"), "/home/me x y");
        assert_eq!(decode("100%"), "100%");
        assert_eq!(decode("%zz"), "%zz");
    }
}
