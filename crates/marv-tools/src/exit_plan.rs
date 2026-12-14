//! `exit_plan`: plan mode's way out (#303). Offered only while the session is in plan mode.
//!
//! marv-rs only (Claude Code's `ExitPlanMode` is the model). In plan mode the session leaves every tool that changes
//! something out of the list it sends; the model explores, then calls `exit_plan` with its plan as Markdown. The person
//! sees the plan and picks (through [`ToolContext::asker`], as `ask_user` asks):
//! - **approve and run**: plan mode ends at once ([`PlanModeHost::approve`]): the rest of this turn has every tool
//!   again, with the usual asks, and the plan's list items seed the plan checklist ([`plan_items`]);
//! - **approve and run with yolo**: the same, and this turn's calls run as in yolo (where yolo is allowed);
//! - **keep planning**, optionally with what to change (typed in "Other"): plan mode goes on, and the model reads the
//!   person's words as the call's result.
//!
//! In `marv -p --mode plan` ([`PlanModeHost::headless`]) nobody approves: the plan is the run's result (headless puts
//! it in the JSON), the model is told to stop, and nothing is carried out.
//!
//! Kind Read: it changes nothing itself, and the approval it asks for is the person's choice above, not a scope.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::ask_user::NO_ONE_TO_ASK;
use crate::floor::CallMode;
use crate::plan::MAX_PLAN_ITEMS;
use crate::types::{
    AskAnswer, AskRequest, PlanItem, PlanStatus, Question, QuestionOption, Tool, ToolContext, ToolError, ToolOutput,
};

/// A plan, not a design document: what the person can read before deciding.
pub const MAX_PLAN_CHARS: usize = 20_000;
/// A checklist item's length (the plan tool's own limit).
const MAX_ITEM_CHARS: usize = 200;

pub const EXIT_PLAN: &str = "exit_plan";
pub const APPROVE: &str = "Approve and run";
pub const APPROVE_YOLO: &str = "Approve and run with yolo";
pub const KEEP_PLANNING: &str = "Keep planning";

pub const EXIT_PLAN_DESCRIPTION: &str = "Plan mode only: hand the user your plan for approval. Call it once you've explored enough to know what to change: plan is Markdown, a one-line goal and then the steps as a list (each a short, concrete change or check, naming the files). The user approves it, and then every tool is back and you carry it out in this same turn; or they ask you to keep planning and say what to change. Don't call it for a question: use ask_user for that.";

/// What `exit_plan` needs from the session: only the main agent's context has one, and only in plan mode.
pub trait PlanModeHost: Send + Sync {
    /// `marv -p --mode plan`: nobody approves; the plan is the run's result and nothing is carried out.
    fn headless(&self) -> bool;
    /// The person approved `items`: plan mode ends now (the rest of the turn has every tool), the items replace the
    /// plan checklist, and with `yolo` this turn's calls run as in yolo. Returns whether yolo was granted (never where
    /// yolo isn't allowed, the home folder or above it).
    fn approve(&self, items: Vec<PlanItem>, yolo: bool) -> bool;
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExitPlanInput {
    pub plan: String,
}

pub struct ExitPlan;

/// The checklist a plan seeds: its top-level list items (`-`, `*`, `+`, `1.` or `1)`, a `[ ]`/`[x]` box dropped), in
/// order, all pending, at most [`MAX_PLAN_ITEMS`], each cut to the plan tool's length. Nested items and prose are
/// details of the step above them, not steps. A plan without a list seeds nothing.
pub fn plan_items(markdown: &str) -> Vec<PlanItem> {
    let items: Vec<(usize, String)> = markdown.lines().filter_map(list_item).collect();
    let top = items.iter().map(|(indent, _)| *indent).min().unwrap_or(0);
    items
        .into_iter()
        .filter(|(indent, _)| *indent == top)
        .map(|(_, text)| text)
        .filter(|text| !text.is_empty())
        .take(MAX_PLAN_ITEMS)
        .map(|text| PlanItem { text: cut(&text, MAX_ITEM_CHARS), status: PlanStatus::Pending })
        .collect()
}

/// A Markdown list item's indent and text, without its marker or box. None: not a list item.
fn list_item(line: &str) -> Option<(usize, String)> {
    let indent = line.len() - line.trim_start().len();
    let rest = line.trim_start();
    let after = if let Some(r) = rest.strip_prefix("- ").or_else(|| rest.strip_prefix("* ")).or_else(|| rest.strip_prefix("+ ")) {
        r
    } else {
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        let r = &rest[digits..];
        if digits == 0 || digits > 3 {
            return None;
        }
        r.strip_prefix(". ").or_else(|| r.strip_prefix(") "))?
    };
    let after = after.trim();
    let after = ["[ ] ", "[x] ", "[X] "].iter().find_map(|b| after.strip_prefix(b)).unwrap_or(after);
    Some((indent, after.trim().to_string()))
}

fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// The question the person answers about the plan.
pub fn plan_question() -> Question {
    let option = |label: &str, description: &str| QuestionOption {
        label: label.into(),
        description: description.into(),
        recommended: false,
    };
    Question {
        question: "Run this plan?".into(),
        header: "Plan".into(),
        options: vec![
            option(APPROVE, "carry it out now; changes and commands ask as usual"),
            option(APPROVE_YOLO, "carry it out now; edits and sandboxed commands run without asking this turn"),
            option(KEEP_PLANNING, "stay in plan mode (type below instead to say what to change)"),
        ],
        multi_select: false,
    }
}

fn marv(output: String, summary: &str) -> ToolOutput {
    ToolOutput { provenance: marv_core::Provenance::Marv, ..ToolOutput::ok(output, summary) }
}

#[async_trait]
impl Tool for ExitPlan {
    type Input = ExitPlanInput;

    fn name(&self) -> &str {
        EXIT_PLAN
    }
    fn description(&self) -> &str {
        EXIT_PLAN_DESCRIPTION
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "plan": {"type": "string", "minLength": 1, "maxLength": MAX_PLAN_CHARS, "description": "the plan in Markdown: a one-line goal, then the steps as a list"}
            },
            "required": ["plan"],
            "additionalProperties": false
        })
    }
    fn check(&self, input: &ExitPlanInput) -> Result<(), String> {
        let chars = input.plan.trim().chars().count();
        if chars == 0 || chars > MAX_PLAN_CHARS {
            return Err(format!("plan: 1 to {MAX_PLAN_CHARS} characters"));
        }
        Ok(())
    }
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Read
    }
    /// Marv's own words, and (keep planning) the person's: set on each result.
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::User
    }
    fn label(&self, _input: &ExitPlanInput) -> String {
        "Plan".into()
    }

    async fn run(&self, input: &ExitPlanInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let Some(host) = &ctx.plan_mode else {
            return Err(ToolError::new("Plan mode is off: there's no plan to hand in. Carry on with the task."));
        };
        let items = plan_items(&input.plan);
        if host.headless() {
            let mut out = marv(
                "The plan is this run's result (marv -p --mode plan): nobody approves it here, and nothing is carried out. End your turn now with a one-line summary; don't call any more tools.".into(),
                "plan handed in",
            );
            out.plan = (!items.is_empty()).then_some(items);
            return Ok(out);
        }
        let asker = match (&ctx.asker, ctx.mode) {
            (Some(asker), CallMode::Person) => asker,
            _ => return Err(ToolError::new(format!("{NO_ONE_TO_ASK} to approve a plan. Say in your reply what you'd do."))),
        };
        let request = AskRequest { questions: vec![plan_question()], plan: Some(input.plan.clone()) };
        let answer = tokio::select! {
            answer = asker.ask(request) => answer,
            _ = ctx.cancel.cancelled() => AskAnswer::Dismissed,
        };
        let picked = match answer {
            AskAnswer::Answered(mut answers) if !answers.is_empty() => answers.swap_remove(0),
            AskAnswer::Unavailable(why) => return Err(ToolError::new(why)),
            _ => {
                return Ok(ToolOutput {
                    declined: true,
                    ..marv("The user closed the plan without approving it.".into(), "dismissed")
                });
            }
        };
        let said: Vec<&str> =
            picked.iter().map(String::as_str).filter(|a| ![APPROVE, APPROVE_YOLO, KEEP_PLANNING].contains(a)).collect();
        let said = said.join(" ");
        let yolo = picked.iter().any(|a| a == APPROVE_YOLO);
        if yolo || picked.iter().any(|a| a == APPROVE) {
            let steps = items.len();
            let granted = host.approve(items.clone(), yolo);
            let mut text =
                String::from("The user approved the plan. Plan mode is off: every tool is back for the rest of this turn");
            text.push_str(match (yolo, granted) {
                (true, true) => ", and edits and sandboxed commands run without asking (yolo) this turn.",
                (true, false) => "; yolo isn't allowed in this folder, so changes and commands ask as usual.",
                _ => "; changes and commands ask as usual.",
            });
            if steps > 0 {
                text.push_str(&format!(
                    " The plan checklist holds its {steps} steps: mark each in_progress and done with the plan tool as you go."
                ));
            }
            text.push_str(" Carry out the plan now.");
            let mut out = marv(text, if yolo && granted { "approved (yolo)" } else { "approved" });
            if !said.is_empty() {
                out.output.push_str(&format!("\n\nThe user also said: {said}"));
                out.provenance = marv_core::Provenance::User;
            }
            out.plan = (steps > 0 && ctx.plan.is_some()).then_some(items);
            return Ok(out);
        }
        let text = if said.is_empty() {
            "The user wants to keep planning. You're still in plan mode: explore further or ask with ask_user, then call exit_plan again with the revised plan.".to_string()
        } else {
            format!(
                "The user wants to keep planning, and said: {said}\n\nYou're still in plan mode: revise the plan, then call exit_plan again."
            )
        };
        Ok(ToolOutput { provenance: marv_core::Provenance::User, ..marv(text, "keep planning") })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{builtin_tools, run_tool};
    use crate::types::Asker;
    use marv_core::ToolCall;
    use std::sync::{Arc, Mutex};

    #[test]
    fn list_items_seed_the_checklist() {
        let plan = "Goal: add a cache.\n\n1. Read `src/db.rs`\n   - note the call sites\n2) Add `Cache` in src/cache.rs\n\nThen:\n- [ ] Run the tests\n* [x] Update the docs\n";
        let texts: Vec<String> = plan_items(plan).into_iter().map(|i| i.text).collect();
        assert_eq!(texts, ["Read `src/db.rs`", "Add `Cache` in src/cache.rs", "Run the tests", "Update the docs"]);
        assert!(plan_items(plan).iter().all(|i| i.status == PlanStatus::Pending));
        assert!(plan_items("Just prose, no list.").is_empty());
        let long: String = (0..30).map(|i| format!("- step {i}\n")).collect();
        assert_eq!(plan_items(&long).len(), MAX_PLAN_ITEMS);
        let wide = format!("- {}", "x".repeat(300));
        assert_eq!(plan_items(&wide)[0].text.chars().count(), MAX_ITEM_CHARS);
        // Not list markers: a number without a dot, a dash without a space.
        assert!(plan_items("2026 was\n-not a list").is_empty());
    }

    #[test]
    fn the_schema_holds_the_limits() {
        let parse = |v: Value| serde_json::from_value::<ExitPlanInput>(v);
        assert!(parse(json!({"plan": "x", "extra": 1})).is_err());
        assert!(ExitPlan.check(&parse(json!({"plan": "  "})).unwrap()).is_err());
        assert!(ExitPlan.check(&parse(json!({"plan": "x".repeat(MAX_PLAN_CHARS + 1)})).unwrap()).is_err());
        assert_eq!(ExitPlan.schema()["required"], json!(["plan"]));
    }

    #[derive(Default)]
    struct Host {
        headless: bool,
        approved: Mutex<Vec<(Vec<PlanItem>, bool)>>,
    }
    impl PlanModeHost for Host {
        fn headless(&self) -> bool {
            self.headless
        }
        fn approve(&self, items: Vec<PlanItem>, yolo: bool) -> bool {
            self.approved.lock().unwrap().push((items, yolo));
            true
        }
    }

    struct Picks(AskAnswer, Mutex<Vec<AskRequest>>);
    #[async_trait]
    impl Asker for Picks {
        async fn ask(&self, request: AskRequest) -> AskAnswer {
            self.1.lock().unwrap().push(request);
            self.0.clone()
        }
    }

    fn call() -> ToolCall {
        ToolCall { id: "c1".into(), name: "exit_plan".into(), arguments: json!({"plan": "Goal\n\n- one\n- two"}).to_string() }
    }

    fn context(host: &Arc<Host>, answer: AskAnswer) -> (ToolContext, Arc<Picks>) {
        let asker = Arc::new(Picks(answer, Mutex::default()));
        let ctx = ToolContext { plan_mode: Some(host.clone()), asker: Some(asker.clone()), ..ToolContext::new("/tmp") };
        (ctx, asker)
    }

    #[tokio::test]
    async fn approving_ends_plan_mode_and_seeds_the_checklist() {
        let host = Arc::new(Host::default());
        let (ctx, asker) = context(&host, AskAnswer::Answered(vec![vec![APPROVE.into()]]));
        let r = run_tool(&call(), &ctx, builtin_tools()).await;
        assert!(!r.result.is_error && !r.result.declined, "{}", r.result.output);
        assert!(r.result.output.starts_with("The user approved the plan. Plan mode is off"), "{}", r.result.output);
        assert!(r.result.output.contains("holds its 2 steps"), "{}", r.result.output);
        {
            let approved = host.approved.lock().unwrap();
            assert_eq!(approved.len(), 1);
            assert_eq!(approved[0].0.iter().map(|i| i.text.as_str()).collect::<Vec<_>>(), ["one", "two"]);
            assert!(!approved[0].1, "no yolo");
            let asked = asker.1.lock().unwrap();
            assert_eq!(asked[0].plan.as_deref(), Some("Goal\n\n- one\n- two"));
            assert_eq!(asked[0].questions, vec![plan_question()]);
        }

        let host = Arc::new(Host::default());
        let (ctx, _) = context(&host, AskAnswer::Answered(vec![vec![APPROVE_YOLO.into()]]));
        let r = run_tool(&call(), &ctx, builtin_tools()).await;
        assert!(r.result.output.contains("without asking (yolo)"), "{}", r.result.output);
        assert!(host.approved.lock().unwrap()[0].1);
    }

    #[tokio::test]
    async fn keep_planning_carries_the_persons_words() {
        let host = Arc::new(Host::default());
        let (ctx, _) = context(&host, AskAnswer::Answered(vec![vec!["use SQLite instead".into()]]));
        let r = run_tool(&call(), &ctx, builtin_tools()).await;
        assert!(r.result.output.contains("keep planning, and said: use SQLite instead"), "{}", r.result.output);
        assert_eq!(r.result.provenance, marv_core::Provenance::User);
        assert!(host.approved.lock().unwrap().is_empty(), "still in plan mode");
        let (ctx, _) = context(&host, AskAnswer::Answered(vec![vec![KEEP_PLANNING.into()]]));
        let r = run_tool(&call(), &ctx, builtin_tools()).await;
        assert!(r.result.output.starts_with("The user wants to keep planning."), "{}", r.result.output);
        let (ctx, _) = context(&host, AskAnswer::Dismissed);
        assert!(run_tool(&call(), &ctx, builtin_tools()).await.result.declined);
    }

    #[tokio::test]
    async fn headless_the_plan_is_the_result_and_nobody_is_asked() {
        let host = Arc::new(Host { headless: true, ..Host::default() });
        let (ctx, asker) = context(&host, AskAnswer::Answered(vec![vec![APPROVE.into()]]));
        let r = run_tool(&call(), &ctx, builtin_tools()).await;
        assert!(r.result.output.contains("nothing is carried out"), "{}", r.result.output);
        assert!(asker.1.lock().unwrap().is_empty() && host.approved.lock().unwrap().is_empty());
        // Outside plan mode it isn't there to call.
        let r = run_tool(&call(), &ToolContext::new("/tmp"), builtin_tools()).await;
        assert!(r.result.is_error && r.result.output.contains("Plan mode is off"), "{}", r.result.output);
    }
}
