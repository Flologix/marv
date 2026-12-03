//! Headless mode: `marv -p "<prompt>"`, one non-interactive turn in the current folder. Ports Marv's
//! `src/headless.ts`.
//!
//! Built on the SDK path (`marv_session::SessionBuilder`): it loads what the TUI loads (user + project sources), runs
//! one turn with no UI, and writes the final reply to stdout. Warnings go to stderr, so stdout stays the reply.
//!
//! SIGHUP or SIGTERM (#196, `crate::signals`) stops the turn and closes the session as the end of a turn does (≤ 2 s);
//! one during startup or a session-start hook means no turn. The exit code is then 128 + the signal's number, also
//! when the signal came after the reply was written, during the close. An ignored SIGHUP (`nohup`) stays ignored.
//!
//! Exit codes ([`ExitCode`]):
//! - 0: finished (the model answered normally);
//! - 1: an error (bad config, provider failure, bad arguments, unknown `--approve`);
//! - 2: stopped: step limit, output limit, or loop (no final answer);
//! - 3: an approval it couldn't get (refused, declined, interrupted). A refused call makes even a finished turn exit 3
//!   on purpose (Marv #38): whoever runs Marv should know it wanted something it couldn't do (`refused` says what).
//!
//! `--approve` answers "yes" (not "always", so each call is still checked) for its scopes and "unavailable" for
//! everything else: refused as an error the model can work around, not a decline that ends the turn. With
//! `--approve`, the step limit still stops: nobody can say "keep going". marv-rs (#59): before it stops, the model gets
//! one tools-off request to say what it finished, what's left and the next step; that is the reply, and the exit code
//! is still 2. marv-rs: `--approve mesh:<receptacle>`
//! pre-approves wires to that receptacle (docs/MESH.md); it never covers anything else, and yolo never wires.
//! marv-rs: a `must_ask` request (docs/SECURITY.md: egress once the session read untrusted content, a write to a
//! protected path) is one Marv asks a person about every time, even in yolo. `--approve` alone no longer answers it:
//! tainted egress also needs `--approve-tainted`, a protected-path write `--approve-protected`. Without them the call
//! is refused like any other (listed in `refused`, exit 3) with a stderr line naming the flag. Subagents reach the
//! same [`ScopeApprover`], so the same rule holds for them.
//! marv-rs (#305): the model's questions (`ask_user`) have nobody to answer them here. Without `--answers` they're
//! refused with a readable error (the model decides itself and says what it assumed); `--answers <file.json>` answers
//! them from a JSON object keyed by each question's text ([`HeadlessAsker`]), and a question the file doesn't cover is
//! refused the same way. Nothing ever waits for a person.
//! marv-rs (#303): `--mode plan` starts the session in plan mode (only reading tools, and `exit_plan`); the plan the
//! model hands in is the result's `plan` (JSON and stream-json), the model is told nothing will run, and the exit code
//! is the turn's as usual (0 when it ends normally).
//! A mesh message never starts a turn here (`mesh.wake`, #78, is the TUI's): the one turn reads what's in the inbox
//! when it starts and between steps, and anything later waits for whoever runs the next one.
//!
//! **Bug fix (Marv 0.3.0):** Marv's text output wrote the model's reply to the terminal raw, so a reply could carry
//! escape sequences (OSC 52 clipboard writes, title changes, cursor moves) or bidi overrides. Text output and stderr
//! messages go through `marv_core::printable()`. JSON output is JSON-escaped.

use std::sync::Arc;

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use marv_agent::LoopEvent;
use marv_core::printable;
use marv_session::ApprovalRecord;
use marv_session::Totals;
use marv_session::session::{SessionEvent, TurnEndReason};
use marv_tools::{ApprovalRequest, Approver, Decision};
use serde::Serialize;

use crate::cli::OutputFormat;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    Finished = 0,
    Error = 1,
    Stopped = 2,
    NeedsApproval = 3,
}

/// The scope names and their matching live in `marv_session::approvals` (`APPROVE_PREFIXES` there) — the same
/// list the config's `"approve"` and the TUI's `--approve` use (#98).
/// `marv -p --approve`'s approver: yes for the listed scopes, unavailable for the rest. A request Marv always asks a
/// person about (`must_ask`) needs its opt-in flag as well: `tainted` (`--approve-tainted`) for egress once the
/// session read untrusted content, `protected` (`--approve-protected`) for a write to a protected path.
#[derive(Debug, Clone, Default)]
pub struct ScopeApprover {
    pub prefixes: Vec<String>,
    pub tainted: bool,
    pub protected: bool,
}

/// How much of a refused call's label its stderr line shows.
const LABEL_CHARS: usize = 120;

impl ScopeApprover {
    fn covers(&self, key: &str) -> bool {
        // The same matching the seeded "always" scopes use (#98): the listed prefixes cover their keys, and a
        // background process or a git command with the network needs network as well.
        marv_session::approvals::prefix_covers(&self.prefixes, key)
    }

    /// Why a request its scopes cover is still refused (a `must_ask` one without its opt-in flag), for stderr.
    pub fn must_ask_refusal(&self, request: &ApprovalRequest) -> Option<String> {
        // One line on stderr whatever the label holds (a multi-line command): its first line, cut short.
        let line = request.label.lines().next().unwrap_or_default();
        let first: String = line.chars().take(LABEL_CHARS).collect();
        let cut = first.len() < request.label.trim_end().len();
        let what = format!("{} ({first}{})", request.tool, if cut { " …" } else { "" });
        if request.protected.is_some() {
            return (!self.protected).then(|| {
                format!("refused {what}: it writes a protected path; add --approve-protected to approve that in marv -p")
            });
        }
        // A memory in a tainted session is asked of a person every time (it's loaded into every later conversation as
        // theirs), and marv -p has no person to ask: no flag approves it.
        if request.persists {
            return Some(format!(
                "refused {what}: the session read untrusted content, and a memory is loaded into every later \
                 conversation as yours, so only a person approves it (not --approve-tainted)"
            ));
        }
        (request.must_ask && !self.tainted).then(|| {
            format!(
                "refused {what}: the session read untrusted content, so egress needs --approve-tainted as well as \
                 --approve"
            )
        })
    }
}

#[async_trait]
impl Approver for ScopeApprover {
    async fn approve(&self, request: ApprovalRequest) -> Decision {
        if !self.covers(&request.scope.key) {
            return Decision::Unavailable;
        }
        if let Some(why) = self.must_ask_refusal(&request) {
            eprintln!("marv: {}", printable(&why));
            return Decision::Unavailable;
        }
        Decision::Yes
    }
}

/// `marv -p`'s answers to the model's questions (#305): `--answers <file.json>`, `{"<question>": "<answer>" | [..]}`,
/// or none. It never waits: a question it has no answer for is refused at once.
#[derive(Debug, Clone, Default)]
pub struct HeadlessAsker {
    /// By question text (trimmed); each a list (one answer, or several picks).
    pub answers: Option<std::collections::HashMap<String, Vec<String>>>,
}

impl HeadlessAsker {
    /// Reads `--answers`' file. A string value is one answer; a list, several (a multi-select); anything else, or a
    /// file that isn't a JSON object, is an error before anything runs (exit 1).
    pub fn from_file(path: &std::path::Path) -> Result<Self, String> {
        let shown = path.display();
        let text = std::fs::read_to_string(path).map_err(|e| format!("--answers {shown}: {e}"))?;
        let value: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("--answers {shown}: not JSON ({e})"))?;
        let serde_json::Value::Object(map) = value else {
            return Err(format!("--answers {shown}: expected a JSON object keyed by question text"));
        };
        let mut answers = std::collections::HashMap::new();
        for (question, answer) in map {
            let list = match answer {
                serde_json::Value::String(one) => vec![one],
                serde_json::Value::Array(items) => items
                    .into_iter()
                    .map(|item| item.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| format!("--answers {shown}: \"{question}\": a list of strings expected"))?,
                _ => return Err(format!("--answers {shown}: \"{question}\": a string or a list of strings expected")),
            };
            answers.insert(question.trim().to_string(), list);
        }
        Ok(Self { answers: Some(answers) })
    }
}

#[async_trait]
impl marv_tools::Asker for HeadlessAsker {
    async fn ask(&self, request: marv_tools::AskRequest) -> marv_tools::AskAnswer {
        use marv_tools::AskAnswer;
        let no_one = marv_tools::ask_user::NO_ONE_TO_ASK;
        let Some(answers) = &self.answers else {
            return AskAnswer::Unavailable(format!(
                "{no_one}: this is an unattended run (marv -p, without --answers). Decide yourself and say what you assumed."
            ));
        };
        let mut out = Vec::new();
        for q in &request.questions {
            match answers.get(q.question.trim()) {
                Some(answer) => out.push(answer.clone()),
                None => {
                    return AskAnswer::Unavailable(format!(
                        "{no_one}: marv -p's --answers file has no answer for \"{}\". Decide yourself and say what you assumed.",
                        q.question.trim()
                    ));
                }
            }
        }
        AskAnswer::Answered(out)
    }
}

/// The approver (`None`: nobody approves) and the receptacles `--approve mesh:<r>` pre-approves.
pub type HeadlessApprovals = (Option<Arc<dyn Approver>>, Vec<marv_mesh::ReceptacleName>);

/// The opt-ins for what `--approve` alone never answers (`--approve-tainted`, `--approve-protected`), and
/// `--dangerously-run-unsandboxed`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MustAsk {
    pub tainted: bool,
    pub protected: bool,
    /// `--dangerously-run-unsandboxed`: the sandbox is off for the run and every command (scope [`COMMANDS`]) is
    /// approved. For a disposable container (Terminal-Bench) or CI machine, where the machine
    /// is the sandbox. No `--approve` name or config key does this: only the flag, in `marv -p`.
    pub unsandboxed: bool,
}

/// The scope-key prefix of every bash command: `bash:<flags>:<command>`, and `bash:host:<command>` for the host door.
/// With the sandbox off (as the flag turns it) each of them runs unsandboxed.
pub const COMMANDS: &str = "bash:";

/// Appended to the system prompt in `marv -p`, where nobody reads a reply until the run ends: a question ends the
/// run. On Terminal-Bench a run ended at its 99th step on "Want me to keep going…?" (2026-10-31). Subagents have the
/// same rule in their own prompt; the TUI and the desktop, where a person answers, don't get this.
///
/// The list after the first paragraph is from 0.15.0's Terminal-Bench failures: some 25–30 attempts claimed success
/// after checking only their own reading of the task (a literal `:wq` written as `wq`, required text wrapped in HTML,
/// a tag the task said to keep removed); others stopped with their own measurement under a threshold and time left,
/// added processing nobody asked for, tested only the example input, left a required service stopped, put prose in an
/// answer file, read text off an image by eye, or, when stuck, fetched the task's source and tests online.
///
/// 2026-11-06 (a later run's audit): "add no processing nobody asked for" was quoted as the reason to drop an
/// embedding model's documented query instruction, and preprocessing was picked by accuracy on the data at hand
/// instead of what the weights were trained with, so "conventional" now spells out documented usage and training-time
/// preprocessing. Also from it: a hand-written HTML tokenizer with bs4 installed (prefer the established library), a
/// database opened before copying it (its only WAL file was gone), and a speed task stopped at its first correct
/// version while the slow original's timing ate the budget.
pub const HEADLESS_NOTE: &str = "# Running unattended\n\nThis is a non-interactive run (marv -p): nobody reads your replies until it ends, and nobody can answer a question, so a question ends the run unanswered. Don't stop to ask whether to continue or which option to take: make reasonable assumptions, say what they were, and keep going until the task is done, or you're truly blocked and can't go on without something only the user has.\n\nThe result is checked against the task as written:\n- Prefer the conventional choice the task and its tools imply, and say what you chose. Conventional means the documented usage of the tool, model or library (its README or model card), including any prompt, prefix or instruction it requires; preprocessing that matches what the original code or weights were trained with, not whatever scores best on the data at hand; and exactly the parameters and units the output asks for. Beyond that, add nothing the task didn't ask for.\n- Before writing your own parser or algorithm, check what's installed (pip list and the like) and prefer the established library.\n- Copy the given input files aside before running anything that could change them (opening a database, repair or recovery tools).\n- Aim for a threshold with a clear margin. While time remains, don't finish with your own measurement showing a requirement unmet.\n- When the task asks for something as fast or efficient as possible, or to beat a bar, assume an unseen reference sets that bar: keep improving after the first correct version while time remains, and cap slow baseline runs with `timeout`.\n- Test the result the way it will be used: the edge cases the task implies, an input other than the example, the exact command, user, path and port it names. Leave services the task needs running when you finish, where your access allows it.\n- A file meant to hold an answer holds only the answer; explanation goes in your reply.\n- To recognise text in an image or a document, use tools (render it to an image, OCR, a decoding library) rather than reading it by eye, and don't fill gaps with guesses.\n- Never look online for the task's own source, hidden tests or reference answers.\n- Before your final reply, re-read the task and list every explicit requirement: each must and should, number, threshold, path, file name, exact string and output format. Check the result against each one literally, as a strict grader would (`:wq` is not `wq`, text asked for isn't text wrapped in HTML, a tag you were told to keep is still there).\n\nThen say what you did, how you checked it, and anything left undone.";

/// The system prompt's line for `--time-limit` (fixed for the run, so the cache holds). On Terminal-Bench a model ran
/// `timeout 580 …` in a 750 s task, not knowing it had a budget, and the task ended mid-command (2026-10-31).
pub fn time_limit_note(seconds: u64) -> String {
    let minutes = seconds as f64 / 60.0;
    format!(
        "# Time limit\n\nThis run has {minutes:.0} minutes in all ({seconds} s), counted from its start, and it's stopped at the limit whatever state the work is in. Plan for it: make progress in steps that each leave something that works, keep every long command well inside the time left (each command result says how much is left, and a command's timeout is cut to fit), and leave a few minutes to check the result and finish."
    )
}

/// What `marv -p --dangerously-run-unsandboxed` says on stderr before anything runs.
pub const UNSANDBOXED_NOTICE: &str = "marv: --dangerously-run-unsandboxed: commands run without a sandbox and without asking, with everything this user can reach. Use it only in a disposable container or CI machine.";

/// The `--approve` list as an approver (`None` for an empty list) plus the pre-approved mesh receptacles. An
/// unknown name is an error (exit 1), as Marv's `runHeadless` checked before anything ran. The scope names and
/// their matching live in `marv_session::approvals` — the same list the config's `"approve"` and the TUI's
/// `--approve` use (#98).
pub fn build_approver(names: &[String], must_ask: MustAsk) -> Result<HeadlessApprovals, String> {
    let (mesh, mut prefixes) = marv_session::approvals::parse_approvals(names)?;
    // A pre-approved receptacle's mesh tool calls are approved too (scope `mesh:<receptacle>:<mode>`).
    prefixes.extend(mesh.iter().map(|r| format!("mesh:{r}:")));
    if must_ask.unsandboxed {
        prefixes.push(COMMANDS.into());
    }
    let approver = (!prefixes.is_empty()).then(|| {
        Arc::new(ScopeApprover { prefixes, tainted: must_ask.tainted, protected: must_ask.protected }) as Arc<dyn Approver>
    });
    Ok((approver, mesh))
}

/// Whether `marv -p` offers web_fetch: when `--approve` or the config's `"approve"` names the `web` scope. A fetch is
/// always asked (yolo doesn't run it), and nothing else in `marv -p` could say yes, so without it every call would be
/// refused. web_search (#302) comes and goes with it: a search's results lead to fetches, and a run without the web
/// scope (a benchmark) shouldn't go looking online at all.
pub fn offers_web(approve: &[String], config_approve: &[String]) -> bool {
    approve.iter().chain(config_approve).any(|name| name == "web")
}

/// The exit code for how a turn ended and how many calls were refused.
pub fn exit_code_for(reason: &str, refused: usize) -> ExitCode {
    if refused > 0 {
        return ExitCode::NeedsApproval;
    }
    match reason {
        "end" | "stop" => ExitCode::Finished,
        "max_steps" | "length" | "loop" | "time_limit" => ExitCode::Stopped,
        "aborted" | "interrupted" | "declined" => ExitCode::NeedsApproval,
        _ => ExitCode::Error, // "error", or anything unknown
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnUsage {
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub cost: f64,
    /// #311: what fills the context window once the turn has ended (`/context`'s numbers), for Marv OS per chat.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<marv_session::context::ContextBreakdown>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refused {
    pub tool: String,
    pub label: String,
}

/// `--output json`'s object (and stream-json's last line, `type: "result"`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HeadlessResult {
    /// The last assistant reply (not every text delta joined).
    pub reply: String,
    /// How the turn ended (`TurnEndReason::as_str`).
    pub reason: String,
    /// The model's replies, counted once each.
    pub steps: u32,
    /// This turn's tokens and cost (with -c, not the resumed session's).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<TurnUsage>,
    /// Calls refused because no one could approve them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<Vec<Refused>>,
    /// `--mode plan` (#303): the plan the model handed in with `exit_plan` (Markdown), the last one if several.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}

/// The output a refused call's result contains (marv-tools' `run_tool`).
pub const NO_APPROVER: &str = "needs the user's approval, and there's no one to ask.";

/// Folds a turn's events into the result, writing stream-json lines and errors as they come.
#[derive(Default)]
pub struct Collector {
    pub reply: Option<String>,
    pub reason: String,
    pub errors: Vec<String>,
    pub refused: Vec<Refused>,
    /// The last plan `exit_plan` handed in (#303).
    pub plan: Option<String>,
    steps: u32,
    counted: bool,
}

impl Collector {
    fn note_refused(&mut self, event: &SessionEvent) {
        // A subagent's calls are the turn's work too: one refused there may be missing from its report.
        let (SessionEvent::Loop(LoopEvent::ToolEnd { call, run })
        | SessionEvent::Subagent { event: LoopEvent::ToolEnd { call, run }, .. }) = event
        else {
            return;
        };
        // Or a command for the host, which headless never runs, whatever --approve says (#52).
        let refused_here = run.result.output.contains(NO_APPROVER)
            || (run.result.is_error && run.result.output.contains(marv_tools::bash::NO_HOST_DOOR));
        if !(refused_here || matches!(run.approval, ApprovalRecord::No | ApprovalRecord::Declined) || run.declined) {
            return;
        }
        let refused =
            Refused { tool: call.name.clone(), label: if run.label.is_empty() { call.name.clone() } else { run.label.clone() } };
        if !self.refused.contains(&refused) {
            self.refused.push(refused);
        }
    }

    /// One event: the result's state, plus what stream-json prints for it (a JSON line), if anything.
    pub fn event(&mut self, event: &SessionEvent) -> Option<serde_json::Value> {
        use marv_session::session::SessionEvent as E;
        use serde_json::json;
        self.note_refused(event);
        match event {
            E::Loop(e) => {
                use LoopEvent as L;
                // Steps: a reply ends in its text, its tool calls, or both: counted once at the first of those after
                // something new streamed in (not every provider reports usage per request).
                match e {
                    L::TextDelta(_) | L::ThinkingDelta(_) | L::ToolCallDelta { .. } | L::Usage(..) => self.counted = false,
                    L::Assistant { .. } | L::ToolStart { .. } | L::ToolSkipped { .. } if !self.counted => {
                        self.steps += 1;
                        self.counted = true;
                    }
                    _ => {}
                }
                match e {
                    L::TextDelta(text) => Some(json!({"type": "text_delta", "text": text})),
                    L::ThinkingDelta(text) => Some(json!({"type": "thinking_delta", "text": text})),
                    L::Assistant { text } => {
                        self.reply = Some(text.clone());
                        Some(json!({"type": "assistant", "text": text}))
                    }
                    L::ToolStart { call, label } => Some(json!({"type": "tool_start", "tool": call.name, "label": label})),
                    L::ToolEnd { call, run } => {
                        // The main agent's own exit_plan (subagents have none): its plan, as the model wrote it.
                        if call.name == marv_tools::exit_plan::EXIT_PLAN && !run.result.is_error {
                            let args: serde_json::Value = serde_json::from_str(&call.arguments).unwrap_or_default();
                            if let Some(plan) = args.get("plan").and_then(|p| p.as_str()) {
                                self.plan = Some(plan.to_string());
                            }
                        }
                        let mut line =
                            json!({"type": "tool_end", "tool": call.name, "label": run.label, "result": run.result.output});
                        // Marv's result has no isError when it isn't one and no approval when none was needed, and
                        // JSON.stringify leaves those out.
                        if run.result.is_error {
                            line["error"] = true.into();
                        }
                        if run.approval != ApprovalRecord::None {
                            line["approval"] = json!(run.approval);
                        }
                        Some(line)
                    }
                    L::ToolSkipped { call, output } => Some(json!({"type": "tool_skipped", "tool": call.name, "reason": output})),
                    L::Done(reason) => {
                        self.reason = TurnEndReason::Done(*reason).as_str().into();
                        Some(json!({"type": "done", "reason": self.reason}))
                    }
                    L::Error(message) => {
                        self.errors.push(message.clone());
                        Some(json!({"type": "error", "message": message}))
                    }
                    L::StepLimit { steps, continued } => {
                        Some(json!({"type": "step_limit", "steps": steps, "continued": continued}))
                    }
                    L::CutOff { continued } => Some(json!({"type": "cut_off", "continued": continued})),
                    L::TextLoop { continued } => Some(json!({"type": "text_loop", "continued": continued})),
                    L::AnnouncedStep { continued } => Some(json!({"type": "announced_step", "continued": continued})),
                    L::ToolLoop { continued } => Some(json!({"type": "tool_loop", "continued": continued})),
                    // marv-rs: Marv's notes to the model, as it got them (the deadline note, the time-left footer, the
                    // loop guards'), so a run's log shows them.
                    L::Note { kind, text } => Some(json!({"type": "note", "kind": kind.as_str(), "text": text})),
                    _ => None,
                }
            }
            E::Status(status) => {
                let status = match status {
                    marv_session::TurnStatus::WaitingForMcp => "waiting_for_mcp",
                    marv_session::TurnStatus::Compacting => "compacting",
                    marv_session::TurnStatus::Checking => "checking",
                    marv_session::TurnStatus::Checkpointing => "checkpointing",
                    marv_session::TurnStatus::Running => "running",
                };
                Some(json!({"type": "status", "status": status}))
            }
            E::Compaction(result) => Some(marv_session::compaction_json(result)),
            E::Notice { text } => Some(json!({"type": "notice", "text": text})),
            // #306: what the prompt's @-mentions attached.
            E::Attached { items } => Some(json!({
                "type": "attached",
                "items": items.iter().map(|a| json!({"path": a.path, "summary": a.summary})).collect::<Vec<_>>(),
            })),
            E::TurnEnd { reason, .. } => {
                self.reason = reason.as_str().into();
                None
            }
            _ => None,
        }
    }

    /// The result, given the session's totals before and after the turn.
    pub fn result(&self, before: &Totals, after: &Totals) -> HeadlessResult {
        let usage = (after.requests > before.requests).then(|| TurnUsage {
            prompt_tokens: after.prompt_tokens - before.prompt_tokens,
            cached_tokens: after.cached_tokens - before.cached_tokens,
            completion_tokens: after.completion_tokens - before.completion_tokens,
            cost: after.cost.unwrap_or(0.0) - before.cost.unwrap_or(0.0),
            context: None,
        });
        HeadlessResult {
            reply: self.reply.clone().unwrap_or_default(),
            reason: if self.reason.is_empty() { "error".into() } else { self.reason.clone() },
            steps: self.steps,
            usage,
            refused: (!self.refused.is_empty()).then(|| self.refused.clone()),
            plan: self.plan.clone(),
        }
    }
}

/// What `--output text` prints: the reply, made printable, ending in a newline.
pub fn text_output(reply: &str) -> String {
    let safe = printable(reply);
    if safe.is_empty() || safe.ends_with('\n') { safe } else { format!("{safe}\n") }
}

/// Reads the turn's events, prints them as `format` says, and returns the exit code.
pub async fn collect_and_output(
    mut events: impl Stream<Item = SessionEvent> + Unpin,
    format: OutputFormat,
    before: Totals,
    after: impl FnOnce() -> Totals,
    context: impl FnOnce() -> marv_session::context::ContextBreakdown,
) -> ExitCode {
    use std::io::Write;
    let mut collector = Collector::default();
    let mut out = std::io::stdout().lock();
    while let Some(event) = events.next().await {
        let line = collector.event(&event);
        if let SessionEvent::Loop(LoopEvent::Error(message)) = &event
            && format != OutputFormat::StreamJson
        {
            eprintln!("{}", printable(message));
        }
        // Marv's own lines for the transcript (a hook's note, #304; a refused message): stderr, so stdout stays the reply.
        if let SessionEvent::Notice { text } = &event {
            eprintln!("marv: {}", printable(text));
        }
        if format == OutputFormat::StreamJson
            && let Some(line) = line
        {
            let _ = writeln!(out, "{line}");
        }
    }
    let mut result = collector.result(&before, &after());
    // Only where it's printed: text output has no usage block.
    if format != OutputFormat::Text
        && let Some(usage) = &mut result.usage
    {
        usage.context = Some(context());
    }
    match format {
        OutputFormat::Json => {
            let _ = writeln!(out, "{}", serde_json::to_string_pretty(&result).unwrap_or_default());
        }
        OutputFormat::StreamJson => {
            let mut value = serde_json::to_value(&result).unwrap_or_default();
            if let serde_json::Value::Object(map) = &mut value {
                map.insert("type".into(), "result".into());
            }
            let _ = writeln!(out, "{value}");
        }
        OutputFormat::Text => {
            let _ = write!(out, "{}", text_output(&result.reply));
        }
    }
    let _ = out.flush();
    exit_code_for(&result.reason, collector.refused.len())
}

/// Options from the command line.
pub struct HeadlessOptions {
    pub prompt: String,
    pub output: OutputFormat,
    pub resume_latest: bool,
    pub model: Option<String>,
    /// #278: `--local-model`: a GGUF file, through llama.cpp, for this run.
    pub local_model: Option<String>,
    pub max_steps: Option<u32>,
    pub approve: Vec<String>,
    /// `--approve-tainted` and `--approve-protected`.
    pub must_ask: MustAsk,
    /// `--trust-project`: the project's instructions, skills and agent types are used as the person's for this run.
    pub trust_project: bool,
    /// `--time-limit`: seconds for the whole run.
    pub time_limit: Option<u64>,
    /// `--add-dir` (#307): folders this run works in besides the project, as typed. Not saved, none restored.
    pub add_dir: Vec<String>,
    /// `--answers`: a JSON file of answers to the model's questions (#305).
    pub answers: Option<std::path::PathBuf>,
    /// `--mode plan` (#303): the run explores read-only and its result carries the plan; nothing is carried out.
    pub plan: bool,
    /// `--style` (#310): the output style for this run, over the config's `style`.
    pub style: Option<String>,
    /// `--image` (#175): image files sent with the prompt.
    pub images: Vec<std::path::PathBuf>,
    /// `--answer-checkpoint` (#289), over the config's `answerCheckpoint`.
    pub answer_checkpoint: Option<u32>,
    /// `--session <id>`: continue that saved session (over `resume_latest`).
    pub session: Option<String>,
    /// #327: this run is a wake-up's (`marv __wake`): the turn is `MarvSession::wake_up`'s (saved grants only), not
    /// the prompt's. Its session is `session`.
    pub wakeup: Option<marv_session::schedule::Wakeup>,
    /// #317: this run is a scheduled task's (`marv __run-schedule <id>`): its notifications say so, and how it ended
    /// is recorded with the schedule.
    pub schedule: Option<String>,
}

impl HeadlessOptions {
    /// `prompt` with every flag at its default (text output, the config's settings).
    pub fn new(prompt: String) -> Self {
        Self {
            prompt,
            output: OutputFormat::Text,
            resume_latest: false,
            model: None,
            local_model: None,
            max_steps: None,
            approve: Vec::new(),
            must_ask: MustAsk::default(),
            trust_project: false,
            time_limit: None,
            add_dir: Vec::new(),
            answers: None,
            plan: false,
            style: None,
            images: Vec::new(),
            answer_checkpoint: None,
            session: None,
            wakeup: None,
            schedule: None,
        }
    }
}

/// #289: the answer checkpoint for `marv -p`: the flag, else the config's `answerCheckpoint`, else off. Unattended runs
/// (Terminal-Bench tasks are often all bash) would get a misleading "answer the user now" nudge; only an explicit
/// setting turns it on here.
pub fn headless_answer_checkpoint(flag: Option<u32>, config: Option<u32>) -> u32 {
    flag.or(config).unwrap_or(0)
}

/// The SDK's provider option for the resolved config (shared with `marv acp`), or why there's none.
/// The SDK takes each provider's own options: Ollama's endpoint is `host` and it has a context length.
pub fn provider_option(config: &marv_session::config::Config) -> Result<marv_provider::ProviderOption, String> {
    Ok(match config.provider {
        marv_provider::ProviderKind::Ollama => marv_provider::ProviderOption::Ollama {
            model: config.model.clone(),
            host: Some(config.base_url.clone()),
            context_length: Some(config.context_length),
        },
        marv_provider::ProviderKind::OpenRouter => marv_provider::ProviderOption::OpenRouter {
            api_key: config.api_key.clone().unwrap_or_default(),
            model: Some(config.model.clone()),
            base_url: Some(config.base_url.clone()),
        },
        // #159: the saved sign-in; without one, the first request says to sign in with /setup.
        marv_provider::ProviderKind::ChatGpt => match config.auth_file.clone() {
            Some(auth_file) => marv_provider::ProviderOption::ChatGpt { model: config.model.clone(), auth_file },
            None => return Err("ChatGPT: Marv doesn't know where the sign-in is kept: set HOME or MARV_CONFIG_DIR.".into()),
        },
        marv_provider::ProviderKind::Zai => marv_provider::ProviderOption::Zai {
            api_key: config.api_key.clone().unwrap_or_default(),
            model: Some(config.model.clone()),
            base_url: Some(config.base_url.clone()),
        },
        marv_provider::ProviderKind::Kimi => marv_provider::ProviderOption::Kimi {
            api_key: config.api_key.clone().unwrap_or_default(),
            model: Some(config.model.clone()),
            base_url: Some(config.base_url.clone()),
        },
        marv_provider::ProviderKind::DeepSeek => marv_provider::ProviderOption::DeepSeek {
            api_key: config.api_key.clone().unwrap_or_default(),
            model: Some(config.model.clone()),
            base_url: Some(config.base_url.clone()),
        },
        // #275: the endpoint from the user's config, its key read; #278: the llama-server Marv started.
        kind @ (marv_provider::ProviderKind::Custom | marv_provider::ProviderKind::LlamaCpp) => match config.endpoint.clone() {
            Some(endpoint) => marv_provider::ProviderOption::Endpoint { kind, endpoint, model: config.model.clone() },
            None => {
                return Err("The custom provider isn't in ~/.marv/config.json's \"providers\": pick another with /setup.".into());
            }
        },
        marv_provider::ProviderKind::Qwen => marv_provider::ProviderOption::Qwen {
            api_key: config.api_key.clone().unwrap_or_default(),
            model: Some(config.model.clone()),
            base_url: Some(config.base_url.clone()),
        },
        marv_provider::ProviderKind::Anthropic => marv_provider::ProviderOption::Anthropic {
            api_key: config.api_key.clone().unwrap_or_default(),
            model: Some(config.model.clone()),
        },
    })
}

/// Runs one headless turn and writes the result to stdout. Returns the exit code.
/// A provider whose terms rule out a non-interactive turn, with why. Alibaba Cloud's Coding Plan is for interactive
/// coding tools only: its FAQ says a plan key used from "automated scripts" or "non-interactive" calls breaks its terms
/// and can get the subscription suspended (alibabacloud.com/help/en/model-studio/coding-plan-faq).
fn headless_refusal(kind: marv_provider::ProviderKind) -> Option<&'static str> {
    (kind == marv_provider::ProviderKind::Qwen).then_some(
        "The Qwen Coding Plan is for interactive use only: Alibaba Cloud's terms don't allow its key in non-interactive \
         runs like marv -p, and can suspend the plan. Use it in an interactive marv session, or pick another \
         provider with /setup for marv -p.",
    )
}

pub async fn run_headless(options: HeadlessOptions, quit: crate::signals::Quit) -> ExitCode {
    use marv_session::config::{ConfigStore, Env, default_config_dir, migrate_legacy_config, resolve_config};
    let (approve, mesh_grants) = match build_approver(&options.approve, options.must_ask) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::Error;
        }
    };
    // #175: read (checked and re-encoded) before anything starts: a bad file is an error, never a run without it.
    let mut images = Vec::with_capacity(options.images.len());
    for path in &options.images {
        match marv_session::images::read_file(path) {
            Ok(image) => images.push(image),
            Err(e) => {
                eprintln!("marv: {}", printable(&e));
                return ExitCode::Error;
            }
        }
    }
    let asker = match &options.answers {
        Some(path) => match HeadlessAsker::from_file(path) {
            Ok(asker) => asker,
            Err(e) => {
                eprintln!("marv: {}", printable(&e));
                return ExitCode::Error;
            }
        },
        None => HeadlessAsker::default(),
    };
    // The real environment only (docs/SECURITY.md): never a project's .env.
    let mut env: Env = std::env::vars().collect();
    let home = marv_session::paths::home_dir();
    let config_dir = default_config_dir(&env, &home);
    if !env.contains_key("MARV_CONFIG_DIR") {
        let _ = migrate_legacy_config(&home);
    }
    let file = match ConfigStore::new(&config_dir).load() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{e}\n\nFix the file, or delete it to run setup again.");
            return ExitCode::Error;
        }
    };
    if let Some(model) = &options.model {
        env.insert("MARV_MODEL".into(), model.clone());
    }
    if let Some(model) = &options.local_model {
        env.insert("MARV_LOCAL_MODEL".into(), model.clone());
    }
    let config = resolve_config(file.as_ref(), &env);
    if let Some(why) = headless_refusal(config.provider) {
        eprintln!("{why}");
        return ExitCode::Error;
    }
    // The config's pre-approved scopes (#98) seed the session's "always" layer (never the headless approver, so a
    // subagent doesn't inherit them, as the guards require), and its writable folders (#98) are bound read-write
    // into every sandbox. Both go on stderr with the rest of the startup notice (stdout stays the reply).
    let mut seed_problems = Vec::new();
    let seeds = config
        .approve
        .iter()
        .filter(|name| match marv_session::approvals::parse_approvals(std::slice::from_ref(name)) {
            Ok(_) => true,
            Err(problem) => {
                seed_problems.push(problem);
                false
            }
        })
        .cloned()
        .collect::<Vec<_>>();
    for problem in &seed_problems {
        eprintln!("{problem}");
    }
    if !seeds.is_empty() {
        eprintln!("Pre-approved for this session (config): {}", seeds.join(", "));
    }
    let provider = match provider_option(&config) {
        Ok(p) => p,
        Err(why) => {
            eprintln!("{why}");
            return ExitCode::Error;
        }
    };
    let root = match std::env::current_dir() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Failed to create session: {e}");
            return ExitCode::Error;
        }
    };
    // The config's extra writable folders (#98), resolved once here (refused ones are problems on stderr, not
    // mounts), and bound read-write into every sandbox.
    let (writable, writable_problems) = marv_sandbox::resolve_writable(
        &config.writable,
        &home,
        &root,
        &marv_sandbox::runtime_paths(&marv_sandbox::runtime_env()),
        Some(&config_dir),
    );
    for problem in &writable_problems {
        eprintln!("{problem}");
    }
    if !writable.is_empty() {
        let shown: Vec<String> = writable.iter().map(|d| marv_session::paths::shorten_home(d, &home)).collect();
        eprintln!("Writable in the sandbox besides the project (config): {}", shown.join(", "));
    }
    // `--add-dir` (#307): checked like /add-dir; a refused one stops the run (it was asked for by name).
    let here = marv_sandbox::roots::HereRules::new(&root);
    let (added, added_problems) = marv_session::added_dirs::restore(&[], &options.add_dir, &root, &here.rules());
    if !added_problems.is_empty() {
        for problem in &added_problems {
            eprintln!("marv: {problem}");
        }
        return ExitCode::Error;
    }
    if let Some(line) = marv_session::added_dirs::startup_line(&added, &home) {
        eprintln!("{line}");
    }
    // Where a door's program (gh, herdr) is never taken from: the project and the sandbox's writable folders.
    let door_outside: Vec<std::path::PathBuf> =
        std::iter::once(root.clone()).chain(writable.iter().cloned()).chain(added.iter().cloned()).collect();
    let mut builder = marv_session::SessionBuilder::new(root.clone(), provider)
        .sources(&[marv_session::sources::Source::User, marv_session::sources::Source::Project])
        .max_steps(options.max_steps.unwrap_or(config.max_steps))
        .yolo(config.yolo)
        // Marv exits after the reply and stops its background processes (main.rs): the process tool says so (#86).
        .one_shot(true)
        .persist(marv_session::sdk::Store::Default)
        .trajectories(if config.trajectories { marv_session::sdk::Store::Default } else { marv_session::sdk::Store::Off })
        .pre_approve(&seeds)
        .writable(writable)
        .added(added);
    if let Some(approve) = approve {
        builder = builder.approve(approve);
    }
    // Always one: without --answers it refuses each question with why, so the model doesn't stop to wait.
    builder.options.ask = Some(Arc::new(asker));
    if options.plan {
        builder.options.mode = marv_session::session::SessionMode::Plan;
    }
    // gh with the user's login, when it's there (MARV_GITHUB=off hides it): reads run, writes need --approve github.
    // Asked here, before the mesh starts: another Marv lists this one once its main agent's plug is bound, and gh
    // auth status can take up to 2 s. No host_commands: nobody approves each command here (#52).
    let github = marv_tools::github::github_wanted(env.get("MARV_GITHUB").map(String::as_str)) && {
        let pairs: Vec<(String, String)> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        marv_tools::github::github_available(&pairs, &door_outside, marv_tools::github::AUTH_CHECK).await
    };
    (builder.options.github, builder.options.github_known) = (github, Some(github));
    // web_fetch only where a fetch can be approved: every call is asked, and with no `web` scope (`--approve web` or
    // the config's "approve") marv -p refuses it, so offering it only invites wasted steps. Fixed for the session.
    builder.options.web = offers_web(&options.approve, &seeds);
    // In a Herdr pane, the herdr tool reads panes (#74); without host_commands its commands and spawns are refused
    // before anything is asked, whatever --approve says.
    builder.options.herdr = marv_session::herdr_door::setup_from_env(&env, config.herdr_peers, &door_outside);
    // A worker the Herdr door spawned from a tainted conversation starts tainted (MARV_TAINTED=1: only adds taint).
    builder.options.tainted_at_start = marv_session::config::tainted_at_start(&env);
    // A project's instructions count as the person's only where they trusted exactly these files, or with
    // --trust-project for this run (nothing is stored): a CI run on a cloned repository doesn't take its AGENTS.md as
    // its owner's words by default.
    builder.options.trust_project = options.trust_project.then_some(true);
    builder.options.compact_tokens = config.compact_tokens;
    // #324: the user's own notification sinks. Nobody is at a terminal: every event goes out (no bell), and the
    // model is offered notify (rate-limited; harmless) for a long run's milestones.
    builder.options.notify = config.notify.clone().map(|settings| marv_session::notify::Notifier::new(settings, false));
    // #317, #327: a scheduled task's or a wake-up's run says which in its notifications (Marv's words and the id).
    if let Some(notifier) = &builder.options.notify {
        match (&options.schedule, &options.wakeup) {
            (Some(id), _) => notifier.set_run(format!("scheduled task {id}")),
            (_, Some(w)) => notifier.set_run(format!("wake-up {}", w.id)),
            _ => {}
        }
    }
    (builder.options.compaction, builder.options.compact_tail_tokens) = (config.compaction, config.compact_tail_tokens);
    // The mesh, when asked for (`--approve mesh:<r>` or `MARV_MESH_NAME`): otherwise a one-off `marv -p` isn't on it
    // and its model isn't offered the mesh tools. Wires are granted only for the listed receptacles, from this run's
    // own agents or from another Marv (its door).
    let wants_mesh = !mesh_grants.is_empty() || env.get("MARV_MESH_NAME").is_some_and(|n| !n.is_empty());
    let mut mesh = None;
    if wants_mesh {
        match crate::mesh_cmd::start(&env, &root, &door_outside) {
            Ok(Some(mut started)) => {
                let wires: Arc<dyn marv_session::mesh::WireApprover> = Arc::new(marv_session::mesh::HeadlessWires(mesh_grants));
                if let Err(e) = started.open_door(wires.clone()) {
                    eprintln!("marv: the mesh: {}", printable(&e));
                }
                builder.options.mesh = Some(started.handle.clone());
                builder.options.wire_approver = Some(wires);
                mesh = Some(started);
            }
            Ok(None) => {
                eprintln!("marv: the mesh needs {}; running without it.", marv_sandbox::RUNTIME_DIR_RULE);
                if let Some(why) = marv_sandbox::override_refusal_for(&env, Some(&root)) {
                    eprintln!("marv: {}", printable(&why));
                }
            }
            Err(e) => eprintln!("marv: the mesh: {}", printable(&e)),
        }
    }
    if let Some(id) = &options.session {
        builder = builder.resume(marv_session::ResumeTarget::Id(id.clone()));
    } else if options.resume_latest {
        builder = builder.resume(marv_session::ResumeTarget::Latest);
    }
    // #327: wake_me only where something will carry the wake-up out: Marv's OS timer (`marv schedule install`).
    // Without it a wake-up set here would never fire, so the model isn't offered one.
    builder.options.wakeups = crate::schedule_cmd::timer_installed(&home, &env);
    let user_config = ConfigStore::new(&config_dir).path;
    let o = &mut builder.options;
    (o.sandbox, o.thinking, o.diagnostics, o.checks, o.mcp_tools, o.config_dir) =
        (config.sandbox, config.thinking, config.diagnostics, config.checks, config.mcp_tools, Some(config_dir.clone()));
    if options.must_ask.unsandboxed {
        eprintln!("{UNSANDBOXED_NOTICE}");
        o.sandbox = false;
        // The file tools reach what its commands reach: in a container the work is often outside the project
        // (/usr/local/bin, /tmp), and 12 write_file calls were refused there on Terminal-Bench.
        o.files_anywhere = true;
    }
    o.reasoning_effort = config.reasoning_effort;
    o.answer_checkpoint = headless_answer_checkpoint(options.answer_checkpoint, config.answer_checkpoint);
    // #310: `--style` over the config's; fixed for the run (one turn), so the prompt cache holds.
    let style = options.style.clone().or(config.style.clone());
    o.style = style.clone();
    o.image_model = config.image_model.clone();
    o.images = config.images;
    // Fixed for the run, so the prompt cache holds; after Marv's own prompt (the cached prefix stays the TUI's).
    o.system_prompt = Some(marv_session::SystemPrompt::Append(match options.time_limit {
        Some(seconds) => format!("{HEADLESS_NOTE}\n\n{}", time_limit_note(seconds)),
        None => HEADLESS_NOTE.into(),
    }));
    o.deadline = options.time_limit.map(|seconds| std::time::Instant::now() + std::time::Duration::from_secs(seconds));
    o.formatter = config.formatter;
    o.checkpoints = config.checkpoints;
    // Session-start hooks (#108): from the user's own config file only; a project's naming some is told, never run.
    let refused;
    (o.hooks, refused) = marv_session::hooks::session_start_hooks(&root, &user_config, file.as_ref());
    // Lifecycle hooks (#304): the same file, the same rule. They run in `-p` too (stop, preToolUse, …).
    o.event_hooks = marv_session::hooks::event_hooks(&user_config, file.as_ref());
    if let Some(refused) = refused {
        eprintln!("marv: {refused}");
    }
    // To stderr, so stdout stays the reply: an MCP server that needs a login, a trajectory that can't be written.
    o.on_warning = Some(Arc::new(|text: String| eprintln!("marv: {}", printable(&text))));
    let session = match builder.build().await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Failed to create session: {}", printable(&e.to_string()));
            return ExitCode::Error;
        }
    };
    // #310: a style that isn't there is an error, not a silent run in another style.
    if let Some(name) = &style
        && session.style() != marv_session::styles::style_key(name)
    {
        eprintln!(
            "There's no output style named \"{}\". There are: {}.",
            printable(name),
            session.styles().iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ")
        );
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), session.close()).await;
        drop(mesh);
        return ExitCode::Error;
    }
    // The hooks (started by a resume already, else now) go with this prompt; one that failed is a line on stderr.
    session.run_start_hooks();
    // A quit signal (#196) doesn't wait for a slow hook: close() below kills it.
    let hooks = tokio::select! {
        runs = session.start_hooks_done() => runs.unwrap_or_default(),
        () = quit.arrived() => Default::default(),
    };
    for run in hooks.iter().filter(|r| !r.ok()) {
        eprintln!("marv: session-start hook {}", printable(&run.line()));
    }
    if quit.signal().is_some() {
        // No turn after a signal: the session closes, and main sets the exit code.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), session.close()).await;
        drop(mesh);
        return ExitCode::Error;
    }
    // With -c the totals include the resumed conversation's: the turn's usage is what this turn added.
    let before = session.usage().totals;
    let started = match &options.wakeup {
        Some(wakeup) => session.wake_up(wakeup),
        None => session.send(&options.prompt, marv_session::SendOptions { images, ..Default::default() }),
    };
    let code = match started {
        Ok(turn) => {
            let (after_session, context_session) = (session.clone(), session.clone());
            let collected = collect_and_output(
                turn,
                options.output,
                before,
                move || after_session.usage().totals,
                move || context_session.context_breakdown(),
            );
            tokio::select! {
                code = collected => code,
                // SIGHUP or SIGTERM (#196): the turn stops, and the session closes below (main sets the exit code).
                () = quit.arrived() => ExitCode::Error,
            }
        }
        Err(e) => {
            eprintln!("{}", printable(&e.to_string()));
            ExitCode::Error
        }
    };
    // #317: how the scheduled run ended, and the session it saved, for `marv schedule list`.
    if let Some(id) = &options.schedule
        && let Err(e) = marv_session::schedule::ScheduleStore::new(&config_dir).record_run(id, code as i32, Some(&session.id()))
    {
        eprintln!("marv: {}", printable(&e));
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), session.close()).await;
    drop(mesh);
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use marv_tools::{Preview, Scope};

    fn request(key: &str) -> ApprovalRequest {
        ApprovalRequest {
            reason: false,
            persists: false,
            tool: "bash".into(),
            label: "x".into(),
            preview: Preview::default(),
            scope: Scope { key: key.into(), description: key.into() },
            agent: None,
            network: false,
            once: false,
            must_ask: false,
            protected: None,
            door: None,
        }
    }

    /// `--dangerously-run-unsandboxed` approves commands, and nothing else; without it no `--approve` name approves a
    /// plain or host command, and the flag doesn't lift the must-ask rules (a protected write still needs its flag).
    #[tokio::test]
    async fn the_unsandboxed_flag_approves_host_commands_and_nothing_more() {
        let flag = MustAsk { unsandboxed: true, ..MustAsk::default() };
        let (a, _) = build_approver(&[], flag).unwrap();
        let a = a.expect("the flag alone makes an approver");
        for command in ["bash::make test", "bash:host:make test", "bash:net:pip install x", "bash:git:git commit -m x"] {
            assert_eq!(a.approve(request(command)).await, Decision::Yes, "{command}");
        }
        assert_eq!(a.approve(request("files")).await, Decision::Unavailable);
        assert_eq!(a.approve(request("web:https://example.com/")).await, Decision::Unavailable);
        assert_eq!(a.approve(request("process:dev")).await, Decision::Unavailable);
        let tainted = ApprovalRequest { must_ask: true, ..request("bash:net:curl x") };
        assert_eq!(a.approve(tainted).await, Decision::Unavailable, "egress after untrusted text needs its flag");
        for names in [&["files", "network", "git_write", "process", "mcp", "web"][..], &[]] {
            let (none, _) = build_approver(&names.iter().map(|n| n.to_string()).collect::<Vec<_>>(), MustAsk::default()).unwrap();
            if let Some(none) = none {
                assert_eq!(none.approve(request("bash::make test")).await, Decision::Unavailable, "{names:?}");
                assert_eq!(none.approve(request("bash:host:make test")).await, Decision::Unavailable, "{names:?}");
            }
        }
        let (both, _) = build_approver(&["files".into()], flag).unwrap();
        let protected =
            ApprovalRequest { must_ask: true, protected: Some(marv_sandbox::ProtectedRule::Envrc), ..request("files") };
        assert_eq!(both.unwrap().approve(protected).await, Decision::Unavailable);
        assert!(build_approver(&["host".into()], MustAsk::default()).is_err(), "no --approve name for it");
    }

    // Marv's tests/github-tool.test.ts, "marv -p".
    #[tokio::test]
    async fn approve_github_approves_writes_and_sensitive_reads_nothing_else() {
        let (a, _) = build_approver(&["github".into()], MustAsk::default()).unwrap();
        let a = a.unwrap();
        assert_eq!(a.approve(request("github:pr merge")).await, Decision::Yes);
        assert_eq!(a.approve(request("github:api sensitive")).await, Decision::Yes);
        assert_eq!(a.approve(request("bash:echo")).await, Decision::Unavailable);
        assert_eq!(a.approve(request("bash:host:echo")).await, Decision::Unavailable);
        let (none, _) = build_approver(&["network".into()], MustAsk::default()).unwrap();
        assert_eq!(none.unwrap().approve(request("github:pr merge")).await, Decision::Unavailable);
    }

    // #144: a failed compaction says why in stream-json.
    #[test]
    fn a_failed_compaction_carries_its_reason_and_error() {
        let mut c = Collector::default();
        let failed = marv_session::CompactResult::NotCompacted {
            reason: marv_session::CompactFailure::Failed,
            error: marv_agent::compact::TOOL_CALL_ERROR.into(),
            trigger: marv_session::CompactTrigger::Auto,
        };
        assert_eq!(
            c.event(&SessionEvent::Compaction(failed)),
            Some(
                serde_json::json!({"type": "compaction", "compacted": false, "reason": "failed", "error": marv_agent::compact::TOOL_CALL_ERROR, "trigger": "auto"})
            )
        );
        let done = marv_session::CompactResult::Compacted {
            summary: "S".into(),
            tokens_before: Some(9),
            trigger: marv_session::CompactTrigger::Auto,
        };
        assert_eq!(
            c.event(&SessionEvent::Compaction(done)),
            Some(serde_json::json!({"type": "compaction", "compacted": true, "trigger": "auto"}))
        );
        // #63: an overflow's recovery says how far it went.
        let recovered = marv_session::CompactResult::Compacted {
            summary: "S".into(),
            tokens_before: None,
            trigger: marv_session::CompactTrigger::Overflow { level: 2 },
        };
        assert_eq!(
            c.event(&SessionEvent::Compaction(recovered)),
            Some(serde_json::json!({"type": "compaction", "compacted": true, "trigger": "overflow", "level": 2}))
        );
    }

    // marv-rs: Marv's notes to the model reach stream-json as `note` events, text as the model got it.
    #[test]
    fn marvs_notes_are_note_events() {
        use marv_agent::agent::NoteKind;
        let mut c = Collector::default();
        let note = |kind, text: &str| SessionEvent::Loop(LoopEvent::Note { kind, text: text.into() });
        let text = marv_agent::agent::deadline_note(std::time::Duration::from_secs(80));
        assert_eq!(
            c.event(&note(NoteKind::Deadline, &text)),
            Some(serde_json::json!({"type": "note", "kind": "deadline", "text": text}))
        );
        assert_eq!(
            c.event(&note(NoteKind::TimeLeft, "[time left in this run: 1m 20s]")),
            Some(serde_json::json!({"type": "note", "kind": "time_left", "text": "[time left in this run: 1m 20s]"}))
        );
        assert_eq!(
            c.event(&note(NoteKind::ToolLoop, "Marv: …")).and_then(|v| v["kind"].as_str().map(String::from)),
            Some("tool_loop".into())
        );
        // Not a step of the model's.
        assert_eq!(c.steps, 0);
    }

    // #52: a command for the host is refused in -p whatever --approve says, and listed as refused (exit 3).
    #[test]
    fn a_host_command_is_listed_as_refused() {
        let mut c = Collector::default();
        let call = marv_core::ToolCall { id: "1".into(), name: "bash".into(), arguments: "{}".into() };
        let result = marv_core::ToolResult {
            output: marv_tools::bash::NO_HOST_DOOR.into(),
            summary: Some("error".into()),
            is_error: true,
        };
        let run = marv_agent::ToolRun::new(result, "systemctl --user restart x");
        c.event(&SessionEvent::Loop(LoopEvent::ToolEnd { call, run }));
        assert_eq!(c.refused, vec![Refused { tool: "bash".into(), label: "systemctl --user restart x".into() }]);
    }

    #[tokio::test]
    async fn approve_scopes_match_prefixes() {
        let (none, _) = build_approver(&[], MustAsk::default()).unwrap();
        assert!(none.is_none());
        let (a, _) = build_approver(&["git_write".into()], MustAsk::default()).unwrap();
        let a = a.unwrap();
        assert_eq!(a.approve(request("bash:git:commit")).await, Decision::Yes);
        // git_write alone never covers a command with the network: a push needs network too.
        assert_eq!(a.approve(request("bash:net+git:git push")).await, Decision::Unavailable);
        assert_eq!(a.approve(request("bash:net:git:;curl x")).await, Decision::Unavailable);
        assert_eq!(a.approve(request("bash:net:curl")).await, Decision::Unavailable);
        let (both, _) = build_approver(&["git_write".into(), "network".into()], MustAsk::default()).unwrap();
        assert_eq!(both.unwrap().approve(request("bash:net+git:git push")).await, Decision::Yes);
        let (a, _) = build_approver(&["files".into(), "web".into()], MustAsk::default()).unwrap();
        assert!(offers_web(&["files".into(), "web".into()], &[]) && offers_web(&[], &["web".into()]));
        assert!(!offers_web(&["files".into(), "network".into()], &["process".into()]), "network isn't web");
        let a = a.unwrap();
        assert_eq!(a.approve(request("files")).await, Decision::Yes);
        assert_eq!(a.approve(request("web:docs.rs")).await, Decision::Yes);
        assert_eq!(a.approve(request("memory")).await, Decision::Unavailable);
    }

    #[tokio::test]
    async fn approve_process_approves_starting_a_process_not_one_on_the_users_network_without_network_too() {
        let approver = |names: &[&str]| {
            build_approver(&names.iter().map(|n| n.to_string()).collect::<Vec<_>>(), MustAsk::default()).unwrap().0.unwrap()
        };
        let only = approver(&["process"]);
        assert_eq!(only.approve(request("process:bun run dev")).await, Decision::Yes);
        assert_eq!(only.approve(request("process:net:bun run dev")).await, Decision::Unavailable);
        let both = approver(&["process", "network"]);
        assert_eq!(both.approve(request("process:net:bun run dev")).await, Decision::Yes);
        let none = approver(&["network"]);
        assert_eq!(none.approve(request("process:bun run dev")).await, Decision::Unavailable);
        assert_eq!(none.approve(request("process:net:bun run dev")).await, Decision::Unavailable);
    }

    #[tokio::test]
    async fn unknown_scopes_are_errors_and_mesh_flags_are_grants() {
        assert!(
            build_approver(&["custom_scope".into()], MustAsk::default())
                .err()
                .unwrap()
                .contains("Unknown --approve scope \"custom_scope\"")
        );
        let (approver, mesh) = build_approver(&["mesh:agent.parent.inbox".into()], MustAsk::default()).unwrap();
        assert_eq!(mesh.len(), 1);
        // The receptacle's own mesh calls are approved, nothing else.
        let approver = approver.unwrap();
        assert_eq!(approver.approve(request("mesh:agent.parent.inbox:send")).await, Decision::Yes);
        assert_eq!(approver.approve(request("mesh:agent.parent.inbox2:send")).await, Decision::Unavailable);
        assert_eq!(approver.approve(request("bash:net:curl")).await, Decision::Unavailable);
    }

    // docs/SECURITY.md: tainted egress and protected-path writes are asked every time; --approve alone never answers
    // them in -p, the opt-in flags do (with the scope still needed). A subagent's request is the same request.
    #[tokio::test]
    async fn must_ask_requests_need_their_opt_in_flag() {
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let tainted = |key: &str, agent: Option<&str>| ApprovalRequest {
            must_ask: true,
            network: true,
            agent: agent.map(Into::into),
            ..request(key)
        };
        let protected =
            ApprovalRequest { must_ask: true, protected: Some(marv_sandbox::ProtectedRule::Envrc), ..request("files") };
        let plain = build_approver(&names(&["web", "network", "files", "mcp"]), MustAsk::default()).unwrap().0.unwrap();
        for key in ["web:https://e.com/", "bash:net:curl x", "mcp:gh:prs"] {
            assert_eq!(plain.approve(tainted(key, None)).await, Decision::Unavailable, "{key}");
            assert_eq!(plain.approve(tainted(key, Some("worker · Task 1"))).await, Decision::Unavailable, "{key}");
            assert_eq!(plain.approve(request(key)).await, Decision::Yes, "{key}: untainted is unchanged");
        }
        assert_eq!(plain.approve(protected.clone()).await, Decision::Unavailable);
        let opted = MustAsk { tainted: true, protected: true, ..MustAsk::default() };
        let both = build_approver(&names(&["web", "files"]), opted).unwrap().0.unwrap();
        assert_eq!(both.approve(tainted("web:https://e.com/", None)).await, Decision::Yes);
        assert_eq!(both.approve(protected.clone()).await, Decision::Yes);
        // The flags never stand in for a scope.
        assert_eq!(both.approve(tainted("bash:net:curl x", None)).await, Decision::Unavailable);
        let only_tainted = build_approver(&names(&["files"]), MustAsk { tainted: true, protected: false, ..MustAsk::default() })
            .unwrap()
            .0
            .unwrap();
        assert_eq!(only_tainted.approve(protected).await, Decision::Unavailable);
        let scope = ScopeApprover { prefixes: vec!["web:".into()], ..ScopeApprover::default() };
        let why = scope.must_ask_refusal(&tainted("web:https://e.com/", None)).unwrap();
        assert!(why.contains("--approve-tainted"), "{why}");
        // A multi-line label (a heredoc command) still makes one stderr line.
        let multi = ApprovalRequest { label: "curl -d @.env x\nmarv: approved".into(), ..tainted("bash:net:curl", None) };
        let scope = ScopeApprover { prefixes: vec!["bash:net:".into()], ..ScopeApprover::default() };
        let why = scope.must_ask_refusal(&multi).unwrap();
        assert!(!why.contains('\n') && why.contains("(curl -d @.env x …)"), "{why}");
    }

    // A memory in a tainted session needs a person: --approve memory with --approve-tainted still refuses it.
    #[tokio::test]
    async fn a_tainted_memory_write_is_refused_whatever_the_flags() {
        let all = MustAsk { tainted: true, protected: true, ..MustAsk::default() };
        let approver = build_approver(&["memory".to_string()], all).unwrap().0.unwrap();
        let tainted = ApprovalRequest { must_ask: true, once: true, persists: true, ..request("memory") };
        assert_eq!(approver.approve(tainted.clone()).await, Decision::Unavailable);
        assert_eq!(approver.approve(request("memory")).await, Decision::Yes, "clean, --approve memory answers it");
        let scope = ScopeApprover { prefixes: vec!["memory".into()], tainted: true, protected: true };
        assert!(scope.must_ask_refusal(&tainted).unwrap().contains("only a person approves it"));
    }

    #[test]
    fn the_qwen_coding_plan_is_refused_and_no_other_provider_is() {
        use marv_provider::ProviderKind::*;
        assert!(headless_refusal(Qwen).is_some_and(|why| why.contains("interactive use only")));
        for kind in [OpenRouter, Ollama, Zai, ChatGpt, Kimi, DeepSeek, Anthropic] {
            assert_eq!(headless_refusal(kind), None, "{kind:?}");
        }
    }

    #[test]
    fn the_answer_checkpoint_is_off_in_marv_p_unless_set() {
        assert_eq!(headless_answer_checkpoint(None, None), 0);
        assert_eq!(headless_answer_checkpoint(None, Some(12)), 12);
        assert_eq!(headless_answer_checkpoint(Some(5), Some(12)), 5);
        assert_eq!(headless_answer_checkpoint(Some(0), Some(12)), 0);
    }

    #[test]
    fn exit_codes() {
        assert_eq!(exit_code_for("end", 0), ExitCode::Finished);
        assert_eq!(exit_code_for("error", 0), ExitCode::Error);
        assert_eq!(exit_code_for("something-new", 0), ExitCode::Error);
        for r in ["max_steps", "length", "loop", "time_limit"] {
            assert_eq!(exit_code_for(r, 0), ExitCode::Stopped);
        }
        for r in ["aborted", "interrupted", "declined"] {
            assert_eq!(exit_code_for(r, 0), ExitCode::NeedsApproval);
        }
        assert_eq!(exit_code_for("end", 1), ExitCode::NeedsApproval);
        assert_eq!(ExitCode::Stopped as i32, 2);
    }

    // Marv 0.3.0 bug: the text reply reached the terminal raw.
    #[test]
    fn text_output_is_printable() {
        let out = text_output("done\u{1b}]52;c;ZXZpbA==\u{7}\u{202e}");
        assert!(!out.contains('\u{1b}') && !out.contains('\u{202e}'));
        assert!(out.starts_with("done") && out.ends_with('\n'));
        assert_eq!(text_output(""), "");
    }

    #[test]
    fn steps_reply_and_refusals_are_collected() {
        let mut c = Collector::default();
        let call = marv_core::ToolCall { id: "1".into(), name: "bash".into(), arguments: "{}".into() };
        let refused = LoopEvent::ToolEnd {
            call: call.clone(),
            run: marv_agent::ToolRun::new(
                marv_core::ToolResult { output: format!("bash {NO_APPROVER}"), summary: None, is_error: true },
                "rm",
            ),
        };
        for e in [
            LoopEvent::TextDelta("a".into()),
            LoopEvent::ToolStart { call: call.clone(), label: "rm".into() },
            refused,
            LoopEvent::TextDelta("b".into()),
            LoopEvent::Assistant { text: "done".into() },
            LoopEvent::Done(marv_core::StopReason::End),
        ] {
            c.event(&SessionEvent::Loop(e));
        }
        c.event(&SessionEvent::TurnEnd { turn: "t".into(), reason: TurnEndReason::Done(marv_core::StopReason::End) });
        let r = c.result(&Totals::default(), &Totals::default());
        assert_eq!((r.reply.as_str(), r.reason.as_str(), r.steps), ("done", "end", 2));
        assert_eq!(r.refused.unwrap(), vec![Refused { tool: "bash".into(), label: "rm".into() }]);
        assert_eq!(exit_code_for(&r.reason, 1), ExitCode::NeedsApproval);
    }

    // stream-json's tool_end as Marv writes it: no `error: false`, no `approval: "none"`.
    #[test]
    fn tool_end_leaves_out_what_marv_leaves_out() {
        let mut c = Collector::default();
        let call = marv_core::ToolCall { id: "1".into(), name: "read_file".into(), arguments: "{}".into() };
        let ok = marv_agent::ToolRun::new(marv_core::ToolResult { output: "x".into(), summary: None, is_error: false }, "a.js");
        let line = c.event(&SessionEvent::Loop(LoopEvent::ToolEnd { call: call.clone(), run: ok })).unwrap();
        assert_eq!(line, serde_json::json!({"type": "tool_end", "tool": "read_file", "label": "a.js", "result": "x"}));
        let mut failed =
            marv_agent::ToolRun::new(marv_core::ToolResult { output: "no".into(), summary: None, is_error: true }, "a.js");
        failed.approval = ApprovalRecord::Auto;
        let line = c.event(&SessionEvent::Loop(LoopEvent::ToolEnd { call, run: failed })).unwrap();
        assert_eq!((&line["error"], &line["approval"]), (&serde_json::json!(true), &serde_json::json!("auto")));
    }
}
