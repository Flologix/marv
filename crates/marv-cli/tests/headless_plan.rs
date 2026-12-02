//! `marv -p --mode plan` (#303): the run is offered only reading tools and `exit_plan`, the plan the model hands in is
//! the result's `plan` (JSON and stream-json), nothing is carried out, and it exits 0.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use marv_oracle::script::Reply;
use marv_oracle::server::FakeServer;
use serde_json::{Value, json};

const PLAN: &str = "Add a greeting.\n\n1. Write hello.txt\n2. Check it";

struct Dirs(PathBuf);

impl Dirs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("marv-plan-{tag}-{}", std::process::id()));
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

fn run(dirs: &Dirs, output: &str) -> (Output, Vec<Value>) {
    let replies: Vec<Reply> = vec![
        // A write it isn't offered (it's refused as unknown), then the plan, then the one-line end.
        serde_json::from_value(
            json!({"tool_calls": [{"id": "c0", "name": "write_file", "arguments": {"path": "hello.txt", "content": "hi"}}]}),
        )
        .unwrap(),
        serde_json::from_value(json!({"tool_calls": [{"id": "c1", "name": "exit_plan", "arguments": {"plan": PLAN}}]})).unwrap(),
        serde_json::from_value(json!({"text": "Plan handed in."})).unwrap(),
    ];
    let server = FakeServer::start(replies, Vec::new()).unwrap();
    let settings = Value::Object(marv_oracle::runner::default_config(&server.base_url()));
    std::fs::write(dirs.path().join("config/config.json"), settings.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_marv"))
        .args(["-p", "add a greeting", "--mode", "plan", "--output", output])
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

#[test]
fn the_plan_is_the_result_and_nothing_runs() {
    let dirs = Dirs::new("json");
    let (out, bodies) = run(&dirs, "json");
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["plan"], PLAN, "{json}");
    assert_eq!(json["reply"], "Plan handed in.");
    assert!(!dirs.path().join("proj/hello.txt").exists(), "nothing was written");
    let offered: Vec<&str> =
        bodies[0]["tools"].as_array().unwrap().iter().filter_map(|t| t["function"]["name"].as_str()).collect();
    assert!(offered.contains(&"exit_plan") && offered.contains(&"read_file"), "{offered:?}");
    for gone in ["write_file", "edit_file", "bash", "memory", "agent", "process"] {
        assert!(!offered.contains(&gone), "{gone} offered in plan mode: {offered:?}");
    }
    // Every request of the run sends the same tools (one mode, one cached prefix).
    assert!(bodies.windows(2).all(|w| w[0]["tools"] == w[1]["tools"]));
}

#[test]
fn stream_json_ends_with_the_plan_too() {
    let dirs = Dirs::new("stream");
    let (out, _) = run(&dirs, "stream-json");
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let last: Value = serde_json::from_str(String::from_utf8_lossy(&out.stdout).lines().last().unwrap()).unwrap();
    assert_eq!(last["type"], "result");
    assert_eq!(last["plan"], PLAN);
}
