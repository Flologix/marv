//! `notebook_edit` (#314): replace, insert or delete one cell of a Jupyter notebook (`.ipynb`), named by the number or
//! id `read_file` shows (`documents::notebook`). Running cells is out of scope (a python tool may do that later).
//!
//! - Its own tool, not an `edit_file` action: edit_file's contract is exact text copied from `read_file`, and a
//!   notebook's read is a view of its cells, not the file's text. Cells in edit_file's schema would blur both.
//! - Gated exactly like edit_file: a `Write` tool under the "files" scope (its approvals, yolo, the home-folder rule
//!   and the turn's checkpoint for /undo come with that), protected paths through `edit_file::protected_target`,
//!   `.git` refused when confined, the stale-write check (`file_versions`) in the preview and again under the file
//!   lock, and the project's formatter after the write. Not in plan mode (`PLAN_MODE_TOOLS` lists only tools that
//!   read).
//! - The file's own formatting is kept: the change is spliced into the text, never re-serialized whole. Each cell's
//!   place comes from serde_json's borrowed `RawValue`s, so every other cell, the metadata, the nbformat version and
//!   the end of the file stay byte for byte. A replaced cell keeps its keys' order and, verbatim, every value it
//!   doesn't change (metadata, id, attachments); what's written new takes the file's indent, `": "` and line ending.
//! - Replacing a code cell clears its outputs and execution count (they described the old code); a cell turned into
//!   markdown loses them. A new cell gets an id when the notebook is nbformat 4.5 or later, or its cells have ids.
//! - Outputs are the project's text (`documents::notebook`); this tool returns none of them.
//! - The new text is parsed again before the write: a splice that would break the JSON writes nothing.

use std::marker::PhantomData;

use async_trait::async_trait;
use serde::Deserialize;
use serde::de::{MapAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::diff::{change_summary, diff_text, shown_diff};
use crate::edit_file::{INTERRUPTED_BEFORE_WRITE, await_before_change, files_scope, protected_target, start_before_change};
use crate::file_lock::with_file_lock;
use crate::files::{is_directory, project_path, refuse_git_in, require_regular_file, resolve_in_project, touches_git};
use crate::repair::repair_path_field;
use crate::types::{Preview, Repaired, Scope, Tool, ToolContext, ToolError, ToolOutput};

pub const NOTEBOOK_EDIT: &str = "notebook_edit";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Replace,
    Insert,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CellType {
    Code,
    Markdown,
}

impl CellType {
    fn name(self) -> &'static str {
        match self {
            CellType::Code => "code",
            CellType::Markdown => "markdown",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotebookEditInput {
    pub path: String,
    /// The cell's number as read_file shows it (1 is the first) or its id. For insert, the cell the new one follows
    /// (0 or left out: at the top).
    pub cell: Option<Value>,
    pub action: Option<Action>,
    /// Required (an optional "" would be dropped as unfilled, #265, and "" is a real source: an empty cell).
    pub source: Option<String>,
    pub cell_type: Option<CellType>,
}

impl NotebookEditInput {
    fn action(&self) -> Action {
        self.action.unwrap_or(Action::Replace)
    }
}

/// One cell's keys in the file's order, each with its value's text as it is in the file.
struct Entries<'a>(Vec<(String, &'a RawValue)>);

impl<'de: 'a, 'a> Deserialize<'de> for Entries<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V<'a>(PhantomData<&'a ()>);
        impl<'de: 'a, 'a> Visitor<'de> for V<'a> {
            type Value = Entries<'a>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a notebook cell (an object)")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Entries<'a>, M::Error> {
                let mut entries = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, &'de RawValue>()? {
                    entries.push((key, value));
                }
                Ok(Entries(entries))
            }
        }
        deserializer.deserialize_map(V(PhantomData))
    }
}

#[derive(Deserialize)]
struct Top<'a> {
    #[serde(borrow)]
    cells: &'a RawValue,
    nbformat: Option<u64>,
    nbformat_minor: Option<u64>,
}

/// A cell: where its text is in the file, and its keys.
struct Cell<'a> {
    start: usize,
    end: usize,
    entries: Vec<(String, &'a RawValue)>,
}

impl Cell<'_> {
    fn get(&self, key: &str) -> Option<&RawValue> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| *v)
    }
    fn string(&self, key: &str) -> Option<String> {
        self.get(key).and_then(|v| serde_json::from_str::<String>(v.get()).ok())
    }
    fn kind(&self) -> String {
        self.string("cell_type").unwrap_or_else(|| "unknown".into())
    }
    fn id(&self) -> Option<String> {
        self.string("id")
    }
    /// "code, id 4f2a9c1e", as read_file names it.
    fn named(&self, kind: &str) -> String {
        match self.id() {
            Some(id) => format!("{kind}, id {id}"),
            None => kind.to_string(),
        }
    }
    fn has_outputs(&self) -> bool {
        self.get("outputs").and_then(|v| serde_json::from_str::<Vec<&RawValue>>(v.get()).ok()).is_some_and(|o| !o.is_empty())
    }
}

/// Where `inner`, a slice of `outer`, starts in it.
fn offset(outer: &str, inner: &str) -> usize {
    inner.as_ptr() as usize - outer.as_ptr() as usize
}

/// How the file writes its JSON, so a new cell looks like its neighbours.
struct Style {
    /// Pretty-printed (one value per line), as Jupyter and every editor write notebooks.
    pretty: bool,
    indent: String,
    colon: String,
    comma: &'static str,
    newline: &'static str,
}

impl Style {
    fn of(text: &str) -> Style {
        let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let open = text.find('{').unwrap_or(0);
        let after = &text[open + 1..];
        let gap_len = after.find(|c: char| !c.is_whitespace()).unwrap_or(0);
        let gap = &after[..gap_len];
        let pretty = gap.contains('\n');
        let indent = gap.rsplit('\n').next().unwrap_or("").to_string();
        // The first key's colon and the space around it.
        let key = &after[gap_len..];
        let colon = key
            .strip_prefix('"')
            .and_then(|rest| {
                let mut escaped = false;
                let close = rest.find(|c: char| {
                    let end = c == '"' && !escaped;
                    escaped = c == '\\' && !escaped;
                    end
                })?;
                let rest = &rest[close + 1..];
                let n = rest.find(|c: char| !c.is_whitespace() && c != ':')?;
                Some(rest[..n].to_string())
            })
            .filter(|c| c.matches(':').count() == 1)
            .unwrap_or_else(|| ": ".into());
        let comma = if !pretty && colon.ends_with(' ') { ", " } else { "," };
        Style { pretty, indent, colon, comma, newline }
    }

    fn line(&self, base: &str, level: usize, out: &mut String) {
        if self.pretty {
            out.push_str(self.newline);
            out.push_str(base);
            for _ in 0..level {
                out.push_str(&self.indent);
            }
        }
    }

    fn value(&self, value: &Value, base: &str, level: usize, out: &mut String) {
        match value {
            Value::Array(items) if !items.is_empty() => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(self.comma);
                    }
                    self.line(base, level + 1, out);
                    self.value(item, base, level + 1, out);
                }
                self.line(base, level, out);
                out.push(']');
            }
            Value::Object(map) if !map.is_empty() => {
                let entries: Vec<(String, Piece)> = map.iter().map(|(k, v)| (k.clone(), Piece::New(v.clone()))).collect();
                self.object(&entries, base, level, out);
            }
            other => out.push_str(&other.to_string()),
        }
    }

    fn object(&self, entries: &[(String, Piece)], base: &str, level: usize, out: &mut String) {
        if entries.is_empty() {
            out.push_str("{}");
            return;
        }
        out.push('{');
        for (i, (key, piece)) in entries.iter().enumerate() {
            if i > 0 {
                out.push_str(self.comma);
            }
            self.line(base, level + 1, out);
            out.push_str(&Value::String(key.clone()).to_string());
            out.push_str(&self.colon);
            match piece {
                Piece::Raw(text) => out.push_str(text),
                Piece::New(value) => self.value(value, base, level + 1, out),
            }
        }
        self.line(base, level, out);
        out.push('}');
    }
}

/// A cell's value: kept as it is in the file, or written new.
enum Piece<'a> {
    Raw(&'a str),
    New(Value),
}

fn set<'a>(entries: &mut Vec<(String, Piece<'a>)>, key: &str, value: Value) {
    match entries.iter_mut().find(|(k, _)| k == key) {
        Some(entry) => entry.1 = Piece::New(value),
        None => entries.push((key.to_string(), Piece::New(value))),
    }
}

/// A cell's source as nbformat writes it: a list of lines, each but the last ending in a newline; or one string, where
/// the file already writes it that way.
fn source_value(source: &str, as_string: bool) -> Value {
    if as_string {
        return Value::String(source.to_string());
    }
    Value::Array(source.split_inclusive('\n').map(|l| Value::String(l.to_string())).collect())
}

/// The whitespace a line starts with, for the line holding `at`.
fn indent_at(text: &str, at: usize) -> &str {
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let line = &text[start..];
    &line[..line.find(|c: char| c != ' ' && c != '\t').unwrap_or(line.len())]
}

/// An id no cell has: eight hex digits, as Jupyter writes them.
fn fresh_id(taken: &[String], seed: &str) -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut attempt = 0u32;
    loop {
        let hash = crate::file_versions::content_hash(format!("{seed}\0{nanos}\0{attempt}").as_bytes());
        let id: String = hash[..4].iter().map(|b| format!("{b:02x}")).collect();
        if !taken.contains(&id) {
            return id;
        }
        attempt += 1;
    }
}

/// A notebook with one cell changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edited {
    pub text: String,
    /// "replaced cell 3 (code, id 4f2a9c1e) and cleared its outputs".
    pub summary: String,
}

/// `input`'s change to the notebook `text` (`shown` names it in errors), or why it can't be made.
pub fn edit(text: &str, input: &NotebookEditInput, shown: &str) -> Result<Edited, String> {
    let not_a_notebook = |why: String| format!("{shown} isn't a notebook Marv can edit ({why}).");
    let top: Top = serde_json::from_str(text).map_err(|e| not_a_notebook(format!("{e}")))?;
    let raw_cells: Vec<&RawValue> =
        serde_json::from_str(top.cells.get()).map_err(|e| not_a_notebook(format!("\"cells\" isn't a list: {e}")))?;
    let mut cells = Vec::with_capacity(raw_cells.len());
    for (i, raw) in raw_cells.iter().enumerate() {
        let Entries(entries) =
            serde_json::from_str(raw.get()).map_err(|e| not_a_notebook(format!("cell {} isn't an object: {e}", i + 1)))?;
        let start = offset(text, raw.get());
        cells.push(Cell { start, end: start + raw.get().len(), entries });
    }
    let style = Style::of(text);
    let list_start = offset(text, top.cells.get());
    let list_end = list_start + top.cells.get().len();
    // Every cell sits at the same indentation; with none yet, one level in from the "cells" line.
    let base = match cells.first() {
        Some(first) if style.pretty => indent_at(text, first.start).to_string(),
        None if style.pretty => format!("{}{}", indent_at(text, list_start), style.indent),
        _ => String::new(),
    };
    let n = cells.len();
    let find = |cell: &Value| -> Result<usize, String> {
        let numbered = |k: u64| (1..=n as u64).contains(&k).then(|| k as usize - 1);
        let out_of_range = || match n {
            0 => format!("{shown} has no cells."),
            1 => format!("{shown} has 1 cell, cell 1."),
            _ => format!("{shown} has {n} cells, numbered 1 to {n}."),
        };
        match cell {
            Value::Number(k) => k.as_u64().and_then(numbered).ok_or_else(|| format!("There's no cell {k}: {}", out_of_range())),
            Value::String(s) => {
                let s = s.trim();
                if let Some(i) = cells.iter().position(|c| c.id().as_deref() == Some(s)) {
                    return Ok(i);
                }
                s.parse::<u64>().ok().and_then(numbered).ok_or_else(|| {
                    format!("No cell in {shown} has the id \"{s}\". Use read_file to see each cell's number and id.")
                })
            }
            _ => Err("cell: give the cell's number or its id.".into()),
        }
    };
    // Lists or strings for a new cell's source: as the notebook's cells already write it.
    let string_sources = cells.iter().find_map(|c| c.get("source")).is_some_and(|s| s.get().starts_with('"'));
    let source = input.source.as_deref().unwrap_or("");

    let (new_text, expected, summary) = match input.action() {
        Action::Replace => {
            let i = find(input.cell.as_ref().ok_or("cell: say which cell to replace (its number or id).")?)?;
            let cell = &cells[i];
            let old_kind = cell.kind();
            let kind = input.cell_type.map_or(old_kind.clone(), |t| t.name().to_string());
            let mut entries: Vec<(String, Piece)> = cell.entries.iter().map(|(k, v)| (k.clone(), Piece::Raw(v.get()))).collect();
            let sorted = entries.windows(2).all(|w| w[0].0 <= w[1].0);
            let as_string = cell.get("source").map_or(string_sources, |s| s.get().starts_with('"'));
            set(&mut entries, "source", source_value(source, as_string));
            if kind != old_kind {
                set(&mut entries, "cell_type", Value::String(kind.clone()));
            }
            if kind == "code" {
                set(&mut entries, "outputs", json!([]));
                set(&mut entries, "execution_count", Value::Null);
            } else {
                entries.retain(|(k, _)| k != "outputs" && k != "execution_count");
            }
            if sorted {
                entries.sort_by(|a, b| a.0.cmp(&b.0));
            }
            let mut written = String::new();
            style.object(&entries, &base, 0, &mut written);
            let new_text = format!("{}{written}{}", &text[..cell.start], &text[cell.end..]);
            let turned = if kind == old_kind { String::new() } else { format!(", now {kind}") };
            let cleared = if cell.has_outputs() { " and cleared its outputs" } else { "" };
            (new_text, n, format!("replaced cell {} ({}){turned}{cleared}", i + 1, cell.named(&old_kind)))
        }
        Action::Insert => {
            let kind = input.cell_type.ok_or("cell_type: say code or markdown for the new cell.")?;
            let at = match &input.cell {
                None => 0,
                Some(Value::Number(k)) if k.as_u64() == Some(0) => 0,
                Some(Value::String(s)) if s.trim() == "0" && !cells.iter().any(|c| c.id().as_deref() == Some("0")) => 0,
                Some(cell) => find(cell)? + 1,
            };
            let taken: Vec<String> = cells.iter().filter_map(Cell::id).collect();
            let with_id = top.nbformat.unwrap_or(4) > 4
                || (top.nbformat.unwrap_or(4) == 4 && top.nbformat_minor.unwrap_or(0) >= 5)
                || !taken.is_empty();
            let id = with_id.then(|| fresh_id(&taken, source));
            let code = kind == CellType::Code;
            let mut entries: Vec<(String, Piece)> = vec![("cell_type".into(), Piece::New(json!(kind.name())))];
            if code {
                entries.push(("execution_count".into(), Piece::New(Value::Null)));
            }
            if let Some(id) = &id {
                entries.push(("id".into(), Piece::New(json!(id))));
            }
            entries.push(("metadata".into(), Piece::New(json!({}))));
            if code {
                entries.push(("outputs".into(), Piece::New(json!([]))));
            }
            entries.push(("source".into(), Piece::New(source_value(source, string_sources))));
            let mut written = String::new();
            style.object(&entries, &base, 0, &mut written);
            let new_text = if cells.is_empty() {
                let mut list = String::from("[");
                style.line(&base, 0, &mut list);
                list.push_str(&written);
                style.line(indent_at(text, list_start), 0, &mut list);
                list.push(']');
                format!("{}{list}{}", &text[..list_start], &text[list_end..])
            } else {
                // Between two cells exactly as the file has it; with one cell, a comma and the gap before it.
                let sep = match cells.get(1) {
                    Some(second) => text[cells[0].end..second.start].to_string(),
                    None => format!(",{}", &text[list_start + 1..cells[0].start]),
                };
                if at == 0 {
                    format!("{}{written}{sep}{}", &text[..cells[0].start], &text[cells[0].start..])
                } else {
                    let after = cells[at - 1].end;
                    format!("{}{sep}{written}{}", &text[..after], &text[after..])
                }
            };
            let named = id.map_or(kind.name().to_string(), |id| format!("{}, id {id}", kind.name()));
            let place = if at == 0 { "at the top".to_string() } else { format!("after cell {at}") };
            let shifted = if at < n { "; the cells after it moved down one number" } else { "" };
            (new_text, n + 1, format!("inserted cell {} ({named}) {place}{shifted}", at + 1))
        }
        Action::Delete => {
            let i = find(input.cell.as_ref().ok_or("cell: say which cell to delete (its number or id).")?)?;
            let (from, to) = match (i, n) {
                (_, 1) => (list_start, list_end),
                (0, _) => (cells[0].start, cells[1].start),
                _ => (cells[i - 1].end, cells[i].end),
            };
            let gap = if n == 1 { "[]" } else { "" };
            let new_text = format!("{}{gap}{}", &text[..from], &text[to..]);
            let shifted = if i + 1 < n { "; the cells after it moved up one number" } else { "" };
            (new_text, n - 1, format!("deleted cell {} ({}){shifted}", i + 1, cells[i].named(&cells[i].kind())))
        }
    };
    // Never write a notebook Jupyter can't open: the splice must leave valid JSON with the cells it meant to.
    let check: Value = serde_json::from_str(&new_text)
        .map_err(|_| format!("Marv couldn't make this change without breaking {shown}'s JSON, so nothing was written."))?;
    if check.get("cells").and_then(Value::as_array).map(Vec::len) != Some(expected) {
        return Err(format!("Marv couldn't make this change to {shown} safely, so nothing was written."));
    }
    Ok(Edited { text: new_text, summary })
}

/// The notebook before and after.
#[derive(Debug, Clone)]
pub struct Plan {
    pub absolute: std::path::PathBuf,
    pub shown: String,
    pub before: String,
    pub after: String,
    pub summary: String,
}

fn is_notebook(path: &std::path::Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("ipynb"))
}

/// The notebook before and after, or a ToolError the model can act on. Used for the preview and again when applying.
pub async fn plan(input: &NotebookEditInput, ctx: &ToolContext) -> Result<Plan, ToolError> {
    let absolute = resolve_in_project(ctx, &input.path)?;
    if ctx.confined {
        refuse_git_in(ctx, &absolute)?;
    }
    let shown = project_path(&ctx.root, &absolute);
    if is_directory(&absolute) {
        return Err(ToolError(format!("\"{shown}\" is a directory.")));
    }
    if !is_notebook(&absolute) {
        return Err(ToolError(format!("{shown} isn't a Jupyter notebook (.ipynb). Use edit_file to change other files.")));
    }
    if !absolute.exists() {
        return Err(ToolError(format!(
            "File not found: {shown}. notebook_edit changes an existing notebook; create a new one with write_file."
        )));
    }
    require_regular_file(&absolute, &shown)?;
    let size = std::fs::metadata(&absolute).map(|m| m.len()).unwrap_or(0);
    if size > crate::documents::MAX_DOCUMENT_BYTES {
        return Err(ToolError(format!("{shown} is too large to edit ({} MB).", size / (1024 * 1024))));
    }
    let before = tokio::fs::read_to_string(&absolute).await.map_err(|e| ToolError(format!("Couldn't read {shown}: {e}")))?;
    // The cell named came from the version the session last read or wrote.
    ctx.file_versions.check(&absolute, &shown, before.as_bytes())?;
    let edited = edit(&before, input, &shown).map_err(ToolError)?;
    Ok(Plan { absolute, shown, before, after: edited.text, summary: edited.summary })
}

pub struct NotebookEdit;

#[async_trait]
impl Tool for NotebookEdit {
    type Input = NotebookEditInput;

    fn name(&self) -> &str {
        NOTEBOOK_EDIT
    }
    fn description(&self) -> &str {
        "Change one cell of a Jupyter notebook (.ipynb): replace its source, insert a new cell after it, or delete it. Name the cell by the number or id read_file shows (\"--- cell 3 (code, id 4f2a9c1e) ---\"); numbers shift after an insert or delete, ids don't. Replacing a code cell clears its outputs. Read the notebook with read_file first. It doesn't run cells. The user may be asked to approve each change."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "The notebook (.ipynb), relative to the project root."},
                "cell": {"type": ["integer", "string"], "description": "The cell: its number as read_file shows it (1 is the first) or its id. For insert, the cell the new one goes after (0 or left out: at the top)."},
                "action": {"type": "string", "enum": ["replace", "insert", "delete"], "description": "replace the cell's source (the default), insert a new cell, or delete the cell."},
                "source": {"type": "string", "description": "The cell's whole new source (replace and insert); ignored for delete."},
                "cell_type": {"type": "string", "enum": ["code", "markdown"], "description": "code or markdown: needed for insert; on replace, changes the cell's type."}
            },
            "required": ["path", "source"],
            "additionalProperties": false
        })
    }
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Write
    }
    fn check(&self, input: &NotebookEditInput) -> Result<(), String> {
        let action = input.action();
        if action != Action::Insert && input.cell.is_none() {
            return Err("cell: say which cell (its number or id from read_file)".into());
        }
        if action != Action::Delete && input.source.is_none() {
            return Err("source: needed to replace or insert a cell".into());
        }
        if action == Action::Insert && input.cell_type.is_none() {
            return Err("cell_type: say code or markdown for the new cell".into());
        }
        match &input.cell {
            None | Some(Value::String(_)) => Ok(()),
            Some(Value::Number(k)) if k.as_u64().is_some() => Ok(()),
            Some(_) => Err("cell: a cell number (1 is the first) or a cell id".into()),
        }
    }
    /// The project's files (a notebook's outputs included) and its formatter's output.
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Project
    }
    fn label(&self, input: &NotebookEditInput) -> String {
        input.path.clone()
    }
    fn scope(&self, _input: &NotebookEditInput) -> Option<Scope> {
        Some(Scope { key: "files".into(), description: "file changes".into() })
    }
    fn scope_in(&self, input: &NotebookEditInput, ctx: &ToolContext) -> Option<Scope> {
        Some(files_scope(&[input.path.as_str()], ctx))
    }
    fn auto_safe(&self, input: &NotebookEditInput, ctx: &ToolContext) -> bool {
        !touches_git(ctx, &input.path)
    }
    fn protected_target(&self, input: &NotebookEditInput, ctx: &ToolContext) -> Option<marv_sandbox::ProtectedRule> {
        protected_target(&input.path, ctx)
    }
    fn repair(&self, raw: &Value, ctx: &ToolContext) -> Option<Repaired> {
        repair_path_field(raw, &ctx.root)
    }

    async fn preview(&self, input: &NotebookEditInput, ctx: &ToolContext) -> Result<Preview, ToolError> {
        start_before_change(ctx);
        let plan = with_file_lock(ctx, &input.path, || plan(input, ctx)).await?;
        Ok(Preview {
            title: format!("Edit {}: {}", plan.shown, plan.summary),
            diff: Some(diff_text(&plan.before, &plan.after, 3).lines),
            ..Default::default()
        })
    }

    async fn run(&self, input: &NotebookEditInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if await_before_change(ctx).await {
            return Ok(ToolOutput::ok(INTERRUPTED_BEFORE_WRITE, "interrupted"));
        }
        // Planned again under the lock, as edit_file does: the notebook may have changed while the user decided.
        let (planned, formatted) = with_file_lock(ctx, &input.path, || async {
            let planned = plan(input, ctx).await?;
            if let Err(e) = tokio::fs::write(&planned.absolute, &planned.after).await {
                ctx.file_versions.unsure(&planned.absolute, planned.after.as_bytes());
                return Err(ToolError(format!("Couldn't write {}: {e}", planned.shown)));
            }
            let formatted = crate::formatter::after_write(ctx, &planned.shown, &planned.absolute, &planned.after).await;
            ctx.file_versions.wrote(&planned.absolute, &planned.after, &formatted);
            Ok::<_, ToolError>((planned, formatted))
        })
        .await?;
        let diff = diff_text(&planned.before, &formatted.content, 3);
        let notes = crate::formatter::notes(&formatted, &planned.after);
        let summary = change_summary(&diff);
        let mut result = ToolOutput::ok(format!("Edited {}: {}.{notes}", planned.shown, planned.summary), summary);
        result.diff = Some(shown_diff(&diff.lines));
        result.changed = vec![planned.shown.clone()];
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    /// A notebook as Jupyter writes it: indent 1, sorted keys, nbformat 4.5 ids, a trailing newline, non-ASCII text,
    /// an image output and cell metadata.
    const JUPYTER: &str = r##"{
 "cells": [
  {
   "cell_type": "markdown",
   "id": "a1b2c3d4",
   "metadata": {},
   "source": [
    "# Café sales\n",
    "Monthly totals."
   ]
  },
  {
   "cell_type": "code",
   "execution_count": 3,
   "id": "e5f6a7b8",
   "metadata": {
    "scrolled": true
   },
   "outputs": [
    {
     "data": {
      "image/png": "iVBORw0KGgo=",
      "text/plain": [
       "<Figure size 640x480>"
      ]
     },
     "metadata": {},
     "output_type": "display_data"
    }
   ],
   "source": [
    "import pandas as pd\n",
    "df = pd.read_csv('sales.csv')\n",
    "df.plot()"
   ]
  },
  {
   "cell_type": "code",
   "execution_count": null,
   "id": "c9d0e1f2",
   "metadata": {},
   "outputs": [],
   "source": []
  }
 ],
 "metadata": {
  "kernelspec": {
   "display_name": "Python 3",
   "language": "python",
   "name": "python3"
  }
 },
 "nbformat": 4,
 "nbformat_minor": 5
}
"##;

    fn input(action: Action, cell: Option<Value>, source: Option<&str>, cell_type: Option<CellType>) -> NotebookEditInput {
        NotebookEditInput { path: "nb.ipynb".into(), cell, action: Some(action), source: source.map(Into::into), cell_type }
    }

    fn run_edit(text: &str, input: &NotebookEditInput) -> Edited {
        edit(text, input, "nb.ipynb").unwrap_or_else(|e| panic!("{e}"))
    }

    /// Everything outside the changed cell, byte for byte.
    fn untouched_around(before: &str, after: &str, cell_before: &str, cell_after: &str) {
        assert_eq!(after.replacen(cell_after, "@", 1), before.replacen(cell_before, "@", 1));
    }

    #[test]
    fn replacing_a_code_cell_keeps_its_keys_and_metadata_and_clears_its_outputs() {
        let out = run_edit(JUPYTER, &input(Action::Replace, Some(json!(2)), Some("df.describe()\n"), None));
        assert_eq!(out.summary, "replaced cell 2 (code, id e5f6a7b8) and cleared its outputs");
        let cell_after = "{\n   \"cell_type\": \"code\",\n   \"execution_count\": null,\n   \"id\": \"e5f6a7b8\",\n   \"metadata\": {\n    \"scrolled\": true\n   },\n   \"outputs\": [],\n   \"source\": [\n    \"df.describe()\\n\"\n   ]\n  }";
        let start = JUPYTER.find("{\n   \"cell_type\": \"code\",\n   \"execution_count\": 3").unwrap();
        let end = JUPYTER.find("  {\n   \"cell_type\": \"code\",\n   \"execution_count\": null").unwrap() - 2;
        untouched_around(JUPYTER, &out.text, &JUPYTER[start..end], cell_after);
        // By id too, the same change.
        assert_eq!(run_edit(JUPYTER, &input(Action::Replace, Some(json!("e5f6a7b8")), Some("df.describe()\n"), None)), out);
    }

    #[test]
    fn replacing_can_turn_a_cell_into_markdown_and_back() {
        let md = run_edit(JUPYTER, &input(Action::Replace, Some(json!(3)), Some("Notes"), Some(CellType::Markdown)));
        assert_eq!(md.summary, "replaced cell 3 (code, id c9d0e1f2), now markdown");
        assert!(md.text.contains(
            "  {\n   \"cell_type\": \"markdown\",\n   \"id\": \"c9d0e1f2\",\n   \"metadata\": {},\n   \"source\": [\n    \"Notes\"\n   ]\n  }\n ],"
        ), "{}", md.text);
        let code = run_edit(&md.text, &input(Action::Replace, Some(json!(1)), Some("1 + 1"), Some(CellType::Code)));
        assert!(code.text.starts_with(
            "{\n \"cells\": [\n  {\n   \"cell_type\": \"code\",\n   \"execution_count\": null,\n   \"id\": \"a1b2c3d4\",\n   \"metadata\": {},\n   \"outputs\": [],\n   \"source\": [\n    \"1 + 1\"\n   ]\n  },"
        ), "{}", code.text);
    }

    #[test]
    fn inserting_takes_the_files_style_and_a_fresh_id() {
        let top = run_edit(JUPYTER, &input(Action::Insert, None, Some("# Intro\nHello"), Some(CellType::Markdown)));
        let v: Value = serde_json::from_str(&top.text).unwrap();
        let id = v["cells"][0]["id"].as_str().unwrap().to_string();
        assert!(id.len() == 8 && id.chars().all(|c| c.is_ascii_hexdigit()), "{id}");
        assert_eq!(
            top.summary,
            format!("inserted cell 1 (markdown, id {id}) at the top; the cells after it moved down one number")
        );
        let cell = format!(
            "{{\n   \"cell_type\": \"markdown\",\n   \"id\": \"{id}\",\n   \"metadata\": {{}},\n   \"source\": [\n    \"# Intro\\n\",\n    \"Hello\"\n   ]\n  }},\n  "
        );
        assert_eq!(top.text.replacen(&cell, "", 1), JUPYTER);
        // After the last cell, by id.
        let last = run_edit(JUPYTER, &input(Action::Insert, Some(json!("c9d0e1f2")), Some("x = 1"), Some(CellType::Code)));
        let v: Value = serde_json::from_str(&last.text).unwrap();
        assert_eq!(v["cells"].as_array().unwrap().len(), 4);
        assert_eq!(v["cells"][3]["source"], json!(["x = 1"]));
        assert_eq!(v["cells"][3]["outputs"], json!([]));
        assert!(last.summary.starts_with("inserted cell 4 (code, id ") && last.summary.ends_with(") after cell 3"));
        assert!(last.text.contains("    \"x = 1\"\n   ]\n  }\n ],\n \"metadata\": {\n  \"kernelspec\": {"), "{}", last.text);
    }

    #[test]
    fn deleting_removes_the_cell_and_its_separator() {
        let first = run_edit(JUPYTER, &input(Action::Delete, Some(json!(1)), None, None));
        assert_eq!(first.summary, "deleted cell 1 (markdown, id a1b2c3d4); the cells after it moved up one number");
        assert!(first.text.starts_with("{\n \"cells\": [\n  {\n   \"cell_type\": \"code\",\n   \"execution_count\": 3,"));
        let last = run_edit(JUPYTER, &input(Action::Delete, Some(json!("c9d0e1f2")), None, None));
        assert!(last.text.contains("   ]\n  }\n ],\n \"metadata\""), "{}", last.text);
        // Down to none, then a cell into the empty list, indented as Jupyter would.
        let mut text = JUPYTER.to_string();
        for _ in 0..3 {
            text = run_edit(&text, &input(Action::Delete, Some(json!(1)), None, None)).text;
        }
        assert!(text.starts_with("{\n \"cells\": [],\n \"metadata\""), "{text}");
        let one = run_edit(&text, &input(Action::Insert, None, Some("print(1)"), Some(CellType::Code)));
        assert!(
            one.text
                .starts_with("{\n \"cells\": [\n  {\n   \"cell_type\": \"code\",\n   \"execution_count\": null,\n   \"id\": \""),
            "{}",
            one.text
        );
        assert!(one.text.contains("   \"source\": [\n    \"print(1)\"\n   ]\n  }\n ],\n \"metadata\""), "{}", one.text);
    }

    #[test]
    fn another_style_is_kept_too() {
        // Two-space indent, CRLF, string sources, unsorted keys, an old nbformat with no ids.
        let nb = "{\r\n  \"nbformat\": 4,\r\n  \"nbformat_minor\": 2,\r\n  \"metadata\": {},\r\n  \"cells\": [\r\n    {\r\n      \"source\": \"a = 1\",\r\n      \"cell_type\": \"code\",\r\n      \"metadata\": {},\r\n      \"outputs\": [],\r\n      \"execution_count\": 1\r\n    }\r\n  ]\r\n}";
        let out = run_edit(nb, &input(Action::Replace, Some(json!(1)), Some("a = 2"), None));
        assert_eq!(out.text, nb.replace("\"a = 1\"", "\"a = 2\"").replace("\"execution_count\": 1", "\"execution_count\": null"));
        let added = run_edit(nb, &input(Action::Insert, Some(json!(1)), Some("b"), Some(CellType::Markdown)));
        assert!(added.text.contains("\r\n    },\r\n    {\r\n      \"cell_type\": \"markdown\",\r\n      \"metadata\": {},\r\n      \"source\": \"b\"\r\n    }\r\n  ]\r\n}"), "{:?}", added.text);
        // One line, as some tools write it.
        let compact = r#"{"cells":[{"cell_type":"code","metadata":{},"outputs":[],"source":"1"}],"metadata":{},"nbformat":4,"nbformat_minor":4}"#;
        let added = run_edit(compact, &input(Action::Insert, Some(json!(1)), Some("2"), Some(CellType::Code)));
        assert!(added.text.starts_with(r#"{"cells":[{"cell_type":"code","metadata":{},"outputs":[],"source":"1"},{"cell_type":"code","execution_count":null,"metadata":{},"outputs":[],"source":"2"}],"#), "{}", added.text);
    }

    #[test]
    fn a_cell_that_isnt_there_or_a_broken_file_is_a_readable_error() {
        let err = |i: NotebookEditInput, text: &str| edit(text, &i, "nb.ipynb").unwrap_err();
        assert_eq!(
            err(input(Action::Delete, Some(json!(9)), None, None), JUPYTER),
            "There's no cell 9: nb.ipynb has 3 cells, numbered 1 to 3."
        );
        assert!(err(input(Action::Delete, Some(json!("zzz")), None, None), JUPYTER).contains("has the id \"zzz\""));
        assert!(err(input(Action::Delete, Some(json!(1)), None, None), "{not json").starts_with("nb.ipynb isn't a notebook"));
        assert!(err(input(Action::Delete, Some(json!(1)), None, None), r#"{"worksheets": []}"#).contains("isn't a notebook"));
        assert_eq!(
            err(input(Action::Delete, Some(json!(1)), None, None), r#"{"cells": []}"#),
            "There's no cell 1: nb.ipynb has no cells."
        );
        // A number written as a string names the cell by number when no id is that string.
        assert_eq!(
            run_edit(JUPYTER, &input(Action::Delete, Some(json!("2")), None, None)).summary,
            "deleted cell 2 (code, id e5f6a7b8); the cells after it moved up one number"
        );
    }

    #[test]
    fn check_says_what_each_action_needs() {
        let t = NotebookEdit;
        assert!(t.check(&input(Action::Replace, None, Some("x"), None)).unwrap_err().starts_with("cell:"));
        assert!(t.check(&input(Action::Replace, Some(json!(1)), None, None)).unwrap_err().starts_with("source:"));
        assert!(t.check(&input(Action::Insert, None, Some("x"), None)).unwrap_err().starts_with("cell_type:"));
        assert!(t.check(&input(Action::Delete, Some(json!(1.5)), None, None)).unwrap_err().starts_with("cell:"));
        assert!(t.check(&input(Action::Delete, Some(json!(1)), None, None)).is_ok());
    }

    #[tokio::test]
    async fn the_tool_writes_only_over_what_the_session_read_and_says_what_it_did() {
        let root = TempDir::new("nb-edit");
        root.write("nb.ipynb", JUPYTER);
        root.write("notes.txt", "x");
        let ctx = ToolContext::new(root.path());
        let replace = input(Action::Replace, Some(json!(2)), Some("df.head()"), None);
        assert!(plan(&replace, &ctx).await.unwrap_err().0.contains("you haven't read it"));
        ctx.file_versions.saw(&root.path().join("nb.ipynb"), JUPYTER.as_bytes());
        let out = NotebookEdit.run(&replace, &ctx).await.unwrap();
        assert_eq!(out.output, "Edited nb.ipynb: replaced cell 2 (code, id e5f6a7b8) and cleared its outputs.");
        assert_eq!(out.changed, ["nb.ipynb"]);
        let written = std::fs::read_to_string(root.path().join("nb.ipynb")).unwrap();
        assert!(written.contains("\"df.head()\"") && written.ends_with("\"nbformat_minor\": 5\n}\n"));
        // Its own write is the session's version: the next edit goes through.
        let delete = input(Action::Delete, Some(json!("a1b2c3d4")), None, None);
        assert!(NotebookEdit.run(&delete, &ctx).await.is_ok());
        let other = NotebookEditInput { path: "notes.txt".into(), ..input(Action::Delete, Some(json!(1)), None, None) };
        assert!(plan(&other, &ctx).await.unwrap_err().0.contains("isn't a Jupyter notebook"));
        let missing = NotebookEditInput { path: "new.ipynb".into(), ..input(Action::Delete, Some(json!(1)), None, None) };
        assert!(plan(&missing, &ctx).await.unwrap_err().0.contains("create a new one with write_file"));
    }
}
