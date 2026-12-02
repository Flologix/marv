//! `send_to_agent` (marv-rs, #319): a follow-up for a subagent the main agent started, which carries on with its own
//! conversation instead of starting cold.
//!
//! - Every subagent has an id (`agent-3`), named in its report. A running one gets the message at its next step
//!   boundary (the subagent's own "send now"); a finished one carries on from its kept conversation, and its new
//!   report comes back like the first (or later, with `run_in_background`).
//! - The session keeps the last few finished subagents' conversations in memory (`marv_session::background`); an id
//!   it no longer has says so.
//! - The main agent's alone, like `agent` (no subagents of subagents): it reaches the session through
//!   [`crate::AgentHost`], which only the main agent's context has. It asks nothing itself: the subagent asks before
//!   each change as when it started (a worktree subagent's worktree is gone once it ends, so it can't be continued).

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::agent::NO_SUBAGENTS;
use crate::types::{Tool, ToolContext, ToolError, ToolOutput};

pub const SEND_TO_AGENT: &str = "send_to_agent";

pub const SEND_TO_AGENT_DESCRIPTION: &str = "Send a follow-up to a subagent you started, by the id its report gave (e.g. \"agent-2\"). A finished one carries on with its own context (what it read and did) and reports again; a running one reads the message at its next step. Use it to ask a subagent more about its work instead of starting a new one cold.";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendToAgentInput {
    pub id: String,
    pub message: String,
    #[serde(default)]
    pub run_in_background: bool,
}

pub struct SendToAgent;

#[async_trait]
impl Tool for SendToAgent {
    type Input = SendToAgentInput;

    fn name(&self) -> &str {
        SEND_TO_AGENT
    }
    fn description(&self) -> &str {
        SEND_TO_AGENT_DESCRIPTION
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": {"type": "string", "minLength": 1, "description": "The subagent's id, from its report or the message that started it."},
                "message": {"type": "string", "minLength": 1, "description": "What to tell or ask it. It remembers its own task and work, not this conversation."},
                "run_in_background": {"type": "boolean", "description": "Return at once and keep working; its next report arrives as a message."}
            },
            "required": ["id", "message"],
            "additionalProperties": false
        })
    }
    /// Like `agent`: it runs a subagent, whose own calls ask as they always do.
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Execute
    }
    fn checkpoint(&self) -> bool {
        false
    }
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Subagent
    }
    fn check(&self, input: &SendToAgentInput) -> Result<(), String> {
        if input.id.trim().is_empty() {
            return Err("id: must not be empty".into());
        }
        if input.message.trim().is_empty() {
            return Err("message: must not be empty".into());
        }
        Ok(())
    }
    fn label(&self, input: &SendToAgentInput) -> String {
        input.id.clone()
    }
    /// The subagent asks before each change it makes; sending it words asks nothing.
    fn needs_approval(&self, _input: &SendToAgentInput) -> Option<bool> {
        Some(false)
    }

    async fn run(&self, input: &SendToAgentInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let host = ctx.agent_host.as_ref().ok_or_else(|| ToolError::new(NO_SUBAGENTS))?;
        host.send(input.id.trim(), &input.message, input.run_in_background, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_an_id_and_a_message_and_asks_nothing() {
        let input = SendToAgentInput { id: "agent-1".into(), message: "and the tests?".into(), run_in_background: false };
        assert!(SendToAgent.check(&input).is_ok());
        assert_eq!(SendToAgent.needs_approval(&input), Some(false));
        assert_eq!(SendToAgent.label(&input), "agent-1");
        assert!(SendToAgent.check(&SendToAgentInput { message: " ".into(), ..input.clone() }).is_err());
        assert!(SendToAgent.check(&SendToAgentInput { id: "".into(), ..input }).is_err());
    }

    #[tokio::test]
    async fn without_a_host_it_says_subagents_arent_available() {
        let ctx = ToolContext::new("/tmp");
        let input = SendToAgentInput { id: "agent-1".into(), message: "m".into(), run_in_background: false };
        assert_eq!(SendToAgent.run(&input, &ctx).await.unwrap_err().0, NO_SUBAGENTS);
    }
}
