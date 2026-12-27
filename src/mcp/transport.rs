//! Transport seam for MCP JSON-RPC messages.
//!
//! Stdio is implemented in [`super::stdio`]; streamable HTTP (ticket 155) can
//! implement the same seam by running a background POST/SSE driver behind the
//! non-blocking send queue and the receive channel. `send` is synchronous so a
//! dropped in-flight request can still enqueue `notifications/cancelled`.

use async_trait::async_trait;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TransportError(pub String);

impl TransportError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

#[async_trait]
pub trait McpTransport: Send + Sync {
    /// Enqueues one JSON-RPC message for delivery to the server.
    fn send(&self, message: Value) -> Result<(), TransportError>;

    /// Returns the next server message, or `None` at end of stream.
    async fn recv(&self) -> Result<Option<Value>, TransportError>;

    /// Best-effort teardown of the underlying connection/process.
    fn close(&self);
}
