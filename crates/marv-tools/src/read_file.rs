//! `read_file`: a text file from the project, numbered, in pages.
//!
//! Ports Marv's `src/tools/read-file.ts` (fully).
//!
//! - Pages of [`DEFAULT_LIMIT`] = 400 lines; `offset`/`limit` page through longer files and the result says the next
//!   offset.
//! - Lines are numbered `   12→text` ([`numbered_line`]), not with `cat -n`'s tab: in a tab-indented file models took
//!   the separator for indentation (first line's tab missing, one extra on the others: every failed edit of the
//!   eval's tab task, 2026-10-06). `edit_file`'s closest-lines error and GitHub blobs use the same form.
//! - A line is cut at 500 chars in a long read, but a read of a few lines gives each a share of 30k
//!   ([`LINE_BUDGET_CHARS`]), so `limit: 1` shows a long line whole (an AGENTS.md bullet, issue #40); the cut says so.
//! - Binary files (a NUL in the first 8 KB) aren't dumped; special files (FIFOs) are refused.
//! - Port note: lengths are `char` counts (Marv: UTF-16 units).
//! - marv-rs (#61): it also reads the session's saved tool outputs, the one place outside the project
//!   (`files::resolve_readable`); the omitted marker of a cut output names the file.
//! - marv-rs: a read (any page: a partial read counts, the hash being the whole file's; a binary file too) records the
//!   file's version for the session
//!   ([`crate::file_versions`]): `edit_file` and `write_file` write over an existing file only as last read or written.
//! - marv-rs (#309): a document (PDF, .docx, .xlsx, .pptx, OpenDocument, .ipynb) comes back as its text
//!   ([`crate::documents`]): a PDF's pages and a deck's slides with `pages: "1-5"`, the rest numbered and paged with
//!   offset/limit like a text file. The old binary Office formats get a pointer to a converter.
//! - marv-rs: a PNG, JPEG, WebP or GIF (by its content) goes on as a figure ([`ToolOutput::figures`]), the python
//!   tool's route: the session sends it to a model that reads images, checked and re-encoded, and says so in the
//!   result, or says why not (`marv_session::runner`; docs/SECURITY.md, "Images").

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::documents::{self, Extracted, Kind};
use crate::files::{
    is_directory, is_tool_output, looks_binary, outside_project, project_path, require_regular_file, resolve_readable, root_of,
    with_saved_source,
};
use crate::repair::repair_path_field;
use crate::schema_repair::Alias;
use crate::types::{Repaired, Tool, ToolContext, ToolError, ToolOutput};

pub const DEFAULT_LIMIT: usize = 400;
pub const MAX_LINE_CHARS: usize = 500;
/// A read of a few lines gives each a share of this; a long read stays at [`MAX_LINE_CHARS`] per line (a minified
/// file would otherwise flood it).
pub const LINE_BUDGET_CHARS: usize = 30_000;

/// The most one read returns, in characters: past it the page ends early and says where to go on. 2000 lines of 500
/// characters (a CSV, a JSONL log) were 250k tokens in one result.
pub const MAX_PAGE_CHARS: usize = 60_000;
/// Larger files aren't loaded (a multi-GB log would take several times its size in memory to show 400 lines).
pub const MAX_READ_BYTES: u64 = 100 << 20;

/// A line as read_file shows it: its number (padded to 5), →, then the line exactly as in the file.
pub fn numbered_line(n: usize, line: &str) -> String {
    format!("{n:>5}→{line}")
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadFileInput {
    pub path: String,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
    /// A PDF's pages or a deck's slides: `"1-5"`, `"3"`, `"1-3,7"`. A bare number is taken too.
    pub pages: Option<Pages>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Pages {
    Text(String),
    Number(u64),
}

impl Pages {
    pub fn text(&self) -> String {
        match self {
            Pages::Text(s) => s.clone(),
            Pages::Number(n) => n.to_string(),
        }
    }
}

/// The image type `bytes` start with, of those Marv sends to a model (`marv_session::images` checks the rest).
fn image_type(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', ..] => Some("PNG"),
        [0xFF, 0xD8, 0xFF, ..] => Some("JPEG"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("GIF"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("WebP"),
        _ => None,
    }
}

/// Where an image really is, checked to be inside its root as it's resolved: the session opens it later without
/// following a link, and a link inside the project to another of its files is fine.
fn real_path(ctx: &ToolContext, absolute: &Path) -> Option<PathBuf> {
    if is_tool_output(ctx, absolute) || outside_project(ctx, absolute) {
        return std::fs::canonicalize(absolute).ok();
    }
    let root = root_of(ctx, absolute);
    let inside = absolute.strip_prefix(root).ok()?;
    marv_sandbox::resolve_within(root, &inside.to_string_lossy()).ok()
}

pub struct ReadFile;

/// The page of `text` the model reads, and its summary. `shown` names the file in errors.
pub fn render(text: &str, offset: usize, limit: usize, shown: &str) -> Result<ToolOutput, ToolError> {
    render_up_to(text, offset, limit, shown, MAX_PAGE_CHARS)
}

/// [`render`] with a cap of the caller's own (an `@` mention has a budget per message).
pub fn render_up_to(text: &str, offset: usize, limit: usize, shown: &str, max_chars: usize) -> Result<ToolOutput, ToolError> {
    if text.is_empty() {
        return Ok(ToolOutput::ok("(empty file)", "empty"));
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    // Counted, not collected: a slice for each line of a large file was many times its size.
    let total = body.bytes().filter(|b| *b == b'\n').count() + 1;
    if offset > total {
        return Err(ToolError(format!("{shown} has only {total} lines; offset {offset} is past the end.")));
    }
    let end = total.min(offset + limit - 1);
    let cap = MAX_LINE_CHARS.max(LINE_BUDGET_CHARS / (end - offset + 1));
    let mut numbered: Vec<String> = body
        .split('\n')
        .skip(offset - 1)
        .take(end + 1 - offset)
        .enumerate()
        .map(|(i, line)| {
            let n = offset + i;
            let len = line.chars().count();
            if len <= cap {
                return numbered_line(n, line);
            }
            let whole = if len <= LINE_BUDGET_CHARS {
                "reads it whole".to_string()
            } else {
                format!("reads {LINE_BUDGET_CHARS} of them")
            };
            let head: String = line.chars().take(cap).collect();
            numbered_line(n, &format!("{head}… (line truncated: {len} characters; offset={n} and limit=1 {whole})"))
        })
        .collect();
    let mut chars = 0;
    let fits = numbered.iter().take_while(|line| {
        chars += line.chars().count() + 1;
        chars <= max_chars
    });
    numbered.truncate(fits.count().max(1));
    let end = offset + numbered.len() - 1;
    let numbered = numbered.join("\n");
    let partial = offset > 1 || end < total;
    let range = format!("lines {offset}-{end} of {total}");
    let more = if end < total { format!(" Use offset={} to read more.", end + 1) } else { String::new() };
    Ok(if partial {
        ToolOutput::ok(format!("{numbered}\n\n(Showing {range}.{more})"), range)
    } else {
        ToolOutput::ok(numbered, format!("{total} line{}", if total == 1 { "" } else { "s" }))
    })
}

#[async_trait]
impl Tool for ReadFile {
    type Input = ReadFileInput;

    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Read a file from the project. Returns each line as its line number, →, then the line exactly as in the file (what to copy into edit_file's old_string starts after the →). Reads up to 400 lines at a time; use offset and limit to page through longer files. A line longer than 500 characters is cut short in a long read; limit=1 shows it whole. PDF, Office, OpenDocument and notebook files come back as text; pages picks PDF pages or slides. If you can read images, a PNG, JPEG, WebP or GIF is shown to you."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, relative to the project root (e.g. src/app.ts)."},
                "offset": {"type": "integer", "minimum": 1, "maximum": 1_000_000, "description": "First line to read (1-based). Default 1."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 2000, "description": format!("How many lines to read. Default {DEFAULT_LIMIT}.")},
                "pages": {"type": "string", "description": "PDF pages or slides to read: \"3\", \"1-5\", \"1-3,7\"."}
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }
    fn check(&self, input: &ReadFileInput) -> Result<(), String> {
        if input.offset.is_some_and(|o| !(1..=1_000_000).contains(&o)) {
            return Err("offset: must be between 1 and 1000000".into());
        }
        if input.limit.is_some_and(|l| !(1..=2000).contains(&l)) {
            return Err("limit: must be between 1 and 2000".into());
        }
        if let Some(pages) = &input.pages {
            documents::parse_pages(&pages.text()).map_err(|e| format!("pages: {e}"))?;
        }
        Ok(())
    }
    fn aliases(&self) -> &'static [Alias] {
        &[
            Alias::Field("file_path", "path"),
            Alias::Field("filepath", "path"),
            Alias::Field("filename", "path"),
            Alias::Field("file", "path"),
            Alias::Field("start_line", "offset"),
            Alias::LastLine("end_line"),
        ]
    }
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Read
    }
    /// The project's files. A saved tool output read back keeps the source it was saved with (`saved_provenance`).
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Project
    }
    fn label(&self, input: &ReadFileInput) -> String {
        input.path.clone()
    }
    fn repair(&self, raw: &Value, ctx: &ToolContext) -> Option<Repaired> {
        repair_path_field(raw, &ctx.root)
    }

    async fn run(&self, input: &ReadFileInput, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        // The project, or a cut tool output saved whole (#61).
        let absolute = resolve_readable(ctx, &input.path)?;
        let shown = project_path(&ctx.root, &absolute);
        if is_directory(&absolute) {
            return Err(ToolError(format!("\"{shown}\" is a directory. Use glob to list its files.")));
        }
        if !absolute.exists() {
            return Err(ToolError(format!("File not found: {}", input.path)));
        }
        require_regular_file(&absolute, &shown)?;
        if let Some(kind) = Kind::of(&absolute) {
            return read_document(kind, input, ctx, &absolute, &shown).await;
        }
        if input.pages.is_some() {
            return Err(ToolError(format!(
                "pages works only for PDFs and slide decks (.pptx, .odp); use offset and limit for {shown}."
            )));
        }
        let size = tokio::fs::metadata(&absolute).await.map_err(|e| ToolError(format!("Couldn't read {shown}: {e}")))?.len();
        if size > MAX_READ_BYTES {
            return Err(ToolError(format!(
                "{shown} is {} MB; read_file reads files up to {} MB. Read the part you need with bash (head, tail, sed -n '100,200p', grep).",
                size >> 20,
                MAX_READ_BYTES >> 20
            )));
        }
        let bytes = tokio::fs::read(&absolute).await.map_err(|e| ToolError(format!("Couldn't read {shown}: {e}")))?;
        if looks_binary(&bytes) {
            ctx.file_versions.saw(&absolute, &bytes);
            if let Some(kind) = image_type(&bytes) {
                let size = marv_core::human_size(bytes.len() as u64);
                let mut out = ToolOutput::ok(format!("Image {shown} ({kind}, {size})."), "image");
                out.figures = real_path(ctx, &absolute).into_iter().collect();
                return Ok(with_saved_source(ctx, &absolute, out));
            }
            let hint = documents::legacy_office_hint(&absolute).map_or(String::new(), |to| {
                format!(" It's an old binary Office file, which Marv can't read; converted to .{to} it can (`libreoffice --headless --convert-to {to} <file>`, if LibreOffice is installed).")
            });
            return Ok(ToolOutput::ok(format!("Binary file ({} bytes), not shown.{hint}", bytes.len()), "binary file"));
        }
        let out =
            render(&String::from_utf8_lossy(&bytes), input.offset.unwrap_or(1), input.limit.unwrap_or(DEFAULT_LIMIT), &shown)?;
        // marv-rs: this version is the one the edit tools may now write over (`file_versions`), whichever page was read.
        ctx.file_versions.saw(&absolute, &bytes);
        // A saved MCP output is still the server's text (#61).
        Ok(with_saved_source(ctx, &absolute, out))
    }
}

/// A document's text (`documents`): within its size cap, read on a bounded thread.
async fn read_document(
    kind: Kind,
    input: &ReadFileInput,
    ctx: &ToolContext,
    absolute: &std::path::Path,
    shown: &str,
) -> Result<ToolOutput, ToolError> {
    if kind.is_paged() && (input.offset.is_some() || input.limit.is_some()) {
        return Err(ToolError(format!("{shown} is read by page: use pages (like \"1-5\"), not offset and limit.")));
    }
    if !kind.is_paged() && input.pages.is_some() {
        return Err(ToolError(format!(
            "pages works only for PDFs and slide decks (.pptx, .odp); {shown}'s text is read with offset and limit."
        )));
    }
    let size = tokio::fs::metadata(absolute).await.map_err(|e| ToolError(format!("Couldn't read {shown}: {e}")))?.len();
    if size > documents::MAX_DOCUMENT_BYTES {
        return Err(ToolError(format!(
            "{shown} is {} MB; Marv reads documents up to {} MB.",
            size >> 20,
            documents::MAX_DOCUMENT_BYTES >> 20
        )));
    }
    let bytes = tokio::fs::read(absolute).await.map_err(|e| ToolError(format!("Couldn't read {shown}: {e}")))?;
    ctx.file_versions.saw(absolute, &bytes);
    let pages = input.pages.as_ref().map(Pages::text);
    let extracted = documents::run_bounded(move |deadline| documents::extract(kind, &bytes, pages.as_deref(), deadline))
        .await
        .map_err(|e| ToolError(format!("Couldn't read {shown}: {e}")))?;
    let out = match extracted {
        Extracted::Paged(paged) => {
            let (text, summary) = documents::render_paged(&paged, shown);
            ToolOutput::ok(text, summary)
        }
        Extracted::Flowing(text) if text.trim().is_empty() => ToolOutput::ok(format!("No text found in {shown}."), "no text"),
        Extracted::Flowing(text) => render(&text, input.offset.unwrap_or(1), input.limit.unwrap_or(DEFAULT_LIMIT), shown)?,
    };
    Ok(with_saved_source(ctx, absolute, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{ToolRef, run_tool};
    use crate::test_support::TempDir;
    use marv_core::ToolCall;
    use std::sync::Arc;

    async fn run(root: &TempDir, args: Value) -> crate::registry::ToolOutcome {
        let tools: Vec<ToolRef> = vec![Arc::new(ReadFile)];
        let call = ToolCall { id: "c".into(), name: "read_file".into(), arguments: args.to_string() };
        run_tool(&call, &ToolContext { home: "/nonexistent-home".into(), ..ToolContext::new(root.path()) }, &tools).await
    }

    #[tokio::test]
    async fn a_page_ends_at_its_character_cap_and_says_where_to_go_on() {
        let root = TempDir::new("read-cap");
        root.write("log.csv", format!("{}\n", "x".repeat(499)).repeat(1000));
        let out = run(&root, json!({"path": "log.csv", "limit": 1000})).await.result.output;
        assert!(out.chars().count() < MAX_PAGE_CHARS + 200, "{}", out.chars().count());
        let shown = out.lines().filter(|l| l.contains('→')).count();
        assert!(shown > 100, "{shown}");
        assert!(out.contains(&format!("Use offset={} to read more.", shown + 1)), "{}", &out[out.len() - 200..]);
    }

    #[tokio::test]
    async fn a_huge_file_isnt_loaded() {
        let root = TempDir::new("read-huge");
        // Sparse: takes no space.
        std::fs::File::create(root.path().join("big.log")).unwrap().set_len(MAX_READ_BYTES + 1).unwrap();
        let out = run(&root, json!({"path": "big.log"})).await.result;
        assert!(out.is_error && out.output.contains("reads files up to 100 MB"), "{}", out.output);
    }

    #[tokio::test]
    async fn returns_numbered_lines_and_a_summary() {
        let root = TempDir::new("read");
        root.write("src/greet.ts", "export function greet(name: string) {\n  return `Hello, ${name}!`;\n}\n");
        let out = run(&root, json!({"path": "src/greet.ts"})).await;
        assert_eq!(out.result.output, "    1→export function greet(name: string) {\n    2→  return `Hello, ${name}!`;\n    3→}");
        assert_eq!(out.result.summary, "3 lines");
        assert_eq!(out.label, "src/greet.ts");
    }

    #[tokio::test]
    async fn reads_a_slice_and_says_how_to_continue() {
        let root = TempDir::new("read-slice");
        root.write("long.txt", (1..=50).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n"));
        let out = run(&root, json!({"path": "long.txt", "offset": 10, "limit": 3})).await;
        assert!(out.result.output.starts_with("   10→line 10\n   11→line 11\n   12→line 12"));
        assert!(out.result.output.contains("offset=13"));
        assert_eq!(out.result.summary, "lines 10-12 of 50");
    }

    #[tokio::test]
    async fn a_long_line_is_cut_in_a_long_read_and_whole_with_a_small_limit() {
        // Issue #40: AGENTS.md bullets of several thousand characters on one line were unreadable past 500.
        let root = TempDir::new("read-long");
        let long = format!("- **Topic**: {}end", "word ".repeat(1600));
        root.write("notes.md", format!("# Notes\n{long}\n{}", "short\n".repeat(300)));
        let many = run(&root, json!({"path": "notes.md"})).await.result.output;
        assert!(!many.contains("end"));
        assert!(many.contains(&format!("(line truncated: {} characters; offset=2 and limit=1 reads it whole)", long.len())));
        let one = run(&root, json!({"path": "notes.md", "offset": 2, "limit": 1})).await.result.output;
        assert!(one.contains(&format!("    2→{long}\n")));
    }

    #[tokio::test]
    async fn reads_the_sessions_saved_tool_outputs_and_nothing_else_outside_the_project() {
        let root = TempDir::new("read-spilled");
        let home = TempDir::new("read-spilled-home");
        let store = home.path().join(".marv/tool-output");
        home.write(".marv/tool-output/s1/b1.txt", "saved line 1\nsaved line 2\n");
        home.write(".marv/tool-output/s2/b1.txt", "another session's\n");
        home.write(".marv/config.json", "{}");
        home.write("secret.txt", "top secret\n");
        std::os::unix::fs::symlink(home.path().join("secret.txt"), store.join("s1/link.txt")).unwrap();
        let tools: Vec<ToolRef> = vec![Arc::new(ReadFile)];
        let ctx = ToolContext { home: home.path().into(), tool_output: Some(store.join("s1")), ..ToolContext::new(root.path()) };
        let read = |path: String| {
            let call = ToolCall { id: "c".into(), name: "read_file".into(), arguments: json!({ "path": path }).to_string() };
            let (ctx, tools) = (ctx.clone(), tools.clone());
            async move { run_tool(&call, &ctx, &tools).await.result }
        };

        let saved = read(store.join("s1/b1.txt").display().to_string()).await;
        assert_eq!(saved.output, "    1→saved line 1\n    2→saved line 2");
        assert_eq!(read("~/.marv/tool-output/s1/b1.txt".into()).await.output, saved.output);

        for path in [
            store.join("s2/b1.txt").display().to_string(), // another session's
            store.join("s1/../s2/b1.txt").display().to_string(),
            "~/.marv/config.json".into(),
            store.join("s1/link.txt").display().to_string(), // a symlink out of the folder
            store.join("s1").display().to_string(),          // the folder itself
        ] {
            let out = read(path.clone()).await;
            assert!(out.is_error && !out.output.contains("secret") && !out.output.contains("another"), "{path}: {}", out.output);
        }
        let missing = read(store.join("s1/gone.txt").display().to_string()).await;
        assert_eq!(missing.output, format!("\"{}\" doesn't exist.", store.join("s1/gone.txt").display()));

        // Without a session folder (a context that saves nothing), it's outside the project like anything else.
        let call = ToolCall {
            id: "c".into(),
            name: "read_file".into(),
            arguments: json!({ "path": store.join("s1/b1.txt") }).to_string(),
        };
        let out = run_tool(&call, &ToolContext { tool_output: None, ..ctx.clone() }, &tools).await.result;
        assert!(out.is_error && out.output.contains("outside the project"), "{}", out.output);
    }

    #[tokio::test]
    async fn refuses_outside_missing_directories_symlinks_out_and_dumps_no_binary() {
        let root = TempDir::new("read-refuse");
        let outside = TempDir::new("read-outside");
        outside.write("secret.txt", "top secret\n");
        root.write("src/a.ts", "x");
        root.write("logo.png", b"\x89PNG\0\0\0");
        std::os::unix::fs::symlink(outside.path().join("secret.txt"), root.path().join("link.txt")).unwrap();
        for (path, message) in [
            ("../outside.txt", "outside the project"),
            ("/etc/hostname", "outside the project"),
            ("missing.ts", "File not found: missing.ts"),
            ("src", "is a directory"),
        ] {
            let out = run(&root, json!({ "path": path })).await;
            assert!(out.result.is_error && out.result.output.contains(message), "{path}: {}", out.result.output);
        }
        let link = run(&root, json!({"path": "link.txt"})).await;
        assert!(link.result.is_error && !link.result.output.contains("top secret"));
        assert_eq!(run(&root, json!({"path": "logo.png"})).await.result.output, "Binary file (7 bytes), not shown.");
        // marv-rs: a real image is handed on as a figure, by its content and its real path.
        root.write("pic.bin", b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR");
        std::os::unix::fs::symlink("pic.bin", root.path().join("link.png")).unwrap();
        let out = run(&root, json!({"path": "link.png"})).await.result;
        assert_eq!(out.output, "Image link.png (PNG, 16 B).");
        assert_eq!(out.figures, [std::fs::canonicalize(root.path()).unwrap().join("pic.bin")]);
        let abs = run(&root, json!({"path": root.path().join("src/a.ts").display().to_string()})).await;
        assert_eq!(abs.label, "src/a.ts"); // an absolute label is shown relative
    }

    #[tokio::test]
    async fn repairs_a_leading_slash_path() {
        let root = TempDir::new("read-repair");
        root.write("src/pagination.js", "\tconst start = 0;\n");
        let out = run(&root, json!({"path": "/src/pagination.js"})).await;
        assert!(!out.result.is_error);
        assert!(out.result.output.contains("Marv: the path was written with a leading slash"));
    }

    #[tokio::test]
    async fn reads_a_pdf_by_pages() {
        let root = TempDir::new("read-pdf");
        root.write("docs/contract.pdf", crate::documents::pdf::tests::pdf_of(&["Terms of service", "Signed by both"]));
        let out = run(&root, json!({"path": "docs/contract.pdf"})).await.result;
        assert_eq!(out.output, "--- page 1 ---\nTerms of service\n\n--- page 2 ---\nSigned by both");
        assert_eq!(out.summary, "2 pages");
        let two = run(&root, json!({"path": "docs/contract.pdf", "pages": "2"})).await.result;
        assert!(two.output.starts_with("--- page 2 ---\nSigned by both") && !two.output.contains("page 1"), "{}", two.output);
        assert_eq!(run(&root, json!({"path": "docs/contract.pdf", "pages": 1})).await.result.summary, "page 1 of 2");

        for (args, message) in [
            (json!({"path": "docs/contract.pdf", "pages": "2-1"}), "pages: \"2-1\" isn't a page range"),
            (json!({"path": "docs/contract.pdf", "pages": "5"}), "Couldn't read docs/contract.pdf: it has only 2 pages."),
            (json!({"path": "docs/contract.pdf", "offset": 3}), "is read by page: use pages"),
        ] {
            let out = run(&root, args.clone()).await.result;
            assert!(out.is_error && out.output.contains(message), "{args}: {}", out.output);
        }
    }

    #[tokio::test]
    async fn reads_office_files_and_notebooks_as_numbered_text() {
        use crate::documents::office::tests::{docx, pptx, xlsx};
        let root = TempDir::new("read-office");
        root.write("notes.docx", docx());
        root.write("budget.xlsx", xlsx());
        root.write("deck.pptx", pptx());
        root.write("nb.ipynb", r#"{"cells": [{"cell_type": "code", "source": "1+1", "outputs": [{"output_type": "execute_result", "data": {"text/plain": "2"}}]}]}"#);
        let docx = run(&root, json!({"path": "notes.docx"})).await.result;
        assert!(
            docx.output.starts_with("    1→# Quarterly report & plan\n    2→Name\tValue\n    3→- A point"),
            "{}",
            docx.output
        );
        assert_eq!(docx.summary, "6 lines");
        let page = run(&root, json!({"path": "notes.docx", "offset": 5, "limit": 1})).await.result;
        assert!(page.output.starts_with("    5→North East\t42\n\n(Showing lines 5-5 of 6."), "{}", page.output);
        let xlsx = run(&root, json!({"path": "budget.xlsx"})).await.result.output;
        assert!(xlsx.contains("    1→--- sheet Budget ---\n    2→1: Item\tCost"), "{xlsx}");
        let deck = run(&root, json!({"path": "deck.pptx", "pages": "2"})).await.result.output;
        assert!(deck.starts_with("--- slide 2 ---\nSecond in order"), "{deck}");
        let nb = run(&root, json!({"path": "nb.ipynb"})).await.result.output;
        assert_eq!(nb, "    1→--- cell 1 (code) ---\n    2→1+1\n    3→--- output ---\n    4→2");
        let pages = run(&root, json!({"path": "notes.docx", "pages": "1"})).await.result;
        assert!(pages.is_error && pages.output.contains("text is read with offset and limit"), "{}", pages.output);
        let text_pages = run(&root, json!({"path": "nb.ipynb", "pages": "1"})).await.result;
        assert!(text_pages.is_error, "{}", text_pages.output);
    }

    #[tokio::test]
    async fn a_damaged_or_oversized_document_is_a_readable_error() {
        let root = TempDir::new("read-damaged");
        root.write("broken.docx", b"PK\x03\x04 this is not a real zip");
        root.write("broken.pdf", b"%PDF-1.7\n1 0 obj << /Type /Catalog");
        root.write("old.doc", b"\xd0\xcf\x11\xe0\0\0\0");
        std::fs::File::create(root.path().join("huge.pdf")).unwrap().set_len(crate::documents::MAX_DOCUMENT_BYTES + 1).unwrap();
        for (path, message) in [
            ("broken.docx", "Couldn't read broken.docx: it isn't a .docx file Marv can open"),
            ("broken.pdf", "Couldn't read broken.pdf: it isn't a PDF Marv can read"),
            ("huge.pdf", "huge.pdf is 50 MB; Marv reads documents up to 50 MB."),
        ] {
            let out = run(&root, json!({ "path": path })).await.result;
            assert!(out.is_error && out.output.starts_with(message), "{path}: {}", out.output);
        }
        let old = run(&root, json!({"path": "old.doc"})).await.result;
        assert!(!old.is_error && old.output.contains("old binary Office file") && old.output.contains("--convert-to docx"));
        let text = run(&root, json!({"path": "old.doc", "pages": "1"})).await.result;
        assert!(text.is_error && text.output.contains("pages works only for PDFs"), "{}", text.output);
    }
}
