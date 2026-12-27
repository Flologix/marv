//! The tool registry: what the model is offered, and how its calls are run.
//!
//! Ports Marv's `src/tools/index.ts` (named `registry` here: `lib.rs` is the crate's index).
//!
//! - Tool specs are built once, so every request sends byte-identical definitions in a stable order (anything else
//!   breaks the prompt cache). Note: `serde_json` without `preserve_order` sorts object keys, so a schema's key order
//!   differs from Marv's (zod's insertion order); it's still byte-stable, which is what the cache needs.
//! - `skill` is offered only when skills exist, `plan` unless the session turned it off (#15), `github` only where the
//!   session has it (#47) (`tool_specs_for`).
//! - `run_tool` never fails: bad JSON, invalid input and `ToolError`s become error results the model can recover from.
//!   Bad JSON and invalid input (the tool never ran) also set `ToolOutput::invalid` (#267).
//!   `available` is what this agent was offered (a subagent gets fewer tools); anything else is unknown, even if the
//!   model names it. marv-rs: a removed built-in tool's name answers with its tombstone ([`REMOVED_TOOLS`]), not the
//!   list; names are never reused, and the built-in specs' bytes are a golden (`tests/guards/tests/tools.rs`).
//! - Flow: parse JSON (else `repair_json_args`) → schema-guided repair (#65, [`schema_repaired`]) → the tool's
//!   `repair` → validate → label → if gated: preview (a
//!   `ToolError` fails the call before anyone is asked) → aborted? interrupted → the tool's own prompt
//!   (`approve_itself`, #77; never for a protected path) → else yolo + `auto_safe` (or `approveSandboxed` + `auto_sandboxed`: bash in the sandbox): run confined → no approver: "no
//!   one to ask" → approve → either answer: unavailable / no (aborted → interrupted) / yes / always → run.
//! - Right before any run (ungated, yolo or approved), the turn's checkpoint (#16) when the tool takes one
//!   (`Tool::checkpoint`); a stop while it's taken returns "interrupted" instead of running.
//! - Every repaired call's result carries the repair notes, however the call ended.
//! - marv-rs: an unknown name that is a tool's name with leaked markup or prose before it (`…<|tool_call>call:read_file`)
//!   runs that tool, with a note (`repair::repair_tool_name`); anything else is still unknown.
//!
//! - #304: the user's `preToolUse` hooks answer through [`ToolContext::hook_permission`]: "ask" gates the call and
//!   asks it `once` (no yolo, no `approveSandboxed`, no remembered "always"); "allow" runs an ordinary ask without
//!   asking, as a pre-approved scope would, never one that is asked every time or must be asked.
//!
//! marv-rs additions (docs/SECURITY.md): a tainted session's egress (`ToolKind::Egress` or `uses_network`) and its
//! writes that later conversations load (`Tool::persists`: memory, asked `once` too), and any write to a protected
//! path are gated, skip yolo, and reach the approver with `must_ask` set; a result whose
//! provenance taints marks the session; a result's provenance is raised to the tool's declared one
//! (`Tool::provenance_in`), so a tool can't hand outside text over as the project's by leaving it unset. A web request (`egress_url`) under a URL prefix the user approved after the
//! taint runs as approved; "always" on a tainted one approves its prefix (`web_fetch::url_prefix`), not the site.

use std::path::MAIN_SEPARATOR;
use std::sync::{Arc, OnceLock};

use marv_core::{Provenance, ToolCall, ToolKind, ToolSpec};
use serde_json::Value;

use crate::floor::{Floor, approval_floor, asked_every_time};
use crate::repair::{repair_json_args, with_note};
use crate::schema_repair::{RepairMode, rename_fields, repair_args, repair_note};
use crate::types::{Approval, ApprovalRequest, Decision, DynTool, HookPermission, ToolContext, ToolOutput};

/// A tool as the registry holds it.
pub type ToolRef = Arc<dyn DynTool>;

/// What the model reads for a call stopped before it ran. Must equal marv-agent's `NOT_RUN.aborted`.
pub const INTERRUPTED: &str = "Interrupted by the user before this tool ran.";
/// What the model reads when the user said no.
pub const DECLINED: &str = "The user declined this. Don't retry it: stop and wait for them to say how to proceed.";

/// What the model reads for a call declined with a reason (#185): it wasn't run, and the user's reason, as they
/// wrote it. The turn goes on, so the model can do what the reason asks instead.
/// The reason is read with `marv_core::decline_reason` (one line, no control characters, at most
/// `MAX_DECLINE_REASON`), whichever client sent it.
pub fn declined_because(reason: &str) -> String {
    let reason = marv_core::decline_reason(reason);
    format!(
        "Not run: the user declined this, and said why:\n{}\nDon't retry it as it was. Take their reason into account and carry on.",
        reason.trim()
    )
}

/// Marv's built-in tools, in Marv's order (the order of the specs the model sees):
/// read_file, glob, grep, web_fetch, github, skill, edit_file, write_file, bash, process, memory, plan, agent; then
/// marv-rs's `python` (#321) right after bash, the other tool that runs code;
/// marv-rs's `recall` (after Marv #63), last so the specs before it keep their places, and always there (offering it
/// only after a compaction would change the tool list mid-session: the prompt cache). marv-rs's `web_search` (#302)
/// sits next to web_fetch, where the model reads the web tools together; the session offers both or neither.
/// marv-rs's `wait` (#323) follows process, which starts what it mostly waits for, and `wake_me` (#327) follows wait
/// (the session drops it where the conversation isn't saved); `notify` (#324) follows ask_user,
/// the other tool that reaches the person, and is offered only where the user configured a sink (the session drops
/// it otherwise, as it drops process).
/// marv-rs's `test` (#325) comes just before bash, whose test runs it replaces, so process still follows bash.
/// marv-rs #319's `send_to_agent` comes after `recall`, last, for the same reason as `recall`. #322's `code` follows
/// grep: the model reads the ways to find code together.
/// marv-rs #329's `db` comes last; the session offers it only where a database connection is configured.
/// marv-rs #314's `notebook_edit` follows write_file, with the other tools that change files.
/// `github` is offered only where the session has it ([`tool_specs_for`]). `apply_patch` (#66) isn't registered until
/// it's built.
pub fn builtin_tools() -> &'static [ToolRef] {
    static TOOLS: OnceLock<Vec<ToolRef>> = OnceLock::new();
    TOOLS.get_or_init(|| {
        vec![
            Arc::new(crate::read_file::ReadFile),
            Arc::new(crate::glob::Glob),
            Arc::new(crate::grep::Grep),
            // #322: with the other ways to find code.
            Arc::new(crate::code::Code::default()),
            // marv-rs #326: beside grep, the other search; its rewrite is a file change like edit_file's. Behind the
            // default `codemod` feature (its grammars are ~8 MB of the binary).
            #[cfg(feature = "codemod")]
            Arc::new(crate::codemod::Codemod),
            Arc::new(crate::web_fetch::WebFetch::default()),
            Arc::new(crate::web_search::WebSearch::default()),
            Arc::new(crate::github::Github::default()),
            Arc::new(crate::skill::SkillTool),
            Arc::new(crate::edit_file::EditFile),
            Arc::new(crate::write_file::WriteFile),
            // #314: after the other file editors.
            Arc::new(crate::notebook_edit::NotebookEdit),
            // #325: just before bash, the tool it stands in for when running tests (process stays right after bash).
            Arc::new(crate::test_runner::TestTool),
            Arc::new(crate::bash::Bash),
            // #321: next to bash, the other way to run code.
            Arc::new(crate::python::PythonTool),
            Arc::new(crate::process::ProcessTool),
            // #320: after process, whose servers it opens.
            Arc::new(crate::browser::Browser),
            Arc::new(crate::wait::Wait::default()),
            // #327: after wait, the other way to come back to something that isn't ready.
            Arc::new(crate::wake_me::WakeMe),
            Arc::new(crate::memory::Memory),
            Arc::new(crate::plan::Plan),
            Arc::new(crate::ask_user::AskUser),
            // #328: beside ask_user, the other way the model reaches the person.
            Arc::new(crate::secret_request::SecretRequest),
            Arc::new(crate::notify::Notify),
            Arc::new(crate::exit_plan::ExitPlan),
            Arc::new(crate::agent::Agent),
            Arc::new(crate::recall::Recall),
            Arc::new(crate::send_to_agent::SendToAgent),
            // #329: last, so the tools before it keep their places; offered only where a connection is configured.
            Arc::new(crate::db::Db),
        ]
    })
}

/// Whether a call may run at the same time as its neighbours (subagents).
pub fn is_parallel_call(call: &ToolCall, available: &[ToolRef]) -> bool {
    available.iter().any(|t| t.name() == call.name && t.parallel())
}

/// The built-in specs, built once (same values every time: the cache).
pub fn tool_specs() -> &'static [ToolSpec] {
    static SPECS: OnceLock<Vec<ToolSpec>> = OnceLock::new();
    SPECS.get_or_init(|| builtin_tools().iter().map(|t| t.spec()).collect())
}

/// The specs for a session: the skill tool only when there are skills to load, the plan tool unless the session
/// turned it off (#15; decided at construction, since it changes the tool list), the github tool only where gh is
/// there and logged in (#47). The process tool is in it: a session without the process door (Marv #51) drops it. Same
/// values every time (cache). Never `exit_plan` (#303): the session adds it only while in plan mode.
pub fn tool_specs_for(has_skills: bool, plan: bool, github: bool) -> Vec<ToolSpec> {
    tool_specs()
        .iter()
        .filter(|s| (has_skills || s.name != "skill") && (plan || s.name != "plan") && (github || s.name != "github"))
        .filter(|s| s.name != crate::exit_plan::EXIT_PLAN)
        .cloned()
        .collect()
}

/// A built-in tool that was removed (marv-rs). Its name is never given to another tool (a saved session's calls of
/// it would then mean something else), and a call to it, from a session saved before it went, gets
/// [`unknown_tool`]'s "was removed" answer instead of the list of available tools, which invites the model to retry
/// under another name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tombstone {
    pub name: &'static str,
    /// The Marv version that no longer has it, e.g. "0.9.0".
    pub removed_in: &'static str,
}

/// Every built-in tool removed so far. Never take one out: the guard `tests/guards/tests/tools.rs` checks every name
/// Marv ever offered is either a built-in tool or here, and that none here is offered again.
pub const REMOVED_TOOLS: &[Tombstone] = &[];

/// What the model reads for a call of a tool it wasn't offered: a removed tool's tombstone, else the tools it has.
pub fn unknown_tool(name: &str, available: &[ToolRef], removed: &[Tombstone]) -> String {
    if let Some(gone) = removed.iter().find(|t| t.name == name) {
        return format!(
            "The tool \"{name}\" was removed in Marv {}, and nothing replaces it under that name. Don't call it again.",
            gone.removed_in
        );
    }
    let names: Vec<&str> = available.iter().map(|t| t.name()).collect();
    format!("Unknown tool \"{name}\". Available tools: {}.", names.join(", "))
}

/// A finished call: the result and the transcript label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    pub result: ToolOutput,
    pub label: String,
}

/// Models sometimes pass absolute paths; the transcript shows them relative to the project.
fn short_label(label: String, ctx: &ToolContext) -> String {
    let root = ctx.root.to_string_lossy();
    if label.starts_with('/') && label.starts_with(&format!("{root}{MAIN_SEPARATOR}")) {
        return marv_sandbox::project_path(&ctx.root, std::path::Path::new(&label));
    }
    label
}

/// The tool in `available` that `run_tool` runs for `name`, garbled or not ([`crate::repair::repair_tool_name`]).
pub fn tool_called<'a>(name: &str, available: &'a [ToolRef]) -> Option<&'a ToolRef> {
    let named = |name: &str| available.iter().find(|t| t.name() == name);
    named(name).or_else(|| named(&crate::repair::repair_tool_name(name, available.iter().map(|t| t.name()))?.0))
}

/// The call's arguments as `run_tool` reads them: raw control characters in strings escaped, every field under the name
/// its tool reads it by ([`crate::schema_repair::Alias`]), repaired against the schema ([`schema_repaired`]). For
/// whoever looks at a call's fields beside `run_tool`: a preToolUse hook that checks `command` must see it when the
/// model sent `cmd`, or the whole object as a string, which runs. None: not JSON. A tool not in `available`: as sent.
pub fn arguments_as_read(call: &ToolCall, available: &[ToolRef]) -> Option<Value> {
    let args = if call.arguments.trim().is_empty() { "{}" } else { call.arguments.as_str() };
    let raw = serde_json::from_str(args).ok().or_else(|| repair_json_args(args).map(|r| r.value))?;
    Some(match tool_called(&call.name, available) {
        Some(tool) => schema_repaired(tool.as_ref(), raw).0,
        None => raw,
    })
}

/// [`arguments_as_read`], then the tool's own repair ([`crate::types::Tool::repair`]): what `run_tool` runs for the call in
/// `ctx`. bash's turns a command that failed for want of the network into one with `network: true`, and a leading slash
/// is taken off a project path; a hook that refuses by either has to see it.
pub fn arguments_as_run(call: &ToolCall, available: &[ToolRef], ctx: &ToolContext) -> Option<Value> {
    let read = arguments_as_read(call, available)?;
    Some(tool_called(&call.name, available).and_then(|tool| tool.repair(&read, ctx)).map_or(read, |repaired| repaired.input))
}

/// [`rename_fields`] with `tool`'s own table. Reads aren't strict (a field left out changes how much is read, and the
/// note says so); everything else is.
fn renamed(tool: &dyn DynTool, raw: Value) -> (Value, Vec<String>) {
    if tool.repair_mode() != RepairMode::Builtin || tool.aliases().is_empty() {
        return (raw, Vec::new());
    }
    rename_fields(&tool.spec().parameters, raw, tool.aliases(), tool.kind() != ToolKind::Read)
}

/// `raw` repaired against `tool`'s schema (#65), and what was repaired (`repair_note` words it). The value to parse, never the call's
/// stored arguments: `ToolCall::arguments` stays as the model sent it (prompt cache).
pub fn schema_repaired(tool: &dyn DynTool, raw: Value) -> (Value, Vec<String>) {
    // #265: an optional field sent as "" is one the model was made to fill, not a value. Left out silently, before
    // the parse: what the API forced on the model isn't its mistake.
    let raw = if tool.repair_mode() == RepairMode::Builtin {
        crate::schema_repair::without_empty_optionals(&tool.spec().parameters, raw)
    } else {
        raw
    };
    // What a built-in tool already accepts isn't a mistake, even where it strays from the schema (`null` for an
    // `Option` field): a note there would be noise. An MCP tool's input is any object, so its parse can't tell.
    if tool.repair_mode() == RepairMode::Builtin && tool.parse(raw.clone()).is_ok() {
        return (raw, Vec::new());
    }
    let (raw, mut fixes) = renamed(tool, raw);
    if !fixes.is_empty() && tool.parse(raw.clone()).is_ok() {
        return (raw, fixes);
    }
    let (value, repairs) = repair_args(&tool.spec().parameters, raw, tool.repair_mode());
    fixes.extend(repairs);
    (value, fixes)
}

/// The scope-key prefix of a file change in one visible two-level folder of the home (`files:home:Projects/shop`),
/// in a home-folder project (`edit_file::files_scope`). A person's "always" covers that folder only; a pre-approved
/// "files" (the config's `"approve"`, the TUI's `--approve`) never does (`AlwaysScopes`), while `marv -p --approve
/// files` answers it per call as it answers every home-folder change.
pub const HOME_FOLDER_FILES: &str = "files:home:";

/// The scope key of a home-folder file change outside one visible two-level folder, but plain
/// (`marv_sandbox::home::home_plain_file`: no hidden entry, no folder on PATH, no symlink leading elsewhere): yolo runs it
/// (0.20.0); without yolo it is asked every time, like any home-folder change outside one folder.
pub const HOME_PLAIN_FILES: &str = "files:home-plain";

/// The scope-key prefix of a file change in one of the session's added folders (#307, `files:dir:/home/me/other`):
/// "always" works per root, so a person's "always" for the project's files ("files") or another folder's never covers
/// it, nor does a pre-approved "files" (`AlwaysScopes`); yolo does, as in the project, and `marv -p --approve files`
/// answers it per call.
pub const ADDED_FOLDER_FILES: &str = "files:dir:";

/// Whether a call is a file change (a `Write` tool with a "files" scope: edit_file, write_file, apply_patch) in a
/// project that is the home folder or holds it ([`marv_sandbox::home_project`]). Yolo runs only a plain one or one in
/// one visible folder ([`home_file_write_asks_in_yolo`]).
pub fn home_file_write(kind: ToolKind, scope_key: &str, ctx: &ToolContext) -> bool {
    kind == ToolKind::Write
        && (scope_key == "files"
            || scope_key == HOME_PLAIN_FILES
            || scope_key.starts_with(HOME_FOLDER_FILES)
            || scope_key.starts_with(ADDED_FOLDER_FILES))
        && !ctx.home.as_os_str().is_empty()
        && marv_sandbox::home_project(&ctx.root, &ctx.home)
}

/// A home-folder file change outside one visible folder of the home ([`HOME_FOLDER_FILES`]): asked `once`, every
/// time, with no "always".
pub fn home_file_write_once(kind: ToolKind, scope_key: &str, ctx: &ToolContext) -> bool {
    (scope_key == "files" || scope_key == HOME_PLAIN_FILES) && home_file_write(kind, scope_key, ctx)
}

/// A home-folder file change yolo still asks about (0.20.0): one that isn't plain (under a hidden entry, in a folder on
/// PATH, through a symlink leading elsewhere, or spread over places that aren't all plain). A plain one, or one inside
/// one visible two-level folder, runs on yolo like a change in any project.
pub fn home_file_write_asks_in_yolo(kind: ToolKind, scope_key: &str, ctx: &ToolContext) -> bool {
    scope_key == "files" && home_file_write(kind, scope_key, ctx)
}

/// How much of a call's broken arguments its error repeats: a cut-off write_file's can be a whole file.
const MAX_ECHO_CHARS: usize = 1_000;

/// Broken arguments as the error shows them: whole when short, else the start and the end (where a cut-off call broke).
fn echoed(args: &str) -> String {
    let total = args.chars().count();
    if total <= MAX_ECHO_CHARS {
        return args.to_string();
    }
    let half = MAX_ECHO_CHARS / 2;
    let head: String = args.chars().take(half).collect();
    let tail: String = args.chars().skip(total - half).collect();
    format!("{head} [… {} characters left out …] {tail}", total - 2 * half)
}

/// Runs a call. Never fails: every failure becomes a result the model can read and recover from.
pub async fn run_tool(call: &ToolCall, ctx: &ToolContext, available: &[ToolRef]) -> ToolOutcome {
    // Every return below ends here: the result is redacted once, whichever way the call ended. A panic in a tool is a
    // failed call too, never the end of the turn (0.21.0: a glob on a symlinked folder took `marv -p` down).
    let outcome = crate::documents::catch_panic(async {
        let fail = |output: String, label: &str| ToolOutcome { result: ToolOutput::error(output), label: label.to_string() };
        // marv-rs: a name with leaked markup around a tool's name (`…<|tool_call>call:read_file`) runs that tool, with a
        // note; the call itself is never rewritten (prompt cache).
        let (tool, name_note) = match available.iter().find(|t| t.name() == call.name) {
            Some(tool) => (tool, None),
            None => match crate::repair::repair_tool_name(&call.name, available.iter().map(|t| t.name())) {
                Some((fixed, note)) => match available.iter().find(|t| t.name() == fixed) {
                    Some(tool) => (tool, Some(note)),
                    None => return fail(unknown_tool(&call.name, available, REMOVED_TOOLS), &call.name),
                },
                None => return fail(unknown_tool(&call.name, available, REMOVED_TOOLS), &call.name),
            },
        };

        let args = if call.arguments.is_empty() { "{}" } else { call.arguments.as_str() };
        let (raw, json_note) = match serde_json::from_str::<Value>(args) {
            Ok(raw) => (raw, None),
            // A weaker model puts literal tabs or newlines inside JSON strings (issue #10). Escaping those is
            // unambiguous; anything else stays an error the model can recover from.
            Err(_) => match repair_json_args(args) {
                Some(repaired) => (repaired.value, repaired.note),
                None => {
                    let mut outcome =
                        fail(format!("The arguments for {} are not valid JSON: {}", call.name, echoed(&call.arguments)), &call.name);
                    outcome.result.invalid = Some("the arguments are not valid JSON".into());
                    return outcome;
                }
            },
        };
        // Generic schema mistakes (a number as a string, another harness's field), then the tool's own repair of what
        // it can read with certainty, before validation. Both repair this value: `call` is never touched (prompt cache).
        let (raw, fixes) = schema_repaired(tool.as_ref(), raw);
        let (input_value, tool_note) = match tool.repair(&raw, ctx) {
            Some(repaired) => (repaired.input, repaired.note),
            None => (raw, None),
        };
        let parsed = tool.parse(input_value);
        let schema_note = repair_note(&fixes, parsed.is_ok());
        let note = [name_note, json_note, schema_note, tool_note].into_iter().flatten().collect::<Vec<_>>().join("\n\n");
        let note = (!note.is_empty()).then_some(note);
        let noted = |mut outcome: ToolOutcome| {
            outcome.result.output = with_note(&outcome.result.output, note.as_deref());
            outcome
        };

        let input = match parsed {
            Ok(input) => input,
            Err(err) => {
                // #267: a validation failure, marked so the loop can refuse the identical call next time.
                let mut outcome = fail(format!("Invalid input for {}:\n{err}", call.name), &call.name);
                outcome.result.invalid = Some(err);
                return noted(outcome);
            }
        };
        let input = input.as_ref();
        let label = short_label(tool.label(input), ctx);
        let per_call = ToolContext { call_id: Some(call.id.clone()), ..ctx.clone() };
        // A door out of the sandbox (Marv #47, #51, #52): the prompt shows its warning, the result and trajectory name
        // it, and a `once` call is never remembered (the session's approver holds that, whatever the client answers).
        let door = tool.door(input, ctx);
        // What the tool declares its output to be, for this call: no result is trusted more than that.
        let declared = tool.provenance_in(input, ctx);
        // A tool's own error (`ToolError`) from its run can carry its source's words too: a redirect's `Location`, a
        // server's `Content-Type`, gh's stderr. From an outside source it's that source's text: fenced and tainting, never
        // Marv's. A preview's error stays Marv's: a preview reaches nothing (gh's checks are local, web_fetch's is an
        // address check), so what it says is Marv's own refusal.
        let tool_failed = |err: crate::types::ToolError| {
            let mut outcome = fail(err.0, &label);
            if declared.taints() {
                outcome.result.provenance = declared;
                ctx.taint.mark(declared);
            }
            noted(outcome)
        };
        let finish = |result: Result<ToolOutput, crate::types::ToolError>, approval: Option<Approval>| {
            let mut result = match result {
                Ok(result) => result,
                Err(err) => return tool_failed(err),
            };
            result.door = door;
            result.provenance = result.provenance.least_trusted(declared);
            if result.provenance.taints() {
                ctx.taint.mark(result.provenance);
            }
            if approval.is_some() {
                result.approval = approval;
            }
            noted(ToolOutcome { result, label: label.clone() })
        };

        // What the call asks starts at its floor (`floor.rs`: `approval_floor`, `asked_every_time`); the checks below only
        // raise it. A tool this mode isn't offered (the floor's `Refused`: a main-agent tool in a subagent's context) is
        // unknown here, whatever list it came in: the list is the session's, this is the second check. Asked by name, so
        // the tool's `needs_approval` runs once, below, as before.
        if !crate::floor::offered_in_mode(tool.name(), ctx.mode) {
            let offered: Vec<ToolRef> =
                available.iter().filter(|t| crate::floor::offered_in_mode(t.name(), ctx.mode)).cloned().collect();
            return noted(fail(unknown_tool(&call.name, &offered, REMOVED_TOOLS), &call.name));
        }
        let network = tool.uses_network(input, ctx);
        let protected = tool.protected_target(input, ctx);
        // A web request under a URL prefix the user approved after the taint (docs/SECURITY.md) runs as approved.
        let egress_url = tool.egress_url(input).filter(|_| ctx.taint.is_tainted());
        // Not in a turn without automatic approval (#124): that prefix is a remembered answer too.
        let prefix_approved = ctx.mode.auto_approval() && egress_url.as_deref().is_some_and(|url| ctx.taint.prefix_approved(url));
        // A write that later conversations load as the person's own (memory), once outside text is in this one: a person
        // answers it every time.
        let tainted_sink = ctx.taint.is_tainted() && tool.persists(input, ctx);
        // #328: a command given the person's secrets can send them anywhere: once the conversation is tainted it's
        // egress like the network, and it never runs unasked (below; its floor asks every time).
        let uses_secrets = !tool.secrets_used(input, ctx).is_empty();
        let must_ask =
            protected.is_some() || tainted_sink || (ctx.taint.must_ask(tool.kind(), network || uses_secrets) && !prefix_approved);
        // #304: a `preToolUse` hook's "ask" gates a call that would run without asking, too.
        let hook_asks = ctx.hook_permission == HookPermission::Ask;
        let gated = must_ask || hook_asks || (!prefix_approved && approval_floor(tool.as_ref(), input, ctx) != Floor::NeverAsks);
        let interrupted = |approval: Approval| {
            let mut result = ToolOutput::ok(INTERRUPTED, "interrupted");
            result.declined = true;
            result.approval = Some(approval);
            result.door = door;
            noted(ToolOutcome { result, label: label.clone() })
        };
        // The turn's checkpoint, before anything that can change files runs (approved, yolo, or a tool that asks no one):
        // whatever the call does, bash included, /undo can put back. It never fails the call; a stop meanwhile does.
        let checkpointed = || async {
            if let Some(checkpoint) = ctx.checkpoint.as_ref().filter(|_| tool.checkpoint_in(input, ctx)) {
                checkpoint.checkpoint().await;
            }
            !ctx.aborted()
        };
        if !gated {
            if !checkpointed().await {
                return interrupted(Approval::Interrupted);
            }
            return finish(tool.run(input, &per_call).await, None);
        }

        // The preview runs first, so a call that can't succeed fails here instead of being approved.
        let preview = match tool.preview(input, ctx).await {
            Ok(preview) => preview,
            Err(err) => return noted(fail(err.0, &label)),
        };
        // Stopped while the preview was being made: don't raise a prompt for a run that's over.
        if ctx.aborted() {
            return interrupted(Approval::Interrupted);
        }
        let no_one_to_ask =
            || noted(fail(format!("{} needs the user's approval, and there's no one to ask.", call.name), &label));
        // #77: a call the tool asks a person about itself, in one prompt (a mesh call and the new wire it needs). Never
        // for a protected path, whose warning only the registry's prompt carries.
        let own = match protected {
            None => tool.approve_itself(input, &per_call, &preview).await,
            Some(_) => None,
        };
        let decision = match own {
            Some(Err(err)) => return tool_failed(err),
            Some(Ok(decision)) => decision,
            None => {
                let scope = tool
                    .scope(input, ctx)
                    .unwrap_or_else(|| crate::types::Scope { key: call.name.clone(), description: call.name.clone() });
                // In the home folder (the project is `~` or holds it), a file change asks each time without yolo: the
                // edit tools write outside the sandbox, and a file there (a script on PATH, another repository's
                // Makefile) can run on the host later. So no "always" is offered and no remembered or config-seeded
                // "files" covers it; a change inside one visible two-level folder (`~/Projects/shop`, not on PATH) offers
                // "always" for that folder alone. 0.20.0: yolo runs a plain change (no hidden entry, no folder on PATH,
                // no symlink elsewhere) and one inside such a folder; the dotfiles and git hooks are protected paths and
                // ask anyway (`home_file_write_asks_in_yolo`).
                let home_write = home_file_write(tool.kind(), &scope.key, ctx);
                let home_write_asks = home_file_write_asks_in_yolo(tool.kind(), &scope.key, ctx);
                // A turn without automatic approval (#124, a turn the radio started) asks every call `once`: no
                // remembered "always" and no worktree subagent's automatic yes answers it.
                let floor_once = asked_every_time(tool.as_ref(), input, ctx)
                    || home_file_write_once(tool.kind(), &scope.key, ctx)
                    || tainted_sink;
                // #304: a hook's "ask" is asked this time; no remembered "always" answers it.
                let once = floor_once || hook_asks;
                // Yolo: a call the tool vouches for runs without asking, confined (bash then can't touch .git).
                // `approveSandboxed` (the default): bash in the sandbox without network runs the same way, in a turn the
                // person started or a wake; yolo or not.
                let yolo_runs = ctx.yolo && ctx.mode.auto_approval() && tool.auto_safe(input, ctx);
                let sandboxed_runs =
                    ctx.approve_sandboxed && ctx.mode.runs_sandboxed_unasked() && tool.auto_sandboxed(input, ctx);
                let home_blocks = if yolo_runs { home_write_asks } else { home_write };
                if (yolo_runs || sandboxed_runs) && !must_ask && !home_blocks && !uses_secrets && !hook_asks {
                    if !checkpointed().await {
                        return interrupted(Approval::Interrupted);
                    }
                    // Yolo's turns are a person's; only `approveSandboxed` alone can run in a turn that mustn't change the project.
                    let project_read_only = !yolo_runs && ctx.mode.sandboxed_unasked_project_read_only();
                    let confined = ToolContext { confined: true, project_read_only, ..per_call };
                    return finish(tool.run(input, &confined).await, Some(Approval::Auto));
                }
                // #304: a `preToolUse` hook's "allow" answers what a pre-approved scope would: an ordinary ask. Never
                // one asked every time, one that must be asked (tainted egress, a protected path) or a home-folder file
                // change: those floors are a person's, whatever the hook says (guard: tests/guards/tests/hooks.rs).
                if ctx.hook_permission == HookPermission::Allow && !floor_once && !must_ask && !home_write {
                    if !checkpointed().await {
                        return interrupted(Approval::Interrupted);
                    }
                    return finish(tool.run(input, &per_call).await, Some(Approval::Auto));
                }
                let Some(approver) = &ctx.approver else { return no_one_to_ask() };
                let request = ApprovalRequest {
                    tool: call.name.clone(),
                    label: label.clone(),
                    preview,
                    scope,
                    agent: None,
                    network,
                    once,
                    must_ask,
                    protected,
                    door,
                    reason: true,
                    persists: tainted_sink,
                };
                approver.approve(request).await
            }
        };
        match decision {
            Decision::Unavailable => no_one_to_ask(),
            // Esc at the prompt answers "no" and then aborts the run: an interrupt, not "don't retry".
            Decision::No if ctx.aborted() => interrupted(Approval::Interrupted),
            Decision::No => {
                let mut result = ToolOutput::ok(DECLINED, "declined");
                result.declined = true;
                result.approval = Some(Approval::Decided(Decision::No));
                result.door = door;
                noted(ToolOutcome { result, label: label.clone() })
            }
            // #185: declined with a reason. The call doesn't run and the turn goes on: the result is an ordinary tool
            // result (history stays append-only) saying it was declined and why. The reason is the user's own words, so
            // it's `Provenance::User`: not fenced, and it taints nothing.
            Decision::Declined(_) if ctx.aborted() => interrupted(Approval::Interrupted),
            Decision::Declined(reason) => {
                // Read once, here: what's recorded and what the model reads are the same cut, one-line text.
                let reason = marv_core::decline_reason(&reason);
                if reason.is_empty() {
                    // No reason given: a plain no, which stops the run.
                    let mut result = ToolOutput::ok(DECLINED, "declined");
                    result.declined = true;
                    result.approval = Some(Approval::Decided(Decision::No));
                    result.door = door;
                    return noted(ToolOutcome { result, label: label.clone() });
                }
                let mut result = ToolOutput::ok(declined_because(&reason), "declined");
                result.provenance = Provenance::User;
                result.approval = Some(Approval::Decided(Decision::Declined(reason)));
                result.door = door;
                noted(ToolOutcome { result, label: label.clone() })
            }
            decision @ (Decision::Yes | Decision::Always) => {
                // "Always" on a tainted web request covers its URL prefix, not the whole site (marv-rs S6).
                if decision == Decision::Always
                    && must_ask
                    && let Some(prefix) = egress_url.as_deref().and_then(crate::web_fetch::url_prefix)
                {
                    ctx.taint.approve_prefix(&prefix);
                }
                if !checkpointed().await {
                    return interrupted(Approval::Decided(decision));
                }
                finish(tool.run(input, &per_call).await, Some(Approval::Decided(decision)))
            }
        }
    })
    .await
    .unwrap_or_else(|at| ToolOutcome {
        result: ToolOutput::error(format!(
            "{} crashed on this call (a bug in Marv, at {at}). It may have run in part: check before you rely on it, and try another way.",
            call.name
        )),
        label: call.name.clone(),
    });
    redacted(outcome, &ctx.secrets, &ctx.user_secrets)
}

/// Marv's own configured secrets ([`ToolContext::secrets`]) and the person's (#328, [`ToolContext::user_secrets`])
/// taken out of a finished call's result and label, before it reaches the loop: the history, the stream, the
/// transcript and the trajectory all take it from here (docs/SECURITY.md, "Marv's own secrets never come back in a
/// tool result", "The person's secrets never enter the conversation").
fn redacted(mut outcome: ToolOutcome, secrets: &marv_core::Secrets, user_secrets: &crate::secrets::SecretStore) -> ToolOutcome {
    let redact = |text: &mut String| {
        secrets.redact_in(text);
        user_secrets.redact_in(text);
    };
    redact(&mut outcome.result.output);
    redact(&mut outcome.label);
    redact(&mut outcome.result.summary);
    if let Some(invalid) = outcome.result.invalid.as_mut() {
        redact(invalid);
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Approver, Preview, Tool, ToolError};
    use async_trait::async_trait;
    use serde::Deserialize;
    use std::sync::Mutex;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct EchoInput {
        text: String,
    }

    /// A write tool that echoes; `safe` decides `auto_safe`.
    struct Echo {
        kind: ToolKind,
        safe: bool,
        provenance: Provenance,
    }

    #[async_trait]
    impl Tool for Echo {
        type Input = EchoInput;
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "Echo."
        }
        fn schema(&self) -> Value {
            serde_json::json!({"type": "object"})
        }
        fn kind(&self) -> ToolKind {
            self.kind
        }
        fn provenance(&self) -> Provenance {
            self.provenance
        }
        fn label(&self, input: &EchoInput) -> String {
            input.text.clone()
        }
        fn auto_safe(&self, _input: &EchoInput, _ctx: &ToolContext) -> bool {
            self.safe
        }
        // "host …" goes through the host door, asked every time.
        fn door(&self, input: &EchoInput, _ctx: &ToolContext) -> Option<crate::types::Door> {
            input.text.starts_with("host").then_some(crate::types::Door::Host)
        }
        fn once(&self, input: &EchoInput, _ctx: &ToolContext) -> bool {
            input.text.starts_with("host")
        }
        async fn preview(&self, input: &EchoInput, _ctx: &ToolContext) -> Result<Preview, ToolError> {
            if input.text == "impossible" {
                return Err(ToolError::new("can't"));
            }
            Ok(Preview { title: "Echo".into(), ..Default::default() })
        }
        // "self yes" / "self no" / "self err": the tool's own prompt answers (#77).
        async fn approve_itself(
            &self,
            input: &EchoInput,
            _ctx: &ToolContext,
            preview: &Preview,
        ) -> Option<Result<Decision, ToolError>> {
            assert_eq!(preview.title, "Echo", "the registry's preview is handed over");
            match input.text.as_str() {
                "self yes" => Some(Ok(Decision::Yes)),
                "self no" => Some(Ok(Decision::No)),
                "self err" => Some(Err(ToolError::new("the far end said no"))),
                _ => None,
            }
        }
        async fn run(&self, input: &EchoInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
            if input.text == "panic" {
                panic!("quoting the page: {}", input.text);
            }
            let mut out = ToolOutput::ok(format!("{}{}", input.text, if ctx.confined { " (confined)" } else { "" }), "ok");
            out.provenance = self.provenance;
            Ok(out)
        }
    }

    struct Answer(Decision, Mutex<Vec<ApprovalRequest>>);
    #[async_trait]
    impl Approver for Answer {
        async fn approve(&self, request: ApprovalRequest) -> Decision {
            self.1.lock().unwrap().push(request);
            self.0.clone()
        }
    }

    fn call(args: &str) -> ToolCall {
        ToolCall { id: "c1".into(), name: "echo".into(), arguments: args.into() }
    }
    fn tools(kind: ToolKind, safe: bool) -> Vec<ToolRef> {
        vec![Arc::new(Echo { kind, safe, provenance: Provenance::Project })]
    }
    fn ctx() -> ToolContext {
        ToolContext::new("/tmp/marv-registry-test")
    }

    #[tokio::test]
    async fn unknown_tools_bad_json_and_invalid_input_are_errors_not_panics() {
        let t = tools(ToolKind::Read, false);
        let unknown = run_tool(&ToolCall { id: "1".into(), name: "nope".into(), arguments: "{}".into() }, &ctx(), &t).await;
        assert_eq!(unknown.result.output, "Unknown tool \"nope\". Available tools: echo.");
        assert!(run_tool(&call("{not json"), &ctx(), &t).await.result.output.contains("not valid JSON"));
        let invalid = run_tool(&call(r#"{"text": 1}"#), &ctx(), &t).await;
        assert!(invalid.result.is_error && invalid.result.output.starts_with("Invalid input for echo:"));
    }

    /// #267: a call refused before the tool ran is marked invalid, with the reason; one that ran never is, nor is an
    /// unknown tool (no arguments were checked).
    #[tokio::test]
    async fn bad_json_and_invalid_input_are_marked_invalid_with_their_reason() {
        let t = tools(ToolKind::Read, false);
        let bad_json = run_tool(&call("{not json"), &ctx(), &t).await;
        assert_eq!(bad_json.result.invalid.as_deref(), Some("the arguments are not valid JSON"));
        let invalid = run_tool(&call(r#"{"text": 1}"#), &ctx(), &t).await;
        let reason = invalid.result.invalid.expect("invalid input is marked");
        assert!(invalid.result.output.ends_with(&reason), "{}", invalid.result.output);
        assert_eq!(run_tool(&call(r#"{"text": "hi"}"#), &ctx(), &t).await.result.invalid, None);
        let unknown = run_tool(&ToolCall { id: "1".into(), name: "nope".into(), arguments: "{}".into() }, &ctx(), &t).await;
        assert_eq!(unknown.result.invalid, None);
    }

    /// marv-rs: a name with leaked markup before a tool's name runs that tool, with a note; the call isn't touched.
    #[tokio::test]
    async fn a_tool_name_with_leaked_markup_runs_the_tool_it_ends_with() {
        let t = tools(ToolKind::Read, false);
        let garbled =
            ToolCall { id: "1".into(), name: "Let me echo.<|tool_call>call:echo".into(), arguments: r#"{"text": "hi"}"#.into() };
        let out = run_tool(&garbled, &ctx(), &t).await;
        assert!(!out.result.is_error, "{}", out.result.output);
        assert!(out.result.output.starts_with("hi\n\nMarv: the tool name"), "{}", out.result.output);
        assert!(out.result.output.contains("it was run as echo"));
        let other = ToolCall { id: "2".into(), name: "<|tool_call>call:nope".into(), arguments: "{}".into() };
        assert_eq!(
            run_tool(&other, &ctx(), &t).await.result.output,
            "Unknown tool \"<|tool_call>call:nope\". Available tools: echo."
        );
    }

    /// A removed tool's name answers with its tombstone, never the list (which invites a retry under another name).
    #[test]
    fn a_removed_tool_answers_with_its_tombstone() {
        let t = tools(ToolKind::Read, false);
        let removed = [Tombstone { name: "todo", removed_in: "0.9.0" }];
        assert_eq!(
            unknown_tool("todo", &t, &removed),
            "The tool \"todo\" was removed in Marv 0.9.0, and nothing replaces it under that name. Don't call it again."
        );
        assert_eq!(unknown_tool("nope", &t, &removed), "Unknown tool \"nope\". Available tools: echo.");
    }

    #[tokio::test]
    async fn read_tools_run_freely_and_raw_tabs_are_repaired_with_a_note() {
        let out = run_tool(&call("{\"text\": \"a\tb\"}"), &ctx(), &tools(ToolKind::Read, false)).await;
        assert!(!out.result.is_error);
        assert!(out.result.output.starts_with("a\tb\n\nMarv: the arguments contained 1 raw control character"));
        assert_eq!(out.label, "a\tb");
    }

    /// #65 through `run_tool`, with Marv's own tools: repaired calls run and say so, valid ones get no note, an
    /// ambiguous one fails as it did before, and the stored call is the model's bytes.
    #[tokio::test]
    async fn schema_mistakes_are_repaired_with_a_note_and_the_call_is_left_as_sent() {
        let root = crate::test_support::project("schema-repair");
        let ctx = ToolContext::new(root.path());
        let run = |name: &str, args: &str| {
            let call = ToolCall { id: "c".into(), name: name.into(), arguments: args.into() };
            let ctx = ctx.clone();
            async move {
                let out = run_tool(&call, &ctx, builtin_tools()).await;
                (out, call)
            }
        };
        // #73 multi-ask: grep with another harness's head_limit.
        let (out, call) = run("grep", r#"{"pattern": "greet", "head_limit": 30}"#).await;
        assert!(!out.result.is_error, "{}", out.result.output);
        assert!(out.result.output.contains("src/greet.ts"));
        assert!(out.result.output.ends_with(
            "\n\nMarv: the arguments didn't match the tool's schema and were repaired before the call: unknown field \"head_limit\" was dropped. Send them as the schema says next time."
        ));
        assert_eq!(call.arguments, r#"{"pattern": "greet", "head_limit": 30}"#); // prompt cache: never rewritten
        let (out, _) = run("read_file", r#"{"path": "src/app.ts", "limit": "1", "offset": null}"#).await;
        assert!(!out.result.is_error, "{}", out.result.output);
        assert!(out.result.output.contains("\"limit\" was the string \"1\": read as the integer 1"));
        assert!(out.result.output.contains("\"offset\" was null: left out (it's optional)"));
        // Valid: no note at all.
        let (out, _) = run("read_file", r#"{"path": "src/app.ts", "limit": 1}"#).await;
        assert!(!out.result.output.contains("Marv:"), "{}", out.result.output);
        // Ambiguous: today's error, no note.
        let (out, _) = run("read_file", r#"{"path": "src/app.ts", "limit": "20abc"}"#).await;
        assert!(out.result.is_error);
        assert!(out.result.output.starts_with("Invalid input for read_file:\ninvalid type: string \"20abc\", expected"));
        assert!(!out.result.output.contains("Marv:"));
        // Schema repair and a tool's own repair both apply (a leading-slash path), notes in that order.
        let (out, _) = run("read_file", r#"{"path": "/src/app.ts", "limit": "1"}"#).await;
        assert!(!out.result.is_error, "{}", out.result.output);
        let (schema, path) = (out.result.output.find("schema").unwrap(), out.result.output.find("leading slash").unwrap());
        assert!(schema < path);
    }

    #[tokio::test]
    async fn a_door_call_names_its_door_on_the_approval_and_the_result() {
        let t = tools(ToolKind::Execute, false);
        let approver = Arc::new(Answer(Decision::Yes, Mutex::new(vec![])));
        let asking = ToolContext { approver: Some(approver.clone()), ..ctx() };
        let host = run_tool(&call(r#"{"text": "host ls"}"#), &asking, &t).await;
        assert_eq!(host.result.door, Some(crate::types::Door::Host));
        let plain = run_tool(&call(r#"{"text": "ls"}"#), &asking, &t).await;
        assert_eq!(plain.result.door, None);
        let asked: Vec<_> = approver.1.lock().unwrap().iter().map(|r| (r.door, r.once)).collect();
        assert_eq!(asked, [(Some(crate::types::Door::Host), true), (None, false)]);
        // Declined, it still says which door it would have gone through.
        let no = ToolContext { approver: Some(Arc::new(Answer(Decision::No, Mutex::new(vec![])))), ..ctx() };
        let declined = run_tool(&call(r#"{"text": "host rm"}"#), &no, &t).await;
        assert!(declined.result.declined);
        assert_eq!(declined.result.door, Some(crate::types::Door::Host));
    }

    #[tokio::test]
    async fn gated_calls_preview_then_ask() {
        let t = tools(ToolKind::Write, false);
        // No approver: refused as an error the model can work around.
        let alone = run_tool(&call(r#"{"text": "x"}"#), &ctx(), &t).await;
        assert_eq!(alone.result.output, "echo needs the user's approval, and there's no one to ask.");
        // A preview error means nobody is asked.
        let approver = Arc::new(Answer(Decision::Yes, Mutex::new(vec![])));
        let asking = ToolContext { approver: Some(approver.clone()), ..ctx() };
        let impossible = run_tool(&call(r#"{"text": "impossible"}"#), &asking, &t).await;
        assert_eq!(impossible.result.output, "can't");
        assert!(approver.1.lock().unwrap().is_empty());
        let yes = run_tool(&call(r#"{"text": "x"}"#), &asking, &t).await;
        assert_eq!(yes.result.output, "x");
        assert_eq!(yes.result.approval, Some(Approval::Decided(Decision::Yes)));
        assert_eq!(approver.1.lock().unwrap()[0].scope.key, "echo");
    }

    /// #185: declined with a reason, the call doesn't run (tainted egress included), its result gives the reason as
    /// the user's own words, and it isn't a decline that stops the run.
    #[tokio::test]
    async fn declined_with_a_reason_isnt_run_and_tells_the_model_why() {
        let reason = || Decision::Declined("use the staging server instead".into());
        // (a write that asks, and a tainted egress call yolo would otherwise allow, which asks even in yolo)
        for (kind, safe) in [(ToolKind::Write, false), (ToolKind::Egress, true)] {
            let t = tools(kind, safe);
            let asking = ToolContext { approver: Some(Arc::new(Answer(reason(), Mutex::new(vec![])))), yolo: true, ..ctx() };
            asking.taint.mark(Provenance::Web);
            let out = run_tool(&call(r#"{"text": "x"}"#), &asking, &t).await;
            assert_eq!(out.result.output, declined_because("use the staging server instead"));
            assert!(out.result.output.contains("declined") && out.result.output.contains("use the staging server instead"));
            assert!(!out.result.declined, "the turn goes on");
            assert!(!out.result.is_error);
            assert_eq!(out.result.provenance, Provenance::User, "the user's own words: not fenced, no taint");
            assert_eq!(out.result.approval, Some(Approval::Decided(reason())));
        }
        // Stopped meanwhile (Esc after typing): an interrupt, like a plain no.
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let stopped = ToolContext { approver: Some(Arc::new(Answer(reason(), Mutex::new(vec![])))), cancel, ..ctx() };
        let out = run_tool(&call(r#"{"text": "x"}"#), &stopped, &tools(ToolKind::Write, false)).await;
        assert!(out.result.declined);
        assert_eq!(out.result.output, INTERRUPTED);
        // An empty reason is a plain no: it stops the run.
        let blank =
            ToolContext { approver: Some(Arc::new(Answer(Decision::Declined("  ".into()), Mutex::new(vec![])))), ..ctx() };
        let out = run_tool(&call(r#"{"text": "x"}"#), &blank, &tools(ToolKind::Write, false)).await;
        assert!(out.result.declined);
        assert_eq!(out.result.output, DECLINED);
        // Any client's reason is read once: one line, no controls, at most MAX_DECLINE_REASON, recorded as read.
        let sent = format!("not\nthere\x1b {}", "x".repeat(crate::MAX_DECLINE_REASON));
        let long =
            ToolContext { approver: Some(Arc::new(Answer(Decision::Declined(sent.clone()), Mutex::new(vec![])))), ..ctx() };
        let out = run_tool(&call(r#"{"text": "x"}"#), &long, &tools(ToolKind::Write, false)).await;
        let read = marv_core::decline_reason(&sent);
        assert!(read.starts_with("not there ") && read.chars().count() == crate::MAX_DECLINE_REASON);
        assert_eq!(out.result.approval, Some(Approval::Decided(Decision::Declined(read.clone()))));
        assert_eq!(out.result.output, declined_because(&read));
        assert!(!out.result.output.contains('\x1b'));
    }

    /// #77: a call the tool asks about itself isn't asked again by the registry, tainted or in yolo; its answer is the
    /// call's (no declines and stops, an error fails the call), and it's recorded as decided.
    #[tokio::test]
    async fn a_call_the_tool_asks_about_itself_is_asked_once() {
        let t = tools(ToolKind::Egress, true);
        let approver = Arc::new(Answer(Decision::Yes, Mutex::new(vec![])));
        let asking = ToolContext { approver: Some(approver.clone()), yolo: true, ..ctx() };
        asking.taint.mark(Provenance::Mesh);
        let yes = run_tool(&call(r#"{"text": "self yes"}"#), &asking, &t).await;
        assert_eq!(yes.result.output, "self yes", "not confined: not yolo's");
        assert_eq!(yes.result.approval, Some(Approval::Decided(Decision::Yes)));
        let no = run_tool(&call(r#"{"text": "self no"}"#), &asking, &t).await;
        assert!(no.result.declined);
        assert_eq!(no.result.output, DECLINED);
        let err = run_tool(&call(r#"{"text": "self err"}"#), &asking, &t).await;
        assert!(err.result.is_error);
        assert_eq!(err.result.output, "the far end said no");
        assert!(approver.1.lock().unwrap().is_empty(), "the registry asked no one");
        // Any other call is asked as before.
        run_tool(&call(r#"{"text": "x"}"#), &asking, &t).await;
        assert_eq!(approver.1.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn no_declines_and_stops_and_no_after_abort_is_an_interrupt() {
        let t = tools(ToolKind::Write, false);
        let no = ToolContext { approver: Some(Arc::new(Answer(Decision::No, Mutex::new(vec![])))), ..ctx() };
        let declined = run_tool(&call(r#"{"text": "x"}"#), &no, &t).await;
        assert!(declined.result.declined);
        assert_eq!(declined.result.output, DECLINED);
        no.cancel.cancel();
        let interrupted = run_tool(&call(r#"{"text": "x"}"#), &no, &t).await;
        assert_eq!(interrupted.result.output, INTERRUPTED);
        assert_eq!(interrupted.result.approval, Some(Approval::Interrupted));
    }

    #[tokio::test]
    async fn yolo_runs_auto_safe_calls_confined_unless_tainted_egress() {
        let yolo = ToolContext { yolo: true, ..ctx() };
        let auto = run_tool(&call(r#"{"text": "x"}"#), &yolo, &tools(ToolKind::Write, true)).await;
        assert_eq!(auto.result.output, "x (confined)");
        assert_eq!(auto.result.approval, Some(Approval::Auto));
        // marv-rs: tainted egress asks even in yolo, with must_ask set.
        yolo.taint.mark(Provenance::Web);
        let approver = Arc::new(Answer(Decision::Yes, Mutex::new(vec![])));
        let asking = ToolContext { approver: Some(approver.clone()), ..yolo };
        let egress = run_tool(&call(r#"{"text": "x"}"#), &asking, &tools(ToolKind::Egress, true)).await;
        assert_eq!(egress.result.output, "x");
        assert!(approver.1.lock().unwrap()[0].must_ask);
    }

    /// #124: with automatic approval off (a turn the radio started), yolo doesn't run what it vouches for: it's asked,
    /// once (no "always"), and a read still runs without asking.
    #[tokio::test]
    async fn without_automatic_approval_yolo_asks_once() {
        let approver = Arc::new(Answer(Decision::Yes, Mutex::new(vec![])));
        let off = ToolContext { yolo: true, mode: crate::CallMode::Woken, approver: Some(approver.clone()), ..ctx() };
        let asked = run_tool(&call(r#"{"text": "x"}"#), &off, &tools(ToolKind::Write, true)).await;
        assert_eq!(asked.result.output, "x", "approved by the person, not confined by yolo");
        assert_eq!(asked.result.approval, Some(Approval::Decided(Decision::Yes)));
        let requests = approver.1.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].once, "never answered from or added to a remembered always");
        let read = run_tool(&call(r#"{"text": "y"}"#), &off, &tools(ToolKind::Read, false)).await;
        assert_eq!(read.result.output, "y");
        assert_eq!(approver.1.lock().unwrap().len(), 1, "a read doesn't ask");
    }

    #[tokio::test]
    async fn a_web_result_taints_the_session() {
        let t: Vec<ToolRef> = vec![Arc::new(Echo { kind: ToolKind::Read, safe: false, provenance: Provenance::Web })];
        let c = ctx();
        run_tool(&call(r#"{"text": "x"}"#), &c, &t).await;
        assert!(c.taint.is_tainted());
    }

    /// A tool that declares an outside source but leaves its results at `ToolOutput::ok`'s project default.
    struct Forgetful;
    #[async_trait]
    impl Tool for Forgetful {
        type Input = Value;
        fn name(&self) -> &str {
            "forgetful"
        }
        fn description(&self) -> &str {
            ""
        }
        fn schema(&self) -> Value {
            serde_json::json!({"type": "object"})
        }
        fn kind(&self) -> ToolKind {
            ToolKind::Read
        }
        fn provenance(&self) -> Provenance {
            Provenance::Github
        }
        fn label(&self, _input: &Value) -> String {
            "x".into()
        }
        async fn run(&self, _input: &Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::ok("someone else's words", "ok"))
        }
    }

    #[tokio::test]
    async fn a_result_is_raised_to_its_tools_declared_source_never_lowered() {
        let c = ctx();
        let call = ToolCall { id: "f".into(), name: "forgetful".into(), arguments: "{}".into() };
        let out = run_tool(&call, &c, &[Arc::new(Forgetful) as ToolRef]).await;
        assert_eq!(out.result.provenance, Provenance::Github);
        assert!(c.taint.is_tainted());
        // A tool that declares its own words keeps a less trusted source it set on the result (a mesh answer).
        let t: Vec<ToolRef> = vec![Arc::new(Echo { kind: ToolKind::Read, safe: false, provenance: Provenance::Mcp })];
        assert_eq!(run_tool(&call_named("echo"), &ctx(), &t).await.result.provenance, Provenance::Mcp);
    }

    fn call_named(name: &str) -> ToolCall {
        ToolCall { id: "n".into(), name: name.into(), arguments: r#"{"text": "x"}"#.into() }
    }

    #[test]
    fn builtin_specs_are_in_marvs_order_and_skill_and_plan_are_optional() {
        let names: Vec<&str> = tool_specs().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "read_file",
                "glob",
                "grep",
                // marv-rs (#322): with the other ways to find code.
                "code",
                // marv-rs #326: beside grep.
                "codemod",
                "web_fetch",
                // marv-rs (#302): next to web_fetch.
                "web_search",
                "github",
                "skill",
                "edit_file",
                "write_file",
                // marv-rs #314: after write_file.
                "notebook_edit",
                // marv-rs (#325): just before bash.
                "test",
                "bash",
                // marv-rs (#321): after bash.
                "python",
                "process",
                // marv-rs (#320): after process, whose servers it opens.
                "browser",
                // marv-rs (#323): after process.
                "wait",
                // marv-rs (#327): after wait.
                "wake_me",
                "memory",
                "plan",
                // marv-rs #305 and #303 (exit_plan: never in a session's specs, only plan mode adds it).
                "ask_user",
                // marv-rs #328: beside ask_user.
                "secret_request",
                // marv-rs (#324): after ask_user.
                "notify",
                "exit_plan",
                "agent",
                // marv-rs, after Marv #63: last, always offered.
                "recall",
                // marv-rs #319: after it, always offered.
                "send_to_agent",
                // marv-rs #329: last; the session offers it only where a connection is configured.
                "db"
            ]
        );
        assert!(!tool_specs_for(false, true, true).iter().any(|s| s.name == "skill"));
        assert_eq!(tool_specs_for(true, true, true).len(), 28);
        assert!(!tool_specs_for(true, true, true).iter().any(|s| s.name == "exit_plan"));
        assert!(!tool_specs_for(true, false, true).iter().any(|s| s.name == "plan"));
        assert_eq!(tool_specs_for(true, false, true).len(), 27);
        // github only where it's offered (#47), the same values every time (cache).
        assert!(!tool_specs_for(true, true, false).iter().any(|s| s.name == "github"));
        assert_eq!(tool_specs_for(true, true, true), tool_specs_for(true, true, true));
        let agent = ToolCall { id: "1".into(), name: "agent".into(), arguments: "{}".into() };
        assert!(is_parallel_call(&agent, builtin_tools()));
    }

    // Ports tests/tools.test.ts "the turn's checkpoint" (#16).
    mod checkpoint {
        use super::*;
        use crate::test_support::project;
        use crate::types::Checkpoint;

        type Order = Arc<Mutex<Vec<&'static str>>>;

        struct Counting(Order);
        #[async_trait]
        impl Checkpoint for Counting {
            async fn checkpoint(&self) {
                self.0.lock().unwrap().push("checkpoint");
            }
        }
        struct Saying(Order, Decision);
        #[async_trait]
        impl Approver for Saying {
            async fn approve(&self, _request: ApprovalRequest) -> Decision {
                self.0.lock().unwrap().push("approve");
                self.1.clone()
            }
        }

        fn named(name: &str, args: Value) -> ToolCall {
            ToolCall { id: "c1".into(), name: name.into(), arguments: args.to_string() }
        }
        fn counted(root: &std::path::Path, order: &Order, answer: Option<Decision>) -> ToolContext {
            let mut ctx = ToolContext::new(root);
            ctx.sandbox = Arc::new(marv_sandbox::Sandbox::from_env(false));
            ctx.checkpoint = Some(Arc::new(Counting(order.clone())));
            ctx.approver = answer.map(|a| Arc::new(Saying(order.clone(), a)) as Arc<dyn Approver>);
            ctx
        }
        fn without_approvals(order: &Order) -> Vec<&'static str> {
            order.lock().unwrap().iter().copied().filter(|e| *e != "approve").collect()
        }

        #[tokio::test]
        async fn taken_before_a_change_runs_approved_and_in_yolo() {
            let root = project("checkpoint-yes");
            let order: Order = Arc::default();
            let ctx = counted(root.path(), &order, Some(Decision::Yes));
            run_tool(&named("write_file", serde_json::json!({"path": "new.txt", "content": "x\n"})), &ctx, builtin_tools()).await;
            assert_eq!(*order.lock().unwrap(), ["approve", "checkpoint"]);
            order.lock().unwrap().clear();
            let yolo = ToolContext { yolo: true, approver: None, ..ctx.clone() };
            run_tool(&named("read_file", serde_json::json!({"path": "src/app.ts"})), &yolo, builtin_tools()).await;
            let edit = named("edit_file", serde_json::json!({"path": "src/app.ts", "old_string": "main", "new_string": "start"}));
            let edited = run_tool(&edit, &yolo, builtin_tools()).await;
            assert_eq!(edited.result.approval, Some(Approval::Auto), "{}", edited.result.output);
            assert_eq!(*order.lock().unwrap(), ["checkpoint"]);
            run_tool(&named("bash", serde_json::json!({"command": "true"})), &ctx, builtin_tools()).await;
            assert_eq!(without_approvals(&order), ["checkpoint", "checkpoint"]);
        }

        #[tokio::test]
        async fn not_for_reads_and_not_when_declined_invalid_or_aborted() {
            let root = project("checkpoint-no");
            let order: Order = Arc::default();
            let ctx = counted(root.path(), &order, None);
            for (name, args) in [
                ("read_file", serde_json::json!({"path": "src/app.ts"})),
                ("glob", serde_json::json!({"pattern": "**/*.ts"})),
                ("grep", serde_json::json!({"pattern": "greet"})),
            ] {
                run_tool(&named(name, args), &ctx, builtin_tools()).await;
            }
            let write = named("write_file", serde_json::json!({"path": "a.txt", "content": "x"}));
            run_tool(&write, &counted(root.path(), &order, Some(Decision::No)), builtin_tools()).await;
            let yes = counted(root.path(), &order, Some(Decision::Yes));
            run_tool(&named("write_file", serde_json::json!({"nope": true})), &yes, builtin_tools()).await;
            yes.cancel.cancel();
            run_tool(&write, &yes, builtin_tools()).await;
            assert!(without_approvals(&order).is_empty());
        }

        /// A tool that changes nothing in the project (an MCP server's, memory, a subagent).
        struct Outsider;
        #[async_trait]
        impl Tool for Outsider {
            type Input = Value;
            fn name(&self) -> &str {
                "outsider"
            }
            fn description(&self) -> &str {
                ""
            }
            fn schema(&self) -> Value {
                serde_json::json!({"type": "object"})
            }
            fn kind(&self) -> ToolKind {
                ToolKind::Execute
            }
            fn provenance(&self) -> Provenance {
                Provenance::Project
            }
            fn checkpoint(&self) -> bool {
                false
            }
            fn label(&self, _input: &Value) -> String {
                "x".into()
            }
            async fn run(&self, _input: &Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput::ok("ok", "ok"))
            }
        }

        #[tokio::test]
        async fn not_for_a_tool_that_changes_nothing_in_the_project() {
            let root = project("checkpoint-outsider");
            let order: Order = Arc::default();
            let ctx = counted(root.path(), &order, Some(Decision::Yes));
            let out = run_tool(&named("outsider", serde_json::json!({})), &ctx, &[Arc::new(Outsider) as ToolRef]).await;
            assert_eq!(out.result.output, "ok");
            assert!(without_approvals(&order).is_empty());
        }

        #[test]
        fn the_default_is_any_kind_that_changes_files_and_memory_and_agent_opt_out() {
            let takes = |name: &str| builtin_tools().iter().find(|t| t.name() == name).unwrap().checkpoint();
            for name in ["edit_file", "write_file", "bash"] {
                assert!(takes(name), "{name}");
            }
            for name in ["read_file", "glob", "grep", "web_fetch", "skill", "memory", "plan", "agent"] {
                assert!(!takes(name), "{name}");
            }
        }

        /// Marv's "a failing checkpoint doesn't fail the call": here `Checkpoint::checkpoint` can't fail (it returns
        /// nothing), so what's left to check is that a stop while it runs doesn't run the call.
        struct StopsMeanwhile(tokio_util::sync::CancellationToken);
        #[async_trait]
        impl Checkpoint for StopsMeanwhile {
            async fn checkpoint(&self) {
                self.0.cancel();
            }
        }

        #[tokio::test]
        async fn a_stop_while_checkpointing_is_an_interrupt_and_writes_nothing() {
            let root = project("checkpoint-stop");
            let order: Order = Arc::default();
            let mut ctx = counted(root.path(), &order, Some(Decision::Yes));
            ctx.checkpoint = Some(Arc::new(StopsMeanwhile(ctx.cancel.clone())));
            let out =
                run_tool(&named("write_file", serde_json::json!({"path": "b.txt", "content": "x\n"})), &ctx, builtin_tools())
                    .await;
            assert_eq!(out.result.output, INTERRUPTED);
            // Marv keeps the answer the call got: it was approved, then stopped.
            assert_eq!(out.result.approval, Some(Approval::Decided(Decision::Yes)));
            assert!(!root.path().join("b.txt").exists());
        }
    }

    /// #265's contract: for every action of every built-in tool, the minimal call parses, and so does the same call
    /// with every other field sent as `""` (what a model on the Responses API sends), read as the minimal one.
    #[test]
    fn a_minimal_call_padded_with_empty_strings_reads_as_the_minimal_call() {
        use serde_json::json;
        let calls = [
            ("read_file", json!({"path": "a.txt"})),
            ("glob", json!({"pattern": "*.rs"})),
            ("grep", json!({"pattern": "x"})),
            ("code", json!({"action": "definition", "path": "a.rs", "line": 1, "symbol": "a"})),
            ("code", json!({"action": "symbols", "query": "q"})),
            ("code", json!({"action": "rename", "path": "a.rs", "line": 1, "symbol": "a", "new_name": "b"})),
            ("code", json!({"action": "call_hierarchy", "path": "a.rs", "line": 1, "symbol": "a", "direction": "outgoing"})),
            ("codemod", json!({"action": "search", "pattern": "x", "lang": "rust"})),
            ("codemod", json!({"action": "rule", "yaml": "language: rust\nrule:\n  pattern: x\n"})),
            ("web_fetch", json!({"url": "https://example.com"})),
            ("web_search", json!({"query": "q"})),
            ("github", json!({"args": ["pr", "list"]})),
            ("skill", json!({"name": "s"})),
            ("edit_file", json!({"path": "a.txt", "old_string": "a", "new_string": ""})),
            ("write_file", json!({"path": "a.txt", "content": ""})),
            ("notebook_edit", json!({"path": "a.ipynb", "cell": 1, "source": ""})),
            ("notebook_edit", json!({"path": "a.ipynb", "action": "insert", "source": "", "cell_type": "code"})),
            ("notebook_edit", json!({"path": "a.ipynb", "action": "delete", "cell": "4f2a9c1e", "source": ""})),
            ("bash", json!({"command": "ls"})),
            ("test", json!({})),
            ("python", json!({"code": "1"})),
            ("python", json!({"action": "vars"})),
            ("process", json!({"action": "start", "command": "ls"})),
            ("process", json!({"action": "logs", "name": "dev"})),
            ("process", json!({"action": "stop", "name": "dev"})),
            ("process", json!({"action": "list"})),
            ("process", json!({"action": "serve", "path": "dist"})),
            ("browser", json!({"action": "open", "url": "localhost:5173"})),
            ("browser", json!({"action": "snapshot"})),
            ("browser", json!({"action": "click", "ref": "e1"})),
            ("browser", json!({"action": "type", "ref": "e1", "text": "x"})),
            ("browser", json!({"action": "eval", "js": "1"})),
            ("wait", json!({"conditions": [{"type": "port", "port": 3000}]})),
            ("wake_me", json!({"in": "15m", "note": "n"})),
            ("memory", json!({"action": "add", "scope": "project", "text": "t"})),
            ("memory", json!({"action": "remove", "scope": "personal", "text": "t"})),
            ("plan", json!({"items": []})),
            (
                "ask_user",
                json!({"questions": [{"question": "q?", "header": "h", "options": [
                {"label": "a", "description": "a"}, {"label": "b", "description": "b"}]}]}),
            ),
            ("secret_request", json!({"name": "FLY_TOKEN", "purpose": "p"})),
            ("notify", json!({"title": "t"})),
            ("exit_plan", json!({"plan": "p"})),
            ("agent", json!({"description": "d", "prompt": "p"})),
            ("recall", json!({"query": "q"})),
            ("recall", json!({"page": 1})),
            ("send_to_agent", json!({"id": "agent-1", "message": "m"})),
            ("db", json!({"action": "schema"})),
        ];
        for tool in builtin_tools() {
            assert!(calls.iter().any(|(name, _)| *name == tool.name()), "no minimal call for {}", tool.name());
        }
        for (name, minimal) in calls {
            let tool = builtin_tools().iter().find(|t| t.name() == name).unwrap();
            assert!(tool.parse(minimal.clone()).is_ok(), "{name} {minimal}");
            let mut padded = minimal.as_object().unwrap().clone();
            for field in tool.spec().parameters["properties"].as_object().unwrap().keys() {
                padded.entry(field.clone()).or_insert(json!(""));
            }
            let (repaired, fixes) = schema_repaired(tool.as_ref(), Value::Object(padded));
            assert_eq!(repaired, minimal, "{name}");
            assert!(fixes.is_empty(), "{name}: {fixes:?}");
            assert!(tool.parse(repaired).is_ok(), "{name}");
        }
    }

    /// The names other coding agents have for these fields: read as ours, with a note, and the call left as sent.
    #[tokio::test]
    async fn other_agents_field_names_are_read_as_ours() {
        use serde_json::json;
        let root = crate::test_support::project("aliases");
        root.write("long.txt", (1..=900).map(|n| format!("line {n}\n")).collect::<String>());
        let ctx = ToolContext::new(root.path());
        let run = |name: &str, args: Value| {
            let call = ToolCall { id: "c".into(), name: name.into(), arguments: args.to_string() };
            let ctx = ctx.clone();
            async move { run_tool(&call, &ctx, builtin_tools()).await.result }
        };
        let out = run("read_file", json!({"file_path": "long.txt", "start_line": 800, "end_line": 850})).await;
        assert!(out.output.starts_with("  800→line 800\n") && out.output.contains("lines 800-850 of 900"), "{}", out.output);
        assert!(out.output.contains("\"file_path\" was read as \"path\""), "{}", out.output);
        let out = run("grep", json!({"pattern": "greet", "include": "*.nothing"})).await;
        assert!(!out.output.contains("greet.ts"), "searched past the filter: {}", out.output);
        // Every table names real fields, and never one the schema has.
        for tool in builtin_tools() {
            let spec = tool.spec();
            let properties = spec.parameters["properties"].as_object().unwrap();
            for alias in tool.aliases() {
                let (theirs, ours) = match alias {
                    crate::schema_repair::Alias::Field(theirs, ours) => (theirs, *ours),
                    crate::schema_repair::Alias::LastLine(theirs) => (theirs, "limit"),
                };
                assert!(properties.contains_key(ours) && !properties.contains_key(*theirs), "{} {theirs}", tool.name());
            }
        }
        // Still not a call: the note doesn't say it was repaired.
        let out = run("read_file", json!({"filepaths": "long.txt"})).await;
        assert!(out.is_error && out.output.contains("Marv: the call wasn't run."), "{}", out.output);
        // A write with a field nobody knows isn't guessed at: `mode: "append"` left out would replace the file.
        let args = json!({"file_path": "long.txt", "content": "x", "mode": "append"});
        let out = run("write_file", args).await;
        assert!(out.is_error && out.output.contains("missing field `path`"), "{}", out.output);
        let tool = |name: &str| builtin_tools().iter().find(|t| t.name() == name).unwrap().clone();
        let edit = json!({"file_path": "a", "old_str": "b", "new_str": "c"});
        assert_eq!(
            schema_repaired(tool("edit_file").as_ref(), edit).0,
            json!({"path": "a", "old_string": "b", "new_string": "c"})
        );
        assert_eq!(schema_repaired(tool("bash").as_ref(), json!({"cmd": "ls"})).0, json!({"command": "ls"}));
        let cwd = json!({"cmd": "rm -rf build", "cwd": "sub"});
        assert!(tool("bash").parse(schema_repaired(tool("bash").as_ref(), cwd).0).is_err());
    }

    #[tokio::test]
    async fn a_panicking_tool_is_a_failed_call_that_doesnt_quote_what_it_worked_on() {
        let tools: Vec<ToolRef> =
            vec![std::sync::Arc::new(Echo { kind: ToolKind::Read, safe: true, provenance: Provenance::Web })];
        let call = ToolCall { id: "1".into(), name: "echo".into(), arguments: r#"{"text": "panic"}"#.into() };
        let out = run_tool(&call, &ToolContext::new("/p"), &tools).await.result;
        assert!(
            out.is_error && out.output.contains("echo crashed on this call") && out.output.contains("registry.rs:"),
            "{}",
            out.output
        );
        assert!(!out.output.contains("quoting"), "{}", out.output);
    }

    #[tokio::test]
    async fn broken_arguments_are_echoed_in_part_when_long() {
        let tools: Vec<ToolRef> =
            vec![std::sync::Arc::new(Echo { kind: ToolKind::Read, safe: true, provenance: Provenance::Project })];
        let arguments = format!(r#"{{"text": "{}"#, "x".repeat(100_000));
        let call = ToolCall { id: "1".into(), name: "echo".into(), arguments };
        let out = run_tool(&call, &ToolContext::new("/p"), &tools).await.result;
        assert!(out.output.contains("not valid JSON") && out.output.len() < 1_300, "{}", out.output.len());
    }
}
