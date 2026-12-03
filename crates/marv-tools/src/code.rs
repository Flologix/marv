//! The `code` tool (#322): go to definition, find references, hover, symbols, call hierarchy and rename, answered by
//! the project's language servers ([`crate::lsp`]). New in marv-rs: Marv (TypeScript) has no such tool.
//!
//! - **A place** is `{path, line, symbol}`: the model's words, turned into the server's position by finding the
//!   symbol on that line (or a line or two off: `lsp::position::find_symbol`). `symbols` takes a `query` (a workspace
//!   search) or a `path` alone (that file's outline).
//! - **Reading** (everything but `rename`) changes nothing, so it runs unasked once the language's server is running,
//!   and plan mode keeps it. Starting a server runs the project's build scripts, macros and plugins (in the sandbox,
//!   the project read-only, no network), so the call that starts one asks as a sandboxed command does: it runs unasked
//!   with `approveSandboxed` (the default) or yolo, and is asked otherwise (scope `code:start`).
//! - **Cold servers**: a server still starting or indexing gets a short wait, then the answer is "indexing, try
//!   again", never a long block; an empty answer while it indexes says the same, not "nothing found".
//! - **Locations outside the project** (the standard library, a dependency) are shown by path only: Marv reads a line
//!   of text to show only from files inside the project, so a server can't make it read anything else.
//! - **Rename** asks like a multi-file edit (scope "files"): the server's `WorkspaceEdit` becomes every file's new
//!   text, shown as one preview of all the files, written all or nothing under every file's lock
//!   (`apply_patch::write_plan`: formatter, file versions) after the turn's checkpoint, so one `/undo` takes it back.
//!   What lands is exactly what was approved: the preview's plan is kept, and a file that changed since is a refusal,
//!   not a new plan. Every edited file must be a regular file inside the project, outside `.git` when confined, and
//!   not a protected path; an edit that creates, moves or deletes files is refused (`git mv` and edit_file do those).
//!   Plan mode refuses it. The new errors the servers then see are appended ([`crate::lsp::after_edit`]).
//! - Main agent only (`floor::MAIN_AGENT_ONLY`): the servers belong to the session and its project root; a subagent
//!   (a worktree's other root) has no `ToolContext::lsp`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::apply_patch::{ChangeKind, FileChange, PatchPlan, Written, change_diff, heading, resolve_target, write_plan};
use crate::diff::{change_summary, shown_diff};
use crate::edit_file::{INTERRUPTED_BEFORE_WRITE, await_before_change, files_scope, protected_target, start_before_change};
use crate::file_lock::with_file_locks;
use crate::files::{project_path, require_regular_file, resolve_in_project, touches_git};
use crate::lsp::position::{TextEdit, apply_edits, byte_col, col_of, find_symbol};
use crate::lsp::{Edited, Encoding, Language, Lsp, LspError, Server, file_uri, uri_path};
use crate::types::{DiffLine, Preview, PreviewFile, Scope, Tool, ToolContext, ToolError, ToolOutput};

/// How long a call waits for a server that is starting before it answers "indexing, try again".
pub const READY_WAIT: Duration = Duration::from_secs(10);
/// How long a request may take from a server that is ready and done indexing.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// … and from one still indexing (it may answer, or block until it's done).
pub const INDEXING_TIMEOUT: Duration = Duration::from_secs(5);
/// References listed (the rest counted).
pub const MAX_REFERENCES: usize = 200;
/// Symbols listed.
pub const MAX_SYMBOLS: usize = 50;
/// Outline lines listed.
const MAX_OUTLINE: usize = 300;
/// Hover text kept.
const MAX_HOVER_CHARS: usize = 6000;
/// A line shown next to a location is cut here.
const MAX_LINE_CHARS: usize = 200;
/// Files one rename may change.
pub const MAX_RENAME_FILES: usize = 500;
/// Planned renames kept for their run (previews of calls not run yet).
const KEPT_PLANS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeAction {
    Definition,
    References,
    Hover,
    Symbols,
    Rename,
    CallHierarchy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Incoming,
    Outgoing,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeInput {
    pub action: CodeAction,
    pub path: Option<String>,
    /// 1-based.
    pub line: Option<u64>,
    pub symbol: Option<String>,
    pub query: Option<String>,
    pub new_name: Option<String>,
    pub direction: Option<Direction>,
}

impl CodeInput {
    fn needs_place(&self) -> bool {
        !matches!(self.action, CodeAction::Symbols)
    }
}

/// The tool's description, as the model reads it (byte-stable: the prompt cache).
pub const DESCRIPTION: &str = "Navigate code through the project's language servers (rust-analyzer, pyright, gopls, typescript-language-server: whichever is installed). Actions: definition, references, hover (type and docs), call_hierarchy (direction incoming: who calls it; outgoing: what it calls) and rename (every reference across the project, as one change the user may be asked to approve), each at a place given as path, line and the symbol on that line; symbols searches the workspace by name (query), or outlines one file (path alone). Prefer it over grep to find where something is defined or used. A server that just started may still be indexing: then try again shortly.";

/// What a step gives back early: an answer for the model (indexing), or an error.
/// Boxed: a `ToolOutput` is large, and most steps return early rarely.
type Early = Box<Result<ToolOutput, ToolError>>;

fn fail(e: ToolError) -> Early {
    Box::new(Err(e))
}

fn answer(out: ToolOutput) -> Early {
    Box::new(Ok(out))
}

fn host(ctx: &ToolContext) -> Result<&Arc<Lsp>, ToolError> {
    ctx.lsp.as_ref().ok_or_else(|| ToolError::new("Code navigation isn't available here (it's the main agent's tool)."))
}

fn indexing(server: &Server) -> ToolOutput {
    ToolOutput::ok(
        format!(
            "{} is still indexing the project (it started {} s ago). Try again in a little while; grep and read_file work meanwhile.",
            server.name(),
            server.age()
        ),
        "indexing",
    )
}

/// The place a call names, read from disk and found on its line.
struct Place {
    absolute: PathBuf,
    shown: String,
    text: String,
    language: Language,
    /// 0-based line and byte offset.
    line: usize,
    byte: usize,
}

fn place(input: &CodeInput, ctx: &ToolContext) -> Result<(Place, Option<String>), ToolError> {
    let path = input.path.as_deref().unwrap_or("");
    let (absolute, shown, text, language) = file_of(path, ctx)?;
    let line = input.line.unwrap_or(1) as usize;
    let symbol = input.symbol.as_deref().unwrap_or("");
    let (at, byte) = find_symbol(&text, line, symbol).map_err(|e| ToolError(format!("{shown}: {e}")))?;
    let moved = (at + 1 != line).then(|| format!("(\"{}\" is on line {}, not {line}.)", symbol.trim(), at + 1));
    Ok((Place { absolute, shown, text, language, line: at, byte }, moved))
}

/// A source file of the project the servers can read: resolved, a regular file, of a language Marv has servers for.
fn file_of(path: &str, ctx: &ToolContext) -> Result<(PathBuf, String, String, Language), ToolError> {
    let absolute = resolve_in_project(ctx, path)?;
    if !absolute.starts_with(&ctx.root) {
        return Err(ToolError::new(format!("{path}: code works on the project's own files only.")));
    }
    let shown = project_path(&ctx.root, &absolute);
    require_regular_file(&absolute, &shown)?;
    let Some(language) = Language::from_path(&absolute) else {
        return Err(ToolError::new(format!(
            "{shown}: code works on Rust, Python, Go and TypeScript or JavaScript files; use grep for this one."
        )));
    };
    let text = std::fs::read_to_string(&absolute).map_err(|e| ToolError(format!("Couldn't read {shown}: {e}")))?;
    Ok((absolute, shown, text, language))
}

/// The language's server, ready: an early answer "indexing, try again" when it's still starting after [`READY_WAIT`].
async fn ready_server(language: Language, ctx: &ToolContext) -> Result<Arc<Server>, Early> {
    let lsp = host(ctx).map_err(fail)?;
    let server = lsp.server(language, &ctx.sandbox).map_err(|e| Err(ToolError(e)))?;
    ctx.report_progress(format!("waiting for {}", server.name()));
    match server.ready(READY_WAIT).await {
        Ok(true) => Ok(server),
        Ok(false) => Err(answer(indexing(&server))),
        Err(_) => Err(fail(ToolError(lsp.unavailable(language).unwrap_or_else(|| format!("{} stopped.", server.name()))))),
    }
}

/// One request, bounded: a timeout while indexing is "indexing, try again".
async fn ask(server: &Server, ctx: &ToolContext, method: &str, params: Value) -> Result<Value, Early> {
    let busy = server.indexing();
    let timeout = if busy { INDEXING_TIMEOUT } else { REQUEST_TIMEOUT };
    let request = server.request(method, params, timeout);
    let reply = tokio::select! {
        reply = request => reply,
        () = ctx.cancel.cancelled() => return Err(fail(ToolError::new("Stopped."))),
    };
    match reply {
        Ok(value) => Ok(value),
        Err(LspError::Timeout) if busy || server.indexing() => Err(answer(indexing(server))),
        Err(LspError::Timeout) => {
            Err(fail(ToolError(format!("{} didn't answer within {} s.", server.name(), REQUEST_TIMEOUT.as_secs()))))
        }
        Err(LspError::Exited(why)) => Err(fail(ToolError(format!("{} stopped: {why}", server.name())))),
        Err(LspError::Rpc { message, .. }) => {
            let message: String = message.chars().filter(|c| !c.is_control()).take(400).collect();
            Err(fail(ToolError(format!("{}: {message}", server.name()))))
        }
    }
}

/// The open document and its position, for a request at a place.
async fn at(server: &Server, p: &Place) -> Result<Value, Early> {
    server.sync(&p.absolute, &p.text).await.map_err(|e| Err(ToolError(format!("{} stopped: {e}", server.name()))))?;
    let line = p.text.split('\n').nth(p.line).unwrap_or("");
    let character = col_of(line, p.byte, server.encoding());
    Ok(json!({"textDocument": {"uri": file_uri(&p.absolute)}, "position": {"line": p.line, "character": character}}))
}

/// Reads project files to show a location's line, each once.
struct Lines<'a> {
    ctx: &'a ToolContext,
    encoding: Encoding,
    files: BTreeMap<PathBuf, Option<Vec<String>>>,
}

/// A location, as shown: its path (project-relative inside the project; the absolute path, `~` for the home,
/// outside it), 1-based line and column, and the line's text when it's a project file.
struct Shown {
    path: String,
    line: u32,
    column: usize,
    text: Option<String>,
}

impl<'a> Lines<'a> {
    fn new(ctx: &'a ToolContext, encoding: Encoding) -> Self {
        Self { ctx, encoding, files: BTreeMap::new() }
    }

    fn show(&mut self, uri: &str, line: u32, character: u32) -> Shown {
        let Some(path) = uri_path(uri) else {
            return Shown {
                path: uri.chars().filter(|c| !c.is_control()).take(300).collect(),
                line: line + 1,
                column: character as usize + 1,
                text: None,
            };
        };
        let inside = self.project_file(&path);
        let shown = match &inside {
            Some(absolute) => project_path(&self.ctx.root, absolute),
            None => match path.strip_prefix(&self.ctx.home) {
                Ok(rest) if !self.ctx.home.as_os_str().is_empty() => format!("~/{}", rest.display()),
                _ => path.display().to_string(),
            },
        };
        let text = inside.and_then(|absolute| {
            self.files
                .entry(absolute.clone())
                .or_insert_with(|| {
                    let small = std::fs::metadata(&absolute).is_ok_and(|m| m.is_file() && m.len() <= 4 * 1024 * 1024);
                    small
                        .then(|| std::fs::read_to_string(&absolute).ok())
                        .flatten()
                        .map(|t| t.split('\n').map(str::to_string).collect())
                })
                .as_ref()
                .and_then(|lines| lines.get(line as usize).cloned())
        });
        let column = match &text {
            Some(l) => l[..byte_col(l, character, self.encoding)].chars().count() + 1,
            None => character as usize + 1,
        };
        let text = text.map(|t| t.trim().trim_end_matches('\r').chars().take(MAX_LINE_CHARS).collect());
        Shown { path: shown, line: line + 1, column, text }
    }

    /// `path` resolved inside the project (symlinks included), or None: then nothing of it is read.
    fn project_file(&self, path: &Path) -> Option<PathBuf> {
        let ctx = self.ctx;
        let resolved = marv_sandbox::resolve_in_project(&ctx.root, &path.to_string_lossy(), &ctx.home).ok()?;
        let canonical_root = std::fs::canonicalize(&ctx.root).unwrap_or_else(|_| ctx.root.clone());
        let real = std::fs::canonicalize(&resolved).ok()?;
        real.starts_with(&canonical_root).then_some(resolved)
    }
}

fn start_of(v: &Value) -> Option<(u32, u32)> {
    Some((v.get("line")?.as_u64()? as u32, v.get("character")?.as_u64()? as u32))
}

/// Locations from a definition's answer: a Location, a list of them, or LocationLinks.
fn locations(result: &Value) -> Vec<(String, u32, u32)> {
    let items = match result {
        Value::Array(items) => items.clone(),
        Value::Null => Vec::new(),
        one => vec![one.clone()],
    };
    items
        .iter()
        .filter_map(|l| {
            let (uri, range) = match l.get("targetUri") {
                Some(uri) => (uri, l.get("targetSelectionRange").or_else(|| l.get("targetRange"))?),
                None => (l.get("uri")?, l.get("range")?),
            };
            let (line, character) = start_of(range.get("start")?)?;
            Some((uri.as_str()?.to_string(), line, character))
        })
        .collect()
}

fn line_of(s: &Shown) -> String {
    match &s.text {
        Some(text) => format!("{}:{}:{}  {text}", s.path, s.line, s.column),
        None => format!("{}:{}:{}", s.path, s.line, s.column),
    }
}

/// A symbol kind's name (the protocol's numbers).
fn kind_name(kind: u64) -> &'static str {
    const NAMES: [&str; 26] = [
        "symbol",
        "file",
        "module",
        "namespace",
        "package",
        "class",
        "method",
        "property",
        "field",
        "constructor",
        "enum",
        "interface",
        "function",
        "variable",
        "constant",
        "string",
        "number",
        "boolean",
        "array",
        "object",
        "key",
        "null",
        "enum member",
        "struct",
        "event",
        "operator",
    ];
    match kind {
        26 => "type parameter",
        k => NAMES.get(k as usize).copied().unwrap_or("symbol"),
    }
}

fn clean(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control() || *c == '\n' || *c == '\t').take(max).collect()
}

/// Hover contents: a string, `{kind, value}`, `{language, value}`, or a list of those.
fn hover_text(contents: &Value) -> String {
    match contents {
        Value::String(s) => s.clone(),
        Value::Array(items) => items.iter().map(hover_text).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n"),
        Value::Object(o) => match (o.get("language").and_then(Value::as_str), o.get("value").and_then(Value::as_str)) {
            (Some(lang), Some(value)) => format!("```{lang}\n{value}\n```"),
            (None, Some(value)) => value.to_string(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// A WorkspaceEdit as text edits per file URI (in the server's encoding). Err: what Marv won't do with it.
fn workspace_edits(edit: &Value) -> Result<Vec<(String, Vec<TextEdit>)>, String> {
    let mut files: Vec<(String, Vec<TextEdit>)> = Vec::new();
    let mut add = |uri: &str, edits: &[Value]| -> Result<(), String> {
        let mut parsed = Vec::new();
        for e in edits {
            let range = e.get("range").ok_or("an edit without a range")?;
            let start = range.get("start").and_then(start_of).ok_or("an edit without a start")?;
            let end = range.get("end").and_then(start_of).ok_or("an edit without an end")?;
            let new_text = e.get("newText").and_then(Value::as_str).ok_or("an edit without its text")?;
            parsed.push(TextEdit { start, end, new_text: new_text.to_string() });
        }
        let uri = crate::lsp::normalize_uri(uri);
        match files.iter_mut().find(|(u, _)| *u == uri) {
            Some((_, existing)) => existing.extend(parsed),
            None => files.push((uri, parsed)),
        }
        Ok(())
    };
    if let Some(changes) = edit.get("documentChanges").and_then(Value::as_array) {
        for change in changes {
            if change.get("kind").is_some() {
                return Err("it would also create, move or delete files".into());
            }
            let uri = change.pointer("/textDocument/uri").and_then(Value::as_str).ok_or("a change without its file")?;
            add(uri, change.get("edits").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]))?;
        }
    } else if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
        for (uri, edits) in changes {
            add(uri, edits.as_array().map(Vec::as_slice).unwrap_or(&[]))?;
        }
    }
    Ok(files)
}

/// A rename, planned: every file's change; nothing written.
#[derive(Debug, Clone)]
pub struct RenamePlan {
    pub files: Vec<FileChange>,
    pub edits: usize,
    pub server: String,
}

fn plan_key(input: &CodeInput, ctx: &ToolContext) -> String {
    format!(
        "{}\0{}\0{}\0{}\0{}",
        ctx.root.display(),
        input.path.as_deref().unwrap_or(""),
        input.line.unwrap_or(0),
        input.symbol.as_deref().unwrap_or(""),
        input.new_name.as_deref().unwrap_or("")
    )
}

const PLAN_MODE_RENAME: &str = "rename changes files, and plan mode changes nothing: put the rename in your plan.";

async fn plan_rename(input: &CodeInput, ctx: &ToolContext) -> Result<RenamePlan, Early> {
    let (place, _) = place(input, ctx).map_err(fail)?;
    let server = ready_server(place.language, ctx).await?;
    let mut params = at(&server, &place).await?;
    let new_name = input.new_name.as_deref().unwrap_or("").trim();
    params["newName"] = Value::from(new_name);
    let edit = ask(&server, ctx, "textDocument/rename", params).await?;
    let name = server.name();
    if edit.is_null() {
        let symbol = input.symbol.as_deref().unwrap_or("").trim();
        return Err(fail(ToolError(format!("{name} found nothing to rename at \"{symbol}\" in {}.", place.shown))));
    }
    let per_file = workspace_edits(&edit).map_err(|why| {
        Err(ToolError(format!("{name}'s rename can't be applied here: {why}. Do it with bash (git mv) and edit_file instead.")))
    })?;
    if per_file.is_empty() || per_file.iter().all(|(_, e)| e.is_empty()) {
        return Err(fail(ToolError(format!("{name} returned no edits for this rename."))));
    }
    if per_file.len() > MAX_RENAME_FILES {
        return Err(fail(ToolError(format!(
            "The rename would change {} files; the limit is {MAX_RENAME_FILES}.",
            per_file.len()
        ))));
    }
    let encoding = server.encoding();
    let mut files = Vec::new();
    let mut edits = 0;
    for (uri, file_edits) in per_file {
        let Some(path) = uri_path(&uri) else {
            return Err(fail(ToolError(format!("{name}'s rename names a file Marv can't place: {}", clean(&uri, 200)))));
        };
        let written = path.to_string_lossy().into_owned();
        let (absolute, shown) = resolve_target(ctx, &written).map_err(|e| {
            Err(ToolError(format!("The rename would change a file outside the project ({e}); nothing was changed.")))
        })?;
        if !absolute.starts_with(&ctx.root) {
            return Err(fail(ToolError(format!("The rename would change {shown}, outside the project; nothing was changed."))));
        }
        if protected_target(&shown, ctx).is_some() {
            return Err(fail(ToolError(format!(
                "The rename would change {shown}, a protected path; nothing was changed. Rename there with edit_file, which asks for it."
            ))));
        }
        require_regular_file(&absolute, &shown).map_err(fail)?;
        let before =
            tokio::fs::read_to_string(&absolute).await.map_err(|e| Err(ToolError(format!("Couldn't read {shown}: {e}"))))?;
        let after = apply_edits(&before, &file_edits, encoding).map_err(|why| {
            Err(ToolError(format!("{name}'s edits don't fit {shown} as it is now ({why}); nothing was changed.")))
        })?;
        if after == before {
            continue;
        }
        edits += file_edits.len();
        files.push(FileChange {
            kind: ChangeKind::Update,
            path: shown.clone(),
            absolute,
            shown,
            dest: None,
            before: Some(before),
            after: Some(after),
            fuzzy: Vec::new(),
        });
    }
    if files.is_empty() {
        return Err(fail(ToolError(format!("{name}'s rename changes nothing."))));
    }
    files.sort_by(|a, b| a.shown.cmp(&b.shown));
    Ok(RenamePlan { files, edits, server: name })
}

#[derive(Default)]
pub struct Code {
    /// Renames planned by their preview, by call (see the module doc): what the user approved is what's written.
    planned: Mutex<Vec<(String, RenamePlan)>>,
}

impl Code {
    fn keep(&self, key: String, plan: RenamePlan) {
        let mut planned = self.planned.lock().unwrap_or_else(|e| e.into_inner());
        planned.retain(|(k, _)| *k != key);
        planned.push((key, plan));
        while planned.len() > KEPT_PLANS {
            planned.remove(0);
        }
    }

    fn take(&self, key: &str) -> Option<RenamePlan> {
        let mut planned = self.planned.lock().unwrap_or_else(|e| e.into_inner());
        let i = planned.iter().position(|(k, _)| k == key)?;
        Some(planned.remove(i).1)
    }

    /// The languages a reading call needs a server for (none known: none).
    fn languages(input: &CodeInput, ctx: &ToolContext) -> Vec<Language> {
        match input.path.as_deref() {
            Some(path) if !path.is_empty() => Language::from_path(Path::new(path)).into_iter().collect(),
            _ => ctx.lsp.as_ref().map_or_else(Vec::new, |lsp| {
                let mut found = lsp.running_languages();
                for l in Language::detect(&ctx.root) {
                    if !found.contains(&l) {
                        found.push(l);
                    }
                }
                found
            }),
        }
    }

    async fn rename(&self, input: &CodeInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.plan_mode.is_some() {
            return Err(ToolError::new(PLAN_MODE_RENAME));
        }
        if await_before_change(ctx).await {
            return Ok(ToolOutput::ok(INTERRUPTED_BEFORE_WRITE, "interrupted"));
        }
        let plan = match self.take(&plan_key(input, ctx)) {
            Some(plan) => plan,
            None => match plan_rename(input, ctx).await {
                Ok(plan) => plan,
                Err(early) => return *early,
            },
        };
        // The turn's checkpoint, as `run_tool` takes it for an edit: this tool's reads take none.
        if let Some(checkpoint) = &ctx.checkpoint {
            checkpoint.checkpoint().await;
        }
        if ctx.aborted() {
            return Ok(ToolOutput::ok(crate::registry::INTERRUPTED, "interrupted"));
        }
        let paths: Vec<String> = plan.files.iter().map(|f| f.shown.clone()).collect();
        let locked: Vec<&str> = paths.iter().map(String::as_str).collect();
        let (written, failure) = with_file_locks(ctx, &locked, || async {
            for file in &plan.files {
                let now = tokio::fs::read_to_string(&file.absolute).await.ok();
                if now.as_deref() != file.before.as_deref() {
                    return Err(ToolError(format!(
                        "{} changed since the rename was planned: nothing was written. Ask for the rename again.",
                        file.shown
                    )));
                }
            }
            Ok(write_plan(PatchPlan { files: plan.files.clone(), missing_end: false }, ctx).await)
        })
        .await?;

        let symbol = input.symbol.as_deref().unwrap_or("").trim();
        let new_name = input.new_name.as_deref().unwrap_or("").trim();
        let mut lines = Vec::new();
        let mut notes = String::new();
        let mut diff_lines: Vec<DiffLine> = Vec::new();
        let (mut added, mut removed) = (0, 0);
        let mut edited = Vec::new();
        for Written { change, formatted } in &written {
            let after = formatted.as_ref().map(|f| f.content.as_str());
            let diff = change_diff(change.before.as_deref(), after);
            added += diff.added;
            removed += diff.removed;
            lines.push(format!("{} ({})", heading(change, true), change_summary(&diff)));
            if !diff_lines.is_empty() && !diff.lines.is_empty() {
                diff_lines.push(DiffLine::gap());
            }
            diff_lines.extend(diff.lines);
            if let (Some(formatted), Some(wrote)) = (formatted, &change.after) {
                notes.push_str(&crate::formatter::notes(formatted, wrote));
            }
        }
        for Written { change, formatted } in &written {
            if let Some(formatted) = formatted {
                edited.push(Edited {
                    shown: &change.shown,
                    absolute: &change.absolute,
                    before: change.before.as_deref(),
                    after: &formatted.content,
                });
            }
        }
        let diagnostics = crate::lsp::after_edit(ctx, &edited).await;
        let summary = change_summary(&crate::diff::Diff { lines: Vec::new(), added, removed });
        let mut result = match &failure {
            None => ToolOutput::ok(
                format!(
                    "Renamed {symbol} to {new_name} with {}: {} edit{} in {} file{}.\n{}{notes}{diagnostics}",
                    plan.server,
                    plan.edits,
                    if plan.edits == 1 { "" } else { "s" },
                    written.len(),
                    if written.len() == 1 { "" } else { "s" },
                    lines.join("\n")
                ),
                summary,
            ),
            Some(failure) => {
                let applied =
                    if lines.is_empty() { "Nothing was changed.".to_string() } else { format!("Changed:\n{}", lines.join("\n")) };
                let mut out = ToolOutput::error(format!(
                    "The rename stopped part-way. {applied}\nFailed: {failure}\nThe other files weren't changed; /undo restores the whole turn.{notes}{diagnostics}"
                ));
                out.summary = summary;
                out
            }
        };
        if !diff_lines.is_empty() {
            result.diff = Some(shown_diff(&diff_lines));
        }
        result.changed = written.iter().map(|w| w.change.shown.clone()).collect();
        Ok(result)
    }

    async fn read(&self, input: &CodeInput, ctx: &ToolContext) -> Result<ToolOutput, Early> {
        if input.action == CodeAction::Symbols {
            return symbols(input, ctx).await;
        }
        let (place, moved) = place(input, ctx).map_err(fail)?;
        let server = ready_server(place.language, ctx).await?;
        let params = at(&server, &place).await?;
        let symbol = input.symbol.as_deref().unwrap_or("").trim().to_string();
        let mut lines = Lines::new(ctx, server.encoding());
        let empty = |what: &str| -> Result<ToolOutput, Early> {
            if server.indexing() {
                return Err(answer(indexing(&server)));
            }
            Ok(ToolOutput::ok(
                format!("{} found {what} for \"{symbol}\" at {}:{}.", server.name(), place.shown, place.line + 1),
                "none",
            ))
        };
        let mut output = match input.action {
            CodeAction::Definition => {
                let found = locations(&ask(&server, ctx, "textDocument/definition", params).await?);
                if found.is_empty() {
                    return empty("no definition");
                }
                let shown: Vec<String> = found.iter().map(|(uri, l, c)| line_of(&lines.show(uri, *l, *c))).collect();
                let n = shown.len();
                ToolOutput::ok(shown.join("\n"), if n == 1 { "1 definition".to_string() } else { format!("{n} definitions") })
            }
            CodeAction::References => {
                let mut params = params;
                params["context"] = json!({"includeDeclaration": true});
                let found = locations(&ask(&server, ctx, "textDocument/references", params).await?);
                if found.is_empty() {
                    return empty("no references");
                }
                references(&found, &mut lines, &symbol)
            }
            CodeAction::Hover => {
                let hover = ask(&server, ctx, "textDocument/hover", params).await?;
                let text = hover.get("contents").map(hover_text).unwrap_or_default();
                if text.trim().is_empty() {
                    return empty("nothing to show");
                }
                let mut text = clean(text.trim(), MAX_HOVER_CHARS);
                if text.chars().count() >= MAX_HOVER_CHARS {
                    text.push_str("\n…");
                }
                ToolOutput::ok(text, "hover")
            }
            CodeAction::CallHierarchy => {
                let items = ask(&server, ctx, "textDocument/prepareCallHierarchy", params).await?;
                let Some(item) = items.as_array().and_then(|a| a.first()).cloned() else {
                    return empty("no function or method");
                };
                let direction = input.direction.unwrap_or(Direction::Incoming);
                let (method, side) = match direction {
                    Direction::Incoming => ("callHierarchy/incomingCalls", "from"),
                    Direction::Outgoing => ("callHierarchy/outgoingCalls", "to"),
                };
                let calls = ask(&server, ctx, method, json!({"item": item})).await?;
                let calls = calls.as_array().cloned().unwrap_or_default();
                let name = clean(item.get("name").and_then(Value::as_str).unwrap_or(&symbol), 120);
                if calls.is_empty() {
                    let what = if direction == Direction::Incoming { "callers" } else { "calls" };
                    return empty(&format!("no {what}"));
                }
                let mut out = vec![match direction {
                    Direction::Incoming => {
                        format!("{} caller{} of {name}:", calls.len(), if calls.len() == 1 { "" } else { "s" })
                    }
                    Direction::Outgoing => format!("{name} calls {}:", calls.len()),
                }];
                for call in calls.iter().take(MAX_REFERENCES) {
                    let Some(other) = call.get(side) else { continue };
                    let uri = other.get("uri").and_then(Value::as_str).unwrap_or("");
                    let (l, c) = other.pointer("/selectionRange/start").and_then(start_of).unwrap_or((0, 0));
                    let shown = lines.show(uri, l, c);
                    let kind = kind_name(other.get("kind").and_then(Value::as_u64).unwrap_or(0));
                    let times = call.get("fromRanges").and_then(Value::as_array).map_or(0, Vec::len);
                    let times = if times > 1 { format!(" ({times} calls)") } else { String::new() };
                    let other_name = clean(other.get("name").and_then(Value::as_str).unwrap_or("?"), 120);
                    out.push(format!("  {other_name} ({kind}) {}:{}{times}", shown.path, shown.line));
                }
                if calls.len() > MAX_REFERENCES {
                    out.push(format!("  … and {} more", calls.len() - MAX_REFERENCES));
                }
                let n = calls.len();
                ToolOutput::ok(out.join("\n"), format!("{n} call{}", if n == 1 { "" } else { "s" }))
            }
            CodeAction::Symbols | CodeAction::Rename => unreachable!("handled above"),
        };
        if let Some(moved) = moved {
            output.output = format!("{moved}\n{}", output.output);
        }
        Ok(output)
    }
}

fn references(found: &[(String, u32, u32)], lines: &mut Lines<'_>, symbol: &str) -> ToolOutput {
    let mut by_file: BTreeMap<String, Vec<Shown>> = BTreeMap::new();
    for (uri, l, c) in found {
        let shown = lines.show(uri, *l, *c);
        by_file.entry(shown.path.clone()).or_default().push(shown);
    }
    let total = found.len();
    let files = by_file.len();
    let mut out = vec![format!(
        "{total} reference{} to {symbol} in {files} file{}:",
        if total == 1 { "" } else { "s" },
        if files == 1 { "" } else { "s" }
    )];
    let mut listed = 0;
    for (path, mut refs) in by_file {
        if listed >= MAX_REFERENCES {
            break;
        }
        refs.sort_by_key(|r| (r.line, r.column));
        out.push(path);
        for r in refs.iter().take(MAX_REFERENCES - listed) {
            out.push(match &r.text {
                Some(text) => format!("  {}:{}  {text}", r.line, r.column),
                None => format!("  {}:{}", r.line, r.column),
            });
            listed += 1;
        }
    }
    if listed < total {
        out.push(format!("… and {} more", total - listed));
    }
    ToolOutput::ok(out.join("\n"), format!("{total} reference{}", if total == 1 { "" } else { "s" }))
}

async fn symbols(input: &CodeInput, ctx: &ToolContext) -> Result<ToolOutput, Early> {
    let query = input.query.as_deref().map(str::trim).filter(|q| !q.is_empty());
    let Some(query) = query else {
        return outline(input, ctx).await;
    };
    let languages = Code::languages(input, ctx);
    if languages.is_empty() {
        return Err(fail(ToolError::new(
            "Marv couldn't tell this project's languages (no Cargo.toml, pyproject.toml, go.mod or package.json at its root): give a path to search with that file's language server.",
        )));
    }
    let mut out = Vec::new();
    let mut notes = Vec::new();
    let mut total = 0;
    for language in languages {
        let server = match ready_server(language, ctx).await {
            Ok(server) => server,
            Err(early) => {
                notes.push(match *early {
                    Ok(busy) => busy.output,
                    Err(e) => e.0,
                });
                continue;
            }
        };
        let found = match ask(&server, ctx, "workspace/symbol", json!({"query": query})).await {
            Ok(found) => found,
            Err(early) => {
                notes.push(match *early {
                    Ok(busy) => busy.output,
                    Err(e) => e.0,
                });
                continue;
            }
        };
        let found = found.as_array().cloned().unwrap_or_default();
        if found.is_empty() && server.indexing() {
            notes.push(indexing(&server).output);
            continue;
        }
        let mut lines = Lines::new(ctx, server.encoding());
        for s in &found {
            total += 1;
            if out.len() >= MAX_SYMBOLS {
                continue;
            }
            let name = clean(s.get("name").and_then(Value::as_str).unwrap_or("?"), 120);
            let kind = kind_name(s.get("kind").and_then(Value::as_u64).unwrap_or(0));
            let uri = s.pointer("/location/uri").and_then(Value::as_str).unwrap_or("");
            let (l, c) = s.pointer("/location/range/start").and_then(start_of).unwrap_or((0, 0));
            let shown = lines.show(uri, l, c);
            let container = s
                .get("containerName")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(|c| format!(" in {}", clean(c, 80)))
                .unwrap_or_default();
            out.push(format!("{name} ({kind}{container}) {}:{}", shown.path, shown.line));
        }
    }
    if out.is_empty() {
        if notes.is_empty() {
            return Ok(ToolOutput::ok(format!("No symbols match \"{query}\"."), "none"));
        }
        // Every server busy or missing: say why, as an answer when one is only indexing.
        let all_busy = notes.iter().all(|n| n.contains("still indexing"));
        return if all_busy { Ok(ToolOutput::ok(notes.join("\n"), "indexing")) } else { Err(fail(ToolError(notes.join("\n")))) };
    }
    if total > out.len() {
        out.push(format!("… and {} more (a longer query narrows it)", total - out.len()));
    }
    out.extend(notes);
    Ok(ToolOutput::ok(out.join("\n"), format!("{total} symbol{}", if total == 1 { "" } else { "s" })))
}

/// `symbols` with a path and no query: the file's outline.
async fn outline(input: &CodeInput, ctx: &ToolContext) -> Result<ToolOutput, Early> {
    let path = input.path.as_deref().unwrap_or("");
    let (absolute, shown, text, language) = file_of(path, ctx).map_err(fail)?;
    let server = ready_server(language, ctx).await?;
    server.sync(&absolute, &text).await.map_err(|e| Err(ToolError(format!("{} stopped: {e}", server.name()))))?;
    let found = ask(&server, ctx, "textDocument/documentSymbol", json!({"textDocument": {"uri": file_uri(&absolute)}})).await?;
    let found = found.as_array().cloned().unwrap_or_default();
    if found.is_empty() {
        if server.indexing() {
            return Err(answer(indexing(&server)));
        }
        return Ok(ToolOutput::ok(format!("{} found no symbols in {shown}.", server.name()), "none"));
    }
    let mut out = Vec::new();
    fn walk(items: &[Value], depth: usize, out: &mut Vec<String>) {
        for s in items {
            if out.len() >= MAX_OUTLINE {
                return;
            }
            let name = clean(s.get("name").and_then(Value::as_str).unwrap_or("?"), 120);
            let kind = kind_name(s.get("kind").and_then(Value::as_u64).unwrap_or(0));
            let start = s
                .pointer("/selectionRange/start")
                .or_else(|| s.pointer("/range/start"))
                .or_else(|| s.pointer("/location/range/start"))
                .and_then(start_of)
                .map_or(0, |(l, _)| l + 1);
            out.push(format!("{}{start}: {name} ({kind})", "  ".repeat(depth)));
            if let Some(children) = s.get("children").and_then(Value::as_array) {
                walk(children, depth + 1, out);
            }
        }
    }
    walk(&found, 0, &mut out);
    let n = out.len();
    let more = if n >= MAX_OUTLINE { "\n… (cut)" } else { "" };
    Ok(ToolOutput::ok(format!("{shown}:\n{}{more}", out.join("\n")), format!("{n} symbols")))
}

#[async_trait]
impl Tool for Code {
    type Input = CodeInput;

    fn name(&self) -> &str {
        "code"
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["definition", "references", "hover", "symbols", "rename", "call_hierarchy"], "description": "What to find, or rename."},
                "path": {"type": "string", "minLength": 1, "description": "The file, relative to the project root (symbols: optional; alone, it outlines the file)."},
                "line": {"type": "integer", "minimum": 1, "description": "The line the symbol is on, from 1."},
                "symbol": {"type": "string", "minLength": 1, "description": "The identifier on that line, e.g. SessionStore."},
                "query": {"type": "string", "minLength": 1, "description": "symbols: the name, or part of it, to search the workspace for."},
                "new_name": {"type": "string", "minLength": 1, "description": "rename: the new name."},
                "direction": {"type": "string", "enum": ["incoming", "outgoing"], "description": "call_hierarchy: incoming (who calls it, the default) or outgoing (what it calls)."}
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Write
    }
    /// The project's files, and its language servers' words about them (a dependency's docs in a hover included).
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Project
    }
    /// Only a rename changes files, and it takes the checkpoint itself (a read takes none).
    fn checkpoint(&self) -> bool {
        false
    }
    fn check(&self, input: &CodeInput) -> Result<(), String> {
        for (field, value) in
            [("path", &input.path), ("symbol", &input.symbol), ("query", &input.query), ("new_name", &input.new_name)]
        {
            if value.as_deref().is_some_and(|v| v.trim().is_empty()) {
                return Err(format!("{field}: must not be empty"));
            }
        }
        if input.line == Some(0) {
            return Err("line: lines count from 1".into());
        }
        if input.needs_place() && (input.path.is_none() || input.line.is_none() || input.symbol.is_none()) {
            return Err(
                "this action needs path, line and symbol: the file, the line the identifier is on, and the identifier".into()
            );
        }
        match input.action {
            CodeAction::Symbols if input.query.is_none() && input.path.is_none() => {
                Err("symbols needs a query (a workspace search) or a path (the file's outline)".into())
            }
            CodeAction::Rename => match input.new_name.as_deref().map(str::trim) {
                None => Err("new_name: rename needs the new name".into()),
                Some(name) if name.chars().any(char::is_whitespace) => Err("new_name: one identifier, without spaces".into()),
                Some(_) => Ok(()),
            },
            _ => Ok(()),
        }
    }
    fn label(&self, input: &CodeInput) -> String {
        let action = match input.action {
            CodeAction::Definition => "definition",
            CodeAction::References => "references",
            CodeAction::Hover => "hover",
            CodeAction::Symbols => "symbols",
            CodeAction::Rename => "rename",
            CodeAction::CallHierarchy => "call hierarchy",
        };
        let what = match input.action {
            CodeAction::Symbols => input.query.clone().or_else(|| input.path.clone()).unwrap_or_default(),
            CodeAction::Rename => {
                format!("{} → {}", input.symbol.as_deref().unwrap_or(""), input.new_name.as_deref().unwrap_or(""))
            }
            _ => input.symbol.clone().unwrap_or_default(),
        };
        let at = match (&input.path, input.line, input.action) {
            (Some(path), Some(line), a) if a != CodeAction::Symbols => format!(" ({path}:{line})"),
            _ => String::new(),
        };
        format!("{action} {what}{at}").trim().to_string()
    }
    /// A read asks only when it would start a server (it runs the project's build scripts, in the sandbox); a rename
    /// asks as a file change.
    fn needs_approval_in(&self, input: &CodeInput, ctx: &ToolContext) -> Option<bool> {
        if input.action == CodeAction::Rename {
            return None;
        }
        let Some(lsp) = &ctx.lsp else { return Some(false) };
        Some(Self::languages(input, ctx).iter().any(|l| lsp.running(*l).is_none() && lsp.unavailable(*l).is_none()))
    }
    fn scope_in(&self, input: &CodeInput, ctx: &ToolContext) -> Option<Scope> {
        match input.action {
            CodeAction::Rename => Some(files_scope(&[input.path.as_deref().unwrap_or("")], ctx)),
            _ => Some(Scope { key: "code:start".into(), description: "starting language servers in the sandbox".into() }),
        }
    }
    fn auto_safe(&self, input: &CodeInput, ctx: &ToolContext) -> bool {
        input.action != CodeAction::Rename || !touches_git(ctx, input.path.as_deref().unwrap_or(""))
    }
    /// Starting a server is a sandboxed run with the project read-only and no network, as bash's unasked commands.
    fn auto_sandboxed(&self, input: &CodeInput, _ctx: &ToolContext) -> bool {
        input.action != CodeAction::Rename
    }
    fn protected_target(&self, input: &CodeInput, ctx: &ToolContext) -> Option<marv_sandbox::ProtectedRule> {
        (input.action == CodeAction::Rename).then(|| protected_target(input.path.as_deref().unwrap_or(""), ctx)).flatten()
    }

    async fn preview(&self, input: &CodeInput, ctx: &ToolContext) -> Result<Preview, ToolError> {
        if input.action != CodeAction::Rename {
            let names: Vec<&str> = Self::languages(input, ctx).iter().map(|l| l.server_name()).collect();
            return Ok(Preview {
                title: format!(
                    "Start {} for code navigation",
                    if names.is_empty() { "a language server".to_string() } else { names.join(", ") }
                ),
                text: Some(
                    "A language server runs the project's build scripts, macros and plugins to understand the code.".into(),
                ),
                note: Some("sandboxed · project read-only · no network".into()),
                ..Preview::default()
            });
        }
        if ctx.plan_mode.is_some() {
            return Err(ToolError::new(PLAN_MODE_RENAME));
        }
        host(ctx)?;
        start_before_change(ctx);
        let plan = match plan_rename(input, ctx).await {
            Ok(plan) => plan,
            Err(early) => {
                return Err(match *early {
                    Ok(busy) => ToolError(busy.output),
                    Err(e) => e,
                });
            }
        };
        let files: Vec<PreviewFile> = plan
            .files
            .iter()
            .map(|change| PreviewFile {
                title: heading(change, false),
                diff: Some(shown_diff(&change_diff(change.before.as_deref(), change.after.as_deref()).lines)),
                note: None,
            })
            .collect();
        let preview = Preview {
            title: format!(
                "Rename {} to {} in {} file{}",
                input.symbol.as_deref().unwrap_or("").trim(),
                input.new_name.as_deref().unwrap_or("").trim(),
                files.len(),
                if files.len() == 1 { "" } else { "s" }
            ),
            files: Some(files),
            note: Some(format!("{} edits from {}", plan.edits, plan.server)),
            ..Preview::default()
        };
        self.keep(plan_key(input, ctx), plan);
        Ok(preview)
    }

    async fn run(&self, input: &CodeInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        host(ctx)?;
        if input.action == CodeAction::Rename {
            return self.rename(input, ctx).await;
        }
        match self.read(input, ctx).await {
            Ok(out) => Ok(out),
            Err(early) => *early,
        }
    }
}

#[cfg(test)]
mod tests;
