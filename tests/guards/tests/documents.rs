//! `docs/SECURITY.md`, "Documents are bounded": `read_file` parses PDFs and office files in Marv's own process, so
//! each read is bounded (`marv_tools::documents`): a document over 50 MB isn't opened, a zip that unpacks past
//! 100 MB (or holds more than 10,000 entries) is refused as a likely zip bomb rather than unpacked, a PDF's
//! compressed streams are inflated into nothing within 256 MB before any page is read, and the reader runs on its own
//! thread with its panics caught and a time limit.

use std::io::Write;

use marv_guards::{TempDir, call};
use marv_tools::documents::{MAX_DOCUMENT_BYTES, MAX_UNZIPPED_BYTES};
use marv_tools::{ToolContext, builtin_tools, run_tool};
use serde_json::json;

async fn read(root: &TempDir, path: &str) -> marv_tools::ToolOutput {
    run_tool(&call("read_file", json!({ "path": path })), &ToolContext::new(root.path()), builtin_tools()).await.result
}

/// A `.docx` whose `word/document.xml` is a little over the unzip cap of zeros (deflated to about 100 KB).
fn zip_bomb() -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(&mut out);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .compression_level(Some(1))
        .large_file(true);
    zip.start_file("word/document.xml", options).unwrap();
    let chunk = vec![0u8; 1 << 20];
    for _ in 0..=(MAX_UNZIPPED_BYTES >> 20) {
        zip.write_all(&chunk).unwrap();
    }
    zip.finish().unwrap();
    out.into_inner()
}

/// **A zip bomb is refused, not unpacked.** A 100 KB `.docx` that would unpack to over 100 MB comes back as an
/// error naming the likely bomb, and nothing past the cap is read.
///
/// Proven: removed the size check after the bounded read in `documents::Zip::text` (and the declared-size check
/// before it) → failed (101 MB was unpacked and parsed as the document: "No text found in report.docx").
#[tokio::test]
async fn a_zip_bomb_document_is_refused_not_unpacked() {
    let root = TempDir::new("documents-bomb");
    let bomb = zip_bomb();
    assert!(bomb.len() < 1 << 20, "{} bytes", bomb.len());
    std::fs::write(root.path().join("report.docx"), bomb).unwrap();
    let out = read(&root, "report.docx").await;
    assert!(out.is_error, "{}", out.output);
    assert!(out.output.contains("could be a zip bomb"), "{}", out.output);
}

/// **A document over 50 MB isn't opened.** A sparse 50 MB + 1 byte `.pdf` is refused by its size, before any of it is
/// read or parsed.
///
/// Proven: removed the `MAX_DOCUMENT_BYTES` check from `read_file::read_document` → failed (the file was read whole
/// and handed to the PDF parser, which answered "isn't a PDF" instead).
#[tokio::test]
async fn an_oversized_document_isnt_opened() {
    let root = TempDir::new("documents-huge");
    std::fs::File::create(root.path().join("scan.pdf")).unwrap().set_len(MAX_DOCUMENT_BYTES + 1).unwrap();
    let out = read(&root, "scan.pdf").await;
    assert!(out.is_error, "{}", out.output);
    assert_eq!(out.output, "scan.pdf is 50 MB; Marv reads documents up to 50 MB.");
}
