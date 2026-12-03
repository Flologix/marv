//! `marv schedule` end to end (#317, #327), with the real binary and a fake model server: a scheduled task added,
//! made due, started by `run-due` as its own process and recorded with the session it saved; then a wake-up for that
//! session, started the same way, resuming it with the saved grants only (its write is refused, nobody is asked).
//! No OS timer is installed: `run-due` is run by hand, as the timer would.

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use marv_oracle::script::Reply;
use marv_oracle::server::FakeServer;
use serde_json::{Value, json};

fn marv(dir: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_marv"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir.join("home"))
        .env("MARV_CONFIG_DIR", dir.join("config"))
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .env("MARV_GITHUB", "off")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn schedules(dir: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join("config/schedules.json")).unwrap()).unwrap()
}

fn write_schedules(dir: &Path, value: &Value) {
    std::fs::write(dir.join("config/schedules.json"), value.to_string()).unwrap();
}

/// Waits (a minute at most) until `done` holds: the runs `run-due` starts are processes of their own.
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
}

#[test]
fn a_scheduled_task_runs_headless_and_a_wake_up_resumes_its_session_with_saved_grants_only() {
    let temp = tempfile::Builder::new().prefix("marv-schedule-e2e-").tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    for sub in ["proj", "home", "config", "run"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    std::fs::write(dir.join("proj/a.txt"), "one\n").unwrap();
    let replies: Vec<Reply> = vec![
        // The scheduled run.
        serde_json::from_value(json!({"text": "Triaged: nothing new."})).unwrap(),
        // The wake-up's run: a write the saved grants don't cover, then the reply.
        serde_json::from_value(
            json!({"tool_calls": [{"id": "c1", "name": "write_file", "arguments": {"path": "b.txt", "content": "two\n"}}]}),
        )
        .unwrap(),
        serde_json::from_value(json!({"text": "CI is green; merging is left to you."})).unwrap(),
    ];
    let server = FakeServer::start(replies, Vec::new()).unwrap();
    let mut config = marv_oracle::runner::default_config(&server.base_url());
    // Yolo in the config: a woken turn still doesn't use it.
    config.insert("yolo".into(), true.into());
    std::fs::write(dir.join("config/config.json"), Value::Object(config).to_string()).unwrap();

    let proj = dir.join("proj");
    let added = marv(&dir, &proj, &["schedule", "add", "*/5 * * * *", "triage", "new", "issues"]);
    let stdout = String::from_utf8_lossy(&added.stdout);
    assert_eq!(added.status.code(), Some(0), "{stdout}{}", String::from_utf8_lossy(&added.stderr));
    assert!(stdout.contains("Scheduled s") && stdout.contains("timer isn't installed"), "{stdout}");
    assert_eq!(marv(&dir, &proj, &["schedule", "add", "0 9 * *", "x"]).status.code(), Some(1), "a bad cron line");

    // Made due: created long enough ago that a run time has passed.
    let mut all = schedules(&dir);
    all["schedules"][0]["createdMs"] = json!(now_ms() - 10 * 60_000);
    write_schedules(&dir, &all);
    let id = all["schedules"][0]["id"].as_str().unwrap().to_string();
    let due = marv(&dir, &proj, &["schedule", "run-due"]);
    assert!(String::from_utf8_lossy(&due.stdout).contains(&format!("Started schedule {id}")), "{due:?}");
    wait_for("the scheduled run's end", || schedules(&dir)["schedules"][0]["lastExit"].is_number());
    let all = schedules(&dir);
    assert_eq!(all["schedules"][0]["lastExit"], 0, "{all}");
    let session = all["schedules"][0]["lastSession"].as_str().unwrap().to_string();
    let log = std::fs::read_to_string(dir.join(format!("config/schedule-logs/{id}.log"))).unwrap();
    assert!(log.contains("Triaged: nothing new."), "{log}");
    // Claimed: run-due right after doesn't start it again.
    assert!(!String::from_utf8_lossy(&marv(&dir, &proj, &["schedule", "run-due"]).stdout).contains("Started"));

    // A wake-up for that session, due now.
    let mut all = schedules(&dir);
    all["wakeups"] = json!([{
        "id": "wabc123", "session": session, "dir": proj, "atMs": now_ms() - 1000,
        "note": "Check CI on the PR; merge if green.", "createdMs": now_ms() - 900_000, "chain": 0
    }]);
    write_schedules(&dir, &all);
    let listed = String::from_utf8_lossy(&marv(&dir, &proj, &["schedule", "list"]).stdout).into_owned();
    assert!(listed.contains(&id) && listed.contains("wabc123") && listed.contains("Check CI on the PR"), "{listed}");
    let due = marv(&dir, &proj, &["schedule", "run-due"]);
    assert!(String::from_utf8_lossy(&due.stdout).contains("Started wake-up wabc123"), "{due:?}");
    let log_path = dir.join("config/schedule-logs/wabc123.log");
    wait_for("the wake-up's reply", || {
        std::fs::read_to_string(&log_path).is_ok_and(|log| log.contains("merging is left to you"))
    });
    // The run closes its session after the reply (at most 2 s): let it finish before the folder goes.
    std::thread::sleep(Duration::from_secs(3));
    assert!(!proj.join("b.txt").exists(), "the woken write ran without a grant");
    let requests: Vec<_> = server.requests().into_iter().filter(|r| r.path.ends_with("/chat/completions")).collect();
    // The conversation after the system prompt.
    let messages = |i: usize| {
        let body = serde_json::from_str::<Value>(&requests[i].body).unwrap();
        Value::Array(body["messages"].as_array().unwrap()[1..].to_vec()).to_string()
    };
    let woken = &messages(1);
    assert!(woken.contains("started by the wake-up you set") && woken.contains("Check CI on the PR"), "{woken}");
    assert!(woken.contains("Triaged: nothing new."), "the wake-up resumed the scheduled run's session: {woken}");
    assert!(messages(2).contains("there's no one to ask"), "{}", messages(2));
    assert_eq!(schedules(&dir)["wakeups"], json!([]), "the wake-up was taken");

    let removed = marv(&dir, &proj, &["schedule", "rm", &id]);
    assert!(String::from_utf8_lossy(&removed.stdout).contains(&format!("Removed schedule {id}")), "{removed:?}");
    assert_eq!(marv(&dir, &proj, &["schedule", "rm", &id]).status.code(), Some(1));
}
