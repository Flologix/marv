//! `secret_request`: the model asks for a secret a command needs (an API key, a deploy token) by name, and gets
//! only that name back (#328). New in marv-rs.
//!
//! The value goes into the session's [`SecretStore`](crate::secrets::SecretStore), never into the conversation; the
//! result says how a command uses it (`$MARV_SECRET_<NAME>`). Where the value comes from, in order:
//! 1. already given this session;
//! 2. the user's own config (`"secrets": {"FLY_TOKEN": "command:pass show fly/token"}`): read without asking, and
//!    the card says "Marv read FLY_TOKEN from your config";
//! 3. Marv's own environment (`MARV_SECRET_FLY_TOKEN`);
//! 4. the person ([`ToolContext::asker`]'s `secret`): the TUI's masked input, or a command they type there that
//!    prints it. The model never picks a command that runs: only the person's typed one does.
//!
//! - **Who can call it.** The main agent only (`floor::MAIN_AGENT_ONLY`), in a turn the person started: a woken or
//!   radio turn refuses it (another agent's message never pulls a secret). `marv -p` never asks anyone: only (2) and
//!   (3) work there.
//! - **Never asks for approval** (`kind` Read): asking for the value is itself the question to the person.
//! - **Provenance `Marv`**: the result is Marv's own sentence; the value is never in it.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::floor::CallMode;
use crate::secrets::{env_name, valid_name};
use crate::types::{SecretAnswer, SecretAsk, Tool, ToolContext, ToolError, ToolOutput};

pub const SECRET_REQUEST: &str = "secret_request";
const MAX_PURPOSE: usize = 200;

/// The cue is here, in the description, not in the system prompt (the prompt stays the same bytes).
pub const SECRET_REQUEST_DESCRIPTION: &str = "Ask the user for a secret a command needs (an API key, a token, a password) without its value entering the conversation. You get back only how to use it: commands that write $MARV_SECRET_<NAME> (or ${MARV_SECRET_<NAME>}) in their text get it as that environment variable, in bash and process, e.g. FLY_API_TOKEN=\"$MARV_SECRET_FLY_TOKEN\" flyctl deploy. Its value is redacted from all output, and the user approves every command that uses it. Never ask the user to paste a secret into the chat; use this instead.";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretRequestInput {
    /// `FLY_TOKEN`: upper case, digits and `_`.
    pub name: String,
    /// One sentence for the user: what it's for.
    pub purpose: String,
}

pub struct SecretRequest;

/// Where a value came from, for the card (Marv's words).
fn available(name: &str, summary: String) -> ToolOutput {
    let var = env_name(name);
    let out = ToolOutput::ok(
        format!(
            "Secret {name} is available as ${var}. Write ${var} in a bash or process command's text and that command gets it as an environment variable (only commands that name it do). Its value is never shown to you, and the user approves each command that uses it."
        ),
        summary,
    );
    ToolOutput { provenance: marv_core::Provenance::Marv, ..out }
}

/// The person closed the input (or the turn stopped): declined, so the run stops for them.
fn dismissed() -> ToolOutput {
    ToolOutput { declined: true, ..ToolOutput::ok("The user didn't give the secret.", "not given") }
}

#[async_trait]
impl Tool for SecretRequest {
    type Input = SecretRequestInput;

    fn name(&self) -> &str {
        SECRET_REQUEST
    }
    fn description(&self) -> &str {
        SECRET_REQUEST_DESCRIPTION
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "pattern": "^[A-Z][A-Z0-9_]{1,40}$", "description": "the secret's name, e.g. FLY_TOKEN; commands read it as $MARV_SECRET_<name>"},
                "purpose": {"type": "string", "minLength": 1, "maxLength": MAX_PURPOSE, "description": "one sentence telling the user what it's for, e.g. \"Deploy the app to Fly.io\""}
            },
            "required": ["name", "purpose"],
            "additionalProperties": false
        })
    }
    fn check(&self, input: &SecretRequestInput) -> Result<(), String> {
        if !valid_name(&input.name) {
            return Err(
                "name: upper-case letters, digits and _, starting with a letter, 2 to 41 characters (e.g. FLY_TOKEN)".into()
            );
        }
        let len = input.purpose.trim().chars().count();
        if len == 0 || len > MAX_PURPOSE {
            return Err(format!("purpose: 1 to {MAX_PURPOSE} characters"));
        }
        Ok(())
    }
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Read
    }
    /// Marv's own sentence: the value is never in it.
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Marv
    }
    fn label(&self, input: &SecretRequestInput) -> String {
        input.name.clone()
    }

    async fn run(&self, input: &SecretRequestInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let name = input.name.as_str();
        if matches!(ctx.mode, CallMode::Woken | CallMode::Radio) {
            return Err(ToolError::new(
                "Secrets can only be asked for in a turn the user started; another agent's message started this one. Say in your reply what you need.",
            ));
        }
        let store = &ctx.user_secrets;
        if store.get(name).is_some() {
            return Ok(available(name, format!("{name} already given")));
        }
        if let Some(spec) = store.configured(name).map(str::to_string) {
            let value = store
                .resolve(&spec)
                .await
                .map_err(|why| ToolError::new(format!("Marv couldn't read {name} from the user's config: {why}")))?;
            store.insert(name, &value).map_err(ToolError::new)?;
            return Ok(available(name, format!("Marv read {name} from your config")));
        }
        if let Some(value) = store.from_env(name).map(str::to_string) {
            store.insert(name, &value).map_err(ToolError::new)?;
            return Ok(available(name, format!("Marv read {name} from its environment")));
        }
        let headless = format!(
            "There's no one to give secrets here. In marv -p a secret must be in the \"secrets\" of the user's ~/.marv/config.json or in Marv's environment as {}. Say in your reply what you need.",
            env_name(name)
        );
        let asker = match (&ctx.asker, ctx.mode) {
            (_, CallMode::Headless) | (None, _) => return Err(ToolError::new(headless)),
            (Some(asker), _) => asker,
        };
        let request = SecretAsk { name: name.to_string(), purpose: input.purpose.trim().to_string() };
        let answer = tokio::select! {
            answer = asker.secret(request) => answer,
            _ = ctx.cancel.cancelled() => return Ok(dismissed()),
        };
        match answer {
            SecretAnswer::Value(value) => {
                store.insert(name, &value.0).map_err(ToolError::new)?;
                Ok(available(name, format!("you gave {name}")))
            }
            SecretAnswer::Command(command) => {
                // The person typed this command themselves, at the masked input: it's theirs to run, like a hook.
                let value = store
                    .resolve(&format!("command:{command}"))
                    .await
                    .map_err(|why| ToolError::new(format!("The user's command for {name} failed: {why}")))?;
                store.insert(name, &value).map_err(ToolError::new)?;
                Ok(available(name, format!("{name} read by your command")))
            }
            SecretAnswer::Unavailable(why) => Err(ToolError::new(format!("{why}. {headless}"))),
            SecretAnswer::Dismissed => Ok(dismissed()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{builtin_tools, run_tool};
    use crate::secrets::SecretStore;
    use crate::types::{AskAnswer, AskRequest, Asker, SecretValue};
    use marv_core::ToolCall;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    const FLY: &str = "fly-guard-0123456789abcdef";

    fn call(name: &str) -> ToolCall {
        let args = json!({"name": name, "purpose": "Deploy the app to Fly.io"});
        ToolCall { id: "c1".into(), name: SECRET_REQUEST.into(), arguments: args.to_string() }
    }

    struct Fixed(SecretAnswer, Mutex<Vec<SecretAsk>>);
    #[async_trait]
    impl Asker for Fixed {
        async fn ask(&self, _: AskRequest) -> AskAnswer {
            AskAnswer::Dismissed
        }
        async fn secret(&self, request: SecretAsk) -> SecretAnswer {
            self.1.lock().unwrap().push(request);
            self.0.clone()
        }
    }

    fn ctx_with(answer: SecretAnswer, store: SecretStore) -> (ToolContext, Arc<Fixed>) {
        let asker = Arc::new(Fixed(answer, Mutex::default()));
        let ctx = ToolContext { asker: Some(asker.clone()), user_secrets: Arc::new(store), ..ToolContext::new("/tmp") };
        (ctx, asker)
    }

    #[tokio::test]
    async fn a_typed_value_is_kept_and_only_its_name_comes_back() {
        let (ctx, asker) = ctx_with(SecretAnswer::Value(SecretValue(FLY.into())), SecretStore::default());
        let r = run_tool(&call("FLY_TOKEN"), &ctx, builtin_tools()).await;
        assert!(!r.result.is_error, "{}", r.result.output);
        assert!(r.result.output.contains("$MARV_SECRET_FLY_TOKEN") && !r.result.output.contains(FLY));
        assert!(r.result.approval.is_none(), "asking is never an approval");
        assert_eq!(r.result.provenance, marv_core::Provenance::Marv);
        assert_eq!(ctx.user_secrets.get("FLY_TOKEN").as_deref(), Some(FLY));
        assert_eq!(
            asker.1.lock().unwrap()[0],
            SecretAsk { name: "FLY_TOKEN".into(), purpose: "Deploy the app to Fly.io".into() }
        );
        // Asked again: already given, nobody is asked.
        run_tool(&call("FLY_TOKEN"), &ctx, builtin_tools()).await;
        assert_eq!(asker.1.lock().unwrap().len(), 1);
        // A name that isn't a secret's is refused before anyone is asked.
        let bad = run_tool(&call("fly"), &ctx, builtin_tools()).await;
        assert!(bad.result.is_error && bad.result.invalid.is_some(), "{}", bad.result.output);
    }

    #[tokio::test]
    async fn the_users_config_and_marvs_environment_answer_without_asking() {
        let resolve: Arc<crate::secrets::ResolveSecret> = Arc::new(|spec: &str| match spec {
            "command:pass show fly/token" => Ok(FLY.to_string()),
            other => Err(format!("unexpected {other}")),
        });
        let env = BTreeMap::from([("MARV_SECRET_NPM".to_string(), "npm-guard-0123456789".to_string())]);
        let configured = BTreeMap::from([("FLY_TOKEN".to_string(), "command:pass show fly/token".to_string())]);
        let (ctx, asker) = ctx_with(SecretAnswer::Dismissed, SecretStore::new(configured, &env, Some(resolve)));
        let r = run_tool(&call("FLY_TOKEN"), &ctx, builtin_tools()).await;
        assert_eq!(r.result.summary, "Marv read FLY_TOKEN from your config");
        let r = run_tool(&call("NPM"), &ctx, builtin_tools()).await;
        assert_eq!(r.result.summary, "Marv read NPM from its environment");
        assert!(asker.1.lock().unwrap().is_empty());
        assert_eq!(ctx.user_secrets.get("NPM").as_deref(), Some("npm-guard-0123456789"));
    }

    #[tokio::test]
    async fn a_command_the_person_typed_is_run_and_its_line_kept() {
        let resolve: Arc<crate::secrets::ResolveSecret> = Arc::new(|spec: &str| {
            assert_eq!(spec, "command:op read op://dev/fly");
            Ok(FLY.to_string())
        });
        let store = SecretStore::new(BTreeMap::new(), &BTreeMap::new(), Some(resolve));
        let (ctx, _) = ctx_with(SecretAnswer::Command("op read op://dev/fly".into()), store);
        let r = run_tool(&call("FLY_TOKEN"), &ctx, builtin_tools()).await;
        assert_eq!(r.result.summary, "FLY_TOKEN read by your command", "{}", r.result.output);
        assert_eq!(ctx.user_secrets.get("FLY_TOKEN").as_deref(), Some(FLY));
    }

    #[tokio::test]
    async fn headless_woken_radio_and_subagents_never_reach_the_person() {
        for mode in [CallMode::Headless, CallMode::Woken, CallMode::Radio, CallMode::Subagent { unattended: false }] {
            let (ctx, asker) = ctx_with(SecretAnswer::Value(SecretValue(FLY.into())), SecretStore::default());
            let r = run_tool(&call("FLY_TOKEN"), &ToolContext { mode, ..ctx.clone() }, builtin_tools()).await;
            assert!(r.result.is_error, "{mode:?}: {}", r.result.output);
            assert!(asker.1.lock().unwrap().is_empty(), "{mode:?}: nobody is asked");
            assert!(ctx.user_secrets.get("FLY_TOKEN").is_none());
        }
        let (ctx, _) = ctx_with(SecretAnswer::Dismissed, SecretStore::default());
        let r = run_tool(&call("FLY_TOKEN"), &ToolContext { mode: CallMode::Headless, ..ctx }, builtin_tools()).await;
        assert!(r.result.output.contains("MARV_SECRET_FLY_TOKEN") && r.result.output.contains("\"secrets\""));
    }

    #[tokio::test]
    async fn a_dismissed_or_short_value_keeps_nothing() {
        let (ctx, _) = ctx_with(SecretAnswer::Dismissed, SecretStore::default());
        let r = run_tool(&call("FLY_TOKEN"), &ctx, builtin_tools()).await;
        assert!(r.result.declined && !r.result.is_error);
        let (ctx, _) = ctx_with(SecretAnswer::Value(SecretValue("abc".into())), SecretStore::default());
        let r = run_tool(&call("FLY_TOKEN"), &ctx, builtin_tools()).await;
        assert!(r.result.is_error && r.result.output.contains("shorter than"), "{}", r.result.output);
        assert!(ctx.user_secrets.get("FLY_TOKEN").is_none());
    }
}
