//! `docs/SECURITY.md`, "The browser" (#320): Marv's own dev servers open without asking; any other site is web_fetch's
//! per-site egress, never run by yolo; `eval` asks every time; only the main agent has a browser. (That page content
//! taints is `untrusted_text.rs::every_tool_declares_a_source_class`; that a screenshot is routed and taints as an
//! image is `images.rs::a_tools_image_is_re_encoded_routed_and_taints`.)
//!
//! Every guard says how it was proven: "reverted X → this test failed". None of these starts a browser: each call is
//! answered "no", or judged by its floor.

use std::sync::Arc;

use async_trait::async_trait;
use marv_guards::{Recorder, call};
use marv_tools::browser::BrowserSlot;
use marv_tools::{
    CallMode, Decision, Floor, ProcessHost, ProcessInfo, ProcessState, StartResult, ToolContext, ToolError, approval_floor,
    builtin_tools, run_tool,
};
use serde_json::json;

struct Dev;

#[async_trait]
impl ProcessHost for Dev {
    async fn start(&self, _: &str, _: Option<&str>, _: bool) -> Result<StartResult, ToolError> {
        Err(ToolError::new("not in this test"))
    }
    fn logs(&self, _: &str, _: usize) -> Result<String, ToolError> {
        Ok(String::new())
    }
    async fn stop(&self, _: &str) -> bool {
        false
    }
    fn list(&self) -> Vec<ProcessInfo> {
        vec![ProcessInfo {
            name: "dev".into(),
            command: "npm run dev".into(),
            network: false,
            state: ProcessState::Running,
            exit_code: None,
            ports: vec![5173],
            notes: vec![],
            started_at: 0,
        }]
    }
}

fn ctx(decision: Decision) -> (ToolContext, Arc<Recorder>) {
    let recorder = Recorder::new(decision);
    let mut ctx = ToolContext { approver: Some(recorder.clone()), ..ToolContext::new("/tmp") };
    ctx.browser = Some(Arc::new(BrowserSlot::default()));
    ctx.processes = Some(Arc::new(Dev));
    (ctx, recorder)
}

fn floor(ctx: &ToolContext, args: serde_json::Value) -> Floor {
    let tool = builtin_tools().iter().find(|t| t.name() == "browser").unwrap();
    let input = tool.parse(args).unwrap();
    approval_floor(tool.as_ref(), input.as_ref(), ctx)
}

/// **Another site asks per site, as web_fetch does, and yolo never opens it.** Scope `web:<domain>` (one "always" for
/// both tools), the network flagged; once the conversation is tainted a person must answer. Marv's own process's
/// port doesn't ask; localhost at any other port does.
///
/// Proven: made `Browser::needs_approval_in` answer `Some(false)` for open → this test failed (nothing was asked).
#[tokio::test]
async fn another_site_is_asked_per_site_and_never_by_yolo() {
    let (mut ctx, recorder) = ctx(Decision::No);
    ctx.yolo = true;
    let out = run_tool(&call("browser", json!({"action": "open", "url": "https://example.com/a"})), &ctx, builtin_tools()).await;
    assert!(out.result.declined, "{}", out.result.output);
    let requests = recorder.requests();
    assert_eq!(requests.len(), 1, "yolo opened another site");
    assert_eq!(requests[0].scope.key, "web:example.com");
    assert!(requests[0].network && !requests[0].must_ask);

    ctx.taint.mark(marv_core::Provenance::Web);
    run_tool(&call("browser", json!({"action": "open", "url": "https://example.com/b"})), &ctx, builtin_tools()).await;
    assert!(recorder.requests()[1].must_ask, "tainted: a person answers");

    assert_eq!(floor(&ctx, json!({"action": "open", "url": "localhost:5173/settings"})), Floor::NeverAsks);
    assert_eq!(floor(&ctx, json!({"action": "open", "url": "localhost:3000/"})), Floor::Asks, "not Marv's process");
    assert_eq!(floor(&ctx, json!({"action": "snapshot"})), Floor::NeverAsks);
}

/// **`eval` asks every time**: no "always", no yolo.
///
/// Proven: made `Browser::once` answer false → this test failed (the request wasn't `once`).
#[tokio::test]
async fn eval_asks_every_time() {
    let (mut ctx, recorder) = ctx(Decision::No);
    ctx.yolo = true;
    run_tool(&call("browser", json!({"action": "eval", "js": "document.cookie"})), &ctx, builtin_tools()).await;
    let requests = recorder.requests();
    assert_eq!(requests.len(), 1, "yolo ran eval");
    assert!(requests[0].once);
    assert_eq!(floor(&ctx, json!({"action": "eval", "js": "1"})), Floor::AsksEveryTime);
}

/// **Only the main agent has a browser**: a subagent's call is refused whatever its list says, and a context without
/// the session's browser refuses before anyone is asked.
///
/// Proven: took "browser" out of `MAIN_AGENT_ONLY` → this test failed.
#[tokio::test]
async fn only_the_main_agent_has_a_browser() {
    let (mut ctx, recorder) = ctx(Decision::Yes);
    ctx.mode = CallMode::Subagent { unattended: false };
    assert_eq!(floor(&ctx, json!({"action": "snapshot"})), Floor::Refused);
    ctx.mode = CallMode::Person;
    ctx.browser = None;
    let out = run_tool(&call("browser", json!({"action": "open", "url": "https://example.com"})), &ctx, builtin_tools()).await;
    assert!(out.result.is_error && out.result.output.contains("only for the main agent"), "{}", out.result.output);
    assert!(recorder.requests().is_empty());
}
