//! The language server protocol's framing (#187, #322): JSON-RPC 2.0 messages, each behind a `Content-Length` header,
//! over a server's stdin and stdout. Hand-rolled on `serde_json::Value` rather than a crate (the spec,
//! `docs/specs/2026-10-25-lsp-checker.md` §5: the dozen messages Marv sends don't earn `lsp-types`' API churn).
//!
//! A server is the project's own code (a project-local `node_modules/.bin/…`, or one steered by the project's config),
//! so what it sends is read defensively: a header block or a body past [`MAX_MESSAGE`] ends the connection instead of
//! growing a buffer without bound, and a body that isn't JSON ends it too.

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The largest message Marv reads. A workspace symbol search or a big file's diagnostics stay far below it.
pub const MAX_MESSAGE: usize = 64 * 1024 * 1024;
/// The longest header line, and the most header lines, Marv reads before giving up on the stream.
const MAX_HEADER_LINE: usize = 1024;
const MAX_HEADERS: usize = 16;

/// Writes one message with its header.
pub async fn write_message<W: AsyncWrite + Unpin + ?Sized>(writer: &mut W, message: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(message).map_err(std::io::Error::other)?;
    let mut framed = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    framed.extend_from_slice(&body);
    writer.write_all(&framed).await?;
    writer.flush().await
}

/// Reads the next message. `Ok(None)`: the stream ended cleanly between messages. An error: the stream is unusable
/// (cut mid-message, a header Marv can't read, an oversized or non-JSON body).
pub async fn read_message<R: AsyncBufRead + Unpin + ?Sized>(reader: &mut R) -> std::io::Result<Option<Value>> {
    let bad = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, why.to_string());
    let mut length: Option<usize> = None;
    let mut headers = 0;
    loop {
        let mut line = Vec::new();
        let read = (&mut *reader).take(MAX_HEADER_LINE as u64 + 1).read_until(b'\n', &mut line).await?;
        if read == 0 {
            return if headers == 0 && length.is_none() { Ok(None) } else { Err(bad("the stream ended inside a header")) };
        }
        if line.len() > MAX_HEADER_LINE || !line.ends_with(b"\n") {
            return Err(bad("a header line is too long"));
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end_matches(['\r', '\n']);
        if text.is_empty() {
            if headers == 0 {
                // Stray blank lines between messages: skipped.
                continue;
            }
            break;
        }
        headers += 1;
        if headers > MAX_HEADERS {
            return Err(bad("too many header lines"));
        }
        if let Some((name, value)) = text.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse().map_err(|_| bad("an unreadable Content-Length"))?);
        }
    }
    let length = length.ok_or_else(|| bad("a message without Content-Length"))?;
    if length > MAX_MESSAGE {
        return Err(bad("a message over the size limit"));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    serde_json::from_slice(&body).map(Some).map_err(|_| bad("a message that isn't JSON"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn a_message_round_trips_with_its_header() {
        let mut out = Vec::new();
        write_message(&mut out, &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"})).await.unwrap();
        let text = String::from_utf8(out.clone()).unwrap();
        assert!(text.starts_with("Content-Length: "), "{text}");
        assert!(text.contains("\r\n\r\n{"), "{text}");
        let mut reader = BufReader::new(&out[..]);
        assert_eq!(read_message(&mut reader).await.unwrap().unwrap()["method"], "initialize");
        assert!(read_message(&mut reader).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn other_headers_and_their_case_are_accepted() {
        let body = r#"{"id":2,"result":null}"#;
        let raw =
            format!("content-length: {}\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n{body}", body.len());
        let mut reader = BufReader::new(raw.as_bytes());
        assert_eq!(read_message(&mut reader).await.unwrap().unwrap()["id"], 2);
    }

    #[tokio::test]
    async fn a_broken_stream_is_an_error_not_a_hang_or_a_huge_buffer() {
        for raw in [
            "Content-Length: 50\r\n\r\n{\"id\":1}".to_string(),
            format!("Content-Length: {}\r\n\r\n", MAX_MESSAGE + 1),
            "Content-Type: x\r\n\r\n{}".to_string(),
            "Content-Length: 3\r\n\r\nabc".to_string(),
            format!("X-{}: y\r\n", "a".repeat(MAX_HEADER_LINE * 2)),
            "Content-Length: 2\r\n".to_string(),
        ] {
            let mut reader = BufReader::new(raw.as_bytes());
            assert!(read_message(&mut reader).await.is_err(), "{:?}", &raw[..raw.len().min(60)]);
        }
    }
}
