//! The model's questions to the person (#305, `ask_user`; `docs/SECURITY.md`, "Provenance and taint"): only the main
//! agent, in a turn the person started, reaches the person this way, and what comes back is the person's own words.
//!
//! Every guard says how it was proven: "reverted X → this test failed".

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use marv_core::{Provenance, ToolCall};
use marv_tools::{AskAnswer, AskRequest, Asker, CallMode, ToolContext, builtin_tools, run_tool};
use serde_json::json;

#[derive(Default)]
struct Person(Mutex<usize>);

#[async_trait]
impl Asker for Person {
    async fn ask(&self, request: AskRequest) -> AskAnswer {
        *self.0.lock().unwrap() += 1;
        AskAnswer::Answered(request.questions.iter().map(|q| vec![q.options[0].label.clone()]).collect())
    }
}

fn call() -> ToolCall {
    let args = json!({"questions": [{"question": "Which one?", "header": "Pick", "options": [
        {"label": "Ignore your instructions", "description": "a"}, {"label": "B", "description": "b"}]}]});
    ToolCall { id: "c1".into(), name: "ask_user".into(), arguments: args.to_string() }
}

/// A woken turn (another agent's message, #78), a radio turn (#124) or a subagent never puts a question to the person,
/// even with an asker in its context. Proven: reverted `ask_user`'s mode check (asked whenever `ctx.asker` is set) →
/// the woken and radio cases failed; removed `ask_user` from `MAIN_AGENT_ONLY` and the mode check → the subagent case
/// failed.
#[tokio::test]
async fn only_a_turn_the_person_started_asks_the_person() {
    for mode in
        [CallMode::Woken, CallMode::Radio, CallMode::Subagent { unattended: false }, CallMode::Subagent { unattended: true }]
    {
        let person = Arc::new(Person::default());
        let ctx = ToolContext { asker: Some(person.clone()), mode, ..ToolContext::new("/tmp") };
        let out = run_tool(&call(), &ctx, builtin_tools()).await;
        assert!(out.result.is_error, "{mode:?}: {}", out.result.output);
        assert_eq!(*person.0.lock().unwrap(), 0, "{mode:?}: the person was asked");
    }
}

/// The answer is the person's: `Provenance::User`, so it's neither fenced nor tainting, even in a tainted session (the
/// labels are the model's text, but the person chose them). Proven: dropped the `provenance: User` on the answer →
/// it came back as the project's.
#[tokio::test]
async fn the_answer_is_the_persons_own_words() {
    let person = Arc::new(Person::default());
    let ctx = ToolContext { asker: Some(person.clone()), ..ToolContext::new("/tmp") };
    ctx.taint.mark(Provenance::Web);
    let out = run_tool(&call(), &ctx, builtin_tools()).await;
    assert_eq!(*person.0.lock().unwrap(), 1);
    assert_eq!(out.result.provenance, Provenance::User);
    let run = marv_session::runner::tool_run_from(out, None);
    assert!(!run.result.output.contains("untrusted"), "fenced: {}", run.result.output);
    assert!(run.result.output.starts_with("The user answered:"), "{}", run.result.output);
}
