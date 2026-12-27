//! The HTTP client the adapters and the model lists share (marv-rs, not in Marv).
//!
//! A `reqwest::Client` is a connection pool, and opening a connection (DNS, TCP, TLS) costs a few round trips. The
//! session remakes its provider when the model list answers and on `/think`, and makes one for each subagent with its own
//! model; with a client each, all of those opened a new connection to a host one was already open to. Keys and headers go
//! on each request, never on the client, so nothing passes from one provider to another.
//!
//! Ollama has its own client: it sends nothing while the model writes a tool call, so it can't have a read timeout.

use std::sync::LazyLock;
use std::time::Duration;

use futures::{Stream, StreamExt};

/// The shared client (a clone shares its pool).
pub fn shared() -> reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            // Per read, not for the whole reply: keep-alives arrive while the model works.
            .read_timeout(Duration::from_secs(300))
            .build()
            .unwrap_or_default()
    });
    CLIENT.clone()
}

/// How long the rest of a finished reply's body may take before its connection is given up.
const BODY_END: Duration = Duration::from_secs(2);

/// Reads what's left of a reply's body after its last event, in the background. A connection goes back to the pool only
/// once its body was read to the end, and the end often arrives just after `[DONE]`: dropping the body there closed the
/// connection, so every step of a session opened a new one.
pub(crate) fn read_to_end(mut body: impl Stream + Send + Unpin + 'static) {
    tokio::spawn(async move {
        let _ = tokio::time::timeout(BODY_END, async { while body.next().await.is_some() {} }).await;
    });
}
