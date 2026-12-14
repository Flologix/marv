//! `ask_user`: one to four multiple-choice questions for the person, instead of a guess (#305).
//!
//! marv-rs only (Marv has no such tool; Claude Code's `AskUserQuestion` is the model). The model stops and asks; the
//! TUI shows a picker in the prompt's place (arrows, Enter, space to toggle a multi-select, and an "Other" row to type
//! an answer of one's own); the answer comes back as the call's result.
//!
//! - **Who answers.** [`ToolContext::asker`]: the session sets it for the main agent in a turn the person started (the
//!   TUI's picker; `marv -p --answers <file>` answers from the file, and without it `marv -p` has none). A subagent
//!   never has one and isn't offered the tool (`floor::MAIN_AGENT_ONLY`); a woken or radio turn has no person at the
//!   prompt, so the call is refused there whatever the context holds.
//! - **Never asks for approval** (`kind` Read): asking *is* the question to the person; there's nothing to approve.
//! - **Provenance `User`.** The result is the person's own words (the labels they picked, the text they typed), so it
//!   never taints, like a declined call's reason (#185). The questions are the model's and are shown through
//!   `printable()` by whoever draws them.
//! - **A recommendation, the person's decision.** An option may carry `recommended: true` (at most one per
//!   question, [`check_questions`]): the picker marks it "(recommended)" and its cursor starts there, so Enter takes
//!   it and the choice stays the person's. No option marked is fine (a question of taste).
//! - **Dismissed** (Esc, or the turn stopped): the call is declined and the run stops, so the person can say what they
//!   want instead.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::floor::CallMode;
use crate::types::{AskAnswer, AskRequest, Question, Tool, ToolContext, ToolError, ToolOutput};

pub const MAX_QUESTIONS: usize = 4;
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 4;
/// A header is a tag, not a sentence: it has to fit beside the picker's counter.
pub const MAX_HEADER: usize = 20;
const MAX_QUESTION: usize = 300;
const MAX_LABEL: usize = 60;
const MAX_DESCRIPTION: usize = 200;
/// The picker's own row for a typed answer: no option may take its name.
pub const OTHER: &str = "Other";

/// The cue is here, in the tool's description, not in the system prompt: the prompt stays the same bytes with or
/// without the tool, and the description is read exactly when the model weighs a call.
pub const ASK_USER_DESCRIPTION: &str = "Ask the user 1-4 multiple-choice questions and wait for the answers. Use it when a wrong guess would be costly: the request can mean quite different things, a choice changes a lot of work (which library, which approach, what to keep), or only the user knows (taste, priorities, their setup). Don't ask about trivia you can decide or find out yourself by reading the project, and don't ask for permission to do what was asked. Give each question 2-4 distinct options with a one-line description each. When you have a view, mark the option you recommend with recommended: true, put it first, and say why in its description; mark none when it's purely the user's taste. The user can always type their own answer instead.";

/// What nobody-to-ask says: `marv -p` without `--answers`, a woken or radio turn, an SDK session without an asker.
pub const NO_ONE_TO_ASK: &str = "There's no one to answer questions here";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskUserInput {
    pub questions: Vec<Question>,
}

pub struct AskUser;

/// The answers as the model reads them: each question, then what the person chose or typed.
pub fn answers_text(questions: &[Question], answers: &[Vec<String>]) -> String {
    let mut out = String::from("The user answered:");
    for (q, a) in questions.iter().zip(answers) {
        let answer = if a.is_empty() { "(no answer)".to_string() } else { a.join(", ") };
        out.push_str(&format!("\n- {} → {answer}", q.question.trim()));
    }
    out
}

#[async_trait]
impl Tool for AskUser {
    type Input = AskUserInput;

    fn name(&self) -> &str {
        "ask_user"
    }
    fn description(&self) -> &str {
        ASK_USER_DESCRIPTION
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_QUESTIONS,
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": {"type": "string", "minLength": 1, "maxLength": MAX_QUESTION, "description": "the whole question, ending in a question mark"},
                            "header": {"type": "string", "minLength": 1, "maxLength": MAX_HEADER, "description": "a short tag shown above it, e.g. \"Database\""},
                            "options": {
                                "type": "array",
                                "minItems": MIN_OPTIONS,
                                "maxItems": MAX_OPTIONS,
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "label": {"type": "string", "minLength": 1, "maxLength": MAX_LABEL, "description": "what the user picks, a few words"},
                                        "description": {"type": "string", "maxLength": MAX_DESCRIPTION, "description": "what picking it means, one short sentence"},
                                        "recommended": {"type": "boolean", "description": "the option you recommend (at most one per question); say why in its description"}
                                    },
                                    "required": ["label", "description"],
                                    "additionalProperties": false
                                }
                            },
                            "multi_select": {"type": "boolean", "description": "the user may pick several options (default false)"}
                        },
                        "required": ["question", "header", "options"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["questions"],
            "additionalProperties": false
        })
    }
    fn check(&self, input: &AskUserInput) -> Result<(), String> {
        check_questions(&input.questions)
    }
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Read
    }
    /// The person's own answers.
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::User
    }
    fn label(&self, input: &AskUserInput) -> String {
        let n = input.questions.len();
        match input.questions.first() {
            Some(q) if n == 1 => q.header.clone(),
            _ => format!("{n} questions"),
        }
    }

    async fn run(&self, input: &AskUserInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let asker = match (&ctx.asker, ctx.mode) {
            (Some(asker), CallMode::Person | CallMode::Headless) => asker,
            (_, CallMode::Woken | CallMode::Radio) => {
                return Err(ToolError::new(format!(
                    "{NO_ONE_TO_ASK}: another agent's message started this turn, not the user. Decide yourself and say what you assumed, or say in your reply what you need from them."
                )));
            }
            _ => {
                return Err(ToolError::new(format!(
                    "{NO_ONE_TO_ASK}. Decide yourself and say what you assumed, or say in your reply what you need from the user."
                )));
            }
        };
        let request = AskRequest { questions: input.questions.clone(), plan: None };
        tokio::select! {
            answer = asker.ask(request) => match answer {
                AskAnswer::Answered(answers) => {
                    let summary = if answers.len() == 1 { answers[0].join(", ") } else { "answered".into() };
                    let out = ToolOutput::ok(answers_text(&input.questions, &answers), summary);
                    Ok(ToolOutput { provenance: marv_core::Provenance::User, ..out })
                }
                AskAnswer::Unavailable(why) => Err(ToolError::new(why)),
                AskAnswer::Dismissed => Ok(dismissed()),
            },
            _ = ctx.cancel.cancelled() => Ok(dismissed()),
        }
    }
}

/// The person closed the questions (or stopped the turn): declined, so the run stops for them.
fn dismissed() -> ToolOutput {
    ToolOutput { declined: true, ..ToolOutput::ok("The user dismissed the questions without answering.", "dismissed") }
}

/// What serde can't check: the counts, the lengths, distinct questions and labels, and no option called "Other".
/// Shared with `exit_plan`'s own question and the TUI's picker tests.
pub fn check_questions(questions: &[Question]) -> Result<(), String> {
    let n = questions.len();
    if n == 0 || n > MAX_QUESTIONS {
        return Err(format!("questions: 1 to {MAX_QUESTIONS} questions"));
    }
    for (i, q) in questions.iter().enumerate() {
        let len = |s: &str| s.trim().chars().count();
        if len(&q.question) == 0 || len(&q.question) > MAX_QUESTION {
            return Err(format!("questions.{i}.question: 1 to {MAX_QUESTION} characters"));
        }
        if len(&q.header) == 0 || len(&q.header) > MAX_HEADER {
            return Err(format!("questions.{i}.header: 1 to {MAX_HEADER} characters"));
        }
        if questions[..i].iter().any(|p| p.question.trim() == q.question.trim()) {
            return Err(format!("questions.{i}.question: each question must be different"));
        }
        if q.options.len() < MIN_OPTIONS || q.options.len() > MAX_OPTIONS {
            return Err(format!("questions.{i}.options: {MIN_OPTIONS} to {MAX_OPTIONS} options"));
        }
        if q.options.iter().filter(|o| o.recommended).count() > 1 {
            return Err(format!("questions.{i}.options: recommend at most one option"));
        }
        for (j, o) in q.options.iter().enumerate() {
            if len(&o.label) == 0 || len(&o.label) > MAX_LABEL {
                return Err(format!("questions.{i}.options.{j}.label: 1 to {MAX_LABEL} characters"));
            }
            if o.description.chars().count() > MAX_DESCRIPTION {
                return Err(format!("questions.{i}.options.{j}.description: at most {MAX_DESCRIPTION} characters"));
            }
            if o.label.trim().eq_ignore_ascii_case(OTHER) {
                return Err(format!(
                    "questions.{i}.options.{j}.label: \"{OTHER}\" is added by Marv (the user types their own answer there)"
                ));
            }
            if q.options[..j].iter().any(|p| p.label.trim() == o.label.trim()) {
                return Err(format!("questions.{i}.options.{j}.label: each option must be different"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{builtin_tools, run_tool};
    use crate::types::{Asker, QuestionOption};
    use marv_core::ToolCall;
    use std::sync::{Arc, Mutex};

    fn question(text: &str, labels: &[&str]) -> Value {
        json!({
            "question": text,
            "header": "Pick",
            "options": labels.iter().map(|l| json!({"label": l, "description": format!("{l} it")})).collect::<Vec<_>>(),
        })
    }

    fn call(questions: Value) -> ToolCall {
        ToolCall { id: "c1".into(), name: "ask_user".into(), arguments: json!({ "questions": questions }).to_string() }
    }

    struct Fixed(AskAnswer, Mutex<Vec<AskRequest>>);
    #[async_trait]
    impl Asker for Fixed {
        async fn ask(&self, request: AskRequest) -> AskAnswer {
            self.1.lock().unwrap().push(request);
            self.0.clone()
        }
    }

    fn asking(answer: AskAnswer) -> (ToolContext, Arc<Fixed>) {
        let asker = Arc::new(Fixed(answer, Mutex::default()));
        (ToolContext { asker: Some(asker.clone()), ..ToolContext::new("/tmp") }, asker)
    }

    #[test]
    fn the_schema_and_check_hold_the_limits() {
        let ok = |q: Value| AskUser.check(&serde_json::from_value::<AskUserInput>(json!({ "questions": q })).unwrap());
        assert!(ok(json!([question("Which one?", &["A", "B"])])).is_ok());
        assert!(ok(json!([])).unwrap_err().contains("1 to 4 questions"));
        let five: Vec<Value> = (0..5).map(|i| question(&format!("Q{i}?"), &["A", "B"])).collect();
        assert!(ok(json!(five)).unwrap_err().contains("1 to 4 questions"));
        assert!(ok(json!([question("Which?", &["A"])])).unwrap_err().contains("2 to 4 options"));
        assert!(ok(json!([question("Which?", &["A", "B", "C", "D", "E"])])).unwrap_err().contains("2 to 4 options"));
        assert!(ok(json!([question("Which?", &["A", "A"])])).unwrap_err().contains("each option must be different"));
        assert!(ok(json!([question("Which?", &["A", "other"])])).unwrap_err().contains("added by Marv"));
        assert!(ok(json!([question("Same?", &["A", "B"]), question("Same?", &["C", "D"])])).unwrap_err().contains("different"));
        let mut long = question("Which?", &["A", "B"]);
        long["header"] = json!("a header far too long to fit");
        assert!(ok(json!([long])).unwrap_err().contains("header"));
        // One recommendation per question at most; none is fine.
        let mut one = question("Which?", &["A", "B"]);
        one["options"][0]["recommended"] = json!(true);
        assert!(ok(json!([one.clone()])).is_ok());
        one["options"][1]["recommended"] = json!(true);
        assert!(ok(json!([one])).unwrap_err().contains("recommend at most one option"));
        // Unknown fields are refused, like every built-in tool's.
        let extra = json!({"questions": [question("Which?", &["A", "B"])], "why": "x"});
        assert!(serde_json::from_value::<AskUserInput>(extra).is_err());
        let schema = AskUser.schema();
        assert_eq!(schema["properties"]["questions"]["maxItems"], 4);
        assert_eq!(schema["properties"]["questions"]["items"]["properties"]["options"]["minItems"], 2);
        assert!(AskUser.description().contains("when a wrong guess would be costly"));
        assert!(AskUser.description().contains("Don't ask about trivia"));
    }

    #[tokio::test]
    async fn the_answer_comes_back_as_the_persons_words() {
        let (ctx, asker) = asking(AskAnswer::Answered(vec![vec!["Postgres".into()], vec!["typed: keep it small".into()]]));
        let questions = json!([question("Which database?", &["Postgres", "SQLite"]), question("How big?", &["Small", "Big"])]);
        let r = run_tool(&call(questions), &ctx, builtin_tools()).await;
        assert!(!r.result.is_error, "{}", r.result.output);
        assert_eq!(r.result.output, "The user answered:\n- Which database? → Postgres\n- How big? → typed: keep it small");
        assert_eq!(r.result.provenance, marv_core::Provenance::User);
        assert!(r.result.approval.is_none(), "asking is never an approval");
        let asked = asker.1.lock().unwrap();
        assert_eq!(asked[0].questions.len(), 2);
        assert_eq!(
            asked[0].questions[0].options[0],
            QuestionOption { label: "Postgres".into(), description: "Postgres it".into(), recommended: false }
        );
        assert_eq!(asked[0].plan, None);
    }

    #[tokio::test]
    async fn without_anyone_to_ask_it_is_refused_readably() {
        let call = call(json!([question("Which?", &["A", "B"])]));
        let r = run_tool(&call, &ToolContext::new("/tmp"), builtin_tools()).await;
        assert!(r.result.is_error && r.result.output.contains(NO_ONE_TO_ASK), "{}", r.result.output);
        // marv -p without --answers: its asker says why.
        let (ctx, _) = asking(AskAnswer::Unavailable("no --answers file".into()));
        let r = run_tool(&call, &ctx, builtin_tools()).await;
        assert!(r.result.is_error && r.result.output.contains("no --answers file"), "{}", r.result.output);
        // A woken or radio turn has no person at the prompt, even with an asker in the context.
        for mode in [CallMode::Woken, CallMode::Radio] {
            let (ctx, asker) = asking(AskAnswer::Answered(vec![vec!["A".into()]]));
            let r = run_tool(&call, &ToolContext { mode, ..ctx }, builtin_tools()).await;
            assert!(r.result.is_error && r.result.output.contains("another agent's message"), "{mode:?}: {}", r.result.output);
            assert!(asker.1.lock().unwrap().is_empty(), "{mode:?}: nobody was asked");
        }
        // A subagent isn't offered it at all.
        let (ctx, asker) = asking(AskAnswer::Answered(vec![vec!["A".into()]]));
        let r = run_tool(&call, &ToolContext { mode: CallMode::Subagent { unattended: false }, ..ctx }, builtin_tools()).await;
        assert!(r.result.is_error, "{}", r.result.output);
        assert!(asker.1.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_dismissed_question_stops_the_run() {
        let (ctx, _) = asking(AskAnswer::Dismissed);
        let r = run_tool(&call(json!([question("Which?", &["A", "B"])])), &ctx, builtin_tools()).await;
        assert!(r.result.declined && !r.result.is_error);
    }
}
