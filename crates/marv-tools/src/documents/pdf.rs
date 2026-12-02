//! PDF text, page by page: `pdf-extract` (MIT) on lopdf (MIT), pure Rust.
//!
//! - Only the pages asked for are extracted, and a read stops once it has [`super::MAX_PAGED_CHARS`] of text or
//!   passes its deadline, so a 900-page PDF costs what its first pages cost (loading the file aside).
//! - Before any page, the compressed content streams are inflated once into nothing, [`MAX_INFLATED_BYTES`] in all:
//!   lopdf inflates a stream whole when a page uses it, and a few KB can claim gigabytes. Images are skipped (a scan
//!   is big and legitimately so; their pixels aren't read).
//! - A password-protected PDF opens if its password is empty (many "protected" PDFs only restrict printing).
//! - A page that makes the extractor panic shows as unreadable; the rest still come back.

use std::io::Read;
use std::time::Instant;

use pdf_extract::{Document, Object, PlainTextOutput};

use super::{MAX_PAGED_CHARS, Paged, select};

/// The content streams of one PDF, inflated, in all.
pub const MAX_INFLATED_BYTES: u64 = 256 * 1024 * 1024;

/// What a page with no text means, for now. Page images for a vision model (#175) would be offered here.
pub const NO_TEXT_NOTE: &str = "It's probably scanned pages (images of text): Marv can't show PDF pages as images or run OCR yet. If the user has a text version, or a tool like `pdftotext`/`ocrmypdf` in the sandbox, use that.";

/// Is this stream flate-compressed and not an image?
fn inflatable(dict: &pdf_extract::Dictionary) -> bool {
    let image = dict.get(b"Subtype").and_then(Object::as_name).is_ok_and(|n| n == b"Image");
    let flate = match dict.get(b"Filter") {
        Ok(Object::Name(n)) => n == b"FlateDecode",
        Ok(Object::Array(filters)) => filters.first().and_then(|f| f.as_name().ok()).is_some_and(|n| n == b"FlateDecode"),
        _ => false,
    };
    flate && !image
}

fn refuse_stream_bombs(doc: &Document, budget: u64) -> Result<(), String> {
    let mut left = budget;
    for object in doc.objects.values() {
        let Object::Stream(stream) = object else { continue };
        if !stream.allows_compression || !inflatable(&stream.dict) {
            continue;
        }
        let mut decoder = flate2::read::ZlibDecoder::new(stream.content.as_slice()).take(left + 1);
        // A broken stream is lopdf's to report when a page uses it.
        let n = std::io::copy(&mut decoder, &mut std::io::sink()).unwrap_or(0);
        if n > left {
            return Err(format!(
                "its compressed contents unpack to more than {} MB, so Marv didn't read it (it could be a decompression bomb).",
                budget >> 20
            ));
        }
        left -= n;
    }
    Ok(())
}

pub fn extract(bytes: &[u8], spec: Option<&[(u32, Option<u32>)]>, deadline: Instant) -> Result<Paged, String> {
    let mut doc = Document::load_mem(bytes).map_err(|e| format!("it isn't a PDF Marv can read ({e})."))?;
    if doc.is_encrypted() && doc.decrypt("").is_err() {
        return Err("it's password-protected, and Marv can't open it without the password.".into());
    }
    refuse_stream_bombs(&doc, MAX_INFLATED_BYTES)?;
    let pages = doc.get_pages();
    let selection = select(spec, pages.len(), "page")?;
    let mut texts = Vec::new();
    let mut chars = 0;
    let mut timed_out = false;
    for &n in &selection {
        if chars >= MAX_PAGED_CHARS {
            break;
        }
        if Instant::now() >= deadline && !texts.is_empty() {
            timed_out = true;
            break;
        }
        let text = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut text = String::new();
            pdf_extract::output_doc_page(&doc, &mut PlainTextOutput::new(&mut text), n).map(|()| text)
        }));
        let text = match text {
            Ok(Ok(text)) => text,
            Ok(Err(e)) => format!("(this page's text couldn't be extracted: {e})"),
            Err(_) => "(this page's text couldn't be extracted: the reader failed on it)".into(),
        };
        chars += text.trim().chars().count();
        texts.push(text);
    }
    Ok(Paged { unit: "page", total: pages.len(), selection, texts, explicit: spec.is_some(), timed_out })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::documents::{parse_pages, render_paged};
    use std::time::Duration;

    /// A PDF with one page per text (Helvetica, one line each), written by hand with a correct xref table.
    pub fn pdf_of(pages: &[&str]) -> Vec<u8> {
        let n = pages.len();
        // 1 catalog, 2 pages, 3 font, then a page and its content per page.
        let mut objects: Vec<String> = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            format!(
                "<< /Type /Pages /Kids [{}] /Count {n} >>",
                (0..n).map(|i| format!("{} 0 R", 4 + 2 * i)).collect::<Vec<_>>().join(" ")
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        ];
        for (i, text) in pages.iter().enumerate() {
            let content = if text.is_empty() { String::new() } else { format!("BT /F1 18 Tf 72 720 Td ({text}) Tj ET") };
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
                5 + 2 * i
            ));
            objects.push(format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len() + 1));
        }
        let mut out = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.push_str(&format!("{} 0 obj\n{body}\nendobj\n", i + 1));
        }
        let xref = out.len();
        out.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1));
        for o in offsets {
            out.push_str(&format!("{o:010} 00000 n \n"));
        }
        out.push_str(&format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1));
        out.into_bytes()
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    #[test]
    fn reads_the_text_of_each_page() {
        let pdf = pdf_of(&["Hello from page one", "Second page here"]);
        let p = extract(&pdf, None, later()).unwrap();
        assert_eq!(p.total, 2);
        let (out, summary) = render_paged(&p, "a.pdf");
        assert_eq!(out, "--- page 1 ---\nHello from page one\n\n--- page 2 ---\nSecond page here");
        assert_eq!(summary, "2 pages");

        let p = extract(&pdf, Some(&parse_pages("2").unwrap()), later()).unwrap();
        let (out, summary) = render_paged(&p, "a.pdf");
        assert_eq!(out, "--- page 2 ---\nSecond page here\n\n(Showing page 2 of 2.)");
        assert_eq!(summary, "page 2 of 2");
        assert_eq!(extract(&pdf, Some(&parse_pages("3-4").unwrap()), later()).unwrap_err(), "it has only 2 pages.");
    }

    #[test]
    fn a_pdf_without_text_says_so() {
        let p = extract(&pdf_of(&["", ""]), None, later()).unwrap();
        let (out, summary) = render_paged(&p, "scan.pdf");
        assert!(out.starts_with("No text found on pages 1-2 of scan.pdf (2 pages). It's probably scanned pages"), "{out}");
        assert_eq!(summary, "no text");
    }

    #[test]
    fn a_read_past_its_deadline_stops_between_pages() {
        let p = extract(&pdf_of(&["one", "two", "three"]), None, Instant::now()).unwrap();
        assert_eq!(p.texts.len(), 1);
        assert!(p.timed_out);
        let (out, _) = render_paged(&p, "a.pdf");
        assert!(out.ends_with("The rest took too long to read in one go. Use pages: \"2-3\" to read more.)"), "{out}");
    }

    #[test]
    fn a_damaged_pdf_is_an_error_not_a_panic() {
        assert!(extract(b"%PDF-1.4\nnothing else", None, later()).unwrap_err().starts_with("it isn't a PDF Marv can read"));
        let mut cut = pdf_of(&["Hello"]);
        cut.truncate(cut.len() / 2);
        let _ = extract(&cut, None, later()); // lopdf may recover or refuse; either way no panic escapes
        assert!(extract(b"", None, later()).is_err());
    }

    #[test]
    fn a_stream_that_inflates_past_the_cap_is_refused() {
        use std::io::Write;
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        let chunk = vec![b' '; 1 << 20];
        for _ in 0..3 {
            z.write_all(&chunk).unwrap();
        }
        let bomb = z.finish().unwrap();
        let mut doc = Document::load_mem(&pdf_of(&["x"])).unwrap();
        let mut dict = pdf_extract::Dictionary::new();
        dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        doc.add_object(pdf_extract::Stream::new(dict, bomb));
        // The real budget is 256 MB; the same check at 2.
        let err = refuse_stream_bombs(&doc, 2 << 20).unwrap_err();
        assert!(err.contains("more than 2 MB") && err.contains("decompression bomb"), "{err}");
        assert!(refuse_stream_bombs(&doc, 4 << 20).is_ok());
    }
}
