//! `python` (#321): a Python interpreter that lives for the session, for data work: load a file once, then ask
//! question after question of it, and draw charts. New in marv-rs (no Marv file).
//!
//! - **Actions:** `run` (code; what it printed, the last expression's `repr`, a traceback trimmed to the code, and the
//!   matplotlib figures it left open, saved as PNG), `vars` (names, types, shapes and columns of what's defined: a cheap
//!   way to re-orient after a compaction), `reset` (a fresh interpreter), `interrupt` (stops a run in progress). A run
//!   has a timeout (default [`DEFAULT_TIMEOUT_S`], at most [`MAX_TIMEOUT_S`]); one that passes it is interrupted and
//!   what was defined stays. The interpreter itself is [`kernel`]'s.
//! - **Approvals are bash's** for a sandboxed command without network: a `run` is `Execute`, `auto_safe` and
//!   `auto_sandboxed` while the sandbox is on (it can only change the project's files, with `.git` read-only), and
//!   asks when it's off; in a woken turn (project read-only for unasked commands) it asks, since the interpreter keeps
//!   the project writable. `vars`, `reset` and `interrupt` touch only the session's own interpreter and don't ask.
//!   Scope `python:<code>` ("this exact code"), so `marv -p --approve python` covers every run.
//! - **Provenance:** the project's in the sandbox (no network, ever: packages are installed with bash), outside text
//!   (`Network`) with the sandbox off, as bash's.
//! - **Figures** go back as host paths in [`ToolOutput::figures`]: the session turns them into images for a model
//!   that reads them (`marv_session::runner`); the result names each file, so any model, and the person, can open it.
//! - **Missing packages** are said plainly, with the command that installs them; nothing is installed for the person
//!   (that needs the network, and asks, through bash).
//! - The main agent's only (`floor::MAIN_AGENT_ONLY`): one interpreter per session, which subagents running at the
//!   same time would trample.

pub mod kernel;

use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::output::cut_for_call;
use crate::types::{Preview, Scope, Tool, ToolContext, ToolError, ToolOutput};
use kernel::{Cause, Ended, Interpreter, RunReport, StartContext};

pub const PYTHON: &str = "python";
pub const DEFAULT_TIMEOUT_S: u64 = 120;
pub const MAX_TIMEOUT_S: u64 = 600;
/// Said when the context has no interpreter: a subagent's, or a session without one.
pub const NO_KERNEL: &str = "The Python session is the main agent's: it isn't available here. Use bash to run a script.";

pub const DESCRIPTION: &str = "Run Python in an interpreter that stays alive for the whole session: variables, imports and loaded data are kept between calls, so load a file once and keep asking questions of it. run executes code and returns what it printed, the value of its last expression, and a short traceback on error; matplotlib figures left open are saved as PNG files (the result gives their paths, and you see them when you can read images). vars lists what's defined (names, types, shapes, columns). reset starts a fresh interpreter. interrupt stops a run in progress. It uses the project's .venv when there is one, else python3. Same sandbox as bash: only the project folder is writable, and there is no network (install packages with bash). A run that passes its timeout is interrupted, and what was defined is kept.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PythonAction {
    #[default]
    Run,
    Vars,
    Reset,
    Interrupt,
}

impl PythonAction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Vars => "vars",
            Self::Reset => "reset",
            Self::Interrupt => "interrupt",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PythonInput {
    /// Default `run` (a call with only `code` is a run).
    #[serde(default)]
    pub action: PythonAction,
    pub code: Option<String>,
    pub timeout: Option<u64>,
}

pub struct PythonTool;

impl PythonTool {
    fn sandboxed_run(input: &PythonInput, ctx: &ToolContext) -> bool {
        input.action == PythonAction::Run && ctx.sandbox.active()
    }
}

#[async_trait]
impl Tool for PythonTool {
    type Input = PythonInput;

    fn name(&self) -> &str {
        PYTHON
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["run", "vars", "reset", "interrupt"], "description": "run code (the default), list what's defined (vars), start a fresh interpreter (reset), or stop a run in progress (interrupt)."},
                "code": {"type": "string", "minLength": 1, "description": "run: the Python code. The value of its last line, if it's an expression, is shown (like a notebook cell)."},
                "timeout": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_S, "description": format!("run: seconds before it's interrupted. Default {DEFAULT_TIMEOUT_S}.")}
            },
            "additionalProperties": false
        })
    }
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Execute
    }
    fn check(&self, input: &PythonInput) -> Result<(), String> {
        if input.timeout.is_some_and(|t| !(1..=MAX_TIMEOUT_S).contains(&t)) {
            return Err(format!("timeout: must be between 1 and {MAX_TIMEOUT_S}"));
        }
        match input.action {
            PythonAction::Run if input.code.as_deref().is_none_or(|c| c.trim().is_empty()) => {
                Err("code: run needs the Python code to run: {\"action\": \"run\", \"code\": \"df.describe()\"}".into())
            }
            _ => Ok(()),
        }
    }
    fn label(&self, input: &PythonInput) -> String {
        match input.action {
            PythonAction::Run => {
                let code = input.code.as_deref().unwrap_or("");
                let first = code.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                let more = code.lines().filter(|l| !l.trim().is_empty()).count() > 1;
                let short: String = first.chars().take(80).collect();
                if more || short.len() < first.len() { format!("{short} …") } else { short }
            }
            other => other.as_str().into(),
        }
    }
    /// Only a run asks (as bash would); the rest touch nothing but the session's interpreter.
    fn needs_approval(&self, input: &PythonInput) -> Option<bool> {
        (input.action != PythonAction::Run).then_some(false)
    }
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Project
    }
    /// With the sandbox off the interpreter has the network: what it prints may be whatever a server sent.
    fn provenance_in(&self, _input: &PythonInput, ctx: &ToolContext) -> marv_core::Provenance {
        if ctx.sandbox.active() { marv_core::Provenance::Project } else { marv_core::Provenance::Network }
    }
    fn uses_network_in(&self, input: &PythonInput, ctx: &ToolContext) -> bool {
        input.action == PythonAction::Run && !ctx.sandbox.active()
    }
    fn scope(&self, input: &PythonInput) -> Option<Scope> {
        Some(Scope {
            key: format!("python:{}", input.code.as_deref().unwrap_or(input.action.as_str())),
            description: "this exact code".into(),
        })
    }
    /// In the sandbox, without network, with `.git` read-only: it can only change the project's own files, like a
    /// sandboxed bash command.
    fn auto_safe(&self, input: &PythonInput, ctx: &ToolContext) -> bool {
        Self::sandboxed_run(input, ctx)
    }
    /// Not in a turn whose unasked commands see the project read-only (a wake): the interpreter has it writable.
    fn auto_sandboxed(&self, input: &PythonInput, ctx: &ToolContext) -> bool {
        Self::sandboxed_run(input, ctx) && !ctx.mode.sandboxed_unasked_project_read_only()
    }

    async fn preview(&self, input: &PythonInput, ctx: &ToolContext) -> Result<Preview, ToolError> {
        if ctx.python.is_none() {
            return Err(ToolError::new(NO_KERNEL));
        }
        let sandboxed = ctx.sandbox.active();
        let mut notes = vec!["the session's Python, which keeps what's defined".to_string()];
        if sandboxed {
            notes.push("sandboxed · no network".into());
        }
        if let Some(t) = input.timeout {
            notes.push(format!("timeout {t}s"));
        }
        Ok(Preview {
            title: "Run Python".into(),
            command: input.code.clone(),
            note: Some(notes.join(" · ")),
            warning: (!sandboxed).then(|| "the sandbox is off, so this runs WITHOUT a sandbox".to_string()),
            ..Preview::default()
        })
    }

    async fn run(&self, input: &PythonInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let Some(kernel) = &ctx.python else { return Err(ToolError::new(NO_KERNEL)) };
        match input.action {
            PythonAction::Interrupt => Ok(if kernel.interrupt() {
                ToolOutput::ok("Interrupted the run in progress.", "interrupted")
            } else {
                ToolOutput::ok(
                    "Nothing is running. (A run is interrupted on its own when its timeout passes or the user stops it.)",
                    "nothing running",
                )
            }),
            PythonAction::Reset => Ok(if kernel.shutdown().await {
                ToolOutput::ok(
                    "Stopped the interpreter: everything defined is gone. The next run starts a fresh one (and picks up a .venv made since).",
                    "reset",
                )
            } else {
                ToolOutput::ok("No interpreter was running. The next run starts a fresh one.", "reset")
            }),
            PythonAction::Vars => {
                let text = kernel.vars(&ctx.cancel).await?;
                let text = text.unwrap_or_else(|| "No interpreter is running yet, so nothing is defined.".into());
                let source = self.provenance_in(input, ctx);
                let mut out = ToolOutput::ok(cut_for_call(&text, ctx, source), "vars");
                out.provenance = source;
                Ok(out)
            }
            PythonAction::Run => {
                let timeout = crate::bash::timeout_within_deadline(input.timeout.unwrap_or(DEFAULT_TIMEOUT_S), ctx.deadline);
                let start = StartContext {
                    root: ctx.root.clone(),
                    sandbox: ctx.sandbox.clone(),
                    state: ctx.tool_output.as_ref().map(|d| d.join("python")),
                };
                let code = input.code.as_deref().unwrap_or("");
                let report = kernel.run(code, Duration::from_secs(timeout), &start, &ctx.cancel).await?;
                let source = self.provenance_in(input, ctx);
                let (text, summary, is_error) = format_report(&report);
                let mut out = ToolOutput::ok(cut_for_call(&text, ctx, source), summary);
                out.is_error = is_error;
                out.provenance = source;
                out.figures = report.figures;
                Ok(out)
            }
        }
    }
}

/// The model's text for a run, the transcript's summary, and whether it failed.
pub fn format_report(report: &RunReport) -> (String, String, bool) {
    let mut parts: Vec<String> = report.notes.clone();
    if let Some(interpreter) = &report.interpreter
        && report.notes.iter().any(|n| n.starts_with("Started Python"))
        && !interpreter.missing.is_empty()
    {
        parts.push(format!(
            "Not installed for it: {}. {}",
            interpreter.missing.join(", "),
            install_hint(&interpreter.missing.join(" "), interpreter)
        ));
    }
    if !report.output.is_empty() {
        parts.push(report.output.trim_end_matches('\n').to_string());
    }
    if let Some(result) = &report.result {
        // A table's repr starts on its own line, so its columns line up.
        parts.push(if result.contains('\n') { format!("Out:\n{result}") } else { format!("Out: {result}") });
    }
    if let Some(error) = &report.error {
        parts.push(error.trim_end().to_string());
        if let (Some(module), Some(interpreter)) = (&report.missing, &report.interpreter) {
            parts.push(format!(
                "{module} isn't installed for this Python ({}). {}",
                interpreter.shown,
                install_hint(&package_of(module), interpreter)
            ));
        }
    }
    if !report.figures.is_empty() {
        let paths: Vec<String> = report.figures.iter().map(|p| p.display().to_string()).collect();
        parts.push(format!("Figures saved as PNG (the user can open them): {}", paths.join(", ")));
    }
    if report.figures_skipped > 0 {
        parts.push(if !report.no_figure_folder {
            format!("{} figure(s) couldn't be saved.", report.figures_skipped)
        } else {
            format!("{} figure(s) weren't saved: Marv has no folder for them here. Save one yourself with plt.savefig(\"chart.png\").", report.figures_skipped)
        });
    }
    let ended = report.ended.map(|e| match e {
        Ended::TimedOut(s) => format!("[timed out after {s}s: interrupted; everything defined is kept]"),
        Ended::Stopped => "[stopped by the user: interrupted; everything defined is kept]".into(),
        Ended::Interrupted => "[interrupted; everything defined is kept]".into(),
        Ended::Killed(cause) => {
            let why = match cause {
                Cause::Timeout(s) => format!("timed out after {s}s"),
                Cause::Stop => "stopped by the user".into(),
                Cause::Interrupt => "interrupted".into(),
            };
            format!("[{why}, and it didn't stop when interrupted, so the interpreter was killed: everything defined is gone; the next run starts fresh]")
        }
        Ended::Died(code) => format!(
            "[the interpreter exited during the run{}: everything defined is gone; the next run starts fresh]",
            code.map(|c| format!(" (code {c})")).unwrap_or_default()
        ),
    });
    parts.extend(ended);
    parts.extend(report.after.iter().cloned());
    let nothing = report.output.is_empty() && report.result.is_none() && report.error.is_none() && report.figures.is_empty();
    if nothing && report.ended.is_none() {
        parts.push("(no output)".into());
    }
    let failed = report.error.is_some() || matches!(report.ended, Some(Ended::Killed(_) | Ended::Died(_)));
    let summary = match (report.ended, failed, report.figures.len()) {
        (Some(Ended::TimedOut(s)), _, _) => format!("timed out after {s}s"),
        (Some(Ended::Killed(_) | Ended::Died(_)), _, _) => "interpreter restarted".into(),
        (Some(_), _, _) => "interrupted".into(),
        (None, true, _) => "error".into(),
        (None, false, 0) => "ok".into(),
        (None, false, 1) => "1 figure".into(),
        (None, false, n) => format!("{n} figures"),
    };
    (parts.join("\n"), summary, failed)
}

/// The pip name of a module people often import under another name.
fn package_of(module: &str) -> String {
    match module {
        "sklearn" => "scikit-learn",
        "PIL" => "pillow",
        "cv2" => "opencv-python",
        "yaml" => "pyyaml",
        "bs4" => "beautifulsoup4",
        "dateutil" => "python-dateutil",
        other => other,
    }
    .to_string()
}

/// How to install `packages` for this interpreter, through bash with the network (which asks).
fn install_hint(packages: &str, interpreter: &Interpreter) -> String {
    if interpreter.venv {
        format!(
            "To install: bash with network: true, `uv pip install {packages}` (or `.venv/bin/python -m pip install {packages}`); then run again, what's defined stays."
        )
    } else {
        format!(
            "To install: bash with network: true, `uv venv --python /usr/bin/python3 && uv pip install {packages}` (or `python3 -m venv .venv && .venv/bin/pip install {packages}`); then python reset to switch to the project's .venv (what's defined is lost)."
        )
    }
}

#[cfg(test)]
mod tests;
