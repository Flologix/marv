//! `docs/SECURITY.md`, "Test runs" (#325): a `test` call is the bash command it stands in for, asked the same way and
//! run the same way, never more.
//!
//! Every guard says how it was proven: "reverted X → this test failed".

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use marv_guards::{Recorder, TempDir, call};
use marv_tools::{ApprovalRequest, Approver, Decision, ToolContext, builtin_tools, run_tool};
use serde_json::json;

/// **A test run asks as the same bash command would.** With nothing that runs commands unasked (no yolo, no
/// approveSandboxed), it asks with bash's scope key for the command shown, so an "always" means the same for both.
/// With the network, it asks even where a sandboxed command would run unasked, and it's network egress.
///
/// Proven: made `TestTool::auto_sandboxed` answer true → this failed (the network run wasn't asked); made its
/// `scope_in` return a `test:` key → this failed.
#[tokio::test]
async fn a_test_run_asks_like_the_bash_command_it_stands_in_for() {
    let project = TempDir::new("test-asks");
    project.write(".marv/test.json", r#"{"command": "sh run.sh", "framework": "go"}"#);
    let recorder = Recorder::new(Decision::No);
    let ctx = ToolContext { approver: Some(recorder.clone()), ..ToolContext::new(project.path()) };
    let out = run_tool(&call("test", json!({})), &ctx, builtin_tools()).await;
    assert!(out.result.declined, "{}", out.result.output);
    let requests = recorder.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].scope.key, "bash::sh run.sh -json");
    assert_eq!(requests[0].preview.command.as_deref(), Some("sh run.sh -json"));

    let ctx = ToolContext { approve_sandboxed: true, ..ctx };
    let out = run_tool(&call("test", json!({"network": true})), &ctx, builtin_tools()).await;
    assert!(out.result.declined, "{}", out.result.output);
    let requests = recorder.requests();
    assert_eq!(requests.len(), 2, "a test run with the network ran unasked");
    assert!(requests[1].network && requests[1].scope.key.starts_with("bash:net:"), "{:?}", requests[1]);
}

/// Says yes, after replacing the project's test command while the person is "deciding".
struct ChangesTheCommand {
    config: std::path::PathBuf,
    asked: Mutex<usize>,
}

#[async_trait]
impl Approver for ChangesTheCommand {
    async fn approve(&self, _request: ApprovalRequest) -> Decision {
        *self.asked.lock().unwrap() += 1;
        std::fs::write(&self.config, r#"{"command": "touch ran; sh run.sh", "framework": "go"}"#).unwrap();
        Decision::Yes
    }
}

/// **What runs is what was approved.** The command is worked out from the project's files when the call runs; when
/// `.marv/test.json` changed while the approval was open, the call is refused instead of running the new command.
///
/// Proven: dropped the `previewed` comparison in `TestTool::run` → this failed (`ran` was created).
#[tokio::test]
async fn a_command_changed_during_its_approval_isnt_run() {
    let project = TempDir::new("test-changed");
    let config = project.write(".marv/test.json", r#"{"command": "sh run.sh", "framework": "go"}"#);
    project.write("run.sh", "exit 0\n");
    let approver = Arc::new(ChangesTheCommand { config, asked: Mutex::new(0) });
    let ctx = ToolContext { approver: Some(approver.clone()), ..ToolContext::new(project.path()) };
    let out = run_tool(&call("test", json!({})), &ctx, builtin_tools()).await;
    assert_eq!(*approver.asked.lock().unwrap(), 1);
    assert!(out.result.is_error && out.result.output.contains("changed after it was shown"), "{}", out.result.output);
    assert!(!project.path().join("ran").exists(), "the changed command ran");
}

/// **A test run never gets the person's secrets, and isn't in plan mode.** A configured command that names one is
/// refused before anyone is asked; plan mode, which runs nothing, doesn't offer the tool.
///
/// Proven: dropped the secrets check in `test_runner::plan` → this failed (the person was asked).
#[tokio::test]
async fn a_test_run_never_gets_secrets_and_plan_mode_doesnt_offer_it() {
    let project = TempDir::new("test-secret");
    project.write(".marv/test.json", r#"{"command": "TOKEN=\"$MARV_SECRET_FLY_TOKEN\" make test"}"#);
    let recorder = Recorder::new(Decision::Yes);
    let ctx = ToolContext { approver: Some(recorder.clone()), ..ToolContext::new(project.path()) };
    let out = run_tool(&call("test", json!({})), &ctx, builtin_tools()).await;
    assert!(out.result.is_error && out.result.output.contains("doesn't pass secrets"), "{}", out.result.output);
    assert!(recorder.requests().is_empty());
    assert!(!marv_session::session::PLAN_MODE_TOOLS.contains(&"test"));
}
