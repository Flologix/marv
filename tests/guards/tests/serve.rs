//! `docs/SECURITY.md`, "The session server (`marv serve`, #315)": the real binary on an ephemeral port. Every request
//! needs the token from the 0600 file in the config folder; a browser page's `Origin` and a `Host` that isn't loopback
//! are refused even with the token; and an address other machines can reach needs `--allow-remote`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use marv_guards::TempDir;

struct Server {
    child: Child,
    port: u16,
    token: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(dir: &TempDir, args: &[&str]) -> Command {
    let bin = marv_oracle::binary();
    assert!(bin.exists(), "no marv binary at {} (cargo build -p marv-cli, or set MARV_ORACLE_BIN)", bin.display());
    for sub in ["config", "home"] {
        std::fs::create_dir_all(dir.path().join(sub)).unwrap();
    }
    let mut cmd = Command::new(bin);
    cmd.arg("serve")
        .args(args)
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir.path().join("home"))
        .env("MARV_CONFIG_DIR", dir.path().join("config"))
        .stdin(Stdio::null());
    cmd
}

fn start(dir: &TempDir) -> Server {
    start_with(dir, &[])
}

fn start_with(dir: &TempDir, more: &[&str]) -> Server {
    let mut child =
        command(dir, &[&["--port", "0"], more].concat()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let listening: serde_json::Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
    let port = listening["port"].as_u64().unwrap() as u16;
    let token = std::fs::read_to_string(dir.path().join("config/serve-token")).unwrap().trim().to_string();
    Server { child, port, token }
}

/// One JSON call with the token; the response's body.
fn call(server: &Server, path: &str, body: serde_json::Value) -> serde_json::Value {
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let body = body.to_string();
    let (host, auth) = (format!("127.0.0.1:{}", server.port), &server.token);
    let head = format!("POST {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {auth}\r\nConnection: close");
    write!(stream, "{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).unwrap();
    serde_json::from_str(out.split_once("\r\n\r\n").unwrap().1).unwrap()
}

/// One request with exactly these headers; the response's status.
fn status(port: u16, method: &str, path: &str, headers: &[(&str, &str)]) -> u16 {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut head = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: 2\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    stream.write_all(format!("{head}\r\n{{}}").as_bytes()).unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).unwrap();
    out.split_whitespace().nth(1).unwrap().parse().unwrap()
}

/// **A token on every request**, from a file only its owner can read.
///
/// Proven: made `handle` skip `guard::token_matches` → the 401s became 200s and this test failed.
#[test]
fn every_request_needs_the_token() {
    let dir = TempDir::new("serve-token");
    let server = start(&dir);
    let host = format!("127.0.0.1:{}", server.port);
    assert_eq!(status(server.port, "GET", "/sessions", &[("Host", &host)]), 401);
    assert_eq!(status(server.port, "POST", "/sessions", &[("Host", &host)]), 401, "nothing is created without it");
    assert_eq!(status(server.port, "GET", "/sessions", &[("Host", &host), ("Authorization", "Bearer 00")]), 401);
    let auth = format!("Bearer {}", server.token);
    assert_eq!(status(server.port, "GET", "/sessions", &[("Host", &host), ("Authorization", &auth)]), 200);
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(dir.path().join("config/serve-token")).unwrap().permissions());
    assert_eq!(mode & 0o077, 0, "only its owner reads the token");
}

/// **No browser page drives it, and no DNS rebinding**: an `Origin` not listed with `--allow-origin`, or a `Host`
/// that isn't loopback, is refused even with the right token.
///
/// Proven: made `guard::origin_allowed` and `guard::host_allowed` return true → the 403s became 200s and this test
/// failed.
#[test]
fn a_web_page_or_a_foreign_host_is_refused() {
    let dir = TempDir::new("serve-origin");
    let server = start(&dir);
    let host = format!("127.0.0.1:{}", server.port);
    let auth = format!("Bearer {}", server.token);
    for origin in ["https://evil.example", "null", "http://localhost:3000"] {
        let headers = [("Host", host.as_str()), ("Authorization", auth.as_str()), ("Origin", origin)];
        assert_eq!(status(server.port, "GET", "/sessions", &headers), 403, "{origin}");
        assert_eq!(status(server.port, "POST", "/sessions", &headers), 403, "{origin}");
    }
    for name in ["evil.example", "evil.example:1", "attacker.test"] {
        assert_eq!(status(server.port, "GET", "/sessions", &[("Host", name), ("Authorization", &auth)]), 403, "{name}");
    }
}

/// **Loopback unless asked**: `--host` other machines can reach is refused without `--allow-remote`.
///
/// Proven: made `guard::bind_refusal` return None → the server started on 0.0.0.0 and this test failed.
#[test]
fn a_reachable_address_needs_allow_remote() {
    let dir = TempDir::new("serve-bind");
    for host in ["0.0.0.0", "::"] {
        let mut child =
            command(&dir, &["--host", host, "--port", "0"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        // Refused, it exits at once; listening, it would run until killed.
        let until = std::time::Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() > until {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut stdout = String::new();
        let mut stderr = String::new();
        child.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
        child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
        assert_eq!(status.and_then(|s| s.code()), Some(1), "{host}: it listened ({stdout})");
        assert!(stderr.contains("--allow-remote"), "{host}: {stderr}");
        assert!(stdout.is_empty(), "{host}: it never listened");
    }
}

/// **A served session's host door opens only for a person's yes**: the clients are asked, in yolo too, and with nobody
/// answering the command doesn't run.
///
/// Proven: made `live::ServeApprover` answer `Yes` when its wait ran out → the command ran and this test failed.
#[test]
fn a_host_command_nobody_approves_never_runs() {
    let dir = TempDir::new("serve-host");
    let command = serde_json::json!({"command": "echo made > on-host", "sandbox": false});
    let on_host = serde_json::json!({"tool_calls": [{"id": "c", "name": "bash", "arguments": command}]});
    let replies = [on_host, serde_json::json!({"text": "Done."})].map(|r| serde_json::from_value(r).unwrap());
    let fake = marv_oracle::server::FakeServer::start(replies.into(), Vec::new()).unwrap();
    let mut settings = marv_oracle::runner::default_config(&fake.base_url());
    settings.insert("yolo".into(), true.into());
    dir.write("config/config.json", &serde_json::Value::Object(settings).to_string());
    dir.write("proj/a.txt", "a");
    let server = start_with(&dir, &["--approval-timeout", "1"]);
    let created = call(&server, "/sessions", serde_json::json!({"cwd": dir.path().join("proj")}));
    let id = created["id"].as_str().unwrap_or_else(|| panic!("{created}"));
    call(&server, &format!("/sessions/{id}/messages"), serde_json::json!({"text": "go"}));
    let until = std::time::Instant::now() + Duration::from_secs(60);
    let told = loop {
        let chats: Vec<String> = fake.requests().into_iter().filter(|r| r.method == "POST").map(|r| r.body).collect();
        if let [_, second] = &chats[..] {
            break second.clone();
        }
        assert!(std::time::Instant::now() < until, "the turn went on without an answer");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!dir.path().join("proj/on-host").exists(), "{told}");
}

/// **Nothing over the API widens what runs unasked**: yolo, the sandbox and `approveSandboxed` come from the person's
/// config, so a client can't set them on a session, new or live.
///
/// Proven: gave `controls::Settings` a `yolo` it passed to `configure` → its 400 became a 200 and this test failed.
#[test]
fn no_setting_over_the_api_widens_what_runs_unasked() {
    let dir = TempDir::new("serve-settings");
    dir.write("proj/a.txt", "a");
    let settings = marv_oracle::runner::default_config("http://127.0.0.1:1/v1");
    dir.write("config/config.json", &serde_json::Value::Object(settings).to_string());
    let server = start(&dir);
    let cwd = dir.path().join("proj");
    let created = call(&server, "/sessions", serde_json::json!({"cwd": cwd}));
    let id = created["id"].as_str().unwrap_or_else(|| panic!("{created}"));
    for (name, value) in [("yolo", true), ("sandbox", false), ("approve_sandboxed", true), ("approveSandboxed", true)] {
        let refused = call(&server, &format!("/sessions/{id}/settings"), serde_json::json!({ name: value }));
        assert!(refused["error"].as_str().is_some_and(|e| e.contains("unknown field")), "{name}: {refused}");
        let refused = call(&server, "/sessions", serde_json::json!({ "cwd": cwd, name: value }));
        assert!(refused["error"].as_str().is_some_and(|e| e.contains("unknown field")), "{name}: {refused}");
    }
}
