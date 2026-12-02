//! `wait` (#323) against real local things where it can: a listening socket, a local HTTP server, files appearing,
//! a sandboxed command, a fake process host and a fake gh.

use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use marv_core::ToolCall;

use super::*;
use crate::github::fake::install_fake_gh;
use crate::registry::{ToolRef, run_tool};
use crate::test_support::{TempDir, git};
use crate::types::{Doors, ProcessHost, ProcessInfo, StartResult};
use crate::web::test_server::{Response, TestServer};

fn input(value: Value) -> WaitInput {
    let input: WaitInput = serde_json::from_value(value).unwrap();
    Wait::default().check(&input).unwrap();
    input
}

async fn wait(value: Value, ctx: &ToolContext) -> ToolOutput {
    Wait::default().run(&input(value), ctx).await.unwrap()
}

fn ctx(root: &std::path::Path) -> ToolContext {
    ToolContext::new(root)
}

#[tokio::test]
async fn a_port_something_listens_on_fires_and_a_free_one_times_out() {
    let dir = TempDir::new("wait-port");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let out = wait(json!({"conditions": [{"type": "port", "port": port}], "timeout_s": 5}), &ctx(dir.path())).await;
    assert!(out.output.starts_with("After ") && out.output.contains(&format!(": port {port} is listening.")), "{}", out.output);
    drop(listener);
    // Free now (the kernel may keep it in TIME_WAIT, never LISTEN).
    let out = wait(json!({"conditions": [{"type": "port", "port": port}], "timeout_s": 1}), &ctx(dir.path())).await;
    assert!(out.output.starts_with("Timed out after"), "{}", out.output);
    assert!(out.output.contains(&format!("- port {port}")), "{}", out.output);
}

#[tokio::test]
async fn a_local_url_fires_on_its_status_and_reports_the_last_answer_on_timeout() {
    let dir = TempDir::new("wait-http");
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = hits.clone();
    // 503 twice (still starting), then 200.
    let server = TestServer::start(move |_| {
        if counted.fetch_add(1, Ordering::SeqCst) < 2 { Response::new(503, "starting") } else { Response::new(200, "ok") }
    })
    .await;
    let url = format!("http://localhost:{}/health", server.port);
    let out = wait(json!({"conditions": [{"type": "http", "url": url}], "timeout_s": 10}), &ctx(dir.path())).await;
    assert!(out.output.contains(&format!(": {url} answered 200.")), "{}", out.output);
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    let out = wait(json!({"conditions": [{"type": "http", "url": url, "status": 418}], "timeout_s": 2}), &ctx(dir.path())).await;
    assert!(out.output.contains("(last seen: ") && out.output.contains("last answered 200"), "{}", out.output);
}

#[tokio::test]
async fn a_file_that_appears_or_changes_fires() {
    let dir = TempDir::new("wait-file");
    let root = dir.path().to_path_buf();
    let later = root.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        std::fs::write(later.join("ready.txt"), "x").unwrap();
    });
    let out = wait(json!({"conditions": [{"type": "file", "path": "ready.txt"}], "timeout_s": 5}), &ctx(&root)).await;
    assert!(out.output.contains(": ready.txt exists."), "{}", out.output);
    let later = root.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        std::fs::write(later.join("ready.txt"), "longer now").unwrap();
    });
    let out =
        wait(json!({"conditions": [{"type": "file", "path": "ready.txt", "until": "changed"}], "timeout_s": 5}), &ctx(&root))
            .await;
    assert!(out.output.contains(": ready.txt changed."), "{}", out.output);
}

#[tokio::test]
async fn a_file_outside_the_project_is_refused() {
    let dir = TempDir::new("wait-outside");
    let out = wait(json!({"conditions": [{"type": "file", "path": "/etc/hostname"}], "timeout_s": 2}), &ctx(dir.path())).await;
    assert!(out.output.contains("can't be watched"), "{}", out.output);
}

/// A process host whose one process prints `lines` one at a time, then exits with `code` (when given).
struct Printing {
    lines: Vec<&'static str>,
    shown: AtomicUsize,
    code: Option<i32>,
}

impl Printing {
    fn info(&self) -> ProcessInfo {
        let done = self.shown.load(Ordering::SeqCst) >= self.lines.len();
        let exited = done && self.code.is_some();
        ProcessInfo {
            name: "dev".into(),
            command: "npm run dev".into(),
            network: false,
            state: if exited { ProcessState::Exited } else { ProcessState::Running },
            exit_code: if exited { self.code } else { None },
            ports: vec![],
            notes: vec![],
            started_at: 0,
        }
    }
}

#[async_trait]
impl ProcessHost for Printing {
    async fn start(&self, _: &str, _: Option<&str>, _: bool) -> Result<StartResult, ToolError> {
        unreachable!()
    }
    fn logs(&self, name: &str, _lines: usize) -> Result<String, ToolError> {
        if name != "dev" {
            return Err(ToolError::new(format!("No process named \"{name}\".")));
        }
        let n = (self.shown.fetch_add(1, Ordering::SeqCst) + 1).min(self.lines.len());
        Ok(self.lines[..n].join("\n"))
    }
    async fn stop(&self, _: &str) -> bool {
        false
    }
    fn list(&self) -> Vec<ProcessInfo> {
        vec![self.info()]
    }
}

#[tokio::test]
async fn a_process_line_fires_with_the_matching_lines_and_an_exit_ends_the_wait() {
    let dir = TempDir::new("wait-process");
    let mut c = ctx(dir.path());
    c.processes = Some(Arc::new(Printing {
        lines: vec!["compiling", "warning: x", "ready on :3000"],
        shown: AtomicUsize::new(0),
        code: None,
    }));
    let out = wait(json!({"conditions": [{"type": "process_output", "name": "dev", "pattern": "ready|listening"}]}), &c).await;
    assert!(out.output.contains(": dev printed a line matching /ready|listening/."), "{}", out.output);
    assert!(out.output.ends_with("\nready on :3000"), "{}", out.output);

    c.processes = Some(Arc::new(Printing { lines: vec!["boom", "Error: no db"], shown: AtomicUsize::new(0), code: Some(1) }));
    let out = wait(json!({"conditions": [{"type": "process_output", "name": "dev", "pattern": "ready"}]}), &c).await;
    assert!(out.output.contains(": dev exited (code 1) without printing"), "{}", out.output);
    assert!(out.output.ends_with("boom\nError: no db"), "{}", out.output);

    // An unknown process is refused before anything waits.
    let err = Wait::default()
        .run(&input(json!({"conditions": [{"type": "process_output", "name": "api", "pattern": "x"}]})), &c)
        .await
        .unwrap_err();
    assert!(err.0.contains("No process named \"api\""), "{err}");
    // Without processes at all (a subagent), too.
    let err = Wait::default()
        .run(&input(json!({"conditions": [{"type": "process_output", "name": "dev", "pattern": "x"}]})), &ctx(dir.path()))
        .await
        .unwrap_err();
    assert_eq!(err.0, NO_PROCESSES);
}

#[tokio::test]
async fn esc_stops_it_at_once() {
    let dir = TempDir::new("wait-stop");
    let c = ctx(dir.path());
    let cancel = c.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();
    });
    let started = Instant::now();
    let out = wait(json!({"conditions": [{"type": "file", "path": "never"}], "timeout_s": 60}), &c).await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(out.output.starts_with("Stopped by the user after"), "{}", out.output);
    assert_eq!(out.summary, "stopped");
}

#[tokio::test]
async fn the_first_condition_wins_and_the_result_says_which() {
    let dir = TempDir::new("wait-first");
    dir.write("there.txt", "x");
    let out = wait(
        json!({"conditions": [{"type": "file", "path": "missing.txt"}, {"type": "file", "path": "there.txt"}], "timeout_s": 5}),
        &ctx(dir.path()),
    )
    .await;
    assert!(out.output.contains(": there.txt exists. (condition 2 of 2)"), "{}", out.output);
}

#[test]
fn a_time_limit_caps_the_timeout() {
    // `marv -p --time-limit`: bash's rule (the time left minus its margin, at least 1 s).
    let soon = std::time::Instant::now() + Duration::from_secs(40);
    assert_eq!(timeout_within_deadline(DEFAULT_TIMEOUT_S, Some(soon)), 9);
}

#[test]
fn bad_conditions_are_refused_with_what_to_send() {
    let refused = |value: Value| {
        let input: WaitInput = serde_json::from_value(value).unwrap();
        Wait::default().check(&input).unwrap_err()
    };
    assert!(refused(json!({"conditions": []})).contains("between 1 and"));
    assert!(refused(json!({"conditions": [{"type": "port"}]})).contains("port needs port"));
    assert!(refused(json!({"conditions": [{"type": "process_output", "name": "dev", "pattern": "("}]})).contains(".pattern"));
    assert!(refused(json!({"conditions": [{"type": "github_check", "pr": 1, "sha": "abcd"}]})).contains("not both"));
    assert!(refused(json!({"conditions": [{"type": "github_check", "pr": "--web"}]})).contains("pr"));
    assert!(refused(json!({"conditions": [{"type": "port", "port": 1}], "timeout_s": 3600}).clone()).contains("timeout_s"));
    // Two conditions that ask: one scope per call.
    let two = json!({"conditions": [{"type": "command", "cmd": "true"}, {"type": "http", "url": "https://example.com"}]});
    assert!(refused(two).contains("at most one"));
    // An unknown field is a mistake, not ignored.
    assert!(serde_json::from_value::<WaitInput>(json!({"conditions": [{"type": "port", "port": 1, "host": "x"}]})).is_err());
}

#[test]
fn a_conditions_empty_fields_are_taken_as_absent() {
    let raw = json!({"conditions": [{"type": "file", "path": "a", "until": "", "pr": "", "port": ""}]});
    let repaired = Wait::default().repair(&raw, &ctx(std::env::temp_dir().as_path())).unwrap();
    assert_eq!(repaired.input, json!({"conditions": [{"type": "file", "path": "a"}]}));
    assert!(
        Wait::default()
            .repair(&json!({"conditions": [{"type": "port", "port": 1}]}), &ctx(std::env::temp_dir().as_path()))
            .is_none()
    );
}

#[test]
fn a_command_asks_like_bash_and_a_site_like_web_fetch() {
    let w = Wait::default();
    let command =
        input(json!({"conditions": [{"type": "command", "cmd": "curl -sf localhost:3000"}, {"type": "port", "port": 3000}]}));
    assert_eq!(w.needs_approval(&command), Some(true));
    assert_eq!(w.scope(&command).unwrap().key, "bash::curl -sf localhost:3000");
    assert!(!w.uses_network(&command));
    let site = input(json!({"conditions": [{"type": "http", "url": "https://example.com/status"}]}));
    assert_eq!(w.needs_approval(&site), Some(true));
    assert_eq!(w.scope(&site).unwrap().key, "web:example.com");
    assert!(w.uses_network(&site));
    assert_eq!(w.egress_url(&site).as_deref(), Some("https://example.com/status/"));
    let c = ctx(std::env::temp_dir().as_path());
    assert_eq!(w.provenance_in(&site, &c), marv_core::Provenance::Web);
    let local = input(json!({"conditions": [{"type": "http", "url": "http://127.0.0.1:3000/"}, {"type": "port", "port": 3000}]}));
    assert_eq!(w.needs_approval(&local), Some(false));
    assert_eq!(w.provenance_in(&local, &c), marv_core::Provenance::Project);
    let ci = input(json!({"conditions": [{"type": "github_check", "sha": "abc123"}]}));
    assert_eq!(w.needs_approval(&ci), Some(false));
    assert_eq!(w.provenance_in(&ci, &c), marv_core::Provenance::Github);
}

#[tokio::test]
async fn a_private_address_is_refused_before_anyone_is_asked() {
    let c = ctx(std::env::temp_dir().as_path());
    let err = Wait::default().preview(&input(json!({"conditions": [{"type": "http", "url": "http://10.0.0.7/"}]})), &c).await;
    assert!(err.unwrap_err().0.contains("private address"));
}

#[tokio::test]
async fn a_command_without_the_sandbox_is_refused() {
    let dir = TempDir::new("wait-nosandbox");
    let mut c = ctx(dir.path());
    c.sandbox = Arc::new(marv_sandbox::Sandbox::from_env(false));
    let err = Wait::default().preview(&input(json!({"conditions": [{"type": "command", "cmd": "true"}]})), &c).await;
    assert!(err.unwrap_err().0.contains("only in the sandbox"));
}

#[tokio::test]
async fn a_command_is_re_run_in_the_sandbox_until_it_passes() {
    let dir = TempDir::new("wait-command");
    let c = ctx(dir.path());
    if !c.sandbox.active() {
        eprintln!("skipped: bubblewrap isn't available here");
        return;
    }
    let root = dir.path().to_path_buf();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        std::fs::write(root.join("built"), "x").unwrap();
    });
    let out = wait(
        json!({"conditions": [{"type": "command", "cmd": "test -f built && echo built is there", "interval_s": 1}], "timeout_s": 20}),
        &c,
    )
    .await;
    assert!(out.output.contains(": $ test -f built && echo built is there exited with code 0 on run"), "{}", out.output);
    assert!(out.output.ends_with("built is there"), "{}", out.output);
    // The project is read-only to it: a check doesn't build.
    let out = wait(
        json!({"conditions": [{"type": "command", "cmd": "touch made", "until_exit_code": 0, "interval_s": 1}], "timeout_s": 2}),
        &c,
    )
    .await;
    assert!(out.output.starts_with("Timed out"), "{}", out.output);
    assert!(!dir.path().join("made").exists());
}

/// The fake gh first on PATH, in a project with a github.com origin.
fn github_fixture(output: &str) -> (TempDir, TempDir, Wait) {
    let root = TempDir::new("wait-gh");
    let bin = TempDir::new("wait-gh-bin");
    install_fake_gh(bin.path());
    git(root.path(), &["init", "-q"]);
    git(root.path(), &["remote", "add", "origin", "https://github.com/o/r.git"]);
    let env = vec![
        ("PATH".to_string(), format!("{}:{}", bin.path().display(), std::env::var("PATH").unwrap_or_default())),
        ("HOME".to_string(), std::env::var("HOME").unwrap_or_default()),
        ("FAKE_GH_LOG".to_string(), bin.path().join("calls.log").display().to_string()),
        ("FAKE_GH_OUTPUT".to_string(), output.to_string()),
    ];
    let wait = Wait::with_github(crate::github::Github::with_env(move || env.clone()), Duration::from_millis(50));
    (root, bin, wait)
}

fn github_ctx(root: &std::path::Path) -> ToolContext {
    let mut c = ctx(root);
    c.doors = Doors { github: true, ..Doors::default() };
    c
}

#[tokio::test]
async fn ci_that_finished_is_reported_with_its_failures_first() {
    let checks = r#"[{"name":"lint","state":"SUCCESS","bucket":"pass"},{"name":"test","state":"FAILURE","bucket":"fail"}]"#;
    let (root, bin, w) = github_fixture(checks);
    let out = w.run(&input(json!({"conditions": [{"type": "github_check", "pr": 12}]})), &github_ctx(root.path())).await.unwrap();
    assert!(out.output.contains(": CI of PR 12: 1 of 2 checks failed."), "{}", out.output);
    assert!(out.output.ends_with("\ntest: fail\nlint: pass"), "{}", out.output);
    let calls = crate::github::fake::fake_gh_calls(&bin.path().join("calls.log"));
    assert_eq!(calls.last().unwrap().args, ["pr", "checks", "12", "--json", "name,state,bucket"]);
}

#[tokio::test]
async fn ci_still_running_keeps_waiting_through_the_github_door() {
    let runs = r#"{"total_count":1,"check_runs":[{"name":"build","status":"in_progress","conclusion":null}]}"#;
    let (root, bin, w) = github_fixture(runs);
    let out = w
        .run(&input(json!({"conditions": [{"type": "github_check", "sha": "abc123"}], "timeout_s": 1})), &github_ctx(root.path()))
        .await
        .unwrap();
    assert!(out.output.contains("1 of 1 checks still running"), "{}", out.output);
    let calls = crate::github::fake::fake_gh_calls(&bin.path().join("calls.log"));
    assert!(calls.len() > 2, "it looked again: {}", calls.len());
    assert_eq!(calls.last().unwrap().args, ["api", "repos/{owner}/{repo}/commits/abc123/check-runs"]);
    // Without the door (a subagent, or gh not logged in): refused before anything runs.
    let err = w.run(&input(json!({"conditions": [{"type": "github_check", "sha": "abc123"}]})), &ctx(root.path())).await;
    assert!(err.unwrap_err().0.contains("no GitHub access"));
}

/// Through `run_tool`: a wait that only looks runs without asking, and a command check asks like bash.
#[tokio::test]
async fn through_run_tool_a_look_runs_unasked_and_a_command_is_asked() {
    let dir = TempDir::new("wait-run-tool");
    dir.write("there", "x");
    let tools: Vec<ToolRef> = vec![Arc::new(Wait::default())];
    let call = |args: Value| ToolCall { id: "w1".into(), name: WAIT.into(), arguments: args.to_string() };
    let c = ctx(dir.path());
    let out = run_tool(&call(json!({"conditions": [{"type": "file", "path": "there"}]})), &c, &tools).await;
    assert!(out.result.output.contains(": there exists."), "{}", out.result.output);
    // No approver, no yolo: the command needs a yes, so it's refused.
    let c = ToolContext { yolo: false, ..ctx(dir.path()) };
    let out = run_tool(&call(json!({"conditions": [{"type": "command", "cmd": "true"}]})), &c, &tools).await;
    assert!(out.result.is_error, "{}", out.result.output);
}
