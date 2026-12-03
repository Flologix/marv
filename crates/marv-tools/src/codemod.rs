//! `codemod` (marv-rs #326): structural search and rewrite over the project's code with ast-grep's library
//! (`ast-grep-core`, `ast-grep-config`, tree-sitter grammars). No Marv (TypeScript) file: new.
//!
//! - **Actions.** `search {pattern, lang, paths?}` lists the matches, read-only (no ask, no checkpoint, offered in plan
//!   mode). `rewrite {pattern, replacement, lang, paths?}` changes every match in every file as **one** call: one
//!   preview grouped by file (`Preview::files`, /undo's list), one approval, the turn's one checkpoint. `rule {yaml}`
//!   takes ast-grep rule YAML (one or more documents, with `language`, `rule`, `constraints`, `utils`, `transform`,
//!   `files`/`ignores`): a rule with `fix` rewrites like `rewrite`, one without searches like `search`.
//! - **Languages** are the grammars built in ([`LANGUAGES`]), not ast-grep's whole list: each grammar is a large C
//!   table in the binary. A folder is searched for the files whose extension is the language's (`.ts` is TypeScript,
//!   `.tsx` TSX: two grammars, as in ast-grep); a file named in `paths` is parsed as `lang` whatever its extension.
//! - **Which files**: `files_under` (git's list, or the `ignore` walker outside git: `.gitignore` holds, `.git` never
//!   listed), each through `resolve_in_project` like `grep` (no symlink out of the project); files over
//!   [`MAX_FILE_BYTES`], binary or not UTF-8 are skipped.
//! - **Writes follow `edit_file`'s rules**: every file resolves inside the project (or an added folder),
//!   `refuse_git_in` when confined, the home folder's "always" per visible folder (`edit_file::files_scope` over
//!   `paths`), and yolo only when no path leads into `.git`. One difference, stricter: a **protected path**
//!   (`edit_file::protected_target`: `.git/`, the hooks folder, `.env*`, agent instructions…) is never rewritten here,
//!   approved or not. It's left out of the change and named in the preview and the result, so the model changes it
//!   with `edit_file`, which asks with the protected warning (docs/SECURITY.md). Which files a pattern changes is only
//!   known after scanning, after the registry's protected check: skipping them is the rule that can't be raced.
//! - **No stale check** (`file_versions`): the rewrite is computed from each file as it is on disk, never from what the
//!   model last read, so there's nothing stale to refuse. Each written file becomes the session's version
//!   (`FileVersions::wrote`), so a later `edit_file` on it works without a read.
//! - Planned in the preview (a call with no matches fails there, before anyone is asked) and again in `run`, under
//!   every changed file's lock (`with_file_locks`), where each file is written and formatted (#67) like
//!   `apply_patch`'s. A file that only starts matching while the user decides isn't in the locks: it's left alone,
//!   with a note. Stops at the first write error; /undo restores the turn.
//! - A rewrite that leaves more tree-sitter errors in a file than it had is named in the preview and the result: a
//!   replacement that doesn't parse in context.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ast_grep_config::{GlobalRules, RuleCollection, RuleConfig, from_yaml_string};
use ast_grep_core::source::Edit;
use ast_grep_core::tree_sitter::LanguageExt;
use ast_grep_core::{Language, Pattern};
use ast_grep_language::SupportLang;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::diff::{change_summary, diff_text, shown_diff};
use crate::edit_file::{INTERRUPTED_BEFORE_WRITE, await_before_change, files_scope, protected_target, start_before_change};
use crate::file_lock::with_file_locks;
use crate::files::{
    files_under, git_env_for, is_directory, is_regular_file, looks_binary, project_path, refuse_git_in, require_regular_file,
    resolve_in_project, root_of, shown_under, touches_git,
};
use crate::grep::{MAX_LINE_CHARS, plural};
use crate::types::{DiffLine, Preview, PreviewFile, Scope, Tool, ToolContext, ToolError, ToolOutput};

/// Files over this are skipped (`grep`'s cap).
pub const MAX_FILE_BYTES: u64 = crate::grep::MAX_FILE_BYTES;
/// Matches a search shows (then "N more").
pub const MAX_MATCHES: usize = 100;
/// Lines of one multi-line match shown.
const MAX_MATCH_LINES: usize = 6;
/// A rewrite over more files is refused: narrow `paths`. One approval should be one reviewable change.
pub const MAX_REWRITE_FILES: usize = 1000;
/// Files the result lists by name (all are in the diff and `changed`).
const MAX_LISTED_FILES: usize = 50;
/// A pattern, replacement or rule over this is refused before it's parsed.
pub const MAX_QUERY_BYTES: usize = 64 * 1024;

/// The built-in grammars, as `lang` names them (aliases in brackets go to the same grammar). Must match the
/// `ast-grep-language` features in Cargo.toml (a test checks each name parses).
pub const LANGUAGES: &str = "rust (rs), python (py), javascript (js, jsx), typescript (ts), tsx, go (golang), java, c";

pub const DESCRIPTION: &str = "Structural code search and rewrite (ast-grep): match code by its syntax tree, not text, across the project. Use it for a change at many call sites (rename an API, swap arguments, change a call shape) instead of editing file by file.

- search {pattern, lang, paths?}: list matches. Read-only.
- rewrite {pattern, replacement, lang, paths?}: replace every match in every file, shown as one diff the user may approve once.
- rule {yaml}: an ast-grep rule (language, rule, constraints, transform, files...). With fix it rewrites like rewrite; without, it searches.

A pattern is code in the language with metavariables: $A matches one node (an expression, a name, an argument), $$$ARGS any number of nodes (arguments, statements), $_ one node without capturing it. The replacement uses the same names: pattern foo($A, $B) with replacement foo($B, $A) swaps the arguments of every two-argument call of foo. The pattern must parse as code on its own. Whitespace and comments don't matter in matching.

Languages: rust (rs), python (py), javascript (js, jsx), typescript (ts), tsx, go (golang), java, c. A folder is searched for the language's files (typescript: .ts; tsx: .tsx); paths default to the whole project.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodemodAction {
    Search,
    Rewrite,
    Rule,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodemodInput {
    pub action: CodemodAction,
    pub pattern: Option<String>,
    pub replacement: Option<String>,
    pub lang: Option<String>,
    pub paths: Option<Vec<String>>,
    pub yaml: Option<String>,
}

impl CodemodInput {
    /// The folders and files to look in, as given (the whole project by default).
    fn paths(&self) -> Vec<&str> {
        match &self.paths {
            Some(paths) if !paths.is_empty() => paths.iter().map(String::as_str).collect(),
            _ => vec!["."],
        }
    }

    /// Whether this call changes files: `rewrite`, or a `rule` with a `fix`. A rule that doesn't parse counts as one,
    /// so it's gated and its preview says what's wrong, before anyone is asked.
    pub fn rewrites(&self) -> bool {
        match self.action {
            CodemodAction::Search => false,
            CodemodAction::Rewrite => true,
            CodemodAction::Rule => match &self.yaml {
                Some(yaml) => parse_rules(yaml).map_or(true, |rules| rules.iter().any(|r| !r.fixer.is_empty())),
                None => true,
            },
        }
    }
}

/// `lang` as a built-in grammar, or the error naming the ones there are.
pub fn parse_lang(lang: &str) -> Result<SupportLang, ToolError> {
    let lang = lang.trim().to_ascii_lowercase();
    let lang = match lang.as_str() {
        "jsx" => "javascript",
        "golang" => "go",
        other => other,
    };
    lang.parse::<SupportLang>()
        .map_err(|_| ToolError(format!("lang: \"{lang}\" isn't a built-in language. Built in: {LANGUAGES}.")))
}

/// Rule YAML as ast-grep reads it (one document per rule), each rule checked (its pattern parses, its fix's
/// metavariables are the rule's).
fn parse_rules(yaml: &str) -> Result<Vec<RuleConfig<SupportLang>>, ToolError> {
    if yaml.len() > MAX_QUERY_BYTES {
        return Err(ToolError(format!("yaml: the rule is {} bytes; the limit is {MAX_QUERY_BYTES}.", yaml.len())));
    }
    let rules = from_yaml_string::<SupportLang>(yaml, &GlobalRules::default())
        .map_err(|e| ToolError(format!("The rule isn't valid: {}", error_chain(&e))))?;
    if rules.is_empty() {
        return Err(ToolError("yaml: no rule in it. A rule needs language and rule (e.g. rule: {pattern: ...}).".into()));
    }
    Ok(rules)
}

/// An error and its causes on one line: ast-grep's top-level messages ("Fail to parse yaml as Rule.") name the
/// layer, the cause says what's wrong.
fn error_chain(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        text.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    text
}

/// What a call looks for (and what it puts in its place).
enum Query {
    Pattern { lang: SupportLang, pattern: Pattern, replacement: Option<String> },
    Rules(RuleCollection<SupportLang>),
}

impl Query {
    fn from_input(input: &CodemodInput) -> Result<Self, ToolError> {
        if input.action == CodemodAction::Rule {
            let yaml = input.yaml.as_deref().unwrap_or_default();
            let rules = parse_rules(yaml)?;
            let rules = RuleCollection::try_new(rules)
                .map_err(|e| ToolError(format!("The rule's files or ignores glob isn't valid: {e}")))?;
            return Ok(Self::Rules(rules));
        }
        let lang = parse_lang(input.lang.as_deref().unwrap_or_default())?;
        let source = input.pattern.as_deref().unwrap_or_default();
        let pattern = Pattern::try_new(source, lang)
            .map_err(|e| ToolError(format!("The pattern isn't valid {lang} code: {e} Write it as code that parses on its own, with $A for a node and $$$A for several.")))?;
        let replacement = if input.action == CodemodAction::Rewrite { input.replacement.clone() } else { None };
        Ok(Self::Pattern { lang, pattern, replacement })
    }

    /// Whether a file found in a folder is one to look at: the language's extension, or a rule for it.
    fn wants(&self, path: &str) -> bool {
        match self {
            Self::Pattern { lang, .. } => SupportLang::from_path(path) == Some(*lang),
            Self::Rules(rules) => !rules.for_path(path).is_empty(),
        }
    }
}

/// A match, for the search's output: its lines (1-based) and, for a rule, the rule's id.
struct Hit {
    start: usize,
    end: usize,
    rule: Option<String>,
}

fn pattern_hits(lang: SupportLang, pattern: &Pattern, text: &str) -> Vec<Hit> {
    let root = lang.ast_grep(text);
    root.root()
        .find_all(pattern)
        .map(|m| Hit { start: m.start_pos().line() + 1, end: m.end_pos().line() + 1, rule: None })
        .collect()
}

fn rule_hits(rules: &RuleCollection<SupportLang>, path: &str, text: &str) -> Vec<Hit> {
    let mut hits = Vec::new();
    for rule in rules.for_path(path) {
        let root = rule.language.ast_grep(text);
        let id = if rule.id.is_empty() { None } else { Some(rule.id.clone()) };
        hits.extend(root.root().find_all(&rule.matcher).map(|m| Hit {
            start: m.start_pos().line() + 1,
            end: m.end_pos().line() + 1,
            rule: id.clone(),
        }));
    }
    hits.sort_by_key(|h| (h.start, h.end));
    hits
}

/// `text` with the edits applied (in order, non-overlapping: ast-grep's `replace_all` doesn't re-enter a match).
fn apply_edits(text: &str, edits: &[Edit<String>]) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    for edit in edits {
        // tree-sitter may count a final line break the text doesn't have.
        let start = edit.position.min(bytes.len());
        if start < at {
            continue;
        }
        out.extend_from_slice(&bytes[at..start]);
        out.extend_from_slice(&edit.inserted_text);
        at = (start + edit.deleted_length).min(bytes.len());
    }
    out.extend_from_slice(&bytes[at..]);
    String::from_utf8(out).ok()
}

/// The file's text after the rewrite and how many matches changed; None when nothing matched.
fn rewritten(query: &Query, path: &str, lang: SupportLang, text: &str) -> Option<(String, usize)> {
    match query {
        Query::Pattern { pattern, replacement: Some(replacement), .. } => {
            let root = lang.ast_grep(text);
            let edits = root.root().replace_all(pattern, replacement.as_str());
            if edits.is_empty() {
                return None;
            }
            Some((apply_edits(text, &edits)?, edits.len()))
        }
        Query::Pattern { replacement: None, .. } => None,
        Query::Rules(rules) => {
            // Each rule over the text the previous one left, so two rules' fixes never fight over stale offsets.
            let mut current = text.to_string();
            let mut count = 0;
            for rule in rules.for_path(path) {
                let Some(fixer) = rule.fixer.first() else { continue };
                let root = rule.language.ast_grep(&current);
                let edits = root.root().replace_all(&rule.matcher, fixer);
                if edits.is_empty() {
                    continue;
                }
                count += edits.len();
                current = apply_edits(&current, &edits)?;
            }
            (count > 0).then_some((current, count))
        }
    }
}

/// tree-sitter's error and missing nodes in `text`, and the first one's line (1-based).
fn syntax_errors(lang: SupportLang, text: &str) -> (usize, Option<usize>) {
    let root = lang.ast_grep(text);
    let mut first = None;
    let count = root
        .root()
        .dfs()
        .filter(|n| n.is_error() || n.is_missing())
        .inspect(|n| {
            first.get_or_insert(n.start_pos().line() + 1);
        })
        .count();
    (count, first)
}

/// One file to scan: as shown, resolved, and the language to parse it as.
struct Candidate {
    shown: String,
    absolute: PathBuf,
    lang: SupportLang,
}

/// The files a call looks at, in the order found, each once.
async fn candidates(input: &CodemodInput, query: &Query, ctx: &ToolContext) -> Result<Vec<Candidate>, ToolError> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let lang_of = |file: &str| match query {
        Query::Pattern { lang, .. } => Some(*lang),
        Query::Rules(_) => SupportLang::from_path(file),
    };
    for path in input.paths() {
        let target = resolve_in_project(ctx, path)?;
        let root = root_of(ctx, &target).to_path_buf();
        let base = project_path(&root, &target);
        if is_directory(&target) {
            for file in files_under(&root, &base, &git_env_for(ctx, &root)).await? {
                if !query.wants(&file) {
                    continue;
                }
                let shown = shown_under(ctx, &root, file);
                // A symlink in the project can point outside it: refused, as grep refuses it.
                let Ok(absolute) = resolve_in_project(ctx, &shown) else { continue };
                if !is_regular_file(&absolute) || !seen.insert(absolute.clone()) {
                    continue;
                }
                let Some(lang) = lang_of(&shown) else { continue };
                out.push(Candidate { shown, absolute, lang });
            }
        } else {
            let shown = shown_under(ctx, &root, base);
            require_regular_file(&target, &shown)?;
            // Named on purpose: parsed as `lang` whatever its extension (a rule still needs one it knows).
            let Some(lang) = lang_of(&shown) else {
                return Err(ToolError(format!("{shown}: no rule here is for this file's language.")));
            };
            if seen.insert(target.clone()) {
                out.push(Candidate { shown, absolute: target, lang });
            }
        }
    }
    Ok(out)
}

/// A file's text when it's one to parse: not over the cap, not binary, UTF-8.
fn read_source(path: &Path) -> Option<String> {
    if std::fs::metadata(path).map_or(true, |m| m.len() > MAX_FILE_BYTES) {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if looks_binary(&bytes) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// The query and its candidates, scanned off the async threads (parsing is CPU work); Esc stops between files.
async fn scan<T: Send + 'static>(
    query: Arc<Query>,
    files: Vec<Candidate>,
    ctx: &ToolContext,
    each: fn(&Query, &Candidate, String) -> Option<T>,
) -> Result<Vec<T>, ToolError> {
    let cancel = ctx.cancel.clone();
    tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        for file in &files {
            if cancel.is_cancelled() {
                break;
            }
            if let Some(text) = read_source(&file.absolute)
                && let Some(found) = each(&query, file, text)
            {
                out.push(found);
            }
        }
        out
    })
    .await
    .map_err(|e| ToolError(format!("The scan failed: {e}")))
}

/// A search's findings in one file.
struct FileHits {
    shown: String,
    text: String,
    hits: Vec<Hit>,
}

async fn search(input: &CodemodInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
    let query = Arc::new(Query::from_input(input)?);
    let files = candidates(input, &query, ctx).await?;
    let scanned = files.len();
    let found = scan(query, files, ctx, |query, file, text| {
        let hits = match query {
            Query::Pattern { pattern, .. } => pattern_hits(file.lang, pattern, &text),
            Query::Rules(rules) => rule_hits(rules, &file.shown, &text),
        };
        (!hits.is_empty()).then(|| FileHits { shown: file.shown.clone(), text, hits })
    })
    .await?;
    let total: usize = found.iter().map(|f| f.hits.len()).sum();
    if total == 0 {
        return Ok(ToolOutput::ok(format!("No matches in {}.", plural(scanned, "file")), "0 matches"));
    }
    let mut blocks = Vec::new();
    for file in &found {
        let lines: Vec<&str> = file.text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
        for hit in &file.hits {
            if blocks.len() == MAX_MATCHES {
                break;
            }
            blocks.push(hit_block(&file.shown, &lines, hit));
        }
    }
    let more = if total > MAX_MATCHES {
        format!("\n\n({} more matches not shown; narrow the pattern or paths.)", total - MAX_MATCHES)
    } else {
        String::new()
    };
    Ok(ToolOutput::ok(
        format!("{}{more}", blocks.join("\n")),
        format!("{} in {}", plural(total, "match"), plural(found.len(), "file")),
    ))
}

/// A match as `path:line: text`, one row per line it spans (at most [`MAX_MATCH_LINES`]), a rule's id first.
fn hit_block(shown: &str, lines: &[&str], hit: &Hit) -> String {
    let last = hit.end.min(hit.start + MAX_MATCH_LINES - 1);
    let mut rows: Vec<String> =
        (hit.start..=last).map(|n| format!("{shown}:{n}: {}", cut_line(lines.get(n - 1).copied().unwrap_or("")))).collect();
    if hit.end > last {
        rows.push(format!("{shown}:{}: … ({} more lines of this match)", last + 1, hit.end - last));
    }
    if let Some(rule) = &hit.rule {
        rows[0] = format!("[{rule}] {}", rows[0]);
    }
    rows.join("\n")
}

fn cut_line(line: &str) -> String {
    if line.chars().count() > MAX_LINE_CHARS {
        format!("{}…", line.chars().take(MAX_LINE_CHARS).collect::<String>())
    } else {
        line.to_string()
    }
}

/// One file of a rewrite.
#[derive(Debug, Clone)]
pub struct FileRewrite {
    pub shown: String,
    pub absolute: PathBuf,
    pub before: String,
    pub after: String,
    pub count: usize,
    /// The rewrite left more syntax errors than the file had: the first new one's line.
    pub broke_at: Option<usize>,
}

/// A rewrite, planned: every changed file's new text; nothing written.
#[derive(Debug, Clone)]
pub struct RewritePlan {
    pub files: Vec<FileRewrite>,
    /// Files with matches left out: protected paths, never rewritten here.
    pub skipped: Vec<String>,
}

impl RewritePlan {
    fn matches(&self) -> usize {
        self.files.iter().map(|f| f.count).sum()
    }
}

/// Every changed file's new text, or a ToolError the model can act on (bad pattern, no match, too many files). Used for
/// the preview and again under the locks.
pub async fn plan(input: &CodemodInput, ctx: &ToolContext) -> Result<RewritePlan, ToolError> {
    let query = Arc::new(Query::from_input(input)?);
    let files = candidates(input, &query, ctx).await?;
    let scanned = files.len();
    let changed = scan(query, files, ctx, |query, file, text| {
        let (after, count) = rewritten(query, &file.shown, file.lang, &text)?;
        if after == text {
            return None;
        }
        let (errors_before, _) = syntax_errors(file.lang, &text);
        let (errors_after, first) = syntax_errors(file.lang, &after);
        let broke_at = if errors_after > errors_before { first } else { None };
        Some(FileRewrite { shown: file.shown.clone(), absolute: file.absolute.clone(), before: text, after, count, broke_at })
    })
    .await?;
    let mut files = Vec::with_capacity(changed.len());
    let mut skipped = Vec::new();
    for file in changed {
        if protected_target(&file.shown, ctx).is_some() {
            skipped.push(file.shown);
            continue;
        }
        if ctx.confined {
            refuse_git_in(ctx, &file.absolute)?;
        }
        files.push(file);
    }
    if files.is_empty() {
        let why = if skipped.is_empty() {
            format!("Nothing matched in {}; nothing to change.", plural(scanned, "file"))
        } else {
            format!("The only matches are in protected files ({}), which codemod doesn't change.", skipped.join(", "))
        };
        return Err(ToolError(format!("{why}{}", skipped_hint(&skipped))));
    }
    if files.len() > MAX_REWRITE_FILES {
        return Err(ToolError(format!(
            "The rewrite would change {} files; the limit is {MAX_REWRITE_FILES} per call. Narrow paths and run it in parts.",
            files.len()
        )));
    }
    Ok(RewritePlan { files, skipped })
}

fn skipped_hint(skipped: &[String]) -> &'static str {
    if skipped.is_empty() { "" } else { " Change a protected file with edit_file: the user is asked about it with a warning." }
}

/// Where the rewrite left a syntax error, for the preview and the result.
fn broken_note(files: &[FileRewrite]) -> Option<String> {
    let broken: Vec<String> =
        files.iter().filter_map(|f| f.broke_at.map(|line| format!("{} (line {line})", f.shown))).take(10).collect();
    (!broken.is_empty()).then(|| format!("The rewrite leaves a syntax error in {}: check the replacement.", broken.join(", ")))
}

/// What the plan-mode refusal says (a rewrite is a change, and plan mode changes nothing until the plan is approved).
pub const PLAN_MODE_REFUSAL: &str =
    "Plan mode is on: codemod can search, but not rewrite, until the user approves a plan with exit_plan.";

pub struct Codemod;

#[async_trait]
impl Tool for Codemod {
    type Input = CodemodInput;

    fn name(&self) -> &str {
        "codemod"
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["search", "rewrite", "rule"], "description": "search: list matches; rewrite: replace them; rule: run an ast-grep rule (yaml)."},
                "pattern": {"type": "string", "description": "search, rewrite: code to match, with metavariables ($A, $$$ARGS), e.g. \"foo($A, $B)\"."},
                "replacement": {"type": "string", "description": "rewrite: what each match becomes, using the pattern's metavariables, e.g. \"foo($B, $A)\"."},
                "lang": {"type": "string", "description": "search, rewrite: the language of the pattern and the files, e.g. \"rust\", \"typescript\", \"python\"."},
                "paths": {"type": "array", "items": {"type": "string"}, "description": "search, rewrite, rule: folders or files to look in, relative to the project root. Default: the whole project."},
                "yaml": {"type": "string", "description": "rule: ast-grep rule YAML, e.g. \"language: python\\nrule:\\n  pattern: print($A)\\nfix: logging.info($A)\"."}
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Write
    }
    fn check(&self, input: &CodemodInput) -> Result<(), String> {
        let has = |field: &Option<String>| field.as_deref().is_some_and(|s| !s.trim().is_empty());
        let too_long = [&input.pattern, &input.replacement].into_iter().flatten().any(|s| s.len() > MAX_QUERY_BYTES);
        if too_long {
            return Err(format!("pattern and replacement: at most {MAX_QUERY_BYTES} bytes each"));
        }
        match input.action {
            CodemodAction::Search | CodemodAction::Rewrite => {
                let rewrite = input.action == CodemodAction::Rewrite;
                if !has(&input.pattern) {
                    return Err("pattern: required for search and rewrite".into());
                }
                if !has(&input.lang) {
                    return Err(format!("lang: required for search and rewrite ({LANGUAGES})"));
                }
                if input.yaml.is_some() {
                    return Err("yaml: only for action rule".into());
                }
                match (&input.replacement, rewrite) {
                    (None, true) => Err("replacement: required for rewrite".into()),
                    (Some(_), false) => Err("replacement: only for action rewrite (search changes nothing)".into()),
                    _ => Ok(()),
                }
            }
            CodemodAction::Rule => {
                if !has(&input.yaml) {
                    return Err("yaml: required for action rule".into());
                }
                if input.pattern.is_some() || input.replacement.is_some() || input.lang.is_some() {
                    return Err("pattern, replacement and lang: not for action rule (they go in the yaml)".into());
                }
                Ok(())
            }
        }
    }
    /// The project's files (and its formatter's output, quoted).
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Project
    }
    fn label(&self, input: &CodemodInput) -> String {
        let short = |s: &str| {
            let line = s.lines().next().unwrap_or("");
            if line.chars().count() > 60 || s.contains('\n') {
                format!("{}…", line.chars().take(60).collect::<String>())
            } else {
                line.to_string()
            }
        };
        let what = match input.action {
            CodemodAction::Search => format!("\"{}\"", short(input.pattern.as_deref().unwrap_or(""))),
            CodemodAction::Rewrite => format!(
                "\"{}\" → \"{}\"",
                short(input.pattern.as_deref().unwrap_or("")),
                short(input.replacement.as_deref().unwrap_or(""))
            ),
            CodemodAction::Rule => {
                let id = input.yaml.as_deref().and_then(|y| {
                    y.lines().find_map(|l| l.strip_prefix("id:").map(|id| id.trim().trim_matches(['"', '\'']).to_string()))
                });
                format!("rule {}", short(id.as_deref().filter(|id| !id.is_empty()).unwrap_or("(yaml)")))
            }
        };
        match &input.paths {
            Some(paths) if !paths.is_empty() => format!("{what} in {}", paths.join(", ")),
            _ => what,
        }
    }
    /// A search reads; a rewrite asks like any file change.
    fn needs_approval(&self, input: &CodemodInput) -> Option<bool> {
        Some(input.rewrites())
    }
    /// Only a rewrite can change a file: a search takes no checkpoint (it would snapshot the tree for nothing).
    fn checkpoint_in(&self, input: &CodemodInput, _ctx: &ToolContext) -> bool {
        input.rewrites()
    }
    fn scope(&self, _input: &CodemodInput) -> Option<Scope> {
        Some(Scope { key: "files".into(), description: "file changes".into() })
    }
    /// Every changed file lies under `paths`: `edit_file`'s scope over them (the home folder's per-folder "always", an
    /// added folder's own key).
    fn scope_in(&self, input: &CodemodInput, ctx: &ToolContext) -> Option<Scope> {
        Some(files_scope(&input.paths(), ctx))
    }
    /// Yolo: when no path leads into `.git` (and nothing under one is written: `refuse_git_in` when confined, and
    /// `.git/` is a protected path, never rewritten).
    fn auto_safe(&self, input: &CodemodInput, ctx: &ToolContext) -> bool {
        input.paths().iter().all(|p| !touches_git(ctx, p))
    }

    async fn preview(&self, input: &CodemodInput, ctx: &ToolContext) -> Result<Preview, ToolError> {
        if ctx.plan_mode.is_some() {
            return Err(ToolError(PLAN_MODE_REFUSAL.into()));
        }
        start_before_change(ctx);
        let planned = plan(input, ctx).await?;
        let files = planned
            .files
            .iter()
            .map(|f| PreviewFile {
                title: format!("Update {} ({})", f.shown, plural(f.count, "match")),
                diff: Some(shown_diff(&diff_text(&f.before, &f.after, 3).lines)),
                note: f.broke_at.map(|line| format!("syntax error after the change, line {line}")),
            })
            .collect::<Vec<_>>();
        let mut notes = Vec::new();
        if !planned.skipped.is_empty() {
            notes.push(format!("Left out (protected): {}", planned.skipped.join(", ")));
        }
        Ok(Preview {
            title: format!("Rewrite {} in {}", plural(planned.matches(), "match"), plural(files.len(), "file")),
            note: (!notes.is_empty()).then(|| notes.join(" · ")),
            warning: broken_note(&planned.files),
            files: Some(files),
            ..Default::default()
        })
    }

    async fn run(&self, input: &CodemodInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if !input.rewrites() {
            return search(input, ctx).await;
        }
        // The preview refused already; a call that runs without one (yolo) is refused here.
        if ctx.plan_mode.is_some() {
            return Err(ToolError(PLAN_MODE_REFUSAL.into()));
        }
        if await_before_change(ctx).await {
            return Ok(ToolOutput::ok(INTERRUPTED_BEFORE_WRITE, "interrupted"));
        }
        // Which files to lock: the plan as it is now. Planned again under the locks, where each is written and
        // formatted, so a parallel edit can't be lost and the formatter can't be formatted over.
        let first = plan(input, ctx).await?;
        let locked: Vec<&str> = first.files.iter().map(|f| f.shown.as_str()).collect();
        let (planned, late, written, failure) = with_file_locks(ctx, &locked, || async {
            let planned = plan(input, ctx).await?;
            let (files, late): (Vec<FileRewrite>, Vec<FileRewrite>) =
                planned.files.iter().cloned().partition(|f| locked.contains(&f.shown.as_str()));
            let mut written = Vec::new();
            let mut failure = None;
            for file in files {
                if let Err(e) = tokio::fs::write(&file.absolute, &file.after).await {
                    // It may have been cut short: the next write is refused until the file is read again.
                    ctx.file_versions.unsure(&file.absolute, file.after.as_bytes());
                    failure = Some(format!("{}: couldn't write it: {e}", file.shown));
                    break;
                }
                // #67: the project's formatter runs before anything is said; its failure is a note, not an error.
                let formatted = crate::formatter::after_write(ctx, &file.shown, &file.absolute, &file.after).await;
                ctx.file_versions.wrote(&file.absolute, &file.after, &formatted);
                written.push((file, formatted));
            }
            Ok::<_, ToolError>((planned, late, written, failure))
        })
        .await?;

        let mut lines = Vec::new();
        let mut notes = String::new();
        let mut diff_lines: Vec<DiffLine> = Vec::new();
        let mut changed = Vec::new();
        let (mut added, mut removed, mut matches) = (0, 0, 0);
        for (file, formatted) in &written {
            let diff = diff_text(&file.before, &formatted.content, 3);
            added += diff.added;
            removed += diff.removed;
            matches += file.count;
            if lines.len() < MAX_LISTED_FILES {
                lines.push(format!("{} ({}, {})", file.shown, plural(file.count, "match"), change_summary(&diff)));
            }
            if !diff_lines.is_empty() && !diff.lines.is_empty() {
                diff_lines.push(DiffLine::gap());
            }
            diff_lines.extend(diff.lines);
            notes.push_str(&crate::formatter::notes(formatted, &file.after));
            changed.push(file.shown.clone());
        }
        if written.len() > MAX_LISTED_FILES {
            lines.push(format!("… and {} more", written.len() - MAX_LISTED_FILES));
        }
        let done: Vec<FileRewrite> = written.iter().map(|(f, _)| f.clone()).collect();
        if let Some(broken) = broken_note(&done) {
            notes.push_str(&format!("\n\nMarv: {broken}"));
        }
        if !planned.skipped.is_empty() {
            notes.push_str(&format!(
                "\n\nMarv: left out, protected: {}.{}",
                planned.skipped.join(", "),
                skipped_hint(&planned.skipped)
            ));
        }
        if !late.is_empty() {
            let names: Vec<&str> = late.iter().map(|f| f.shown.as_str()).collect();
            notes.push_str(&format!(
                "\n\nMarv: {} started matching while the user decided and weren't changed: {}. Run the rewrite again to include them.",
                plural(late.len(), "file"),
                names.join(", ")
            ));
        }
        let summary = change_summary(&crate::diff::Diff { lines: Vec::new(), added, removed });
        let head = format!("Rewrote {} in {}:", plural(matches, "match"), plural(written.len(), "file"));
        let mut result = match &failure {
            None => ToolOutput::ok(format!("{head}\n{}{notes}", lines.join("\n")), summary),
            Some(failure) => {
                let applied =
                    if lines.is_empty() { "Nothing was written.".to_string() } else { format!("{head}\n{}", lines.join("\n")) };
                let mut out = ToolOutput::error(format!(
                    "The rewrite stopped part-way. {applied}\nFailed: {failure}\nThe other files weren't changed; /undo restores the whole turn.{notes}"
                ));
                out.summary = summary;
                out
            }
        };
        if !diff_lines.is_empty() {
            result.diff = Some(shown_diff(&diff_lines));
        }
        result.changed = changed;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolRef;
    use crate::registry::run_tool;
    use crate::test_support::TempDir;
    use crate::types::{ApprovalRequest, Approver, Checkpoint, Decision};
    use marv_core::ToolCall;
    use std::sync::Mutex;

    type Log = Arc<Mutex<Vec<String>>>;

    struct Asks(Decision, Log, Mutex<Vec<ApprovalRequest>>);
    #[async_trait]
    impl Approver for Asks {
        async fn approve(&self, request: ApprovalRequest) -> Decision {
            self.1.lock().unwrap().push("approve".into());
            self.2.lock().unwrap().push(request);
            self.0.clone()
        }
    }
    struct Logs(Log);
    #[async_trait]
    impl Checkpoint for Logs {
        async fn checkpoint(&self) {
            self.0.lock().unwrap().push("checkpoint".into());
        }
    }

    fn tools() -> Vec<ToolRef> {
        vec![Arc::new(Codemod)]
    }
    fn call(args: Value) -> ToolCall {
        ToolCall { id: "c1".into(), name: "codemod".into(), arguments: args.to_string() }
    }
    fn context(root: &TempDir, answer: Decision) -> (ToolContext, Log, Arc<Asks>) {
        let log: Log = Arc::default();
        let asks = Arc::new(Asks(answer, log.clone(), Mutex::default()));
        let mut ctx = ToolContext::new(root.path());
        ctx.approver = Some(asks.clone());
        ctx.checkpoint = Some(Arc::new(Logs(log.clone())));
        (ctx, log, asks)
    }
    fn read(root: &TempDir, rel: &str) -> String {
        std::fs::read_to_string(root.path().join(rel)).unwrap()
    }

    #[test]
    fn every_named_language_is_built_in() {
        for name in
            ["rust", "rs", "python", "py", "javascript", "js", "jsx", "typescript", "ts", "tsx", "go", "golang", "java", "c"]
        {
            assert!(parse_lang(name).is_ok(), "{name}");
            assert!(LANGUAGES.contains(name), "{name} isn't in LANGUAGES");
        }
        assert!(DESCRIPTION.contains(LANGUAGES));
        let err = parse_lang("cpp").unwrap_err().0;
        assert!(err.contains("isn't a built-in language") && err.contains(LANGUAGES), "{err}");
    }

    #[test]
    fn a_rewrite_keeps_everything_but_the_matches() {
        let lang = parse_lang("rust").unwrap();
        let query = Query::Pattern {
            lang,
            pattern: Pattern::try_new("foo($A, $B)", lang).unwrap(),
            replacement: Some("foo($B, $A)".into()),
        };
        let text = "fn main() {\n    // foo(a, b) in a comment stays\n    let s = \"foo(a, b)\";\n    foo(x + 1, bar(y, z));\n    foo(only);\n    foo(\n        a,\n        b,\n    );\n}\n";
        let (after, count) = rewritten(&query, "a.rs", lang, text).unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            after,
            "fn main() {\n    // foo(a, b) in a comment stays\n    let s = \"foo(a, b)\";\n    foo(bar(y, z), x + 1);\n    foo(only);\n    foo(b, a);\n}\n"
        );
    }

    #[test]
    fn rules_search_and_fix_and_bad_rules_say_why() {
        let rules = parse_rules("id: no-print\nlanguage: python\nrule:\n  pattern: print($A)\nfix: log($A)\n").unwrap();
        assert_eq!(rules.len(), 1);
        let collection = RuleCollection::try_new(rules).unwrap();
        let query = Query::Rules(collection);
        let text = "print(1)\nx = print(2)\nprint\n";
        let Query::Rules(rules) = &query else { unreachable!() };
        let hits = rule_hits(rules, "a.py", text);
        assert_eq!(
            hits.iter().map(|h| (h.start, h.rule.as_deref())).collect::<Vec<_>>(),
            [(1, Some("no-print")), (2, Some("no-print"))]
        );
        let (after, count) = rewritten(&query, "a.py", parse_lang("py").unwrap(), text).unwrap();
        assert_eq!((after.as_str(), count), ("log(1)\nx = log(2)\nprint\n", 2));
        // Not for this file's language: nothing.
        assert!(rewritten(&query, "a.rs", parse_lang("rs").unwrap(), "fn x() {}").is_none());

        let err = parse_rules("language: python\nrule:\n  patern: print($A)\n").err().unwrap().0;
        assert!(err.starts_with("The rule isn't valid"), "{err}");
        let err = parse_rules("language: cobol\nrule:\n  pattern: x\n").err().unwrap().0;
        assert!(err.starts_with("The rule isn't valid"), "{err}");
    }

    #[test]
    fn whether_a_call_rewrites() {
        let input = |v: Value| serde_json::from_value::<CodemodInput>(v).unwrap();
        assert!(!input(json!({"action": "search", "pattern": "x", "lang": "rust"})).rewrites());
        assert!(input(json!({"action": "rewrite", "pattern": "x", "replacement": "y", "lang": "rust"})).rewrites());
        assert!(!input(json!({"action": "rule", "yaml": "language: rust\nrule:\n  pattern: foo()\n"})).rewrites());
        assert!(input(json!({"action": "rule", "yaml": "language: rust\nrule:\n  pattern: foo()\nfix: bar()\n"})).rewrites());
        // Doesn't parse: gated, so the preview says why before anyone is asked.
        assert!(input(json!({"action": "rule", "yaml": "nonsense: ["})).rewrites());
    }

    #[test]
    fn checks_name_the_missing_or_misplaced_field() {
        let check = |v: Value| Codemod.check(&serde_json::from_value::<CodemodInput>(v).unwrap());
        assert!(check(json!({"action": "search", "pattern": "x"})).unwrap_err().starts_with("lang:"));
        assert!(check(json!({"action": "rewrite", "pattern": "x", "lang": "rs"})).unwrap_err().starts_with("replacement:"));
        assert!(
            check(json!({"action": "search", "pattern": "x", "lang": "rs", "replacement": "y"}))
                .unwrap_err()
                .starts_with("replacement:")
        );
        assert!(check(json!({"action": "rule", "yaml": "x", "lang": "rs"})).is_err());
        assert!(check(json!({"action": "rewrite", "pattern": "x", "lang": "rs", "replacement": ""})).is_ok());
    }

    /// A project with `n` files calling `foo(a, b)` a few ways, and a protected file and an ignored one that match too.
    fn swap_project(tag: &str, n: usize) -> TempDir {
        let root = TempDir::new(tag);
        for i in 0..n {
            root.write(
                &format!("src/m{i}.ts"),
                format!("import {{ foo }} from './foo';\nexport function f{i}(a: number, b: number) {{\n  foo(a, b);\n  const x = foo({i}, g(a, b));\n  return foo(\n    a,\n    b,\n  ) + foo(a);\n}}\n"),
            );
        }
        root.write(".gitignore", "dist/\n");
        root.write("dist/out.ts", "foo(a, b);\n");
        root.write("tools/hooks/pre-commit.ts", "foo(a, b);\n");
        root.write(".git/config", "[core]\n\thooksPath = tools/hooks\n");
        root
    }

    #[tokio::test]
    async fn swapping_arguments_across_many_files_is_one_preview_one_approval_one_checkpoint() {
        let root = swap_project("codemod-swap", 70);
        let (ctx, log, asks) = context(&root, Decision::Yes);
        let args = json!({"action": "rewrite", "pattern": "foo($A, $B)", "replacement": "foo($B, $A)", "lang": "ts"});
        let out = run_tool(&call(args), &ctx, &tools()).await;
        assert!(!out.result.is_error, "{}", out.result.output);
        assert_eq!(*log.lock().unwrap(), ["approve", "checkpoint"]);
        let asked = asks.2.lock().unwrap();
        assert_eq!(asked[0].scope.key, "files");
        assert_eq!(asked[0].preview.title, "Rewrite 210 matches in 70 files");
        assert_eq!(asked[0].preview.files.as_ref().unwrap().len(), 70);
        assert_eq!(asked[0].preview.note.as_deref(), Some("Left out (protected): tools/hooks/pre-commit.ts"));
        for i in 0..70 {
            assert_eq!(
                read(&root, &format!("src/m{i}.ts")),
                format!(
                    "import {{ foo }} from './foo';\nexport function f{i}(a: number, b: number) {{\n  foo(b, a);\n  const x = foo(g(a, b), {i});\n  return foo(b, a) + foo(a);\n}}\n"
                )
            );
        }
        // Ignored and protected files keep their text.
        assert_eq!(read(&root, "dist/out.ts"), "foo(a, b);\n");
        assert_eq!(read(&root, "tools/hooks/pre-commit.ts"), "foo(a, b);\n");
        assert!(out.result.output.starts_with("Rewrote 210 matches in 70 files:\n"), "{}", out.result.output);
        assert!(out.result.output.contains("left out, protected: tools/hooks/pre-commit.ts"), "{}", out.result.output);
        assert_eq!(out.result.changed.len(), 70);
        // The session's version now: an edit_file needs no read first.
        let m0 = root.path().join("src/m0.ts");
        assert!(ctx.file_versions.check_showing(&m0, "src/m0.ts", &read(&root, "src/m0.ts"), None).is_ok());
    }

    #[tokio::test]
    async fn a_search_asks_nothing_takes_no_checkpoint_and_shows_each_match() {
        let root = swap_project("codemod-search", 2);
        let (ctx, log, _) = context(&root, Decision::No);
        let args = json!({"action": "search", "pattern": "foo($A, $B)", "lang": "typescript", "paths": ["src/m1.ts"]});
        let out = run_tool(&call(args), &ctx, &tools()).await;
        assert!(log.lock().unwrap().is_empty(), "{:?}", log.lock().unwrap());
        assert_eq!(out.result.summary, "3 matches in 1 file");
        assert_eq!(
            out.result.output,
            "src/m1.ts:3:   foo(a, b);\nsrc/m1.ts:4:   const x = foo(1, g(a, b));\nsrc/m1.ts:5:   return foo(\nsrc/m1.ts:6:     a,\nsrc/m1.ts:7:     b,\nsrc/m1.ts:8:   ) + foo(a);"
        );
        let none = run_tool(&call(json!({"action": "search", "pattern": "nothing_here()", "lang": "ts"})), &ctx, &tools()).await;
        assert_eq!(none.result.output, "No matches in 3 files.");
    }

    #[tokio::test]
    async fn no_match_bad_pattern_and_plan_mode_fail_before_anyone_is_asked() {
        let root = swap_project("codemod-fail", 1);
        let (mut ctx, log, _) = context(&root, Decision::Yes);
        let run = |args: Value, ctx: ToolContext| async move { run_tool(&call(args), &ctx, &tools()).await.result };
        let out = run(json!({"action": "rewrite", "pattern": "nope($A)", "replacement": "x", "lang": "ts"}), ctx.clone()).await;
        assert!(out.is_error && out.output.starts_with("Nothing matched in 2 files"), "{}", out.output);
        let out =
            run(json!({"action": "rewrite", "pattern": "foo(); bar()", "replacement": "x", "lang": "ts"}), ctx.clone()).await;
        assert!(out.is_error && out.output.contains("isn't valid TypeScript code"), "{}", out.output);
        let out = run(
            json!({"action": "rewrite", "pattern": "foo($A)", "replacement": "x", "lang": "ts", "paths": ["../elsewhere"]}),
            ctx.clone(),
        )
        .await;
        assert!(out.is_error, "{}", out.output);

        struct InPlan;
        impl crate::exit_plan::PlanModeHost for InPlan {
            fn headless(&self) -> bool {
                false
            }
            fn approve(&self, _items: Vec<crate::types::PlanItem>, _yolo: bool) -> bool {
                false
            }
        }
        ctx.plan_mode = Some(Arc::new(InPlan));
        let out =
            run(json!({"action": "rewrite", "pattern": "foo($A, $B)", "replacement": "foo($B, $A)", "lang": "ts"}), ctx.clone())
                .await;
        assert_eq!(out.output, PLAN_MODE_REFUSAL);
        assert!(log.lock().unwrap().is_empty());
        assert!(read(&root, "src/m0.ts").contains("foo(a, b);"));
        // Searching is what plan mode is for.
        let out = run(json!({"action": "search", "pattern": "foo($A, $B)", "lang": "ts"}), ctx).await;
        assert!(!out.is_error && out.summary == "4 matches in 2 files", "{}", out.output);
    }

    #[tokio::test]
    async fn a_rule_with_fix_rewrites_and_a_rule_without_searches() {
        let root = TempDir::new("codemod-rule");
        root.write("app/a.py", "print(1)\nprint(x, y)\n");
        root.write("app/test_a.py", "print(1)\n");
        let (ctx, _, asks) = context(&root, Decision::Yes);
        let yaml = "id: use-log\nlanguage: python\nrule:\n  pattern: print($$$A)\nfix: log($$$A)\nignores: ['**/test_*.py']\n";
        let out = run_tool(&call(json!({"action": "rule", "yaml": yaml})), &ctx, &tools()).await;
        assert!(!out.result.is_error, "{}", out.result.output);
        assert_eq!(asks.2.lock().unwrap().len(), 1);
        assert_eq!(read(&root, "app/a.py"), "log(1)\nlog(x, y)\n");
        assert_eq!(read(&root, "app/test_a.py"), "print(1)\n");
        let search = "id: prints\nlanguage: python\nrule:\n  pattern: print($$$A)\n";
        let out = run_tool(&call(json!({"action": "rule", "yaml": search})), &ctx, &tools()).await;
        assert_eq!(out.result.output, "[prints] app/test_a.py:1: print(1)");
        assert_eq!(asks.2.lock().unwrap().len(), 1, "a search asks nothing");
    }

    #[tokio::test]
    async fn a_replacement_that_breaks_the_syntax_is_named() {
        let root = TempDir::new("codemod-broken");
        root.write("a.rs", "fn main() { foo(1); }\n");
        let (ctx, _, asks) = context(&root, Decision::Yes);
        let out = run_tool(
            &call(json!({"action": "rewrite", "pattern": "foo($A)", "replacement": "foo($A", "lang": "rust"})),
            &ctx,
            &tools(),
        )
        .await;
        let asked = asks.2.lock().unwrap();
        assert!(
            asked[0].preview.warning.as_deref().is_some_and(|w| w.contains("syntax error in a.rs")),
            "{:?}",
            asked[0].preview
        );
        assert!(out.result.output.contains("syntax error in a.rs"), "{}", out.result.output);
    }
}
