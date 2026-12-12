//! `brokk ctl` client: connects to `$BROKK_SOCK`, frames one JSON request, and
//! decodes the reply. All exit-code mapping lives in the binary; this module
//! only distinguishes "transport failed" from "harness answered".

use std::io;
use std::path::{Path, PathBuf};

use futures::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::UnixStream;
use tokio_util::codec::{Framed, LinesCodec};

use crate::ctl::proto::{Request, Response};
use crate::ctl::server::MAX_LINE_BYTES;

/// Client-side failure. Every variant means "harness unreachable" (exit 3), as
/// opposed to a method error delivered by a reachable harness (exit 1).
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// Could not connect to the socket.
    #[error("cannot connect to {path}: {source}")]
    Connect {
        /// Socket path that was tried.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// The connection failed while sending.
    #[error("transport failure: {0}")]
    Transport(#[from] io::Error),
    /// The connection failed while decoding a reply frame.
    #[error("transport failure: {0}")]
    Codec(#[from] tokio_util::codec::LinesCodecError),
    /// The harness replied with something that is not a valid envelope.
    #[error("invalid response from harness: {0}")]
    Protocol(String),
    /// The connection closed before a reply arrived.
    #[error("harness closed the connection without replying")]
    Closed,
}

/// Sends one request and awaits exactly one reply.
pub async fn call(path: &Path, request: &Request) -> Result<Response, ClientError> {
    let stream = UnixStream::connect(path)
        .await
        .map_err(|source| ClientError::Connect {
            path: path.to_path_buf(),
            source,
        })?;
    let mut framed = Framed::new(stream, LinesCodec::new_with_max_length(MAX_LINE_BYTES));

    let line = serde_json::to_string(request)
        .map_err(|source| ClientError::Protocol(format!("cannot serialize request: {source}")))?;
    framed.send(line).await?;

    let reply = framed.next().await.ok_or(ClientError::Closed)??;
    serde_json::from_str(&reply)
        .map_err(|source| ClientError::Protocol(format!("cannot parse response: {source}")))
}

/// Renders a successful result for a human on stdout.
///
/// The common methods get a short sentence; anything else falls back to
/// compact JSON so `brokk ctl` never hides structured data.
pub fn render_result(method: &str, result: &Value) -> String {
    match method {
        "open_in_browser" => result
            .get("opened")
            .and_then(Value::as_str)
            .map(|target| format!("opened {target}"))
            .unwrap_or_else(|| render_json(result)),
        "notify" => match result.get("notified").and_then(Value::as_bool) {
            Some(true) => "notified".to_string(),
            _ => render_json(result),
        },
        _ => match result {
            Value::String(text) => text.clone(),
            other => render_json(other),
        },
    }
}

fn render_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_open_in_browser_as_a_sentence() {
        assert_eq!(
            render_result(
                "open_in_browser",
                &json!({ "opened": "https://example.com" })
            ),
            "opened https://example.com"
        );
    }

    #[test]
    fn renders_notify_as_notified() {
        assert_eq!(
            render_result("notify", &json!({ "notified": true })),
            "notified"
        );
    }

    #[test]
    fn renders_skill_text_verbatim() {
        assert_eq!(
            render_result("skill", &json!("[brokk skill]\nname: deploy")),
            "[brokk skill]\nname: deploy"
        );
    }

    #[test]
    fn renders_unexpected_shapes_as_json() {
        let value = json!({ "job": "abc", "status": "running" });
        let rendered = render_result("subagent_status", &value);
        let reparsed: Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(reparsed, value);
    }
}
