//! Streamable-HTTP MCP transport (JSON/SSE responses, session header, host bearer auth).
//! Contract: `docs/architecture/ctl-mcp-prompt.md` — MCP bridge.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures::StreamExt;
use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client, Response, StatusCode};
use serde_json::Value;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;
use url::Url;

use crate::mcp::protocol::MCP_PROTOCOL_VERSION;
use crate::mcp::transport::{McpTransport, TransportError};

const SESSION_HEADER: &str = "mcp-session-id";
const PROTOCOL_HEADER: &str = "mcp-protocol-version";

/// Streamable-HTTP MCP transport client.
///
/// The bearer token (when configured) is resolved once from the host
/// environment at transport construction and only ever lives in a sensitive
/// header value. Errors name the environment variable, never its value.
pub struct HttpTransport {
    client: Client,
    url: Url,
    origin: String,
    bearer_env: Option<String>,
    authorization: Option<HeaderValue>,
    session_id: Arc<Mutex<Option<String>>>,
    protocol_version: Arc<Mutex<Option<String>>>,
    recv_tx: mpsc::UnboundedSender<Result<Option<Value>, TransportError>>,
    recv_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Result<Option<Value>, TransportError>>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    closed: Arc<AtomicBool>,
    initialized_inflight: Arc<AtomicBool>,
    initialized_notify: Arc<Notify>,
}

impl HttpTransport {
    /// Prepares an HTTP transport for `url`, resolving the optional bearer
    /// token named by `bearer_token_env` from the host environment.
    pub fn new(url: &str, bearer_token_env: Option<&str>) -> Result<Arc<Self>, String> {
        let parsed = crate::config::validate_http_url(url)?;
        let origin = redacted_origin(&parsed);

        let authorization = match bearer_token_env {
            Some(variable) => {
                let value = match std::env::var(variable) {
                    Ok(value) => value,
                    Err(std::env::VarError::NotPresent) => {
                        return Err(format!(
                            "environment variable `{variable}` named by bearer_token_env is not set"
                        ));
                    }
                    Err(std::env::VarError::NotUnicode(_)) => {
                        return Err(format!(
                            "environment variable `{variable}` named by bearer_token_env is not valid Unicode"
                        ));
                    }
                };
                let token = value.trim();
                if token.is_empty() {
                    return Err(format!(
                        "environment variable `{variable}` named by bearer_token_env is set but empty"
                    ));
                }
                let mut header = HeaderValue::from_str(&format!("Bearer {token}")).map_err(
                    |_| {
                        format!(
                            "bearer token in environment variable `{variable}` is not a valid HTTP header value"
                        )
                    },
                )?;
                header.set_sensitive(true);
                Some(header)
            }
            None => None,
        };

        let client = Client::builder()
            .build()
            .map_err(|_| format!("failed to build HTTP client for MCP server at {origin}"))?;
        let (recv_tx, recv_rx) = mpsc::unbounded_channel();
        Ok(Arc::new(Self {
            client,
            url: parsed,
            origin,
            bearer_env: bearer_token_env.map(str::to_string),
            authorization,
            session_id: Arc::new(Mutex::new(None)),
            protocol_version: Arc::new(Mutex::new(None)),
            recv_tx,
            recv_rx: tokio::sync::Mutex::new(recv_rx),
            tasks: Mutex::new(Vec::new()),
            closed: Arc::new(AtomicBool::new(false)),
            initialized_inflight: Arc::new(AtomicBool::new(false)),
            initialized_notify: Arc::new(Notify::new()),
        }))
    }

    fn task_context(&self, message: &Value) -> TaskContext {
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_string);
        let expected_id = if method.is_some() {
            message.get("id").and_then(Value::as_u64)
        } else {
            None
        };
        TaskContext {
            client: self.client.clone(),
            url: self.url.clone(),
            origin: self.origin.clone(),
            bearer_env: self.bearer_env.clone(),
            authorization: self.authorization.clone(),
            session_id: self.session_id.clone(),
            protocol_version: self.protocol_version.clone(),
            recv_tx: self.recv_tx.clone(),
            closed: self.closed.clone(),
            initialized_inflight: self.initialized_inflight.clone(),
            initialized_notify: self.initialized_notify.clone(),
            is_initialized_notification: method.as_deref() == Some("notifications/initialized"),
            method,
            expected_id,
        }
    }
}

struct TaskContext {
    client: Client,
    url: Url,
    origin: String,
    bearer_env: Option<String>,
    authorization: Option<HeaderValue>,
    session_id: Arc<Mutex<Option<String>>>,
    protocol_version: Arc<Mutex<Option<String>>>,
    recv_tx: mpsc::UnboundedSender<Result<Option<Value>, TransportError>>,
    closed: Arc<AtomicBool>,
    initialized_inflight: Arc<AtomicBool>,
    initialized_notify: Arc<Notify>,
    is_initialized_notification: bool,
    method: Option<String>,
    expected_id: Option<u64>,
}

impl TaskContext {
    async fn run(self, message: Value) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        if self.should_wait_for_initialized() {
            self.wait_for_initialized().await;
        }
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let outcome = self.post(message).await;
        if self.is_initialized_notification {
            self.initialized_inflight.store(false, Ordering::SeqCst);
            self.initialized_notify.notify_waiters();
        }
        if let Err(error) = outcome {
            // Notification POSTs (notably notifications/cancelled) are
            // best-effort: a failed notification must not tear down the
            // reader or fail unrelated pending requests.
            if self.expected_id.is_some() && !self.closed.load(Ordering::SeqCst) {
                let _ = self.recv_tx.send(Err(error));
            }
        }
    }

    fn should_wait_for_initialized(&self) -> bool {
        match self.method.as_deref() {
            None | Some("initialize") | Some("notifications/initialized") => false,
            Some("notifications/cancelled") => false,
            Some(_) => true,
        }
    }

    async fn wait_for_initialized(&self) {
        loop {
            let notified = self.initialized_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.initialized_inflight.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    fn build_request(&self) -> Result<reqwest::RequestBuilder, TransportError> {
        let mut builder = self
            .client
            .post(self.url.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream");
        if let Some(authorization) = &self.authorization {
            builder = builder.header(AUTHORIZATION, authorization.clone());
        }
        if self.method.as_deref() != Some("initialize") {
            if let Some(session) = self.session_id.lock().unwrap().clone() {
                let value = HeaderValue::from_str(&session).map_err(|_| {
                    TransportError::new("MCP session id is not a valid HTTP header value")
                })?;
                builder = builder.header(SESSION_HEADER, value);
            }
            let version = self
                .protocol_version
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| MCP_PROTOCOL_VERSION.to_string());
            let value = HeaderValue::from_str(&version).map_err(|_| {
                TransportError::new("MCP protocol version is not a valid HTTP header value")
            })?;
            builder = builder.header(PROTOCOL_HEADER, value);
        }
        Ok(builder)
    }

    async fn post(&self, message: Value) -> Result<(), TransportError> {
        let builder = self.build_request()?;
        let response = builder
            .json(&message)
            .send()
            .await
            .map_err(|error| self.transport_error(&error))?;
        self.handle_response(response).await
    }

    fn transport_error(&self, error: &reqwest::Error) -> TransportError {
        if error.is_connect() {
            TransportError::new(format!("MCP HTTP server at {} is unreachable", self.origin))
        } else if error.is_timeout() {
            TransportError::new(format!("MCP HTTP request to {} timed out", self.origin))
        } else {
            TransportError::new(format!(
                "MCP HTTP request to {} failed (connection or response error)",
                self.origin
            ))
        }
    }

    async fn handle_response(&self, response: Response) -> Result<(), TransportError> {
        let status = response.status();
        if let Some(session) = response
            .headers()
            .get(SESSION_HEADER)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
        {
            *self.session_id.lock().unwrap() = Some(session.to_string());
        }
        if !status.is_success() {
            return Err(self.status_error(status));
        }
        let is_sse = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            .is_some_and(|value| value.eq_ignore_ascii_case("text/event-stream"));
        if is_sse {
            self.read_sse(response).await
        } else {
            self.read_json(response).await
        }
    }

    fn status_error(&self, status: StatusCode) -> TransportError {
        match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                let hint = self
                    .bearer_env
                    .as_deref()
                    .map(|name| format!(" (check bearer_token_env `{name}`)"))
                    .unwrap_or_default();
                TransportError::new(format!(
                    "MCP HTTP server at {} rejected authentication with HTTP {}{hint}",
                    self.origin,
                    status.as_u16()
                ))
            }
            _ => TransportError::new(format!(
                "MCP HTTP server at {} returned HTTP {}",
                self.origin,
                status.as_u16()
            )),
        }
    }

    async fn read_json(&self, response: Response) -> Result<(), TransportError> {
        let text = response
            .text()
            .await
            .map_err(|error| self.transport_error(&error))?;
        if text.trim().is_empty() {
            if self.expected_id.is_some() {
                return Err(TransportError::new(format!(
                    "MCP HTTP server at {} returned an empty response",
                    self.origin
                )));
            }
            return Ok(());
        }
        let value: Value = serde_json::from_str(&text).map_err(|_| {
            TransportError::new(format!(
                "MCP HTTP server at {} returned invalid JSON",
                self.origin
            ))
        })?;
        let mut matched = false;
        if let Value::Array(items) = value {
            for item in items {
                matched |= self.forward(item)?;
            }
        } else {
            matched = self.forward(value)?;
        }
        if self.expected_id.is_some() && !matched {
            return Err(TransportError::new(format!(
                "MCP HTTP server at {} returned a response with an unexpected id",
                self.origin
            )));
        }
        Ok(())
    }

    async fn read_sse(&self, response: Response) -> Result<(), TransportError> {
        let mut source = response.bytes_stream().eventsource();
        let mut matched = false;
        while let Some(event) = source.next().await {
            let event = event.map_err(|_| {
                TransportError::new(format!("MCP HTTP SSE stream from {} failed", self.origin))
            })?;
            if event.data.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(&event.data).map_err(|_| {
                TransportError::new(format!(
                    "MCP HTTP server at {} sent invalid JSON in an SSE event",
                    self.origin
                ))
            })?;
            matched |= self.forward(value)?;
            if matched {
                break;
            }
        }
        if self.expected_id.is_some() && !matched {
            return Err(TransportError::new(format!(
                "MCP HTTP SSE stream from {} ended without a matching response",
                self.origin
            )));
        }
        Ok(())
    }

    /// Forwards one server message to the connection reader and reports
    /// whether it was the response matching this POST's request id.
    fn forward(&self, value: Value) -> Result<bool, TransportError> {
        if let Some(version) = value
            .get("result")
            .and_then(|result| result.get("protocolVersion"))
            .and_then(Value::as_str)
            .filter(|version| {
                !version.is_empty()
                    && version
                        .chars()
                        .all(|character| character.is_ascii_graphic())
            })
        {
            *self.protocol_version.lock().unwrap() = Some(version.to_string());
        }
        let matched = self.expected_id.is_some_and(|id| {
            value.get("id").and_then(Value::as_u64) == Some(id)
                && (value.get("result").is_some() || value.get("error").is_some())
        });
        let _ = self.recv_tx.send(Ok(Some(value)));
        Ok(matched)
    }
}

#[async_trait]
impl McpTransport for HttpTransport {
    fn send(&self, message: Value) -> Result<(), TransportError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TransportError::new("MCP transport is closed"));
        }
        if message.get("method").and_then(Value::as_str) == Some("notifications/initialized") {
            self.initialized_inflight.store(true, Ordering::SeqCst);
        }
        let context = self.task_context(&message);
        let handle = tokio::spawn(async move { context.run(message).await });
        if let Ok(mut tasks) = self.tasks.lock() {
            tasks.retain(|handle| !handle.is_finished());
            tasks.push(handle);
        }
        Ok(())
    }

    async fn recv(&self) -> Result<Option<Value>, TransportError> {
        let mut rx = self.recv_rx.lock().await;
        match rx.recv().await {
            Some(Ok(Some(value))) => Ok(Some(value)),
            Some(Ok(None)) | None => Ok(None),
            Some(Err(error)) => Err(error),
        }
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(mut tasks) = self.tasks.lock() {
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
        let _ = self.recv_tx.send(Ok(None));
    }
}

impl Drop for HttpTransport {
    fn drop(&mut self) {
        self.close();
    }
}

/// Returns `scheme://host[:port]` with any userinfo, path, query, or fragment
/// removed so errors can identify the server without echoing URL secrets.
fn redacted_origin(url: &Url) -> String {
    let mut text = format!("{}://", url.scheme());
    if let Some(host) = url.host_str() {
        text.push_str(host);
    }
    if let Some(port) = url.port() {
        text.push(':');
        text.push_str(&port.to_string());
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_uses_shared_config_rules() {
        for bad in [
            "",
            "not a url",
            "ftp://example.com/mcp",
            "http://user:url-secret@127.0.0.1/mcp",
            "http://127.0.0.1/mcp path",
        ] {
            let error = HttpTransport::new(bad, None).err().unwrap();
            assert!(!error.is_empty(), "{bad}");
            assert!(!error.contains("url-secret"), "{bad}: {error}");
        }
    }

    #[test]
    fn redacted_origin_drops_userinfo_path_and_query() {
        let url = Url::parse("https://user:pass@example.com:8443/mcp?token=secret#frag").unwrap();
        assert_eq!(redacted_origin(&url), "https://example.com:8443");
    }

    #[test]
    fn missing_bearer_env_names_variable_without_value() {
        let variable = "BROKK_TEST_HTTP_MISSING_TOKEN";
        std::env::remove_var(variable);
        let error = HttpTransport::new("http://127.0.0.1:1/mcp", Some(variable))
            .err()
            .unwrap();
        assert!(error.contains(variable), "{error}");
    }

    #[test]
    fn empty_bearer_env_is_rejected_without_value() {
        let variable = "BROKK_TEST_HTTP_EMPTY_TOKEN";
        std::env::set_var(variable, "   ");
        let error = HttpTransport::new("http://127.0.0.1:1/mcp", Some(variable))
            .err()
            .unwrap();
        std::env::remove_var(variable);
        assert!(error.contains(variable), "{error}");
    }

    #[test]
    fn invalid_bearer_header_value_does_not_echo_secret() {
        let variable = "BROKK_TEST_HTTP_BAD_TOKEN";
        std::env::set_var(variable, "secret\nvalue");
        let error = HttpTransport::new("http://127.0.0.1:1/mcp", Some(variable))
            .err()
            .unwrap();
        std::env::remove_var(variable);
        assert!(!error.contains("secret"), "{error}");
        assert!(error.contains(variable), "{error}");
    }
}
