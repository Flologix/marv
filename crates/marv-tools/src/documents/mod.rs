//! Documents for `read_file` (#309): the text of a PDF, a Word, Excel or PowerPoint file, an OpenDocument file or a
//! Jupyter notebook, which a plain read showed as "Binary file, not shown".
//!
//! - Two shapes. Paged formats (PDF pages, `.pptx`/`.odp` slides) come back as `--- page N ---` sections chosen with
//!   `pages: "1-5"` ([`parse_pages`]) and cut at [`MAX_PAGED_CHARS`]; the rest is flowing text (`.docx`, `.xlsx`,
//!   `.odt`, `.ods`, `.ipynb`) that `read_file::render` numbers and pages with offset/limit like any file.
//! - Documents are hostile input parsed in Marv's own process, so every read is bounded: at most
//!   [`MAX_DOCUMENT_BYTES`] on disk, [`MAX_ZIP_ENTRIES`] and [`MAX_UNZIPPED_BYTES`] for a zip (a zip bomb is refused,
//!   not unpacked), [`MAX_TEXT_CHARS`] of text, and [`run_bounded`]: its own thread with a large stack, a panic caught
//!   and kept quiet (the TUI's panic hook would otherwise restore the terminal under the running TUI), and a time
//!   limit. What it can't bound: a reader stuck in a loop keeps its thread busy after the time limit answers, and a
//!   stack overflow still ends the process (the 64 MB stack makes that need a pathological file; lopdf caps nesting).
//!   The other way, a separate process like the web reader's `__html-convert`, is the fallback if that's ever hit.
//! - Provenance doesn't change: a document in the project is the project's text, as any file read is.
//! - Not yet: a PDF's pages as images for a vision model (#175). A page with no text (a scan) says so; that's where
//!   page images would plug in ([`pdf::NO_TEXT_NOTE`]).

pub mod notebook;
pub mod odf;
pub mod office;
pub mod pdf;
pub(crate) mod xml;

use std::cell::Cell;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

/// A bigger file isn't opened at all.
pub const MAX_DOCUMENT_BYTES: u64 = 50 * 1024 * 1024;
/// A zip with more entries than this isn't opened (a real .xlsx has a few dozen).
pub const MAX_ZIP_ENTRIES: usize = 10_000;
/// Everything read out of one zip, together: more and it's refused as a likely zip bomb.
pub const MAX_UNZIPPED_BYTES: u64 = 100 * 1024 * 1024;
/// Text extracted from one flowing document; past it the rest is cut with a note.
pub const MAX_TEXT_CHARS: usize = 2_000_000;
/// One read of a paged document: pages are shown until this many characters.
pub const MAX_PAGED_CHARS: usize = 40_000;
/// Pages one read goes through at most, whatever `pages` says.
pub const MAX_PAGES_PER_READ: usize = 100;
/// A spreadsheet's rows and columns shown per sheet.
pub const MAX_ROWS: usize = 5_000;
pub const MAX_COLUMNS: usize = 500;
/// Past this a PDF read stops between pages and says where; [`HARD_LIMIT`] answers even if a page never ends.
pub const SOFT_LIMIT: Duration = Duration::from_secs(20);
pub const HARD_LIMIT: Duration = Duration::from_secs(30);
/// The reading thread's stack: recursive parsers on nested input need more than a default thread's 2 MB.
const STACK_BYTES: usize = 64 * 1024 * 1024;

/// A document format `read_file` reads as text, by extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Pdf,
    Docx,
    Xlsx,
    Pptx,
    Odt,
    Ods,
    Odp,
    Ipynb,
}

impl Kind {
    pub fn of(path: &Path) -> Option<Kind> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        Some(match ext.as_str() {
            "pdf" => Kind::Pdf,
            "docx" | "docm" => Kind::Docx,
            "xlsx" | "xlsm" => Kind::Xlsx,
            "pptx" | "pptm" => Kind::Pptx,
            "odt" => Kind::Odt,
            "ods" => Kind::Ods,
            "odp" => Kind::Odp,
            "ipynb" => Kind::Ipynb,
            _ => return None,
        })
    }

    /// Read with `pages` (pages or slides), not offset/limit.
    pub fn is_paged(self) -> bool {
        matches!(self, Kind::Pdf | Kind::Pptx | Kind::Odp)
    }
}

/// The older binary Office formats, which only get a pointer to a converter.
pub fn legacy_office_hint(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "doc" => "docx",
        "xls" => "xlsx",
        "ppt" => "pptx",
        _ => return None,
    })
}

/// A paged document's chosen pages (or slides): `texts` holds the first of `selection`'s pages, in order (a PDF
/// read stops early once it has enough).
#[derive(Debug, Default)]
pub struct Paged {
    pub unit: &'static str,
    pub total: usize,
    pub selection: Vec<u32>,
    pub texts: Vec<String>,
    /// `pages` was given (otherwise the read started at page 1 and may go on to the end).
    pub explicit: bool,
    /// The read stopped at [`SOFT_LIMIT`] before the selection's end.
    pub timed_out: bool,
}

#[derive(Debug)]
pub enum Extracted {
    Paged(Paged),
    Flowing(String),
}

/// Reads `bytes` as `kind`. Runs inside [`run_bounded`]; `deadline` is when a long read should stop between pages.
pub fn extract(kind: Kind, bytes: &[u8], pages: Option<&str>, deadline: Instant) -> Result<Extracted, String> {
    let spec = pages.map(parse_pages).transpose()?;
    Ok(match kind {
        Kind::Pdf => Extracted::Paged(pdf::extract(bytes, spec.as_deref(), deadline)?),
        Kind::Pptx => Extracted::Paged(paged("slide", office::pptx_slides(&mut Zip::open(bytes, "a .pptx")?)?, spec)?),
        Kind::Odp => Extracted::Paged(paged("slide", odf::slides(&mut Zip::open(bytes, "an .odp")?)?, spec)?),
        Kind::Docx => Extracted::Flowing(office::docx_text(&mut Zip::open(bytes, "a .docx")?)?),
        Kind::Xlsx => Extracted::Flowing(office::xlsx_text(&mut Zip::open(bytes, "an .xlsx")?)?),
        Kind::Odt => Extracted::Flowing(odf::text(&mut Zip::open(bytes, "an .odt")?)?),
        Kind::Ods => Extracted::Flowing(odf::sheets(&mut Zip::open(bytes, "an .ods")?)?),
        Kind::Ipynb => Extracted::Flowing(notebook::text(bytes)?),
    })
}

/// Slides already read whole: the selection's.
fn paged(unit: &'static str, all: Vec<String>, spec: Option<Vec<(u32, Option<u32>)>>) -> Result<Paged, String> {
    let selection = select(spec.as_deref(), all.len(), unit)?;
    let texts = selection.iter().map(|&n| all[n as usize - 1].clone()).collect();
    Ok(Paged { unit, total: all.len(), selection, texts, explicit: spec.is_some(), timed_out: false })
}

/// `"1-5"`, `"3"`, `"1-3,7"`, `"10-"` (to the end): ranges of 1-based pages, in the order given.
pub fn parse_pages(text: &str) -> Result<Vec<(u32, Option<u32>)>, String> {
    let bad = || format!("\"{text}\" isn't a page range; write it like \"3\", \"1-5\" or \"1-3,7\".");
    let number = |s: &str| s.trim().parse::<u32>().ok().filter(|&n| n >= 1);
    let mut ranges = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        let range = match part.split_once('-') {
            None => number(part).map(|n| (n, Some(n))),
            Some((a, b)) if b.trim().is_empty() => number(a).map(|a| (a, None)),
            Some((a, b)) => number(a).zip(number(b)).filter(|(a, b)| a <= b).map(|(a, b)| (a, Some(b))),
        };
        ranges.push(range.ok_or_else(bad)?);
    }
    Ok(ranges)
}

/// The pages a read goes through: the spec's (each once, past the end dropped), or from page 1; at most
/// [`MAX_PAGES_PER_READ`].
pub fn select(spec: Option<&[(u32, Option<u32>)]>, total: usize, unit: &str) -> Result<Vec<u32>, String> {
    let total32 = u32::try_from(total).unwrap_or(u32::MAX);
    if total == 0 {
        return Err(format!("it has no {unit}s."));
    }
    let Some(spec) = spec else {
        return Ok((1..=total32.min(MAX_PAGES_PER_READ as u32)).collect());
    };
    let mut chosen = Vec::new();
    'ranges: for &(start, end) in spec {
        for n in start..=end.unwrap_or(total32).min(total32) {
            if !chosen.contains(&n) {
                chosen.push(n);
            }
            if chosen.len() >= MAX_PAGES_PER_READ {
                break 'ranges;
            }
        }
    }
    if chosen.is_empty() {
        return Err(format!("it has only {total} {unit}{}.", if total == 1 { "" } else { "s" }));
    }
    Ok(chosen)
}

/// `1-3, 7`: pages written short.
pub fn compact(pages: &[u32]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < pages.len() {
        let mut j = i;
        while j + 1 < pages.len() && pages[j + 1] == pages[j] + 1 {
            j += 1;
        }
        parts.push(if i == j { pages[i].to_string() } else { format!("{}-{}", pages[i], pages[j]) });
        i = j + 1;
    }
    parts.join(",")
}

/// `page 3`, `pages 1-3,7`.
fn pages_named(unit: &str, pages: &[u32]) -> String {
    format!("{unit}{} {}", if pages.len() == 1 { "" } else { "s" }, compact(pages))
}

/// What the model reads of a paged document, and its summary.
pub fn render_paged(p: &Paged, shown: &str) -> (String, String) {
    let unit = p.unit;
    let label = |n: u32| format!("--- {unit} {n} ---");
    let blank = p.texts.iter().all(|t| t.trim().is_empty());
    if blank && unit == "page" {
        let read = &p.selection[..p.texts.len()];
        let body = format!("No text found on {} of {shown} ({} pages). {}", pages_named(unit, read), p.total, pdf::NO_TEXT_NOTE);
        return (body, "no text".into());
    }
    let mut out = String::new();
    let mut chars = 0;
    let mut done: Vec<u32> = Vec::new();
    let mut cut_note = String::new();
    for (n, text) in p.selection.iter().zip(&p.texts) {
        let text = text.trim();
        let text = if text.is_empty() { format!("(no text on this {unit})") } else { text.to_string() };
        let len = text.chars().count();
        if chars + len > MAX_PAGED_CHARS && !done.is_empty() {
            break;
        }
        let text = if len > MAX_PAGED_CHARS {
            let head: String = text.chars().take(MAX_PAGED_CHARS).collect();
            cut_note = format!(" {unit} {n} was cut at {MAX_PAGED_CHARS} of its {len} characters.");
            head
        } else {
            text
        };
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&label(*n));
        out.push('\n');
        out.push_str(&text);
        chars += len;
        done.push(*n);
    }
    let mut rest: Vec<u32> = p.selection[done.len()..].to_vec();
    if !p.explicit {
        let last = p.selection.last().copied().unwrap_or(0);
        rest.extend(last + 1..=u32::try_from(p.total).unwrap_or(u32::MAX));
    }
    let complete = rest.is_empty() && done.len() == p.total;
    let summary = if complete {
        format!("{} {unit}{}", p.total, if p.total == 1 { "" } else { "s" })
    } else {
        format!("{} of {}", pages_named(unit, &done), p.total)
    };
    if complete && cut_note.is_empty() {
        return (out, summary);
    }
    let mut note = format!("(Showing {} of {}.{cut_note}", pages_named(unit, &done), p.total);
    if p.timed_out && !rest.is_empty() {
        note.push_str(" The rest took too long to read in one go.");
    }
    if !rest.is_empty() {
        let next = &rest[..rest.len().min(20)];
        note.push_str(&format!(" Use pages: \"{}\" to read more.", compact(next)));
    }
    note.push(')');
    (format!("{out}\n\n{note}"), summary)
}

/// A zip (docx, xlsx, pptx and OpenDocument files are zips of XML) read within [`MAX_ZIP_ENTRIES`] and
/// [`MAX_UNZIPPED_BYTES`] in all, whatever the entries claim their size is.
pub struct Zip<'a> {
    archive: zip::ZipArchive<std::io::Cursor<&'a [u8]>>,
    left: u64,
    budget: u64,
    what: &'static str,
}

impl<'a> Zip<'a> {
    /// `what` names the format in errors: "a .docx".
    pub fn open(bytes: &'a [u8], what: &'static str) -> Result<Self, String> {
        Self::within(bytes, what, MAX_UNZIPPED_BYTES)
    }

    fn within(bytes: &'a [u8], what: &'static str, budget: u64) -> Result<Self, String> {
        let archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
            .map_err(|_| format!("it isn't {what} file Marv can open (not a zip archive: damaged, or password-protected)."))?;
        if archive.len() > MAX_ZIP_ENTRIES {
            return Err(format!(
                "it holds {} files inside, more than the {MAX_ZIP_ENTRIES} Marv opens (it could be a zip bomb).",
                archive.len()
            ));
        }
        Ok(Self { archive, left: budget, budget, what })
    }

    pub fn names(&self) -> Vec<String> {
        self.archive.file_names().filter_map(|n| n.ok().map(|n| n.into_owned())).collect()
    }

    /// An entry as text, `None` if there's no such entry.
    pub fn text(&mut self, name: &str) -> Result<Option<String>, String> {
        let budget = self.budget;
        let bomb = || format!("it unpacks to more than {} MB, so Marv didn't open it (it could be a zip bomb).", budget >> 20);
        let what = self.what;
        let mut entry = match self.archive.by_name(name) {
            Ok(entry) => entry,
            Err(zip::result::ZipError::FileNotFound) => return Ok(None),
            Err(e) => return Err(format!("{name} inside it can't be read ({e}); {what} file that's damaged?")),
        };
        if entry.size() > self.left {
            return Err(bomb());
        }
        let mut bytes = Vec::new();
        (&mut entry)
            .take(self.left + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("{name} inside it can't be read ({e}); {what} file that's damaged?"))?;
        if bytes.len() as u64 > self.left {
            return Err(bomb());
        }
        self.left -= bytes.len() as u64;
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// An entry that must be there.
    pub fn required(&mut self, name: &str) -> Result<String, String> {
        let what = self.what;
        self.text(name)?.ok_or_else(|| format!("{name} is missing inside it; is it really {what} file?"))
    }
}

/// Text pushed up to [`MAX_TEXT_CHARS`]; past it, [`Capped::finish`] says the rest was cut.
#[derive(Default)]
pub struct Capped {
    text: String,
    chars: usize,
    full: bool,
}

impl Capped {
    pub fn push(&mut self, s: &str) {
        if self.full {
            return;
        }
        let n = s.chars().count();
        if self.chars + n > MAX_TEXT_CHARS {
            self.text.extend(s.chars().take(MAX_TEXT_CHARS - self.chars));
            self.full = true;
            return;
        }
        self.chars += n;
        self.text.push_str(s);
    }
    pub fn line(&mut self, s: &str) {
        self.push(s);
        self.push("\n");
    }
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
    pub fn is_full(&self) -> bool {
        self.full
    }
    pub fn finish(mut self) -> String {
        if self.full {
            self.text
                .push_str(&format!("\n\n(The rest was cut: the document's text is longer than {MAX_TEXT_CHARS} characters.)"));
        }
        self.text
    }
}

thread_local! {
    /// Set on the reading thread: a panic there is an answer, not something to print.
    static QUIET: Cell<bool> = const { Cell::new(false) };
    /// Where the last quiet panic on this thread happened.
    static PANICKED_AT: Cell<Option<String>> = const { Cell::new(None) };
}

/// Wraps the process's panic hook once, at the first document read or tool call (after the TUI installed its own), so a
/// caught panic neither prints nor runs the TUI's hook, which would leave the terminal under a running TUI.
fn quiet_caught_panics() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if QUIET.with(Cell::get) {
                PANICKED_AT.with(|at| at.set(info.location().map(|l| format!("{}:{}", l.file(), l.line()))));
            } else {
                previous(info);
            }
        }));
    });
}

/// Runs `work`, catching a panic in it quietly: Err is where it happened (`file:line`). Never the panic's message,
/// which can quote the text being worked on (a page's, a server's) and would pass it off as Marv's own words.
pub(crate) async fn catch_panic<T>(work: impl Future<Output = T>) -> Result<T, String> {
    quiet_caught_panics();
    let mut work = std::pin::pin!(work);
    std::future::poll_fn(move |cx| {
        // Per poll: the task may move to another thread between two.
        let before = QUIET.with(|q| q.replace(true));
        let polled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work.as_mut().poll(cx)));
        QUIET.with(|q| q.set(before));
        match polled {
            Ok(poll) => poll.map(Ok),
            Err(_) => std::task::Poll::Ready(Err(PANICKED_AT.with(Cell::take).unwrap_or_else(|| "unknown".into()))),
        }
    })
    .await
}

/// Runs `work` on its own thread (big stack, panics caught and quiet) and waits at most [`HARD_LIMIT`]. `work`
/// gets the [`SOFT_LIMIT`] deadline.
pub async fn run_bounded<T: Send + 'static>(
    work: impl FnOnce(Instant) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    quiet_caught_panics();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let deadline = Instant::now() + SOFT_LIMIT;
    std::thread::Builder::new()
        .name("marv-document".into())
        .stack_size(STACK_BYTES)
        .spawn(move || {
            QUIET.with(|q| q.set(true));
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(deadline))).unwrap_or_else(|_| {
                Err("the reader failed on it: the file looks damaged, or uses something Marv's reader can't handle.".into())
            });
            let _ = tx.send(out);
        })
        .map_err(|e| format!("couldn't start reading it ({e})."))?;
    match tokio::time::timeout(HARD_LIMIT, rx).await {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => Err("the reader stopped without an answer.".into()),
        Err(_) => Err(format!("reading it took longer than {} seconds, so Marv gave up.", HARD_LIMIT.as_secs())),
    }
}

#[cfg(test)]
pub(crate) mod test_zip {
    use std::io::Write;

    /// A zip of `(name, contents)`, deflated, as an office file is.
    pub fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(&mut out);
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, contents) in files {
            zip.start_file(*name, options).unwrap();
            zip.write_all(contents.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        out.into_inner()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_page_ranges() {
        assert_eq!(parse_pages("3").unwrap(), [(3, Some(3))]);
        assert_eq!(parse_pages("1-5").unwrap(), [(1, Some(5))]);
        assert_eq!(parse_pages(" 1-3, 7 ").unwrap(), [(1, Some(3)), (7, Some(7))]);
        assert_eq!(parse_pages("10-").unwrap(), [(10, None)]);
        for bad in ["", "0", "5-2", "a", "1-b", "1,,2", "-3", "1-2-3"] {
            assert!(parse_pages(bad).unwrap_err().contains("isn't a page range"), "{bad}");
        }
    }

    #[test]
    fn selects_pages_within_the_document() {
        assert_eq!(select(Some(&parse_pages("2-4,3,9").unwrap()), 5, "page").unwrap(), [2, 3, 4]);
        assert_eq!(select(Some(&parse_pages("4-").unwrap()), 6, "page").unwrap(), [4, 5, 6]);
        assert_eq!(select(None, 3, "page").unwrap(), [1, 2, 3]);
        assert_eq!(select(None, 500, "page").unwrap().len(), MAX_PAGES_PER_READ);
        assert_eq!(select(Some(&parse_pages("1-100000").unwrap()), 100_000, "page").unwrap().len(), MAX_PAGES_PER_READ);
        assert_eq!(select(Some(&parse_pages("9").unwrap()), 2, "page").unwrap_err(), "it has only 2 pages.");
        assert_eq!(compact(&[1, 2, 3, 7, 9, 10]), "1-3,7,9-10");
    }

    #[test]
    fn a_paged_read_stops_at_the_cap_and_says_how_to_go_on() {
        let page = "word ".repeat(MAX_PAGED_CHARS / 5 / 3); // a third of the cap each
        let p = Paged {
            unit: "page",
            total: 10,
            selection: (1..=10).collect(),
            texts: vec![page.clone(); 10],
            explicit: false,
            timed_out: false,
        };
        let (out, summary) = render_paged(&p, "a.pdf");
        assert!(out.starts_with("--- page 1 ---\n"));
        assert!(out.contains("--- page 3 ---") && !out.contains("--- page 4 ---"), "{out}");
        assert!(out.ends_with("(Showing pages 1-3 of 10. Use pages: \"4-10\" to read more.)"), "{out}");
        assert_eq!(summary, "pages 1-3 of 10");

        let one = Paged { unit: "slide", total: 2, selection: vec![1, 2], texts: vec!["a".into(), "".into()], ..p };
        assert_eq!(
            render_paged(&one, "d.pptx"),
            ("--- slide 1 ---\na\n\n--- slide 2 ---\n(no text on this slide)".into(), "2 slides".into())
        );
    }

    #[test]
    fn a_page_longer_than_the_cap_is_cut_with_a_note() {
        let p = Paged {
            unit: "page",
            total: 1,
            selection: vec![1],
            texts: vec!["x".repeat(MAX_PAGED_CHARS + 10)],
            explicit: true,
            timed_out: false,
        };
        let (out, _) = render_paged(&p, "a.pdf");
        assert!(out.ends_with(&format!("page 1 was cut at {MAX_PAGED_CHARS} of its {} characters.)", MAX_PAGED_CHARS + 10)));
    }

    #[test]
    fn a_zip_bomb_is_refused_not_unpacked() {
        // The same check at a smaller budget (the real one is 100 MB): 3 MB of zeros deflate to a few KB.
        let zeros = "\0".repeat(3 << 20);
        let bytes = test_zip::zip_of(&[("word/document.xml", &zeros), ("b.xml", "<b/>")]);
        assert!(bytes.len() < 64 << 10);
        let err = Zip::within(&bytes, "a .docx", 2 << 20).unwrap().text("word/document.xml").unwrap_err();
        assert_eq!(err, "it unpacks to more than 2 MB, so Marv didn't open it (it could be a zip bomb).");
        // What one entry used counts against the next.
        let mut zip = Zip::within(&bytes, "a .docx", 4 << 20).unwrap();
        zip.text("word/document.xml").unwrap();
        assert!(zip.text("word/document.xml").unwrap_err().contains("zip bomb"));
        assert_eq!(zip.text("b.xml").unwrap().as_deref(), Some("<b/>"));
    }

    #[test]
    fn a_zip_with_too_many_entries_is_refused() {
        let names: Vec<String> = (0..=MAX_ZIP_ENTRIES).map(|i| format!("f{i}")).collect();
        let files: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "")).collect();
        let err = Zip::open(&test_zip::zip_of(&files), "a .docx").err().unwrap();
        assert!(err.contains("could be a zip bomb"), "{err}");
    }

    #[test]
    fn capped_text_says_it_was_cut() {
        let mut c = Capped::default();
        c.push(&"a".repeat(MAX_TEXT_CHARS - 1));
        c.line("bcd");
        assert!(c.is_full());
        let text = c.finish();
        assert!(text.starts_with(&format!("{}b\n\n(The rest was cut", "a".repeat(MAX_TEXT_CHARS - 1))));
    }

    #[tokio::test]
    async fn a_panicking_reader_is_an_error_and_a_slow_one_is_waited_on_only_so_long() {
        let err = run_bounded::<()>(|_| panic!("boom")).await.unwrap_err();
        assert!(err.contains("the reader failed on it"), "{err}");
        // The deadline handed to the work is the soft limit, ahead of the hard one.
        let left = run_bounded(|deadline| Ok(deadline.saturating_duration_since(Instant::now()))).await.unwrap();
        assert!(left <= SOFT_LIMIT && left > SOFT_LIMIT - Duration::from_secs(5));
    }
}
