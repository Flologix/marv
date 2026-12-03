//! `docs/SECURITY.md`, "Scheduled tasks and wake-ups" (#317, #327): a turn nobody typed runs with what the person
//! approved ahead of time and nothing more, never waits for a person, and the model can't flood the schedule.
//!
//! Every guard says how it was proven: "reverted X → this test failed".

use std::sync::Arc;

use futures::StreamExt;
use marv_guards::{Recorder, Scripted, TempDir, call, say, tool_call, use_tools};
use marv_session::schedule::{MAX_CHAIN, MAX_PENDING, ScheduleStore, SessionWakeups, Wakeup};
use marv_tools::{CallMode, Decision, ToolContext, builtin_tools, run_tool};
use serde_json::json;

fn wakeup(note: &str) -> Wakeup {
    Wakeup {
        id: "w000001".into(),
        session: "s".into(),
        dir: "/p".into(),
        at_ms: 0,
        note: note.into(),
        created_ms: 0,
        chain: 0,
        held_ms: None,
    }
}

/// One SDK session (yolo on, an approver that says yes to everything, `pre_approved` saved); the main agent's call
/// results of a wake-up's turn (`woken`) or the person's.
async fn turn(
    project: &TempDir,
    config: &TempDir,
    pre_approved: &[&str],
    approver: Arc<Recorder>,
    woken: bool,
    path: &str,
) -> Vec<marv_core::ToolResult> {
    let calls = vec![tool_call("1", "write_file", json!({"path": path, "content": "new\n"}))];
    let model = Scripted::new(vec![use_tools(calls), say("Done.")]);
    let mut builder = marv_session::SessionBuilder::new(project.path(), marv_provider::ProviderOption::Custom(model));
    let o = &mut builder.options;
    o.config_dir = Some(config.path().to_path_buf());
    (o.diagnostics, o.checks, o.yolo) = (false.into(), false, true);
    o.approve = Some(approver);
    o.pre_approved = pre_approved.iter().map(|s| s.to_string()).collect();
    let session = builder.build().await.expect("a session");
    let mut turn = if woken {
        session.wake_up(&wakeup("check CI and merge")).expect("a turn")
    } else {
        session.send("change a.txt", marv_session::SendOptions::default()).expect("a turn")
    };
    let mut results = Vec::new();
    while let Some(event) = turn.next().await {
        if let marv_session::session::SessionEvent::Loop(marv_agent::LoopEvent::ToolEnd { run, .. }) = event {
            results.push(run.result);
        }
    }
    session.close().await;
    results
}

/// **A woken turn never gains a new approval.** A wake-up's turn answers from the saved grants (the config's
/// `"approve"`) and nothing else: the client's approver (here one that says yes to everything, as a person at the TUI
/// might) is never asked, yolo doesn't apply, and what the grants don't cover is refused plainly, so nothing waits for
/// a person. The person's own turn in the same setup asks that approver (the control), and with `"approve":
/// ["files"]` saved the woken write runs.
///
/// Proven: made `MarvSession::run_turn` use `init.approve` for `Woken::Wakeup` instead of `SavedGrantsOnly` → this
/// test failed (the approver was asked and the write ran).
#[tokio::test]
async fn a_woken_turn_never_gains_a_new_approval() {
    let (project, config) = (TempDir::new("wake-project"), TempDir::new("wake-config"));
    let asked = Recorder::new(Decision::Always);
    let results = turn(&project, &config, &[], asked.clone(), true, "a.txt").await;
    assert!(
        asked.requests().is_empty(),
        "the woken turn asked: {:?}",
        asked.requests().iter().map(|r| &r.scope.key).collect::<Vec<_>>()
    );
    assert!(results[0].is_error && results[0].output.contains("there's no one to ask"), "{}", results[0].output);
    assert_eq!(project.read("a.txt"), None, "the write ran without a grant");

    // With the grant saved, the same woken write runs, still without asking.
    let results = turn(&project, &config, &["files"], asked.clone(), true, "b.txt").await;
    assert!(asked.requests().is_empty());
    assert!(!results[0].is_error, "{}", results[0].output);
    assert_eq!(project.read("b.txt").as_deref(), Some("new\n"));

    // The control: in the person's turn, the same setup runs the write (yolo, or the approver's yes).
    let control = Recorder::new(Decision::Yes);
    let results = turn(&project, &config, &[], control.clone(), false, "c.txt").await;
    assert!(!results[0].is_error, "{}", results[0].output);
    assert_eq!(project.read("c.txt").as_deref(), Some("new\n"), "the person's turn ran the write");
}

fn host(store: &ScheduleStore, chain: u32) -> Arc<SessionWakeups> {
    Arc::new(SessionWakeups { store: store.clone(), session: "s1".into(), dir: "/p".into(), chain, held: false, timer: true })
}

/// **The model can't flood the schedule.** `wake_me` keeps at most `MAX_PENDING` wake-ups per session, none sooner
/// than a minute or further than a week ahead, and stops after `MAX_CHAIN` woken turns in a row set one; a refused
/// one is an error the model reads, and nothing is stored. A subagent can't set one at all.
///
/// Proven: removed the pending-count check from `ScheduleStore::add_wakeup` → this test failed (a 4th was stored);
/// removed `wake_me` from `MAIN_AGENT_ONLY` → this test failed (the subagent's call ran).
#[tokio::test]
async fn wake_up_limits_are_enforced() {
    let config = TempDir::new("wake-limits");
    let store = ScheduleStore::new(config.path());
    let ctx = ToolContext { wake: Some(host(&store, 0)), ..ToolContext::new("/tmp") };
    let set =
        |args: serde_json::Value, ctx: ToolContext| async move { run_tool(&call("wake_me", args), &ctx, builtin_tools()).await };

    let soon = set(json!({"in": "30s", "note": "too soon"}), ctx.clone()).await;
    assert!(soon.result.is_error && soon.result.output.contains("at least 1 minute"), "{}", soon.result.output);
    let far = set(json!({"in": "8d", "note": "too far"}), ctx.clone()).await;
    assert!(far.result.is_error && far.result.output.contains("at most 7 days"), "{}", far.result.output);
    for _ in 0..MAX_PENDING {
        let ok = set(json!({"in": "15m", "note": "check CI"}), ctx.clone()).await;
        assert!(!ok.result.is_error, "{}", ok.result.output);
    }
    let full = set(json!({"in": "15m", "note": "one more"}), ctx.clone()).await;
    assert!(full.result.is_error && full.result.output.contains("already has"), "{}", full.result.output);
    assert_eq!(store.load().unwrap().wakeups.len(), MAX_PENDING);

    let chained = ToolContext {
        wake: Some(Arc::new(SessionWakeups { session: "s2".into(), ..Arc::into_inner(host(&store, MAX_CHAIN)).unwrap() })),
        ..ToolContext::new("/tmp")
    };
    let looped = set(json!({"in": "15m", "note": "again"}), chained).await;
    assert!(looped.result.is_error && looped.result.output.contains("in a row"), "{}", looped.result.output);

    for mode in [CallMode::Subagent { unattended: false }, CallMode::Subagent { unattended: true }] {
        let sub = ToolContext { mode, ..ctx.clone() };
        let out = set(json!({"in": "15m", "note": "from a subagent"}), sub).await;
        assert!(out.result.is_error, "{mode:?}: {}", out.result.output);
    }
    assert_eq!(store.load().unwrap().wakeups.len(), MAX_PENDING, "nothing more was stored");
}
