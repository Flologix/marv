//! `notify` (#324): the model tells the user something when they may not be watching (a long task done, blocked on
//! something only they can do), through the sinks the user's own config names (marv-session's `notify`).
//!
//! marv-rs only.
//! - Offered only where the user configured a sink, and only to the main agent (`floor::MAIN_AGENT_ONLY`): a subagent
//!   reports to its parent, not to the person.
//! - Never asks. A notification asked about would wait for the very person it's meant to reach.
//! - The text is the model's, so in a tainted conversation it may carry what outside text planted: there it goes to
//!   the local sinks only (the terminal bell, the desktop), never a webhook or ntfy, which leave the machine
//!   (docs/SECURITY.md). The result says so.
//! - Rate-limited by the host (one per 30 s, 20 per session): a refused one is an error the model reads.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::types::{NotifyLevel, Tool, ToolContext, ToolError, ToolOutput};

pub const NOTIFY: &str = "notify";
pub const MAX_TITLE: usize = 80;
pub const MAX_BODY: usize = 400;
pub const NOTIFY_DESCRIPTION: &str = "Send the user a notification (desktop, phone or webhook, as they set it up) for something they should know while they're away: a long task finished, or you're blocked on something only they can do. Marv already notifies them when your turn ends and when an approval or a question waits, so don't repeat those. At most one every 30 s and 20 per session. title: a few words; body: one or two plain sentences.";
/// The model's call without a host to send through (no sink configured, or a subagent).
pub const NO_NOTIFIER: &str = "Notifications aren't set up here: there's nowhere to send one.";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotifyInput {
    pub title: String,
    pub body: Option<String>,
    pub level: Option<NotifyLevel>,
}

pub struct Notify;

#[async_trait]
impl Tool for Notify {
    type Input = NotifyInput;

    fn name(&self) -> &str {
        NOTIFY
    }
    fn description(&self) -> &str {
        NOTIFY_DESCRIPTION
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "minLength": 1, "maxLength": MAX_TITLE, "description": "A few words, e.g. Tests pass."},
                "body": {"type": "string", "maxLength": MAX_BODY, "description": "One or two plain sentences."},
                "level": {"type": "string", "enum": ["info", "done", "needs_you"], "description": "done: the task is finished; needs_you: you're blocked on the user; info: anything else (default)."}
            },
            "required": ["title"],
            "additionalProperties": false
        })
    }
    /// Whether it asks is `needs_approval`'s: never.
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Read
    }
    /// Marv's line about what was sent.
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Project
    }
    fn check(&self, input: &NotifyInput) -> Result<(), String> {
        if input.title.trim().is_empty() {
            return Err("title: must not be empty".into());
        }
        if input.title.chars().count() > MAX_TITLE {
            return Err(format!("title: at most {MAX_TITLE} characters"));
        }
        if input.body.as_ref().is_some_and(|b| b.chars().count() > MAX_BODY) {
            return Err(format!("body: at most {MAX_BODY} characters"));
        }
        Ok(())
    }
    fn label(&self, input: &NotifyInput) -> String {
        input.title.clone()
    }
    fn needs_approval(&self, _input: &NotifyInput) -> Option<bool> {
        Some(false)
    }
    /// It reaches the network only through a remote sink, which a tainted conversation never uses.
    fn uses_network_in(&self, _input: &NotifyInput, ctx: &ToolContext) -> bool {
        ctx.notify.as_ref().is_some_and(|n| n.has_remote()) && !ctx.taint.is_tainted()
    }
    // No checkpoint: it changes nothing in the project (Read).

    async fn run(&self, input: &NotifyInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let Some(host) = &ctx.notify else { return Err(ToolError::new(NO_NOTIFIER)) };
        // Read now, at the call: the conversation's state when the text was written.
        let remote = !ctx.taint.is_tainted();
        let level = input.level.unwrap_or(NotifyLevel::Info);
        let sent = host.notify(input.title.trim(), input.body.as_deref().unwrap_or("").trim(), level, remote);
        sent.map(|text| ToolOutput::ok(text, "sent")).map_err(ToolError::new)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::types::NotifyHost;

    #[derive(Default)]
    struct Host(Mutex<Vec<(String, String, NotifyLevel, bool)>>);
    impl NotifyHost for Host {
        fn has_remote(&self) -> bool {
            true
        }
        fn notify(&self, title: &str, body: &str, level: NotifyLevel, remote: bool) -> Result<String, String> {
            self.0.lock().unwrap().push((title.into(), body.into(), level, remote));
            Ok("sent".into())
        }
    }

    fn input(value: Value) -> NotifyInput {
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test]
    async fn sends_through_the_host_and_a_tainted_conversation_keeps_it_local() {
        let host = Arc::new(Host::default());
        let mut ctx = ToolContext::new(std::env::temp_dir());
        ctx.notify = Some(host.clone());
        let call = input(json!({"title": "Tests pass", "body": "All 40.", "level": "done"}));
        Notify.run(&call, &ctx).await.unwrap();
        assert!(Notify.uses_network_in(&call, &ctx));
        ctx.taint.mark(marv_core::Provenance::Web);
        Notify.run(&call, &ctx).await.unwrap();
        assert!(!Notify.uses_network_in(&call, &ctx));
        let sent = host.0.lock().unwrap().clone();
        assert_eq!(sent[0], ("Tests pass".into(), "All 40.".into(), NotifyLevel::Done, true));
        assert!(!sent[1].3, "a tainted conversation's notification reached a remote sink");
    }

    #[tokio::test]
    async fn without_a_host_it_says_there_is_nowhere_to_send() {
        let err = Notify.run(&input(json!({"title": "x"})), &ToolContext::new(std::env::temp_dir())).await.unwrap_err();
        assert_eq!(err.0, NO_NOTIFIER);
        assert!(Notify.check(&input(json!({"title": " "}))).is_err());
        assert!(Notify.check(&input(json!({"title": "x".repeat(81)}))).is_err());
    }
}
