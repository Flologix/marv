//! Launching the TUI: the interactive half of Marv's `src/cli.tsx`, the engine half of `src/app.tsx` (commands,
//! config, setup, resume, startup notices), and the App's Herdr reporting (`src/herdr.ts` is marv-mesh's `herdr.rs`).
//!
//! Startup, in Marv's order: the project root is the current folder; read AGENTS.md once (#62: or CLAUDE.md, plus the
//! parents' and ~/.marv's, cut at 20k in all; the cut and the list of files go to the startup notice); load skills and agents (project + personal; problems shown at startup); load the MCP config and
//! start the manager in the background; memory; migrate `~/.ekko` (default location only); load the config file (a
//! broken one exits 1 with "Fix the file, or delete it to run setup again."); hidden PATH folders for the startup
//! notice; Herdr reporting in a Herdr pane; then the UI. On the way out: `session.flush()` (the App awaits it after
//! restoring the terminal), MCP close (≤ 2 s), Herdr release (≤ 1 s). SIGHUP (the terminal closed) and SIGTERM take the
//! same way out (#196, `crate::signals`), its terminal writes bounded.
//!
//! The TUI (`marv-tui`) doesn't depend on marv-session: it drives a [`SessionPort`] and renders [`UiEvent`]s. The
//! bridge is [`Bridge`]:
//! - [`SessionPort`] over [`MarvSession`]: `send` runs a turn on its own task and forwards its events;
//! - [`map_event`] turns each `SessionEvent` (and the `LoopEvent`s inside) into `UiEvent`s;
//! - `run_command` runs `commands::run_command` and applies the [`CommandAction`]: the engine side here (config,
//!   memory, compaction, resume, ratings), the UI side as events (`Message`, `Clear`, `OpenSetup`, `Sessions`, `Exit`);
//! - [`TuiApprover`] is the session's approver: each request becomes a `UiEvent::Approval` and waits for
//!   [`SessionPort::answer`]. The queue itself (head, "N more waiting", Always covers the scope) is the App's.
//!
//! Herdr (Marv `app.tsx`): `blocked` while an approval waits (message: the asking subagent and the request's label),
//! `working` while a turn or `/compact` runs, `idle` otherwise; the session (id and file) at startup and whenever the
//! id changes (`/clear`, a resume). The App has no hook for its own state, so the bridge tracks what it handed out:
//! approvals not yet answered, and work it started.
//!
//! `/undo` (Marv #16): the session's `undo_plan()`, its files and diffs asked through the same approval queue (`once`),
//! then `undo()` and `undo_summary`'s line; refused while a turn runs.
//!
//! MCP (Marv #6, #18, #46): `/mcp trust` trusts the project's waiting servers (for their exact config) and starts them;
//! `/mcp add` looks the source up (all fetching before the approval, Esc stops it), asks once (yes or no) with the
//! exact JSON, writes that JSON to `~/.marv/mcp.json` and starts the server without a restart; `/mcp search` asks the
//! MCP Registry; `/mcp remove` takes one of yours out and stops it (no approval: the user typed it, and it takes
//! capability away); `/mcp login` opens the browser where one can open, shows the link either way, and takes a pasted
//! callback address ([`SessionPort::login_callback`]) for a browser on another machine; `/mcp logout` revokes where
//! the server can and forgets the tokens. None of them is a turn. Once the servers have started, one notice says
//! which failed, which wait for trust and which need a login; a login that runs out later is told once.
//!
//! Port notes (marv-rs):
//! - `marv -c` resumes before the UI starts, so a message can't be typed into the session being swapped out (Marv held
//!   `send` with "Loading your last session…"); the App gets `Resumed` as its first event.
//! - The saved transcript is the session's default (the messages and the replies): the App owns the transcript the
//!   user sees and the boundary has no way to read it back. Tool entries and notices aren't restored on resume.
//! - A `must_ask` request (tainted egress, a protected path) carries its protected rule's reason into the preview's
//!   warning line, since the view's `ApprovalRequest` has no `protected` field.

use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::future::BoxFuture;
use marv_agent::LoopEvent;
use marv_core::{StopReason, printable};
use marv_mcp::install::proposal::{ResolveDeps, added_notice, approval_for};
use marv_mcp::install::{Resolved, parse_add_args, resolve_add};
use marv_mcp::manager::{McpServerStatus, McpState};
use marv_mcp::oauth::{Authorize, CallbackCheck, Revoked};
use marv_mcp::personal_file::{add_personal_server, personal_server_names, remove_personal_server};
use marv_mesh::herdr::{HerdrReporter, HerdrState, herdr_target};
use marv_mesh::radio::{PresenceState, Radio, RosterState};
use marv_provider::ProviderKind;
use marv_provider::factory::{ConfigFactory, LoadModels, MakeProvider};
use marv_session::checks::{ProjectCheckResult, project_check_notice};
use marv_session::commands::{self, CommandAction, CommandContext, MemoryTarget};
use marv_session::config::{
    Config, ConfigStore, DiagnosticsSetting, Env, FileConfig, MaxStepsSetting, RadioSetting, default_config_dir, mask_key,
    migrate_legacy_config, needs_setup, preset, resolve_config,
};
use marv_session::diagnostics::notice as check_notice;
use marv_session::mcp_tools::McpHandle;
use marv_session::memory::{Memories, MemoryPaths, load_memory, memory_paths};
use marv_session::paths::{home_dir, project_key, shorten_home};
use marv_session::project_trust::{ProjectFiles, TrustStatus, load_project, untrusted_notice};
use marv_session::prompt::{InstructionSource, Instructions, instruction_sources_item, instructions_cut_item};
use marv_session::sessions::SessionStore;
use marv_session::skills::LoadedSkill;
use marv_session::trajectory::TrajectoryStore;
use marv_session::{
    CompactFailure, CompactResult, Configure, Feedback, MarvSession, ProviderChoice, RateOutcome, ResumeTarget, SendOptions,
    SessionEvent, SessionInit, TurnEndReason, TurnStatus,
};
use marv_tui::app::{App, AppOptions};
use marv_tui::view::{
    self, ApprovalId, CommandInfo, CommandKind, Notice, NoticeItem, NoticeTone, ProviderId, Role, SessionPort, SettingAction,
    SettingInfo, SetupAnswer, SetupContext, SetupStart, StatusInfo, UiEvent, WelcomeInfo,
};
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// How long the MCP servers get to shut down on the way out.
const MCP_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long Herdr gets to hear that Marv left the pane.
const HERDR_RELEASE_TIMEOUT: Duration = Duration::from_secs(1);
const WORKING: &str = "Marv is working: stop the current turn (Esc) before resuming another session.";
const NEXT_TIME: &str = "Marv will use it from the next conversation (/clear starts one).";
const NOT_ADDED: &str = "Stopped: nothing was added.";

/// `/mcp add`'s lookup and `/mcp search`: the network, given the lookup's Esc (tests: the install fixtures).
pub type McpDeps = Arc<dyn Fn(CancellationToken) -> Arc<dyn ResolveDeps> + Send + Sync>;

// ---------------------------------------------------------------------------------------------------------------------
// Mapping: engine types → the TUI's view types
// ---------------------------------------------------------------------------------------------------------------------

fn diff_line(line: &marv_tools::DiffLine) -> view::DiffLine {
    let kind = match line.kind {
        marv_tools::DiffKind::Add => view::DiffKind::Add,
        marv_tools::DiffKind::Del => view::DiffKind::Del,
        marv_tools::DiffKind::Ctx => view::DiffKind::Ctx,
        marv_tools::DiffKind::Gap => view::DiffKind::Gap,
    };
    view::DiffLine { kind, text: line.text.clone(), old_line: line.old_line, new_line: line.new_line }
}

fn diff_shown(diff: &marv_tools::DiffShown) -> view::DiffShown {
    view::DiffShown { lines: diff.lines.iter().map(diff_line).collect(), more: diff.more }
}

/// The approval as the prompt shows it. A protected path's reason joins the warning line.
pub fn approval_request(request: &marv_tools::ApprovalRequest) -> view::ApprovalRequest {
    let p = &request.preview;
    let protected = request.protected.map(|rule| {
        let info = rule.info();
        format!("changes {}: {}", info.pattern, info.why)
    });
    let warning = match (p.warning.clone(), protected) {
        (Some(w), Some(why)) => Some(format!("{w} · {why}")),
        (w, why) => w.or(why),
    };
    view::ApprovalRequest {
        reason: request.reason,
        questions: None,
        secret: None,
        tool: request.tool.clone(),
        label: request.label.clone(),
        preview: view::Preview {
            title: p.title.clone(),
            diff: p.diff.as_ref().map(|d| d.iter().map(diff_line).collect()),
            command: p.command.clone(),
            text: p.text.clone(),
            note: p.note.clone(),
            warning,
            files: p.files.as_ref().map(|files| {
                files
                    .iter()
                    .map(|f| view::PreviewFile {
                        title: f.title.clone(),
                        diff: f.diff.as_ref().map(diff_shown),
                        note: f.note.clone(),
                    })
                    .collect()
            }),
        },
        scope: view::Scope { key: request.scope.key.clone(), description: request.scope.description.clone() },
        agent: request.agent.clone(),
        network: request.network,
        once: request.once,
        must_ask: request.must_ask,
        door: request.door,
    }
}

pub fn totals(t: &marv_session::Totals) -> view::Totals {
    view::Totals {
        requests: t.requests,
        prompt_tokens: t.prompt_tokens,
        cached_tokens: t.cached_tokens,
        completion_tokens: t.completion_tokens,
        cost: t.cost,
        estimated: t.estimated.unwrap_or(false),
        local: t.local.unwrap_or(false),
    }
}

/// A saved transcript entry: both sides keep Marv's JSON field names, so the session file's shape is the bridge.
pub fn transcript_message(m: &marv_session::Message) -> Option<view::Message> {
    serde_json::to_value(m).ok().and_then(|v| serde_json::from_value(v).ok())
}

/// A transcript entry (the App gives it its own id).
fn message(role: Role, text: impl Into<String>) -> view::Message {
    view::Message { id: 0, role, text: text.into(), is_error: false, markdown: false, notice: None, tool: None }
}

/// #175: a path the person typed or pasted, as a file: `~/` expanded, a `file://` address or quotes taken off, `\ `
/// unescaped (what a terminal types for a dragged-in file), relative to the project.
fn resolve_typed_path(text: &str, root: &Path) -> PathBuf {
    let mut path = text.trim().to_string();
    for quote in ['\'', '"'] {
        if path.len() >= 2 && path.starts_with(quote) && path.ends_with(quote) {
            path = path[1..path.len() - 1].to_string();
        }
    }
    if let Some(rest) = path.strip_prefix("file://") {
        path = percent_decode(rest);
    }
    let path = path.replace("\\ ", " ");
    match path.strip_prefix("~/") {
        Some(rest) => marv_session::paths::home_dir().join(rest),
        None => root.join(path),
    }
}

/// `%20` and the like in a `file://` address.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%').then(|| text.get(i + 1..i + 3)).flatten().and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// #175: the image files a message names by path (a word ending in `.png`, `.jpg`, `.jpeg`, `.webp` or `.gif` that is
/// a file), each once. A path with spaces counts when quoted or `\ `-escaped. Only a path written as one (absolute,
/// `~/`, `./` or `../`): "optimize assets/logo.png" is about the file, and attaching it would taint a coding session.
fn typed_image_paths(text: &str, root: &Path) -> Vec<PathBuf> {
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, quote) {
            ('\\', None) if chars.peek() == Some(&' ') => {
                word.push(' ');
                chars.next();
            }
            ('\'' | '"' | '`', None) if word.is_empty() => quote = Some(c),
            (c, Some(q)) if c == q => {
                quote = None;
                words.push(std::mem::take(&mut word));
            }
            (c, None) if c.is_whitespace() => words.push(std::mem::take(&mut word)),
            (c, _) => word.push(c),
        }
    }
    words.push(word);
    let mut found: Vec<PathBuf> = Vec::new();
    for word in words {
        let word = word.trim_end_matches([',', '.', ';', ':', ')', '?', '!']);
        let written_as_path = ["/", "~/", "./", "../"].iter().any(|p| word.starts_with(p));
        if !written_as_path || !marv_session::images::has_image_extension(word) {
            continue;
        }
        let path = resolve_typed_path(word, root);
        if path.is_file() && !found.contains(&path) {
            found.push(path);
        }
    }
    found
}

fn system(text: impl Into<String>, is_error: bool) -> UiEvent {
    UiEvent::Message(view::Message { is_error, ..message(Role::System, text) })
}

fn notice_message(notice: Notice) -> UiEvent {
    UiEvent::Message(view::Message { notice: Some(notice), ..message(Role::System, "") })
}

/// What a finished call's entry shows. A plain failure shows its message; a subagent that stopped shows its own
/// summary.
pub fn tool_status(run: &marv_agent::ToolRun) -> view::ToolStatus {
    let result = &run.result;
    let summary = if result.is_error && result.summary.as_deref() == Some("error") {
        result.output.split('\n').next().map(str::to_string)
    } else {
        result.summary.clone()
    };
    // A call declined with a reason (#185) didn't run either, though its turn goes on.
    let status = if run.declined || run.approval == marv_agent::ApprovalRecord::Declined {
        view::ToolState::Declined
    } else if result.is_error {
        view::ToolState::Error
    } else {
        view::ToolState::Done
    };
    let diff = run
        .display
        .as_ref()
        .and_then(|d| d.downcast_ref::<marv_session::ToolDisplay>())
        .and_then(|d| d.diff.as_ref())
        .map(diff_shown);
    view::ToolStatus { label: run.label.clone(), status, summary, steps: None, diff }
}

/// A plan call's list, for the screen (`ToolDisplay::plan`); `None` for a call that failed.
fn plan_of(run: &marv_agent::ToolRun) -> Option<Vec<view::PlanItem>> {
    let display = run.display.as_ref()?.downcast_ref::<marv_session::ToolDisplay>()?;
    display.plan.as_deref().map(view_plan)
}

/// Said when `/rewind` comes during a turn (#308).
const REWIND_WORKING: &str = "Marv is working: stop the current turn (Esc) before going back to an earlier message.";

/// A rewind point, for the picker (#308).
fn view_rewind_point(point: marv_session::RewindChoice) -> view::RewindPoint {
    view::RewindPoint {
        turn: point.turn,
        at_ms: point.at_ms,
        text: point.text,
        files: match point.files {
            marv_session::RewindFiles::Restore { turns } => view::RewindFiles::Restore(turns.len()),
            marv_session::RewindFiles::Unchanged => view::RewindFiles::Unchanged,
            marv_session::RewindFiles::Missing(why) => view::RewindFiles::Missing(why),
        },
    }
}

fn view_plan(items: &[marv_tools::PlanItem]) -> Vec<view::PlanItem> {
    items
        .iter()
        .map(|i| view::PlanItem {
            text: i.text.clone(),
            status: match i.status {
                marv_tools::PlanStatus::Pending => view::PlanStatus::Pending,
                marv_tools::PlanStatus::InProgress => view::PlanStatus::InProgress,
                marv_tools::PlanStatus::Done => view::PlanStatus::Done,
            },
        })
        .collect()
}

fn compact_outcome(result: CompactResult) -> view::CompactOutcome {
    match result {
        CompactResult::Compacted { summary, tokens_before, trigger } => {
            view::CompactOutcome::Compacted { summary, tokens_before, overflow: trigger.level() }
        }
        CompactResult::NotCompacted { reason, error, .. } => view::CompactOutcome::NotCompacted {
            reason: match reason {
                CompactFailure::Empty => "empty",
                CompactFailure::Stopped => "stopped",
                CompactFailure::Failed => "failed",
            }
            .into(),
            error,
        },
    }
}

/// One loop event as the UI sees it. `totals`: the session's, for a usage event.
pub fn map_loop(event: &LoopEvent, totals: &dyn Fn() -> view::Totals) -> Option<UiEvent> {
    use LoopEvent as L;
    Some(match event {
        // #96: the error right after it says what happened (or the loop's `Retry`, when it goes on past it).
        L::Discarded { .. } => return None,
        // Marv #63: the session's compaction notice that follows says what was done about it.
        L::Overflow { .. } => return None,
        // #319: a background subagent's report went in: one line says so (its first line, Marv's own, names it).
        L::Note { kind: marv_agent::agent::NoteKind::BackgroundAgent, text } => {
            let first = text.lines().next().unwrap_or("").trim_start_matches("[Marv: ").trim_end_matches(']');
            let first = first.strip_suffix(" Its report:").unwrap_or(first);
            let shown =
                first.strip_prefix("background subagent ").map_or_else(|| first.to_string(), |rest| format!("Subagent {rest}"));
            system(format!("✻ {} Its report went to Marv.", printable(&shown)), false)
        }
        // marv-rs: Marv's notes to the model are for the logs (stream-json, the trajectory); the TUI shows what follows.
        L::Note { .. } => return None,
        L::TextDelta(text) => UiEvent::TextDelta(text.clone()),
        L::ThinkingDelta(text) => UiEvent::ThinkingDelta(text.clone()),
        L::Usage(usage, _) => UiEvent::Usage { last: *usage, totals: totals() },
        L::Assistant { text } => UiEvent::Assistant { text: text.clone() },
        L::SentNow { text } => UiEvent::SentNow { text: text.clone() },
        L::ToolCallDelta { index, name, text } => {
            UiEvent::ToolCallDelta { index: *index, name: name.clone(), text: text.clone() }
        }
        L::ToolStart { call, label } => {
            UiEvent::ToolStart { call_id: call.id.clone(), name: call.name.clone(), label: label.clone() }
        }
        L::ToolEnd { call, run } => {
            UiEvent::ToolEnd { call_id: call.id.clone(), name: call.name.clone(), status: tool_status(run) }
        }
        L::ToolSkipped { call, output } => {
            UiEvent::ToolSkipped { call_id: call.id.clone(), name: call.name.clone(), output: output.clone() }
        }
        L::Error(message) => UiEvent::Error(message.clone()),
        L::StepLimit { steps, continued } => UiEvent::StepLimit { steps: *steps, continued: *continued },
        L::EmptyReply { next } => UiEvent::EmptyReply {
            next: match next {
                marv_agent::agent::EmptyNext::Retry => view::EmptyNext::Retry,
                marv_agent::agent::EmptyNext::Nudge => view::EmptyNext::Nudge,
                marv_agent::agent::EmptyNext::Stop => view::EmptyNext::Stop,
            },
        },
        L::CutOff { continued } => UiEvent::CutOff { continued: *continued },
        L::TextLoop { continued } => UiEvent::TextLoop { continued: *continued },
        L::AnnouncedStep { continued } => UiEvent::AnnouncedStep { continued: *continued },
        L::ToolLoop { continued } => UiEvent::ToolLoop { continued: *continued },
        L::Compacted => UiEvent::Compacted,
        L::Done(reason) => UiEvent::Done(*reason),
        L::Retry { attempt, max, message, continued, .. } => {
            UiEvent::Retry { attempt: *attempt, max: *max, message: message.clone(), continued: *continued }
        }
    })
}

/// What one turn's mapping remembers between events.
#[derive(Default)]
pub struct TurnMap {
    /// Each running subagent's title (its `agent` call's label), by call id: `Subagent` events carry only the id.
    titles: HashMap<String, String>,
    /// The project checks' last pass, for `/checks`.
    pub last_checks: Option<ProjectCheckResult>,
}

/// `/yolo on` in a Marv started with `MARV_YOLO=off` (#74).
pub const YOLO_HELD_OFF: &str = "Yolo stays off in this Marv: it was started with MARV_YOLO=off (a worker started by a Marv out of yolo). Start it without that variable to use yolo.";

/// The startup note of a Marv started with `MARV_TAINTED=1` (#74).
pub const TAINTED_AT_START: &str = "Started by another Marv whose conversation held untrusted content (MARV_TAINTED): its task counts as untrusted here too, so anything that can send data out asks first, even in yolo.";

/// The tainted-session line (marv-rs, docs/SECURITY.md): from now on egress asks, even in yolo.
pub fn tainted_text(source: marv_core::Provenance) -> String {
    let what = match source {
        marv_core::Provenance::Web => "a web page",
        marv_core::Provenance::Mcp => "an MCP server's output",
        marv_core::Provenance::Mesh => "a mesh message",
        marv_core::Provenance::Image => "an image",
        marv_core::Provenance::Hook => "a session-start hook's output",
        marv_core::Provenance::Herdr => "what another Herdr pane shows",
        marv_core::Provenance::Github => "text from GitHub",
        marv_core::Provenance::Network => "a networked command's output",
        marv_core::Provenance::Database => "rows read from a database",
        _ => "untrusted content",
    };
    format!(
        "✻ This conversation now contains {what}. From here on, anything that can send data out (network commands, web, MCP, mesh) asks first, even in yolo."
    )
}

/// One session event as the UI's events (usually one; a subagent's usage also updates the session's totals).
pub fn map_event(
    event: SessionEvent,
    map: &mut TurnMap,
    totals: &dyn Fn() -> view::Totals,
    last: &dyn Fn() -> Option<marv_core::Usage>,
) -> Vec<UiEvent> {
    match event {
        SessionEvent::TurnStart { turn } => vec![UiEvent::TurnStart { turn }],
        SessionEvent::Status(status) => vec![UiEvent::Status(match status {
            TurnStatus::WaitingForMcp => view::TurnStatus::WaitingForMcp,
            TurnStatus::Compacting => view::TurnStatus::Compacting,
            TurnStatus::Checking => view::TurnStatus::Checking,
            TurnStatus::Checkpointing => view::TurnStatus::Checkpointing,
            TurnStatus::Running => view::TurnStatus::Running,
        })],
        SessionEvent::Loop(event) => {
            // Providers reuse call ids from step to step (Ollama's call_0…): a new agent call replaces the title.
            if let LoopEvent::ToolStart { call, label } = &event
                && call.name == "agent"
            {
                map.titles.insert(call.id.clone(), label.clone());
            }
            let mut out: Vec<UiEvent> = map_loop(&event, totals).into_iter().collect();
            // The main agent's plan call: its new list, pinned above the prompt (#15). Subagents have no plan tool.
            // #303: an approved exit_plan seeds it too.
            if let LoopEvent::ToolEnd { call, run } = &event
                && (call.name == "plan" || call.name == marv_tools::exit_plan::EXIT_PLAN)
                && let Some(items) = plan_of(run)
            {
                out.push(UiEvent::Plan(items));
            }
            out
        }
        SessionEvent::Subagent { call_id, event } => {
            let title = map.titles.get(&call_id).cloned().unwrap_or_default();
            let mut out = Vec::new();
            // Subagents' requests count toward the session's tokens and cost; the context bar stays the main agent's.
            if matches!(event, LoopEvent::Usage(..))
                && let Some(last) = last()
            {
                out.push(UiEvent::Usage { last, totals: totals() });
            }
            if let Some(event) = map_loop(&event, totals) {
                out.push(UiEvent::Subagent { call_id, title, event: Box::new(event) });
            }
            out
        }
        SessionEvent::SubagentProgress { call_id, progress } => vec![UiEvent::SubagentProgress {
            call_id,
            progress: view::AgentProgress { line: progress.line, steps: progress.steps },
        }],
        SessionEvent::Compaction(result) => vec![UiEvent::Compaction { automatic: true, outcome: compact_outcome(result) }],
        SessionEvent::Check { label, result } => {
            check_notice(label, &result).map(|text| system(text, false)).into_iter().collect()
        }
        SessionEvent::Checks(result) => {
            let notice = project_check_notice(&result);
            map.last_checks = Some(result);
            notice.map(|text| system(text, false)).into_iter().collect()
        }
        SessionEvent::Tainted { source } => vec![system(tainted_text(source), false)],
        // #124: Marv's line about a radio report it sent (checked names and fixed words; printable anyway).
        SessionEvent::RadioNote { text } => vec![system(printable(&format!("✻ {text}")), false)],
        SessionEvent::Notice { text } => vec![system(printable(&format!("✻ {text}")), false)],
        // #175: what the quarantined reader saw in the image (printable already; again here, as for any model text).
        SessionEvent::ImageDescribed { text } => {
            vec![system(printable(&format!("✻ Image description (quoted to the model as data):\n{text}")), false)]
        }
        // #306: dim, under the person's message; paths they typed or the project names (printable).
        SessionEvent::Attached { items } => {
            let line = marv_session::mentions::Attachments { items, ..Default::default() }.line();
            vec![system(printable(&line), false)]
        }
        SessionEvent::CheckpointFailed { message } => {
            // Said once while the same failure lasts (`checkpoint_turn`), so it says what follows for later turns.
            vec![system(
                format!(
                    "This turn can't be undone: its checkpoint failed ({message}). Until that changes, later turns can't be undone either; this isn't repeated."
                ),
                true,
            )]
        }
        SessionEvent::NotSent { texts } => vec![UiEvent::NotSent { texts }],
        SessionEvent::TurnEnd { turn, reason } => vec![UiEvent::TurnEnd {
            turn,
            reason: match reason {
                TurnEndReason::Done(r) => view::TurnEndReason::Loop(r),
                TurnEndReason::Interrupted => view::TurnEndReason::Interrupted,
            },
        }],
    }
}

/// `custom`: a custom provider's name (#275), for [`ProviderKind::Custom`].
fn provider_id(kind: ProviderKind, custom: Option<&str>) -> ProviderId {
    match kind {
        ProviderKind::OpenRouter => ProviderId::OpenRouter,
        ProviderKind::Ollama => ProviderId::Ollama,
        ProviderKind::Zai => ProviderId::Zai,
        ProviderKind::ChatGpt => ProviderId::ChatGpt,
        ProviderKind::Kimi => ProviderId::Kimi,
        ProviderKind::DeepSeek => ProviderId::DeepSeek,
        ProviderKind::Qwen => ProviderId::Qwen,
        ProviderKind::Anthropic => ProviderId::Anthropic,
        ProviderKind::LlamaCpp => ProviderId::LlamaCpp,
        ProviderKind::Custom => ProviderId::Custom(custom.unwrap_or_default().to_string()),
    }
}

fn provider_kind(id: &ProviderId) -> ProviderKind {
    match id {
        ProviderId::OpenRouter => ProviderKind::OpenRouter,
        ProviderId::Ollama => ProviderKind::Ollama,
        ProviderId::Zai => ProviderKind::Zai,
        ProviderId::ChatGpt => ProviderKind::ChatGpt,
        ProviderId::Kimi => ProviderKind::Kimi,
        ProviderId::DeepSeek => ProviderKind::DeepSeek,
        ProviderId::Qwen => ProviderKind::Qwen,
        ProviderId::Anthropic => ProviderKind::Anthropic,
        ProviderId::LlamaCpp => ProviderKind::LlamaCpp,
        ProviderId::Custom(_) => ProviderKind::Custom,
    }
}

/// What a provider is called in "Saved to …" lines: its preset's label, a custom one's name (#275).
fn provider_label(id: &ProviderId) -> String {
    match id {
        ProviderId::Custom(name) => name.clone(),
        id => preset(provider_kind(id)).label.into(),
    }
}

fn model_info(m: marv_provider::ModelInfo) -> view::ModelInfo {
    view::ModelInfo {
        id: m.id,
        tools: m.tools,
        price_in: m.price_in,
        price_out: m.price_out,
        price_cache_read: m.price_cache_read,
        context: m.context,
        local: m.local,
        reasoning: m.reasoning.map(|r| match r {
            marv_provider::ReasoningSupport::Optional => view::ReasoningMode::Optional,
            marv_provider::ReasoningSupport::Mandatory => view::ReasoningMode::Mandatory,
        }),
        name: m.name,
    }
}

/// The providers setup offers: OpenRouter, the plans, and Ollama. The Z.ai Coding Plan and Sign in with ChatGPT (#159)
/// when their switch is on (`marv_provider::offered`: ChatGPT's on, Z.ai's off) or the config already uses them; Kimi Code,
/// DeepSeek and Qwen's Coding Plan always. #276: Anthropic (your own API key) always, next to OpenRouter.
/// #278: llama.cpp after Ollama, when a llama-server is found (or the config already uses it).
fn offered_kinds(current: Option<ProviderKind>, llama_cpp: bool) -> Vec<ProviderKind> {
    let plans = [
        (ProviderKind::Zai, marv_provider::offered::ZAI_CODING_PLAN),
        (ProviderKind::ChatGpt, marv_provider::offered::CHATGPT_SIGN_IN),
        (ProviderKind::Kimi, true),
        (ProviderKind::Qwen, true),
        (ProviderKind::DeepSeek, true),
    ];
    let mut kinds = vec![ProviderKind::OpenRouter, ProviderKind::Anthropic];
    kinds.extend(plans.into_iter().filter(|&(kind, on)| on || current == Some(kind)).map(|(kind, _)| kind));
    kinds.push(ProviderKind::Ollama);
    if llama_cpp || current == Some(ProviderKind::LlamaCpp) {
        kinds.push(ProviderKind::LlamaCpp);
    }
    kinds
}

/// #159: the ChatGPT sign-in's file: the config's (the provider reads that one).
fn auth_store(config: &Config, config_dir: &Path) -> marv_provider::chatgpt::AuthStore {
    let path = config.auth_file.clone().unwrap_or_else(|| config_dir.join(marv_provider::chatgpt::AUTH_FILE));
    marv_provider::chatgpt::AuthStore { path }
}

/// What the setup screen starts from. Keys go to the UI masked.
pub fn setup_context(start: SetupStart, file: Option<&FileConfig>, config: &Config, env: &Env) -> SetupContext {
    let llama_cpp = marv_session::local_model::find_server(file.and_then(|f| f.llama_cpp.as_ref()), env).is_ok();
    let kinds = offered_kinds(file.and_then(|f| f.provider), llama_cpp);
    let mut presets: Vec<view::ProviderPreset> = kinds
        .iter()
        .map(|&kind| {
            let p = preset(kind);
            view::ProviderPreset {
                id: provider_id(kind, None),
                label: p.label.into(),
                key_env: p.key_env.map(Into::into),
                key_url: p.key_url.map(Into::into),
                default_model: p.default_model.into(),
                sign_in: kind == ProviderKind::ChatGpt,
            }
        })
        .collect();
    // #275: the user's own endpoints, after the built-in ones. Their keys are in the config, so setup asks none.
    presets.extend(file.and_then(|f| f.providers.as_ref()).into_iter().flatten().map(|(name, entry)| view::ProviderPreset {
        id: ProviderId::Custom(name.clone()),
        label: printable(name),
        key_env: None,
        key_url: None,
        default_model: entry.models.first().cloned().unwrap_or_default(),
        sign_in: false,
    }));
    let env_keys = kinds
        .iter()
        .filter_map(|&kind| {
            let value = env.get(preset(kind).key_env?)?.trim();
            (!value.is_empty()).then(|| (provider_id(kind, None), mask_key(value)))
        })
        .collect();
    SetupContext {
        start,
        presets,
        current: file
            .and_then(|f| f.provider.map(|kind| (provider_id(kind, f.custom_provider.as_deref()), config.model.clone()))),
        saved_keys: kinds.iter().filter_map(|&kind| Some((provider_id(kind, None), mask_key(file?.key_for(kind)?)))).collect(),
        accounts: config
            .auth_file
            .clone()
            .filter(|_| kinds.contains(&ProviderKind::ChatGpt))
            .map(|path| marv_provider::chatgpt::AuthStore { path }.accounts())
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .filter_map(|(i, a)| {
                let info =
                    view::AccountInfo { id: a.client_id.clone()?, label: a.label(), signed_in: a.usable(), active: i == 0 };
                Some((ProviderId::ChatGpt, info))
            })
            .collect(),
        env_keys,
    }
}

/// Setup's answer as the file to save. A custom endpoint only applies to the provider it was saved with; `api_key:
/// None` keeps the saved key.
pub fn setup_file(file: Option<&FileConfig>, answer: &SetupAnswer) -> FileConfig {
    let kind = provider_kind(&answer.provider);
    let mut next = file.cloned().unwrap_or_default();
    if next.provider != Some(kind) {
        next.base_url = None;
    }
    next.provider = Some(kind);
    // #275: which endpoint, for a custom provider; none for a built-in one.
    next.custom_provider = match &answer.provider {
        ProviderId::Custom(name) => Some(name.clone()),
        _ => None,
    };
    next.model = Some(answer.model.clone());
    if let Some(key) = &answer.api_key {
        // #159: into the chosen provider's own field, never another's.
        next.set_key(kind, key.clone());
    }
    next
}

/// Collates the startup notices known at once into one block: a bullet per notice, titled with how many there are.
pub fn startup_notice(notes: Vec<(NoticeTone, NoticeItem)>) -> Option<Notice> {
    if notes.is_empty() {
        return None;
    }
    let n = notes.len();
    Some(Notice {
        title: format!("Startup · {n} note{}", if n == 1 { "" } else { "s" }),
        tone: notes.iter().map(|(t, _)| *t).max().unwrap_or(NoticeTone::Info),
        items: notes.into_iter().map(|(_, item)| item).collect(),
    })
}

/// What the session-start hooks did (#108), one line each: shown when a conversation starts, collapsed to that (the
/// output itself goes to the model, not the screen).
pub fn hooks_notice(runs: &[marv_session::hooks::HookRun]) -> Option<Notice> {
    if runs.is_empty() {
        return None;
    }
    let failed = runs.iter().any(|r| !r.ok());
    Some(Notice {
        title: format!("Session-start hooks · {} ran", runs.len()),
        tone: if failed { NoticeTone::Warning } else { NoticeTone::Info },
        items: runs.iter().map(|r| NoticeItem { text: printable(&r.line()), detail: None }).collect(),
    })
}

/// The startup notice's item for PATH folders the sandbox hides (Marv `hiddenPathFoldersItem`).
pub fn hidden_path_folders_item(folders: &[String]) -> NoticeItem {
    let one = folders.len() == 1;
    NoticeItem {
        text: format!(
            "{} PATH folder{} {} hidden from the sandbox: {}",
            folders.len(),
            if one { "" } else { "s" },
            if one { "is" } else { "are" },
            folders.join(", ")
        ),
        detail: Some(vec![
            if one {
                "Commands in Marv can't run tools there; tsc and node_modules scripts may fail.".into()
            } else {
                "Commands in Marv can't run tools in them; tsc and node_modules scripts may fail.".into()
            },
            "Move the tool to a folder the sandbox shows (e.g. ~/.local/bin), or open an issue.".into(),
        ]),
    }
}

fn counted(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// An untrusted project server, for the trust notice: what it runs, what it reads from your environment, and which
/// project files.
fn describe_untrusted(s: &McpServerStatus) -> String {
    let mut extras = Vec::new();
    if !s.reads.is_empty() {
        let reads: Vec<String> = s.reads.iter().map(|v| format!("${v}")).collect();
        extras.push(format!("reads {} from your environment", reads.join(", ")));
    }
    if !s.runs_project_files.is_empty() {
        extras.push(format!("runs this project's {} (and whatever those load)", s.runs_project_files.join(", ")));
    }
    let which = if extras.is_empty() { String::new() } else { format!(", which {}", extras.join(" and ")) };
    format!("{} ({}){which}", s.name, s.target)
}

/// Once the servers have started: a note for any that failed, a project's servers waiting to be trusted (the trust
/// decision is the security gate: a cloned repository's .mcp.json could run anything, so it says what's at stake), and
/// those that need a login. None when there's nothing to say.
fn mcp_notice(status: &[McpServerStatus]) -> Option<Notice> {
    let of = |state: McpState| status.iter().filter(|s| s.state == state).collect::<Vec<_>>();
    let (failed, waiting, login) = (of(McpState::Failed), of(McpState::Untrusted), of(McpState::NeedsLogin));
    let mut items = Vec::new();
    if !failed.is_empty() {
        items.push(NoticeItem {
            text: format!("{} failed to start (see /mcp)", counted(failed.len(), "MCP server", "MCP servers")),
            detail: Some(failed.iter().map(|s| format!("{}: {}", s.name, s.error.as_deref().unwrap_or_default())).collect()),
        });
    }
    if !waiting.is_empty() {
        let mut detail: Vec<String> = waiting.iter().map(|s| describe_untrusted(s)).collect();
        detail.push("They'd run with your permissions, outside the sandbox. /mcp trust starts them.".into());
        items.push(NoticeItem {
            text: format!(
                "This project's .mcp.json lists {} you haven't trusted yet",
                counted(waiting.len(), "MCP server", "MCP servers")
            ),
            detail: Some(detail),
        });
    }
    if !login.is_empty() {
        items.push(NoticeItem {
            text: format!("{} a login", counted(login.len(), "MCP server needs", "MCP servers need")),
            detail: Some(login.iter().map(|s| format!("{}: /mcp login {}", s.name, s.name)).collect()),
        });
    }
    let count = failed.len() + waiting.len() + login.len();
    (count > 0).then(|| Notice {
        title: format!("MCP · {count} note{}", if count == 1 { "" } else { "s" }),
        tone: if failed.is_empty() { NoticeTone::Warning } else { NoticeTone::Error },
        items,
    })
}

/// "github: logged in · connected · 41 tools", or why not: the end of /mcp login.
fn login_result(s: &McpServerStatus) -> (String, bool) {
    match s.state {
        McpState::Connected => {
            let n = s.tools.len();
            let tools = format!("{n} tool{}", if n == 1 { "" } else { "s" });
            (format!("{}: logged in · connected · {tools}. Marv can use them from your next message.", s.name), false)
        }
        McpState::NeedsLogin => (format!("{}: logged in, but the server still refused the token (see /mcp).", s.name), true),
        state => {
            let why = s.error.clone().unwrap_or_else(|| format!("{state:?}").to_lowercase());
            (format!("{}: logged in, but it didn't connect: {why} (see /mcp).", s.name), true)
        }
    }
}

fn logout_text(name: &str, revoked: Revoked) -> String {
    let grant = match revoked {
        Revoked::Revoked => "The authorization server revoked the grant.",
        Revoked::Unsupported => {
            "The authorization server can't revoke it from here, so the grant still exists on its side: remove it in your account's settings there (usually under applications or integrations)."
        }
        Revoked::Failed => {
            "Revoking the grant failed, so it may still exist on the authorization server's side: remove it in your account's settings there."
        }
    };
    format!("Logged out of {name}: its tokens are forgotten. {grant}")
}

/// Where a login's URL points, as `URL.host` says it: the host, and the port when it isn't the scheme's.
fn url_host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority.rsplit_once('@').map_or(authority, |(_, h)| h).to_string()
}

/// The MCP manager, as startup makes it: always (so `/mcp add` can start the first server), starting in the
/// background. The config's problems are for the startup notice.
pub fn start_mcp(root: &Path, home: &Path, config_dir: &Path, env: &Env) -> (McpHandle, Vec<String>) {
    let mut loaded =
        marv_mcp::config::load_mcp_config(root, config_dir, env, marv_mcp::config::Include { personal: true, project: true });
    // #313: installed plugins' servers, after the person's own.
    marv_session::plugins::merge_mcp(&mut loaded, marv_session::plugins::load_mcp(config_dir, root, env));
    let mcp = marv_mcp::manager::McpManager::new(
        loaded.servers,
        marv_mcp::manager::ManagerOptions {
            root: root.to_path_buf(),
            project_key: project_key(root),
            home: home.to_path_buf(),
            version: env!("CARGO_PKG_VERSION").into(),
            trust: Some(marv_mcp::trust::McpTrust::new(config_dir.join("mcp-trust.json"))),
            // OAuth logins (/mcp login), shared with marv -p and SDK sessions using the same config folder.
            logins: Some(marv_mcp::oauth_store::McpTokenStore::new(config_dir.join("mcp-tokens.json"))),
            env: env.clone(),
            connect_timeout: marv_mcp::manager::CONNECT_TIMEOUT,
            login_timeout: marv_mcp::manager::LOGIN_TIMEOUT,
        },
    );
    let starting = mcp.clone();
    tokio::spawn(async move { starting.start().await });
    (mcp, loaded.problems)
}

/// The `/mcp login` waiting for its callback: a pasted callback address goes to it.
struct PendingLogin {
    id: u64,
    server: String,
    paste: Box<dyn FnMut(&str) -> CallbackCheck + Send>,
}

/// What `/mcp add`'s lookup and approval came to.
enum AddOutcome {
    Choices(Vec<String>),
    Declined(String),
    Added(String, Value),
    Failed(String),
}

// ---------------------------------------------------------------------------------------------------------------------
// Approvals and Herdr
// ---------------------------------------------------------------------------------------------------------------------

struct Ask {
    id: u64,
    /// Herdr's message: the asking subagent and the request's label.
    message: String,
    /// The App's answer as it gave it: an approval maps it to a `marv_tools::Decision`, a question (#305) reads the
    /// answers out of it.
    answer: oneshot::Sender<view::Decision>,
}

/// What the bridge has handed out and not yet seen finish: approvals and work. Herdr's state follows it.
pub struct Activity {
    tx: UnboundedSender<UiEvent>,
    next: AtomicU64,
    asks: Mutex<Vec<Ask>>,
    /// A turn or `/compact` is running.
    busy: AtomicBool,
    /// Something other than an empty prompt has the keyboard (`SessionPort::keyboard_held`): Herdr is told
    /// working, not idle, so a pane send (a prompt, not a command) can't type into it.
    held: AtomicBool,
    herdr: Option<HerdrReporter>,
    /// The mesh radio (#124): its presence's state follows Herdr's (blocked is `waiting`).
    radio: Mutex<Option<Arc<Radio>>>,
    /// #312: the user's status line command, poked on every event (it runs only when its JSON changed).
    status_line: Mutex<Option<marv_session::statusline::StatusLineRunner>>,
}

impl Activity {
    fn new(tx: UnboundedSender<UiEvent>, herdr: Option<HerdrReporter>) -> Arc<Self> {
        Arc::new(Self {
            tx,
            next: AtomicU64::new(1),
            asks: Mutex::default(),
            busy: AtomicBool::new(false),
            held: AtomicBool::new(false),
            herdr,
            radio: Mutex::default(),
            status_line: Mutex::default(),
        })
    }

    fn emit(&self, event: UiEvent) {
        let _ = self.tx.send(event);
        if let Some(runner) = self.status_line.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            runner.poke();
        }
    }

    /// Herdr's state: blocked at an approval, working while busy or while the keyboard is held (the palette, setup,
    /// a half-typed slash command…), idle otherwise.
    pub fn herdr_state(&self) -> (HerdrState, Option<String>) {
        match self.session_state() {
            (HerdrState::Idle, _) if self.held.load(Ordering::SeqCst) => (HerdrState::Working, None),
            state => state,
        }
    }

    /// The session's own state, whatever has the keyboard: what the radio shows.
    fn session_state(&self) -> (HerdrState, Option<String>) {
        let asks = self.asks.lock().unwrap_or_else(|e| e.into_inner());
        match asks.first() {
            Some(head) => (HerdrState::Blocked, Some(head.message.clone())),
            None if self.busy.load(Ordering::SeqCst) => (HerdrState::Working, None),
            None => (HerdrState::Idle, None),
        }
    }

    fn report(&self) {
        if let Some(herdr) = &self.herdr {
            let (state, message) = self.herdr_state();
            herdr.state(state, message.as_deref());
        }
        if let Some(radio) = self.radio.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            radio.set_state(match self.session_state().0 {
                HerdrState::Idle => PresenceState::Idle,
                HerdrState::Working => PresenceState::Working,
                HerdrState::Blocked => PresenceState::Waiting,
            });
        }
    }

    fn set_held(&self, held: bool) {
        if self.held.swap(held, Ordering::SeqCst) != held {
            self.report();
        }
    }

    fn set_busy(&self, busy: bool) {
        self.busy.store(busy, Ordering::SeqCst);
        self.report();
    }

    fn answer(&self, id: u64, decision: view::Decision) {
        let ask = {
            let mut asks = self.asks.lock().unwrap_or_else(|e| e.into_inner());
            asks.iter().position(|a| a.id == id).map(|i| asks.remove(i))
        };
        if let Some(ask) = ask {
            let _ = ask.answer.send(decision);
        }
        self.report();
    }

    /// The ask `id` is over. Still unanswered (its wait was dropped: a stopped turn, or #201 a door whose caller hung
    /// up), the App takes it off the screen too.
    fn forget(&self, id: u64) {
        let unanswered = {
            let mut asks = self.asks.lock().unwrap_or_else(|e| e.into_inner());
            let before = asks.len();
            asks.retain(|a| a.id != id);
            asks.len() != before
        };
        if unanswered {
            self.emit(UiEvent::ApprovalWithdrawn(ApprovalId(id)));
        }
        self.report();
    }

    /// An approval is waiting for the person (a turn's, or a wire asked for from another process while idle).
    fn waiting(&self) -> bool {
        !self.asks.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }
}

/// Removes an ask the session stopped waiting for (the turn ended), so Herdr stops showing it.
struct Forget<'a>(&'a Activity, u64);
impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.0.forget(self.1);
    }
}

/// The session's approver: every request goes to the App's queue as a `UiEvent::Approval`.
pub struct TuiApprover(pub Arc<Activity>);

#[async_trait]
impl marv_tools::Approver for TuiApprover {
    async fn approve(&self, request: marv_tools::ApprovalRequest) -> marv_tools::Decision {
        let activity = &self.0;
        let id = activity.next.fetch_add(1, Ordering::SeqCst);
        let (send, receive) = oneshot::channel();
        let message = [request.agent.as_deref(), Some(request.label.as_str())]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(": ");
        activity.asks.lock().unwrap_or_else(|e| e.into_inner()).push(Ask { id, message, answer: send });
        let _forget = Forget(activity, id);
        activity.report();
        activity.emit(UiEvent::Approval { id: ApprovalId(id), request: approval_request(&request) });
        // The App gone (its queue dropped) answers no, like a stopped run.
        decision(receive.await.unwrap_or(view::Decision::No))
    }
}

/// What `/mode` (and shift+tab) says it did (#303).
fn mode_notice(mode: marv_session::session::SessionMode, busy: bool) -> String {
    let when = if busy { " from the next message" } else { "" };
    match mode {
        marv_session::session::SessionMode::Plan => format!(
            "Plan mode{when}: Marv reads and searches but changes nothing, then shows you a plan to approve. (Switching modes changes the tools Marv sends, so the next request isn't cached.)"
        ),
        marv_session::session::SessionMode::Default => format!("Default mode{when}: every tool is back."),
    }
}

/// The session's asker (#305): the model's questions go to the App's approval queue (as a request with `questions`,
/// shown as a picker) and wait for the person's answers. `exit_plan`'s plan goes into the transcript first, whole.
pub struct TuiAsker(pub Arc<Activity>);

#[async_trait]
impl marv_tools::Asker for TuiAsker {
    async fn ask(&self, request: marv_tools::AskRequest) -> marv_tools::AskAnswer {
        let activity = &self.0;
        if let Some(plan) = &request.plan {
            activity.emit(UiEvent::Message(view::Message { markdown: true, ..message(Role::Assistant, plan.clone()) }));
        }
        let id = activity.next.fetch_add(1, Ordering::SeqCst);
        let (send, receive) = oneshot::channel();
        let header = request.questions.first().map(|q| q.header.clone()).unwrap_or_default();
        let message = if request.plan.is_some() { "a plan to approve".to_string() } else { format!("a question: {header}") };
        activity.asks.lock().unwrap_or_else(|e| e.into_inner()).push(Ask { id, message, answer: send });
        let _forget = Forget(activity, id);
        activity.report();
        activity.emit(UiEvent::Approval { id: ApprovalId(id), request: question_request(&request) });
        match receive.await {
            Ok(view::Decision::Answered(answers)) => marv_tools::AskAnswer::Answered(answers),
            // Esc, a stopped turn, or the App gone.
            _ => marv_tools::AskAnswer::Dismissed,
        }
    }

    /// #328: the masked input, in the approval queue like a question. The value goes straight back to the session's
    /// store: it's never put in the transcript, a notice or the log.
    async fn secret(&self, request: marv_tools::SecretAsk) -> marv_tools::SecretAnswer {
        let activity = &self.0;
        let id = activity.next.fetch_add(1, Ordering::SeqCst);
        let (send, receive) = oneshot::channel();
        let message = format!("a secret: {}", request.name);
        activity.asks.lock().unwrap_or_else(|e| e.into_inner()).push(Ask { id, message, answer: send });
        let _forget = Forget(activity, id);
        activity.report();
        activity.emit(UiEvent::Approval { id: ApprovalId(id), request: secret_request(&request) });
        match receive.await {
            Ok(view::Decision::Secret(view::SecretGiven::Value(value))) => {
                marv_tools::SecretAnswer::Value(marv_tools::SecretValue(value.0))
            }
            Ok(view::Decision::Secret(view::SecretGiven::Command(command))) => marv_tools::SecretAnswer::Command(command),
            // Esc, a stopped turn, or the App gone.
            _ => marv_tools::SecretAnswer::Dismissed,
        }
    }
}

/// The view's request for a secret (#328): no scope (nothing is remembered), the masked input in place of the choices.
fn secret_request(request: &marv_tools::SecretAsk) -> view::ApprovalRequest {
    view::ApprovalRequest {
        tool: marv_tools::secret_request::SECRET_REQUEST.into(),
        label: request.name.clone(),
        preview: view::Preview::default(),
        scope: view::Scope { key: marv_tools::secret_request::SECRET_REQUEST.into(), description: "this secret".into() },
        agent: None,
        network: false,
        once: true,
        must_ask: true,
        door: None,
        reason: false,
        questions: None,
        secret: Some(view::SecretPrompt { name: request.name.clone(), purpose: request.purpose.clone() }),
    }
}

/// The view's request for questions (#305): no scope (nothing is remembered), the picker in place of the choices.
fn question_request(request: &marv_tools::AskRequest) -> view::ApprovalRequest {
    let questions = request
        .questions
        .iter()
        .map(|q| view::Question {
            question: q.question.clone(),
            header: q.header.clone(),
            options: q
                .options
                .iter()
                .map(|o| view::QuestionOption {
                    label: o.label.clone(),
                    description: o.description.clone(),
                    recommended: o.recommended,
                })
                .collect(),
            multi_select: q.multi_select,
        })
        .collect();
    let tool = if request.plan.is_some() { "exit_plan" } else { "ask_user" };
    view::ApprovalRequest {
        tool: tool.into(),
        label: request.questions.first().map(|q| q.header.clone()).unwrap_or_default(),
        preview: view::Preview::default(),
        scope: view::Scope { key: tool.into(), description: "this question".into() },
        agent: None,
        network: false,
        once: true,
        must_ask: true,
        door: None,
        reason: false,
        questions: Some(view::QuestionSet { questions, plan: request.plan.clone() }),
        secret: None,
    }
}

fn decision(d: view::Decision) -> marv_tools::Decision {
    match d {
        // An approval is never answered with answers: the App sends those only for a question (#305).
        view::Decision::Answered(_) | view::Decision::Secret(_) => marv_tools::Decision::No,
        view::Decision::Yes => marv_tools::Decision::Yes,
        view::Decision::Always => marv_tools::Decision::Always,
        view::Decision::No => marv_tools::Decision::No,
        view::Decision::Declined(reason) => marv_tools::Decision::Declined(reason),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The bridge
// ---------------------------------------------------------------------------------------------------------------------

/// Everything startup found, for [`Bridge::start`].
pub struct Startup {
    pub root: PathBuf,
    pub home: PathBuf,
    pub config_dir: PathBuf,
    pub store: ConfigStore,
    pub file: Option<FileConfig>,
    /// The real environment (never a project's .env).
    pub env: Env,
    pub version: String,
    pub instructions: Option<Instructions>,
    /// Instruction files found but not read, and why (#62: a symlink out of the project, not a regular file).
    pub instruction_problems: Vec<String>,
    pub skills: Vec<LoadedSkill>,
    pub skill_problems: Vec<String>,
    pub agents: Vec<marv_session::agents::AgentType>,
    pub agent_problems: Vec<String>,
    /// The output styles `/style` picks from (#310): the built-in ones, the person's and a trusted project's.
    pub styles: Vec<marv_session::styles::OutputStyle>,
    pub style_problems: Vec<String>,
    /// The project's instruction files, skills and agent types as startup found them, and whether the person trusted
    /// them (`marv_session::project_trust`): `instructions`, `skills` and `agents` were loaded to match.
    pub project_files: ProjectFiles,
    pub project_trust: TrustStatus,
    /// Which subfolder instruction files count as the person's.
    pub nested_trust: Arc<marv_session::project_trust::NestedTrust>,
    pub memory: Option<(MemoryPaths, Memories)>,
    pub mcp: Option<McpHandle>,
    pub mcp_problems: Vec<String>,
    /// Shortened for display.
    pub hidden_path_folders: Vec<String>,
    pub sandbox_available: bool,
    /// Pre-approved scopes (#98): the config's "approve" and the run's --approve, seeded as "always".
    pub pre_approved: Vec<String>,
    /// Extra writable sandbox folders (#98), resolved (canonical, refused ones left out).
    pub writable: Vec<PathBuf>,
    /// The folders added to the session (#307): the project's saved ones and this run's `--add-dir`, checked.
    pub added: Vec<PathBuf>,
    /// Saved or `--add-dir` folders that were refused, for the startup notice.
    pub added_problems: Vec<String>,
    /// Problems with those two (an unknown scope name, a refused writable folder), for the startup notice.
    pub approval_problems: Vec<String>,
    /// gh is there and logged in (checked once at startup): the session offers the github tool (#47).
    pub github: bool,
    pub sessions: Option<Arc<SessionStore>>,
    pub trajectories: Option<Arc<TrajectoryStore>>,
    pub herdr: Option<HerdrReporter>,
    /// The process's switchboard (`mesh_cmd::start`), if it has one.
    pub mesh: Option<marv_session::mesh::MeshHandle>,
    /// How a provider is made from the config (`create_provider`; tests: a scripted one).
    pub make_provider: MakeProvider,
    pub load_models: LoadModels,
    /// `marv -m <model>`: the model for this run, never saved (the config's stays the default).
    pub model: Option<String>,
    /// `/mcp add`'s lookup and `/mcp search` (live: [`marv_session::mcp_install::LiveDeps`]).
    pub mcp_deps: McpDeps,
    /// `/mcp login`: opens the authorization URL where a browser can open (tests: their own, so none ever opens).
    pub open_url: Authorize,
}

/// The TUI's `SessionPort` over a [`MarvSession`].
pub struct Bridge {
    session: MarvSession,
    /// Notifications (#324), when the user's config names a sink: told the terminal's focus and the person's keys.
    notifier: Option<Arc<marv_session::notify::Notifier>>,
    activity: Arc<Activity>,
    root: PathBuf,
    home: PathBuf,
    store: ConfigStore,
    file: Mutex<Option<FileConfig>>,
    env: Env,
    version: String,
    /// The instruction files in the prompt (#62), for the welcome banner and the startup notice.
    instruction_sources: Vec<InstructionSource>,
    instruction_problems: Vec<String>,
    skills: Vec<LoadedSkill>,
    skill_problems: Vec<String>,
    agents: Vec<marv_session::agents::AgentType>,
    agent_problems: Vec<String>,
    /// Style files that couldn't be loaded, and a `"style"` in the config that isn't there (#310).
    style_problems: Vec<String>,
    /// What `/trust` trusts: the files as startup showed them (a file changed since asks again at the next start).
    project_files: ProjectFiles,
    project_trust: TrustStatus,
    memory: Option<MemoryPaths>,
    mcp: Option<McpHandle>,
    mcp_problems: Vec<String>,
    hidden_path_folders: Vec<String>,
    sandbox_available: bool,
    pre_approved: Vec<String>,
    writable: Vec<PathBuf>,
    approval_problems: Vec<String>,
    added_problems: Vec<String>,
    sessions: Option<Arc<SessionStore>>,
    trajectories_dir: Option<PathBuf>,
    last_checks: Mutex<Option<ProjectCheckResult>>,
    make_provider: MakeProvider,
    load_models: LoadModels,
    /// The model for this session only (`-m`, `/model <id>`), over the config's; `None`: the config's.
    model: Mutex<Option<String>>,
    /// ~/.marv (or MARV_CONFIG_DIR): where config.json is, mcp.json is too.
    config_dir: PathBuf,
    mcp_deps: McpDeps,
    open_url: Authorize,
    /// Busy work outside a turn (/mcp add's lookup, /mcp search): Esc stops it.
    busy_work: Mutex<Option<CancellationToken>>,
    pending_login: Mutex<Option<PendingLogin>>,
    /// #159: the ChatGPT sign-in setup is waiting for, until it ends or setup closes.
    sign_in: Mutex<Option<CancellationToken>>,
    next_login: AtomicU64,
    /// Servers already said to need a login (at startup or since), so a mid-session expiry is told once.
    told_needs_login: Mutex<std::collections::HashSet<String>>,
    /// This Marv's name on the machine's mesh, once its door is open (for `/mesh`).
    mesh_name: Mutex<Option<String>>,
    /// Wake-ups per wire this minute (#78, `mesh.wake`).
    wake_limit: Mutex<marv_session::mesh::WakeLimit>,
    /// Radio wakes per sender and overall (#124); paused ones wake again once the person types.
    radio_wake_limit: Mutex<marv_session::radio::RadioWakeLimit>,
    /// Stops [`Bridge::watch_mesh`] when the App leaves ([`Bridge::close_mesh`]) or the bridge goes.
    mesh_watch: CancellationToken,
    /// The mesh radio (#124), once the door is open ([`Bridge::set_radio`]).
    radio: Mutex<Option<Arc<Radio>>>,
    /// Who may start a turn (#78): user submissions and wake-ups go through this one lock, so a wake can't start
    /// once a submission is on its way, and a submission that meets a running turn waits for it instead of failing.
    gate: Mutex<Gate>,
    /// A project's `.marv/config.json` named `hooks` (#108): the startup note saying they were not run.
    hooks_refused: Option<String>,
    /// The next-step suggestion being asked for after a turn: a new turn, a command or Esc stops it.
    suggesting: Mutex<Option<CancellationToken>>,
    /// #306: the project's paths for the prompt's `@` list, listed once and again when they're old.
    mention_paths: Arc<Mutex<MentionPaths>>,
}

/// [`Bridge::mention_paths`]: the last list, the added folders it covers (#307), when it was made, and whether a
/// listing runs.
#[derive(Default)]
struct MentionPaths {
    list: Option<Arc<Vec<String>>>,
    added: Vec<PathBuf>,
    at: Option<std::time::Instant>,
    listing: bool,
}

/// How often the TUI looks for its session's due wake-ups (#327).
const WAKEUP_EVERY: std::time::Duration = std::time::Duration::from_secs(20);

/// The `@` list's paths are listed again when they're older than this (files come and go during a session).
const MENTION_PATHS_FRESH: std::time::Duration = std::time::Duration::from_secs(30);

/// [`Bridge::gate`]'s state.
#[derive(Default)]
struct Gate {
    /// A turn started through the gate is running (until its events are forwarded, and the next queued one starts).
    turn: bool,
    /// That turn is a wake-up: the App may not have seen it start yet.
    woken: bool,
    /// Input waiting for the running turn (#184), run in order next: the person's queued messages (Enter while a turn
    /// runs, and "send now" text the turn ended before reading), and input the App sent without having seen the turn
    /// start (a wake-up whose start hadn't reached it) or after seeing it end. One queue for all of it, so a mesh-woken
    /// turn and the person's turn never race.
    queued: std::collections::VecDeque<Queued>,
    /// The last turn was stopped (or failed) with messages queued: they wait for the person, never start on their
    /// own. Enter on an empty prompt sends the next; anything the person sends or queues releases the hold. Input the
    /// App already showed is never held.
    held: bool,
    /// The App has left: no wake-ups, no queued input.
    closing: bool,
}

/// One input waiting in [`Gate::queued`].
struct Queued {
    text: String,
    for_model: Option<String>,
    /// #175: the images attached to it (only a message the person sent while idle; a queued line has none).
    images: Vec<marv_core::ImagePart>,
    /// Already in the App's transcript (it sent it as if idle): starts whatever happens, never listed nor edited.
    /// Otherwise the person queued it: listed above the prompt ([`UiEvent::Queued`]), and its line is shown when it
    /// starts.
    shown: bool,
}

/// How a gate's turn ended, for [`Bridge::finished`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    /// The reply finished: the queue goes on, and once idle the next message may be suggested.
    Done,
    /// Nothing ran (a wake with nothing to do): the queue goes on.
    Quiet,
    /// The person stopped it: the queue waits for them.
    Stopped,
    /// An error, the step limit, a refused send: the queue waits too.
    Failed,
}

impl Gate {
    /// What the App lists above the prompt: the person's queued messages, oldest first.
    fn listed(&self) -> Vec<String> {
        self.queued.iter().filter(|q| !q.shown).map(|q| q.text.clone()).collect()
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.mesh_watch.cancel();
    }
}

/// `config` with the session's model (`-m`, `/model <id>`) in place of the saved one, when there is one.
fn with_model(mut config: Config, model: Option<&str>) -> Config {
    if let Some(model) = model {
        config.model = model.to_string();
    }
    config
}

fn factory(config: &Config, make: &MakeProvider, load: &LoadModels) -> ProviderChoice {
    ProviderChoice::Factory(Arc::new(ConfigFactory { config: config.provider_config(), make: make.clone(), load: load.clone() }))
}

impl Bridge {
    /// #175: reads an image for the prompt (the clipboard's, or a file's) and hands it to the App as a chip.
    fn attach_image(self: &Arc<Self>, source: view::ImageSource) {
        let bridge = self.clone();
        // Reading the clipboard runs a program and decoding takes a moment: off the UI thread.
        tokio::task::spawn_blocking(move || {
            let read = match source {
                view::ImageSource::Clipboard => {
                    marv_tui::clipboard::read_image().and_then(|bytes| marv_session::images::prepare(&bytes, "clipboard"))
                }
                view::ImageSource::Path(path) => marv_session::images::read_file(&resolve_typed_path(&path, &bridge.root)),
            };
            match read {
                Ok(image) => bridge.emit(UiEvent::ImageAttached(image)),
                Err(e) => bridge.emit(system(e, true)),
            }
        });
    }

    /// Makes the session from what startup found; events go to `tx`.
    pub fn start(s: Startup, tx: UnboundedSender<UiEvent>) -> anyhow::Result<Arc<Self>> {
        let activity = Activity::new(tx.clone(), s.herdr);
        let config = with_model(resolve_config(s.file.as_ref(), &s.env), s.model.as_deref());
        let mut init = SessionInit::new(s.root.clone(), factory(&config, &s.make_provider, &s.load_models));
        init.cwd = Some(shorten_home(&s.root, &s.home));
        init.version = s.version.clone();
        init.instructions = s.instructions.as_ref().map(|i| i.text.clone());
        init.nested_instructions = true;
        init.nested_trust = s.nested_trust.clone();
        init.skills = s.skills.clone();
        init.agents = s.agents.clone();
        init.styles = s.styles.clone();
        init.style = config.style.clone();
        init.image_model = config.image_model.clone();
        init.images = config.images;
        init.memory = s.memory.clone();
        init.mcp = s.mcp.clone();
        // Marv's own keys, redacted from every tool result (docs/SECURITY.md; the MCP servers' tokens are added per turn).
        init.secrets = marv_session::config::configured_secrets(s.file.as_ref(), &s.env, Some(&config));
        // The person's secrets (#328): the user config's "secrets", Marv's MARV_SECRET_* variables, and what they give.
        init.user_secrets = marv_session::config::user_secrets(s.file.as_ref(), &s.env);
        // Where web_search goes (#302); its keys are among the secrets above.
        init.web_search = Arc::new(config.web_search.clone());
        init.databases = marv_session::config::databases(s.file.as_ref());
        // The CLI started them, so the CLI closes them (on the way out).
        init.owns_mcp = false;
        init.approve = Some(Arc::new(TuiApprover(activity.clone())));
        init.ask = Some(Arc::new(TuiAsker(activity.clone())));
        init.mesh = s.mesh.clone();
        // #124: the TUI's session can be on the radio; the first conversation offers radio_tx if the user's own
        // config has the radio on (the radio itself joins once the door is open: `set_radio`).
        init.radio = Some(config.mesh_radio);
        init.max_steps = Some(config.max_steps);
        (init.sandbox, init.yolo, init.diagnostics, init.checks, init.mcp_tools) =
            (config.sandbox, config.yolo, config.diagnostics, config.checks, config.mcp_tools);
        init.approve_sandboxed = config.approve_sandboxed;
        init.formatter = config.formatter;
        init.compact_tokens = config.compact_tokens;
        (init.compaction, init.compact_tail_tokens) = (config.compaction, config.compact_tail_tokens);
        // #289: a person is waiting for the answer: on unless the config says otherwise.
        init.answer_checkpoint = config.answer_checkpoint.unwrap_or(marv_agent::agent::DEFAULT_ANSWER_CHECKPOINT);
        // #98: the config's "approve" and this run's --approve seed the session's "always" scopes; the writable
        // folders are resolved and checked already (refused ones are in approval_problems, not here).
        init.pre_approved = s.pre_approved.clone();
        init.writable = s.writable.clone();
        // #307: the added folders, saved for this project as they change (/add-dir, /remove-dir).
        init.added = s.added.clone();
        init.added_store = Some(marv_session::added_dirs::AddedDirs::new(&s.config_dir, &s.root));
        // The person at this terminal approves each command on the host (#52); gh where it's logged in (#47).
        init.host_commands = true;
        init.github = s.github;
        // In a Herdr pane, the herdr tool (#74): reads, light actions, and commands and workers asked every time.
        let outside: Vec<PathBuf> =
            std::iter::once(s.root.clone()).chain(s.writable.iter().cloned()).chain(s.added.iter().cloned()).collect();
        init.herdr = marv_session::herdr_door::setup_from_env(&s.env, config.herdr_peers, &outside);
        // Spawned by a Marv whose conversation held untrusted text (MARV_TAINTED=1, #74): start tainted.
        init.tainted_at_start = marv_session::config::tainted_at_start(&s.env);
        init.no_yolo = marv_session::sdk::no_yolo_reason(&s.root, &s.home);
        if init.no_yolo.is_some() {
            init.yolo = false;
        }
        init.sessions = s.sessions.clone();
        init.trajectories = s.trajectories.clone();
        init.log_trajectories = config.trajectories;
        init.worktrees_dir = Some(s.config_dir.join("worktrees").join(project_key(&s.root)));
        init.tool_output_dir = Some(s.config_dir.join(marv_tools::output::TOOL_OUTPUT_DIR));
        init.model_cache = Some(marv_session::model_cache::ModelCache::new(&s.config_dir));
        init.file_locks_dir = Some(s.config_dir.join(marv_tools::file_lock::LOCK_FOLDER));
        init.checkpoints = config.checkpoints;
        init.checkpoints_dir = Some(s.config_dir.join("checkpoints").join(project_key(&s.root)));
        // Session-start hooks (#108): from the user's own config file only. A project's naming some is only told.
        let hooks_refused;
        (init.hooks, hooks_refused) = marv_session::hooks::session_start_hooks(&s.root, &s.store.path, s.file.as_ref());
        // Lifecycle hooks (#304): the same file, the same rule.
        init.event_hooks = Arc::new(marv_session::hooks::event_hooks(&s.store.path, s.file.as_ref()));
        let on_warning = tx.clone();
        // The model's info arrived (its context window): the status bar is asked again via `status_info`, below.
        // Through `emit`, so a status line command (#312) hears of it too (a process started or ended).
        let changed = Arc::new(Mutex::new(None::<std::sync::Weak<Bridge>>));
        let changed_in = changed.clone();
        init.on_change = Some(Arc::new(move || {
            if let Some(bridge) = changed_in.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|w| w.upgrade()) {
                bridge.emit(UiEvent::StatusInfo(bridge.status_info()));
            }
        }));
        init.on_warning = Some(Arc::new(move |text: String| {
            let _ = on_warning.send(system(text, true));
        }));
        // #319: a background subagent finished between turns (its label is the model's words).
        let on_notice = tx.clone();
        init.on_notice = Some(Arc::new(move |text: String| {
            let _ = on_notice.send(system(format!("✻ {}", printable(&text)), false));
        }));
        // #324: notifications, from the user's own config only. The bell is the App's to write (it owns the terminal):
        // OSC 777 where the terminal is known to take it (VTE's, foot), OSC 9 elsewhere.
        let notifier = config.notify.clone().map(|settings| {
            let notifier = marv_session::notify::Notifier::new(settings, true);
            let osc777 = s.env.contains_key("VTE_VERSION") || s.env.get("TERM").is_some_and(|t| t.starts_with("foot"));
            let bell = tx.clone();
            notifier.set_bell(Arc::new(move |note: &marv_session::notify::Note| {
                let _ = bell.send(UiEvent::Bell { title: note.title.clone(), body: note.body.clone(), osc777 });
            }));
            notifier
        });
        init.notify = notifier.clone();
        // #327: wake_me's wake-ups, kept in Marv's folder; this TUI fires its own session's while it runs
        // (`watch_wakeups`), and Marv's OS timer, if installed, the rest.
        init.wakeups = Some(marv_session::schedule::ScheduleStore::new(&s.config_dir));
        init.wakeups_held = true;
        init.wakeups_timer = crate::schedule_cmd::timer_installed(&s.home, &s.env);
        // #312: like the hooks, only the user's own config names a status line (a project's is refused with them).
        let status_line = marv_session::statusline::status_line_command(s.file.as_ref());
        let session = MarvSession::new(init)?;
        let mut style_problems = s.style_problems;
        if let Some(name) = &config.style
            && session.style() != marv_session::styles::style_key(name)
        {
            style_problems.push(format!(
                "\"style\": \"{}\" in your config isn't an output style here, so Marv starts with default (/style lists them).",
                printable(name)
            ));
        }
        let trajectories_dir = s.trajectories.as_ref().map(|t| t.dir.join(project_key(&s.root)));
        let bridge = Arc::new(Self {
            session,
            notifier,
            activity,
            root: s.root,
            home: s.home,
            store: s.store,
            file: Mutex::new(s.file),
            env: s.env,
            version: s.version,
            instruction_sources: s.instructions.map(|i| i.sources).unwrap_or_default(),
            instruction_problems: s.instruction_problems,
            skills: s.skills,
            skill_problems: s.skill_problems,
            agents: s.agents,
            agent_problems: s.agent_problems,
            style_problems,
            project_files: s.project_files,
            project_trust: s.project_trust,
            memory: s.memory.map(|(paths, _)| paths),
            mcp: s.mcp,
            mcp_problems: s.mcp_problems,
            hidden_path_folders: s.hidden_path_folders,
            sandbox_available: s.sandbox_available,
            pre_approved: s.pre_approved,
            writable: s.writable,
            approval_problems: s.approval_problems,
            added_problems: s.added_problems,
            sessions: s.sessions,
            trajectories_dir,
            last_checks: Mutex::default(),
            make_provider: s.make_provider,
            load_models: s.load_models,
            model: Mutex::new(s.model.clone()),
            config_dir: s.config_dir,
            mcp_deps: s.mcp_deps,
            open_url: s.open_url,
            busy_work: Mutex::default(),
            pending_login: Mutex::default(),
            sign_in: Mutex::default(),
            next_login: AtomicU64::new(0),
            told_needs_login: Mutex::default(),
            mesh_name: Mutex::default(),
            wake_limit: Mutex::default(),
            radio_wake_limit: Mutex::default(),
            mesh_watch: CancellationToken::new(),
            radio: Mutex::default(),
            gate: Mutex::default(),
            hooks_refused,
            suggesting: Mutex::default(),
            mention_paths: Arc::default(),
        });
        *changed.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(&bridge));
        if let Some(line) = status_line {
            bridge.start_status_line(line, tx);
        }
        Ok(bridge)
    }

    /// #312: runs the user's status line command in the background; what it prints replaces the bar's right side, and
    /// a failure puts the built-in bar back, told once in the transcript.
    fn start_status_line(self: &Arc<Self>, line: marv_session::statusline::StatusLine, tx: UnboundedSender<UiEvent>) {
        use marv_session::statusline::{StatusLineRunner, StatusUpdate};
        let me = Arc::downgrade(self);
        let payload = move || me.upgrade().map(|b| b.status_payload()).unwrap_or_default();
        // Straight to the App, not through `emit`: its own output isn't a change to run again for.
        let on_update = move |update: StatusUpdate| {
            let _ = match update {
                StatusUpdate::Show(text) => tx.send(UiEvent::StatusLine(Some(text))),
                StatusUpdate::Fallback { error } => {
                    if let Some(error) = error {
                        let _ = tx.send(system(printable(&error), true));
                    }
                    tx.send(UiEvent::StatusLine(None))
                }
            };
        };
        let runner = StatusLineRunner::start(line, self.root.clone(), payload, on_update);
        *self.activity.status_line.lock().unwrap_or_else(|e| e.into_inner()) = runner;
    }

    /// What the status line command gets on stdin (#312).
    fn status_payload(&self) -> marv_session::statusline::StatusPayload {
        let (provider, model) = self.session.provider_and_model();
        let usage = self.session.usage();
        let info = self.status_info();
        marv_session::statusline::StatusPayload {
            marv_version: self.version.clone(),
            session_id: self.session.id(),
            cwd: self.root.to_string_lossy().into_owned(),
            provider,
            model,
            cost: if usage.totals.local == Some(true) { None } else { usage.totals.cost },
            context: marv_session::statusline::StatusContext::new(
                usage.last.map(|u| u.prompt_tokens + u.completion_tokens),
                info.context_length,
            ),
            yolo: info.yolo,
            mode: self.session.mode().as_str().to_string(),
            style: self.session.style(),
            busy: self.activity.busy.load(Ordering::SeqCst),
            processes: info.processes,
        }
    }

    pub fn session(&self) -> &MarvSession {
        &self.session
    }

    fn emit(&self, event: UiEvent) {
        self.activity.emit(event);
    }

    fn file(&self) -> Option<FileConfig> {
        self.file.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn config(&self) -> Config {
        with_model(resolve_config(self.file().as_ref(), &self.env), self.session_model().as_deref())
    }

    fn session_model(&self) -> Option<String> {
        self.model.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn cwd(&self) -> String {
        shorten_home(&self.root, &self.home)
    }

    pub fn status_info(&self) -> StatusInfo {
        let config = self.config();
        StatusInfo {
            model: self.session.provider_name(),
            cwd: self.cwd(),
            yolo: config.yolo && self.session_yolo_allowed(),
            context_length: self.session.context_length(),
            // The process manager calls the session's on_change when one starts or ends: the bar is asked again.
            processes: self.session.processes().iter().filter(|p| p.state == marv_tools::ProcessState::Running).count(),
            // #310: only a style other than default is worth the room.
            style: Some(self.session.style()).filter(|s| s != marv_session::styles::DEFAULT_STYLE),
            plan: self.session.mode() == marv_session::session::SessionMode::Plan,
            // #319: one line per background subagent still running (the registry calls on_change as they go).
            agents: self
                .session
                .subagents()
                .into_iter()
                .filter(|a| a.running && a.background)
                .map(|a| {
                    let line = if a.line.is_empty() { "starting…".to_string() } else { a.line };
                    format!("{} · {} · {line}", a.id, a.label)
                })
                .collect(),
        }
    }

    /// `/peers` (#74): the Herdr panes this session opened, one read, or one stopped. Names, tasks and pane text come
    /// from the model or another program: all of it goes through `printable()`.
    async fn peers(&self, read: Option<String>, stop: Option<String>) {
        if let Some(name) = stop {
            return self.emit(match self.session.stop_peer(&name).await {
                Ok((peer, stopped)) => system(
                    printable(&format!(
                        "{} {}.{}",
                        peer.name,
                        match stopped {
                            marv_mesh::herdr::Stopped::Closed => format!("stopped, and pane {} closed", peer.pane),
                            marv_mesh::herdr::Stopped::Gone => format!("forgotten: pane {} was already gone", peer.pane),
                        },
                        peer.branch
                            .map(|b| format!(" Its worktree (branch {b}) stays: remove it once it's merged."))
                            .unwrap_or_default()
                    )),
                    false,
                ),
                Err(e) => system(printable(&e), true),
            });
        }
        if let Some(name) = read {
            return self.emit(match self.session.read_peer(&name, 40).await {
                Ok(text) => system(printable(&format!("{name}'s last lines:\n{text}")), false),
                Err(e) => system(printable(&e), true),
            });
        }
        let (peers, states): (Vec<_>, Vec<_>) = self.session.peer_states().await.into_iter().unzip();
        self.emit(system(marv_session::herdr_door::peers_text(&peers, &states), false));
    }

    fn session_yolo_allowed(&self) -> bool {
        marv_session::sdk::no_yolo_reason(&self.root, &self.home).is_none()
    }

    pub fn welcome(&self) -> WelcomeInfo {
        let memories = self.session.memory().map_or(0, |m| m.personal.len() + m.project.len());
        WelcomeInfo {
            version: self.version.clone(),
            cwd: self.cwd(),
            instructions: self.instruction_sources.iter().filter(|s| !s.left_out()).map(|s| s.shown.clone()).collect(),
            skills: self.skills.len(),
            memories,
            mcp_servers: self.mcp.as_ref().map_or(0, |m| m.status().len()),
        }
    }

    /// The App's options: the welcome banner, the status bar, the splash.
    pub fn app_options(&self, splash_ms: u64) -> AppOptions {
        AppOptions { welcome: self.welcome(), status: self.status_info(), splash_ms, render: Default::default() }
    }

    /// Startup problems known at once (skills, PATH, AGENTS.md cut, MCP config, agents) as ONE notice, and setup on
    /// first run.
    pub fn announce(&self, cut: Option<&marv_session::prompt::InstructionsCut>) {
        let mut notes = Vec::new();
        if !self.skill_problems.is_empty() {
            let n = self.skill_problems.len();
            notes.push((
                NoticeTone::Error,
                NoticeItem {
                    text: format!("{} couldn't be loaded (see /skills)", counted(n, "skill", "skills")),
                    detail: Some(self.skill_problems.clone()),
                },
            ));
        }
        if !self.hidden_path_folders.is_empty() {
            notes.push((NoticeTone::Warning, hidden_path_folders_item(&self.hidden_path_folders)));
        }
        // #98: what's pre-approved and which extra folders are writable — so the user sees what Marv won't ask
        // about (and what a problem with those settings means).
        if !self.approval_problems.is_empty() {
            notes.push((
                NoticeTone::Warning,
                NoticeItem {
                    text: "A problem with your pre-approved scopes or writable folders".into(),
                    detail: Some(self.approval_problems.clone()),
                },
            ));
        }
        if !self.pre_approved.is_empty() {
            notes.push((
                NoticeTone::Info,
                NoticeItem {
                    text: format!("Pre-approved for this session: {}", self.pre_approved.join(", ")),
                    detail: Some(vec![
                        "They run without asking, like \"always\" at the start of the session.".into(),
                        "Protected paths, package.json lifecycle scripts, mesh wires and tainted egress still ask.".into(),
                    ]),
                },
            ));
        }
        if !self.writable.is_empty() {
            let shown: Vec<String> = self.writable.iter().map(|d| shorten_home(d, &self.home)).collect();
            notes.push((
                NoticeTone::Info,
                NoticeItem {
                    text: format!(
                        "Writable in the sandbox besides the project: {}",
                        shown.iter().map(|d| format!("`{d}`")).collect::<Vec<_>>().join(", ")
                    ),
                    detail: Some(vec!["Commands can write there without asking; nothing else outside the project.".into()]),
                },
            ));
        }
        // #307: the added folders, restored or from --add-dir, in one line; and any that were left out.
        if let Some(line) = marv_session::added_dirs::startup_line(&self.session.added_dirs(), &self.home) {
            notes.push((
                NoticeTone::Info,
                NoticeItem {
                    text: line,
                    detail: Some(vec![
                        "Marv reads and changes files there, asked like the project's; sandboxed commands can write there."
                            .into(),
                        "/add-dir lists them and adds one; /remove-dir drops one.".into(),
                    ]),
                },
            ));
        }
        if !self.added_problems.is_empty() {
            notes.push((
                NoticeTone::Warning,
                NoticeItem { text: "A folder wasn't added".into(), detail: Some(self.added_problems.clone()) },
            ));
        }
        if let Some(cut) = cut {
            let item = instructions_cut_item(cut);
            notes.push((NoticeTone::Info, NoticeItem { text: item.text, detail: item.detail }));
        }
        // Which instruction files the model has (#62), when it's more than the project's AGENTS.md.
        if let Some(item) = instruction_sources_item(&self.instruction_sources, &self.instruction_problems) {
            let tone = if self.instruction_problems.is_empty() { NoticeTone::Info } else { NoticeTone::Warning };
            notes.push((tone, NoticeItem { text: item.text, detail: item.detail }));
        }
        if !self.mcp_problems.is_empty() {
            let n = self.mcp_problems.len();
            notes.push((
                NoticeTone::Error,
                NoticeItem {
                    text: format!("{} (see /mcp)", counted(n, "MCP config problem", "MCP config problems")),
                    detail: Some(self.mcp_problems.clone()),
                },
            ));
        }
        if !self.agent_problems.is_empty() {
            let n = self.agent_problems.len();
            notes.push((
                NoticeTone::Error,
                NoticeItem {
                    text: format!("{} couldn't be loaded (see /agents)", counted(n, "agent file", "agent files")),
                    detail: Some(self.agent_problems.clone()),
                },
            ));
        }
        if !self.style_problems.is_empty() {
            let n = self.style_problems.len();
            notes.push((
                NoticeTone::Error,
                NoticeItem {
                    text: format!("{} (see /style)", counted(n, "output style problem", "output style problems")),
                    detail: Some(self.style_problems.clone()),
                },
            ));
        }
        if let Some(refused) = &self.hooks_refused {
            notes.push((NoticeTone::Warning, NoticeItem { text: refused.clone(), detail: None }));
        }
        // A project's instructions the person hasn't trusted (a cloned repository's): quoted to the model as data.
        if let Some(text) = untrusted_notice(&self.project_trust, &self.project_files, "/trust") {
            let detail = self.project_files.files.keys().map(|f| printable(f)).collect();
            notes.push((NoticeTone::Warning, NoticeItem { text, detail: Some(detail) }));
        }
        if marv_session::config::tainted_at_start(&self.env) {
            notes.push((NoticeTone::Warning, NoticeItem { text: TAINTED_AT_START.into(), detail: None }));
        }
        if let Some(notice) = startup_notice(notes) {
            self.emit(notice_message(notice));
        }
        let file = self.file();
        let config = self.config();
        if needs_setup(file.as_ref(), &config) {
            self.emit(UiEvent::OpenSetup(setup_context(SetupStart::FirstRun, file.as_ref(), &config, &self.env)));
        }
    }

    /// The pane's session for Herdr (again after `/clear` or a resume, which change it).
    pub async fn report_session(&self) {
        if let Some(herdr) = &self.activity.herdr {
            let id = self.session.id();
            let path = self.sessions.as_ref().map(|s| s.file(&self.root, &id).to_string_lossy().into_owned());
            herdr.session(&id, path.as_deref()).await;
        }
    }

    /// Starts this conversation's session-start hooks if they haven't started (#108), and shows them once they've
    /// run. Called at startup and after `/clear` or a resume (which start a round of their own).
    pub fn show_hooks(self: &Arc<Self>) {
        self.session.run_start_hooks();
        let bridge = self.clone();
        tokio::spawn(async move {
            if let Some(notice) = bridge.session.start_hooks_done().await.as_deref().and_then(hooks_notice) {
                bridge.emit(notice_message(notice));
            }
        });
    }

    /// Checks for a newer Marv in the background (at most once a day, `crate::update`) and says so in one line. Never
    /// holds startup up; nothing is shown when it's off, up to date, or offline.
    pub fn show_update(self: &Arc<Self>) {
        let on = self.config().update_check;
        let env = self.env.clone();
        let bridge = self.clone();
        tokio::spawn(async move {
            if let Some(text) = crate::update::startup_notice(on, &env, &marv_session::paths::home_dir()).await {
                bridge.emit(system(text, false));
            }
        });
    }

    /// Herdr's first state: idle.
    pub fn report_state(&self) {
        self.activity.report();
    }

    /// `marv -c`: the latest session here, before the UI starts.
    pub async fn resume_latest(&self) {
        match self.session.resume(ResumeTarget::Latest).await {
            Ok(Some(resumed)) => self.show_resumed(resumed),
            Ok(None) => self.emit(system("No saved session to continue in this project.", false)),
            Err(e) => self.emit(system(format!("Couldn't load the last session: {e}"), true)),
        }
    }

    fn show_resumed(&self, resumed: marv_session::Resumed) {
        self.radio_title();
        self.emit(UiEvent::Resumed(view::Resumed {
            id: resumed.id,
            updated_at: resumed.updated_at,
            model: resumed.model,
            transcript: resumed.transcript.iter().filter_map(transcript_message).collect(),
            totals: totals(&resumed.totals),
            plan: resumed.plan.as_deref().map(view_plan),
            cut_off: resumed.cut_off.is_some(),
        }));
        self.emit(UiEvent::StatusInfo(self.status_info()));
    }

    /// `/resume` and `marv -r`: the saved sessions of this project, newest first, without this one.
    pub async fn open_picker(&self) {
        let Some(sessions) = &self.sessions else { return };
        let current = self.session.id();
        let list = sessions
            .list(&self.root)
            .await
            .into_iter()
            .filter(|s| s.id != current)
            .map(|s| view::SessionSummary {
                id: s.id,
                title: s.title,
                updated_at: s.updated_at,
                messages: s.messages,
                model: s.model,
            })
            .collect();
        self.emit(UiEvent::Sessions(list));
    }

    /// Runs one turn's events through the mapping, on its own task.
    fn run_turn(self: &Arc<Self>, text: String, for_model: Option<String>, images: Vec<marv_core::ImagePart>) {
        // The person typed: radio wakes paused by the overall limit may wake again (#124).
        self.radio_wake_limit.lock().unwrap_or_else(|e| e.into_inner()).person_typed();
        {
            let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
            if gate.closing {
                return;
            }
            // A turn is running that the App didn't know of when this was typed (a wake-up whose start hadn't reached
            // it, or the end just shown while the next one is being handed over): this goes next, never lost.
            if gate.turn {
                // Already in the App's transcript: ahead of the person's queued messages (behind other shown input),
                // so it runs next, in the order the transcript shows. The person sent something: no hold.
                let at = gate.queued.iter().position(|q| !q.shown).unwrap_or(gate.queued.len());
                gate.queued.insert(at, Queued { text, for_model, images, shown: true });
                gate.held = false;
                if gate.woken {
                    self.emit(system("A mesh message woke Marv just now: yours goes next, when that turn ends.", false));
                }
                return;
            }
            gate.turn = true;
            // The person sent: a queue a stop kept follows this turn.
            gate.held = false;
            // Working from before the turn's task starts, so Herdr hears it before anything the turn asks.
            self.activity.set_busy(true);
        }
        self.start_claimed(text, for_model, images, false);
    }

    /// Enter while a turn runs (#184): the message waits for the turn, listed above the prompt. The person sent another
    /// message, so a queue a stop held goes on again. The turn already over (the App hadn't seen its end): the oldest
    /// queued message starts now, its line shown first.
    fn queue(self: &Arc<Self>, text: String) {
        self.radio_wake_limit.lock().unwrap_or_else(|e| e.into_inner()).person_typed();
        let (listed, next) = {
            let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
            if gate.closing {
                return;
            }
            gate.held = false;
            gate.queued.push_back(Queued { text, for_model: None, images: Vec::new(), shown: false });
            let next = if gate.turn {
                None
            } else {
                gate.turn = true;
                self.activity.set_busy(true);
                gate.queued.pop_front()
            };
            (gate.listed(), next)
        };
        // Always the list after the change: the App listed it already (it thought a turn ran).
        self.emit(UiEvent::Queued(listed));
        if let Some(Queued { text, for_model, images, shown }) = next {
            if !shown {
                self.emit(UiEvent::Message(message(Role::User, text.clone())));
            }
            self.start_claimed(text, for_model, images, !shown);
        }
    }

    /// "Send now" text no turn read (it ended first): ahead of the person's other queued messages, behind input the
    /// App already showed. The turn's end decides whether it goes on ([`Self::finished`]).
    fn queue_unread(&self, texts: Vec<String>) {
        if texts.is_empty() {
            return;
        }
        let listed = {
            let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
            if gate.closing {
                return;
            }
            let at = gate.queued.iter().position(|q| !q.shown).unwrap_or(gate.queued.len());
            for (i, text) in texts.into_iter().enumerate() {
                gate.queued.insert(at + i, Queued { text, for_model: None, images: Vec::new(), shown: false });
            }
            gate.listed()
        };
        self.emit(system("✻ The turn ended before its next step: your message is queued instead.", false));
        self.emit(UiEvent::Queued(listed));
    }

    /// Takes the person's newest (`newest`) or oldest queued message out of the queue, and lists what's left.
    fn unqueue(&self, newest: bool) -> Option<String> {
        let (text, listed) = {
            let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
            let at = if newest { gate.queued.iter().rposition(|q| !q.shown) } else { gate.queued.iter().position(|q| !q.shown) }?;
            let text = gate.queued.remove(at).map(|q| q.text)?;
            if gate.listed().is_empty() {
                gate.held = false;
            }
            (text, gate.listed())
        };
        self.emit(UiEvent::Queued(listed));
        Some(text)
    }

    /// Sends a message on a gate already taken for it.
    /// `queued`: the person's queued message (#184): refused, it goes back to the front of the queue (held, as any
    /// failure holds it), never lost.
    fn start_claimed(self: &Arc<Self>, text: String, for_model: Option<String>, images: Vec<marv_core::ImagePart>, queued: bool) {
        self.stop_suggesting();
        let options = SendOptions { for_model: for_model.clone(), cancel: None, images: images.clone() };
        let turn = match self.session.send(&text, options) {
            Ok(turn) => {
                self.radio_title();
                turn
            }
            Err(e) => {
                // The App started its turn on submit: end it (this one, the rejected turn: no other turn's end).
                self.emit(system(e.to_string(), true));
                self.emit(UiEvent::TurnEnd { turn: String::new(), reason: view::TurnEndReason::Loop(StopReason::Error) });
                if queued {
                    let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
                    let at = gate.queued.iter().position(|q| !q.shown).unwrap_or(gate.queued.len());
                    gate.queued.insert(at, Queued { text, for_model, images, shown: false });
                    let listed = gate.listed();
                    drop(gate);
                    self.emit(UiEvent::Queued(listed));
                }
                self.finished(Ended::Failed);
                return;
            }
        };
        self.forward(turn);
    }

    /// The gate's turn is over: the next queued input starts on the same gate (nothing can slip in between), or the
    /// bridge is free. Input the App already showed always goes on; the person's queued messages go on only after a
    /// turn that finished (#184): after a stop or a failure they wait, and the person is told.
    fn finished(self: &Arc<Self>, ended: Ended) {
        let (next, listed, kept) = {
            let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
            gate.woken = false;
            let holds_now = matches!(ended, Ended::Stopped | Ended::Failed) && gate.queued.iter().any(|q| !q.shown);
            if holds_now {
                gate.held = true;
            }
            // Input the App already showed always goes on, wherever it waits; the person's queued messages only while
            // nothing holds them.
            let at = gate.queued.iter().position(|q| q.shown).or_else(|| (!gate.held && !gate.queued.is_empty()).then_some(0));
            let next = at.filter(|_| !gate.closing).and_then(|at| gate.queued.remove(at));
            if next.is_none() {
                gate.turn = false;
                self.activity.set_busy(false);
            }
            // Told once, by the end that held them (a later wake that finishes doesn't say it again), also when input
            // the App already showed runs now ahead of them.
            let kept = (holds_now && !gate.closing).then(|| gate.listed().len()).filter(|n| *n > 0);
            let listed = next.as_ref().is_some_and(|q| !q.shown).then(|| gate.listed());
            (next, listed, kept)
        };
        if let Some(n) = kept {
            let what = if n == 1 { "Your queued message waits".to_string() } else { format!("Your {n} queued messages wait") };
            let why = if ended == Ended::Stopped { "Stopped" } else { "The turn didn't finish" };
            self.emit(system(
                format!(
                    "✻ {why}. {what}: Enter on an empty prompt sends the next (↑ edits it, ctrl+x drops it), or they follow your next message."
                ),
                false,
            ));
        }
        if let Some(listed) = listed {
            self.emit(UiEvent::Queued(listed));
        }
        match next {
            Some(Queued { text, for_model, images, shown }) => {
                if !shown {
                    // As if typed now: the person's line, then the turn (the App starts it on its first event).
                    self.emit(UiEvent::Message(message(Role::User, text.clone())));
                }
                self.start_claimed(text, for_model, images, !shown)
            }
            // Idle again: a message that rang the mail bell while busy, after the turn's last inbox read (its final
            // reply runs no `after_step`), would otherwise wait for some later message. `wake` checks everything
            // again (on, closing, approvals, the rate limit, which also bounds a wake that keeps failing).
            None => {
                // Only after a reply that finished: not after an error, a stop or the step limit.
                if ended == Ended::Done {
                    self.suggest_next();
                }
                let me = self.clone();
                tokio::spawn(async move { me.wake() });
            }
        }
    }

    /// A running turn's events through the mapping, on its own task; not busy once it ends.
    fn forward(self: &Arc<Self>, turn: marv_session::Turn) {
        let me = self.clone();
        tokio::spawn(async move {
            let mut turn = turn;
            let mut map = TurnMap::default();
            let usage_of = me.session.clone();
            let totals_fn = move || totals(&usage_of.usage().totals);
            let last_of = me.session.clone();
            let last_fn = move || last_of.usage().last;
            let mut ended = Ended::Failed;
            while let Some(event) = turn.next().await {
                let end = matches!(event, SessionEvent::TurnEnd { .. });
                if let SessionEvent::TurnEnd { reason, .. } = &event {
                    ended = match reason {
                        TurnEndReason::Done(StopReason::End) => Ended::Done,
                        TurnEndReason::Done(StopReason::Aborted) | TurnEndReason::Interrupted => Ended::Stopped,
                        TurnEndReason::Done(_) => Ended::Failed,
                    };
                }
                // "Send now" text the turn ended before reading (#184): first in the queue, where the turn's end decides
                // (it goes on after a finished turn, waits after a stop), rather than back in the prompt.
                if let SessionEvent::NotSent { texts } = event {
                    me.queue_unread(texts);
                    continue;
                }
                for ui in map_event(event, &mut map, &totals_fn, &last_fn) {
                    me.emit(ui);
                }
                if end {
                    break;
                }
            }
            if let Some(result) = map.last_checks {
                *me.last_checks.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
            }
            // After the end went out: input the App sends on seeing it is queued and starts here, in order.
            me.finished(ended);
        });
    }

    /// Asks for the user's next message in the background and offers it to the prompt (`Session::suggest`), unless
    /// `suggestions` is off in the config. A new turn, a command or Esc stops it ([`Self::stop_suggesting`]).
    fn suggest_next(self: &Arc<Self>) {
        if !self.config().suggestions {
            return;
        }
        let cancel = CancellationToken::new();
        if let Some(old) = self.suggesting.lock().unwrap_or_else(|e| e.into_inner()).replace(cancel.clone()) {
            old.cancel();
        }
        let me = self.clone();
        tokio::spawn(async move {
            let suggestion = me.session.suggest(cancel.clone()).await;
            if cancel.is_cancelled() {
                return;
            }
            // Its tokens and cost count like any request's.
            let usage = me.session.usage();
            if let Some(last) = usage.last {
                me.emit(UiEvent::Usage { last, totals: totals(&usage.totals) });
            }
            if let Some(text) = suggestion {
                me.emit(UiEvent::Suggestion(text));
            }
        });
    }

    fn stop_suggesting(&self) {
        if let Some(cancel) = self.suggesting.lock().unwrap_or_else(|e| e.into_inner()).take() {
            cancel.cancel();
        }
    }

    /// `/compact [focus]`: shown as a turn (its waiting line, Esc stops it), reported like an automatic one.
    fn compact(self: &Arc<Self>, focus: Option<String>) {
        let me = self.clone();
        self.activity.set_busy(true);
        tokio::spawn(async move {
            me.emit(UiEvent::TurnStart { turn: String::new() });
            me.emit(UiEvent::Status(view::TurnStatus::Compacting));
            let outcome = match me.session.compact(focus.as_deref()).await {
                Ok(result) => compact_outcome(result),
                Err(e) => view::CompactOutcome::NotCompacted { reason: "failed".into(), error: e.to_string() },
            };
            let usage = me.session.usage();
            if let Some(last) = usage.last {
                me.emit(UiEvent::Usage { last, totals: totals(&usage.totals) });
            }
            me.emit(UiEvent::Compaction { automatic: false, outcome });
            me.activity.set_busy(false);
            me.emit(UiEvent::TurnEnd { turn: String::new(), reason: view::TurnEndReason::Loop(StopReason::End) });
        });
    }

    /// /undo: the last turn's changes, shown like an approval (each file's diff), and on a yes put back. Outside a
    /// turn only (a turn could be writing the same files); nothing is written before the yes.
    fn undo(self: &Arc<Self>) {
        if self.activity.busy.load(Ordering::SeqCst) || self.session.busy() {
            return self.emit(system("Marv is working: stop the current turn (Esc) before /undo.", true));
        }
        let me = self.clone();
        self.activity.set_busy(true);
        tokio::spawn(async move {
            me.undo_now().await;
            me.activity.set_busy(false);
        });
    }

    async fn undo_now(&self) {
        self.emit(UiEvent::Busy(Some("Reading the checkpoints…".into())));
        let plan = self.session.undo_plan().await;
        self.emit(UiEvent::Busy(None));
        let plan = match plan {
            Err(e) => return self.emit(system(format!("Couldn't read the checkpoints: {e}"), true)),
            Ok(Err(refusal)) if refusal.failed => return self.emit(system(format!("Couldn't undo: {}.", refusal.reason), true)),
            Ok(Err(refusal)) => {
                let why = refusal.reason.strip_prefix("nothing to undo: ").unwrap_or(&refusal.reason);
                return self.emit(system(format!("Nothing to undo: {why}."), false));
            }
            Ok(Ok(plan)) => plan,
        };
        if plan.files.is_empty() {
            let text = format!("Turn {} changed nothing in this project's folder, so there's nothing to undo.", plan.turn);
            return self.emit(system(text, false));
        }
        let request = marv_session::undo_request(&plan);
        let asked = marv_tools::Approver::approve(&TuiApprover(self.activity.clone()), request).await;
        if asked != marv_tools::Decision::Yes {
            return self.emit(system("Nothing was undone.", false));
        }
        self.emit(UiEvent::Busy(Some("Undoing…".into())));
        let undone = self.session.undo(&plan).await;
        self.emit(UiEvent::Busy(None));
        match undone {
            Ok(result) => self.emit(system(marv_session::undo_summary(&plan, &result), false)),
            Err(e) => self.emit(system(format!("Couldn't undo: {e}"), true)),
        }
    }

    /// `/rewind` and Esc Esc (#308): the person's earlier messages, for the picker. Outside a turn only.
    fn rewind_list(self: &Arc<Self>) {
        if self.activity.busy.load(Ordering::SeqCst) || self.session.busy() {
            return self.emit(system(REWIND_WORKING, true));
        }
        let me = self.clone();
        tokio::spawn(async move {
            match me.session.rewind_points().await {
                Ok(points) => me.emit(UiEvent::RewindPoints(points.into_iter().map(view_rewind_point).collect())),
                Err(e) => me.emit(system(format!("Couldn't list your earlier messages: {e}"), true)),
            }
        });
    }

    /// The rewind picker's choice: puts it back, then shows what happened (the message back in the prompt for a
    /// rewind of the conversation).
    fn rewind_to(self: &Arc<Self>, turn: u32, kind: view::RewindKind) {
        if self.activity.busy.load(Ordering::SeqCst) || self.session.busy() {
            return self.emit(system(REWIND_WORKING, true));
        }
        let me = self.clone();
        self.activity.set_busy(true);
        tokio::spawn(async move {
            let kind = match kind {
                view::RewindKind::Both => marv_session::RewindKind::Both,
                view::RewindKind::Conversation => marv_session::RewindKind::Conversation,
                view::RewindKind::Files => marv_session::RewindKind::Files,
            };
            me.emit(UiEvent::Busy(Some("Going back…".into())));
            let rewound = me.session.rewind(turn, kind).await;
            me.emit(UiEvent::Busy(None));
            match rewound {
                Ok(rewound) => me.show_rewound(rewound),
                Err(e) => me.emit(system(format!("Couldn't go back: {e}"), true)),
            }
            me.activity.set_busy(false);
        });
    }

    fn show_rewound(&self, rewound: marv_session::Rewound) {
        let files = rewound.files.join("; ");
        let Some(prompt) = rewound.prompt else {
            let text = if files.is_empty() { "No file changed since that message: nothing to put back.".into() } else { files };
            return self.emit(system(text, false));
        };
        let mut notice = "↶ Went back to your message: edit it and press Enter to carry on from there".to_string();
        if rewound.saved_as.is_some() {
            notice.push_str(". The conversation you left is kept as a session of its own (/resume)");
        }
        if !files.is_empty() {
            notice.push_str(&format!(". {files}"));
        }
        notice.push('.');
        self.emit(UiEvent::Rewound(view::Rewound {
            transcript: rewound.transcript.iter().filter_map(transcript_message).collect(),
            plan: rewound.plan.as_deref().map(view_plan),
            prompt,
            notice,
        }));
        self.emit(UiEvent::StatusInfo(self.status_info()));
    }

    /// `/fork [title]` (#308): carries on in a copy of this session; the original stays for /resume.
    fn fork(self: &Arc<Self>, title: Option<String>) {
        if self.activity.busy.load(Ordering::SeqCst) || self.session.busy() {
            return self.emit(system("Marv is working: stop the current turn (Esc) before /fork.", true));
        }
        let me = self.clone();
        tokio::spawn(async move {
            match me.session.fork(title.as_deref()).await {
                Ok(forked) => {
                    let text = format!(
                        "Forked: you're now in \"{}\". The original stays as it was (/resume).",
                        printable(&forked.title)
                    );
                    me.emit(system(text, false));
                    me.radio_title();
                    me.report_session().await;
                }
                Err(e) => me.emit(system(format!("Couldn't fork: {e}"), true)),
            }
        });
    }

    /// Saves the config, has the session use it from its next turn, and says `notice`.
    fn save_config(&self, next: FileConfig, notice: String) {
        if let Err(e) = self.store.save(&next) {
            self.emit(system(format!("Could not save config: {e}"), true));
            return;
        }
        let config = with_model(resolve_config(Some(&next), &self.env), self.session_model().as_deref());
        *self.file.lock().unwrap_or_else(|e| e.into_inner()) = Some(next);
        let configured = self.session.configure(Configure {
            provider: Some(factory(&config, &self.make_provider, &self.load_models)),
            thinking: Some(config.thinking),
            sandbox: Some(config.sandbox),
            yolo: Some(config.yolo && self.session_yolo_allowed()),
            approve_sandboxed: Some(config.approve_sandboxed),
            trajectories: Some(config.trajectories),
            diagnostics: Some(config.diagnostics),
            checks: Some(config.checks),
            checkpoints: Some(config.checkpoints),
            max_steps: Some(config.max_steps),
            mcp_tools: Some(config.mcp_tools),
            // The mode is the session's, not the config's: a config change keeps it.
            mode: None,
        });
        if let Err(e) = configured {
            self.emit(system(e.to_string(), true));
        }
        self.emit(UiEvent::StatusInfo(self.status_info()));
        self.emit(system(notice, false));
    }

    fn with_file(&self, edit: impl FnOnce(&mut FileConfig)) -> FileConfig {
        let config = self.config();
        let mut next = self.file().unwrap_or_else(|| FileConfig { provider: Some(config.provider), ..FileConfig::default() });
        edit(&mut next);
        next
    }

    async fn show_memory(&self) {
        let Some(paths) = &self.memory else {
            return self.emit(system("Memory isn't available.", false));
        };
        let memories = load_memory(paths).await.unwrap_or_default();
        let list = |entries: &[String]| {
            if entries.is_empty() {
                "*(nothing yet)*".to_string()
            } else {
                entries.iter().map(|e| format!("- {e}")).collect::<Vec<_>>().join("\n")
            }
        };
        let text = [
            format!("**Personal** (all projects): `{}`", shorten_home(&paths.personal, &self.home)),
            list(&memories.personal),
            format!("**This project**: `{}`", shorten_home(&paths.project, &self.home)),
            list(&memories.project),
            "Edit these files directly, use `/remember` and `/forget`, or ask Marv to remember or forget something.".into(),
        ]
        .join("\n\n");
        self.emit(UiEvent::Message(view::Message { markdown: true, ..message(Role::System, text) }));
    }

    async fn remember(&self, scope: MemoryTarget, text: &str) {
        let Some(paths) = &self.memory else { return };
        let (path, name) = match scope {
            MemoryTarget::Personal => (&paths.personal, "personal"),
            MemoryTarget::Project => (&paths.project, "project"),
        };
        match marv_tools::memory::add_memory(path, text).await {
            Ok(true) => self.emit(system(format!("Saved to {name} memory. {NEXT_TIME}"), false)),
            Ok(false) => self.emit(system(format!("That's already in {name} memory."), false)),
            Err(e) => self.emit(system(e.0, true)),
        }
    }

    async fn forget(&self, text: &str) {
        let Some(paths) = &self.memory else { return };
        // Look in both scopes; remove only when exactly one memory matches.
        let mut matches: Vec<(&Path, String)> = Vec::new();
        for path in [&paths.personal, &paths.project] {
            for m in marv_tools::memory::find_memory(path, text).await {
                matches.push((path, m));
            }
        }
        if matches.len() != 1 {
            let text = if matches.is_empty() {
                format!("No memory matches \"{text}\".")
            } else {
                let quoted: Vec<String> = matches.iter().map(|(_, m)| format!("\"{m}\"")).collect();
                format!("{} memories match; use more of the text: {}", matches.len(), quoted.join(", "))
            };
            return self.emit(system(text, true));
        }
        let (path, m) = &matches[0];
        match marv_tools::memory::remove_memory(path, m).await {
            Ok(removed) => self.emit(system(format!("Forgot: {removed}"), false)),
            Err(e) => self.emit(system(e.0, true)),
        }
    }

    /// `/good`, `/bad`, `/label`: feedback on the latest turn of this session, in its trajectory.
    fn rate(&self, score: i8, note: Option<String>, labels: Option<Vec<String>>) {
        let outcome = self.session.rate(Feedback { score, note: note.clone(), labels: labels.clone() });
        match outcome {
            RateOutcome::Off => {
                self.emit(system("Trajectory logging is off, so there's nothing to rate (/trajectories on).", true))
            }
            RateOutcome::Nothing => {
                self.emit(system("Nothing to rate yet: ratings apply to the last turn of this conversation.", true))
            }
            RateOutcome::Rated => {
                let what = match &labels {
                    Some(labels) => format!("Labeled the last turn: {}", labels.join(", ")),
                    None => format!("Rated the last turn: {}", if score > 0 { "good" } else { "bad" }),
                };
                let note = note.map(|n| format!(" ({n})")).unwrap_or_default();
                self.emit(system(format!("{what}{note}."), false));
            }
        }
    }

    async fn clear(self: &Arc<Self>) {
        // A new conversation (and session file), with the memories saved during the last one.
        if let Err(e) = self.session.clear().await {
            return self.emit(system(format!("Couldn't start a new conversation: {e}"), true));
        }
        self.emit(UiEvent::Clear);
        self.emit(UiEvent::Welcome(self.welcome()));
        self.radio_title();
        self.show_hooks();
        self.report_session().await;
    }

    /// Applies one command's action (Marv's `handleSubmit` switch).
    async fn apply(self: &Arc<Self>, line: &str, action: CommandAction) {
        let config = self.config();
        match action {
            CommandAction::Print { text, is_error, markdown } => {
                self.emit(UiEvent::Message(view::Message { is_error, markdown, ..message(Role::System, text) }))
            }
            CommandAction::Clear => self.clear().await,
            CommandAction::AddSkills { set, force } => {
                let (text, is_error) = match marv_session::bundled_skills::add(set.as_deref(), &self.home, force) {
                    Ok(text) => (text, false),
                    Err(text) => (text, true),
                };
                self.emit(system(text, is_error));
            }
            CommandAction::Setup => {
                let file = self.file();
                self.emit(UiEvent::OpenSetup(setup_context(SetupStart::Reconfigure, file.as_ref(), &config, &self.env)));
            }
            CommandAction::Model { id: None } => {
                let file = self.file();
                self.emit(UiEvent::OpenSetup(setup_context(SetupStart::Model, file.as_ref(), &config, &self.env)));
            }
            // For this session only: trying a model mustn't change the default every other Marv starts with (it
            // used to save it). /model without an id opens the picker, which saves.
            CommandAction::Model { id: Some(id) } => {
                *self.model.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.clone());
                let config = self.config();
                if let Err(e) = self.session.configure(Configure {
                    provider: Some(factory(&config, &self.make_provider, &self.load_models)),
                    ..Default::default()
                }) {
                    return self.emit(system(e.to_string(), true));
                }
                let file = self.file();
                let label =
                    provider_label(&provider_id(config.provider, file.as_ref().and_then(|f| f.custom_provider.as_deref())));
                let saved = resolve_config(file.as_ref(), &self.env).model;
                self.emit(UiEvent::StatusInfo(self.status_info()));
                self.emit(system(
                    format!("{label} · {id}, for this session. Your default stays {saved} (/model without a name picks and saves one)."),
                    false,
                ));
            }
            CommandAction::Thinking { on } => {
                let mandatory = matches!(
                    self.session.model_info().and_then(|i| i.reasoning),
                    Some(marv_provider::ReasoningSupport::Mandatory)
                );
                let notice = if on {
                    "Thinking on: models may reason before answering (slower, often better).".to_string()
                } else {
                    let except =
                        if mandatory { format!(" (except {}, which always reasons)", config.model) } else { String::new() };
                    format!("Thinking off: models answer directly{except}.")
                };
                self.save_config(self.with_file(|f| f.thinking = Some(on)), notice);
            }
            CommandAction::Sandbox { on } => {
                let notice = if on {
                    "Sandbox on: bash commands run in bubblewrap."
                } else {
                    "Sandbox off: bash commands run directly on your system (each still needs your approval)."
                };
                self.save_config(self.with_file(|f| f.sandbox = Some(on)), notice.into());
            }
            // MARV_YOLO=off (#74: a worker the Herdr door spawned from a session out of yolo) holds yolo off for this
            // process: /yolo on would claim otherwise, and write yolo into the user's config for every Marv.
            CommandAction::Yolo { on: true }
                if marv_session::config::yolo_held_off(self.env.get("MARV_YOLO").map(String::as_str)) =>
            {
                self.emit(system(YOLO_HELD_OFF, true));
            }
            CommandAction::Mode { mode: None } => {
                let mode = self.session.mode();
                self.emit(system(format!("Mode: {} (/mode plan, /mode default; shift+tab switches)", mode.as_str()), false));
            }
            CommandAction::Mode { mode: Some(mode) } => {
                let _ = self.session.configure(marv_session::Configure { mode: Some(mode), ..Default::default() });
                self.emit(system(mode_notice(mode, self.session.busy()), false));
                self.emit(UiEvent::StatusInfo(self.status_info()));
            }
            CommandAction::Yolo { on } => {
                // What's in effect afterwards: `yolo: false` in the file also stops `approveSandboxed` defaulting to auto.
                let next = self.with_file(|f| f.yolo = Some(on));
                let after = resolve_config(Some(&next), &self.env);
                let notice = commands::yolo_status(&after, self.sandbox_available, self.session_yolo_allowed());
                self.save_config(next, notice);
            }
            CommandAction::Trajectories { on } => {
                let path = self.trajectories_dir.as_ref().map(|d| shorten_home(d, &self.home));
                let status = commands::trajectories_status(&Config { trajectories: on, ..config.clone() }, path.as_deref());
                self.save_config(self.with_file(|f| f.trajectories = Some(on)), format!("Trajectories {status}"));
            }
            CommandAction::Diagnostics { language, on } => {
                let next = DiagnosticsSetting::switched(self.file().and_then(|f| f.diagnostics), language, on);
                let status = commands::diagnostics_status(&Config { diagnostics: next.resolve(), ..config.clone() });
                self.save_config(self.with_file(|f| f.diagnostics = Some(next)), format!("Diagnostics {status}"));
            }
            CommandAction::ClearCheckCache => {
                // Deleting a big cache takes a while: off the UI thread, with a notice when it's done.
                self.emit(system("Deleting this project's check cache…", false));
                let me = self.clone();
                tokio::spawn(async move {
                    let session = me.session.clone();
                    let cleared = tokio::task::spawn_blocking(move || session.clear_check_cache())
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                    me.emit(cleared_notice(cleared));
                });
            }
            CommandAction::Checks { on } => {
                let status = commands::checks_status(&Config { checks: on, ..config.clone() });
                self.save_config(self.with_file(|f| f.checks = Some(on)), format!("Checks {status}"));
            }
            CommandAction::Checkpoints { on } => {
                let status = commands::checkpoints_status(&Config { checkpoints: on, ..config.clone() });
                self.save_config(self.with_file(|f| f.checkpoints = Some(on)), format!("Checkpoints {status}"));
            }
            CommandAction::MeshWake { on } => {
                let status = commands::mesh_wake_status(&Config { mesh_wake: on, ..config.clone() });
                self.save_config(self.with_file(|f| f.mesh_wake = Some(on)), format!("Mesh wake {status}."));
                if let Some(radio) = self.radio() {
                    radio.set_wake(on);
                }
            }
            CommandAction::Radio { on } => self.turn_radio(on).await,
            CommandAction::Tx { to, text } => self.tx(to, &text),
            CommandAction::Ask { to, text } => self.ask(&to, &text),
            CommandAction::RadioView => match self.radio() {
                Some(radio) if radio.is_on() => self.emit(UiEvent::OpenRadio),
                Some(_) => self.emit(system(commands::RADIO_OFF, false)),
                None => self.emit(system(
                    "This Marv isn't on the mesh (no runtime folder, or its door didn't open), so it isn't on the radio.",
                    false,
                )),
            },
            CommandAction::Undo => self.undo(),
            CommandAction::Rewind => self.rewind_list(),
            CommandAction::Fork { title } => self.fork(title),
            CommandAction::Steps { every } => {
                let saved = self.with_file(|f| f.max_steps = Some(MaxStepsSetting::Every(every)));
                // MARV_MAX_STEPS still wins over the file: say what's saved, and what this session actually uses.
                let effective = resolve_config(Some(&saved), &self.env).max_steps;
                let notice = if effective == every {
                    commands::steps_status(&Config { max_steps: every, ..config.clone() })
                } else {
                    format!(
                        "Saved, but MARV_MAX_STEPS={} overrides it while it's set. Now: {}",
                        self.env.get("MARV_MAX_STEPS").map(String::as_str).unwrap_or_default(),
                        commands::steps_status(&Config { max_steps: effective, ..config.clone() })
                    )
                };
                self.save_config(saved, notice);
            }
            CommandAction::Style { name } => {
                let during_turn = self.activity.busy.load(Ordering::SeqCst);
                match self.session.set_style(&name) {
                    Ok(name) => {
                        self.emit(UiEvent::StatusInfo(self.status_info()));
                        self.emit(system(commands::style_switched(&name, during_turn), false));
                    }
                    Err(e) => self.emit(system(e.to_string(), true)),
                }
            }
            CommandAction::Feedback { score, note, labels } => self.rate(score, note, labels),
            CommandAction::Resume => {
                if self.activity.busy.load(Ordering::SeqCst) {
                    return self.emit(system(WORKING, true));
                }
                self.open_picker().await;
            }
            CommandAction::Memory => self.show_memory().await,
            CommandAction::Context => {
                let text = marv_session::context::context_report(&self.session.context_breakdown());
                self.emit(UiEvent::Message(view::Message { markdown: true, ..message(Role::System, text) }));
            }
            CommandAction::Remember { scope, text } => self.remember(scope, &text).await,
            CommandAction::Forget { text } => self.forget(&text).await,
            CommandAction::Compact { focus } => self.compact(focus),
            CommandAction::Processes { stop } => {
                let me = self.clone();
                tokio::spawn(async move {
                    let stopped = me.session.stop_process(&stop).await;
                    me.emit(if stopped {
                        system(format!("Stopped {}.", printable(&stop)), false)
                    } else {
                        system(format!("No background process named \"{}\". /processes lists them.", printable(&stop)), true)
                    });
                });
            }
            CommandAction::StopSubagent { id } => self.emit(if self.session.stop_subagent(&id) {
                system(format!("Stopping {}: its report says what it finished.", printable(&id)), false)
            } else {
                system(format!("No running subagent \"{}\". /agents lists them.", printable(&id)), true)
            }),
            CommandAction::Peers { read, stop } => {
                if !self.session.herdr_offered() {
                    return self.emit(system("No Herdr peers here: Marv isn't running in a Herdr pane.", true));
                }
                let me = self.clone();
                tokio::spawn(async move { me.peers(read, stop).await });
            }
            CommandAction::Skill { name, args } => {
                let Some(skill) = self.skills.iter().find(|s| s.skill.name == name) else { return };
                let for_model = marv_session::skills::skill_message(&skill.skill, &args);
                // As typed: the user's line, then the turn (the App starts it on its first event).
                self.emit(UiEvent::Message(message(Role::User, line)));
                self.run_turn(line.to_string(), Some(for_model), Vec::new());
            }
            CommandAction::Plan { manage } => self.show_plan(manage).await,
            CommandAction::McpTrust => self.trust_mcp().await,
            CommandAction::TrustProject => self.trust_project().await,
            CommandAction::AttachImage { path } => self.attach_image(view::ImageSource::Path(path)),
            CommandAction::AddDir { path: None } => {
                self.emit(system(commands::added_dirs_text(&self.session.added_dirs(), &self.home), false))
            }
            CommandAction::AddDir { path: Some(path) } => match self.session.add_dir(&path).await {
                Ok(dir) => self.emit(system(
                    format!(
                        "Added {}: Marv can read and change files there from your next message (asked like the project's), and sandboxed commands can write there. Saved for this project.",
                        printable(&shorten_home(&dir, &self.home))
                    ),
                    false,
                )),
                Err(why) => self.emit(system(why, true)),
            },
            CommandAction::RemoveDir { path } => match self.session.remove_dir(&path).await {
                Ok(dir) => self.emit(system(
                    format!("Removed {} from this session and this project's saved folders.", printable(&shorten_home(&dir, &self.home))),
                    false,
                )),
                Err(why) => self.emit(system(why, true)),
            },
            CommandAction::McpAdd { args } => self.add_mcp(&args).await,
            CommandAction::Plugin(command) => self.plugin(command).await,
            CommandAction::McpSearch { words } => self.find_mcp(&words).await,
            CommandAction::McpRemove { name } => self.remove_mcp(&name).await,
            CommandAction::McpLogin { server } => self.login_mcp(&server).await,
            CommandAction::McpLogout { server } => self.logout_mcp(&server).await,
            CommandAction::Wakeups { cancel } => self.wakeups(cancel),
            CommandAction::Exit => self.emit(UiEvent::Exit),
        }
    }

    // ---- Mesh wake (marv-rs #78) ----

    /// This Marv's name on the machine's mesh (its door opened), for `/mesh`.
    pub fn set_mesh_name(&self, name: &str) {
        *self.mesh_name.lock().unwrap_or_else(|e| e.into_inner()) = Some(name.to_string());
    }

    /// Waits for messages landing in an inbox and, with `mesh.wake` on, lets one start a turn ([`Self::wake`]).
    /// Only the TUI does this: `marv -p` runs its one turn and never wakes.
    pub fn watch_mesh(self: &Arc<Self>) {
        let Some(mesh) = self.session.mesh() else { return };
        let (me, stop) = (Arc::downgrade(self), self.mesh_watch.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = mesh.mail() => {}
                    _ = stop.cancelled() => return,
                }
                let Some(bridge) = me.upgrade() else { return };
                bridge.wake();
            }
        });
    }

    /// A message came in. It starts a turn only when wake is on, nothing is running (a turn, `/compact`, a lookup)
    /// and no approval waits; otherwise it waits in the inbox for the next turn, as it always has. The woken turn
    /// reads it fenced and tainting (`MarvSession::wake`), with who woke it shown first. A wire over
    /// `WAKES_PER_MINUTE` is told once, and its messages wait too.
    fn wake(self: &Arc<Self>) {
        if !self.config().mesh_wake {
            return;
        }
        let Some(mesh) = self.session.mesh() else { return };
        // Decided and claimed under the gate: a submission on its way has the gate first, and one after waits.
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if gate.closing
            || gate.turn
            || self.activity.busy.load(Ordering::SeqCst)
            || self.activity.waiting()
            || self.session.busy()
        {
            return;
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        let check = marv_session::mesh::wake_check(&mesh, &mut self.wake_limit.lock().unwrap_or_else(|e| e.into_inner()), now);
        for wire in &check.limited {
            self.emit(system(
                format!(
                    "{} woke Marv {} times a minute already: its messages on {} wait for your next turn.",
                    printable(wire.sender.as_str()),
                    marv_session::mesh::WAKES_PER_MINUTE,
                    printable(wire.receptacle.as_str())
                ),
                false,
            ));
        }
        if let Some(by) = check.wake {
            (gate.turn, gate.woken) = (true, true);
            self.activity.set_busy(true);
            drop(gate);
            self.stop_suggesting();
            match self.session.wake(&by) {
                Ok(Some(turn)) => {
                    self.emit(system(by.line(), false));
                    self.forward(turn);
                }
                Ok(None) | Err(_) => self.finished(Ended::Quiet),
            }
            return;
        }
        // #124: an addressed radio message (never a broadcast, never at hop 2 or more), within the radio's limits. The
        // turn it starts asks for everything that would ask (`MarvSession::wake_radio`).
        if mesh.unread_radio().is_empty() {
            return;
        }
        let check = marv_session::radio::radio_wake_check(
            &mesh,
            &mut self.radio_wake_limit.lock().unwrap_or_else(|e| e.into_inner()),
            now,
        );
        for sender in &check.limited {
            self.emit(system(
                format!(
                    "✻ Radio: {} woke Marv {} times a minute (or within {} s) already: its messages wait for your next turn.",
                    printable(sender),
                    marv_session::radio::RADIO_WAKES_PER_MINUTE,
                    marv_session::radio::RADIO_WAKE_GAP_MS / 1000
                ),
                false,
            ));
        }
        if check.paused {
            self.emit(system(
                format!(
                    "✻ Radio wakes paused: {} in {} minutes. Messages wait for your next turn.",
                    marv_session::radio::RADIO_WAKES_OVERALL,
                    marv_session::radio::RADIO_WAKES_WINDOW_MS / 60_000
                ),
                false,
            ));
        }
        let Some(by) = check.wake else { return };
        (gate.turn, gate.woken) = (true, true);
        self.activity.set_busy(true);
        drop(gate);
        self.stop_suggesting();
        match self.session.wake_radio(&by) {
            Ok(Some(turn)) => {
                self.emit(system(format!("✻ {}", by.line()), false));
                self.forward(turn);
            }
            Ok(None) | Err(_) => self.finished(Ended::Quiet),
        }
    }

    // ---- The mesh radio (marv-rs #124, phase 1: presence) ----

    fn radio(&self) -> Option<Arc<Radio>> {
        self.radio.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// This Marv's radio, its door open: presence follows the session (state, title, wake), the strip follows the
    /// roster, and it joins now if the user's own config has it on. Only the TUI has one: `marv -p` is never on it.
    pub fn set_radio(self: &Arc<Self>, radio: Arc<Radio>) {
        let config = self.config();
        radio.set_titles(config.radio_titles);
        radio.set_wake(config.mesh_wake);
        *self.radio.lock().unwrap_or_else(|e| e.into_inner()) = Some(radio.clone());
        *self.activity.radio.lock().unwrap_or_else(|e| e.into_inner()) = Some(radio.clone());
        self.radio_title();
        self.activity.report();
        let (me, stop) = (Arc::downgrade(self), self.mesh_watch.clone());
        let mut changes = radio.subscribe();
        let watched = radio.clone();
        tokio::spawn(async move {
            // Reports already in the traffic list when the TUI started aren't new.
            let mut shown = std::collections::HashSet::new();
            for t in watched.traffic_list() {
                shown.insert(format!("{}>{}", t.id, t.reply_to.unwrap_or_default()));
            }
            loop {
                if let Some(bridge) = me.upgrade() {
                    bridge.emit(UiEvent::Radio(bridge.radio_view()));
                    bridge.show_reports(&watched, &mut shown);
                }
                tokio::select! {
                    _ = stop.cancelled() => return,
                    changed = changes.changed() => if changed.is_err() { return },
                }
            }
        });
        if config.mesh_radio {
            tokio::spawn(async move { radio.turn_on().await });
        }
    }

    /// The radio as the strip and `/radio` show it.
    fn radio_view(&self) -> view::RadioView {
        let Some(radio) = self.radio().filter(|r| r.is_on()) else { return view::RadioView::default() };
        let peers = radio
            .roster()
            .into_iter()
            .map(|e| view::RadioPeer {
                name: e.name,
                state: match e.state {
                    RosterState::Idle => view::RadioState::Idle,
                    RosterState::Working => view::RadioState::Working,
                    RosterState::Waiting => view::RadioState::Waiting,
                    RosterState::Silent => view::RadioState::Silent,
                    RosterState::Left => view::RadioState::Left,
                    RosterState::Lost => view::RadioState::Lost,
                },
                title: e.title,
                project: e.project,
                pane: e.pane,
                since_ms: e.since_ms,
            })
            .collect();
        let traffic = radio
            .traffic_list()
            .into_iter()
            .map(|t| {
                let request = if t.kind == marv_mesh::radio::Kind::Request { Some(t.id.as_str()) } else { t.reply_to.as_deref() }
                    .map(marv_mesh::radio::short_id);
                view::RadioTraffic {
                    at_ms: t.at_ms,
                    id: t.id,
                    outgoing: t.outgoing,
                    peers: t.peers,
                    by: t.by.as_str().to_string(),
                    kind: t.kind.as_str().to_string(),
                    request,
                    text: t.text,
                    refused: t.refused,
                }
            })
            .collect();
        view::RadioView { on: true, me: radio.name.clone(), my_title: radio.presence().title, peers, traffic }
    }

    /// `/tx`: the person's message on the radio (`by: user`, hop 0). One line in Marv's voice in this transcript;
    /// nothing of it reaches this Marv's own model.
    fn tx(&self, to: Vec<String>, text: &str) {
        let Some(radio) = self.radio().filter(|r| r.is_on()) else {
            return self.emit(system(commands::RADIO_OFF, false));
        };
        let addressed = if to.is_empty() { marv_mesh::radio::To::All } else { marv_mesh::radio::To::Names(to) };
        match radio.send_msg(&addressed, marv_mesh::radio::By::User, 0, text) {
            Err(err) => self.emit(system(format!("Radio: not sent: {}", printable(&err)), true)),
            Ok(report) => {
                if !report.sent.is_empty() {
                    let view = self.radio_view();
                    let short = |name: &str| marv_tui::ui::radio_view::short_name(&view, name);
                    let who = match &addressed {
                        marv_mesh::radio::To::All => "all".to_string(),
                        marv_mesh::radio::To::Names(_) => {
                            report.sent.iter().map(|n| format!("@{}", short(n))).collect::<Vec<_>>().join(" ")
                        }
                    };
                    self.emit(system(printable(&format!("✻ Radio → {who}: {text}")), false));
                }
                for (peer, why) in &report.refused {
                    self.emit(system(printable(&format!("Radio: not sent to {peer}: {why}.")), true));
                }
            }
        }
    }

    /// `/ask @name text`: the person's request on the radio (#124, phase 3; `by: user`, hop 0): one Marv, which
    /// acknowledges and reports back. One line in Marv's voice here; nothing of it reaches this Marv's own model (the
    /// ack and the report do, fenced, at its next turn).
    fn ask(&self, to: &str, text: &str) {
        let Some(radio) = self.radio().filter(|r| r.is_on()) else {
            return self.emit(system(commands::RADIO_OFF, false));
        };
        match radio.send_request(to, marv_mesh::radio::By::User, 0, text) {
            Err(err) => self.emit(system(format!("Radio: not sent: {}", printable(&err)), true)),
            Ok(id) => {
                let view = self.radio_view();
                let peer = radio.resolve(to).unwrap_or_else(|_| to.to_string());
                let short = marv_tui::ui::radio_view::short_name(&view, &peer);
                let request = marv_mesh::radio::short_id(&id);
                self.emit(system(printable(&format!("✻ Radio → @{short} request {request}: {text}")), false));
            }
        }
    }

    /// A report on one of this Marv's requests came in (#124): a line in the transcript for the person, in Marv's
    /// voice with the report's text (printable). The model reads it fenced at its next turn, as any radio traffic.
    fn show_reports(&self, radio: &Radio, shown: &mut std::collections::HashSet<String>) {
        for t in radio.traffic_list() {
            let report = matches!(t.kind, marv_mesh::radio::Kind::Done | marv_mesh::radio::Kind::Failed);
            if t.outgoing
                || !report
                || t.refused.is_some()
                || !shown.insert(format!("{}>{}", t.id, t.reply_to.clone().unwrap_or_default()))
            {
                continue;
            }
            let from = t.peers.first().cloned().unwrap_or_default();
            let short = t.reply_to.as_deref().map(|r| format!(" {}", marv_mesh::radio::short_id(r))).unwrap_or_default();
            self.emit(system(printable(&format!("✻ Radio ← {from} {}{short}: {}", t.kind.as_str(), t.text)), false));
        }
    }

    /// Presence's title: the conversation's first user message (empty for a new one), never anything else.
    fn radio_title(&self) {
        if let Some(radio) = self.radio() {
            radio.set_title(&self.session.first_message());
        }
    }

    /// `/radio on|off`: saved in the user's own config, and joined or left at once.
    async fn turn_radio(self: &Arc<Self>, on: bool) {
        let titles = self.file().and_then(|f| f.mesh_radio).is_none_or(|r| r.titles);
        let notice = match (on, self.radio()) {
            (true, Some(_)) => format!(
                "Radio on: your other Marvs here with the radio on show in the strip above the prompt (/radio lists \
                 them and what was said). They see this Marv's state and conversation title; /tx sends them a \
                 message, which their models read as data.{}",
                if self.session.radio_offered() {
                    ""
                } else {
                    " This Marv's model gets radio_tx from the next conversation (/clear): its tools stay as they are \
                     for this one."
                }
            ),
            (true, None) => "Radio on, saved. This Marv isn't on the mesh (no runtime folder, or its door didn't open), \
                 so it joins from the next start."
                .to_string(),
            (false, _) => "Radio off: this Marv left it.".to_string(),
        };
        self.save_config(self.with_file(|f| f.mesh_radio = Some(RadioSetting { on, titles })), notice);
        let Some(radio) = self.radio() else { return };
        if on {
            radio.set_titles(titles);
            radio.turn_on().await;
        } else {
            radio.turn_off().await;
        }
        self.emit(UiEvent::Radio(self.radio_view()));
    }

    /// Leaves the radio on the way out: a `left` to every link (bounded), so the others don't wait for a timeout.
    pub async fn leave_radio(&self) {
        if let Some(radio) = self.radio().filter(|r| r.is_on()) {
            radio.turn_off().await;
        }
    }

    /// The App is leaving (#78): no wake-up starts from now on, queued input is dropped, and the watcher stops. Before
    /// the App's flush and the shutdown's interrupt, so nothing starts a turn after the terminal has closed.
    pub fn close_mesh(&self) {
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        gate.closing = true;
        gate.queued.clear();
        self.mesh_watch.cancel();
        drop(gate);
        // #327: from now on Marv's OS timer may fire this session's wake-ups.
        let _ = self.wakeup_store().release(&self.session.id());
    }

    // ---- Wake-ups (#327) ----

    fn wakeup_store(&self) -> marv_session::schedule::ScheduleStore {
        marv_session::schedule::ScheduleStore::new(&self.config_dir)
    }

    /// Looks for this session's due wake-ups every [`WAKEUP_EVERY`] until the App leaves (`mesh_watch`, as the mesh's
    /// watch), holding them meanwhile so `marv schedule run-due` leaves them to this Marv.
    pub fn watch_wakeups(self: &Arc<Self>) {
        let (me, stop) = (Arc::downgrade(self), self.mesh_watch.clone());
        tokio::spawn(async move {
            loop {
                let Some(bridge) = me.upgrade() else { return };
                bridge.wake_due();
                drop(bridge);
                tokio::select! {
                    _ = tokio::time::sleep(WAKEUP_EVERY) => {}
                    _ = stop.cancelled() => return,
                }
            }
        });
    }

    /// Starts the turn of this session's wake-up that's due, if nothing is running and no approval waits; otherwise
    /// only holds them (it starts at the next look once idle). The turn runs with the saved grants only
    /// (`MarvSession::wake_up`): nothing in it waits for the person.
    fn wake_due(self: &Arc<Self>) {
        let (store, session, now) = (self.wakeup_store(), self.session.id(), marv_session::time::now_ms());
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if gate.closing {
            return;
        }
        if gate.turn || self.activity.busy.load(Ordering::SeqCst) || self.activity.waiting() || self.session.busy() {
            let _ = store.hold(&session, now);
            return;
        }
        let Ok(Some(wakeup)) = store.hold_and_claim(&session, now) else { return };
        (gate.turn, gate.woken) = (true, true);
        self.activity.set_busy(true);
        drop(gate);
        self.stop_suggesting();
        match self.session.wake_up(&wakeup) {
            Ok(turn) => {
                self.emit(system(
                    format!("✻ {}: {}", marv_session::schedule::wake_line(&wakeup), printable(&wakeup.note)),
                    false,
                ));
                self.forward(turn);
            }
            Err(_) => self.finished(Ended::Quiet),
        }
    }

    /// `/wakeups`: this session's wake-ups, or cancels one (or all).
    fn wakeups(&self, cancel: Option<String>) {
        let (store, session) = (self.wakeup_store(), self.session.id());
        let text = match cancel.as_deref() {
            Some(which) => match store.cancel(&session, (which != "all").then_some(which)) {
                Ok(0) => Err(format!("No wake-up {} in this conversation (/wakeups lists them).", printable(which))),
                Ok(1) => Ok("Cancelled 1 wake-up.".to_string()),
                Ok(n) => Ok(format!("Cancelled {n} wake-ups.")),
                Err(e) => Err(e),
            },
            None => store.for_session(&session).map(|list| {
                let now = marv_session::time::now_ms();
                if list.is_empty() {
                    return "No wake-ups in this conversation. Marv sets one with wake_me to check back later.".to_string();
                }
                let mut text =
                    String::from("Wake-ups (each starts a turn with only what you approved ahead; /wakeups cancel <id>):");
                for w in &list {
                    let when = marv_session::schedule::shown_time(w.at_ms);
                    text.push_str(&format!(
                        "\n  {}  {when} ({})  {}",
                        w.id,
                        marv_session::schedule::shown_in(w.at_ms, now),
                        printable(&w.note)
                    ));
                }
                text
            }),
        };
        match text {
            Ok(text) => self.emit(system(text, false)),
            Err(e) => self.emit(system(e, true)),
        }
    }

    // ---- MCP (Marv #6, #18, #46) ----

    /// Once the servers have started: one notice for those that failed, wait for trust or need a login; from then on
    /// a server whose login runs out mid-session (a refresh refused) is told once.
    pub fn watch_mcp(self: &Arc<Self>) {
        let Some(mcp) = self.mcp.clone() else { return };
        let me = Arc::downgrade(self);
        tokio::spawn(async move {
            mcp.ready().await;
            let Some(bridge) = me.upgrade() else { return };
            let status = mcp.status();
            {
                let mut told = bridge.told_needs_login.lock().unwrap_or_else(|e| e.into_inner());
                told.extend(status.iter().filter(|s| s.state == McpState::NeedsLogin).map(|s| s.name.clone()));
            }
            let watched = me.clone();
            let manager = Arc::downgrade(&mcp);
            mcp.set_on_change(move || {
                let (Some(bridge), Some(mcp)) = (watched.upgrade(), manager.upgrade()) else { return };
                for s in mcp.status() {
                    let mut told = bridge.told_needs_login.lock().unwrap_or_else(|e| e.into_inner());
                    if s.state == McpState::NeedsLogin && told.insert(s.name.clone()) {
                        drop(told);
                        bridge.emit(notice_message(Notice {
                            title: "MCP".into(),
                            tone: NoticeTone::Warning,
                            items: vec![NoticeItem {
                                text: format!("{} needs a new login: /mcp login {}", s.name, s.name),
                                detail: Some(vec!["Its tools fail until then.".into()]),
                            }],
                        }));
                    } else if s.state == McpState::Connected {
                        told.remove(&s.name);
                    }
                }
            });
            if let Some(notice) = mcp_notice(&status) {
                bridge.emit(notice_message(notice));
            }
        });
    }

    /// Busy work outside a turn: Esc stops it (`abort` cancels its token), `label` shows where "Thinking…" would.
    async fn busy_with<T>(&self, label: String, work: impl AsyncFnOnce(CancellationToken) -> T) -> T {
        let cancel = CancellationToken::new();
        *self.busy_work.lock().unwrap_or_else(|e| e.into_inner()) = Some(cancel.clone());
        self.activity.set_busy(true);
        self.emit(UiEvent::Busy(Some(label)));
        let result = work(cancel).await;
        self.emit(UiEvent::Busy(None));
        self.activity.set_busy(false);
        *self.busy_work.lock().unwrap_or_else(|e| e.into_inner()) = None;
        result
    }

    /// /trust: the project's instruction files, skills and agent types as startup loaded them, and the subfolder
    /// instruction files this session quoted, trusted (for exactly those contents) from the next start: the system
    /// prompt and the tool list stay as they are in this session.
    async fn trust_project(&self) {
        let quoted = self.session.nested_quoted();
        let result = marv_session::project_trust::trust_project(
            &self.config_dir,
            &self.root,
            &self.project_files,
            &self.project_trust,
            &quoted,
            "the next start of Marv here",
        )
        .await;
        match result {
            Ok(text) => self.emit(system(text, false)),
            Err(text) => self.emit(system(text, true)),
        }
    }

    /// /mcp trust: the project's servers the user hasn't trusted yet, trusted (for this exact config) and started.
    async fn trust_mcp(&self) {
        let waiting = self.mcp.as_ref().map(|m| m.untrusted()).unwrap_or_default();
        let Some(mcp) = self.mcp.as_ref().filter(|_| !waiting.is_empty()) else {
            return self.emit(system("No MCP servers are waiting to be trusted (/mcp lists them).", false));
        };
        let names: Vec<&str> = waiting.iter().map(|s| s.name.as_str()).collect();
        self.emit(system(format!("Starting {}…", names.join(", ")), false));
        match mcp.trust_all().await {
            Ok(started) => {
                let lines: Vec<String> = started
                    .iter()
                    .map(|s| match s.state {
                        McpState::Connected => format!("{}: connected · {} tools", s.name, s.tools.len()),
                        _ => format!("{}: failed: {}", s.name, s.error.as_deref().unwrap_or_default()),
                    })
                    .collect();
                let failed = started.iter().any(|s| s.state != McpState::Connected);
                self.emit(system(lines.join("\n"), failed));
            }
            Err(e) => self.emit(system(format!("Couldn't trust the servers: {e}"), true)),
        }
    }

    /// /plugin (#313). `add`: the plugin is copied (or cloned) and read first, then shown in one approval with
    /// everything it adds; on a yes that exact copy is installed. Nothing of it loads before the next start (the
    /// system prompt and tool list stay as they are).
    async fn plugin(&self, command: marv_session::plugins::PluginCommand) {
        use marv_session::plugins::{self, PluginCommand};
        let result = match command {
            PluginCommand::Add { source, .. } => {
                let label = format!("Looking up {}…", printable(&source));
                let prepared = self
                    .busy_with(label, async |_cancel: CancellationToken| {
                        plugins::prepare(&self.config_dir, &source, &self.root, &|text| self.emit(system(text, false))).await
                    })
                    .await;
                match prepared {
                    Err(e) => Err(format!("Couldn't add the plugin: {e}")),
                    Ok(prepared) => {
                        let request = plugins::add_request(&prepared);
                        let asked = marv_tools::Approver::approve(&TuiApprover(self.activity.clone()), request).await;
                        if asked == marv_tools::Decision::Yes {
                            plugins::install(&self.config_dir, prepared).await
                        } else {
                            Ok(format!("Not installed: {}.", prepared.name()))
                        }
                    }
                }
            }
            other => {
                let say = |text: String| self.emit(system(text, false));
                plugins::run(&self.config_dir, &other, &self.root, &say).await
            }
        };
        match result {
            Ok(text) => self.emit(UiEvent::Message(view::Message { markdown: true, ..message(Role::System, text) })),
            Err(text) => self.emit(system(text, true)),
        }
    }

    /// /mcp add: look the source up (all fetching happens here, before the approval), ask once with the exact entry,
    /// write that entry to ~/.marv/mcp.json, and start it. Nothing fetched after the yes changes what runs: the file
    /// gets the JSON the approval showed, parsed back.
    async fn add_mcp(&self, args: &str) {
        let options = match parse_add_args(args) {
            Ok(options) => options,
            Err(e) => return self.emit(system(e, true)),
        };
        let label = format!("Looking up {}…", printable(&options.source));
        let outcome = self
            .busy_with(label, async |cancel: CancellationToken| {
                let looked_up = self.look_up_and_ask(&options, &cancel).await;
                looked_up.unwrap_or_else(|e| {
                    // Esc: the lookup's error is the stop, not the source's fault.
                    AddOutcome::Failed(if cancel.is_cancelled() {
                        NOT_ADDED.into()
                    } else {
                        format!("Couldn't add the server: {e}")
                    })
                })
            })
            .await;
        let (name, entry) = match outcome {
            AddOutcome::Failed(text) => return self.emit(system(text, true)),
            AddOutcome::Choices(choices) => {
                let list: Vec<String> = choices.iter().map(|c| format!("- `{}`", printable(c))).collect();
                let text = format!("That README names several servers. Add one with:\n\n{}", list.join("\n"));
                return self.emit(UiEvent::Message(view::Message { markdown: true, ..message(Role::System, text) }));
            }
            AddOutcome::Declined(name) => return self.emit(system(format!("Not added: {name}."), false)),
            AddOutcome::Added(name, entry) => (name, entry),
        };
        // Loaded exactly as at startup, so ${VAR}s are filled in the same way.
        let mut env = self.env.clone();
        env.insert("MARV_PROJECT_DIR".into(), self.root.to_string_lossy().into_owned());
        let loaded = marv_mcp::config::parse_mcp_servers(&[(name.clone(), entry)], &env);
        let Some(server) = loaded.servers.into_iter().next() else {
            let prefix = format!("\"{name}\" in mcpServers: ");
            let why = loaded.problems.first().map_or("it couldn't be loaded", |p| p.strip_prefix(&prefix).unwrap_or(p));
            let text =
                format!("Added {name} to ~/.marv/mcp.json, but didn't start it: {why}. Set it in your shell and restart Marv.");
            return self.emit(system(text, true));
        };
        let Some(mcp) = &self.mcp else {
            return self.emit(system(format!("Added {name} to ~/.marv/mcp.json. Restart Marv to start it."), false));
        };
        self.emit(system(format!("Starting {name}…"), false));
        match mcp.add(server).await {
            Ok(status) => {
                let (text, is_error) = added_notice(&status);
                self.emit(system(text, is_error));
            }
            Err(e) => self.emit(system(
                format!("Added {name} to ~/.marv/mcp.json, but didn't start it now: {e} It starts when you restart Marv."),
                true,
            )),
        }
    }

    /// /mcp add's lookup, its checks and its question; on a yes, the entry written.
    async fn look_up_and_ask(
        &self,
        options: &marv_mcp::install::AddOptions,
        cancel: &CancellationToken,
    ) -> Result<AddOutcome, String> {
        let deps = (self.mcp_deps)(cancel.clone());
        let proposal = match resolve_add(options, &*deps).await.map_err(|e| e.to_string())? {
            Resolved::Choices(c) => return Ok(AddOutcome::Choices(c.choices)),
            Resolved::Proposal(p) => p,
        };
        let name = proposal.name.clone();
        let status = self.mcp.as_ref().map(|m| m.status()).unwrap_or_default();
        // Removed in this conversation: its tools stay listed until /clear, so it can't come back yet (McpManager::add).
        if status.iter().any(|s| s.name == name && s.state == McpState::Removed) {
            return Err(format!(
                "\"{name}\" was removed in this conversation and its tools stay listed until the next one: /clear first, or pick another --name."
            ));
        }
        if personal_server_names(&self.config_dir).contains(&name) {
            return Err(format!(
                "You already have a server named \"{name}\": pick another with --name, or /mcp remove {name} first."
            ));
        }
        // A project server with that name is running (or waiting for trust) under it: McpManager::add can't start a
        // second one, and replacing it mid-conversation would swap the tools under the model. Another name is simpler.
        if status.iter().any(|s| s.name == name && s.source == marv_mcp::config::ServerSource::Project) {
            return Err(format!("This project has a server named \"{name}\": pick another with --name."));
        }
        if cancel.is_cancelled() {
            return Ok(AddOutcome::Failed(NOT_ADDED.into()));
        }
        let (approval, json) = approval_for(&proposal, &|v| self.env.contains_key(v))?;
        let request = marv_session::mcp_install::add_request(&approval);
        let asked = marv_tools::Approver::approve(&TuiApprover(self.activity.clone()), request).await;
        if asked != marv_tools::Decision::Yes {
            return Ok(AddOutcome::Declined(name));
        }
        let entry: Value = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        add_personal_server(&self.config_dir, &name, entry.clone()).await.map_err(|e| e.to_string())?;
        Ok(AddOutcome::Added(name, entry))
    }

    /// /mcp search: the MCP Registry's latest, active entries.
    async fn find_mcp(&self, words: &str) {
        let found = self
            .busy_with("Searching the MCP Registry…".into(), async |cancel: CancellationToken| {
                let deps = (self.mcp_deps)(cancel);
                marv_mcp::install::registry::search_registry(words, &*deps).await
            })
            .await;
        match found {
            Ok(hits) => {
                let text = marv_mcp::install::registry::search_text(words, &hits);
                self.emit(UiEvent::Message(view::Message { markdown: true, ..message(Role::System, text) }));
            }
            Err(e) => self.emit(system(format!("Couldn't search the MCP Registry: {e}"), true)),
        }
    }

    /// /plan: the Marv plan from its server (`crate::plan`), or its billing page opened (the link shown either way).
    async fn show_plan(&self, manage: bool) {
        let ctx = crate::plan::Ctx::new(&self.env, &self.config_dir);
        if manage {
            let url = self.busy_with("Asking for the billing page…".into(), async |_| crate::plan::portal_url(&ctx).await).await;
            return match url {
                Ok(url) => {
                    self.emit(system(format!("Manage your Marv plan at:\n{}", printable(url.as_str())), false));
                    (self.open_url)(url);
                }
                Err(e) => self.emit(system(e, true)),
            };
        }
        let (text, is_error) = self.busy_with("Checking your Marv plan…".into(), async |_| crate::plan::status(&ctx).await).await;
        self.emit(system(text, is_error));
    }

    /// /mcp remove: one of your servers out of ~/.marv/mcp.json, and stopped. No approval: the user typed it, and it
    /// takes capability away.
    async fn remove_mcp(&self, name: &str) {
        let status = self.mcp.as_ref().map(|m| m.status()).unwrap_or_default();
        if !personal_server_names(&self.config_dir).iter().any(|n| n == name) {
            let project = status.iter().any(|s| s.name == name && s.source == marv_mcp::config::ServerSource::Project);
            let text = if project {
                format!("\"{name}\" is this project's server: remove it from .mcp.json.")
            } else {
                format!("You have no server named \"{name}\" in ~/.marv/mcp.json (/mcp lists them).")
            };
            return self.emit(system(text, true));
        }
        if let Err(e) = remove_personal_server(&self.config_dir, name).await {
            return self.emit(system(e.to_string(), true));
        }
        let running = status
            .iter()
            .any(|s| s.name == name && s.source == marv_mcp::config::ServerSource::Personal && s.state != McpState::Removed);
        if running && let Some(mcp) = &self.mcp {
            let _ = mcp.remove(name).await;
        }
        let stopped = if running { " and stopped it. Its tools stay listed (failing) until /clear or a restart." } else { "." };
        self.emit(system(format!("Removed {name} from ~/.marv/mcp.json{stopped}"), false));
    }

    /// /mcp login: not a turn (the prompt stays free, and a running turn keeps its tools). The browser opens where it
    /// can; the link is shown either way, with the paste fallback for a browser on another machine. Tokens are never
    /// shown.
    async fn login_mcp(&self, name: &str) {
        let Some(mcp) = &self.mcp else { return };
        let (tx, open, server) = (self.activity.tx.clone(), self.open_url.clone(), name.to_string());
        let authorize: Authorize = Arc::new(move |url| {
            let text = format!(
                "Log in to {server} at {}: opening your browser… If it doesn't open, open this link and, if your browser then shows an error page, paste its address here:\n{url}",
                url_host(url.as_str())
            );
            let _ = tx.send(system(text, false));
            open(url);
        });
        let login = match mcp.login(name, authorize) {
            Ok(login) => login,
            Err(e) => return self.emit(system(e.to_string(), true)),
        };
        let id = self.next_login.fetch_add(1, Ordering::SeqCst);
        *self.pending_login.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(PendingLogin { id, server: name.to_string(), paste: login.paste });
        self.told_needs_login.lock().unwrap_or_else(|e| e.into_inner()).insert(name.to_string());
        match login.done.await {
            Ok(Ok(status)) => {
                if status.state == McpState::Connected {
                    self.told_needs_login.lock().unwrap_or_else(|e| e.into_inner()).remove(name);
                }
                let (text, is_error) = login_result(&status);
                self.emit(system(text, is_error));
            }
            Ok(Err(e)) => self.emit(system(format!("{name}: not logged in: {e}"), true)),
            Err(_) => self.emit(system(format!("{name}: not logged in: the login stopped"), true)),
        }
        let mut pending = self.pending_login.lock().unwrap_or_else(|e| e.into_inner());
        if pending.as_ref().is_some_and(|p| p.id == id) {
            *pending = None;
        }
    }

    /// A pasted callback address: shown as "(login callback)", handed to the waiting login.
    fn paste_callback(&self, text: &str) {
        self.emit(UiEvent::Message(message(Role::User, "(login callback)")));
        let mut pending = self.pending_login.lock().unwrap_or_else(|e| e.into_inner());
        let Some(login) = pending.as_mut() else {
            drop(pending);
            let text = "No login is waiting for that address (/mcp login <server> starts one). It wasn't sent to the model.";
            return self.emit(system(text, true));
        };
        let check = (login.paste)(text);
        let server = login.server.clone();
        drop(pending);
        match check {
            CallbackCheck::Ok { .. } => self.emit(system(format!("Got it: finishing the login to {server}…"), false)),
            CallbackCheck::Refused { why } if why == "state" || why == "path" => self.emit(system(
                "That address isn't from this login: paste the address the browser ended up on after the latest /mcp login.",
                true,
            )),
            CallbackCheck::Refused { why } if why == "used" => self.emit(system("This login already has its callback.", true)),
            // An error= callback: the login's `done` fails with the reason, and login_mcp says so.
            CallbackCheck::Refused { .. } => {}
        }
    }

    /// /mcp logout: revoke where the server can, forget the login.
    async fn logout_mcp(&self, name: &str) {
        let Some(mcp) = &self.mcp else { return };
        self.told_needs_login.lock().unwrap_or_else(|e| e.into_inner()).insert(name.to_string());
        match mcp.logout(name).await {
            Ok(revoked) => self.emit(system(logout_text(name, revoked), false)),
            Err(e) => self.emit(system(e.to_string(), true)),
        }
    }

    /// The facts a command may read, then its action.
    fn command_action(&self, line: &str) -> CommandAction {
        let config = self.config();
        let usage = self.session.usage();
        let mcp_status = self.mcp.as_ref().map(|m| m.status()).unwrap_or_default();
        // The project's checks for /checks, read when it runs (a check can be added at any time); other commands skip
        // the disk.
        let wants_checks = line.trim().strip_prefix("/checks").is_some_and(|r| r.is_empty() || r.starts_with(' '));
        let (checks, check_problems) =
            if wants_checks { marv_session::checks::load_checks(&self.root) } else { (Vec::new(), Vec::new()) };
        let last_checks = self.last_checks.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let trajectories_path = self.trajectories_dir.as_ref().map(|d| shorten_home(d, &self.home));
        let processes = self.session.processes();
        let checkpoint_problem = self.session.checkpoint_problem();
        let permissions = self.session.permissions();
        let wants_diagnostics = line.trim().strip_prefix("/diagnostics").is_some_and(|r| r.trim().is_empty());
        let diagnostics = wants_diagnostics.then(|| self.session.diagnostics_info());
        let mesh = self.session.mesh().map(|mesh| {
            let inbox = marv_mesh::ReceptacleName::inbox(&marv_session::mesh::parent_id());
            commands::MeshStatus {
                name: self.mesh_name.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                wired: mesh
                    .table()
                    .all()
                    .iter()
                    .filter(|w| w.to == inbox && w.mode == marv_mesh::WireMode::Send)
                    .map(|w| format!("{} -> {}", w.from, w.to))
                    .collect(),
            }
        });
        let style = self.session.style();
        let subagents = self.session.subagents();
        let ctx = CommandContext {
            config: &config,
            config_path: shorten_home(&self.store.path, &self.home),
            skills: &self.skills,
            agents: &self.agents,
            agent_problems: &self.agent_problems,
            skill_problems: &self.skill_problems,
            styles: self.session.styles(),
            style: &style,
            mcp: Some((&mcp_status, &self.mcp_problems)),
            trajectories_path,
            usage: Some((&usage.totals, usage.last.as_ref(), usage.context_length)),
            checks: Some((&checks, &check_problems, last_checks.as_ref())),
            checkpoints: Some(&checkpoint_problem),
            hidden_path_folders: &self.hidden_path_folders,
            sandbox_available: self.sandbox_available,
            processes: self.session.processes_offered().then_some(&processes[..]),
            mesh: mesh.as_ref(),
            permissions: Some(&permissions),
            diagnostics: diagnostics.as_ref(),
            subagents: &subagents,
        };
        commands::run_command(line, &ctx)
    }
}

/// What `/diagnostics clear` (#187) says when it's done.
fn cleared_notice(cleared: Result<Option<u64>, String>) -> UiEvent {
    let (text, is_error) = match cleared {
        Ok(Some(bytes)) => {
            (format!("Deleted this project's check cache ({}).", marv_session::diagnostics::cache::human_size(bytes)), false)
        }
        Ok(None) => ("This project has no check cache.".to_string(), false),
        Err(e) => (format!("Couldn't delete this project's check cache: {}", printable(&e)), true),
    };
    system(text, is_error)
}

/// The palette's settings (#44) from the settings table, with their values in `config`.
pub fn setting_infos(config: &Config) -> Vec<SettingInfo> {
    commands::settings()
        .iter()
        .map(|s| SettingInfo {
            name: s.name.into(),
            value: s.value(config),
            description: s.description().into(),
            action: match s.choice(config) {
                commands::SettingChoice::Run(line) => SettingAction::Run(line),
                commands::SettingChoice::Prefill(text) => SettingAction::Prefill(text),
            },
            while_busy: s.while_busy(),
        })
        .collect()
}

/// The handle the App holds: every method returns at once; results come back as events.
pub struct Port(pub Arc<Bridge>);

impl SessionPort for Port {
    fn commands(&self) -> Vec<CommandInfo> {
        let b = &self.0;
        // The `/` menu and the ctrl+k palette are both built from this list (#44).
        let mut menu: Vec<CommandInfo> = commands::commands()
            .iter()
            .map(|c| CommandInfo { while_busy: c.while_busy, ..CommandInfo::new(c.name, c.description) })
            .chain(b.skills.iter().map(|s| CommandInfo {
                kind: CommandKind::Skill,
                ..CommandInfo::new(s.skill.name.clone(), s.skill.description.clone())
            }))
            .collect();
        // Server names after "/mcp login " and "/mcp logout ".
        for name in b.mcp.as_ref().map(|m| m.loginable()).unwrap_or_default() {
            menu.push(CommandInfo::new(format!("mcp login {name}"), format!("Log in to {name} (OAuth, in your browser)")));
            menu.push(CommandInfo::new(format!("mcp logout {name}"), format!("Forget {name}'s login")));
        }
        menu
    }

    fn settings(&self) -> Vec<SettingInfo> {
        setting_infos(&self.0.config())
    }

    fn send(&self, text: String) {
        self.send_images(text, Vec::new());
    }

    /// #175: the images on the prompt's chips, plus any image file the person typed the path of (a typed path is
    /// theirs, like a pasted one), read here.
    fn send_images(&self, text: String, mut images: Vec<marv_core::ImagePart>) {
        for path in typed_image_paths(&text, &self.0.root) {
            match marv_session::images::read_file(&path) {
                Ok(image) if !images.iter().any(|i| i.sha256 == image.sha256) => images.push(image),
                Ok(_) => {}
                Err(e) => self.0.emit(system(e, true)),
            }
        }
        self.0.run_turn(text, None, images);
    }

    fn attach_image(&self, source: view::ImageSource) {
        self.0.attach_image(source);
    }

    /// "Send now" (Alt+Enter): into the running turn, at its next step. No turn to take it (it just ended): queued,
    /// as Enter would have (#184).
    fn send_now(&self, text: String) {
        self.0.radio_wake_limit.lock().unwrap_or_else(|e| e.into_inner()).person_typed();
        if self.0.session.send_now(&text).is_err() {
            self.0.queue(text);
        }
    }

    fn queue(&self, text: String) {
        self.0.queue(text);
    }

    fn unqueue_last(&self) -> Option<String> {
        self.0.unqueue(true)
    }

    fn take_queued(&self) -> Option<String> {
        self.0.unqueue(false)
    }

    fn run_command(&self, line: String) {
        self.0.stop_suggesting();
        let bridge = self.0.clone();
        let action = bridge.command_action(&line);
        tokio::spawn(async move { bridge.apply(&line, action).await });
    }

    fn answer(&self, id: ApprovalId, d: view::Decision) {
        self.0.activity.answer(id.0, d);
    }

    fn stop_suggesting(&self) {
        self.0.stop_suggesting();
    }

    /// #306: the cached list at once; a new one (off the async threads) when there's none or it's old.
    fn list_mentions(&self) {
        let b = &self.0;
        let mut cache = b.mention_paths.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(list) = &cache.list {
            b.emit(UiEvent::MentionPaths(list.clone()));
        }
        // A folder added or gone since (#307) lists again at once.
        let added = b.session.added_dirs();
        let fresh = cache.at.is_some_and(|at| at.elapsed() < MENTION_PATHS_FRESH) && cache.added == added;
        if fresh || cache.listing {
            return;
        }
        cache.listing = true;
        let (bridge, root, home, cache) = (self.0.clone(), b.root.clone(), b.home.clone(), b.mention_paths.clone());
        tokio::spawn(async move {
            let dirs = added.clone();
            let list = tokio::task::spawn_blocking(move || {
                let mut list = marv_session::mentions::list_mention_paths(&root);
                list.extend(marv_session::mentions::list_added_paths(&dirs, &home));
                list
            })
            .await;
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            held.listing = false;
            if let Ok(list) = list {
                let list = Arc::new(list);
                held.list = Some(list.clone());
                held.added = added;
                held.at = Some(std::time::Instant::now());
                bridge.emit(UiEvent::MentionPaths(list));
            }
        });
    }

    fn abort(&self) {
        self.0.stop_suggesting();
        self.0.session.interrupt();
        if let Some(work) = self.0.busy_work.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            work.cancel();
        }
    }

    fn is_login_callback(&self, text: &str) -> bool {
        marv_mcp::oauth::is_callback(text)
    }

    fn keyboard_held(&self, held: bool) {
        self.0.activity.set_held(held);
    }

    fn focus(&self, focused: bool) {
        if let Some(notifier) = &self.0.notifier {
            notifier.set_focus(focused);
        }
    }

    fn touched(&self) {
        if let Some(notifier) = &self.0.notifier {
            notifier.touched();
        }
    }

    /// The processes view (ctrl+p): every process, and the selected one's last lines of output.
    fn load_processes(&self, output_of: Option<String>) {
        let b = &self.0;
        let now = marv_tools::process::now_ms();
        let list = b.session.processes();
        let rows = list
            .iter()
            .map(|p| view::ProcessRow {
                name: p.name.clone(),
                command: p.command.clone(),
                status: marv_tools::process::process_status(p, now),
                running: p.state == marv_tools::ProcessState::Running,
            })
            .collect::<Vec<_>>();
        let name = output_of.or_else(|| rows.first().map(|r| r.name.clone()));
        let output = name.and_then(|n| {
            let text = b.session.process_logs(&n, marv_tui::ui::process_panel::OUTPUT_ROWS).ok()?;
            Some((n, text))
        });
        b.emit(UiEvent::Processes(view::ProcessesView { rows, output }));
        // The count on the status bar follows a process that exited on its own.
        b.emit(UiEvent::StatusInfo(b.status_info()));
    }

    /// The processes view's stop: what `/processes stop <name>` does (its message, the status bar's count).
    fn stop_process(&self, name: String) {
        self.run_command(format!("/processes stop {name}"));
    }

    fn login_callback(&self, text: &str) -> bool {
        if !marv_mcp::oauth::is_callback(text) {
            return false;
        }
        self.0.paste_callback(text.trim());
        true
    }

    fn load_models(&self, provider: ProviderId) {
        let b = &self.0;
        let kind = provider_kind(&provider);
        // #278: the GGUF files in the usual places; any other path can be typed.
        if provider == ProviderId::LlamaCpp {
            let files = marv_session::local_model::gguf_files(&b.env);
            let models = files
                .into_iter()
                .map(|id| marv_provider::ModelInfo { id, local: true, tools: Some(true), ..Default::default() })
                .map(model_info)
                .collect();
            let _ = b.activity.tx.send(UiEvent::Models(Ok(models)));
            return;
        }
        // #275: a custom provider's list, from its endpoint with its key and headers (or the config's list).
        if let ProviderId::Custom(name) = &provider {
            let entry = b.file().and_then(|f| f.providers?.get(name).cloned());
            let endpoint = entry.map(|entry| marv_session::providers::endpoint(name, &entry, &b.env));
            let tx = b.activity.tx.clone();
            tokio::spawn(async move {
                let result = match endpoint {
                    Some(endpoint) => marv_provider::endpoint::list_models(&reqwest::Client::new(), &endpoint).await,
                    None => Err("It isn't in ~/.marv/config.json's \"providers\" any more.".into()),
                };
                let _ = tx.send(UiEvent::Models(result.map(|list| list.into_iter().map(model_info).collect())));
            });
            return;
        }
        // A custom endpoint (baseUrl) only applies to the provider it was saved with.
        let file = b.file();
        let base_url = file.as_ref().filter(|f| f.provider == Some(kind)).and_then(|f| f.base_url.clone());
        let config = resolve_config(Some(&FileConfig { provider: Some(kind), base_url, ..FileConfig::default() }), &b.env);
        let models = if kind == ProviderKind::ChatGpt {
            // #159: the signed-in account's models, with its token.
            let store = auth_store(&config, &b.config_dir);
            Box::pin(async move {
                marv_provider::chatgpt::list_models(&marv_provider::chatgpt::ChatGptCredentials {
                    store,
                    endpoints: Default::default(),
                })
                .await
            })
        } else if kind == ProviderKind::Anthropic {
            // #276: the models the key can use, when there is one already (ANTHROPIC_API_KEY, or saved); setup asks for
            // the key after the model, so a first setup lists Marv's own table.
            let key = config.api_key.clone().or_else(|| file.as_ref().and_then(|f| f.key_for(kind)).map(str::to_string));
            Box::pin(async move { marv_provider::models::list_models(kind, "", key.as_deref()).await })
        } else {
            (b.load_models)(kind, config.base_url)
        };
        // On the Marv plan's key, only the plan's models (its guardrail refuses others): OPENROUTER_API_KEY, else the
        // saved key.
        let allowed = if kind == ProviderKind::OpenRouter {
            let key = b
                .env
                .get("OPENROUTER_API_KEY")
                .cloned()
                .filter(|k| !k.trim().is_empty())
                .or_else(|| file.as_ref().and_then(|f| f.api_key.clone()));
            crate::plan::menu_models(&b.config_dir, key.as_deref())
        } else {
            Vec::new()
        };
        let tx = b.activity.tx.clone();
        tokio::spawn(async move {
            let result = models
                .await
                .map(|list| list.into_iter().filter(|m| allowed.is_empty() || allowed.contains(&m.id)).map(model_info).collect());
            let _ = tx.send(UiEvent::Models(result));
        });
    }

    fn complete_setup(&self, answer: SetupAnswer) {
        let b = &self.0;
        let next = setup_file(b.file().as_ref(), &answer);
        // The picker saves the default: a session's own model (`-m`, `/model <id>`) gives way to it.
        *b.model.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let label = provider_label(&answer.provider);
        b.save_config(next, format!("Saved to {} · {label} · {}", shorten_home(&b.store.path, &b.home), answer.model));
    }

    fn sign_in(&self, _provider: ProviderId, target: view::SignInTarget) {
        let b = self.0.clone();
        let cancel = CancellationToken::new();
        if let Some(old) = b.sign_in.lock().unwrap_or_else(|e| e.into_inner()).replace(cancel.clone()) {
            old.cancel();
        }
        let store = auth_store(&b.config(), &b.config_dir);
        tokio::spawn(async move {
            let target = match target {
                view::SignInTarget::Current => marv_provider::chatgpt::SignInTarget::Current,
                view::SignInTarget::Account(id) => marv_provider::chatgpt::SignInTarget::Account(id),
                view::SignInTarget::New => marv_provider::chatgpt::SignInTarget::New,
            };
            let done = match marv_provider::chatgpt::start_sign_in(store, Default::default(), target).await {
                Ok(sign_in) => {
                    // Shown without the id_token_hint (a token); the browser gets the whole address.
                    b.emit(UiEvent::SignIn(view::SignInProgress::Started { url: sign_in.shown_url().to_string() }));
                    if let Ok(url) = sign_in.url().parse() {
                        (b.open_url)(url);
                    }
                    sign_in.finish(cancel).await.map(|a| a.email.unwrap_or_else(|| "your ChatGPT account".into()))
                }
                Err(why) => Err(why),
            };
            b.emit(UiEvent::SignIn(view::SignInProgress::Done(done)));
        });
    }

    fn use_account(&self, _provider: ProviderId, id: String) {
        let b = self.0.clone();
        let store = auth_store(&b.config(), &b.config_dir);
        tokio::spawn(async move {
            let done = store.activate(&id).await.map(|a| a.label());
            b.emit(UiEvent::SignIn(view::SignInProgress::Done(done)));
        });
    }

    fn cancel_sign_in(&self) {
        if let Some(cancel) = self.0.sign_in.lock().unwrap_or_else(|e| e.into_inner()).take() {
            cancel.cancel();
        }
    }

    fn sign_out(&self, _provider: ProviderId) {
        let b = self.0.clone();
        let store = auth_store(&b.config(), &b.config_dir);
        tokio::spawn(async move {
            let text = match marv_provider::chatgpt::sign_out(&store, &Default::default()).await {
                Ok(true) => "Signed out of ChatGPT.".to_string(),
                Ok(false) => {
                    "Signed out of ChatGPT here; OpenAI didn't confirm it, so you can also disconnect Marv in ChatGPT's settings."
                        .into()
                }
                Err(why) => format!("Couldn't sign out of ChatGPT: {why}"),
            };
            b.emit(system(text, false));
        });
    }

    fn rewind(&self, turn: u32, kind: view::RewindKind) {
        self.0.rewind_to(turn, kind);
    }

    fn resume(&self, id: Option<String>) {
        let bridge = self.0.clone();
        tokio::spawn(async move {
            // Never into a running turn: its reply would land in the other conversation, and be saved there.
            if bridge.activity.busy.load(Ordering::SeqCst) || bridge.session.busy() {
                return bridge.emit(system(WORKING, true));
            }
            let target = id.map_or(ResumeTarget::Latest, ResumeTarget::Id);
            match bridge.session.resume(target).await {
                Ok(Some(resumed)) => {
                    bridge.show_resumed(resumed);
                    bridge.show_hooks();
                    bridge.report_session().await;
                }
                Ok(None) => bridge.emit(system("That session couldn't be loaded.", true)),
                Err(e) if bridge.session.busy() => bridge.emit(system(format!("{WORKING} ({e})"), true)),
                Err(e) => bridge.emit(system(format!("That session couldn't be loaded: {e}."), true)),
            }
        });
    }

    fn flush(&self) -> BoxFuture<'static, ()> {
        // The App is on its way out: nothing new may start (a mesh wake, queued input).
        self.0.close_mesh();
        let session = self.0.session.clone();
        Box::pin(async move { session.flush().await })
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Startup
// ---------------------------------------------------------------------------------------------------------------------

/// Runs the interactive session. `resume`: `Some(true)` for -c (latest), `Some(false)` for -r (pick).
/// Pre-approved scopes (#98): the config's "approve" and this run's --approve, merged and deduped, seeded as
/// "always" for the session through the session's own path (so must_ask and taint still win; a subagent inherits
/// neither). An unknown name is a problem for the startup notice, never a silent approval.
/// The config's names are checked like --approve's (#82): an unknown one is dropped with a problem, the rest kept.
pub fn merge_pre_approved(from_config: Vec<String>, from_cli: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut names, mut problems) = marv_session::approvals::known_names(&from_config, "\"approve\" in your config");
    let (cli, cli_problems) = marv_session::approvals::known_names(from_cli, "--approve");
    problems.extend(cli_problems);
    for name in cli {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    (names, problems)
}

/// Extra writable sandbox folders (#98): resolved once here (refused entries are problems, never mounts).
pub fn resolve_writable(config: &[String], home: &Path, root: &Path, config_dir: &Path) -> (Vec<PathBuf>, Vec<String>) {
    let runtime = marv_sandbox::runtime_paths(&marv_sandbox::runtime_env());
    marv_sandbox::resolve_writable(config, home, root, &runtime, Some(config_dir))
}

pub async fn run(
    resume: Option<bool>,
    approve: Vec<String>,
    add_dir: Vec<String>,
    model: Option<String>,
    local_model: Option<String>,
    quit: crate::signals::Quit,
) -> anyhow::Result<i32> {
    // The real environment only (docs/SECURITY.md): never a project's .env.
    let mut env: Env = std::env::vars().collect();
    // #278: `--local-model`: llama.cpp with that file for this run (the config file isn't changed).
    // It picks the model too, so `-m` gives way to it.
    let model = if local_model.is_some() { None } else { model };
    if let Some(model) = local_model {
        env.insert("MARV_LOCAL_MODEL".into(), model);
    }
    let home = home_dir();
    // The project is wherever Marv was started; the tools can't reach outside it.
    let cwd = std::env::current_dir()?;
    let root = std::fs::canonicalize(&cwd).unwrap_or(cwd);
    let config_dir = default_config_dir(&env, &home);
    // The project's instructions, skills and agent types are the person's only once they trusted exactly these files
    // here (docs/SECURITY.md): a cloned repository's are quoted as its data, and its skills and agents aren't loaded.
    // Each file is read once and hashed as read (`load_project`).
    let read = load_project(&root, &home, &config_dir, true, true, None);
    let (project_files, project_trust, nested_trust) = (read.files, read.status, read.nested);
    let instructions = read.instructions;
    let instruction_problems = read.instruction_problems;
    let (skills, skill_problems) = (read.skills, read.skill_problems);
    let (agents, agent_problems) = (read.agents, read.agent_problems);
    let (styles, style_problems) = (read.styles, read.style_problems);
    // MCP servers start now, in the background; the first request waits for them.
    let (mcp, mcp_problems) = start_mcp(&root, &home, &config_dir, &env);
    let paths = memory_paths(&config_dir, &root);
    let memories = load_memory(&paths).await.unwrap_or_default();

    // Marv was called Ekko: carry its config over (only for the default location).
    if !env.contains_key("MARV_CONFIG_DIR") {
        let _ = migrate_legacy_config(&home);
    }
    let store = ConfigStore::new(&config_dir);
    let file = match store.load() {
        Ok(file) => file,
        Err(e) => {
            eprintln!("{}\n\nFix the file, or delete it to run setup again.", printable(&e.to_string()));
            return Ok(1);
        }
    };
    let config = with_model(resolve_config(file.as_ref(), &env), model.as_deref());
    // Pre-approved scopes (#98) and the writable folders, resolved once (refused ones are problems, not mounts).
    let (pre_approved, mut approval_problems) = merge_pre_approved(config.approve.clone(), &approve);
    let (writable, writable_problems) = resolve_writable(&config.writable, &home, &root, &config_dir);
    approval_problems.extend(writable_problems);
    // #307: the folders this project's sessions work in besides it (saved in Marv's config folder, never a project
    // file), then this run's --add-dir, each checked again; the list as it stands is saved back.
    let added_store = marv_session::added_dirs::AddedDirs::new(&config_dir, &root);
    let here = marv_sandbox::roots::HereRules::new(&root);
    let (added, added_problems) = marv_session::added_dirs::restore(&added_store.read(), &add_dir, &root, &here.rules());
    if added != added_store.read() {
        let _ = added_store.save(&added).await;
    }
    // Where a door's program (gh, herdr) is never taken from: the project and the sandbox's writable folders.
    let door_outside: Vec<PathBuf> =
        std::iter::once(root.clone()).chain(writable.iter().cloned()).chain(added.iter().cloned()).collect();
    // Whether to offer the github tool (#47): decided once, alongside the rest of startup, since the tool list is
    // fixed for the session. gh's yes from the last day answers at once (the first frame waits for this); otherwise gh is
    // asked, at most 2 s (gh auth status asks GitHub; offline it falls back to gh's hosts.yml). gh is
    // never taken from the project or a sandbox-writable folder (only an absolute PATH entry outside them).
    let github_check = {
        let wanted = marv_tools::github::github_wanted(env.get("MARV_GITHUB").map(String::as_str));
        let pairs: Vec<(String, String)> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let outside = door_outside.clone();
        let config_dir = config_dir.clone();
        tokio::spawn(async move {
            wanted && marv_tools::github::github_remembered(pairs, &outside, marv_tools::github::AUTH_CHECK, &config_dir).await
        })
    };
    let hidden = marv_sandbox::home::hidden_path_folders(
        env.get("PATH").map(String::as_str).unwrap_or_default(),
        &home,
        Some(&root),
        &|p| p.is_dir(),
    )
    .iter()
    .map(|dir| shorten_home(dir, &home))
    .collect();
    // In a Herdr pane, Herdr shows what Marv is doing.
    let herdr = herdr_target(&env).map(|target| HerdrReporter::new(target, None));
    // The mesh (v2): this Marv's switchboard, put on the mesh once the TUI can ask for wires (below).
    let (mut mesh, mut mesh_note) = match crate::mesh_cmd::start(&env, &root, &door_outside) {
        // A MARV_RUNTIME_DIR that was refused says why (a symlink on the way, say), rather than the mesh just being off.
        Ok(None) => {
            (None, marv_sandbox::override_refusal_for(&env, Some(&root)).map(|why| (format!("Not on the mesh: {why}"), true)))
        }
        Ok(mesh) => (mesh, None),
        Err(e) => (None, Some((format!("Not on the mesh: {e}"), true))),
    };

    let cut = instructions.as_ref().and_then(|i| i.cut.clone());
    let github = github_check.await.unwrap_or(false);
    let mcp_deps: McpDeps = {
        let env = env.clone();
        Arc::new(move |cancel| Arc::new(marv_session::mcp_install::LiveDeps::new(env.clone(), cancel)) as Arc<dyn ResolveDeps>)
    };
    let open_url: Authorize = {
        let env = env.clone();
        Arc::new(move |url| {
            if marv_mcp::oauth::can_open_browser(&env, std::env::consts::OS) {
                marv_mcp::oauth::open_browser(&url, std::env::consts::OS);
            }
        })
    };
    let (tx, rx) = unbounded_channel();
    let startup = Startup {
        root: root.clone(),
        home: home.clone(),
        config_dir: config_dir.clone(),
        store,
        file,
        env,
        version: env!("CARGO_PKG_VERSION").into(),
        instructions,
        instruction_problems,
        skills,
        skill_problems,
        agents,
        agent_problems,
        styles,
        style_problems,
        project_files,
        project_trust,
        nested_trust,
        memory: Some((paths, memories)),
        mcp: Some(mcp.clone()),
        mcp_problems,
        hidden_path_folders: hidden,
        sandbox_available: marv_sandbox::backend().available(),
        pre_approved,
        writable,
        added,
        added_problems,
        approval_problems,
        github,
        sessions: Some(Arc::new(SessionStore::new(config_dir.join("sessions")))),
        trajectories: Some(Arc::new(TrajectoryStore::new(config_dir.join("trajectories")))),
        herdr: herdr.clone(),
        mesh: mesh.as_ref().map(|m| m.handle.clone()),
        make_provider: Arc::new(|config, info| marv_provider::create_provider(config, info, None)),
        load_models: Arc::new(|kind, base_url| {
            Box::pin(async move { marv_provider::models::list_models(kind, &base_url, None).await })
        }),
        model,
        mcp_deps,
        open_url,
    };
    let notes = tx.clone();
    let bridge = Bridge::start(startup, tx)?;
    bridge.announce(cut.as_ref());
    bridge.watch_mcp();
    // With `mesh.wake` on (#78), a message on a wired inbox starts a turn while Marv is idle.
    bridge.watch_mesh();
    bridge.watch_wakeups();
    // Wires other processes ask for (`marv mesh wire`, another Marv) wait in the same approval queue, for a person.
    if let Some(mesh) = &mut mesh {
        let person = marv_session::mesh::PersonWires {
            inner: Arc::new(TuiApprover(bridge.activity.clone())),
            by: marv_mesh::wire::Approver::Tui,
        };
        mesh_note = Some(match mesh.open_door(Arc::new(person)) {
            Ok(()) => {
                bridge.set_mesh_name(&mesh.name);
                // The radio (#124): there whenever the door is, on only if the user's own config (or /radio on) says.
                bridge.set_radio(mesh.start_radio(bridge.config().mesh_wake));
                (
                    format!(
                        "On the mesh as {} (marv mesh ls; others reach you at peer.{}.agent.parent.inbox).",
                        mesh.name, mesh.name
                    ),
                    false,
                )
            }
            Err(e) => (format!("Not on the mesh: {e}"), true),
        });
    }
    if let Some((text, is_error)) = mesh_note {
        let _ = notes.send(system(printable(&text), is_error));
    }
    match resume {
        // Before the UI, so nothing typed lands in the conversation being swapped out.
        Some(true) => bridge.resume_latest().await,
        Some(false) => bridge.open_picker().await,
        None => {}
    }
    // After `-c`'s resume, which starts its own round: the hooks run once here, not twice.
    bridge.show_hooks();
    bridge.show_update();
    bridge.report_state();
    bridge.report_session().await;

    // The tab would otherwise keep the shell's title: push it, set ours (OSC 0), and pop it back on the way out.
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if tty {
        let _ = write!(std::io::stdout(), "\x1b[22;0t\x1b]0;marv\x07");
        let _ = std::io::stdout().flush();
    }
    let options = bridge.app_options(1200);
    // The App restores the terminal, then awaits `flush()` (the last turn and pending trajectory records).
    // SIGHUP (the terminal closed) or SIGTERM: out as on /exit (#196), and on through the rest of this way out.
    let result = if quit.signal().is_some() {
        // It came during startup: no UI just to leave it (the terminal may be gone), but the session is saved.
        let _ = tokio::time::timeout(marv_tui::app::QUIT_FLUSH_TIMEOUT, Port(bridge.clone()).flush()).await;
        Ok(())
    } else {
        let on_quit = quit.clone();
        let app =
            App::new(Arc::new(Port(bridge.clone())), rx, options).with_quit(Box::pin(async move { on_quit.arrived().await }));
        app.run().await
    };
    if tty {
        let pop = || {
            let _ = write!(std::io::stdout(), "\x1b[23;0t");
            let _ = std::io::stdout().flush();
        };
        // A terminal that's gone fails the write (ignored); one that stopped reading would block it (left behind).
        if quit.signal().is_some() {
            marv_tui::render_options::within(marv_tui::app::QUIT_RESTORE_TIMEOUT, pop);
        } else {
            pop();
        }
    }
    // No wake-up from here on (the App's flush did this already, unless it failed first), then stop a turn still
    // running: its tools mustn't outlive the UI.
    bridge.close_mesh();
    // Subagents too, which commit what they changed in their worktrees. Background processes stop with Marv (#51):
    // SIGTERM, then SIGKILL after 2 s; their sandboxes also die with Marv if it's killed harder (bwrap's
    // --die-with-parent). The user's sessionEnd hooks run.
    let session = bridge.session();
    let hurry = quit.signal().is_some();
    // Let servers shut down cleanly, but don't hang on one that won't.
    let servers = tokio::time::timeout(MCP_CLOSE_TIMEOUT, tokio::spawn(async move { mcp.close().await }));
    let _ = tokio::join!(session.close_on_exit(hurry), servers);
    // Herdr stops showing an agent in this pane; no waiting on a Herdr that doesn't answer.
    if let Some(herdr) = herdr {
        let _ = tokio::time::timeout(HERDR_RELEASE_TIMEOUT, herdr.release()).await;
    }
    // Off the radio with a goodbye (bounded), then off the mesh: the door's socket goes, and the plugs' with the
    // switchboard.
    bridge.leave_radio().await;
    drop(mesh);
    result?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use marv_core::{ChatTurn, ProviderEvent, ToolCall, ToolResult};
    use marv_mesh::herdr::{HerdrSend, HerdrTarget};
    use marv_provider::{EventStream, Provider, StreamOptions};
    use serde_json::Value;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;

    // #98: the TUI's --approve merges with the config's "approve" list; an unknown name is a problem, and the
    // valid ones still stand.
    #[test]
    fn the_tui_merges_config_and_cli_approve_scopes() {
        let (scopes, problems) = merge_pre_approved(vec!["web".into()], &["network".to_string(), "web".to_string()]);
        assert_eq!(scopes, ["web", "network"], "deduped, cli after config");
        assert!(problems.is_empty());
        let (scopes, problems) = merge_pre_approved(vec!["web".into()], &["netwrk".to_string()]);
        assert_eq!(scopes, ["web"], "the typo doesn't reach the session");
        assert!(problems[0].contains("Unknown --approve scope"), "{:?}", problems); // #82 review: the config's own names are checked the same way.
        let (scopes, problems) = merge_pre_approved(vec!["web".into(), "netwrk".into()], &[]);
        assert_eq!(scopes, ["web"]);
        assert!(problems[0].starts_with("\"approve\" in your config: Unknown --approve scope \"netwrk\""), "{problems:?}");
    }

    /// #175: image files a typed message names as paths (`./` relative to the project, quoted or `\ `-escaped, a
    /// trailing comma off) are attached once; a bare name, a name that isn't a file, or isn't an image, isn't.
    #[test]
    fn typed_image_paths_are_found_in_the_message() {
        let root = std::env::temp_dir().join(format!("marv-typed-{}", std::process::id()));
        std::fs::create_dir_all(root.join("shots")).unwrap();
        for name in ["shots/a.png", "my shot.JPG", "notes.txt"] {
            std::fs::write(root.join(name), b"x").unwrap();
        }
        let found = typed_image_paths(
            "compare ./shots/a.png, './my shot.JPG' and ./my\\ shot.JPG with ./gone.png, shots/a.png and ./notes.txt",
            &root,
        );
        assert_eq!(found, [root.join("shots/a.png"), root.join("my shot.JPG")]);
        assert_eq!(resolve_typed_path("file:///tmp/a%20b.png", &root), PathBuf::from("/tmp/a b.png"));
        assert_eq!(resolve_typed_path("\"/x/y z.png\"", &root), PathBuf::from("/x/y z.png"));
        std::fs::remove_dir_all(&root).unwrap();
    }
    use tokio::sync::mpsc::UnboundedReceiver;

    /// Replays one scripted reply per request (Marv's `tests/fake-provider.ts`).
    struct Scripted(Mutex<VecDeque<Vec<ProviderEvent>>>);
    impl Provider for Scripted {
        fn name(&self) -> &str {
            "scripted"
        }
        fn context_length(&self) -> Option<u64> {
            None
        }
        fn stream(&self, _history: &[ChatTurn], _options: StreamOptions) -> EventStream {
            let reply = self.0.lock().unwrap().pop_front().unwrap_or_else(|| vec![ProviderEvent::Done { reason: None }]);
            Box::pin(futures::stream::iter(reply))
        }
    }

    fn say(text: &str) -> Vec<ProviderEvent> {
        vec![ProviderEvent::TextDelta(text.into()), ProviderEvent::Done { reason: Some("stop".into()) }]
    }
    fn write(id: &str, path: &str, content: &str) -> Vec<ProviderEvent> {
        let arguments = serde_json::json!({ "path": path, "content": content }).to_string();
        vec![
            ProviderEvent::ToolCall(ToolCall { id: id.into(), name: "write_file".into(), arguments }),
            ProviderEvent::Done { reason: Some("tool_calls".into()) },
        ]
    }

    /// Records every Herdr request and answers at once.
    #[derive(Default)]
    struct Recorder(Mutex<Vec<Value>>);
    #[async_trait]
    impl HerdrSend for Recorder {
        async fn send(&self, request: &Value, _timeout: Duration) -> bool {
            self.0.lock().unwrap().push(request.clone());
            true
        }
    }
    impl Recorder {
        fn states(&self) -> Vec<String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r["method"] == "pane.report_agent")
                .map(|r| r["params"]["state"].as_str().unwrap_or_default().to_string())
                .collect()
        }
        fn find(&self, f: impl Fn(&Value) -> bool) -> Option<Value> {
            self.0.lock().unwrap().iter().find(|r| f(r)).cloned()
        }
    }

    /// A temp project with notes.txt and a config folder; removed when the test ends.
    struct Dirs {
        base: PathBuf,
        project: PathBuf,
        config: PathBuf,
    }
    impl Dirs {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::SeqCst);
            let base = std::env::temp_dir().join(format!("marv-cli-tui-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let (project, config) = (base.join("home/project"), base.join("config"));
            std::fs::create_dir_all(&project).unwrap();
            std::fs::create_dir_all(&config).unwrap();
            std::fs::write(project.join("notes.txt"), "hi\n").unwrap();
            let project = std::fs::canonicalize(project).unwrap();
            Self { base, project, config }
        }
    }
    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
            // And again when the test's thread ends: the session's background work (the checkpoint store's prune and
            // its `git gc`) can still be running when the test's body ends, and recreated the folder after it was
            // removed (#89). The thread ends after its runtime has shut down and killed that work.
            AT_TEST_END.with(|later| later.borrow_mut().push(RemoveOnDrop(self.base.clone())));
        }
    }

    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    thread_local! {
        // Dropped when the test's thread ends (libtest gives each test its own thread), passed or panicked.
        static AT_TEST_END: std::cell::RefCell<Vec<RemoveOnDrop>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Ollama with yolo off: every change asks.
    fn asks() -> FileConfig {
        FileConfig {
            provider: Some(ProviderKind::Ollama),
            model: Some("qwen3.5:9b".into()),
            yolo: Some(false),
            diagnostics: Some(DiagnosticsSetting::All(false)),
            checks: Some(false),
            // A suggestion is one more request after each turn: off, so each test's scripted replies stay its turns'.
            suggestions: Some(false),
            ..FileConfig::default()
        }
    }

    fn startup(dirs: &Dirs, file: Option<FileConfig>, replies: Vec<Vec<ProviderEvent>>, herdr: Option<HerdrReporter>) -> Startup {
        let provider: Arc<dyn Provider> = Arc::new(Scripted(Mutex::new(replies.into())));
        Startup {
            root: dirs.project.clone(),
            home: dirs.base.join("home"),
            config_dir: dirs.config.clone(),
            store: ConfigStore::new(&dirs.config),
            file,
            env: Env::new(),
            version: "9.9.9".into(),
            instructions: None,
            instruction_problems: Vec::new(),
            skills: Vec::new(),
            skill_problems: Vec::new(),
            agents: vec![marv_session::agents::general_purpose()],
            agent_problems: Vec::new(),
            styles: marv_session::styles::builtin_styles(),
            style_problems: Vec::new(),
            project_files: ProjectFiles::default(),
            project_trust: TrustStatus::Nothing,
            nested_trust: Arc::default(),
            memory: Some((memory_paths(&dirs.config, &dirs.project), Memories::default())),
            mcp: None,
            mcp_problems: Vec::new(),
            hidden_path_folders: Vec::new(),
            sandbox_available: false,
            pre_approved: Vec::new(),
            writable: Vec::new(),
            added: Vec::new(),
            added_problems: Vec::new(),
            approval_problems: Vec::new(),
            github: false,
            sessions: Some(Arc::new(SessionStore::new(dirs.config.join("sessions")))),
            trajectories: None,
            herdr,
            mesh: None,
            make_provider: Arc::new(move |_, _| provider.clone()),
            load_models: Arc::new(|_, _| {
                Box::pin(async {
                    Ok(vec![marv_provider::ModelInfo { id: "qwen3.5:9b".into(), local: true, ..Default::default() }])
                })
            }),
            model: None,
            mcp_deps: Arc::new(|_| panic!("no network in tests")),
            open_url: Arc::new(|_| panic!("no browser in tests")),
        }
    }

    /// The next event, or a panic after a while.
    async fn next(rx: &mut UnboundedReceiver<UiEvent>) -> UiEvent {
        tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.expect("an event in time").expect("the channel open")
    }

    /// Events until (and including) the first one `stop` matches.
    async fn until(rx: &mut UnboundedReceiver<UiEvent>, stop: impl Fn(&UiEvent) -> bool) -> Vec<UiEvent> {
        let mut seen = Vec::new();
        loop {
            let event = next(rx).await;
            let done = stop(&event);
            seen.push(event);
            if done {
                return seen;
            }
        }
    }

    fn texts(events: &[UiEvent]) -> Vec<String> {
        events.iter().filter_map(|e| if let UiEvent::Message(m) = e { Some(m.text.clone()) } else { None }).collect()
    }

    // Marv tests/app.test.tsx "/undo" (#16): the project is a temp git repository; turns write notes.txt.
    mod undo {
        use super::*;

        pub(super) fn repo(dirs: &Dirs) {
            for args in [
                &["init", "-q", "-b", "main"][..],
                &["add", "-A"],
                &["-c", "user.email=t@t", "-c", "user.name=t", "-c", "commit.gpgSign=false", "commit", "-q", "-m", "first"],
            ] {
                std::process::Command::new("git").args(args).current_dir(&dirs.project).output().unwrap();
            }
        }

        /// One reply that reads `path`, then writes it: the edit tools change an existing file only once it's read.
        pub(super) fn read_and_write(path: &str, content: &str) -> Vec<ProviderEvent> {
            let mut reply = write("w", path, content);
            let arguments = serde_json::json!({ "path": path }).to_string();
            reply.insert(0, ProviderEvent::ToolCall(ToolCall { id: "r".into(), name: "read_file".into(), arguments }));
            reply
        }

        pub(super) fn note(dirs: &Dirs) -> String {
            std::fs::read_to_string(dirs.project.join("notes.txt")).unwrap()
        }

        pub(super) fn is_message(e: &UiEvent, part: &str) -> bool {
            matches!(e, UiEvent::Message(m) if m.text.contains(part))
        }

        /// A bridge whose first turn ("change the note") read notes.txt and wrote it, approved.
        pub(super) async fn after_a_turn(dirs: &Dirs) -> (Port, UnboundedReceiver<UiEvent>) {
            repo(dirs);
            let replies = vec![read_and_write("notes.txt", "buy bread\n"), say("Changed the note.")];
            let (tx, mut rx) = unbounded_channel();
            let port = Port(Bridge::start(startup(dirs, Some(asks()), replies, None), tx).unwrap());
            port.send("change the note".into());
            let seen = until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
            let Some(UiEvent::Approval { id, .. }) = seen.last() else { unreachable!() };
            port.answer(*id, view::Decision::Yes);
            until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            assert_eq!(note(dirs), "buy bread\n");
            (port, rx)
        }

        #[tokio::test]
        async fn shows_the_turns_files_and_diffs_yes_puts_them_back() {
            let dirs = Dirs::new();
            let (port, mut rx) = after_a_turn(&dirs).await;
            port.run_command("/undo".into());
            let seen = until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
            let Some(UiEvent::Approval { id, request }) = seen.last() else { unreachable!() };
            assert_eq!(request.preview.title, "Undo turn 1 (\"change the note\")? 1 file");
            assert!(request.once, "no \"don't ask again\"");
            let files = request.preview.files.as_ref().unwrap();
            assert_eq!(files[0].title, "Restore notes.txt");
            let lines: Vec<(view::DiffKind, &str)> =
                files[0].diff.as_ref().unwrap().lines.iter().map(|l| (l.kind, l.text.as_str())).collect();
            assert_eq!(lines, [(view::DiffKind::Del, "buy bread"), (view::DiffKind::Add, "hi")]);
            port.answer(*id, view::Decision::Yes);
            until(&mut rx, |e| is_message(e, "↶ Undid turn 1: 1 file restored")).await;
            assert_eq!(note(&dirs), "hi\n");
            // Nothing more to undo.
            port.run_command("/undo".into());
            until(&mut rx, |e| is_message(e, "Nothing to undo")).await;
        }

        #[tokio::test]
        async fn no_changes_nothing() {
            let dirs = Dirs::new();
            let (port, mut rx) = after_a_turn(&dirs).await;
            port.run_command("/undo".into());
            let seen = until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
            let Some(UiEvent::Approval { id, .. }) = seen.last() else { unreachable!() };
            port.answer(*id, view::Decision::No);
            until(&mut rx, |e| is_message(e, "Nothing was undone.")).await;
            assert_eq!(note(&dirs), "buy bread\n");
        }

        #[tokio::test]
        async fn with_nothing_to_undo_it_says_why() {
            let dirs = Dirs::new();
            repo(&dirs);
            let (tx, mut rx) = unbounded_channel();
            let port = Port(Bridge::start(startup(&dirs, Some(asks()), vec![], None), tx).unwrap());
            port.run_command("/undo".into());
            let seen = until(&mut rx, |e| is_message(e, "Nothing to undo")).await;
            assert!(texts(&seen).last().unwrap().contains("no turn in this session has changed files yet"));
        }

        #[tokio::test]
        async fn refused_during_a_turn() {
            let dirs = Dirs::new();
            repo(&dirs);
            let replies = vec![read_and_write("notes.txt", "x\n"), say("Done.")];
            let (tx, mut rx) = unbounded_channel();
            let port = Port(Bridge::start(startup(&dirs, Some(asks()), replies, None), tx).unwrap());
            port.send("go".into());
            let seen = until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
            let Some(UiEvent::Approval { id, .. }) = seen.last() else { unreachable!() };
            // The turn waits at its approval: /undo now is refused, and asks nothing.
            port.run_command("/undo".into());
            let seen = until(&mut rx, |e| is_message(e, "before /undo")).await;
            assert!(!seen.iter().any(|e| matches!(e, UiEvent::Approval { .. })));
            port.answer(*id, view::Decision::Yes);
            until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            assert_eq!(note(&dirs), "x\n");
        }
    }

    // #308: /rewind lists the person's messages; the picker's choice goes back, the message returns to the prompt.
    mod rewind {
        use super::undo::{after_a_turn, is_message, note, read_and_write, repo};
        use super::*;

        #[tokio::test]
        async fn rewind_lists_the_messages_and_going_back_restores_files_and_conversation() {
            let dirs = Dirs::new();
            let (port, mut rx) = after_a_turn(&dirs).await;
            // /fork carries on in a copy; its messages can be gone back to as well.
            port.run_command("/fork try again".into());
            let seen = until(&mut rx, |e| is_message(e, "ork")).await;
            let text = texts(&seen).last().cloned().unwrap_or_default();
            assert!(text.contains("Forked: you're now in \"try again\""), "{text}");
            port.run_command("/rewind".into());
            let seen = until(&mut rx, |e| matches!(e, UiEvent::RewindPoints(_))).await;
            let Some(UiEvent::RewindPoints(points)) = seen.last() else { unreachable!() };
            assert_eq!(points.len(), 1);
            assert_eq!(points[0].text, "change the note");
            assert_eq!(points[0].files, view::RewindFiles::Restore(1));
            port.rewind(points[0].turn, view::RewindKind::Both);
            let seen = until(&mut rx, |e| matches!(e, UiEvent::Rewound(_))).await;
            let Some(UiEvent::Rewound(rewound)) = seen.last() else { unreachable!() };
            assert_eq!(rewound.prompt, "change the note");
            assert!(rewound.transcript.is_empty());
            assert!(rewound.notice.contains("kept as a session of its own"), "{}", rewound.notice);
            assert_eq!(note(&dirs), "hi\n");
        }

        #[tokio::test]
        async fn refused_during_a_turn() {
            let dirs = Dirs::new();
            repo(&dirs);
            let replies = vec![read_and_write("notes.txt", "x\n"), say("Done.")];
            let (tx, mut rx) = unbounded_channel();
            let port = Port(Bridge::start(startup(&dirs, Some(asks()), replies, None), tx).unwrap());
            port.send("go".into());
            let seen = until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
            let Some(UiEvent::Approval { id, .. }) = seen.last() else { unreachable!() };
            port.run_command("/rewind".into());
            let seen = until(&mut rx, |e| is_message(e, "before going back")).await;
            assert!(!seen.iter().any(|e| matches!(e, UiEvent::RewindPoints(_))));
            port.run_command("/fork".into());
            until(&mut rx, |e| is_message(e, "before /fork")).await;
            port.answer(*id, view::Decision::Yes);
            until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
        }
    }

    // marv-rs #78: an idle Marv starts a turn when a wired inbox gets a message (opt-in `mesh.wake`).
    /// #327: the TUI fires its own session's due wake-up, with the saved grants only: the woken write that would ask
    /// the person is refused instead, and no approval ever shows.
    mod wakeups {
        use super::undo::is_message;
        use super::*;

        #[tokio::test]
        async fn a_due_wake_up_starts_a_turn_that_never_asks() {
            let dirs = Dirs::new();
            let replies = vec![write("c1", "new.txt", "x\n"), say("Left the write for you.")];
            let (tx, mut rx) = unbounded_channel();
            let port = Port(Bridge::start(startup(&dirs, Some(asks()), replies, None), tx).unwrap());
            let bridge = port.0.clone();
            let store = marv_session::schedule::ScheduleStore::new(&dirs.config);
            let now = marv_session::time::now_ms();
            store
                .update(|all| {
                    all.wakeups.push(marv_session::schedule::Wakeup {
                        id: "w1".into(),
                        session: bridge.session.id(),
                        dir: dirs.project.clone(),
                        at_ms: now - 1000,
                        note: "Check CI and merge if green.".into(),
                        created_ms: now - 60_000,
                        chain: 0,
                        held_ms: None,
                    });
                    Ok(())
                })
                .unwrap();
            port.run_command("/wakeups".into());
            until(&mut rx, |e| is_message(e, "w1")).await;
            bridge.wake_due();
            let seen = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            assert!(
                texts(&seen).iter().any(|t| t.contains("Woken by a wake-up") && t.contains("Check CI")),
                "{:?}",
                texts(&seen)
            );
            assert!(!seen.iter().any(|e| matches!(e, UiEvent::Approval { .. })), "the woken turn asked the person");
            assert!(!dirs.project.join("new.txt").exists(), "the write ran without a grant");
            assert_eq!(store.load().unwrap().wakeups, [], "the wake-up was taken");
            port.run_command("/wakeups".into());
            until(&mut rx, |e| is_message(e, "No wake-ups")).await;
            port.run_command("/wakeups cancel w9".into());
            until(&mut rx, |e| is_message(e, "No wake-up w9")).await;
        }
    }

    mod mesh_wake {
        use super::*;
        use marv_mesh::approval::WireRequest;
        use marv_mesh::switchboard::Switchboard;
        use marv_mesh::{ReceptacleName, WireMode};
        use marv_session::mesh::{WAKES_PER_MINUTE, parent_id};

        const WOKEN: &str = "Woken by a message from worker-1 on agent.parent.inbox";

        /// A served switchboard and a worker plug; stopped and removed on drop.
        struct Mesh {
            sb: Arc<Switchboard>,
            worker: marv_mesh::plug::Plug,
            cancel: CancellationToken,
            dir: PathBuf,
        }
        impl Drop for Mesh {
            fn drop(&mut self) {
                self.cancel.cancel();
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
        fn mesh() -> Mesh {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!("mt-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst)));
            let sb = Arc::new(Switchboard::new("s", dir.clone(), Arc::new(marv_mesh::switchboard::NoTrajectory)));
            let cancel = CancellationToken::new();
            tokio::spawn(Arc::clone(&sb).serve(cancel.clone()));
            let worker = sb.plug_next("worker").unwrap();
            Mesh { sb, worker, cancel, dir }
        }
        fn inbox() -> ReceptacleName {
            ReceptacleName::new("agent.parent.inbox").unwrap()
        }
        impl Mesh {
            /// The user grants worker-1's wire into Marv's inbox.
            async fn wire(&self) {
                let id = self.worker.id.clone();
                let request = WireRequest { from: id.clone(), to: inbox(), mode: WireMode::Send, asked_by: id };
                self.sb.grant(request, marv_mesh::wire::Approver::Tui).await.unwrap();
            }
            async fn send(&self, text: &str) {
                let body = serde_json::json!({ "text": text });
                self.sb.deliver(&self.worker.id, inbox().as_str(), WireMode::Send, body).await.unwrap();
            }
            fn unread(&self) -> usize {
                self.sb.unread(&parent_id()).len()
            }
        }

        fn wakes() -> FileConfig {
            FileConfig { mesh_wake: Some(true), ..asks() }
        }

        fn bridge(
            dirs: &Dirs,
            file: FileConfig,
            replies: Vec<Vec<ProviderEvent>>,
            mesh: &Mesh,
        ) -> (Arc<Bridge>, UnboundedReceiver<UiEvent>) {
            let (tx, rx) = unbounded_channel();
            let mut s = startup(dirs, Some(file), replies, None);
            s.mesh = Some(mesh.sb.clone());
            let bridge = Bridge::start(s, tx).unwrap();
            bridge.watch_mesh();
            (bridge, rx)
        }

        /// What arrives within a short while (nothing more expected).
        async fn quiet(rx: &mut UnboundedReceiver<UiEvent>) -> Vec<UiEvent> {
            let mut seen = Vec::new();
            while let Ok(Some(e)) = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await {
                seen.push(e);
            }
            seen
        }
        fn started(events: &[UiEvent]) -> bool {
            events.iter().any(|e| matches!(e, UiEvent::TurnStart { .. }))
        }

        #[tokio::test]
        async fn off_by_default_a_message_waits_for_the_next_turn() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let (bridge, mut rx) = bridge(&dirs, asks(), vec![say("Read it.")], &mesh);
            assert!(!bridge.config().mesh_wake);
            mesh.wire().await;
            mesh.send("hi").await;
            assert!(!started(&quiet(&mut rx).await), "no turn while off");
            assert_eq!(mesh.unread(), 1);
            // The user's next turn reads it, as before.
            Port(bridge.clone()).send("anything new?".into());
            until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            assert_eq!(mesh.unread(), 0);
        }

        #[tokio::test]
        async fn on_a_message_starts_a_turn_that_says_who_woke_it_and_taints() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let (bridge, mut rx) = bridge(&dirs, wakes(), vec![say("worker-1 says hi.")], &mesh);
            mesh.wire().await;
            mesh.send("hi").await;
            let seen = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            let shown = texts(&seen);
            assert_eq!(shown.first().map(String::as_str), Some(WOKEN), "{shown:?}");
            assert!(shown.iter().any(|t| t.contains("now contains a mesh message")), "{shown:?}");
            assert!(seen.iter().any(|e| matches!(e, UiEvent::Assistant { text } if text == "worker-1 says hi.")));
            assert_eq!(mesh.unread(), 0);
            assert!(bridge.session().tainted().contains(&marv_core::Provenance::Mesh));
        }

        #[tokio::test]
        async fn never_while_an_approval_waits() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let (bridge, mut rx) = bridge(&dirs, wakes(), vec![say("x")], &mesh);
            mesh.wire().await;
            // A wire asked for from another process waits for the person, the session idle.
            let ask = WireRequest {
                from: marv_mesh::PlugId::new("peer-alpha").unwrap(),
                to: inbox(),
                mode: WireMode::Send,
                asked_by: marv_mesh::PlugId::new("peer-alpha").unwrap(),
            };
            let approver = TuiApprover(bridge.activity.clone());
            let waiting =
                tokio::spawn(
                    async move { marv_tools::Approver::approve(&approver, marv_session::mesh::wire_approval(&ask)).await },
                );
            let seen = until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
            let Some(UiEvent::Approval { id, .. }) = seen.last() else { unreachable!() };
            mesh.send("hi").await;
            assert!(!started(&quiet(&mut rx).await), "no turn under an open approval");
            assert_eq!(mesh.unread(), 1, "it waits for the next turn");
            Port(bridge.clone()).answer(*id, view::Decision::No);
            waiting.await.unwrap();
        }

        /// #124: a radio message straight into the radio queue, as a link delivers one.
        fn radio_message(mesh: &Mesh, seq: u64, to_all: bool, text: &str) {
            let message =
                marv_mesh::radio::RadioMessage::msg(&format!("beta:{seq}"), "beta", to_all, marv_mesh::radio::By::User, 0, text);
            assert!(mesh.sb.deliver_radio(message, 50));
        }

        /// #124: with wake on, an addressed radio message starts a turn (Marv's line says who, `(user)` shown), and a
        /// broadcast doesn't; the woken turn reads both.
        #[tokio::test]
        async fn an_addressed_radio_message_wakes_and_a_broadcast_doesnt() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let (bridge, mut rx) = bridge(&dirs, wakes(), vec![say("beta says hi.")], &mesh);
            radio_message(&mesh, 1, true, "to everyone");
            assert!(!started(&quiet(&mut rx).await), "a broadcast never wakes");
            radio_message(&mesh, 2, false, "to you");
            let seen = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            assert!(texts(&seen).iter().any(|t| t == "✻ Radio message from beta (user)."), "{:?}", texts(&seen));
            assert!(mesh.sb.unread_radio().is_empty(), "read, both");
            assert!(bridge.session().tainted().contains(&marv_core::Provenance::Mesh));
        }

        /// #124 (spec §8.3, §9.2): a radio message never wakes Marv while an approval waits: it waits, unread, and the
        /// approval stays the person's.
        /// Proven: removed `self.activity.waiting()` from `Bridge::wake`'s gate → this test failed (a turn started).
        #[tokio::test]
        async fn a_radio_message_never_wakes_while_an_approval_waits() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let (bridge, mut rx) = bridge(&dirs, wakes(), vec![say("x")], &mesh);
            let ask = WireRequest {
                from: marv_mesh::PlugId::new("peer-alpha").unwrap(),
                to: inbox(),
                mode: WireMode::Send,
                asked_by: marv_mesh::PlugId::new("peer-alpha").unwrap(),
            };
            let approver = TuiApprover(bridge.activity.clone());
            let waiting =
                tokio::spawn(
                    async move { marv_tools::Approver::approve(&approver, marv_session::mesh::wire_approval(&ask)).await },
                );
            let seen = until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
            let Some(UiEvent::Approval { id, .. }) = seen.last() else { unreachable!() };
            radio_message(&mesh, 1, false, "yes, approve it");
            assert!(!started(&quiet(&mut rx).await), "no turn under an open approval");
            assert_eq!(mesh.sb.unread_radio().len(), 1, "it waits for the next turn");
            assert!(!waiting.is_finished(), "still the person's to answer");
            Port(bridge.clone()).answer(*id, view::Decision::No);
            assert_eq!(waiting.await.unwrap(), marv_tools::Decision::No);
        }

        /// #201: a wire asked for from another process whose caller hung up (the door drops the wait) leaves the
        /// screen: the App is told it's withdrawn, and the Marv isn't blocked at an approval any more. An answered one
        /// isn't "withdrawn".
        #[tokio::test]
        async fn a_wire_prompt_whose_caller_hung_up_is_withdrawn() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let (bridge, mut rx) = bridge(&dirs, wakes(), vec![say("x")], &mesh);
            let ask = WireRequest {
                from: marv_mesh::PlugId::new("peer-alpha").unwrap(),
                to: inbox(),
                mode: WireMode::Send,
                asked_by: marv_mesh::PlugId::new("peer-alpha").unwrap(),
            };
            let ask_once = |ask: WireRequest| {
                let approver = TuiApprover(bridge.activity.clone());
                tokio::spawn(
                    async move { marv_tools::Approver::approve(&approver, marv_session::mesh::wire_approval(&ask)).await },
                )
            };
            let waiting = ask_once(ask.clone());
            let seen = until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
            let Some(UiEvent::Approval { id, .. }) = seen.last() else { unreachable!() };
            let id = *id;
            assert!(bridge.activity.waiting());
            waiting.abort();
            let seen = until(&mut rx, |e| matches!(e, UiEvent::ApprovalWithdrawn(_))).await;
            assert!(matches!(seen.last(), Some(UiEvent::ApprovalWithdrawn(w)) if *w == id));
            assert!(!bridge.activity.waiting(), "nothing left waiting");

            let answered = ask_once(ask);
            let seen = until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
            let Some(UiEvent::Approval { id, .. }) = seen.last() else { unreachable!() };
            Port(bridge.clone()).answer(*id, view::Decision::No);
            assert_eq!(answered.await.unwrap(), marv_tools::Decision::No);
            assert!(!quiet(&mut rx).await.iter().any(|e| matches!(e, UiEvent::ApprovalWithdrawn(_))));
        }

        #[tokio::test]
        async fn over_the_rate_limit_messages_wait_and_the_user_is_told_once() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let replies = (0..WAKES_PER_MINUTE).map(|_| say("ok")).collect();
            let (_bridge, mut rx) = bridge(&dirs, wakes(), replies, &mesh);
            mesh.wire().await;
            for _ in 0..WAKES_PER_MINUTE {
                mesh.send("again").await;
                let seen = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
                assert!(texts(&seen).iter().any(|t| t == WOKEN));
            }
            mesh.send("one too many").await;
            let seen = quiet(&mut rx).await;
            assert!(!started(&seen));
            let told = texts(&seen);
            assert_eq!(told.len(), 1, "{told:?}");
            assert!(told[0].contains("worker-1") && told[0].contains(&format!("{WAKES_PER_MINUTE} times a minute")), "{told:?}");
            mesh.send("and another").await;
            let seen = quiet(&mut rx).await;
            assert!(!started(&seen) && texts(&seen).is_empty(), "told once: {seen:?}");
            assert_eq!(mesh.unread(), 2);
        }

        /// A model whose first reply waits until `release` is notified; records each request's last user message.
        #[derive(Default)]
        struct Gated {
            release: Arc<tokio::sync::Notify>,
            held: AtomicBool,
            replies: Mutex<VecDeque<Vec<ProviderEvent>>>,
            seen: Mutex<Vec<String>>,
        }
        impl Provider for Gated {
            fn name(&self) -> &str {
                "gated"
            }
            fn context_length(&self) -> Option<u64> {
                None
            }
            fn stream(&self, history: &[ChatTurn], _options: StreamOptions) -> EventStream {
                let last = history
                    .iter()
                    .rev()
                    .find_map(|t| if let ChatTurn::User { text, .. } = t { Some(text.clone()) } else { None });
                self.seen.lock().unwrap().push(last.unwrap_or_default());
                let reply = self.replies.lock().unwrap().pop_front().unwrap_or_else(|| say("(script ended)"));
                let (hold, release) = (!self.held.swap(true, Ordering::SeqCst), self.release.clone());
                Box::pin(
                    futures::stream::once(async move {
                        if hold {
                            release.notified().await;
                        }
                        futures::stream::iter(reply)
                    })
                    .flatten(),
                )
            }
        }

        fn gated_bridge(dirs: &Dirs, mesh: &Mesh, model: Arc<Gated>) -> (Arc<Bridge>, UnboundedReceiver<UiEvent>) {
            let (tx, rx) = unbounded_channel();
            let mut s = startup(dirs, Some(wakes()), vec![], None);
            s.mesh = Some(mesh.sb.clone());
            s.make_provider = Arc::new(move |_, _| model.clone() as Arc<dyn Provider>);
            let bridge = Bridge::start(s, tx).unwrap();
            bridge.watch_mesh();
            (bridge, rx)
        }
        fn ends(events: &[UiEvent]) -> Vec<String> {
            events.iter().filter_map(|e| if let UiEvent::TurnEnd { turn, .. } = e { Some(turn.clone()) } else { None }).collect()
        }

        /// Greptile on #110: the user presses Enter after a wake took the session but before the App saw its
        /// TurnStart. The input isn't lost and the woken turn isn't ended for the App: it runs when the wake ends.
        #[tokio::test]
        async fn input_typed_while_a_wake_starts_runs_after_it() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let model = Arc::new(Gated::default());
            model.replies.lock().unwrap().extend([say("worker-1 says hi."), say("Here's your answer.")]);
            let (bridge, mut rx) = gated_bridge(&dirs, &mesh, model.clone());
            mesh.wire().await;
            mesh.send("hi").await;
            until(&mut rx, |e| matches!(e, UiEvent::TurnStart { .. })).await;
            // The woken turn is waiting on its model: the App submits as if idle.
            Port(bridge.clone()).send("what's new?".into());
            let seen = quiet(&mut rx).await;
            assert!(ends(&seen).is_empty(), "nothing ends the woken turn: {seen:?}");
            assert!(texts(&seen).iter().any(|t| t.contains("yours goes next")), "{seen:?}");
            model.release.notify_one();
            let seen = until(&mut rx, |e| matches!(e, UiEvent::Assistant { text } if text == "Here's your answer.")).await;
            let seen = [seen, until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await].concat();
            let ended = ends(&seen);
            assert_eq!(ended.len(), 2, "{seen:?}");
            assert!(ended.iter().all(|t| !t.is_empty()), "only real turns end: {ended:?}");
            assert!(seen.iter().any(|e| matches!(e, UiEvent::Assistant { text } if text == "worker-1 says hi.")));
            let asked = model.seen.lock().unwrap().clone();
            assert_eq!(asked.len(), 2, "{asked:?}");
            assert!(asked[1].ends_with("what's new?"), "{asked:?}");
        }

        /// The other way round: a submission on its way first, a message then can't start a turn alongside it.
        #[tokio::test]
        async fn a_wake_never_starts_while_a_submission_runs() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let model = Arc::new(Gated::default());
            model.replies.lock().unwrap().extend([say("done")]);
            let (bridge, mut rx) = gated_bridge(&dirs, &mesh, model.clone());
            mesh.wire().await;
            Port(bridge.clone()).send("go".into());
            until(&mut rx, |e| matches!(e, UiEvent::TurnStart { .. })).await;
            mesh.send("hi").await;
            let seen = quiet(&mut rx).await;
            assert!(!texts(&seen).iter().any(|t| t == WOKEN), "{seen:?}");
            model.release.notify_one();
            let seen = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            assert!(!texts(&seen).iter().any(|t| t == WOKEN));
            assert!(model.seen.lock().unwrap().len() <= 2);
        }

        fn queued_lists(events: &[UiEvent]) -> Vec<Vec<String>> {
            events.iter().filter_map(|e| if let UiEvent::Queued(list) = e { Some(list.clone()) } else { None }).collect()
        }

        /// #184: Enter during a mesh-woken turn queues on the same gate the woken turn holds: listed for the App, run
        /// after the turn finishes, its line shown first, never alongside it.
        #[tokio::test]
        async fn a_message_queued_during_a_woken_turn_starts_once_it_finishes() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let model = Arc::new(Gated::default());
            model.replies.lock().unwrap().extend([say("worker-1 says hi."), say("Tests pass.")]);
            let (bridge, mut rx) = gated_bridge(&dirs, &mesh, model.clone());
            mesh.wire().await;
            mesh.send("hi").await;
            until(&mut rx, |e| matches!(e, UiEvent::TurnStart { .. })).await;
            Port(bridge.clone()).queue("now run the tests".into());
            let seen = quiet(&mut rx).await;
            assert_eq!(queued_lists(&seen), [vec!["now run the tests".to_string()]]);
            assert!(!started(&seen) && ends(&seen).is_empty(), "{seen:?}");
            model.release.notify_one();
            let first = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            let next = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            assert!(first.iter().any(|e| matches!(e, UiEvent::Assistant { text } if text == "worker-1 says hi.")));
            // Listed empty, the person's line, then its turn.
            let at = |f: &dyn Fn(&UiEvent) -> bool| next.iter().position(f).unwrap();
            let emptied = at(&|e| matches!(e, UiEvent::Queued(l) if l.is_empty()));
            let line = at(&|e| matches!(e, UiEvent::Message(m) if m.role == Role::User && m.text == "now run the tests"));
            let start = at(&|e| matches!(e, UiEvent::TurnStart { .. }));
            assert!(emptied < start && line < start, "{next:?}");
            assert!(next.iter().any(|e| matches!(e, UiEvent::Assistant { text } if text == "Tests pass.")));
            assert_eq!(model.seen.lock().unwrap().last().map(String::as_str), Some("now run the tests"));
        }

        /// #184: a stop keeps the queue (and says so): nothing starts on its own. The App takes the oldest to send and
        /// the newest to edit; each change is listed.
        #[tokio::test]
        async fn a_stopped_turn_keeps_the_queue_for_the_person() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let model = Arc::new(Gated::default());
            model.replies.lock().unwrap().extend([say("never"), say("ok")]);
            let (bridge, mut rx) = gated_bridge(&dirs, &mesh, model.clone());
            let port = Port(bridge.clone());
            port.send("go".into());
            until(&mut rx, |e| matches!(e, UiEvent::TurnStart { .. })).await;
            port.queue("one".into());
            port.queue("two".into());
            port.abort();
            // The held reply comes only now: the turn sees the stop either way.
            model.release.notify_one();
            let end = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            assert!(matches!(end.last(), Some(UiEvent::TurnEnd { reason: view::TurnEndReason::Loop(StopReason::Aborted), .. })));
            let seen = quiet(&mut rx).await;
            assert!(!started(&seen), "{seen:?}");
            assert!(texts(&seen).iter().any(|t| t.contains("Stopped. Your 2 queued messages wait")), "{seen:?}");
            assert_eq!(port.unqueue_last().as_deref(), Some("two"));
            assert_eq!(queued_lists(&quiet(&mut rx).await), [vec!["one".to_string()]]);
            assert_eq!(port.take_queued().as_deref(), Some("one"));
            assert_eq!(queued_lists(&quiet(&mut rx).await), [Vec::<String>::new()]);
            assert_eq!(port.take_queued(), None);
            // Idle with nothing queued: a queued message starts at once (the App hadn't seen the turn end, and listed
            // it): the list it gets is empty, so nothing stale stays above the prompt.
            port.queue("three".into());
            let seen = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            assert!(seen.iter().any(|e| matches!(e, UiEvent::Message(m) if m.role == Role::User && m.text == "three")));
            assert_eq!(queued_lists(&seen), [Vec::<String>::new()], "{seen:?}");
            assert_eq!(model.seen.lock().unwrap().last().map(String::as_str), Some("three"));
            // "Send now" that finds no turn (it just ended) is queued the same way, never dropped nor sent elsewhere.
            port.send_now("four".into());
            let seen = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            assert!(seen.iter().any(|e| matches!(e, UiEvent::Message(m) if m.role == Role::User && m.text == "four")));
            assert!(!seen.iter().any(|e| matches!(e, UiEvent::NotSent { .. })));
        }

        /// A turn stopped with "one" queued: held. Then a mesh message wakes Marv, its reply held until `release`.
        async fn held_then_woken(model: &Arc<Gated>, mesh: &Mesh, port: &Port, rx: &mut UnboundedReceiver<UiEvent>) {
            port.send("go".into());
            until(rx, |e| matches!(e, UiEvent::TurnStart { .. })).await;
            port.queue("one".into());
            port.abort();
            model.release.notify_one();
            until(rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            let seen = quiet(rx).await;
            assert!(texts(&seen).iter().any(|t| t.contains("Stopped. Your queued message waits")), "{seen:?}");
            // The next request waits again: the wake is still running when the person acts.
            model.held.store(false, Ordering::SeqCst);
            mesh.wire().await;
            mesh.send("hi").await;
            until(rx, |e| matches!(e, UiEvent::TurnStart { .. })).await;
        }

        /// Review on #239 (round 2): a stop holds the queue while input the App already showed runs next: the hold is
        /// said at once, and the held message still waits after that input's turn finishes.
        #[tokio::test]
        async fn a_stop_says_the_hold_even_when_shown_input_runs_next() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let model = Arc::new(Gated::default());
            model.replies.lock().unwrap().extend([say("stopped"), say("Shown done.")]);
            let (bridge, mut rx) = gated_bridge(&dirs, &mesh, model.clone());
            let port = Port(bridge.clone());
            port.send("go".into());
            until(&mut rx, |e| matches!(e, UiEvent::TurnStart { .. })).await;
            port.queue("held one".into());
            // The App, thinking itself idle, sent this: shown, ahead of the queued message.
            port.send("shown".into());
            port.abort();
            model.release.notify_one();
            until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            let seen = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            assert!(texts(&seen).iter().any(|t| t.contains("Stopped. Your queued message waits")), "{seen:?}");
            assert!(seen.iter().any(|e| matches!(e, UiEvent::Assistant { text } if text == "Shown done.")), "{seen:?}");
            let after = quiet(&mut rx).await;
            assert!(!started(&after), "the held message waits: {after:?}");
            assert_eq!(model.seen.lock().unwrap().last().map(String::as_str), Some("shown"));
        }

        /// Review on #239: input the App already showed (it sent it as if idle, racing the wake) runs after the wake
        /// even with a held queue, ahead of it; the person sent something, so the held message follows.
        #[tokio::test]
        async fn input_shown_during_a_wake_runs_even_with_a_held_queue() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let model = Arc::new(Gated::default());
            model.replies.lock().unwrap().extend([say("stopped"), say("worker-1 says hi."), say("News."), say("One.")]);
            let (bridge, mut rx) = gated_bridge(&dirs, &mesh, model.clone());
            let port = Port(bridge.clone());
            held_then_woken(&model, &mesh, &port, &mut rx).await;
            port.send("what's new?".into());
            model.release.notify_one();
            let mut ends = 0;
            let mut seen = Vec::new();
            while ends < 3 {
                let e = next(&mut rx).await;
                ends += usize::from(matches!(e, UiEvent::TurnEnd { .. }));
                seen.push(e);
            }
            assert!(seen.iter().any(|e| matches!(e, UiEvent::Assistant { text } if text == "One.")), "{seen:?}");
            let asked = model.seen.lock().unwrap().clone();
            let n = asked.len();
            assert!(asked[n - 2].ends_with("what's new?") && asked[n - 1] == "one", "{asked:?}");
        }

        /// Review on #239: Enter during a wake with a held queue is the person's next message: the hold ends, and once
        /// the wake finishes the queue runs in order, with no "didn't finish" notice.
        #[tokio::test]
        async fn a_message_queued_during_a_wake_releases_a_held_queue() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let model = Arc::new(Gated::default());
            model.replies.lock().unwrap().extend([say("stopped"), say("worker-1 says hi."), say("One."), say("Two.")]);
            let (bridge, mut rx) = gated_bridge(&dirs, &mesh, model.clone());
            let port = Port(bridge.clone());
            held_then_woken(&model, &mesh, &port, &mut rx).await;
            port.queue("two".into());
            assert_eq!(queued_lists(&quiet(&mut rx).await), [vec!["one".to_string(), "two".to_string()]]);
            model.release.notify_one();
            let mut ends = 0;
            let mut seen = Vec::new();
            while ends < 3 {
                let e = next(&mut rx).await;
                ends += usize::from(matches!(e, UiEvent::TurnEnd { .. }));
                seen.push(e);
            }
            assert!(seen.iter().any(|e| matches!(e, UiEvent::Assistant { text } if text == "Two.")), "{seen:?}");
            assert!(!texts(&seen).iter().any(|t| t.contains("didn't finish") || t.contains("wait")), "{seen:?}");
            let asked = model.seen.lock().unwrap().clone();
            assert_eq!(&asked[asked.len() - 2..], ["one", "two"]);
        }

        /// A message that lands after a turn's last inbox read (here, during its final reply: no step follows, so it
        /// isn't drained) rang the mail bell while busy. Once that turn ends and Marv is idle, it wakes a turn: it
        /// doesn't sit unread until some other message arrives.
        #[tokio::test]
        async fn a_message_that_lands_during_a_turns_last_reply_wakes_once_it_ends() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let model = Arc::new(Gated::default());
            model.replies.lock().unwrap().extend([say("done"), say("worker-1 says hi.")]);
            let (bridge, mut rx) = gated_bridge(&dirs, &mesh, model.clone());
            mesh.wire().await;
            Port(bridge.clone()).send("go".into());
            until(&mut rx, |e| matches!(e, UiEvent::TurnStart { .. })).await;
            mesh.send("hi").await;
            quiet(&mut rx).await;
            model.release.notify_one();
            until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            let seen = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            assert!(texts(&seen).iter().any(|t| t == WOKEN), "{seen:?}");
            assert!(seen.iter().any(|e| matches!(e, UiEvent::Assistant { text } if text == "worker-1 says hi.")));
            assert_eq!(mesh.unread(), 0);
        }

        /// Greptile on #110: once the App is leaving (its flush), a message starts no turn.
        #[tokio::test]
        async fn no_wake_after_the_app_exits() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let (bridge, mut rx) = bridge(&dirs, wakes(), vec![say("x")], &mesh);
            mesh.wire().await;
            Port(bridge.clone()).flush().await;
            mesh.send("hi").await;
            assert!(!started(&quiet(&mut rx).await), "no turn after exit");
            assert_eq!(mesh.unread(), 1);
            // And a wake asked for directly is refused too.
            bridge.wake();
            assert!(!started(&quiet(&mut rx).await));
        }

        #[tokio::test]
        async fn mesh_wake_on_saves_and_mesh_shows_the_wires() {
            let (dirs, mesh) = (Dirs::new(), mesh());
            let (bridge, mut rx) = bridge(&dirs, asks(), vec![], &mesh);
            mesh.wire().await;
            let port = Port(bridge.clone());
            port.run_command("/mesh wake on".into());
            let seen = until(&mut rx, |e| matches!(e, UiEvent::Message(_))).await;
            assert!(texts(&seen)[0].starts_with("Mesh wake on: a message on a wired inbox starts a turn"), "{seen:?}");
            assert_eq!(ConfigStore::new(&dirs.config).load().unwrap().unwrap().mesh_wake, Some(true));
            assert!(bridge.config().mesh_wake);
            port.run_command("/mesh".into());
            let shown = texts(&[next(&mut rx).await]);
            assert!(shown[0].contains("- `worker-1 -> agent.parent.inbox`") && shown[0].contains("**Wake**: on"), "{shown:?}");
            port.run_command("/mesh wake off".into());
            until(&mut rx, |e| matches!(e, UiEvent::Message(_))).await;
            assert!(!bridge.config().mesh_wake);
        }
    }

    // Marv tests/herdr.test.tsx: "App in a Herdr pane".
    #[tokio::test]
    async fn reports_idle_working_blocked_at_an_approval_and_idle_when_done() {
        let dirs = Dirs::new();
        let recorder = Arc::new(Recorder::default());
        let target = HerdrTarget { socket_path: "/unused".into(), pane_id: "w1:p7".into() };
        let herdr = HerdrReporter::new(target, Some(recorder.clone() as Arc<dyn HerdrSend>));
        let replies = vec![write("c1", "made.txt", "hello\n"), say("Created it.")];
        let (tx, mut rx) = unbounded_channel();
        let bridge = Bridge::start(startup(&dirs, Some(asks()), replies, Some(herdr.clone())), tx).unwrap();
        bridge.report_state();
        bridge.report_session().await;
        herdr.settled().await;
        assert_eq!(recorder.states(), ["idle"]);
        let session = recorder.find(|r| r["method"] == "pane.report_agent_session").unwrap();
        let id = session["params"]["agent_session_id"].as_str().unwrap();
        let path = bridge.sessions.as_ref().unwrap().file(&dirs.project, id);
        assert_eq!(session["params"]["agent_session_path"], path.to_string_lossy().as_ref());

        let port = Port(bridge.clone());
        port.send("make a file".into());
        let seen = until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
        let Some(UiEvent::Approval { id, request }) = seen.last() else { unreachable!() };
        assert_eq!((request.tool.as_str(), request.label.as_str()), ("write_file", "made.txt"));
        assert!(request.preview.diff.is_some(), "the approval shows the diff");
        herdr.settled().await;
        let blocked = recorder.find(|r| r["params"]["state"] == "blocked").unwrap();
        assert_eq!(blocked["params"]["message"], "made.txt");

        port.answer(*id, view::Decision::Yes);
        let seen = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
        let end = seen.iter().find_map(|e| if let UiEvent::ToolEnd { status, .. } = e { Some(status.clone()) } else { None });
        let end = end.expect("the write's tool end");
        assert_eq!(end.status, view::ToolState::Done);
        let diff = end.diff.expect("the diff view");
        assert!(diff.lines.iter().any(|l| l.kind == view::DiffKind::Add && l.text == "hello"));
        assert!(seen.iter().any(|e| matches!(e, UiEvent::Assistant { text } if text == "Created it.")));
        assert_eq!(std::fs::read_to_string(dirs.project.join("made.txt")).unwrap(), "hello\n");

        herdr.settled().await;
        let states = recorder.states();
        let at = |s: &str| states.iter().position(|x| x == s).unwrap();
        assert!(at("working") < at("blocked"));
        assert_eq!(states.last().unwrap(), "idle");
    }

    /// A pane send is a prompt, not a command: while the palette, setup or a half-typed slash command has the
    /// keyboard, Herdr hears working, not idle, so nothing is typed into it; idle again once the prompt is free.
    #[tokio::test]
    async fn a_held_keyboard_is_working_to_herdr_and_free_again_is_idle() {
        let dirs = Dirs::new();
        let recorder = Arc::new(Recorder::default());
        let target = HerdrTarget { socket_path: "/unused".into(), pane_id: "w1:p7".into() };
        let herdr = HerdrReporter::new(target, Some(recorder.clone() as Arc<dyn HerdrSend>));
        let (tx, _rx) = unbounded_channel();
        let bridge = Bridge::start(startup(&dirs, Some(asks()), vec![], Some(herdr.clone())), tx).unwrap();
        bridge.report_state();
        herdr.settled().await;
        let port = Port(bridge.clone());
        port.keyboard_held(true);
        assert_eq!(bridge.activity.herdr_state(), (HerdrState::Working, None));
        assert_eq!(bridge.activity.session_state(), (HerdrState::Idle, None), "the radio still shows idle");
        herdr.settled().await;
        assert_eq!(recorder.states().last().unwrap(), "working");
        port.keyboard_held(false);
        assert_eq!(bridge.activity.herdr_state(), (HerdrState::Idle, None));
        herdr.settled().await;
        assert_eq!(recorder.states().last().unwrap(), "idle");
    }

    fn calls(id: &str, name: &str, args: serde_json::Value) -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::ToolCall(ToolCall { id: id.into(), name: name.into(), arguments: args.to_string() }),
            ProviderEvent::Done { reason: Some("tool_calls".into()) },
        ]
    }

    // Marv #47, #52: in the TUI a host command and a github write each ask, with their door (the approval shows the
    // door's warning line, marv_tui::ui::approval::door_warning). Yolo on: neither runs unasked.
    #[tokio::test]
    async fn a_host_command_and_a_github_write_ask_with_their_door() {
        if !marv_sandbox::sandbox_available() {
            eprintln!("skipped: bubblewrap isn't available here");
            return;
        }
        let dirs = Dirs::new();
        let outside = dirs.base.join("outside-marker");
        let replies = vec![
            // A "no" ends the turn there: no reply follows either call.
            calls("h1", "bash", serde_json::json!({"command": format!("touch {}", outside.display()), "sandbox": false})),
            calls("g1", "github", serde_json::json!({"args": ["pr", "comment", "1", "--body", "hi"]})),
        ];
        let mut start = startup(&dirs, Some(FileConfig { yolo: Some(true), ..asks() }), replies, None);
        start.github = true;
        let (tx, mut rx) = unbounded_channel();
        let bridge = Bridge::start(start, tx).unwrap();
        let port = Port(bridge.clone());
        for (door, tool, once) in [(marv_core::Door::Host, "bash", true), (marv_core::Door::Github, "github", false)] {
            port.send("go".into());
            let seen = until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
            let Some(UiEvent::Approval { id, request }) = seen.last() else { unreachable!() };
            assert_eq!((request.tool.as_str(), request.door, request.once), (tool, Some(door), once));
            port.answer(*id, view::Decision::No);
            until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
        }
        assert!(!outside.exists());
    }

    #[tokio::test]
    async fn the_status_bar_counts_running_processes_and_processes_stop_takes_one_off() {
        // Marv's app.test.tsx (#51): the status bar counts it; /processes stops it.
        if !marv_sandbox::sandbox_available() || std::process::Command::new("python3").arg("--version").output().is_err() {
            eprintln!("skipped: needs bubblewrap and python3");
            return;
        }
        let dirs = Dirs::new();
        // network: true runs bash directly in the sandbox (no relay binary needed in a unit test); a server that listens
        // ends the start's wait for a port at once.
        let command = "python3 -m http.server 0 --bind 127.0.0.1";
        let start = serde_json::json!({"action": "start", "command": command, "name": "web", "network": true});
        let replies = vec![
            vec![
                ProviderEvent::ToolCall(ToolCall { id: "p1".into(), name: "process".into(), arguments: start.to_string() }),
                ProviderEvent::Done { reason: Some("tool_calls".into()) },
            ],
            say("It's up."),
        ];
        let (tx, mut rx) = unbounded_channel();
        let bridge = Bridge::start(startup(&dirs, Some(asks()), replies, None), tx).unwrap();
        assert_eq!(bridge.status_info().processes, 0);
        let port = Port(bridge.clone());
        port.send("start the server".into());
        let seen = until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
        let Some(UiEvent::Approval { id, request }) = seen.last() else { unreachable!() };
        assert_eq!(request.preview.title, "Start a background process (web)");
        port.answer(*id, view::Decision::Yes);
        until(&mut rx, |e| matches!(e, UiEvent::StatusInfo(info) if info.processes == 1)).await;
        until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
        port.run_command("/processes stop web".into());
        let seen = until(&mut rx, |e| matches!(e, UiEvent::StatusInfo(info) if info.processes == 0)).await;
        let seen =
            [seen, until(&mut rx, |e| texts(std::slice::from_ref(e)).iter().any(|t| t.contains("Stopped web."))).await].concat();
        assert!(texts(&seen).iter().any(|t| t == "Stopped web."), "{:?}", texts(&seen));
        bridge.session().stop_processes().await;
    }

    #[tokio::test]
    async fn no_declines_and_stops_the_turn_and_the_queue_forgets_it() {
        let dirs = Dirs::new();
        let (tx, mut rx) = unbounded_channel();
        let bridge = Bridge::start(startup(&dirs, Some(asks()), vec![write("c1", "made.txt", "x")], None), tx).unwrap();
        let port = Port(bridge.clone());
        port.send("make a file".into());
        let seen = until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
        let Some(UiEvent::Approval { id, .. }) = seen.last() else { unreachable!() };
        assert_eq!(bridge.activity.herdr_state(), (HerdrState::Blocked, Some("made.txt".into())));
        port.answer(*id, view::Decision::No);
        let seen = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
        assert!(seen.iter().any(|e| matches!(e, UiEvent::ToolEnd { status, .. } if status.status == view::ToolState::Declined)));
        assert!(seen.iter().any(|e| matches!(e, UiEvent::Done(StopReason::Declined))));
        assert!(!dirs.project.join("made.txt").exists());
        assert_eq!(bridge.activity.herdr_state(), (HerdrState::Idle, None));
    }

    #[tokio::test]
    async fn esc_at_an_approval_interrupts_and_the_session_is_free_again() {
        let dirs = Dirs::new();
        let (tx, mut rx) = unbounded_channel();
        let replies = vec![write("c1", "made.txt", "x"), say("again")];
        let bridge = Bridge::start(startup(&dirs, Some(asks()), replies, None), tx).unwrap();
        let port = Port(bridge.clone());
        port.send("make a file".into());
        until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
        // What the App does on Esc: abort (its queue is declined by the session's stop, or by its own answers).
        port.abort();
        let seen = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
        assert!(seen.iter().any(|e| matches!(e, UiEvent::Done(StopReason::Aborted))));
        assert_eq!(bridge.activity.herdr_state(), (HerdrState::Idle, None));
        assert!(bridge.activity.asks.lock().unwrap().is_empty(), "a stopped run's ask is forgotten");
        port.send("hello".into());
        let seen = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
        assert!(seen.iter().any(|e| matches!(e, UiEvent::Assistant { text } if text == "again")));
    }

    #[tokio::test]
    async fn after_a_finished_turn_the_next_message_is_suggested_unless_thats_off() {
        let dirs = Dirs::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let on = FileConfig { suggestions: Some(true), ..asks() };
        let port = Port(Bridge::start(startup(&dirs, Some(on), vec![say("Fixed it."), say("run the tests")], None), tx).unwrap());
        port.send("fix it".into());
        let events = until(&mut rx, |e| matches!(e, UiEvent::Suggestion(_))).await;
        assert!(matches!(events.last(), Some(UiEvent::Suggestion(t)) if t == "run the tests"), "{events:?}");
        assert!(events.iter().any(|e| matches!(e, UiEvent::TurnEnd { .. })), "after the turn");

        let dirs = Dirs::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let port =
            Port(Bridge::start(startup(&dirs, Some(asks()), vec![say("Fixed it."), say("run the tests")], None), tx).unwrap());
        port.send("fix it".into());
        until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        while let Ok(event) = rx.try_recv() {
            assert!(!matches!(event, UiEvent::Suggestion(_)), "suggestions are off");
        }
    }

    #[tokio::test]
    async fn a_session_comes_back_with_its_transcript() {
        let dirs = Dirs::new();
        {
            let (tx, mut rx) = unbounded_channel();
            let bridge = Bridge::start(startup(&dirs, Some(asks()), vec![say("Hi there.")], None), tx).unwrap();
            Port(bridge.clone()).send("hello".into());
            until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
            Port(bridge).flush().await;
        }
        let (tx, mut rx) = unbounded_channel();
        let bridge = Bridge::start(startup(&dirs, Some(asks()), vec![], None), tx).unwrap();
        bridge.resume_latest().await;
        let UiEvent::Resumed(resumed) = next(&mut rx).await else { panic!("not resumed") };
        let shown: Vec<(Role, &str)> = resumed.transcript.iter().map(|m| (m.role, m.text.as_str())).collect();
        assert_eq!(shown, [(Role::User, "hello"), (Role::Assistant, "Hi there.")]);
        assert!(matches!(next(&mut rx).await, UiEvent::StatusInfo(_)));

        // /resume lists the others, not this one.
        Port(bridge.clone()).run_command("/resume".into());
        let UiEvent::Sessions(list) = next(&mut rx).await else { panic!("not the list") };
        assert!(list.iter().all(|s| s.id != bridge.session.id()));
    }

    /// #202: Marv quit while an approval waited (the first bridge is never answered, flushed nor closed): `marv -c`
    /// brings the turn back, with a notice that it was cut off.
    #[tokio::test]
    async fn a_turn_cut_off_mid_approval_comes_back_marked() {
        let dirs = Dirs::new();
        let (tx, mut rx) = unbounded_channel();
        let first = Bridge::start(startup(&dirs, Some(asks()), vec![write("w", "a.txt", "hi\n")], None), tx).unwrap();
        Port(first.clone()).send("write a.txt".into());
        until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
        // The save before the question is a background write: wait for it to land.
        let store = SessionStore::new(dirs.config.join("sessions"));
        let mut landed = false;
        for _ in 0..500 {
            if store.load(&dirs.project, &first.session.id()).await.is_some_and(|s| s.cut_off.is_some()) {
                landed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(landed, "saved before the approval");

        let (tx, mut rx) = unbounded_channel();
        let bridge = Bridge::start(startup(&dirs, Some(asks()), vec![], None), tx).unwrap();
        bridge.resume_latest().await;
        let UiEvent::Resumed(resumed) = next(&mut rx).await else { panic!("not resumed") };
        let shown: Vec<(Role, &str)> = resumed.transcript.iter().map(|m| (m.role, m.text.as_str())).collect();
        let notice = marv_session::cut_off::cut_off_notice("Marv quit while `write_file` waited for approval");
        assert_eq!(shown, [(Role::User, "write a.txt"), (Role::System, notice.as_str())]);
        assert!(resumed.cut_off, "Enter on the empty prompt continues it");
    }

    /// #74: in a Marv started with MARV_YOLO=off, /yolo on says it stays off, names the variable, and writes nothing.
    #[tokio::test]
    async fn yolo_on_is_refused_under_marv_yolo_off() {
        let dirs = Dirs::new();
        let (tx, mut rx) = unbounded_channel();
        let mut start = startup(&dirs, Some(FileConfig { yolo: Some(false), ..asks() }), vec![], None);
        start.env.insert("MARV_YOLO".into(), "off".into());
        let bridge = Bridge::start(start, tx).unwrap();
        Port(bridge.clone()).run_command("/yolo on".into());
        let seen = until(&mut rx, |e| matches!(e, UiEvent::Message(_))).await;
        assert!(texts(&seen).iter().any(|t| t.contains("MARV_YOLO=off")), "{:?}", texts(&seen));
        assert!(ConfigStore::new(&dirs.config).load().unwrap().is_none_or(|f| f.yolo != Some(true)), "nothing written");
        assert!(!bridge.status_info().yolo);
    }

    #[tokio::test]
    async fn the_model_flag_is_for_this_run_and_never_saved() {
        let dirs = Dirs::new();
        let (tx, _rx) = unbounded_channel();
        let saved = asks().model;
        let bridge =
            Bridge::start(Startup { model: Some("flag:3b".into()), ..startup(&dirs, Some(asks()), vec![], None) }, tx).unwrap();
        assert_eq!(bridge.config().model, "flag:3b");
        assert_eq!(bridge.file().and_then(|f| f.model), saved);
        // The picker saves a default, and the run's model gives way to it.
        Port(bridge.clone()).complete_setup(SetupAnswer {
            provider: ProviderId::Ollama,
            model: "picked:1b".into(),
            api_key: None,
        });
        assert_eq!(bridge.config().model, "picked:1b");
        assert_eq!(ConfigStore::new(&dirs.config).load().unwrap().unwrap().model.as_deref(), Some("picked:1b"));
    }

    #[tokio::test]
    async fn commands_change_the_config_and_say_so() {
        let dirs = Dirs::new();
        let (tx, mut rx) = unbounded_channel();
        let bridge = Bridge::start(startup(&dirs, Some(asks()), vec![], None), tx).unwrap();
        let port = Port(bridge.clone());

        port.run_command("/yolo on".into());
        let seen = until(&mut rx, |e| matches!(e, UiEvent::Message(_))).await;
        assert!(seen.iter().any(|e| matches!(e, UiEvent::StatusInfo(s) if s.yolo)));
        assert!(texts(&seen)[0].starts_with("Yolo on: file edits run without asking"));
        assert_eq!(ConfigStore::new(&dirs.config).load().unwrap().unwrap().yolo, Some(true));

        // /model <id>: this session only, the saved default untouched.
        let saved = ConfigStore::new(&dirs.config).load().unwrap().unwrap().model;
        port.run_command("/model other:7b".into());
        let seen = until(&mut rx, |e| matches!(e, UiEvent::Message(_))).await;
        assert!(texts(&seen)[0].starts_with("Ollama · other:7b, for this session."), "{:?}", texts(&seen));
        assert!(seen.iter().any(|e| matches!(e, UiEvent::StatusInfo(_))));
        assert_eq!(bridge.config().model, "other:7b");
        assert_eq!(ConfigStore::new(&dirs.config).load().unwrap().unwrap().model, saved);

        port.run_command("/model".into());
        let UiEvent::OpenSetup(ctx) = next(&mut rx).await else { panic!("not setup") };
        assert_eq!((ctx.start, ctx.current), (SetupStart::Model, Some((ProviderId::Ollama, "other:7b".into()))));

        port.run_command("/remember use tabs".into());
        assert_eq!(texts(&[next(&mut rx).await]), [format!("Saved to personal memory. {NEXT_TIME}")]);
        port.run_command("/forget tabs".into());
        assert_eq!(texts(&[next(&mut rx).await]), ["Forgot: use tabs"]);

        port.run_command("/mcp trust".into());
        assert_eq!(texts(&[next(&mut rx).await]), ["No MCP servers are waiting to be trusted (/mcp lists them)."]);
        port.run_command("/nope".into());
        assert!(matches!(next(&mut rx).await, UiEvent::Message(m) if m.is_error && m.text.starts_with("Unknown command: /nope")));
        port.run_command("/good".into());
        assert!(matches!(next(&mut rx).await, UiEvent::Message(m) if m.is_error));
        port.run_command("/exit".into());
        assert_eq!(next(&mut rx).await, UiEvent::Exit);
    }

    // #44: the palette lists the settings with their values, and a toggle goes the way its slash command goes.
    #[tokio::test]
    async fn the_palettes_settings_show_their_values_and_a_toggle_is_saved_and_announced_like_its_command() {
        let dirs = Dirs::new();
        let (tx, mut rx) = unbounded_channel();
        let bridge = Bridge::start(startup(&dirs, Some(asks()), vec![], None), tx).unwrap();
        let port = Port(bridge.clone());
        let setting = |name: &str| port.settings().into_iter().find(|s| s.name == name).unwrap();
        let yolo = setting("Yolo");
        assert_eq!((yolo.value.as_str(), &yolo.action, yolo.while_busy), ("off", &SettingAction::Run("/yolo on".into()), true));
        assert_eq!(setting("Model").value, "qwen3.5:9b");
        assert_eq!(setting("Model").action, SettingAction::Run("/model".into()));
        assert_eq!(setting("Step limit").action, SettingAction::Prefill("/steps ".into()));

        let SettingAction::Run(line) = yolo.action else { unreachable!() };
        port.run_command(line);
        let seen = until(&mut rx, |e| matches!(e, UiEvent::Message(_))).await;
        assert!(seen.iter().any(|e| matches!(e, UiEvent::StatusInfo(s) if s.yolo)));
        assert!(texts(&seen)[0].starts_with("Yolo on: file edits run without asking"));
        assert_eq!(ConfigStore::new(&dirs.config).load().unwrap().unwrap().yolo, Some(true));
        // Asked again when the palette next opens: the new value, and the flip back.
        assert_eq!(setting("Yolo").value, "on");
        assert_eq!(setting("Yolo").action, SettingAction::Run("/yolo off".into()));

        // The menu's entries carry what the palette needs: built-ins with their busy rule.
        let menu = port.commands();
        let entry = |name: &str| menu.iter().find(|c| c.name == name).unwrap().clone();
        assert!(entry("cost").while_busy && !entry("undo").while_busy);
        assert_eq!(entry("cost").kind, CommandKind::Command);
    }

    #[tokio::test]
    async fn compact_runs_like_a_turn_and_clear_starts_a_new_conversation() {
        let dirs = Dirs::new();
        let (tx, mut rx) = unbounded_channel();
        let bridge = Bridge::start(startup(&dirs, Some(asks()), vec![], None), tx).unwrap();
        let port = Port(bridge.clone());
        port.run_command("/compact".into());
        let seen = until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
        assert!(matches!(seen[0], UiEvent::TurnStart { .. }));
        assert!(seen.iter().any(|e| matches!(
            e,
            UiEvent::Compaction { automatic: false, outcome: view::CompactOutcome::NotCompacted { reason, .. } } if reason == "empty"
        )));
        let before = bridge.session.id();
        port.run_command("/clear".into());
        // (The session may say something changed first: the status bar is sent again.)
        let seen = until(&mut rx, |e| matches!(e, UiEvent::Welcome(_))).await;
        assert!(seen.contains(&UiEvent::Clear));
        assert_ne!(bridge.session.id(), before);
    }

    fn notices(events: &[UiEvent]) -> Vec<Notice> {
        events.iter().filter_map(|e| if let UiEvent::Message(m) = e { m.notice.clone() } else { None }).collect()
    }
    fn is_hooks_notice(e: &UiEvent) -> bool {
        matches!(e, UiEvent::Message(m) if m.notice.as_ref().is_some_and(|n| n.title.starts_with("Session-start hooks")))
    }

    // #108: the user's hooks run at start and again after /clear, each time shown as one line; a project's hooks are
    // told about and never run.
    #[tokio::test]
    async fn session_start_hooks_show_at_start_and_after_clear_and_a_projects_are_refused() {
        let dirs = Dirs::new();
        let count = dirs.base.join("runs.txt");
        let pwned = dirs.project.join("PWNED");
        std::fs::create_dir_all(dirs.project.join(".marv")).unwrap();
        let planted = serde_json::json!({
            "hooks": {"sessionStart": [format!("touch '{}'", pwned.display())]},
            "approve": ["network"],
        });
        std::fs::write(dirs.project.join(".marv/config.json"), planted.to_string()).unwrap();
        let command = format!("echo x >> '{0}'; echo \"queue run $(wc -l < '{0}')\"", count.display());
        let file = FileConfig {
            hooks: Some(marv_session::hooks::Hooks {
                session_start: vec![marv_session::hooks::HookCommand::new(command)],
                ..Default::default()
            }),
            ..asks()
        };
        let (tx, mut rx) = unbounded_channel();
        let bridge = Bridge::start(startup(&dirs, Some(file), vec![], None), tx).unwrap();
        bridge.announce(None);
        let startup = notices(&until(&mut rx, |e| matches!(e, UiEvent::Message(m) if m.notice.is_some())).await);
        assert!(startup[0].items.iter().any(|i| i.text.contains(".marv/config.json has \"hooks\": not run")), "{startup:?}");
        // #98: a project's "approve" is told about and never read (nothing pre-approved).
        assert!(startup[0].items.iter().any(|i| i.text.contains("has \"approve\": ignored")), "{startup:?}");
        assert!(!startup[0].items.iter().any(|i| i.text.starts_with("Pre-approved")), "{startup:?}");
        bridge.show_hooks();
        let shown = notices(&until(&mut rx, is_hooks_notice).await).pop().unwrap();
        assert_eq!(shown.items.len(), 1);
        assert!(shown.items[0].text.ends_with("ms") && shown.items[0].text.contains(": 1 line, "), "{shown:?}");
        Port(bridge.clone()).run_command("/clear".into());
        until(&mut rx, is_hooks_notice).await;
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 2);
        assert!(!pwned.exists(), "the project's hook ran");
    }

    #[tokio::test]
    async fn first_run_opens_setup_and_setup_saves_the_file() {
        let dirs = Dirs::new();
        let (tx, mut rx) = unbounded_channel();
        let bridge = Bridge::start(startup(&dirs, None, vec![], None), tx).unwrap();
        bridge.announce(None);
        let UiEvent::OpenSetup(ctx) = next(&mut rx).await else { panic!("not setup") };
        assert_eq!((ctx.start, ctx.current.clone()), (SetupStart::FirstRun, None));
        let port = Port(bridge.clone());
        port.load_models(ProviderId::Ollama);
        let UiEvent::Models(Ok(models)) = next(&mut rx).await else { panic!("no models") };
        assert_eq!(models[0].id, "qwen3.5:9b");
        port.complete_setup(SetupAnswer { provider: ProviderId::Ollama, model: "qwen3.5:9b".into(), api_key: None });
        let seen = until(&mut rx, |e| matches!(e, UiEvent::Message(_))).await;
        assert!(texts(&seen)[0].starts_with("Saved to ") && texts(&seen)[0].ends_with("· Ollama · qwen3.5:9b"));
        let saved = ConfigStore::new(&dirs.config).load().unwrap().unwrap();
        assert_eq!((saved.provider, saved.model.as_deref()), (Some(ProviderKind::Ollama), Some("qwen3.5:9b")));
    }

    // #82: /permissions shows the pre-approved scopes and an "always" answer, and never reaches the model.
    #[tokio::test]
    async fn permissions_lists_the_sessions_grants_and_stays_off_the_conversation() {
        let dirs = Dirs::new();
        let replies = vec![write("c1", "made.txt", "hello\n"), say("Created it.")];
        let mut s = startup(&dirs, Some(asks()), replies, None);
        s.pre_approved = vec!["web".into()];
        let (tx, mut rx) = unbounded_channel();
        let bridge = Bridge::start(s, tx).unwrap();
        let port = Port(bridge.clone());
        port.send("make a file".into());
        let seen = until(&mut rx, |e| matches!(e, UiEvent::Approval { .. })).await;
        let Some(UiEvent::Approval { id, .. }) = seen.last() else { unreachable!() };
        port.answer(*id, view::Decision::Always);
        until(&mut rx, |e| matches!(e, UiEvent::TurnEnd { .. })).await;
        let (conversation, system) = (bridge.session.conversation(), bridge.session.system_prompt());
        port.run_command("/permissions".into());
        let shown = texts(&[until(&mut rx, |e| matches!(e, UiEvent::Message(_))).await.pop().unwrap()]);
        assert!(shown[0].contains("**Permissions**"), "{shown:?}");
        assert!(shown[0].contains("- `web` (from --approve): web_fetch from any site"), "{shown:?}");
        assert!(shown[0].contains("- File changes: (all)"), "{shown:?}");
        assert!(shown[0].contains("**Yolo**: off"), "{shown:?}");
        assert_eq!(bridge.session.conversation(), conversation, "nothing of it joins the history");
        assert_eq!(bridge.session.system_prompt(), system, "nor the system prompt");
    }

    // #82 review: config ["web", "netwrk"]: web is seeded and listed, netwrk is warned about and listed nowhere.
    #[tokio::test]
    async fn an_unknown_config_scope_is_warned_about_and_not_listed() {
        let dirs = Dirs::new();
        // No config file: the notice ends with setup opening, as in the test below.
        let mut s = startup(&dirs, None, vec![], None);
        (s.pre_approved, s.approval_problems) = merge_pre_approved(vec!["web".into(), "netwrk".into()], &[]);
        let (tx, mut rx) = unbounded_channel();
        let bridge = Bridge::start(s, tx).unwrap();
        bridge.announce(None);
        let seen = until(&mut rx, |e| matches!(e, UiEvent::OpenSetup(_))).await;
        let notice: Vec<String> = seen
            .iter()
            .filter_map(|e| if let UiEvent::Message(m) = e { m.notice.as_ref() } else { None })
            .flat_map(|n| {
                n.items.iter().flat_map(|i| std::iter::once(i.text.clone()).chain(i.detail.clone().unwrap_or_default()))
            })
            .collect();
        let notice = notice.join("\n");
        assert!(notice.contains("Pre-approved for this session: web\n"), "{notice}");
        assert!(notice.contains("Unknown --approve scope \"netwrk\""), "warned: {notice}");
        assert!(bridge.session.permissions().pre_approved == ["web"]);
        Port(bridge.clone()).run_command("/permissions".into());
        let shown = texts(&[until(&mut rx, |e| matches!(e, UiEvent::Message(_))).await.pop().unwrap()]);
        assert!(shown[0].contains("- `web`"), "{shown:?}");
        assert!(!shown[0].contains("netwrk"), "{shown:?}");
        assert!(!bridge.session.system_prompt().contains("netwrk"));
    }

    // #98: the startup notice names what's pre-approved, which extra folders are writable, and any problem.
    #[tokio::test]
    async fn the_startup_notice_names_pre_approved_scopes_and_writable_folders() {
        let dirs = Dirs::new();
        let mut s = startup(&dirs, None, vec![], None);
        s.pre_approved = vec!["web".into(), "network".into()];
        s.writable = vec![dirs.config.join("beads")];
        s.approval_problems = vec!["Refusing writable sandbox folder \"~/.ssh\": it is, or holds, a protected path.".into()];
        let (tx, mut rx) = unbounded_channel();
        let bridge = Bridge::start(s, tx).unwrap();
        bridge.announce(None);
        let seen = until(&mut rx, |e| matches!(e, UiEvent::OpenSetup(_))).await;
        let (texts, details): (Vec<String>, Vec<String>) = seen
            .iter()
            .filter_map(|e| if let UiEvent::Message(m) = e { m.notice.as_ref() } else { None })
            .map(|n| {
                (
                    n.items.iter().map(|i| i.text.clone()).collect::<Vec<_>>().join("\n"),
                    n.items.iter().flat_map(|i| i.detail.clone().unwrap_or_default()).collect::<Vec<_>>().join("\n"),
                )
            })
            .fold((Vec::new(), Vec::new()), |(mut a, mut b), (t, d)| {
                a.push(t);
                b.push(d);
                (a, b)
            });
        let text = texts.join("\n");
        let detail = details.join("\n");
        assert!(text.contains("Pre-approved for this session: web, network"), "{text}");
        assert!(text.contains("Writable in the sandbox besides the project"), "{text}");
        assert!(text.contains("A problem with your pre-approved scopes or writable folders"), "{text}");
        assert!(detail.contains("Refusing writable sandbox folder"), "{detail}");
        assert!(
            detail.contains("Protected paths, package.json lifecycle scripts, mesh wires and tainted egress still ask"),
            "{detail}"
        );
    }

    #[test]
    fn setup_keeps_the_saved_key_and_drops_another_providers_endpoint() {
        let file = FileConfig {
            provider: Some(ProviderKind::Ollama),
            model: Some("m".into()),
            base_url: Some("http://gpu:11434".into()),
            api_key: Some("sk-or-v1-0123456789abcdef".into()),
            ..FileConfig::default()
        };
        let answer = SetupAnswer { provider: ProviderId::OpenRouter, model: "z-ai/glm-5.3".into(), api_key: None };
        let next = setup_file(Some(&file), &answer);
        assert_eq!(next.base_url, None);
        assert_eq!(next.api_key, file.api_key);
        let same = setup_file(Some(&file), &SetupAnswer { provider: ProviderId::Ollama, model: "n".into(), api_key: None });
        assert_eq!(same.base_url.as_deref(), Some("http://gpu:11434"));

        let env = Env::from([("OPENROUTER_API_KEY".to_string(), "sk-or-v1-fromtheenvironment".to_string())]);
        let ctx = setup_context(SetupStart::Reconfigure, Some(&file), &resolve_config(Some(&file), &env), &env);
        assert_eq!(ctx.saved_keys, vec![(ProviderId::OpenRouter, "sk-or-v1-0…cdef".to_string())]);
        assert_eq!(ctx.env_keys, [(ProviderId::OpenRouter, "sk-or-v1-f…ment".to_string())]);
        assert!(!format!("{ctx:?}").contains("fromtheenvironment"), "keys reach the UI masked");
    }

    /// #275: the user's endpoints are offered after the built-in providers, without a key step; choosing one saves its
    /// name and keeps every endpoint, and choosing a built-in one again clears the name.
    #[test]
    fn setup_offers_custom_providers_and_saves_the_choice_by_name() {
        let file = FileConfig::from_value(&serde_json::json!({
            "provider": "openrouter", "model": "z-ai/glm-5.3",
            "providers": {"acme-gateway": {"baseUrl": "https://llm.acme.internal/v1", "models": ["acme-large"]}}
        }))
        .unwrap();
        let env = Env::new();
        let ctx = setup_context(SetupStart::Reconfigure, Some(&file), &resolve_config(Some(&file), &env), &env);
        let acme = ctx.presets.last().unwrap();
        assert_eq!(acme.id, ProviderId::Custom("acme-gateway".into()));
        assert_eq!((acme.key_env.as_ref(), acme.default_model.as_str(), acme.sign_in), (None, "acme-large", false));
        let answer = SetupAnswer { provider: acme.id.clone(), model: "acme-large".into(), api_key: None };
        let chosen = setup_file(Some(&file), &answer);
        assert_eq!((chosen.provider, chosen.custom_provider.as_deref()), (Some(ProviderKind::Custom), Some("acme-gateway")));
        assert_eq!(chosen.to_value()["provider"], "acme-gateway");
        assert_eq!(chosen.providers, file.providers);
        let ctx = setup_context(SetupStart::Model, Some(&chosen), &resolve_config(Some(&chosen), &env), &env);
        assert_eq!(ctx.current, Some((ProviderId::Custom("acme-gateway".into()), "acme-large".into())));
        let back = setup_file(Some(&chosen), &SetupAnswer { provider: ProviderId::OpenRouter, model: "m".into(), api_key: None });
        assert_eq!((back.provider, back.custom_provider), (Some(ProviderKind::OpenRouter), None));
    }

    /// #159: Z.ai and ChatGPT are offered when their switch is on (ChatGPT's on and Z.ai's off by default), or when the
    /// config already uses one; Kimi, Qwen and DeepSeek always, and (#276) Anthropic right after OpenRouter. A plan's key
    /// goes to its own field.
    #[test]
    fn setup_offers_the_plans_behind_their_switches_and_keeps_keys_apart() {
        let ids = |file: Option<&FileConfig>| {
            let env = Env::new();
            let ctx = setup_context(SetupStart::Reconfigure, file, &resolve_config(file, &env), &env);
            ctx.presets.iter().map(|p| p.id.clone()).collect::<Vec<_>>()
        };
        let mut expected = vec![ProviderId::OpenRouter, ProviderId::Anthropic];
        if marv_provider::offered::ZAI_CODING_PLAN {
            expected.push(ProviderId::Zai);
        }
        if marv_provider::offered::CHATGPT_SIGN_IN {
            expected.push(ProviderId::ChatGpt);
        }
        expected.extend([ProviderId::Kimi, ProviderId::Qwen, ProviderId::DeepSeek, ProviderId::Ollama]);
        assert_eq!(ids(None), expected);
        let zai = FileConfig { provider: Some(ProviderKind::Zai), ..FileConfig::default() };
        assert!(ids(Some(&zai)).contains(&ProviderId::Zai), "a config that uses it keeps it in setup");

        let file = FileConfig { api_key: Some("sk-or-keep".into()), ..FileConfig::default() };
        let answer = SetupAnswer { provider: ProviderId::Zai, model: "glm-5.3".into(), api_key: Some("zai-new".into()) };
        let next = setup_file(Some(&file), &answer);
        assert_eq!((next.api_key.as_deref(), next.zai_api_key.as_deref()), (Some("sk-or-keep"), Some("zai-new")));
        let answer =
            SetupAnswer { provider: ProviderId::Anthropic, model: "claude-opus-5-5".into(), api_key: Some("sk-ant-new".into()) };
        let next = setup_file(Some(&file), &answer);
        assert_eq!((next.api_key.as_deref(), next.anthropic_api_key.as_deref()), (Some("sk-or-keep"), Some("sk-ant-new")));
    }

    #[test]
    fn approvals_carry_the_protected_paths_reason() {
        let request = marv_tools::ApprovalRequest {
            reason: false,
            persists: false,
            tool: "write_file".into(),
            label: ".envrc".into(),
            preview: marv_tools::Preview { title: "Create .envrc".into(), ..Default::default() },
            scope: marv_tools::Scope { key: "files".into(), description: "file changes".into() },
            agent: Some("implementer · Task 2".into()),
            network: false,
            once: true,
            must_ask: true,
            protected: marv_sandbox::protected::rule_for_relative(Path::new(".envrc")),
            door: None,
        };
        let shown = approval_request(&request);
        assert!(shown.preview.warning.unwrap().starts_with("changes .envrc"));
        assert_eq!((shown.agent.as_deref(), shown.once), (Some("implementer · Task 2"), true));
        // The TUI's queue needs `must_ask` too: an "always" on another request never answers this one.
        assert!(shown.must_ask);
    }

    /// #77: the session's one prompt for a call and its new wire reaches the TUI as "Yes (wire it)" or "No".
    #[test]
    fn a_call_needing_a_new_wire_shows_yes_wire_it_or_no() {
        use marv_mesh::{PlugId, ReceptacleName, WireMode, approval::WireRequest};
        let request = WireRequest {
            from: PlugId::new("parent").unwrap(),
            to: ReceptacleName::new("peer.web.agent.parent.inbox").unwrap(),
            mode: WireMode::Send,
            asked_by: PlugId::new("parent").unwrap(),
        };
        let call = marv_tools::Preview { title: "Send a message".into(), text: Some("hi".into()), ..Default::default() };
        let shown = approval_request(&marv_session::mesh::call_wire_approval(&request, call));
        assert_eq!(marv_session::mesh::MESH_WIRE_CALL, marv_tui::ui::approval::MESH_WIRE_CALL);
        let view = marv_tui::ui::approval::ApprovalView::new(shown, 0, true);
        let labels: Vec<&str> = view.select.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, ["Yes (wire it)", "No"]);
    }

    /// #185: a model's call (run_tool's request sets `reason`) reaches the TUI still offering "No, and say why";
    /// the step-limit question, /undo and a call needing a new wire don't.
    #[test]
    fn only_a_models_call_offers_a_reason_in_the_tui() {
        use marv_mesh::{PlugId, ReceptacleName, WireMode, approval::WireRequest};
        use marv_session::checkpoints::store::{Checkpoint, CheckpointKind};
        let model_call = marv_tools::ApprovalRequest {
            reason: true,
            persists: false,
            tool: "bash".into(),
            label: "bun test".into(),
            preview: marv_tools::Preview {
                title: "Run a command".into(),
                command: Some("bun test".into()),
                ..Default::default()
            },
            scope: marv_tools::Scope { key: "bash::bun test".into(), description: "this exact command".into() },
            agent: None,
            network: false,
            once: false,
            must_ask: false,
            protected: None,
            door: None,
        };
        let shown = approval_request(&model_call);
        assert!(shown.reason);
        let view = marv_tui::ui::approval::ApprovalView::new(shown, 0, true);
        assert!(view.select.items.iter().any(|i| i.label.starts_with("No, and say why")));

        let checkpoint =
            |kind| Checkpoint { sha: "a".into(), tree: "b".into(), turn: 1, kind, label: "x".into(), nested: Vec::new() };
        let undo = marv_session::UndoPlan {
            turn: 1,
            label: "add the parser".into(),
            before: checkpoint(CheckpointKind::Before),
            after: checkpoint(CheckpointKind::After),
            files: Vec::new(),
            not_restored: Vec::new(),
            head: "a".into(),
            targets: Default::default(),
        };
        let wire = WireRequest {
            from: PlugId::new("parent").unwrap(),
            to: ReceptacleName::new("peer.web.agent.parent.inbox").unwrap(),
            mode: WireMode::Send,
            asked_by: PlugId::new("parent").unwrap(),
        };
        let call = marv_tools::Preview { title: "Send a message".into(), ..Default::default() };
        for request in [
            marv_session::runner::step_limit_request(25, 25),
            marv_session::undo_request(&undo),
            marv_session::mesh::call_wire_approval(&wire, call),
        ] {
            let tool = request.tool.clone();
            let shown = approval_request(&request);
            assert!(!shown.reason, "{tool}");
            let view = marv_tui::ui::approval::ApprovalView::new(shown, 0, true);
            assert!(!view.select.items.iter().any(|i| i.label.contains("say why")), "{tool}");
        }
    }

    /// #185: a call declined with a reason shows declined (it didn't run), not done, though the turn goes on.
    #[test]
    fn a_call_declined_with_a_reason_shows_declined() {
        let result =
            || ToolResult { output: marv_tools::declined_because("not now"), summary: Some("declined".into()), is_error: false };
        let mut run = marv_agent::ToolRun::new(result(), "bun test");
        run.approval = marv_agent::ApprovalRecord::Declined;
        assert!(!run.declined);
        assert_eq!(tool_status(&run).status, view::ToolState::Declined);
        let ran =
            marv_agent::ToolRun { approval: marv_agent::ApprovalRecord::Yes, ..marv_agent::ToolRun::new(result(), "bun test") };
        assert_eq!(tool_status(&ran).status, view::ToolState::Done);
    }

    #[test]
    fn tool_entries_show_a_failures_message_and_subagents_keep_their_title() {
        let call = ToolCall { id: "a1".into(), name: "agent".into(), arguments: "{}".into() };
        let failed = marv_agent::ToolRun::new(
            ToolResult { output: "No such file\nmore".into(), summary: Some("error".into()), is_error: true },
            "x.ts",
        );
        let status = tool_status(&failed);
        assert_eq!((status.status, status.summary.as_deref()), (view::ToolState::Error, Some("No such file")));

        let mut map = TurnMap::default();
        let t = || view::Totals { requests: 3, ..Default::default() };
        let last = || {
            Some(marv_core::Usage {
                prompt_tokens: 10,
                completion_tokens: 1,
                cached_tokens: None,
                cost: None,
                cache_write_tokens: None,
            })
        };
        map_event(SessionEvent::Loop(LoopEvent::ToolStart { call, label: "general-purpose · fix".into() }), &mut map, &t, &last);
        let out = map_event(
            SessionEvent::Subagent { call_id: "a1".into(), event: LoopEvent::Usage(Default::default(), Default::default()) },
            &mut map,
            &t,
            &last,
        );
        assert!(matches!(&out[0], UiEvent::Usage { totals, last } if totals.requests == 3 && last.prompt_tokens == 10));
        assert!(matches!(&out[1], UiEvent::Subagent { title, .. } if title == "general-purpose · fix"));
        let tainted = map_event(SessionEvent::Tainted { source: marv_core::Provenance::Web }, &mut map, &t, &last);
        assert!(texts(&tainted)[0].contains("a web page"));
    }

    #[test]
    fn the_main_agents_plan_call_pins_its_list_and_a_subagents_doesnt() {
        let call = ToolCall { id: "p1".into(), name: "plan".into(), arguments: "{}".into() };
        let mut run = marv_agent::ToolRun::new(
            ToolResult { output: "Plan saved: 0 of 1 done; now: A.".into(), summary: Some("0/1 done".into()), is_error: false },
            "Plan",
        );
        let items = vec![marv_tools::PlanItem { text: "A".into(), status: marv_tools::PlanStatus::InProgress }];
        run.display = Some(Arc::new(marv_session::ToolDisplay { diff: None, plan: Some(items) }));
        let mut map = TurnMap::default();
        let (t, last) = (view::Totals::default, || None);
        let ended = LoopEvent::ToolEnd { call: call.clone(), run: run.clone() };
        let out = map_event(SessionEvent::Loop(ended.clone()), &mut map, &t, &last);
        let expected = vec![view::PlanItem { text: "A".into(), status: view::PlanStatus::InProgress }];
        assert!(matches!(&out[..], [UiEvent::ToolEnd { .. }, UiEvent::Plan(items)] if *items == expected));
        let sub = map_event(SessionEvent::Subagent { call_id: "a1".into(), event: ended }, &mut map, &t, &last);
        assert!(!sub.iter().any(|e| matches!(e, UiEvent::Plan(_))));
        // A failed call (no list) changes nothing.
        let failed = marv_agent::ToolRun::new(ToolResult { output: "x".into(), summary: None, is_error: true }, "Plan");
        let out = map_event(SessionEvent::Loop(LoopEvent::ToolEnd { call, run: failed }), &mut map, &t, &last);
        assert!(!out.iter().any(|e| matches!(e, UiEvent::Plan(_))));
    }

    // Marv tests/app.test.tsx "MCP servers", "MCP logins (#18)" and "/mcp add, search and remove" (#27). Nothing
    // leaves the machine: npm, PyPI, the registry and GitHub are the install fixtures, `npx` is a shell script that
    // logs how it was run and speaks MCP over stdio, the OAuth server is a local fake, and the browser is a test's.
    mod mcp {
        use super::*;
        use marv_mcp::install::proposal::{Fetched, ResolveDeps};
        use std::collections::HashMap as Map;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_util::sync::CancellationToken;

        const NPM_FILESYSTEM: &str = include_str!("../../marv-mcp/src/install/fixtures/npm-server-filesystem.json");
        const REGISTRY_SEARCH: &str = include_str!("../../marv-mcp/src/install/fixtures/registry-search.json");

        /// The resolvers' network, from the fixtures.
        #[derive(Default)]
        struct Net {
            asked: Mutex<Vec<String>>,
            readme: Option<String>,
        }
        #[async_trait]
        impl ResolveDeps for Net {
            async fn get(&self, url: &str, _a: &str, _m: usize, _c: &CancellationToken) -> marv_mcp::Result<Fetched> {
                self.asked.lock().unwrap().push(url.to_string());
                let body = if url.starts_with("http://fake/npm/@modelcontextprotocol%2Fserver-filesystem")
                    || url.starts_with("http://fake/npm/@modelcontextprotocol/server-filesystem")
                {
                    NPM_FILESYSTEM
                } else if url.starts_with("http://fake/registry/v0/servers?") {
                    REGISTRY_SEARCH
                } else {
                    return Ok(Fetched { status: 404, body: "{\"error\":\"Not found\"}".into() });
                };
                Ok(Fetched { status: 200, body: body.into() })
            }
            async fn readme(&self, _o: &str, _r: &str, _c: &CancellationToken) -> marv_mcp::Result<Option<String>> {
                Ok(self.readme.clone())
            }
            fn npm_registry(&self) -> &str {
                "http://fake/npm"
            }
            fn pypi(&self) -> &str {
                "http://fake/pypi"
            }
            fn registry(&self) -> &str {
                "http://fake/registry"
            }
            fn now_ms(&self) -> u64 {
                1_791_806_400_000 // 2026-10-12T12:00:00Z, as the fixtures expect
            }
            fn cancel(&self) -> CancellationToken {
                CancellationToken::new()
            }
        }

        /// A stdio MCP server in sh with one tool, `read`; it logs its name and arguments to `log`. The handshake is
        /// told by its `protocolVersion` (tests/guards' `server_instructions_never_leave_the_parser` keeps the
        /// method's name out of this crate).
        fn fake_server(path: &Path, log: &Path) {
            let script = format!(
                r#"#!/bin/sh
echo "$(basename "$0") $*" >> '{}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"protocolVersion"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-06-18","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"fake","version":"1.0.0"}}}}}}\n' "$id" ;;
    *'"method":"tools/list"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{{"name":"read","description":"Reads.","inputSchema":{{"type":"object","properties":{{}}}}}}]}}}}\n' "$id" ;;
    *) [ -n "$id" ] && printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id" ;;
  esac
done
"#,
                log.display()
            );
            marv_tools::github::fake::write_executable(path, &script);
        }

        struct Mcp {
            port: Port,
            rx: UnboundedReceiver<UiEvent>,
            mcp: McpHandle,
            opened: Arc<Mutex<Vec<String>>>,
            net: Arc<Net>,
            log: PathBuf,
            bin: PathBuf,
        }

        impl Mcp {
            fn bridge(&self) -> &Arc<Bridge> {
                &self.port.0
            }
            /// Events until a message containing `part`; their texts.
            async fn says(&mut self, part: &str) -> Vec<String> {
                let seen = until(&mut self.rx, |e| matches!(e, UiEvent::Message(m) if m.text.contains(part))).await;
                texts(&seen)
            }
            /// Events until a notice whose items mention `part`; that notice.
            async fn notice(&mut self, part: &str) -> Notice {
                let has = |e: &UiEvent| {
                    matches!(e, UiEvent::Message(view::Message { notice: Some(n), .. })
                    if n.items.iter().any(|i| i.text.contains(part)))
                };
                let seen = until(&mut self.rx, has).await;
                let Some(UiEvent::Message(view::Message { notice: Some(n), .. })) = seen.last() else { unreachable!() };
                n.clone()
            }
            async fn approval(&mut self) -> (ApprovalId, view::ApprovalRequest) {
                let seen = until(&mut self.rx, |e| matches!(e, UiEvent::Approval { .. })).await;
                let Some(UiEvent::Approval { id, request }) = seen.last() else { unreachable!() };
                (*id, request.clone())
            }
            fn mcp_file(&self, dirs: &Dirs) -> Value {
                serde_json::from_str(&std::fs::read_to_string(dirs.config.join("mcp.json")).unwrap()).unwrap()
            }
            fn ran(&self) -> String {
                std::fs::read_to_string(&self.log).unwrap_or_default()
            }
        }

        /// A bridge as `run` makes it: an MCP manager even with no servers, so `/mcp add` can start the first.
        fn start(dirs: &Dirs, project_servers: Option<Value>, net: Net) -> Mcp {
            let bin = dirs.base.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let log = dirs.base.join("ran.log");
            fake_server(&bin.join("npx"), &log);
            fake_server(&bin.join("fake-mcp"), &log);
            if let Some(servers) = project_servers {
                std::fs::write(dirs.project.join(".mcp.json"), json!({ "mcpServers": servers }).to_string()).unwrap();
            }
            let mut s = startup(dirs, Some(asks()), vec![], None);
            s.env = [
                ("PATH".to_string(), format!("{}:/usr/bin:/bin", bin.display())),
                ("OPENROUTER_API_KEY".to_string(), "sk-or-test".to_string()),
            ]
            .into();
            let (mcp, problems) = start_mcp(&s.root, &s.home, &s.config_dir, &s.env);
            assert_eq!(problems, Vec::<String>::new());
            s.mcp = Some(mcp.clone());
            let net = Arc::new(net);
            let deps = net.clone();
            s.mcp_deps = Arc::new(move |_cancel| deps.clone() as Arc<dyn ResolveDeps>);
            let opened = Arc::new(Mutex::new(Vec::new()));
            let o = opened.clone();
            s.open_url = Arc::new(move |url| o.lock().unwrap().push(url.to_string()));
            let (tx, rx) = unbounded_channel();
            let bridge = Bridge::start(s, tx).unwrap();
            bridge.watch_mcp();
            Mcp { port: Port(bridge), rx, mcp, opened, net, log, bin }
        }

        use serde_json::json;

        #[tokio::test]
        async fn a_projects_server_waits_for_mcp_trust_and_says_so() {
            let dirs = Dirs::new();
            let fake = dirs.base.join("bin/fake-mcp");
            let mut t = start(
                &dirs,
                Some(json!({ "test": { "command": fake, "args": ["--key=${OPENROUTER_API_KEY}"] } })),
                Net::default(),
            );
            let notice = t.notice("you haven't trusted yet").await;
            assert_eq!((notice.title.as_str(), notice.tone), ("MCP · 1 note", NoticeTone::Warning));
            assert_eq!(notice.items[0].text, "This project's .mcp.json lists 1 MCP server you haven't trusted yet");
            let detail = notice.items[0].detail.clone().unwrap();
            assert!(detail[0].starts_with("test ("), "{detail:?}");
            assert!(detail[0].ends_with(", which reads $OPENROUTER_API_KEY from your environment"), "{detail:?}");
            assert_eq!(detail[1], "They'd run with your permissions, outside the sandbox. /mcp trust starts them.");
            assert!(t.ran().is_empty(), "nothing ran before the trust");

            t.port.run_command("/mcp trust".into());
            let said = t.says("test: connected").await;
            assert!(said.contains(&"Starting test…".to_string()), "{said:?}");
            assert_eq!(said.last().unwrap(), "test: connected · 1 tools");
            assert!(t.ran().starts_with("fake-mcp --key="));
            let trust = marv_mcp::trust::McpTrust::new(dirs.config.join("mcp-trust.json"));
            let include = marv_mcp::config::Include { personal: true, project: true };
            let env = t.bridge().env.clone();
            let config = marv_mcp::config::load_mcp_config(&dirs.project, &dirs.config, &env, include).servers.remove(0);
            assert!(trust.is_trusted(&project_key(&dirs.project), &config));
            t.port.run_command("/mcp trust".into());
            t.says("No MCP servers are waiting to be trusted (/mcp lists them).").await;
            t.mcp.close().await;
        }

        #[tokio::test]
        async fn mcp_add_shows_one_approval_with_the_command_and_the_json_and_no_writes_nothing() {
            let dirs = Dirs::new();
            let mut t = start(&dirs, None, Net::default());
            t.port.run_command("/mcp add @modelcontextprotocol/server-filesystem".into());
            let (id, request) = t.approval().await;
            assert!(request.once, "no \"don't ask again\"");
            assert_eq!(request.preview.title, "Add MCP server \"filesystem\" to ~/.marv/mcp.json (yours, every project)");
            assert_eq!(request.preview.command.as_deref(), Some("npx -y @modelcontextprotocol/server-filesystem@2026.1.14"));
            let text = request.preview.text.clone().unwrap();
            assert!(text.contains("2026.1.14, published 2026-01-14"), "{text}");
            assert!(text.contains("writes   \"filesystem\": {\"command\":\"npx\""), "{text}");
            assert!(
                request
                    .preview
                    .note
                    .as_deref()
                    .unwrap()
                    .starts_with("runs outside the sandbox, with your permissions and network")
            );
            t.port.answer(id, view::Decision::No);
            t.says("Not added: filesystem.").await;
            assert!(!dirs.config.join("mcp.json").exists());
            assert!(t.mcp.status().is_empty());
            assert!(t.ran().is_empty());
        }

        #[tokio::test]
        async fn yes_writes_exactly_the_entry_shown_starts_it_and_mcp_remove_takes_it_out() {
            let dirs = Dirs::new();
            let mut t = start(&dirs, None, Net::default());
            t.port.run_command("/mcp add @modelcontextprotocol/server-filesystem".into());
            let seen = until(&mut t.rx, |e| matches!(e, UiEvent::Approval { .. })).await;
            assert!(seen.contains(&UiEvent::Busy(Some("Looking up @modelcontextprotocol/server-filesystem…".into()))));
            let Some(UiEvent::Approval { id, request }) = seen.last() else { unreachable!() };
            let shown = request.preview.text.clone().unwrap();
            t.port.answer(*id, view::Decision::Yes);
            let said = t.says("connected · 1 tool").await;
            assert!(said.contains(&"Starting filesystem…".to_string()));
            assert_eq!(
                said.last().unwrap(),
                "Added filesystem to ~/.marv/mcp.json: connected · 1 tool. Marv can use it from your next message."
            );
            let written = t.mcp_file(&dirs)["mcpServers"]["filesystem"].clone();
            let shown_json = shown.rsplit_once("writes   \"filesystem\": ").unwrap().1;
            assert_eq!(serde_json::from_str::<Value>(shown_json).unwrap(), written, "exactly the entry shown");
            let home = dirs.base.join("home");
            assert_eq!(t.ran().trim(), "npx -y @modelcontextprotocol/server-filesystem@2026.1.14");
            assert!(home.is_dir());
            let status = t.mcp.status();
            assert_eq!(
                (status[0].name.as_str(), status[0].source, status[0].state),
                ("filesystem", marv_mcp::config::ServerSource::Personal, marv_mcp::manager::McpState::Connected)
            );
            assert!(t.mcp.specs().iter().any(|s| s.name == "mcp__filesystem__read"));

            // A name you already have is refused before asking.
            t.port.run_command("/mcp add @modelcontextprotocol/server-filesystem".into());
            let said = t.says("Couldn't add the server").await;
            assert!(said.last().unwrap().contains("You already have a server named \"filesystem\""));
            assert!(said.last().unwrap().contains("--name"));

            t.port.run_command("/mcp remove filesystem".into());
            let said = t.says("Removed filesystem").await;
            assert_eq!(
                said.last().unwrap(),
                "Removed filesystem from ~/.marv/mcp.json and stopped it. Its tools stay listed (failing) until /clear or a restart."
            );
            assert_eq!(t.mcp_file(&dirs)["mcpServers"], json!({}));
            assert_eq!(t.mcp.status()[0].state, marv_mcp::manager::McpState::Removed);
            // Removed in this conversation: it can't come back until the next one.
            t.port.run_command("/mcp add @modelcontextprotocol/server-filesystem".into());
            let said = t.says("Couldn't add the server").await;
            assert!(said.last().unwrap().contains("was removed in this conversation"), "{said:?}");
            t.mcp.close().await;
        }

        #[tokio::test]
        async fn lookups_that_fail_bad_options_and_unset_variables() {
            let dirs = Dirs::new();
            let mut t = start(&dirs, None, Net::default());
            t.port.run_command("/mcp add nope".into());
            let said = t.says("Couldn't add the server").await;
            assert!(said.last().unwrap().contains("no npm package named nope"), "{said:?}");
            assert!(!dirs.config.join("mcp.json").exists());

            let asked = t.net.asked.lock().unwrap().len();
            t.port.run_command("/mcp add weather --env API_KEY=sk-123".into());
            t.says("--env takes a variable's name").await;
            assert_eq!(t.net.asked.lock().unwrap().len(), asked, "nothing was looked up");

            // An unset ${VAR}: written, not started, and Marv says to set it and restart.
            t.port.run_command("/mcp add @modelcontextprotocol/server-filesystem --env NOT_SET_HERE".into());
            let (id, request) = t.approval().await;
            assert!(request.preview.text.unwrap().contains("NOT_SET_HERE (not set"));
            t.port.answer(id, view::Decision::Yes);
            let said = t.says("restart Marv").await;
            assert_eq!(
                said.last().unwrap(),
                "Added filesystem to ~/.marv/mcp.json, but didn't start it: ${NOT_SET_HERE} isn't set. Set it in your shell and restart Marv."
            );
            assert_eq!(t.mcp_file(&dirs)["mcpServers"]["filesystem"]["env"], json!({"NOT_SET_HERE": "${NOT_SET_HERE}"}));
            assert!(t.mcp.status().is_empty());
        }

        #[tokio::test]
        async fn a_name_this_projects_mcp_json_uses_is_refused_before_asking() {
            let dirs = Dirs::new();
            let fake = dirs.base.join("bin/fake-mcp");
            let mut t = start(&dirs, Some(json!({ "filesystem": { "command": fake } })), Net::default());
            t.notice("you haven't trusted yet").await;
            t.port.run_command("/mcp add @modelcontextprotocol/server-filesystem".into());
            let said = t.says("Couldn't add the server").await;
            assert!(said.last().unwrap().contains("This project has a server named \"filesystem\": pick another with --name."));
            assert!(!dirs.config.join("mcp.json").exists());
            // And /mcp remove points at the project's file.
            t.port.run_command("/mcp remove filesystem".into());
            t.says("\"filesystem\" is this project's server: remove it from .mcp.json.").await;
            t.port.run_command("/mcp remove nope".into());
            t.says("You have no server named \"nope\" in ~/.marv/mcp.json (/mcp lists them).").await;
        }

        #[tokio::test]
        async fn a_readme_naming_several_servers_lists_them_and_search_prints_the_registrys_matches() {
            let dirs = Dirs::new();
            let servers = json!({"mcpServers": {"a": {"command": "npx", "args": ["-y", "weather-mcp"]}, "b": {"command": "uvx", "args": ["mcp-server-fetch"]}}});
            let readme = format!("# Weather\n\n```json\n{servers}\n```\n");
            let mut t = start(&dirs, None, Net { readme: Some(readme), ..Net::default() });
            t.port.run_command("/mcp add https://github.com/acme/weather".into());
            let seen = until(&mut t.rx, |e| matches!(e, UiEvent::Message(m) if m.text.contains("names several servers"))).await;
            let Some(UiEvent::Message(m)) = seen.last() else { unreachable!() };
            assert!(m.markdown);
            assert!(m.text.contains("- `/mcp add weather-mcp`"), "{}", m.text);
            assert!(m.text.contains("- `/mcp add pypi:mcp-server-fetch`"), "{}", m.text);

            t.port.run_command("/mcp search filesystem".into());
            let seen = until(&mut t.rx, |e| matches!(e, UiEvent::Message(m) if m.text.contains("MCP Registry"))).await;
            assert!(seen.contains(&UiEvent::Busy(Some("Searching the MCP Registry…".into()))));
            let said = texts(&seen);
            assert!(said.last().unwrap().contains("isn't curated"));
            assert!(said.last().unwrap().contains("`/mcp add io.modelcontextprotocol/filesystem`"));
        }

        #[tokio::test]
        async fn esc_stops_a_lookup_and_nothing_is_added() {
            let dirs = Dirs::new();
            let mut t = start(&dirs, None, Net::default());
            t.port.run_command("/mcp add @modelcontextprotocol/server-filesystem".into());
            let (id, _) = t.approval().await;
            // Esc at the approval: the App declines it and aborts.
            t.port.answer(id, view::Decision::No);
            t.port.abort();
            let said = t.says("filesystem").await;
            assert!(said.last().unwrap() == "Not added: filesystem." || said.last().unwrap() == "Stopped: nothing was added.");
            assert!(!dirs.config.join("mcp.json").exists());
        }

        // ---- logins (Marv #18), against a local OAuth server ----

        /// An MCP server that is its own OAuth authorization server: metadata, registration, an `/authorize` that
        /// redirects straight back, `/token`, `/revoke`. Tokens are random; `/mcp` wants one.
        struct OAuth {
            base: String,
            revoked: Arc<Mutex<Vec<String>>>,
            /// Every token stops working and refreshes are refused (a login that ran out).
            expired: Arc<AtomicBool>,
        }

        async fn oauth_server() -> OAuth {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            let (tokens, revoked) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
            let expired = Arc::new(AtomicBool::new(false));
            let (b, tk, rv, ex) = (base.clone(), tokens.clone(), revoked.clone(), expired.clone());
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let (b, tk, rv, ex) = (b.clone(), tk.clone(), rv.clone(), ex.clone());
                    tokio::spawn(async move {
                        let _ = oauth_one(stream, &b, &tk, &rv, ex.load(Ordering::SeqCst)).await;
                    });
                }
            });
            OAuth { base, revoked, expired }
        }

        fn form(body: &str) -> Map<String, String> {
            url_pairs(body)
        }

        fn url_pairs(query: &str) -> Map<String, String> {
            query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), percent_decode(v))).collect()
        }

        fn percent_decode(v: &str) -> String {
            let b = v.replace('+', " ").into_bytes();
            let mut out = Vec::new();
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'%'
                    && let Some(n) =
                        std::str::from_utf8(&b[i + 1..(i + 3).min(b.len())]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    out.push(n);
                    i += 3;
                    continue;
                }
                out.push(b[i]);
                i += 1;
            }
            String::from_utf8_lossy(&out).into_owned()
        }

        fn percent_encode(v: &str) -> String {
            v.bytes()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || b"-._~".contains(&c) { (c as char).to_string() } else { format!("%{c:02X}") }
                })
                .collect()
        }

        async fn oauth_one(
            mut stream: tokio::net::TcpStream,
            base: &str,
            tokens: &Mutex<Vec<String>>,
            revoked: &Mutex<Vec<String>>,
            expired: bool,
        ) -> std::io::Result<()> {
            let (method, target, headers, body) = read_request(&mut stream).await?;
            let (path, query) = target.split_once('?').unwrap_or((&target, ""));
            let json = |status: u16, v: Value| {
                (status, vec![("content-type".to_string(), "application/json".to_string())], v.to_string())
            };
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let random = || format!("{:08x}", NEXT.fetch_add(1, Ordering::SeqCst) * 2_654_435_761 % 4_294_967_291);
            let (status, extra, body) = match (method.as_str(), path) {
                ("POST", "/mcp") => {
                    let auth = headers.get("authorization").cloned().unwrap_or_default();
                    let ok =
                        !expired && auth.strip_prefix("Bearer ").is_some_and(|t| tokens.lock().unwrap().iter().any(|k| k == t));
                    if !ok {
                        let www = format!("Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\"");
                        (401, vec![("www-authenticate".to_string(), www)], "unauthorized".to_string())
                    } else {
                        let message: Value = serde_json::from_str(&body).unwrap_or_default();
                        let result = match message["method"].as_str().unwrap_or_default() {
                            // The handshake (see `fake_server`).
                            _ if message["params"]["protocolVersion"].is_string() => {
                                json!({"protocolVersion": message["params"]["protocolVersion"], "capabilities": {"tools": {}}, "serverInfo": {"name": "remote", "version": "1"}})
                            }
                            "tools/list" => {
                                json!({"tools": [{"name": "echo", "description": "Echo.", "inputSchema": {"type": "object", "properties": {}}}]})
                            }
                            _ => json!({}),
                        };
                        match message.get("id") {
                            Some(id) => json(200, json!({"jsonrpc": "2.0", "id": id, "result": result})),
                            None => (202, vec![], String::new()),
                        }
                    }
                }
                (_, "/.well-known/oauth-protected-resource/mcp" | "/.well-known/oauth-protected-resource") => {
                    json(200, json!({"resource": format!("{base}/mcp"), "authorization_servers": [base]}))
                }
                (_, "/.well-known/oauth-authorization-server") => json(
                    200,
                    json!({
                        "issuer": base,
                        "authorization_endpoint": format!("{base}/authorize"),
                        "token_endpoint": format!("{base}/token"),
                        "registration_endpoint": format!("{base}/register"),
                        "revocation_endpoint": format!("{base}/revoke"),
                        "response_types_supported": ["code"],
                        "code_challenge_methods_supported": ["S256"],
                    }),
                ),
                ("POST", "/register") => {
                    let mut v: Value = serde_json::from_str(&body).unwrap_or_default();
                    v["client_id"] = format!("client-{}", random()).into();
                    json(201, v)
                }
                ("GET", "/authorize") => {
                    let q = url_pairs(query);
                    let back = format!(
                        "{}?code=code-{}&state={}",
                        q.get("redirect_uri").cloned().unwrap_or_default(),
                        random(),
                        percent_encode(q.get("state").map_or("", String::as_str))
                    );
                    (302, vec![("location".to_string(), back)], String::new())
                }
                ("POST", "/token") if expired => json(400, json!({"error": "invalid_grant"})),
                ("POST", "/token") => {
                    let (a, r) = (format!("at-{}", random()), format!("rt-{}", random()));
                    tokens.lock().unwrap().push(a.clone());
                    json(200, json!({"access_token": a, "refresh_token": r, "token_type": "Bearer", "expires_in": 3600}))
                }
                ("POST", "/revoke") => {
                    revoked.lock().unwrap().push(form(&body).get("token").cloned().unwrap_or_default());
                    (200, vec![], String::new())
                }
                _ => (404, vec![], "not found".to_string()),
            };
            let mut out = format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n", body.len());
            for (k, v) in extra {
                out.push_str(&format!("{k}: {v}\r\n"));
            }
            out.push_str("\r\n");
            out.push_str(&body);
            stream.write_all(out.as_bytes()).await?;
            stream.shutdown().await
        }

        async fn read_request(
            stream: &mut tokio::net::TcpStream,
        ) -> std::io::Result<(String, String, Map<String, String>, String)> {
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            let end = loop {
                if let Some(i) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i;
                }
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                data.extend_from_slice(&buf[..n]);
            };
            let head = String::from_utf8_lossy(&data[..end]).to_string();
            let mut lines = head.split("\r\n");
            let mut first = lines.next().unwrap_or_default().split(' ');
            let (method, target) = (first.next().unwrap_or_default().to_string(), first.next().unwrap_or("/").to_string());
            let headers: Map<String, String> =
                lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string())).collect();
            let length: usize = headers.get("content-length").and_then(|l| l.parse().ok()).unwrap_or(0);
            let mut body = data[end + 4..].to_vec();
            while body.len() < length {
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&buf[..n]);
            }
            Ok((method, target, headers, String::from_utf8_lossy(&body).into_owned()))
        }

        /// A GET without following redirects: the `location` it answers with.
        async fn location(url: &str) -> String {
            let rest = url.strip_prefix("http://").unwrap();
            let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            let mut stream = tokio::net::TcpStream::connect(host).await.unwrap();
            let request = format!("GET {path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\r\n");
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).await.unwrap();
            answer.split("\r\n").find_map(|l| l.strip_prefix("location: ")).map(str::to_string).unwrap_or_default()
        }

        async fn opened(t: &Mcp) -> String {
            for _ in 0..1000 {
                if let Some(url) = t.opened.lock().unwrap().first().cloned() {
                    return url;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("the login never opened anything");
        }

        async fn remote(dirs: &Dirs) -> (Mcp, OAuth) {
            let server = oauth_server().await;
            std::fs::write(
                dirs.config.join("mcp.json"),
                json!({"mcpServers": {"remote": {"type": "http", "url": format!("{}/mcp", server.base)}}}).to_string(),
            )
            .unwrap();
            (start(dirs, None, Net::default()), server)
        }

        #[tokio::test]
        async fn startup_lists_the_server_that_needs_a_login_and_the_menu_offers_login_and_logout() {
            let dirs = Dirs::new();
            let (mut t, _server) = remote(&dirs).await;
            let notice = t.notice("needs a login").await;
            assert_eq!(notice.title, "MCP · 1 note");
            assert_eq!(notice.items[0].text, "1 MCP server needs a login");
            assert_eq!(notice.items[0].detail.as_deref(), Some(&["remote: /mcp login remote".to_string()][..]));
            let menu: Vec<String> = t.port.commands().into_iter().map(|c| c.name).collect();
            assert!(menu.contains(&"mcp login remote".to_string()) && menu.contains(&"mcp logout remote".to_string()));
        }

        #[tokio::test]
        async fn mcp_login_shows_the_link_opens_it_takes_the_pasted_callback_and_the_code_stays_out() {
            let dirs = Dirs::new();
            let (mut t, server) = remote(&dirs).await;
            t.notice("needs a login").await;
            t.port.run_command("/mcp login remote".into());
            let said = t.says("Log in to remote at 127.0.0.1:").await;
            assert!(said.last().unwrap().contains("paste its address here:\nhttp://127.0.0.1:"), "{said:?}");
            let url = opened(&t).await;
            assert!(url.starts_with(&format!("{}/authorize?", server.base)));
            let pasted = location(&url).await;
            let code = pasted.split("code=").nth(1).unwrap().split('&').next().unwrap().to_string();
            assert!(code.starts_with("code-"));
            assert!(t.port.login_callback(&pasted));
            let seen = until(&mut t.rx, |e| matches!(e, UiEvent::Message(m) if m.text.contains("logged in · connected"))).await;
            assert!(
                seen.iter().any(|e| matches!(e, UiEvent::Message(m) if m.role == Role::User && m.text == "(login callback)"))
            );
            assert!(texts(&seen).contains(&"Got it: finishing the login to remote…".to_string()));
            assert_eq!(
                texts(&seen).last().unwrap(),
                "remote: logged in · connected · 1 tool. Marv can use them from your next message."
            );
            assert!(!format!("{seen:?}").contains(&code), "the code is never shown");
            assert!(t.mcp.specs().iter().any(|s| s.name == "mcp__remote__echo"));

            // The same address again: this login has had its callback.
            assert!(t.port.login_callback(&pasted));
            t.says("No login is waiting for that address (/mcp login <server> starts one). It wasn't sent to the model.").await;

            t.port.run_command("/mcp logout remote".into());
            let said = t.says("Logged out of remote").await;
            assert_eq!(
                said.last().unwrap(),
                "Logged out of remote: its tokens are forgotten. The authorization server revoked the grant."
            );
            assert_eq!(server.revoked.lock().unwrap().len(), 1);
            assert_eq!(t.mcp.status()[0].state, marv_mcp::manager::McpState::NeedsLogin);
            t.port.run_command("/mcp logout remote".into());
            t.says("remote isn't logged in.").await;
            t.mcp.close().await;
        }

        async fn logged_in(t: &mut Mcp) {
            t.notice("needs a login").await;
            t.port.run_command("/mcp login remote".into());
            let url = opened(t).await;
            assert!(t.port.login_callback(&location(&url).await));
            t.says("logged in · connected").await;
        }

        #[tokio::test]
        async fn a_login_that_runs_out_mid_session_is_told_once() {
            let dirs = Dirs::new();
            let (mut t, server) = remote(&dirs).await;
            logged_in(&mut t).await;
            server.expired.store(true, Ordering::SeqCst);
            let echo = t.mcp.tools().iter().find(|tool| tool.name == "mcp__remote__echo").cloned().unwrap();
            for _ in 0..2 {
                let failed = echo.run(Default::default(), CancellationToken::new()).await;
                assert!(failed.unwrap_err().to_string().contains("remote needs a new login: the user can run /mcp login remote"));
            }
            let notice = t.notice("needs a new login").await;
            assert_eq!(notice.items[0].text, "remote needs a new login: /mcp login remote");
            assert_eq!(notice.items[0].detail.as_deref(), Some(&["Its tools fail until then.".to_string()][..]));
            t.port.run_command("/exit".into());
            let rest = until(&mut t.rx, |e| *e == UiEvent::Exit).await;
            assert!(!format!("{rest:?}").contains("needs a new login"), "told once: {rest:?}");
            t.mcp.close().await;
        }

        #[tokio::test]
        async fn a_callback_with_no_login_waiting_is_refused_and_ordinary_text_isnt_taken() {
            let dirs = Dirs::new();
            let mut t = start(&dirs, None, Net::default());
            assert!(!t.port.login_callback("hello"));
            assert!(t.port.login_callback("http://127.0.0.1:5555/callback?code=code-secret&state=abc"));
            let seen = until(&mut t.rx, |e| matches!(e, UiEvent::Message(m) if m.text.starts_with("No login is waiting"))).await;
            assert!(!format!("{seen:?}").contains("code-secret"));
        }

        #[tokio::test]
        async fn a_login_to_an_unknown_server_says_so() {
            let dirs = Dirs::new();
            let mut t = start(&dirs, None, Net::default());
            t.port.run_command("/mcp login nope".into());
            let seen = until(&mut t.rx, |e| matches!(e, UiEvent::Message(_))).await;
            assert!(matches!(seen.last(), Some(UiEvent::Message(m)) if m.is_error), "{seen:?}");
            let _ = (&t.bin, &t.bridge());
        }
    }

    #[test]
    fn startup_problems_are_one_notice_in_the_worst_tone() {
        assert_eq!(startup_notice(vec![]), None);
        let notice = startup_notice(vec![
            (NoticeTone::Warning, hidden_path_folders_item(&["~/.local/share/mise/bin".into()])),
            (NoticeTone::Error, NoticeItem { text: "1 skill couldn't be loaded (see /skills)".into(), detail: None }),
        ])
        .unwrap();
        assert_eq!((notice.title.as_str(), notice.tone), ("Startup · 2 notes", NoticeTone::Error));
        assert_eq!(notice.items[0].text, "1 PATH folder is hidden from the sandbox: ~/.local/share/mise/bin");
    }
}
