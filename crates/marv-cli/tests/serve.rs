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
        // A git the killed server had started (the checkpoints' first gc) goes on for a moment, and made its folders again
        // after they were removed: gone when they stay gone.
        let mut gone = 0;
        for _ in 0..100 {
            let _ = std::fs::remove_dir_all(&self.0);
            std::thread::sleep(Duration::from_millis(20));
            gone = if self.0.exists() { 0 } else { gone + 1 };
            if gone == 5 {
                break;
            }
        }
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
        // The answer's head comes once the server has subscribed. Without waiting for it, a turn started right after
        // could ask before anyone listened, and the test waited for an event already gone.
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        while stream.read_line(&mut line).unwrap() > 2 {
            line.clear();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in stream.lines() {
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

// The client gets its answer after 2 s, and the closing isn't dropped with it: a slow sessionEnd hook runs to its end,
// even when the server is told to stop meanwhile.
#[test]
fn closing_a_session_with_a_slow_hook_answers_soon_and_still_finishes() {
    let dirs = Dirs::new("slow-close");
    let fake = FakeServer::start(vec![], Vec::new()).unwrap();
    let mut settings = marv_oracle::runner::default_config(&fake.base_url());
    let done = dirs.path().join("done");
    settings.insert("hooks".into(), json!({"sessionEnd": [format!("sleep 3; touch '{}'", done.display())]}));
    std::fs::write(dirs.path().join("config/config.json"), Value::Object(settings).to_string()).unwrap();
    let mut served = start(&dirs);
    let (status, created) = served.call("POST", "/sessions", Some(json!({})));
    assert_eq!(status, 201, "{created}");
    let asked = Instant::now();
    let (status, _) = served.call("DELETE", &format!("/sessions/{}", created["id"].as_str().unwrap()), None);
    assert_eq!(status, 200);
    assert!(asked.elapsed() < Duration::from_millis(2900), "{:?}", asked.elapsed());
    assert!(!done.exists());
    assert!(Command::new("kill").arg(served.child.id().to_string()).status().unwrap().success());
    served.child.wait().unwrap();
    assert!(done.exists(), "the hook ran to its end");
}

// DELETE answers before the closing is done. A resume meanwhile put the conversation in two live sessions, and the old
// one's last save could land on top of what the new one had saved.
#[test]
fn a_session_still_closing_cant_be_resumed_until_it_has() {
    let dirs = Dirs::new("resume-closing");
    let fake = FakeServer::start(vec![reply(json!({"text": "Hello."}))], Vec::new()).unwrap();
    let done = dirs.path().join("done");
    configure(&dirs, &fake, json!({"hooks": {"sessionEnd": [format!("sleep 4; touch '{}'", done.display())]}}));
    let served = start(&dirs);
    let id = served.create(json!({}));
    let events = served.events(&id);
    assert_eq!(served.post(&id, "messages", json!({"text": "hi"})).0, 202);
    wait_for(&events, "result");
    assert_eq!(served.call("DELETE", &format!("/sessions/{id}"), None).0, 200);
    assert!(!done.exists());
    for resume in [id.as_str(), "latest"] {
        let (status, body) = served.call("POST", "/sessions", Some(json!({"resume": resume})));
        assert_eq!(status, 409, "{resume}: {body}");
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (status, body) = served.call("POST", "/sessions", Some(json!({"resume": id})));
        if status == 201 {
            assert_eq!(body["id"], id.as_str());
            break;
        }
        assert!(status == 409 && Instant::now() < deadline, "{status}: {body}");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(done.exists());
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

/// One pixel.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

fn fetch(id: &str) -> Reply {
    reply(json!({"tool_calls": [{"id": id, "name": "web_fetch", "arguments": {"url": "https://example.com/"}}]}))
}

/// The chat requests' bodies so far.
fn chats(fake: &FakeServer) -> Vec<Value> {
    fake.requests().iter().filter(|r| r.method == "POST").map(|r| serde_json::from_str(&r.body).unwrap()).collect()
}

/// A screenshot reaches the model, and taints the session as one pasted in the TUI does.
#[test]
fn an_image_goes_with_a_message_and_taints() {
    let dirs = Dirs::new("image");
    let fake = FakeServer::start(
        vec![fetch("c1")],
        vec![json!({
            "id": marv_oracle::runner::MODEL, "context_length": 100000,
            "architecture": {"input_modalities": ["text", "image"]}, "supported_parameters": ["tools"],
        })],
    )
    .unwrap();
    configure(&dirs, &fake, json!({}));
    let served = start(&dirs);
    let id = served.create(json!({}));
    let events = served.events(&id);
    for (images, why) in [(json!([{"data": "not base64!"}]), "base64"), (json!([{"data": "aGVsbG8="}]), "isn't a PNG")] {
        let (status, refused) = served.post(&id, "messages", json!({"text": "look", "images": images}));
        assert_eq!(status, 400, "{refused}");
        assert!(refused["error"].as_str().unwrap().contains(why), "{refused}");
    }
    let (status, _) = served.post(&id, "messages", json!({"text": "look", "images": [{"data": PNG}]}));
    assert_eq!(status, 202);
    assert_eq!(wait_for(&events, "user")["images"], 1);
    assert_eq!(wait_for(&events, "approval_request")["must_ask"], true, "an image taints");
    let first = chats(&fake).swap_remove(0).to_string();
    assert!(first.contains("image_url") && first.contains("data:image/png;base64,"), "{first}");
}

/// The room for images isn't room for text, which the event log keeps; and an empty message starts no turn.
#[test]
fn a_message_needs_some_text_and_not_a_flood_of_it() {
    let dirs = Dirs::new("size");
    let fake = FakeServer::start(vec![reply(json!({"text": "Done."}))], Vec::new()).unwrap();
    configure(&dirs, &fake, json!({}));
    let served = start(&dirs);
    let id = served.create(json!({}));
    assert_eq!(served.post(&id, "messages", json!({"text": "x".repeat(1024 * 1024 + 1)})).0, 413);
    assert_eq!(served.post(&id, "messages", json!({"text": " \n"})).0, 400);
    let events = served.events(&id);
    assert_eq!(served.post(&id, "messages", json!({"text": "go"})).0, 202);
    wait_for(&events, "result");
    assert_eq!(chats(&fake).len(), 1, "neither reached the model");
}

/// `"when_busy": "now"`: the running turn reads the message at its next step; one it never read comes back.
#[test]
fn a_message_can_go_into_the_running_turn() {
    let dirs = Dirs::new("steer");
    let fake = FakeServer::start(vec![fetch("c1"), fetch("c2")], Vec::new()).unwrap();
    configure(&dirs, &fake, json!({}));
    let served = start(&dirs);
    let id = served.create(json!({}));
    let events = served.events(&id);
    let now = |text: &str| served.post(&id, "messages", json!({"text": text, "when_busy": "now"}));
    assert_eq!(now("read the page"), (202, json!({"accepted": true})), "idle: a turn like any other");
    let asked = wait_for(&events, "approval_request");
    assert_eq!(now("use the docs folder"), (202, json!({"accepted": true, "now": true})));
    let with_image = json!({"text": "this", "when_busy": "now", "images": [{"data": PNG}]});
    assert_eq!(served.post(&id, "messages", with_image).0, 409);
    let no = json!({"decision": "no", "reason": "not that one"});
    assert_eq!(served.post(&id, &format!("approvals/{}", asked["id"].as_str().unwrap()), no).0, 200);
    assert_eq!(wait_for(&events, "sent_now")["text"], "use the docs folder");
    wait_for(&events, "approval_request");
    let second = chats(&fake).swap_remove(1);
    let last = second["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["role"], "user", "{second}");
    assert!(last.to_string().contains("use the docs folder"), "{last}");

    assert_eq!(now("too late").0, 202);
    served.post(&id, "interrupt", json!({}));
    assert_eq!(wait_for(&events, "not_sent")["texts"], json!(["too late"]));
    wait_for(&events, "result");
}

#[test]
fn a_client_switches_mode_and_model_and_reads_the_usage() {
    let dirs = Dirs::new("settings");
    let done = || reply(json!({"text": "Done."}));
    let fake = FakeServer::start(vec![done(), done()], Vec::new()).unwrap();
    configure(&dirs, &fake, json!({}));
    let served = start(&dirs);
    let id = served.create(json!({}));
    let events = served.events(&id);
    let (status, info) = served.post(&id, "settings", json!({"mode": "plan", "model": "oracle/other", "thinking": true}));
    assert_eq!(
        (status, &info["mode"], &info["model"], &info["thinking"]),
        (200, &json!("plan"), &json!("oracle/other"), &json!(true))
    );
    assert_eq!(wait_for(&events, "settings")["model"], "oracle/other");
    served.post(&id, "messages", json!({"text": "go"}));
    wait_for(&events, "result");
    // Back again: only what's named changes.
    let (_, info) = served.post(&id, "settings", json!({"mode": "default"}));
    assert_eq!((&info["mode"], &info["model"]), (&json!("default"), &json!("oracle/other")));
    served.post(&id, "messages", json!({"text": "go on"}));
    wait_for(&events, "result");
    let requests = chats(&fake);
    let offers = |r: &Value, tool: &str| r["tools"].as_array().unwrap().iter().any(|t| t["function"]["name"] == tool);
    assert_eq!(requests[0]["model"], "oracle/other");
    assert!(!offers(&requests[0], "write_file") && offers(&requests[0], "exit_plan"));
    assert!(offers(&requests[1], "write_file"));
    assert_eq!(served.post(&id, "settings", json!({"mode": "yolo"})).0, 400);
    let (status, usage) = served.call("GET", &format!("/sessions/{id}/usage"), None);
    assert_eq!((status, &usage["totals"]["requests"]), (200, &json!(2)), "{usage}");
    assert!(usage["context"].is_object() && usage["last"]["prompt_tokens"].is_u64(), "{usage}");
}

/// The undo applied is the one that was shown, and only once.
#[test]
fn a_client_undoes_the_last_turn_after_seeing_what_it_does() {
    let dirs = Dirs::new("undo");
    let write = json!({"tool_calls": [{"id": "c", "name": "write_file", "arguments": {"path": "new.txt", "content": "made\n"}}]});
    let fake = FakeServer::start(vec![reply(write), reply(json!({"text": "Done."}))], Vec::new()).unwrap();
    configure(&dirs, &fake, json!({}));
    let served = start(&dirs);
    let id = served.create(json!({}));
    let events = served.events(&id);
    let undo = format!("/sessions/{id}/undo");
    let (status, nothing) = served.call("GET", &undo, None);
    assert_eq!((status, &nothing["id"]), (200, &Value::Null), "{nothing}");
    served.post(&id, "messages", json!({"text": "go"}));
    wait_for(&events, "result");
    let made = dirs.path().join("proj/new.txt");
    assert!(made.exists());

    let (_, plan) = served.call("GET", &undo, None);
    assert_eq!((&plan["files"][0]["path"], &plan["files"][0]["action"]), (&json!("new.txt"), &json!("delete")), "{plan}");
    assert_eq!(served.post(&id, "undo", json!({"id": "u0"})).0, 409, "not the one shown");
    assert!(made.exists());
    // The person edited the file after the undo was shown: not what they said yes to.
    std::fs::write(&made, "mine\n").unwrap();
    assert_eq!(served.post(&id, "undo", json!({"id": plan["id"]})).0, 409, "changed since it was shown");
    assert_eq!(std::fs::read_to_string(&made).unwrap(), "mine\n");
    let (_, plan) = served.call("GET", &undo, None);
    assert_eq!(plan["files"][0]["changed_since"], true, "{plan}");
    let (status, undone) = served.post(&id, "undo", json!({"id": plan["id"]}));
    assert_eq!((status, &undone["deleted"]), (200, &json!(["new.txt"])), "{undone}");
    assert!(!made.exists());
    assert_eq!(wait_for(&events, "notice")["text"], undone["text"]);
    assert_eq!(served.post(&id, "undo", json!({"id": plan["id"]})).0, 409, "once");
}

#[test]
fn a_client_compacts_the_conversation() {
    let dirs = Dirs::new("compact");
    let replies = vec![reply(json!({"text": "Done."})), reply(json!({"text": "Summary: the person said go."}))];
    let fake = FakeServer::start(replies, Vec::new()).unwrap();
    configure(&dirs, &fake, json!({}));
    let served = start(&dirs);
    let id = served.create(json!({}));
    let events = served.events(&id);
    served.post(&id, "messages", json!({"text": "go"}));
    wait_for(&events, "result");
    assert_eq!(served.post(&id, "compact", json!({"focus": "the parser"})).0, 202);
    let compacted = wait_for(&events, "compaction");
    assert_eq!((&compacted["compacted"], &compacted["trigger"]), (&json!(true), &json!("manual")), "{compacted}");
    assert!(chats(&fake)[1].to_string().contains("the parser"));
}
