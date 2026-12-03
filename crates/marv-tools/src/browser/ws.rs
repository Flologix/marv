//! The smallest WebSocket client the browser tool needs (RFC 6455): the opening handshake, masked text frames out,
//! text frames in (fragmented or not), pings answered, a close ends it.
//!
//! Written here rather than pulling in a WebSocket crate: the only peer is Marv's own sandboxed Chromium, reached
//! through the relay's private Unix socket, so TLS, extensions and subprotocols never come up, and the whole thing is
//! a page of code. For the same reason the server's `Sec-WebSocket-Accept` isn't checked (that check stops a
//! non-WebSocket server from being fooled; here the other end is ours) and the masking key is cheap pseudo-random
//! rather than from the OS (masking defends proxies' caches, and there's no proxy on a Unix socket).

use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The largest message read (a full-page screenshot comes as base64 in one message).
pub const MAX_MESSAGE: usize = 64 * 1024 * 1024;
/// The longest handshake response read.
const MAX_HEAD: usize = 16 * 1024;

const OP_CONTINUATION: u8 = 0x0;
pub const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
pub const OP_PONG: u8 = 0xA;

fn io_err(text: impl Into<String>) -> std::io::Error {
    std::io::Error::other(text.into())
}

/// Four bytes that change every call (xorshift over the time and a counter): see the module doc for why that's enough.
fn mask_key() -> [u8; 4] {
    static STATE: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    let mut x = STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed) ^ now ^ 0xD1B5_4A32_D192_ED03;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    (x as u32).to_le_bytes()
}

/// Sends the opening handshake for `path` on `stream` and reads the answer up to its blank line. `host` is what the
/// `Host` header says (Chromium only takes an IP address or `localhost` there).
pub async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, host: &str, path: &str) -> std::io::Result<()> {
    let mut key = [0u8; 16];
    key[..4].copy_from_slice(&mask_key());
    key[4..8].copy_from_slice(&mask_key());
    key[8..12].copy_from_slice(&mask_key());
    key[12..].copy_from_slice(&mask_key());
    let key = base64::engine::general_purpose::STANDARD.encode(key);
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    // One byte at a time: whatever follows the blank line is the first frame, and must stay in the stream.
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await? == 0 {
            return Err(io_err("the browser closed the connection during the handshake"));
        }
        head.push(byte[0]);
        if head.len() > MAX_HEAD {
            return Err(io_err("the browser's handshake answer is too long"));
        }
    }
    let status = String::from_utf8_lossy(&head);
    let first = status.lines().next().unwrap_or_default();
    if first.split_whitespace().nth(1) != Some("101") {
        return Err(io_err(format!("the browser refused the connection: {}", marv_core::printable(first))));
    }
    Ok(())
}

/// Writes one masked frame.
pub async fn write_frame<W: AsyncWrite + Unpin>(out: &mut W, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | opcode);
    match payload.len() {
        n if n < 126 => frame.push(0x80 | n as u8),
        n if n <= usize::from(u16::MAX) => {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    let key = mask_key();
    frame.extend_from_slice(&key);
    frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ key[i % 4]));
    out.write_all(&frame).await?;
    out.flush().await
}

/// What [`read_message`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Incoming {
    Text(String),
    /// A ping: answer it with a pong carrying these bytes.
    Ping(Vec<u8>),
    /// The other end closed (or the stream ended).
    Closed,
}

/// Reads frames until a whole message (or a ping, or the end). Frames from a server aren't masked; one that is is
/// unmasked anyway. Binary messages are skipped (Chromium sends none).
pub async fn read_message<R: AsyncRead + Unpin>(input: &mut R) -> std::io::Result<Incoming> {
    let mut message: Vec<u8> = Vec::new();
    let mut in_message = false;
    loop {
        let mut head = [0u8; 2];
        match input.read_exact(&mut head).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(Incoming::Closed),
            Err(e) => return Err(e),
        }
        let fin = head[0] & 0x80 != 0;
        let opcode = head[0] & 0x0F;
        let masked = head[1] & 0x80 != 0;
        let len = match head[1] & 0x7F {
            126 => {
                let mut b = [0u8; 2];
                input.read_exact(&mut b).await?;
                u64::from(u16::from_be_bytes(b))
            }
            127 => {
                let mut b = [0u8; 8];
                input.read_exact(&mut b).await?;
                u64::from_be_bytes(b)
            }
            n => u64::from(n),
        };
        if len as usize > MAX_MESSAGE || message.len() + len as usize > MAX_MESSAGE {
            return Err(io_err("a message from the browser is too large"));
        }
        let mut key = [0u8; 4];
        if masked {
            input.read_exact(&mut key).await?;
        }
        let mut payload = vec![0u8; len as usize];
        input.read_exact(&mut payload).await?;
        if masked {
            payload.iter_mut().enumerate().for_each(|(i, b)| *b ^= key[i % 4]);
        }
        match opcode {
            OP_PING => return Ok(Incoming::Ping(payload)),
            OP_PONG => continue,
            OP_CLOSE => return Ok(Incoming::Closed),
            OP_TEXT | OP_BINARY if !in_message => {
                message = payload;
                in_message = true;
                if fin {
                    if opcode == OP_BINARY {
                        (message, in_message) = (Vec::new(), false);
                        continue;
                    }
                    return Ok(Incoming::Text(String::from_utf8_lossy(&message).into_owned()));
                }
            }
            OP_CONTINUATION if in_message => {
                message.extend_from_slice(&payload);
                if fin {
                    return Ok(Incoming::Text(String::from_utf8_lossy(&message).into_owned()));
                }
            }
            _ => return Err(io_err(format!("the browser sent an unexpected frame (opcode {opcode})"))),
        }
    }
}

/// Server side, for the tests' fake browser: reads the handshake, answers 101, then speaks unmasked frames.
#[cfg(test)]
pub mod server {
    use super::*;

    pub async fn accept<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S) -> std::io::Result<String> {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).await? == 0 {
                return Err(io_err("closed"));
            }
            head.push(byte[0]);
        }
        stream.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n").await?;
        Ok(String::from_utf8_lossy(&head).into_owned())
    }

    /// One unmasked text message, split into frames of `chunk` bytes (fragmentation).
    pub async fn send_text<W: AsyncWrite + Unpin>(out: &mut W, text: &str, chunk: usize) -> std::io::Result<()> {
        let bytes = text.as_bytes();
        let parts: Vec<&[u8]> = if bytes.is_empty() { vec![bytes] } else { bytes.chunks(chunk.max(1)).collect() };
        for (i, part) in parts.iter().enumerate() {
            let opcode = if i == 0 { OP_TEXT } else { OP_CONTINUATION };
            let fin = if i + 1 == parts.len() { 0x80 } else { 0 };
            let mut frame = vec![fin | opcode];
            match part.len() {
                n if n < 126 => frame.push(n as u8),
                n if n <= usize::from(u16::MAX) => {
                    frame.push(126);
                    frame.extend_from_slice(&(n as u16).to_be_bytes());
                }
                n => {
                    frame.push(127);
                    frame.extend_from_slice(&(n as u64).to_be_bytes());
                }
            }
            frame.extend_from_slice(part);
            out.write_all(&frame).await?;
        }
        out.flush().await
    }

    pub async fn send_ping<W: AsyncWrite + Unpin>(out: &mut W, payload: &[u8]) -> std::io::Result<()> {
        let mut frame = vec![0x80 | OP_PING, payload.len() as u8];
        frame.extend_from_slice(payload);
        out.write_all(&frame).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_handshake_then_masked_frames_out_and_fragmented_frames_in() {
        let (mut client, mut server) = tokio::io::duplex(1 << 20);
        let serving = tokio::spawn(async move {
            let head = server::accept(&mut server).await.unwrap();
            // The client's frame: masked, so it reads back only through the unmasking.
            let got = read_message(&mut server).await.unwrap();
            let long = "x".repeat(70_000);
            server::send_ping(&mut server, b"hi").await.unwrap();
            server::send_text(&mut server, &format!("{{\"echo\":{}}}", serde_json::json!(got_text(&got))), 7).await.unwrap();
            server::send_text(&mut server, &long, 40_000).await.unwrap();
            head
        });
        handshake(&mut client, "127.0.0.1:9222", "/devtools/browser/abc").await.unwrap();
        write_frame(&mut client, OP_TEXT, b"{\"id\":1}").await.unwrap();
        assert_eq!(read_message(&mut client).await.unwrap(), Incoming::Ping(b"hi".to_vec()));
        assert_eq!(read_message(&mut client).await.unwrap(), Incoming::Text("{\"echo\":\"{\\\"id\\\":1}\"}".into()));
        assert_eq!(read_message(&mut client).await.unwrap(), Incoming::Text("x".repeat(70_000)));
        let head = serving.await.unwrap();
        assert!(head.starts_with("GET /devtools/browser/abc HTTP/1.1\r\nHost: 127.0.0.1:9222\r\n"), "{head}");
        drop(client);
    }

    fn got_text(got: &Incoming) -> String {
        match got {
            Incoming::Text(t) => t.clone(),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_refused_upgrade_is_an_error_and_an_ended_stream_is_closed() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let _ = server.read(&mut buf).await;
            let _ = server.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await;
        });
        let err = handshake(&mut client, "localhost", "/").await.unwrap_err();
        assert!(err.to_string().contains("403"), "{err}");
        let (mut client, server) = tokio::io::duplex(64);
        drop(server);
        assert_eq!(read_message(&mut client).await.unwrap(), Incoming::Closed);
    }
}
