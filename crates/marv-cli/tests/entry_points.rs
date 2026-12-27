//! Every way into Marv that isn't the TUI builds its session the same way (`session_setup`): `marv -p`, `marv acp` and
//! `marv serve`, the real binary against the oracle's fake provider. The first request's tool list says what the model
//! was offered. #361 (a plugin's MCP server and the config's databases missing in some of them) was a false alarm:
//! `a_plugins_mcp_server_and_the_configs_databases_are_offered` keeps it one.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use marv_oracle::script::Reply;
use marv_oracle::server::FakeServer;
use serde_json::{Value, json};

/// A stdio MCP server with one tool, `lookup`, in plain sh.
const MCP: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) r='{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"kit","version":"1"}}' ;;
    *'"tools/list"'*) r='{"tools":[{"name":"lookup","description":"Looks it up","inputSchema":{"type":"object","properties":{}}}]}' ;;
    *) r='{}' ;;
  esac
  [ -n "$id" ] && printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done
"#;

struct Dirs(PathBuf);

impl Dirs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("marv-entry-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["users/me", "proj", "config", "run", "bin"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        Self(dir.canonicalize().unwrap())
    }
    fn at(&self, sub: &str) -> PathBuf {
        self.0.join(sub)
    }
    fn marv(&self, args: &[&str], cwd: &Path, env: &[(&str, &str)]) -> Command {
        let path = std::env::var("PATH").unwrap_or_default();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_marv"));
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", format!("{}:{path}", self.at("bin").display()))
            .env("HOME", self.at("users/me"))
            .env("MARV_CONFIG_DIR", self.at("config"))
            .env("XDG_RUNTIME_DIR", self.at("run"))
            .envs(env.iter().copied())
            .stdin(Stdio::null());
        cmd
    }
    fn configure(&self, fake: &FakeServer, more: Value) {
        let mut settings = marv_oracle::runner::default_config(&fake.base_url());
        settings.extend(more.as_object().cloned().unwrap_or_default());
        std::fs::write(self.at("config/config.json"), Value::Object(settings).to_string()).unwrap();
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn reply(v: Value) -> Reply {
    serde_json::from_value(v).unwrap()
}

/// `marv -p`, one turn. Its result as JSON.
fn headless(dirs: &Dirs, cwd: &Path, env: &[(&str, &str)]) -> Value {
    let out = dirs.marv(&["-p", "go", "--output", "json"], cwd, env).output().unwrap();
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)))
}

/// `marv acp`, one turn; each permission it asks for (the turn is allowed once each).
fn acp(dirs: &Dirs, cwd: &Path, env: &[(&str, &str)]) -> Vec<Value> {
    let mut child =
        dirs.marv(&["acp"], cwd, env).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let (mut to, from) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let _running = Running(child);
    let mut lines = BufReader::new(from).lines().map(|l| serde_json::from_str::<Value>(&l.unwrap()).unwrap());
    let mut asked = Vec::new();
    let mut call = |id: i64, method: &str, params: Value| {
        writeln!(to, "{}", json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).unwrap();
        loop {
            let message = lines.next().expect("an answer");
            if message["method"] == "session/request_permission" {
                asked.push(message["params"].clone());
                let yes = json!({"outcome": {"outcome": "selected", "optionId": "yes"}});
                writeln!(to, "{}", json!({"jsonrpc": "2.0", "id": message["id"], "result": yes})).unwrap();
            } else if message["id"] == id && message.get("method").is_none() {
                assert!(message.get("error").is_none(), "{message}");
                return message["result"].clone();
            }
        }
    };
    call(1, "initialize", json!({"protocolVersion": 1}));
    let session = call(2, "session/new", json!({"cwd": cwd, "mcpServers": []}))["sessionId"].clone();
    call(3, "session/prompt", json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]}));
    asked
}

/// `marv serve`, one turn; its events until the result (each approval is answered yes).
fn serve(dirs: &Dirs, cwd: &Path, env: &[(&str, &str)]) -> Vec<Value> {
    let mut child =
        dirs.marv(&["serve", "--port", "0"], &dirs.at("proj"), env).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let _running = Running(child);
    let port = serde_json::from_str::<Value>(&line).unwrap()["port"].as_u64().unwrap() as u16;
    let token = std::fs::read_to_string(dirs.at("config/serve-token")).unwrap().trim().to_string();
    let send = |method: &str, path: &str, body: Value| {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let body = body.to_string();
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n",
            body.len()
        );
        write!(stream, "{head}Connection: close\r\n\r\n{body}").unwrap();
        stream
    };
    let call = |path: &str, body: Value| {
        let mut out = String::new();
        send("POST", path, body).read_to_string(&mut out).unwrap();
        serde_json::from_str::<Value>(out.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let created = call("/sessions", json!({"cwd": cwd}));
    let id = created["id"].as_str().unwrap_or_else(|| panic!("{created}")).to_string();
    let stream = send("GET", &format!("/sessions/{id}/events"), json!({}));
    call(&format!("/sessions/{id}/messages"), json!({"text": "go"}));
    let mut events = Vec::new();
    for line in BufReader::new(stream).lines().map_while(Result::ok) {
        let Some(event) = line.strip_prefix("data: ").and_then(|d| serde_json::from_str::<Value>(d).ok()) else { continue };
        if event["type"] == "approval_request" {
            call(&format!("/sessions/{id}/approvals/{}", event["id"].as_str().unwrap()), json!({"decision": "yes"}));
        }
        let done = event["type"] == "result";
        events.push(event);
        if done {
            return events;
        }
    }
    panic!("no result: {events:?}");
}

fn asked(events: &[Value]) -> Vec<&Value> {
    events.iter().filter(|e| e["type"] == "approval_request").collect()
}

/// The first chat request's tools, by name.
fn offered(fake: &FakeServer) -> Vec<Value> {
    let requests = fake.requests();
    let first = requests.iter().find(|r| r.method == "POST").expect("a request");
    serde_json::from_str::<Value>(&first.body).unwrap()["tools"].as_array().unwrap().clone()
}

fn tool<'a>(tools: &'a [Value], name: &str) -> Option<&'a Value> {
    tools.iter().find(|t| t["function"]["name"] == name)
}

const ENTRIES: [&str; 3] = ["-p", "acp", "serve"];

fn run(entry: &str, dirs: &Dirs, cwd: &Path, env: &[(&str, &str)]) {
    match entry {
        "-p" => drop(headless(dirs, cwd, env)),
        "acp" => drop(acp(dirs, cwd, env)),
        _ => drop(serve(dirs, cwd, env)),
    }
}

/// #361, one entry point after another.
#[test]
fn a_plugins_mcp_server_and_the_configs_databases_are_offered() {
    let dirs = Dirs::new("offered");
    let plugin = dirs.at("kit");
    std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    std::fs::write(plugin.join(".claude-plugin/plugin.json"), r#"{"name": "kit", "version": "1.0.0"}"#).unwrap();
    std::fs::write(plugin.join("server.sh"), MCP).unwrap();
    let server = json!({"mcpServers": {"kit-docs": {"command": "sh", "args": ["${CLAUDE_PLUGIN_ROOT}/server.sh"]}}});
    std::fs::write(plugin.join(".mcp.json"), server.to_string()).unwrap();
    let off = [("MARV_GITHUB", "off")];
    let added = dirs.marv(&["plugin", "add", plugin.to_str().unwrap(), "--yes"], &dirs.at("proj"), &off).output().unwrap();
    assert!(added.status.success(), "{}", String::from_utf8_lossy(&added.stderr));
    for entry in ENTRIES {
        let fake = FakeServer::start(vec![reply(json!({"text": "Done."}))], Vec::new()).unwrap();
        dirs.configure(&fake, json!({"databases": {"app": "sqlite:/nowhere/app.db"}}));
        run(entry, &dirs, &dirs.at("proj"), &off);
        let tools = offered(&fake);
        assert!(tool(&tools, "mcp__kit-docs__lookup").is_some(), "{entry}: no MCP tool: {tools:?}");
        let db = tool(&tools, "db").unwrap_or_else(|| panic!("{entry}: no db tool"));
        assert!(db.to_string().contains("app"), "{entry}: {db}");
    }
}

/// With gh signed in, the github tool is offered everywhere.
#[test]
fn github_is_offered_where_gh_is_signed_in() {
    let dirs = Dirs::new("github");
    marv_tools::github::fake::install_fake_gh(&dirs.at("bin"));
    for entry in ENTRIES {
        let fake = FakeServer::start(vec![reply(json!({"text": "Done."}))], Vec::new()).unwrap();
        dirs.configure(&fake, json!({}));
        run(entry, &dirs, &dirs.at("proj"), &[("FAKE_GH_LOGGED_IN", "1")]);
        assert!(tool(&offered(&fake), "github").is_some(), "{entry}: no github tool");
    }
}

/// The next start doesn't wait for GitHub: gh's last yes is enough (here gh never answers, and has no hosts.yml).
#[test]
fn a_github_login_seen_before_is_offered_at_once() {
    let dirs = Dirs::new("github-again");
    marv_tools::github::fake::install_fake_gh(&dirs.at("bin"));
    for (hang, entry) in [(false, "-p")].into_iter().chain(ENTRIES.map(|e| (true, e))) {
        let fake = FakeServer::start(vec![reply(json!({"text": "Done."}))], Vec::new()).unwrap();
        dirs.configure(&fake, json!({}));
        let env: &[(&str, &str)] = if hang { &[("FAKE_GH_HANG", "1")] } else { &[("FAKE_GH_LOGGED_IN", "1")] };
        run(entry, &dirs, &dirs.at("proj"), env);
        assert!(tool(&offered(&fake), "github").is_some(), "{entry}: no github tool");
    }
}

/// A command on the host is asked of the person at the other end, each time, and runs on their yes, even in yolo. `marv
/// -p` refuses it before anything is asked.
#[test]
fn a_host_command_asks_the_person_at_the_other_end() {
    let dirs = Dirs::new("host");
    let on_host = |id: &str| {
        let arguments = json!({"command": "echo made > on-host", "sandbox": false});
        reply(json!({"tool_calls": [{"id": id, "name": "bash", "arguments": arguments}]}))
    };
    let proj = dirs.at("proj");
    let off = [("MARV_GITHUB", "off")];
    for entry in ENTRIES {
        let fake = FakeServer::start(vec![on_host("c1"), on_host("c2"), reply(json!({"text": "Done."}))], Vec::new()).unwrap();
        dirs.configure(&fake, json!({"yolo": true, "checkpoints": false}));
        let _ = std::fs::remove_file(proj.join("on-host"));
        let asks = match entry {
            "-p" => {
                headless(&dirs, &proj, &off);
                0
            }
            "acp" => acp(&dirs, &proj, &off).iter().filter(|q| q["options"].as_array().unwrap().len() == 2).count(),
            _ => asked(&serve(&dirs, &proj, &off)).iter().filter(|a| a["door"] == "host" && a["once"] == true).count(),
        };
        assert_eq!((asks, proj.join("on-host").exists()), if entry == "-p" { (0, false) } else { (2, true) }, "{entry}");
    }
}

/// `MARV_TAINTED=1` (a worker started from a conversation that held outside text): a served session starts tainted, so
/// its egress asks every time.
#[test]
fn a_server_started_tainted_serves_tainted_sessions() {
    let dirs = Dirs::new("tainted");
    let fetch = json!({"tool_calls": [{"id": "c", "name": "web_fetch", "arguments": {"url": "https://nowhere.invalid/"}}]});
    for (env, must_ask) in [(vec![("MARV_GITHUB", "off"), ("MARV_TAINTED", "1")], true), (vec![("MARV_GITHUB", "off")], false)] {
        let fake = FakeServer::start(vec![reply(fetch.clone()), reply(json!({"text": "Done."}))], Vec::new()).unwrap();
        dirs.configure(&fake, json!({}));
        let events = serve(&dirs, &dirs.at("proj"), &env);
        assert_eq!(asked(&events)[0]["must_ask"], must_ask, "{events:?}");
    }
}

/// A folder above the home folder: a session starts there with yolo off, as in the TUI and an editor, so every change
/// asks. It used to be a 400 no client could do anything about.
#[test]
fn above_home_a_served_session_asks_before_every_change() {
    let dirs = Dirs::new("above");
    let write = json!({"tool_calls": [{"id": "c", "name": "write_file", "arguments": {"path": "new.txt", "content": "x\n"}}]});
    let fake = FakeServer::start(vec![reply(write), reply(json!({"text": "Done."}))], Vec::new()).unwrap();
    dirs.configure(&fake, json!({"yolo": true, "checkpoints": false}));
    let events = serve(&dirs, &dirs.at("users"), &[("MARV_GITHUB", "off")]);
    assert_eq!(asked(&events).iter().map(|a| &a["tool"]).collect::<Vec<_>>(), ["write_file"], "{events:?}");
    assert!(dirs.at("users/new.txt").exists());
}

/// `approveSandboxed` with yolo off: a sandboxed command runs unasked wherever a person would be asked, and an edit
/// still asks. `marv -p`'s flags stay its contract: refused there.
#[test]
fn approve_sandboxed_reaches_acp_and_serve_but_not_headless() {
    if !marv_sandbox::backend().available() {
        eprintln!("skipped: no sandbox here");
        return;
    }
    let dirs = Dirs::new("sandboxed");
    let calls =
        |id: &str, name: &str, arguments: Value| reply(json!({"tool_calls": [{"id": id, "name": name, "arguments": arguments}]}));
    let off = [("MARV_GITHUB", "off")];
    for entry in ENTRIES {
        let script = vec![
            calls("c1", "bash", json!({"command": "touch made-here"})),
            calls("c2", "write_file", json!({"path": "asked.txt", "content": "x\n"})),
            reply(json!({"text": "Done."})),
        ];
        let fake = FakeServer::start(script, Vec::new()).unwrap();
        dirs.configure(&fake, json!({"yolo": false, "approveSandboxed": "auto", "checkpoints": false}));
        let proj = dirs.at("proj");
        for made in ["made-here", "asked.txt"] {
            let _ = std::fs::remove_file(proj.join(made));
        }
        match entry {
            "-p" => {
                headless(&dirs, &proj, &off);
                assert!(!proj.join("made-here").exists(), "nobody approved it");
                continue;
            }
            "acp" => {
                let kinds: Vec<Value> = acp(&dirs, &proj, &off).iter().map(|q| q["toolCall"]["kind"].clone()).collect();
                assert_eq!(kinds, ["edit"]);
            }
            _ => {
                let events = serve(&dirs, &proj, &off);
                assert_eq!(asked(&events).iter().map(|a| &a["tool"]).collect::<Vec<_>>(), ["write_file"], "{events:?}");
            }
        }
        assert!(proj.join("made-here").exists(), "{entry}");
    }
}
