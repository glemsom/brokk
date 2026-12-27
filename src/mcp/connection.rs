//! Session-lived JSON-RPC connection state for one MCP server.
//!
//! A background reader routes responses to in-flight callers, declines
//! server-initiated requests (sampling/elicitation and anything else) with a
//! JSON-RPC error, and forwards `tools/list_changed` notifications to the
//! manager hook. Dropping or timing out an in-flight request sends
//! `notifications/cancelled` for its request id.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::mcp::error::McpError;
use crate::mcp::manager::McpListChangedEvent;
use crate::mcp::protocol::{
    error_response, notification, parse_rpc_error, request, RpcError, MCP_PROTOCOL_VERSION,
    METHOD_CANCELLED, METHOD_INITIALIZE, METHOD_INITIALIZED, METHOD_TOOLS_CALL, METHOD_TOOLS_LIST,
    METHOD_TOOLS_LIST_CHANGED,
};
use crate::mcp::transport::McpTransport;

enum RequestFailure {
    Response(RpcError),
    Closed(String),
}

pub(crate) enum RequestError {
    Rpc(RpcError),
    Closed(String),
    Timeout,
}

impl RequestError {
    fn into_mcp(self, server: &str, timeout: Duration) -> McpError {
        match self {
            Self::Rpc(error) => McpError::Protocol {
                server: server.to_string(),
                code: Some(error.code),
                message: error.message,
            },
            Self::Closed(reason) => McpError::Unavailable {
                server: server.to_string(),
                reason,
            },
            Self::Timeout => McpError::Timeout {
                server: server.to_string(),
                timeout_ms: timeout.as_millis() as u64,
            },
        }
    }
}

/// One initialized MCP connection.
pub(crate) struct Connection {
    server: String,
    transport: Arc<dyn McpTransport>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, RequestFailure>>>>,
    next_id: AtomicU64,
    alive: AtomicBool,
    timeout: Duration,
    list_changed: watch::Sender<McpListChangedEvent>,
    reader: Mutex<Option<JoinHandle<()>>>,
}

struct PendingGuard<'a> {
    conn: &'a Connection,
    id: u64,
    active: bool,
    reason: &'static str,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.conn.pending.lock().unwrap().remove(&self.id);
        let _ = self.conn.transport.send(notification(
            METHOD_CANCELLED,
            Some(json!({
                "requestId": self.id,
                "reason": self.reason,
            })),
        ));
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        self.transport.close();
        if let Some(handle) = self.reader.lock().unwrap().take() {
            handle.abort();
        }
    }
}

impl Connection {
    /// Starts the reader task, performs `initialize`, and sends
    /// `notifications/initialized`.
    pub(crate) async fn connect(
        server: String,
        transport: Arc<dyn McpTransport>,
        list_changed: watch::Sender<McpListChangedEvent>,
        timeout: Duration,
    ) -> Result<Arc<Self>, McpError> {
        let conn = Arc::new(Self {
            server: server.clone(),
            transport,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            alive: AtomicBool::new(true),
            timeout,
            list_changed,
            reader: Mutex::new(None),
        });

        let weak = Arc::downgrade(&conn);
        let transport_for_reader = conn.transport.clone();
        let handle = tokio::spawn(async move {
            loop {
                let message = match transport_for_reader.recv().await {
                    Ok(Some(message)) => message,
                    Ok(None) => {
                        if let Some(conn) = weak.upgrade() {
                            conn.mark_dead("server closed its stdout".to_string());
                        }
                        break;
                    }
                    Err(error) => {
                        if let Some(conn) = weak.upgrade() {
                            conn.mark_dead(error.to_string());
                        }
                        break;
                    }
                };
                let Some(conn) = weak.upgrade() else {
                    break;
                };
                conn.route_message(message);
            }
        });
        *conn.reader.lock().unwrap() = Some(handle);

        let initialize_params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "brokk",
                "version": env!("CARGO_PKG_VERSION"),
            },
        });
        match conn
            .request_value(METHOD_INITIALIZE, initialize_params)
            .await
        {
            Ok(_) => {}
            Err(error) => {
                let mapped = error.into_mcp(&server, timeout);
                conn.mark_dead(mapped.to_string());
                return Err(mapped);
            }
        }
        if let Err(error) = conn.transport.send(notification(METHOD_INITIALIZED, None)) {
            conn.mark_dead(error.to_string());
            return Err(McpError::Unavailable {
                server,
                reason: error.to_string(),
            });
        }
        Ok(conn)
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub(crate) fn close(&self) {
        self.alive.store(false, Ordering::SeqCst);
        self.transport.close();
        if let Some(handle) = self.reader.lock().unwrap().take() {
            handle.abort();
        }
        self.fail_pending("connection closed");
    }

    fn mark_dead(&self, reason: String) {
        self.alive.store(false, Ordering::SeqCst);
        self.transport.close();
        self.fail_pending(&reason);
    }

    fn fail_pending(&self, reason: &str) {
        let pending = {
            let mut guard = self.pending.lock().unwrap();
            std::mem::take(&mut *guard)
        };
        for (_, sender) in pending {
            let _ = sender.send(Err(RequestFailure::Closed(reason.to_string())));
        }
    }

    fn route_message(&self, message: Value) {
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            if let Some(id) = message.get("id").cloned() {
                if !id.is_null() {
                    let _ = self.transport.send(error_response(
                        id,
                        -32601,
                        format!("brokk does not support server request `{method}`"),
                    ));
                    return;
                }
            }
            if method == METHOD_TOOLS_LIST_CHANGED {
                let server = self.server.clone();
                self.list_changed.send_modify(|event| {
                    event.generation = event.generation.saturating_add(1);
                    event.server = server;
                });
            }
            return;
        }

        let Some(id_value) = message.get("id") else {
            return;
        };
        let Some(id) = id_value
            .as_u64()
            .or_else(|| id_value.as_str().and_then(|text| text.parse().ok()))
        else {
            return;
        };
        let sender = self.pending.lock().unwrap().remove(&id);
        let Some(sender) = sender else {
            return;
        };
        let outcome = if let Some(error) = message.get("error") {
            Err(RequestFailure::Response(parse_rpc_error(error)))
        } else {
            Ok(message.get("result").cloned().unwrap_or(Value::Null))
        };
        let _ = sender.send(outcome);
    }

    async fn request_value(&self, method: &str, params: Value) -> Result<Value, RequestError> {
        if !self.is_alive() {
            return Err(RequestError::Closed("connection is not alive".to_string()));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, sender);
        let mut guard = PendingGuard {
            conn: self,
            id,
            active: true,
            reason: "client cancelled",
        };
        if let Err(error) = self.transport.send(request(id, method, params)) {
            guard.active = false;
            self.pending.lock().unwrap().remove(&id);
            self.mark_dead(error.to_string());
            return Err(RequestError::Closed(error.to_string()));
        }

        let wait = async {
            match receiver.await {
                Ok(outcome) => outcome,
                Err(_) => Err(RequestFailure::Closed("connection closed".to_string())),
            }
        };
        match tokio::time::timeout(self.timeout, wait).await {
            Ok(Ok(value)) => {
                guard.active = false;
                Ok(value)
            }
            Ok(Err(RequestFailure::Response(error))) => {
                guard.active = false;
                Err(RequestError::Rpc(error))
            }
            Ok(Err(RequestFailure::Closed(reason))) => {
                guard.active = false;
                Err(RequestError::Closed(reason))
            }
            Err(_) => {
                guard.reason = "request timed out";
                drop(guard);
                Err(RequestError::Timeout)
            }
        }
    }

    pub(crate) async fn list_tools(&self) -> Result<Vec<Value>, RequestError> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..1000 {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = self.request_value(METHOD_TOOLS_LIST, params).await?;
            let Some(object) = result.as_object() else {
                return Err(RequestError::Rpc(RpcError::new(
                    -32603,
                    "tools/list result must be an object",
                    None,
                )));
            };
            if let Some(page) = object.get("tools").and_then(Value::as_array) {
                tools.extend(page.iter().cloned());
            }
            cursor = object
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    pub(crate) async fn call_tool(
        &self,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, RequestError> {
        self.request_value(
            METHOD_TOOLS_CALL,
            json!({
                "name": tool,
                "arguments": arguments,
            }),
        )
        .await
    }

    pub(crate) fn rpc_to_mcp(&self, error: RequestError) -> McpError {
        error.into_mcp(&self.server, self.timeout)
    }
}
