//! `docs/SECURITY.md`, "The wait tool" (#323): a wait mirrors the tool whose reach it has. Another site is web_fetch's
//! egress (asked, and a person must answer once the conversation is tainted); a command is a sandboxed check that
//! sees the project read-only.
//!
//! Every guard says how it was proven: "reverted X → this test failed".

use marv_guards::{Recorder, TempDir, call, require_bwrap};
use marv_tools::{Decision, ToolContext, builtin_tools, run_tool};
use serde_json::json;

/// **A wait on another site is egress, as web_fetch is.** It asks; once the conversation is tainted a person must
/// answer it (yolo and "always" don't), so a planted instruction can't use the URL to send the conversation out.
/// localhost isn't egress: it runs at once.
///
/// Proven: made `Wait::uses_network` answer false → this test failed (the tainted request wasn't `must_ask`).
#[tokio::test]
async fn a_wait_on_another_site_is_egress() {
    let recorder = Recorder::new(Decision::No);
    let ctx = ToolContext { approver: Some(recorder.clone()), yolo: true, ..ToolContext::new("/tmp") };
    ctx.taint.mark(marv_core::Provenance::Web);
    let out = run_tool(
        &call("wait", json!({"conditions": [{"type": "http", "url": "https://example.com/up"}]})),
        &ctx,
        builtin_tools(),
    )
    .await;
    assert!(out.result.declined || out.result.is_error, "{}", out.result.output);
    let requests = recorder.requests();
    assert_eq!(requests.len(), 1, "a wait on another site ran without asking");
    assert!(requests[0].must_ask && requests[0].network, "{:?}", requests[0]);
    assert_eq!(requests[0].scope.key, "web:example.com");

    // localhost: no ask, tainted or not.
    let url = marv_guards::serve("ok", "text/plain");
    let out =
        run_tool(&call("wait", json!({"conditions": [{"type": "http", "url": url}], "timeout_s": 5})), &ctx, builtin_tools())
            .await;
    assert!(out.result.output.contains("answered 200"), "{}", out.result.output);
    assert_eq!(recorder.requests().len(), 1);
}

/// **A wait's command sees the project read-only.** It's a check re-run unasked where a sandboxed command would be
/// (yolo, approveSandboxed): it may read and test, never build or change the project, however often it runs.
///
/// Proven: set `project_read_only: false` in `Wait::watch`'s command → this test failed (`made` was written).
#[tokio::test]
async fn a_wait_command_cant_change_the_project() {
    require_bwrap!();
    let project = TempDir::new("wait-ro");
    let mut ctx = ToolContext { yolo: true, ..ToolContext::new(project.path()) };
    ctx.approver = Some(Recorder::new(Decision::Yes));
    let args =
        json!({"conditions": [{"type": "command", "cmd": "echo x > made && test -f made", "interval_s": 1}], "timeout_s": 2});
    let out = run_tool(&call("wait", args), &ctx, builtin_tools()).await;
    assert!(out.result.output.starts_with("Timed out"), "{}", out.result.output);
    assert!(!project.path().join("made").exists(), "the wait's command wrote into the project");
}

/// "Start the server and run the e2e tests once it's up" in one wait (#323's "Done when"): a real sandboxed process
/// prints `ready` and listens on a port of its own network, forwarded to this machine; one wait on its output returns
/// once it's up, and one on the forwarded URL once it answers. Not a security rule: the end-to-end use, here because
/// this suite runs the process door's real sandbox.
#[tokio::test]
async fn one_wait_sees_a_sandboxed_server_come_up() {
    require_bwrap!();
    let base = TempDir::outside_tmp("wait-server");
    base.write("home/proj/readme.txt", "x");
    let runtime = TempDir::new("wait-server-rt");
    marv_tools::relay::set_relay_exe(env!("CARGO_BIN_EXE_marv-guards-fixture"));
    let mut options = marv_session::processes::ProcessManagerOptions::new(base.path().join("home/proj"));
    options.home = Some(base.path().join("home"));
    options.runtime_dir = Some(runtime.path().to_path_buf());
    options.poll = std::time::Duration::from_millis(100);
    options.start_wait = std::time::Duration::from_millis(100);
    let manager = marv_session::processes::ProcessManager::new(options);
    let port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
    let command = format!("sleep 1; echo ready on {port}; /run/marv-bin serve 0.0.0.0 UP {port}");
    let started = marv_tools::ProcessHost::start(&manager, &command, Some("web"), false).await.unwrap();
    assert_eq!(started.info.name, "web");
    let mut ctx = ToolContext::new(base.path().join("home/proj"));
    ctx.processes = Some(std::sync::Arc::new(manager.clone()));
    let args = json!({"conditions": [
        {"type": "process_output", "name": "web", "pattern": "^ready on"},
        {"type": "file", "path": "never-there"}
    ], "timeout_s": 20});
    let out = run_tool(&call("wait", args), &ctx, builtin_tools()).await;
    assert!(out.result.output.contains("web printed a line matching /^ready on/"), "{}", out.result.output);
    let args = json!({"conditions": [{"type": "http", "url": format!("http://localhost:{port}/")}, {"type": "port", "port": port}], "timeout_s": 20});
    let out = run_tool(&call("wait", args), &ctx, builtin_tools()).await;
    assert!(out.result.output.contains("answered 200") || out.result.output.contains("is listening"), "{}", out.result.output);
    manager.close_all().await;
}
