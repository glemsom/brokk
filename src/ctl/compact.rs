//! `brokk ctl compact` bridge into the running TUI.
//!
//! [`CompactCtl`] wraps the host/skill handler and relays one compact request to
//! the TUI event loop, tagged with the handler's session id so main and
//! subagent sockets compact their own tab. The TUI replies only after applying
//! the compaction's `Done` event, so callers observe the same notice, telemetry,
//! and failure semantics as `/compact`.

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use crate::ctl::methods::{delegate_ctl, CtlError, CtlHandler, CtlResult};

/// A compaction request routed to the tab owning its session.
pub struct CompactRequest {
    pub session_id: String,
    pub reply: oneshot::Sender<Result<String, String>>,
}

/// Forwards `compact` to the TUI request channel.
pub struct CompactCtl<H: CtlHandler> {
    inner: H,
    requests: mpsc::UnboundedSender<CompactRequest>,
    session_id: String,
}

impl<H: CtlHandler> CompactCtl<H> {
    pub fn new(
        inner: H,
        requests: mpsc::UnboundedSender<CompactRequest>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            inner,
            requests,
            session_id: session_id.into(),
        }
    }

    pub fn inner(&self) -> &H {
        &self.inner
    }
}

#[async_trait]
impl<H: CtlHandler> CtlHandler for CompactCtl<H> {
    delegate_ctl!(inner;
        open_in_browser(target: String),
        notify(title: String, body: String),
        subagent_spawn(prompt: String, name: Option<String>),
        subagent_wait(id: String),
        subagent_status(id: String),
        skill(name: String, force: bool),
        mcp_call(server: String, tool: String, arguments: Value),
        mcp_list(server: Option<String>),
        mcp_describe(server: String, tool: Option<String>),
    );

    async fn compact(&self) -> CtlResult<Value> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.requests
            .send(CompactRequest {
                session_id: self.session_id.clone(),
                reply: reply_tx,
            })
            .map_err(|_| CtlError::method("context compaction is not available in this context"))?;
        match reply_rx.await {
            Ok(Ok(notice)) => Ok(json!({ "compacted": true, "notice": notice })),
            Ok(Err(message)) => Err(CtlError::method(message)),
            Err(_) => Err(CtlError::method(
                "the TUI closed before compaction finished",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Inner;

    #[async_trait]
    impl CtlHandler for Inner {
        async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
            Ok(json!({ "opened": target }))
        }

        async fn notify(&self, _title: String, _body: String) -> CtlResult<Value> {
            Ok(json!({ "notified": true }))
        }
    }

    #[tokio::test]
    async fn compact_forwards_the_session_and_delegates_host_methods() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ctl = CompactCtl::new(Inner, tx, "session-1");
        let request = tokio::spawn(async move {
            let request = rx.recv().await.expect("compact request");
            assert_eq!(request.session_id, "session-1");
            request
                .reply
                .send(Ok("last-resort compaction: 9 -> 4 messages".to_string()))
                .unwrap();
        });

        let result = ctl.compact().await.unwrap();

        assert_eq!(
            result,
            json!({ "compacted": true, "notice": "last-resort compaction: 9 -> 4 messages" })
        );
        request.await.unwrap();
        assert_eq!(
            ctl.open_in_browser("https://example.com".to_string())
                .await
                .unwrap(),
            json!({ "opened": "https://example.com" })
        );
    }

    #[tokio::test]
    async fn compact_without_a_live_ui_is_a_method_error() {
        let (tx, rx) = mpsc::unbounded_channel::<CompactRequest>();
        drop(rx);
        let ctl = CompactCtl::new(Inner, tx, "session-1");
        let error = ctl.compact().await.unwrap_err();
        assert!(
            error.to_string().contains("not available in this context"),
            "{error}"
        );
    }
}
