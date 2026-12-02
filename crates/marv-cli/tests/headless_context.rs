//! `marv -p --output json` puts `/context`'s breakdown in its usage block (`usage.context`, #311), for Marv OS to show
//! what fills each chat's window.

use std::process::{Command, Stdio};

use marv_oracle::script::Reply;
use marv_oracle::server::FakeServer;
use serde_json::{Value, json};

#[test]
fn json_output_carries_the_context_breakdown() {
    let dir = std::env::temp_dir().join(format!("marv-context-json-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for sub in ["proj", "home", "config", "run"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    let dir = dir.canonicalize().unwrap();
    std::fs::write(dir.join("proj/a.txt"), "a line of text\n".repeat(200)).unwrap();
    let usage = json!({"prompt_tokens": 4000, "completion_tokens": 10});
    let replies: Vec<Reply> = vec![
        serde_json::from_value(
            json!({"tool_calls": [{"id": "c1", "name": "read_file", "arguments": {"path": "a.txt"}}], "usage": usage}),
        )
        .unwrap(),
        serde_json::from_value(json!({"text": "Done.", "usage": usage})).unwrap(),
    ];
    let server = FakeServer::start(replies, Vec::new()).unwrap();
    let settings = Value::Object(marv_oracle::runner::default_config(&server.base_url()));
    std::fs::write(dir.join("config/config.json"), settings.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_marv"))
        .args(["-p", "read a.txt", "--output", "json"])
        .current_dir(dir.join("proj"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir.join("home"))
        .env("MARV_CONFIG_DIR", dir.join("config"))
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .env("MARV_GITHUB", "off")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    let context = &result["usage"]["context"];
    let kinds: Vec<&str> = context["categories"].as_array().unwrap().iter().map(|c| c["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["system", "tools", "mcp", "messages"], "{context}");
    let total: u64 = context["categories"].as_array().unwrap().iter().map(|c| c["tokens"].as_u64().unwrap()).sum();
    assert_eq!(context["total"].as_u64(), Some(total));
    assert_eq!(context["reported"].as_u64(), Some(4010));
    assert!(context["categories"][1]["tokens"].as_u64().unwrap() > 0, "built-in tools: {context}");
    assert!(
        context["largest"].as_array().unwrap().iter().any(|i| i["label"] == "read_file a.txt"),
        "the file read is among the largest items: {context}"
    );
}
