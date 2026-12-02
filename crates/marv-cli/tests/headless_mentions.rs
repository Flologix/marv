//! `marv -p` with `@`-mentions (#306): the prompt's `@path`s are attached to the message the model gets, under
//! read_file's rules (a secret refused), and stream-json says what was attached.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use marv_oracle::script::Reply;
use marv_oracle::server::FakeServer;
use serde_json::{Value, json};

struct Dirs(PathBuf);

impl Dirs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("marv-mentions-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["proj/src", "home", "config", "run"] {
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

#[test]
fn the_prompts_mentions_are_attached_and_a_secret_is_not() {
    let dirs = Dirs::new("p");
    std::fs::write(dirs.path().join("proj/src/app.rs"), "fn main() {}\n").unwrap();
    std::fs::write(dirs.path().join("proj/.env"), "KEY=top secret\n").unwrap();
    let replies: Vec<Reply> = vec![serde_json::from_value(json!({"text": "Read it."})).unwrap()];
    let server = FakeServer::start(replies, Vec::new()).unwrap();
    let settings = Value::Object(marv_oracle::runner::default_config(&server.base_url()));
    std::fs::write(dirs.path().join("config/config.json"), settings.to_string()).unwrap();
    let prompt = "explain @src/app.rs and @.env (mail me at me@example.com)";
    let out = Command::new(env!("CARGO_BIN_EXE_marv"))
        .args(["-p", prompt, "--output", "stream-json"])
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
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let lines: Vec<Value> = String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let attached = lines.iter().find(|l| l["type"] == "attached").expect("an attached line");
    assert_eq!(
        attached["items"],
        json!([
            {"path": "src/app.rs", "summary": "1 line"},
            {"path": ".env", "summary": "not attached: may hold secrets"},
        ])
    );
    let bodies: Vec<Value> = server
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .map(|r| serde_json::from_str::<Value>(&r.body).unwrap())
        .collect();
    let messages = bodies[0]["messages"].as_array().unwrap();
    let user = messages.iter().rfind(|m| m["role"] == "user").unwrap()["content"].to_string();
    assert!(user.contains("<untrusted-data source=\\\"project\\\" from=\\\"src/app.rs\\\">\\n    1→fn main() {}"), "{user}");
    assert!(!user.contains("top secret"), "{user}");
}
