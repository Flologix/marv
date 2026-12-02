//! `marv -p` and the model's questions (#305, `ask_user`): nobody is there to answer, so without `--answers` the call
//! is refused at once with a readable error (the run goes on, the model decides itself), and with `--answers <file>`
//! each question is answered from the file by its text. Nothing ever waits for a person.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use marv_oracle::script::Reply;
use marv_oracle::server::FakeServer;
use serde_json::{Value, json};

struct Dirs(PathBuf);

impl Dirs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("marv-ask-{tag}-{}", std::process::id()));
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

fn ask_call() -> Reply {
    serde_json::from_value(json!({"tool_calls": [{"id": "c1", "name": "ask_user", "arguments": {"questions": [
        {"question": "Which database?", "header": "Database", "options": [
            {"label": "Postgres", "description": "a server"}, {"label": "SQLite", "description": "a file"}]}
    ]}}]}))
    .unwrap()
}

/// Runs `marv -p` against a fake provider that asks once, then answers; returns the output and the requests' bodies.
fn run(dirs: &Dirs, extra: &[&str]) -> (Output, Vec<Value>) {
    let replies: Vec<Reply> = vec![ask_call(), serde_json::from_value(json!({"text": "Done."})).unwrap()];
    let server = FakeServer::start(replies, Vec::new()).unwrap();
    let settings = Value::Object(marv_oracle::runner::default_config(&server.base_url()));
    std::fs::write(dirs.path().join("config/config.json"), settings.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_marv"))
        .args(["-p", "set up storage", "--output", "json"])
        .args(extra)
        .current_dir(dirs.path().join("proj"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dirs.path().join("home"))
        .env("MARV_CONFIG_DIR", dirs.path().join("config"))
        .env("XDG_RUNTIME_DIR", dirs.path().join("run"))
        .env("MARV_GITHUB", "off")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let bodies = server
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .map(|r| serde_json::from_str::<Value>(&r.body).unwrap())
        .collect();
    (out, bodies)
}

/// The tool result the second request carries back to the model.
fn tool_result(bodies: &[Value]) -> String {
    let messages = bodies[1]["messages"].as_array().unwrap();
    let tool = messages.iter().find(|m| m["role"] == "tool").expect("a tool result");
    tool["content"].as_str().map(String::from).unwrap_or_else(|| tool["content"].to_string())
}

#[test]
fn without_answers_the_question_is_refused_at_once_and_the_run_goes_on() {
    let dirs = Dirs::new("refused");
    let (out, bodies) = run(&dirs, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(bodies.len(), 2);
    let offered: Vec<&str> =
        bodies[0]["tools"].as_array().unwrap().iter().filter_map(|t| t["function"]["name"].as_str()).collect();
    assert!(offered.contains(&"ask_user"), "{offered:?}");
    let result = tool_result(&bodies);
    assert!(result.contains(marv_tools::ask_user::NO_ONE_TO_ASK), "{result}");
    assert!(result.contains("--answers"), "{result}");
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["reply"], "Done.");
    assert!(json.get("refused").is_none(), "a refused question isn't an approval it couldn't get: {json}");
}

#[test]
fn answers_come_from_the_file_by_question_text() {
    let dirs = Dirs::new("answered");
    let file = dirs.path().join("answers.json");
    std::fs::write(&file, json!({"Which database?": "SQLite"}).to_string()).unwrap();
    let (out, bodies) = run(&dirs, &["--answers", file.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let result = tool_result(&bodies);
    assert!(result.contains("The user answered:\n- Which database? → SQLite"), "{result}");
    // The person's own words: not fenced as outside data.
    assert!(!result.contains("<untrusted"), "{result}");

    // A file without that question: refused like no file, naming the question.
    let other = dirs.path().join("other.json");
    std::fs::write(&other, json!({"Which colour?": ["red", "blue"]}).to_string()).unwrap();
    let (out, bodies) = run(&dirs, &["--answers", other.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let result = tool_result(&bodies);
    assert!(result.contains("has no answer for \"Which database?\""), "{result}");
}

#[test]
fn a_bad_answers_file_stops_before_anything_runs() {
    let dirs = Dirs::new("bad");
    let file = dirs.path().join("answers.json");
    std::fs::write(&file, "[1, 2]").unwrap();
    let (out, bodies) = run(&dirs, &["--answers", file.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("expected a JSON object"), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(bodies.is_empty(), "nothing was sent");
}
