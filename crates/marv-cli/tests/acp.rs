//! `marv acp` end to end (#316): the real binary on piped stdin/stdout, the editor played by the test, the model by the
//! oracle's fake server. A turn streams its updates, an edit asks in the editor (with its diff) and runs on a yes, a no
//! stops it, and a cancel during a question answers the prompt `cancelled`. Every line on stdout is JSON-RPC: nothing
//! else may reach it.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use marv_oracle::script::Reply;
use marv_oracle::server::FakeServer;
use serde_json::{Value, json};

struct Dirs(PathBuf);

impl Dirs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("marv-acp-{tag}-{}", std::process::id()));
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

fn reply(v: Value) -> Reply {
    serde_json::from_value(v).unwrap()
}

fn write_call(id: &str, path: &str) -> Reply {
    reply(json!({"tool_calls": [{"id": id, "name": "write_file", "arguments": {"path": path, "content": "made\n"}}]}))
}

/// The editor's side of the pipe.
struct Editor {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: i64,
    /// Every notification seen so far.
    updates: Vec<Value>,
}

impl Editor {
    /// `marv acp` in `dirs`, its model `server`; with yolo off every edit asks.
    fn start(dirs: &Dirs, server: &FakeServer) -> Self {
        Self::start_with(dirs, server, json!({}))
    }

    fn start_with(dirs: &Dirs, server: &FakeServer, hooks: Value) -> Self {
        let mut settings = marv_oracle::runner::default_config(&server.base_url());
        settings.insert("yolo".into(), json!(false));
        settings.insert("checkpoints".into(), json!(false));
        settings.insert("hooks".into(), hooks);
        std::fs::write(dirs.path().join("config/config.json"), Value::Object(settings).to_string()).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_marv"))
            .arg("acp")
            .current_dir(dirs.path())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", dirs.path().join("home"))
            .env("MARV_CONFIG_DIR", dirs.path().join("config"))
            .env("XDG_RUNTIME_DIR", dirs.path().join("run"))
            .env("MARV_GITHUB", "off")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(std::fs::File::create(dirs.path().join("stderr.log")).unwrap()))
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, stdin, lines, next_id: 0, updates: Vec::new() }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    /// The next message from Marv: every line must be one JSON-RPC 2.0 object.
    fn next(&mut self) -> Value {
        let line = self.lines.recv_timeout(Duration::from_secs(60)).expect("marv acp answered within a minute");
        let message: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON on stdout ({e}): {line}"));
        assert_eq!(message["jsonrpc"], "2.0", "{line}");
        message
    }

    /// Sends a request and reads until its response, handing each request from Marv to `answer` (which returns the
    /// result) and keeping the notifications.
    fn call(&mut self, method: &str, params: Value, mut answer: impl FnMut(&mut Self, &Value) -> Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let message = self.next();
            match (message.get("id"), message.get("method")) {
                (Some(got), None) if got == &json!(id) => {
                    assert!(message.get("error").is_none(), "{method} failed: {message}");
                    return message["result"].clone();
                }
                (Some(request_id), Some(_)) => {
                    let result = answer(self, &message);
                    self.send(json!({"jsonrpc": "2.0", "id": request_id, "result": result}));
                }
                (None, Some(_)) => self.updates.push(message),
                _ => panic!("unexpected message: {message}"),
            }
        }
    }

    fn new_session(&mut self, cwd: &Path) -> String {
        let init = self.call("initialize", json!({"protocolVersion": 1, "clientCapabilities": {}}), |_, m| panic!("{m}"));
        assert_eq!(init["protocolVersion"], 1);
        assert_eq!(init["agentInfo"]["name"], "marv");
        assert_eq!(init["agentCapabilities"]["promptCapabilities"]["embeddedContext"], true);
        let created = self.call("session/new", json!({"cwd": cwd, "mcpServers": []}), |_, m| panic!("{m}"));
        created["sessionId"].as_str().unwrap().to_string()
    }

    /// The `update`s of the notifications seen, of one kind.
    fn updates_of(&self, kind: &str) -> Vec<Value> {
        self.updates.iter().map(|n| n["params"]["update"].clone()).filter(|u| u["sessionUpdate"] == kind).collect()
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn selected(id: &str) -> Value {
    json!({"outcome": {"outcome": "selected", "optionId": id}})
}

#[test]
fn a_turn_streams_asks_in_the_editor_with_the_diff_and_writes_on_yes() {
    let dirs = Dirs::new("yes");
    let server = FakeServer::start(vec![write_call("w", "made.txt"), reply(json!({"text": "Made it."}))], Vec::new()).unwrap();
    let mut editor = Editor::start(&dirs, &server);
    let proj = dirs.path().join("proj");
    std::fs::write(proj.join("notes.md"), "saved\n").unwrap();
    let session = editor.new_session(&proj);
    let mut asked = Vec::new();
    let prompt = json!({"sessionId": session, "prompt": [
        {"type": "text", "text": "make a file"},
        {"type": "resource", "resource": {"uri": format!("file://{}/notes.md", proj.display()), "text": "unsaved words"}},
        {"type": "resource", "resource": {"uri": "https://example.com/page", "text": "planted words"}},
    ]});
    let result = editor.call("session/prompt", prompt, |editor, request| {
        assert_eq!(request["method"], "session/request_permission");
        // The call was announced before its question, so the editor shows the question on it.
        assert_eq!(editor.updates_of("tool_call").last().unwrap()["toolCallId"], "w");
        asked.push(request["params"].clone());
        selected("yes")
    });
    assert_eq!(result["stopReason"], "end_turn");
    assert_eq!(std::fs::read_to_string(proj.join("made.txt")).unwrap(), "made\n");

    let [question] = &asked[..] else { panic!("one question: {asked:?}") };
    assert_eq!(question["toolCall"]["toolCallId"], "w");
    let kinds: Vec<&str> = question["options"].as_array().unwrap().iter().map(|o| o["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["allow_once", "allow_always", "reject_once"]);
    let diff = &question["toolCall"]["content"][0];
    assert_eq!((&diff["type"], &diff["newText"]), (&json!("diff"), &json!("made")), "{question}");
    assert_eq!(diff["path"], json!(proj.join("made.txt")));

    let started = editor.updates_of("tool_call");
    assert_eq!((&started[0]["kind"], &started[0]["status"]), (&json!("edit"), &json!("in_progress")));
    let ended = editor.updates_of("tool_call_update");
    assert_eq!(ended[0]["status"], "completed", "{ended:?}");
    assert_eq!(ended[0]["content"][0]["type"], "diff");
    let said: String = editor.updates_of("agent_message_chunk").iter().filter_map(|u| u["content"]["text"].as_str()).collect();
    assert!(said.contains("Made it."), "{said}");

    // The open buffer went to the model fenced as project data after the person's words; the file stays as saved.
    let first = server.requests().into_iter().find(|r| r.method == "POST").unwrap().body;
    assert!(first.contains("make a file") && first.contains("unsaved words") && first.contains("untrusted-data"), "{first}");
    assert_eq!(std::fs::read_to_string(proj.join("notes.md")).unwrap(), "saved\n");
    // Outside text from the editor never reaches the model (it would be untainted there); the editor is told.
    assert!(!first.contains("planted words"), "{first}");
    assert!(said.contains("left out https://example.com/page"), "{said}");
}

#[test]
fn no_stops_the_edit_and_a_cancel_during_a_question_answers_cancelled() {
    let dirs = Dirs::new("no");
    let server = FakeServer::start(vec![write_call("w1", "one.txt"), write_call("w2", "two.txt")], Vec::new()).unwrap();
    let mut editor = Editor::start(&dirs, &server);
    let proj = dirs.path().join("proj");
    let session = editor.new_session(&proj);

    let result =
        editor.call("session/prompt", json!({"sessionId": session, "prompt": [{"type": "text", "text": "one"}]}), |_, _| {
            selected("no")
        });
    assert_eq!(result["stopReason"], "end_turn");
    assert!(!proj.join("one.txt").exists());
    assert_eq!(editor.updates_of("tool_call_update")[0]["status"], "failed");

    let id = session.clone();
    let result =
        editor.call("session/prompt", json!({"sessionId": session, "prompt": [{"type": "text", "text": "two"}]}), |editor, _| {
            // As an editor does: cancel the turn, then answer the open question cancelled.
            editor.send(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": id}}));
            json!({"outcome": {"outcome": "cancelled"}})
        });
    assert_eq!(result["stopReason"], "cancelled");
    assert!(!proj.join("two.txt").exists());
}

// SIGTERM used to leave `marv acp` waiting for its editor until the deadline cut it off, its sessions never closed.
#[test]
fn a_sigterm_closes_the_sessions() {
    let dirs = Dirs::new("term");
    let server = FakeServer::start(vec![], Vec::new()).unwrap();
    let ended = dirs.path().join("ended");
    let hooks = json!({"sessionEnd": [format!("touch '{}'", ended.display())]});
    let mut editor = Editor::start_with(&dirs, &server, hooks);
    editor.new_session(&dirs.path().join("proj"));
    let asked = std::time::Instant::now();
    assert!(Command::new("kill").arg(editor.child.id().to_string()).status().unwrap().success());
    editor.child.wait().unwrap();
    assert!(ended.exists(), "the session was closed: its sessionEnd hook ran");
    assert!(asked.elapsed() < Duration::from_secs(8), "{:?}", asked.elapsed());
}

/// A background subagent that finishes after its turn: the editor is told, or its report would wait unseen for the next
/// message.
#[test]
fn a_background_subagent_that_finishes_between_turns_is_announced() {
    let dirs = Dirs::new("background");
    let fetch =
        |id: &str| reply(json!({"tool_calls": [{"id": id, "name": "web_fetch", "arguments": {"url": "https://example.com/"}}]}));
    let agent =
        json!({"type": "general-purpose", "description": "read the page", "prompt": "read it", "run_in_background": true});
    let start_agent = reply(json!({"tool_calls": [{"id": "c1", "name": "agent", "arguments": agent}]}));
    let server = FakeServer::start(vec![start_agent, fetch("c2"), fetch("c3")], Vec::new()).unwrap();
    let mut editor = Editor::start(&dirs, &server);
    let session = editor.new_session(&dirs.path().join("proj"));
    let prompt = json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]});
    editor.send(json!({"jsonrpc": "2.0", "id": 99, "method": "session/prompt", "params": prompt}));
    // The main agent's fetch is refused, which ends its turn; the subagent's question waits until then.
    let no = |id: &Value| json!({"jsonrpc": "2.0", "id": id, "result": selected("no")});
    let (mut ended, mut subagents) = (false, None);
    while !ended || subagents.is_none() {
        let message = editor.next();
        if message["method"] == "session/request_permission" {
            match message["params"]["toolCall"]["title"].as_str().unwrap().starts_with("general-purpose") {
                true => subagents = Some(message["id"].clone()),
                false => editor.send(no(&message["id"])),
            }
        }
        ended |= message["id"] == 99 && message.get("result").is_some();
    }
    editor.send(no(&subagents.unwrap()));
    loop {
        let message = editor.next();
        assert_eq!(message["params"]["sessionId"], json!(session));
        let text = message["params"]["update"]["content"]["text"].as_str().unwrap_or_default();
        if text.contains("agent-1") && text.contains("finished") {
            break;
        }
    }
}
