//! `grep`: search file contents with a regular expression.
//!
//! Ports Marv's `src/tools/grep.ts`.
//!
//! - Output `path:line:text`, at most [`MAX_MATCHES`] = 100 lines (then "N more matches not shown"), each cut at
//!   [`MAX_LINE_CHARS`] = 300; binary files are skipped, and so are files over 1 MB unless
//!   named by `path` (the result says which); the summary counts matches and files.
//!   marv-rs (#61): a long line whose match lies past those 300 shows the 300 around the match instead (`…` and
//!   where it starts), so a one-line JSON or a long report saved whole can be searched for what's deep in it.
//! - A glob without a slash matches the file name anywhere (`*.ts`); with one, the project path.
//!   When it leaves no file to search, the result says that instead of "No matches.".
//! - marv-rs: an ignored folder named by `path` is searched, and the result says so (`files::files_to_search`).
//! - Never follows a symlink out of the project (each listed file goes through `resolve_in_project`); a FIFO in a
//!   folder is skipped, one named explicitly is refused; a missing path says it doesn't exist. Esc stops the scan.
//! - The search is ripgrep's engine (`grep-regex` + `grep-searcher`) over the `files_to_search` list (git ls-files, or
//!   the `ignore` walker outside git), in place of Marv's line loop; the caps are Marv's. A file is read whole (at
//!   most 1 MB), checked for a NUL in its first 8 KB like `read_file`, then searched line by line.
//! - marv-rs: the regex dialect is Rust's (`regex`), not JavaScript's: the same syntax for everything a search
//!   usually needs, but no lookaround and no backreferences. The schema keeps Marv's words ("JavaScript syntax"),
//!   so the requests match Marv's (the oracle, #11); the error for a pattern that uses them says so instead, and the
//!   model rewrites it.
//! - marv-rs: each listed file is checked and searched on worker threads ([`Scan`]), at most [`MAX_WORKERS`]: the checks
//!   alone held the async thread for 0.4 s on 30,000 files, and with it Esc and every call running beside this one.
//! - marv-rs: a CRLF line ends before its `\r`, for `$` and as shown ([`line_matcher`]); a pattern with a `\n` is an
//!   error, since no match spans two lines.
//! - marv-rs (#61): a `path` may also name one of the session's saved tool outputs, the one place outside the project
//!   (`files::resolve_readable`), searched whatever its size; matches show its absolute path.

use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use grep_matcher::LineTerminator;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{Searcher, SearcherBuilder, sinks};

use crate::files::{
    files_to_search, git_env_for, is_directory, is_tool_output, looks_binary, project_path, require_regular_file,
    resolve_in_project, resolve_readable, root_of, shown_under, with_saved_source,
};
use crate::glob::glob_matcher;
use crate::repair::repair_path_field;
use crate::schema_repair::Alias;
use crate::types::{Repaired, Tool, ToolContext, ToolError, ToolOutput};

pub const MAX_MATCHES: usize = 100;
pub const MAX_FILE_BYTES: u64 = 1_000_000;
pub const MAX_LINE_CHARS: usize = 300;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrepInput {
    pub pattern: String,
    pub path: Option<String>,
    pub glob: Option<String>,
    #[serde(rename = "ignoreCase")]
    pub ignore_case: Option<bool>,
}

pub struct Grep;

/// "1 match", "2 matches", "1 file", "3 files".
pub fn plural(n: usize, word: &str) -> String {
    let suffix = if n == 1 {
        ""
    } else if word.ends_with('h') {
        "es"
    } else {
        "s"
    };
    format!("{n} {word}{suffix}")
}

#[async_trait]
impl Tool for Grep {
    type Input = GrepInput;

    fn name(&self) -> &str {
        "grep"
    }
    fn description(&self) -> &str {
        "Search file contents in the project with a regular expression. Returns matching lines as path:line: text. Respects .gitignore. Use this to find where something is defined or used."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Regular expression (JavaScript syntax) to search for, e.g. \"function\\\\s+greet\"."},
                "path": {"type": "string", "description": "File or directory to search, relative to the project root. Default: the whole project."},
                "glob": {"type": "string", "description": "Only search files matching this glob, e.g. \"*.ts\" or \"src/**/*.tsx\"."},
                "ignoreCase": {"type": "boolean", "description": "Case-insensitive search."}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }
    fn aliases(&self) -> &'static [Alias] {
        &[
            Alias::Field("query", "pattern"),
            Alias::Field("regex", "pattern"),
            Alias::Field("include", "glob"),
            Alias::Field("file_pattern", "glob"),
            Alias::Field("case_insensitive", "ignoreCase"),
            Alias::Field("-i", "ignoreCase"),
            Alias::Field("file_path", "path"),
            Alias::Field("directory", "path"),
            Alias::Field("dir", "path"),
        ]
    }
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Read
    }
    /// The project's files. A saved tool output searched keeps the source it was saved with (`saved_provenance`).
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Project
    }
    fn label(&self, input: &GrepInput) -> String {
        match &input.path {
            Some(path) => format!("\"{}\" in {path}", input.pattern),
            None => format!("\"{}\"", input.pattern),
        }
    }
    fn repair(&self, raw: &Value, ctx: &ToolContext) -> Option<Repaired> {
        repair_path_field(raw, &ctx.root)
    }

    async fn run(&self, input: &GrepInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let (matcher, line_end) = line_matcher(&input.pattern, input.ignore_case.unwrap_or(false))?;
        let path = input.path.as_deref().unwrap_or(".");
        // The project, or a cut tool output saved whole (#61).
        let target = resolve_readable(ctx, path)?;
        // The project, or an added folder (#307): listed from its own root, its files named by their absolute paths.
        let root = root_of(ctx, &target).to_path_buf();
        let base = project_path(&root, &target);
        // A glob without a slash matches the file name anywhere ("*.ts"); with one, the project path.
        let filter = input.glob.as_deref().map(|g| Ok::<_, ToolError>((glob_matcher(g)?, g.contains('/')))).transpose()?;
        let wanted = |file: &str| match &filter {
            None => true,
            Some((glob, true)) => glob.is_match(file),
            Some((glob, false)) => glob.is_match(&file[file.rfind('/').map_or(0, |i| i + 1)..]),
        };

        let mut note = String::new();
        let files: Vec<String> = if is_directory(&target) {
            let listing = files_to_search(&root, &base, &git_env_for(ctx, &root)).await?;
            note = listing.note.map(|note| format!("\n\n{note}")).unwrap_or_default();
            listing.files.into_iter().filter(|file| wanted(file)).map(|file| shown_under(ctx, &root, file)).collect()
        } else {
            require_regular_file(&target, &base)?;
            if wanted(&base) { vec![shown_under(ctx, &root, base)] } else { Vec::new() }
        };
        if let (Some(glob), true) = (&input.glob, files.is_empty()) {
            return Ok(ToolOutput::ok(
                format!("No files matched the glob \"{glob}\", so nothing was searched.{note}"),
                "0 files",
            ));
        }

        // A saved output is searched whatever its size: it's there to be searched, and Marv wrote it (bash keeps 2M
        // characters at most).
        // A file asked for by name is searched up to what read_file reads.
        let max_bytes = if is_tool_output(ctx, &target) {
            u64::MAX
        } else if is_directory(&target) {
            MAX_FILE_BYTES
        } else {
            crate::read_file::MAX_READ_BYTES
        };
        let scan = Scan { ctx: ctx.clone(), matcher, line_end, max_bytes, listed: is_directory(&target) };
        let found = tokio::task::spawn_blocking(move || scan.run(&files))
            .await
            .map_err(|e| ToolError(format!("The search failed: {e}")))?;

        // Said, or "No matches." would claim more than was looked at.
        let skipped = if found.too_big.is_empty() {
            String::new()
        } else {
            let named = found.too_big.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            let more = if found.too_big.len() > 3 { ", …" } else { "" };
            format!(
                "\n\n({} over {} MB not searched: {named}{more}. Search {} with grep in bash.)",
                plural(found.too_big.len(), "file"),
                max_bytes / 1_000_000,
                if is_directory(&target) { "one by its path, or" } else { "it" },
            )
        };
        if found.count == 0 {
            return Ok(ToolOutput::ok(format!("No matches.{skipped}{note}"), "0 matches"));
        }
        let more = if found.count > MAX_MATCHES {
            format!("\n\n({} more matches not shown; narrow the search.)", found.count - MAX_MATCHES)
        } else {
            String::new()
        };
        let out = ToolOutput::ok(
            format!("{}{more}{skipped}{note}", found.lines.join("\n")),
            format!("{} in {}", plural(found.count, "match"), plural(found.files, "file")),
        );
        // Lines of a saved MCP output are still the server's text (#61).
        Ok(with_saved_source(ctx, &target, out))
    }
}

/// The pattern as ripgrep's `--crlf` reads it, and the line end the searcher is to use with it: `$` matches before
/// `\r\n` as before `\n`, or `;$` finds nothing in a file from Windows. A `\r` can't be matched that way (it's part of
/// the line end), so a pattern that asks for one is matched against lines that keep theirs.
fn line_matcher(pattern: &str, ignore_case: bool) -> Result<(RegexMatcher, LineTerminator), ToolError> {
    let mut builder = RegexMatcherBuilder::new();
    builder.case_insensitive(ignore_case).multi_line(true).crlf(true);
    let mut line_end = LineTerminator::crlf();
    let mut matcher = builder.build(pattern);
    if matcher.as_ref().is_err_and(|e| e.to_string().contains("\"\\r\" is not allowed")) {
        line_end = LineTerminator::byte(b'\n');
        matcher = builder.crlf(false).line_terminator(Some(b'\n')).build(pattern);
    }
    Ok((matcher.map_err(|e| ToolError(invalid_regex(&e.to_string())))?, line_end))
}

/// What the scan found: the first [`MAX_MATCHES`] lines, and how many matches in how many files in all.
#[derive(Debug, Default)]
struct Found {
    lines: Vec<String>,
    count: usize,
    files: usize,
    /// The files left out for their size.
    too_big: Vec<String>,
}

/// Files a worker takes at a time.
const CHUNK: usize = 32;
const MAX_WORKERS: usize = 8;

/// One search. It runs on a blocking thread, and spreads over a few more.
struct Scan {
    ctx: ToolContext,
    matcher: RegexMatcher,
    line_end: LineTerminator,
    max_bytes: u64,
    /// The files come from a listing, so each is still to be checked; a file named by `path` was already.
    listed: bool,
}

enum Content {
    Text(Vec<u8>),
    TooBig,
    /// Not there, not allowed, not a regular file, or binary.
    None,
}

impl Scan {
    /// Counts the matches of every file in parallel, then shows the first [`MAX_MATCHES`] by searching the few files
    /// they're in again: so no worker holds lines that won't be shown, and the output is in the files' order. Esc stops
    /// it between files.
    fn run(&self, files: &[String]) -> Found {
        let workers = std::thread::available_parallelism().map_or(1, usize::from).min(MAX_WORKERS);
        let next = AtomicUsize::new(0);
        let mut results: Vec<(usize, Option<usize>)> = std::thread::scope(|scope| {
            let handles: Vec<_> =
                (0..workers.min(files.len().div_ceil(CHUNK))).map(|_| scope.spawn(|| self.count(files, &next))).collect();
            handles.into_iter().flat_map(|h| h.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
        });
        results.sort_unstable();
        let mut found = Found::default();
        for (i, count) in results {
            let Some(count) = count else {
                found.too_big.push(files[i].clone());
                continue;
            };
            found.count += count;
            found.files += 1;
            if found.lines.len() < MAX_MATCHES {
                self.show(&files[i], &mut found.lines);
            }
        }
        found
    }

    /// One worker: takes files until none is left. Each file with matches and how many (None: too big), by index.
    fn count(&self, files: &[String], next: &AtomicUsize) -> Vec<(usize, Option<usize>)> {
        let mut searcher = self.searcher();
        let mut results = Vec::new();
        loop {
            let start = next.fetch_add(CHUNK, Ordering::Relaxed);
            for (i, file) in files.iter().enumerate().skip(start).take(CHUNK) {
                if self.ctx.cancel.is_cancelled() {
                    return results;
                }
                match self.content(file) {
                    Content::TooBig => results.push((i, None)),
                    Content::None => {}
                    Content::Text(bytes) => {
                        let mut count = 0;
                        let sink = sinks::Bytes(|_, _| {
                            count += 1;
                            Ok(true)
                        });
                        let _ = searcher.search_slice(&self.matcher, &bytes, sink);
                        if count > 0 {
                            results.push((i, Some(count)));
                        }
                    }
                }
            }
            if start >= files.len() {
                return results;
            }
        }
    }

    /// Adds a file's matching lines to `lines`, up to [`MAX_MATCHES`] in all.
    fn show(&self, file: &str, lines: &mut Vec<String>) {
        let Content::Text(bytes) = self.content(file) else { return };
        let sink = sinks::Lossy(|line_number, line| {
            let line = line.strip_suffix('\n').map_or(line, |line| line.strip_suffix('\r').unwrap_or(line));
            lines.push(format!("{file}:{line_number}:{}", shown_line(line, &self.matcher)));
            Ok(lines.len() < MAX_MATCHES)
        });
        let _ = self.searcher().search_slice(&self.matcher, &bytes, sink);
    }

    fn searcher(&self) -> Searcher {
        SearcherBuilder::new().line_number(true).line_terminator(self.line_end).build()
    }

    /// A file's bytes (project-relative, or absolute: a saved output), checked each time just before it's read.
    fn content(&self, file: &str) -> Content {
        // A symlink in the project can point outside it; resolve_in_project refuses those, as read_file does.
        let path = match self.listed {
            true => resolve_in_project(&self.ctx, file).ok(),
            false => Some(self.ctx.root.join(file)),
        };
        let Some(path) = path else { return Content::None };
        match std::fs::metadata(&path) {
            Ok(m) if !m.is_file() => return Content::None,
            Ok(m) if m.len() > self.max_bytes => return Content::TooBig,
            Ok(_) => {}
            Err(_) => return Content::None,
        }
        match std::fs::read(&path) {
            Ok(bytes) if !looks_binary(&bytes) => Content::Text(bytes),
            _ => Content::None,
        }
    }
}

/// A matching line as shown: whole up to [`MAX_LINE_CHARS`]; past that its start, or, when the match lies beyond the
/// start, the [`MAX_LINE_CHARS`] around it (a third before), marked with `…` and where it starts.
fn shown_line(line: &str, matcher: &RegexMatcher) -> String {
    use grep_matcher::Matcher;
    let start: String = line.chars().take(MAX_LINE_CHARS).collect();
    if start.len() == line.len() {
        return start;
    }
    let Ok(Some(found)) = matcher.find(line.as_bytes()) else { return start };
    let (match_start, match_end) = (line[..found.start()].chars().count(), line[..found.end()].chars().count());
    if match_end <= MAX_LINE_CHARS {
        return start;
    }
    let from = match_start.saturating_sub(MAX_LINE_CHARS / 3);
    let window: String = line.chars().skip(from).take(MAX_LINE_CHARS).collect();
    format!("[from character {}] …{window}…", from + 1)
}

/// The error for a pattern that doesn't compile; a hint when it looks like JavaScript-only syntax.
fn invalid_regex(err: &str) -> String {
    let hint = if err.contains("look-around") || err.contains("backreference") {
        " Lookaround ((?=…), (?!…), (?<=…), (?<!…)) and backreferences (\\1) aren't supported: rewrite the pattern without them."
    } else if err.contains("\"\\n\" is not allowed") {
        " The search goes line by line, so no match spans two lines: search for one line's part, and use $ for a line's end."
    } else {
        ""
    };
    format!("Invalid regex: {err}{hint}")
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::registry::{ToolOutcome, builtin_tools, run_tool};
    use crate::test_support::{TempDir, git, mkfifo, project};
    use marv_core::ToolCall;

    async fn run(root: &TempDir, args: Value) -> ToolOutcome {
        let call = ToolCall { id: "g".into(), name: "grep".into(), arguments: args.to_string() };
        run_tool(&call, &ToolContext::new(root.path()), builtin_tools()).await
    }

    #[tokio::test]
    async fn finds_matching_lines_with_file_and_line_number() {
        let root = project("grep");
        let out = run(&root, json!({"pattern": "greet\\("})).await.result;
        assert_eq!(out.output, "src/app.ts:2:  return greet('world');\nsrc/greet.ts:1:export function greet(name: string) {");
        assert_eq!(out.summary, "2 matches in 2 files");
    }

    #[tokio::test]
    async fn filters_files_with_a_glob_and_can_ignore_case() {
        let root = project("grep-glob");
        let out = run(&root, json!({"pattern": "todo", "glob": "*.tsx", "ignoreCase": true})).await.result;
        assert_eq!(out.output, "src/ui/view.tsx:1:// TODO: render the greeting");
        let pathed = run(&root, json!({"pattern": "greet", "glob": "src/*.ts"})).await.result;
        assert_eq!(pathed.summary, "2 matches in 2 files"); // not src/ui/view.tsx
    }

    #[tokio::test]
    async fn an_ignored_folder_named_by_path_is_searched_with_a_note() {
        let root = project("grep-ignored");
        git(root.path(), &["init", "-q"]);
        root.write(".gitignore", "node_modules/\n");
        root.write("node_modules/react/a.js", "export const useThing = 1\n");
        let search = async |args: Value| run(&root, args).await.result.output;
        let out = search(json!({"pattern": "useThing", "path": "node_modules/react"})).await;
        assert!(out.starts_with("node_modules/react/a.js:1:export const useThing = 1\n\n(node_modules/react is"), "{out}");
        let none = search(json!({"pattern": "useOther", "path": "node_modules"})).await;
        assert!(none.starts_with("No matches.\n\n(node_modules is normally left out"), "{none}");
        assert_eq!(search(json!({"pattern": "useThing"})).await, "No matches.");
    }

    #[tokio::test]
    async fn a_glob_that_leaves_no_file_says_nothing_was_searched() {
        let root = project("grep-glob-none");
        let out = run(&root, json!({"pattern": "greet", "glob": "*.rs"})).await.result;
        assert_eq!(out.output, "No files matched the glob \"*.rs\", so nothing was searched.");
    }

    #[tokio::test]
    async fn reports_no_matches_and_bad_patterns_clearly() {
        let root = project("grep-bad");
        assert_eq!(run(&root, json!({"pattern": "nothing-like-this"})).await.result.output, "No matches.");
        let bad = run(&root, json!({"pattern": "("})).await.result;
        assert!(bad.is_error && bad.output.contains("Invalid regex"));
        // JavaScript-only syntax says what to do instead.
        let lookahead = run(&root, json!({"pattern": "greet(?=\\()"})).await.result;
        assert!(lookahead.is_error && lookahead.output.contains("Lookaround"), "{}", lookahead.output);
        // It could never match, so "No matches." said nothing about the code.
        let two_lines = run(&root, json!({"pattern": "world.*\\n}"})).await.result;
        assert!(two_lines.is_error && two_lines.output.contains("line by line"), "{}", two_lines.output);
        assert!(!run(&root, json!({"pattern": "greet[^\\n]*"})).await.result.is_error);
    }

    #[tokio::test]
    async fn caps_matches_and_long_lines_and_skips_binary_and_big_files() {
        let root = TempDir::new("grep-caps");
        root.write("many.txt", "hit\n".repeat(120));
        root.write("long.txt", format!("hit {}\n", "x".repeat(400)));
        root.write("bin.dat", b"hit\0hit\n");
        root.write("big.txt", format!("hit\n{}", "y".repeat(1_100_000)));
        let out = run(&root, json!({"pattern": "hit"})).await.result;
        assert_eq!(out.summary, "121 matches in 2 files");
        assert!(
            out.output
                .contains("\n\n(21 more matches not shown; narrow the search.)\n\n(1 file over 1 MB not searched: big.txt.")
        );
        assert_eq!(out.output.lines().filter(|l| l.contains(":hit")).count(), 100);
        let long = run(&root, json!({"pattern": "hit", "path": "long.txt"})).await.result;
        assert_eq!(long.output.chars().count(), "long.txt:1:".len() + MAX_LINE_CHARS);
    }

    /// `$` didn't match before a CRLF line's `\r`, so `;$` found nothing in a file from Windows.
    #[tokio::test]
    async fn a_crlf_files_lines_end_before_the_carriage_return() {
        let root = TempDir::new("grep-crlf");
        root.write("crlf.ts", "import a;\r\n\r\nlet b = {\r\n");
        root.write("mixed.ts", "one;\r\ntwo;\nthree\rfour;\n");
        root.write("lf.ts", "import a;\n\nlet b = {\n");
        let search = async |pattern: &str, path: &str| run(&root, json!({"pattern": pattern, "path": path})).await.result.output;
        assert_eq!(search(";$", "crlf.ts").await, "crlf.ts:1:import a;");
        assert_eq!(search(r"^import .*$", "crlf.ts").await, "crlf.ts:1:import a;");
        assert_eq!(search("^$", "crlf.ts").await, "crlf.ts:2:");
        assert_eq!(search(";$", "mixed.ts").await, "mixed.ts:1:one;\nmixed.ts:2:two;\nmixed.ts:3:three\rfour;");
        assert_eq!(search(";$", "lf.ts").await, "lf.ts:1:import a;");
        assert_eq!(search("^$", "lf.ts").await, "lf.ts:2:");
        // A search for the carriage return itself still finds the CRLF lines.
        assert_eq!(search(r"\r", "crlf.ts").await.lines().count(), 3);
        assert_eq!(search(r";\r$", "crlf.ts").await, "crlf.ts:1:import a;");
        assert_eq!(search(r"\r", "lf.ts").await, "No matches.");
        assert_eq!(search(r"^[^\r\n;]+;$", "crlf.ts").await, "crlf.ts:1:import a;");
        assert!(search(r";\r\n", "crlf.ts").await.contains("line by line"));
    }

    #[tokio::test]
    async fn a_match_deep_in_a_long_line_shows_the_text_around_it() {
        // A one-line JSON, as an MCP result or a curl saves it: the match at character 50,001.
        let root = TempDir::new("grep-deep");
        root.write("one.json", format!("{}\"error\": \"parser::quotes FAILED\"{}\n", "a".repeat(50_000), "z".repeat(50_000)));
        let out = run(&root, json!({"pattern": "FAILED", "path": "one.json"})).await.result;
        let before = 50_000 + "\"error\": \"parser::quotes ".len() - MAX_LINE_CHARS / 3;
        assert!(out.output.starts_with(&format!("one.json:1:[from character {}] …", before + 1)), "{}", out.output);
        assert!(out.output.contains("\"error\": \"parser::quotes FAILED\"") && out.output.ends_with("z…"), "{}", out.output);
    }

    #[tokio::test]
    async fn searches_a_saved_tool_output_whatever_its_size_and_no_other_outside_file() {
        let root = project("grep-spilled");
        let store = TempDir::new("grep-spilled-store");
        // Over the 1 MB a project file may be: a saved output is searched anyway.
        let big = format!("{}test parser::nested FAILED\n{}", "ok\n".repeat(400_000), "ok\n".repeat(100_000));
        store.write("s1/b1.txt", &big);
        store.write("s2/b1.txt", "test other FAILED\n");
        let ctx = ToolContext { tool_output: Some(store.path().join("s1")), ..ToolContext::new(root.path()) };
        let grep = |args: Value| {
            let call = ToolCall { id: "g".into(), name: "grep".into(), arguments: args.to_string() };
            let ctx = ctx.clone();
            async move { run_tool(&call, &ctx, builtin_tools()).await.result }
        };
        let saved = store.path().join("s1/b1.txt").display().to_string();
        let out = grep(json!({"pattern": "FAILED", "path": saved})).await;
        assert_eq!(out.output, format!("{saved}:400001:test parser::nested FAILED"));
        let other = grep(json!({"pattern": "FAILED", "path": store.path().join("s2/b1.txt")})).await;
        assert!(other.is_error && other.output.contains("outside the project"), "{}", other.output);
        // A search of the project still doesn't reach it.
        assert_eq!(grep(json!({"pattern": "FAILED"})).await.output, "No matches.");
    }

    #[tokio::test]
    async fn a_folder_wide_grep_doesnt_follow_a_symlink_out_of_the_project() {
        let root = project("grep-symlink");
        let outside = TempDir::new("grep-outside");
        outside.write("secret.txt", "top secret\n");
        git(root.path(), &["init", "-q"]); // the git listing includes symlinks
        std::os::unix::fs::symlink(outside.path().join("secret.txt"), root.path().join("notes.txt")).unwrap();
        let out = run(&root, json!({"pattern": "top secret|greet"})).await.result;
        assert!(!out.output.contains("top secret"));
        assert!(!out.output.contains("notes.txt"));
        assert!(out.output.contains("src/greet.ts"));
    }

    /// The workers finish in any order; the result is the files' order, with every link out still skipped.
    #[tokio::test]
    async fn many_files_searched_at_once_read_as_one_search_in_order() {
        let root = TempDir::new("grep-many");
        let outside = TempDir::new("grep-many-out");
        outside.write("secret.txt", "hit outside\n");
        let mut expected = Vec::new();
        for i in 0..400 {
            let lines = i % 3;
            root.write(&format!("d{}/f{i:03}.txt", i / 100), "hit\nmiss\n".repeat(lines));
            expected.extend((0..lines).map(|n| format!("d{}/f{i:03}.txt:{}:hit", i / 100, 2 * n + 1)));
            if i % 50 == 0 {
                let link = root.path().join(format!("d{}/f{i:03}-link.txt", i / 100));
                std::os::unix::fs::symlink(outside.path().join("secret.txt"), link).unwrap();
            }
        }
        std::os::unix::fs::symlink(outside.path(), root.path().join("d1/out")).unwrap();
        for in_git in [false, true] {
            if in_git {
                git(root.path(), &["init", "-q"]);
            }
            let out = run(&root, json!({"pattern": "hit"})).await.result;
            assert_eq!(out.summary, format!("{} in 266 files", plural(expected.len(), "match")));
            let more = expected.len() - MAX_MATCHES;
            let lines = expected[..MAX_MATCHES].join("\n");
            assert_eq!(out.output, format!("{lines}\n\n({more} more matches not shown; narrow the search.)"));
        }
    }

    #[tokio::test]
    async fn skips_a_fifo_in_a_directory_and_refuses_one_named_explicitly() {
        let root = project("grep-fifo");
        mkfifo(&root.path().join("src/pipe"));
        let dir = run(&root, json!({"pattern": "greet", "path": "src"})).await.result;
        assert!(!dir.is_error);
        assert!(dir.output.contains("src/greet.ts"));
        let named = run(&root, json!({"pattern": "x", "path": "src/pipe"})).await.result;
        assert!(named.is_error && named.output.contains("not a regular file"));
    }

    #[tokio::test]
    async fn a_path_that_doesnt_exist_says_so_not_that_its_a_special_file() {
        // A model was told a missing file was "a pipe, socket or device" (trajectory, 2026-10-05).
        let root = project("grep-missing");
        let out = run(&root, json!({"pattern": "x", "path": "src/missing.ts"})).await.result;
        assert!(out.is_error && out.output.contains("doesn't exist"));
        assert!(!out.output.contains("not a regular file"));
    }

    #[tokio::test]
    async fn esc_stops_the_scan() {
        let root = project("grep-esc");
        let ctx = ToolContext::new(root.path());
        ctx.cancel.cancel();
        let out = Grep.run(&GrepInput { pattern: "greet".into(), path: None, glob: None, ignore_case: None }, &ctx).await;
        assert_eq!(out.unwrap().output, "No matches.");
    }

    /// "No matches." over a file that was never looked at read as proof the name isn't there.
    #[tokio::test]
    async fn a_file_too_big_to_search_is_named_and_searched_when_asked_for() {
        let root = project("grep-big");
        root.write("data.jsonl", format!("{}needle\n", "filler line\n".repeat(100_000)));
        let out = run(&root, json!({"pattern": "needle"})).await.result.output;
        assert!(out.starts_with("No matches.") && out.contains("1 file over 1 MB not searched: data.jsonl"), "{out}");
        let out = run(&root, json!({"pattern": "needle", "path": "data.jsonl"})).await.result.output;
        assert_eq!(out, "data.jsonl:100001:needle");
    }

    #[test]
    fn plural_summaries() {
        assert_eq!(plural(1, "match"), "1 match");
        assert_eq!(plural(3, "match"), "3 matches");
        assert_eq!(plural(2, "file"), "2 files");
    }
}
