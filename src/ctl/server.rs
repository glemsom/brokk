//! Newline-delimited JSON server over the session Unix socket.
//!
//! The socket lives in the session temp dir (`<session-dir>/brokk.sock`), which
//! bwrap already mounts writable, so sandboxed `bash` reaches it with no extra
//! plumbing. Access control is layered:
//!
//! - the socket file is created `0600` (owner-only),
//! - every accepted connection is checked with `SO_PEERCRED`: only the
//!   process's effective uid is served; anything else is closed silently, and
//! - each accepted caller is classified as host- or sandbox-originated from
//!   kernel evidence: the peer pid from `SO_PEERCRED` has its
//!   `/proc/<pid>/ns/user` compared with the server's own user namespace.
//!   Caller-supplied environment, working directory, and request fields are
//!   never consulted. Accepted callers are logged and recorded in the shared
//!   [`ControlPlaneObserver`] for the trust rail.
//! - host-privileged methods (`open_in_browser`, `subagent_spawn`, and the MCP
//!   bridge) require explicit user confirmation from sandbox-originated and
//!   unclassified peers; with no interactive user they are refused. Host
//!   callers and routine in-sandbox methods (`skill`, `compact`,
//!   `subagent_wait`, `subagent_status`) are unchanged.
//!
//! The protocol is stateless: one newline-delimited JSON request and exactly one
//! reply per connection. See [`super::proto`] for the envelope.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinHandle;
use tokio_util::codec::{Framed, LinesCodec};
use tokio_util::sync::CancellationToken;

use crate::ctl::approval::{approval_detail, ControlPlaneGate};
use crate::ctl::longpath::{bind_socket, socket_is_live};
use crate::ctl::methods::{CtlError, CtlHandler, CtlResult};
use crate::ctl::peer::{
    identify_peer, ControlPlaneObserver, ObservationId, PeerCheck, PeerIdentity, PeerOrigin,
};
use crate::ctl::proto::{Method, Request, Response, PROTOCOL_VERSION};
use crate::error::{Error, Result};

/// Maximum accepted line length; JSON payloads stay well below this.
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Socket mode: owner read/write only.
pub const SOCKET_MODE: u32 = 0o600;

/// Owner of a running server: the bound path plus the task's stop handle.
#[derive(Debug)]
pub struct CtlServerHandle {
    path: PathBuf,
    shutdown: CancellationToken,
    join: JoinHandle<()>,
}

impl CtlServerHandle {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stops accepting connections, waits for the accept loop, and removes the
    /// socket file.
    pub async fn shutdown(self) -> Result<()> {
        self.shutdown.cancel();
        self.join
            .await
            .map_err(|source| Error::other(format!("ctl server task failed: {source}")))
    }

    /// Cancels the accept loop without waiting. The socket file may remain
    /// until the task is scheduled; use [`Self::shutdown`] for a clean stop.
    pub fn abort(&self) {
        self.shutdown.cancel();
        self.join.abort();
    }
}

/// The Unix-socket transport.
///
/// Must be called inside a tokio runtime (the accept loop is spawned onto it).
pub struct CtlServer;

impl CtlServer {
    /// Binds `path`, sets it `0600`, and starts serving `handler`.
    ///
    /// A stale socket file at `path` is removed first; a *live* socket is
    /// reported as an error so two sessions cannot silently share a path.
    pub fn start(path: PathBuf, handler: Arc<dyn CtlHandler>) -> Result<CtlServerHandle> {
        Self::start_with_observer(path, handler, ControlPlaneObserver::new())
    }

    /// Like [`Self::start`], but records accepted callers in `observer` so the
    /// trust rail and other in-session surfaces can report caller origin.
    ///
    /// This overload has no interactive confirmation bridge: non-host callers
    /// asking for host-privileged methods are refused.
    pub fn start_with_observer(
        path: PathBuf,
        handler: Arc<dyn CtlHandler>,
        observer: ControlPlaneObserver,
    ) -> Result<CtlServerHandle> {
        Self::start_with_observer_and_gate(
            path,
            handler,
            observer,
            ControlPlaneGate::headless(String::new()),
        )
    }

    /// Like [`Self::start_with_observer`], but routes host-privileged requests
    /// from non-host peers through `gate` for user confirmation.
    pub fn start_with_observer_and_gate(
        path: PathBuf,
        handler: Arc<dyn CtlHandler>,
        observer: ControlPlaneObserver,
        gate: ControlPlaneGate,
    ) -> Result<CtlServerHandle> {
        prepare_socket_path(&path)?;

        let std_listener = bind_socket(&path).map_err(|source| {
            Error::other(format!(
                "failed to bind ctl socket {}: {source}",
                path.display()
            ))
        })?;
        std_listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(std_listener).map_err(|source| {
            Error::other(format!(
                "failed to adopt ctl socket {}: {source}",
                path.display()
            ))
        })?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(SOCKET_MODE)).map_err(
            |source| {
                Error::other(format!(
                    "failed to set ctl socket mode on {}: {source}",
                    path.display()
                ))
            },
        )?;

        let shutdown = CancellationToken::new();
        let token = shutdown.clone();
        let task_path = path.clone();
        let join = tokio::spawn(async move {
            run(listener, handler, token, task_path, observer, gate).await;
        });

        Ok(CtlServerHandle {
            path,
            shutdown,
            join,
        })
    }
}

/// Removes a stale socket file, refusing to clobber a live one.
fn prepare_socket_path(path: &Path) -> Result<()> {
    if path.exists() {
        // Probe via the helper so a live server bound through the long-path
        // route is detected the same way.
        if socket_is_live(path) {
            return Err(Error::other(format!(
                "ctl socket is already in use: {}",
                path.display()
            )));
        }
        std::fs::remove_file(path)?;
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    Ok(())
}

async fn run(
    listener: UnixListener,
    handler: Arc<dyn CtlHandler>,
    shutdown: CancellationToken,
    path: PathBuf,
    observer: ControlPlaneObserver,
    gate: ControlPlaneGate,
) {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _addr)) => {
                    let handler = Arc::clone(&handler);
                    let observer = observer.clone();
                    let gate = gate.clone();
                    tokio::spawn(async move {
                        serve_connection(stream, handler, observer, gate).await
                    });
                }
                Err(source) => {
                    tracing::warn!(%source, "ctl socket accept failed");
                    break;
                }
            },
        }
    }
    drop(listener);
    let _ = std::fs::remove_file(&path);
}

/// Serves exactly one request/response pair, after the same-uid check.
async fn serve_connection(
    stream: UnixStream,
    handler: Arc<dyn CtlHandler>,
    observer: ControlPlaneObserver,
    gate: ControlPlaneGate,
) {
    let identity = match identify_peer(&stream, current_uid()) {
        PeerCheck::Accepted { identity } => identity,
        PeerCheck::Rejected => {
            tracing::warn!("rejected ctl connection from a different uid");
            return;
        }
    };
    let observation = observer.record_accepted(&identity);
    log_accepted_caller(&identity);

    let mut framed = Framed::new(stream, LinesCodec::new_with_max_length(MAX_LINE_BYTES));
    let line = match framed.next().await {
        Some(Ok(line)) => line,
        Some(Err(source)) => {
            let response = Response::error(format!("invalid request frame: {source}"));
            if let Ok(encoded) = serde_json::to_string(&response) {
                let _ = framed.send(encoded).await;
            }
            return;
        }
        None => return,
    };

    // Dropping the dispatch future when the peer disconnects cancels the
    // in-flight method; MCP call guards send `notifications/cancelled` on drop.
    let response = {
        let dispatch = dispatch_line(
            &line,
            handler.as_ref(),
            &observer,
            observation,
            &identity,
            &gate,
        );
        tokio::pin!(dispatch);
        loop {
            tokio::select! {
                response = &mut dispatch => break Some(response),
                incoming = framed.next() => match incoming {
                    Some(Ok(_)) => continue,
                    _ => break None,
                },
            }
        }
    };
    let Some(response) = response else {
        return;
    };

    if let Ok(encoded) = serde_json::to_string(&response) {
        // Dropping the framed stream after the send closes the connection.
        let _ = framed.send(encoded).await;
    }
}

fn log_accepted_caller(identity: &PeerIdentity) {
    match identity.origin {
        PeerOrigin::Unknown => tracing::warn!(
            peer_origin = %identity.origin,
            peer_pid = ?identity.pid,
            peer_uid = identity.uid,
            "accepted ctl caller with unclassified origin"
        ),
        _ => tracing::info!(
            peer_origin = %identity.origin,
            peer_pid = ?identity.pid,
            peer_uid = identity.uid,
            "accepted ctl caller"
        ),
    }
}

fn current_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

/// Parses one line and turns it into a reply. Malformed JSON, a wrong version,
/// and an unknown method are all method errors (CLI exit 1), never panics.
async fn dispatch_line(
    line: &str,
    handler: &dyn CtlHandler,
    observer: &ControlPlaneObserver,
    observation: ObservationId,
    identity: &PeerIdentity,
    gate: &ControlPlaneGate,
) -> Response {
    let request: Request = match serde_json::from_str(line) {
        Ok(request) => request,
        Err(source) => return Response::error(format!("malformed request: {source}")),
    };
    if request.v != PROTOCOL_VERSION {
        return Response::error(format!(
            "unsupported protocol version: {} (expected {PROTOCOL_VERSION})",
            request.v
        ));
    }

    match Method::parse(&request.method) {
        Some(method) => {
            observer.record_method(observation, method);
            dispatch_for_peer(method, &request.params, handler, identity, gate).await
        }
        None => Response::error(format!("unknown method: {}", request.method)),
    }
}

/// Dispatches one method for a specific peer, applying the sandbox
/// confirmation gate before invoking the handler. Host peers and routine
/// methods take the same path as [`dispatch`].
pub async fn dispatch_for_peer(
    method: Method,
    params: &Value,
    handler: &dyn CtlHandler,
    identity: &PeerIdentity,
    gate: &ControlPlaneGate,
) -> Response {
    if identity.origin != PeerOrigin::Host && method.requires_confirmation_from_sandbox() {
        let detail = match approval_detail(method, params) {
            Ok(detail) => detail,
            Err(error) => return Response::error_with_kind(error.to_string(), error.kind()),
        };
        if let Err(error) = gate.authorize(identity, method, detail).await {
            return Response::error_with_kind(error.to_string(), error.kind());
        }
    }
    dispatch(method, params, handler).await
}

/// Dispatches one method call to the handler, mapping method errors into the
/// error envelope. Used by the server and by tests.
pub async fn dispatch(method: Method, params: &Value, handler: &dyn CtlHandler) -> Response {
    let result = match method {
        Method::OpenInBrowser => match string_param(params, "target") {
            Ok(target) => handler.open_in_browser(target).await,
            Err(error) => Err(error),
        },
        Method::SubagentSpawn => match (
            string_param(params, "prompt"),
            optional_string_param(params, "name"),
        ) {
            (Ok(prompt), Ok(name)) => handler.subagent_spawn(prompt, name).await,
            (Err(error), _) | (_, Err(error)) => Err(error),
        },
        Method::SubagentWait => match string_param(params, "id") {
            Ok(id) => handler.subagent_wait(id).await,
            Err(error) => Err(error),
        },
        Method::SubagentStatus => match string_param(params, "id") {
            Ok(id) => handler.subagent_status(id).await,
            Err(error) => Err(error),
        },
        Method::Skill => {
            let force = params
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match string_param(params, "name") {
                Ok(name) => handler.skill(name, force).await,
                Err(error) => Err(error),
            }
        }
        Method::Compact => handler.compact().await,
        Method::McpCall => match (
            string_param(params, "server"),
            string_param(params, "tool"),
            object_param(params, "arguments"),
        ) {
            (Ok(server), Ok(tool), Ok(arguments)) => {
                handler.mcp_call(server, tool, arguments).await
            }
            (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => Err(error),
        },
        Method::McpList => match optional_string_param(params, "server") {
            Ok(server) => handler.mcp_list(server).await,
            Err(error) => Err(error),
        },
        Method::McpDescribe => match (
            string_param(params, "server"),
            optional_string_param(params, "tool"),
        ) {
            (Ok(server), Ok(tool)) => handler.mcp_describe(server, tool).await,
            (Err(error), _) | (_, Err(error)) => Err(error),
        },
    };

    match result {
        Ok(value) => Response::ok(value),
        Err(error) => Response::error_with_kind(error.to_string(), error.kind()),
    }
}

fn string_param(params: &Value, key: &str) -> CtlResult<String> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| CtlError::method(format!("missing string parameter: {key}")))
}

fn object_param(params: &Value, key: &str) -> CtlResult<Value> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(serde_json::json!({})),
        Some(value @ Value::Object(_)) => Ok(value.clone()),
        Some(_) => Err(CtlError::method(format!(
            "parameter {key} must be a JSON object"
        ))),
    }
}

fn optional_string_param(params: &Value, key: &str) -> CtlResult<Option<String>> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(CtlError::method(format!(
            "parameter {key} must be a string"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::json;
    use std::os::unix::fs::MetadataExt;

    struct MockCtl;

    #[async_trait]
    impl CtlHandler for MockCtl {
        async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
            Ok(json!({ "opened": target }))
        }

        async fn compact(&self) -> CtlResult<Value> {
            Err(CtlError::method(
                "compaction is not available in this context",
            ))
        }

        async fn skill(&self, name: String, _force: bool) -> CtlResult<Value> {
            Ok(json!({ "skill": name }))
        }
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        path: PathBuf,
        handle: CtlServerHandle,
    }

    impl Fixture {
        fn start() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("brokk.sock");
            let handle =
                CtlServer::start(path.clone(), Arc::new(MockCtl)).expect("start ctl server");
            Self {
                _tmp: tmp,
                path,
                handle,
            }
        }
    }

    async fn round_trip(path: &Path, line: &str) -> Response {
        let stream = UnixStream::connect(path).await.expect("connect");
        let mut framed = Framed::new(stream, LinesCodec::new_with_max_length(MAX_LINE_BYTES));
        framed.send(line.to_string()).await.expect("send");
        let reply = framed.next().await.expect("reply").expect("frame");
        serde_json::from_str(&reply).expect("parse response")
    }

    async fn call(path: &Path, method: &str, params: Value) -> Response {
        let request = Request::new(method, params);
        round_trip(path, &serde_json::to_string(&request).unwrap()).await
    }

    #[tokio::test]
    async fn successful_method_round_trips() {
        let fixture = Fixture::start();
        let response = call(
            &fixture.path,
            "open_in_browser",
            json!({ "target": "https://example.com" }),
        )
        .await;

        assert_eq!(response.v, PROTOCOL_VERSION);
        assert!(response.ok);
        assert_eq!(
            response.result,
            Some(json!({ "opened": "https://example.com" }))
        );
        assert_eq!(response.error, None);
    }

    #[tokio::test]
    async fn method_error_becomes_an_error_envelope() {
        let fixture = Fixture::start();
        let response = call(&fixture.path, "compact", json!({})).await;

        assert!(!response.ok);
        assert_eq!(response.result, None);
        assert_eq!(
            response.error.as_deref(),
            Some("compaction is not available in this context")
        );
    }

    #[tokio::test]
    async fn unknown_method_is_a_method_error() {
        let fixture = Fixture::start();
        let response = call(&fixture.path, "definitely_not_a_method", json!({})).await;

        assert!(!response.ok);
        assert!(response.error.unwrap().contains("unknown method"));
    }

    #[tokio::test]
    async fn malformed_json_gets_an_error_response() {
        let fixture = Fixture::start();
        let response = round_trip(&fixture.path, "{not json").await;

        assert!(!response.ok);
        assert!(response.error.unwrap().contains("malformed request"));
    }

    #[tokio::test]
    async fn wrong_version_is_rejected() {
        let fixture = Fixture::start();
        let response =
            round_trip(&fixture.path, r#"{"v":99,"method":"compact","params":{}}"#).await;

        assert!(!response.ok);
        assert!(response
            .error
            .unwrap()
            .contains("unsupported protocol version"));
    }

    #[tokio::test]
    async fn missing_parameter_is_a_method_error() {
        let fixture = Fixture::start();
        let response = call(&fixture.path, "open_in_browser", json!({})).await;

        assert!(!response.ok);
        assert!(response.error.unwrap().contains("target"));
    }

    #[tokio::test]
    async fn accepted_host_caller_is_classified_and_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("brokk.sock");
        let observer = ControlPlaneObserver::new();
        let handle =
            CtlServer::start_with_observer(path.clone(), Arc::new(MockCtl), observer.clone())
                .expect("start observed ctl server");

        let response = call(
            &path,
            "open_in_browser",
            json!({ "target": "https://example.com" }),
        )
        .await;
        assert!(response.ok);

        let posture = observer.snapshot();
        assert_eq!(posture.host_calls, 1);
        assert_eq!(posture.sandbox_calls, 0);
        assert_eq!(posture.unknown_calls, 0);
        let last = posture.last.expect("accepted caller recorded");
        assert_eq!(last.origin, PeerOrigin::Host);
        assert_eq!(last.uid, current_uid());
        assert_eq!(last.method, Some(Method::OpenInBrowser));

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn accepted_caller_log_records_origin_without_request_parameters() {
        let tmp = tempfile::tempdir().unwrap();
        let writer = crate::logging::LogWriter::open(tmp.path()).unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(writer)
            .with_max_level(tracing::Level::INFO)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let path = tmp.path().join("brokk.sock");
        let handle = CtlServer::start(path.clone(), Arc::new(MockCtl)).expect("start ctl server");
        let response = call(
            &path,
            "open_in_browser",
            json!({ "target": "https://example.com/?token=super-secret" }),
        )
        .await;
        assert!(response.ok);
        handle.shutdown().await.unwrap();
        drop(_guard);

        let text = std::fs::read_to_string(tmp.path().join(crate::logging::LOG_FILE)).unwrap();
        assert!(text.contains("accepted ctl caller"), "{text}");
        assert!(text.contains("peer_origin=host"), "{text}");
        assert!(
            !text.contains("super-secret"),
            "request parameters must not be logged: {text}"
        );
    }

    #[tokio::test]
    async fn socket_file_is_owner_only() {
        let fixture = Fixture::start();
        let mode = std::fs::metadata(&fixture.path).unwrap().mode() & 0o777;
        assert_eq!(mode, SOCKET_MODE, "socket mode must be 0600");
    }

    #[tokio::test]
    async fn same_uid_peer_is_accepted() {
        // Every test connection is the current uid; a reply proves peer_cred
        // accepted it rather than closing the connection.
        let fixture = Fixture::start();
        let response = call(
            &fixture.path,
            "open_in_browser",
            json!({ "target": "https://a" }),
        )
        .await;
        assert!(response.ok);
    }

    #[tokio::test]
    async fn stale_socket_file_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("brokk.sock");
        std::fs::write(&path, b"stale").unwrap();

        let handle =
            CtlServer::start(path.clone(), Arc::new(MockCtl)).expect("replace stale socket");
        let response = call(&path, "open_in_browser", json!({ "target": "https://a" })).await;
        assert!(response.ok);

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_stops_the_server_and_removes_the_socket() {
        let fixture = Fixture::start();
        let path = fixture.path.clone();
        fixture.handle.shutdown().await.unwrap();

        assert!(!path.exists(), "socket file should be removed on shutdown");
        assert!(UnixStream::connect(&path).await.is_err());
    }

    fn sandbox_identity() -> PeerIdentity {
        PeerIdentity {
            origin: PeerOrigin::Sandbox,
            pid: Some(7),
            uid: current_uid(),
        }
    }

    fn host_identity() -> PeerIdentity {
        PeerIdentity {
            origin: PeerOrigin::Host,
            pid: Some(std::process::id()),
            uid: current_uid(),
        }
    }

    fn unknown_identity() -> PeerIdentity {
        PeerIdentity {
            origin: PeerOrigin::Unknown,
            pid: None,
            uid: current_uid(),
        }
    }

    #[tokio::test]
    async fn sandbox_peer_host_privileged_call_is_refused_without_approval_bridge() {
        use crate::ctl::approval::ControlPlaneGate;

        let gate = ControlPlaneGate::headless("session-1");
        let response = dispatch_for_peer(
            Method::OpenInBrowser,
            &json!({ "target": "https://example.com" }),
            &MockCtl,
            &sandbox_identity(),
            &gate,
        )
        .await;

        assert!(!response.ok);
        assert_eq!(response.result, None);
        let error = response.error.expect("refusal reason");
        assert!(error.contains("sandbox-originated"), "{error}");
        assert!(error.contains("open_in_browser"), "{error}");
        assert!(error.contains("requires user confirmation"), "{error}");
        assert!(error.contains("no interactive user"), "{error}");
    }

    #[tokio::test]
    async fn unknown_peer_host_privileged_call_fails_closed() {
        use crate::ctl::approval::ControlPlaneGate;

        let gate = ControlPlaneGate::headless("session-1");
        let response = dispatch_for_peer(
            Method::McpCall,
            &json!({ "server": "docs", "tool": "search", "arguments": {} }),
            &MockCtl,
            &unknown_identity(),
            &gate,
        )
        .await;

        assert!(!response.ok);
        let error = response.error.expect("refusal reason");
        assert!(error.contains("unclassified"), "{error}");
        assert!(error.contains("mcp_call"), "{error}");
        assert!(error.contains("requires user confirmation"), "{error}");
    }

    #[tokio::test]
    async fn sandbox_peer_approved_call_runs_handler_with_confirmation_context() {
        use crate::ctl::approval::{ControlPlaneDetail, ControlPlaneGate};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let gate = ControlPlaneGate::new(tx, "session-42");
        let responder = tokio::spawn(async move {
            let request = rx.recv().await.expect("confirmation request");
            assert_eq!(request.session_id, "session-42");
            assert_eq!(request.method, Method::McpCall);
            assert_eq!(
                request.detail,
                ControlPlaneDetail::McpCall {
                    server: "docs".to_string(),
                    tool: "search".to_string(),
                }
            );
            request.reply.send(true).expect("approve request");
        });

        let response = dispatch_for_peer(
            Method::McpCall,
            &json!({ "server": "docs", "tool": "search", "arguments": {} }),
            &MockCtl,
            &sandbox_identity(),
            &gate,
        )
        .await;

        responder.await.unwrap();
        assert!(!response.ok, "MockCtl leaves MCP unwired");
        assert!(response
            .error
            .as_deref()
            .is_some_and(|error| error.contains("not available")));
    }

    #[tokio::test]
    async fn sandbox_peer_denied_call_is_refused_with_reason() {
        use crate::ctl::approval::ControlPlaneGate;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let gate = ControlPlaneGate::new(tx, "session-42");
        let responder = tokio::spawn(async move {
            let request = rx.recv().await.expect("confirmation request");
            request.reply.send(false).expect("deny request");
        });

        let response = dispatch_for_peer(
            Method::OpenInBrowser,
            &json!({ "target": "https://example.com" }),
            &MockCtl,
            &sandbox_identity(),
            &gate,
        )
        .await;

        responder.await.unwrap();
        assert!(!response.ok);
        let error = response.error.expect("denial reason");
        assert!(error.contains("sandbox-originated"), "{error}");
        assert!(error.contains("open_in_browser"), "{error}");
        assert!(error.contains("denied by the user"), "{error}");
    }

    #[tokio::test]
    async fn host_peer_response_is_byte_identical_without_confirmation() {
        use crate::ctl::approval::ControlPlaneGate;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let gate = ControlPlaneGate::new(tx, "session-42");
        let response = dispatch_for_peer(
            Method::OpenInBrowser,
            &json!({ "target": "https://example.com" }),
            &MockCtl,
            &host_identity(),
            &gate,
        )
        .await;

        assert_eq!(
            serde_json::to_string(&response).unwrap(),
            r#"{"v":1,"ok":true,"result":{"opened":"https://example.com"}}"#
        );
        assert!(
            rx.try_recv().is_err(),
            "host-originated callers must never prompt"
        );
    }

    #[tokio::test]
    async fn sandbox_peer_routine_methods_stay_ungated() {
        use crate::ctl::approval::ControlPlaneGate;

        let gate = ControlPlaneGate::headless("session-1");
        let response = dispatch_for_peer(
            Method::Skill,
            &json!({ "name": "deploy" }),
            &MockCtl,
            &sandbox_identity(),
            &gate,
        )
        .await;

        assert!(response.ok, "{response:?}");
        assert_eq!(response.result, Some(json!({ "skill": "deploy" })));
    }

    #[tokio::test]
    async fn malformed_gated_request_is_rejected_before_prompting() {
        use crate::ctl::approval::ControlPlaneGate;

        let gate = ControlPlaneGate::headless("session-1");
        let response = dispatch_for_peer(
            Method::OpenInBrowser,
            &json!({}),
            &MockCtl,
            &sandbox_identity(),
            &gate,
        )
        .await;

        assert!(!response.ok);
        let error = response.error.expect("parameter error");
        assert!(error.contains("target"), "{error}");
        assert!(!error.contains("requires user confirmation"), "{error}");
    }

    #[test]
    fn approval_details_name_the_affected_server_tool_target_or_subagent() {
        use crate::ctl::approval::ControlPlaneDetail;

        assert_eq!(
            approval_detail(
                Method::McpCall,
                &json!({ "server": "docs", "tool": "search", "arguments": {} }),
            )
            .unwrap(),
            ControlPlaneDetail::McpCall {
                server: "docs".to_string(),
                tool: "search".to_string(),
            }
        );
        assert_eq!(
            approval_detail(Method::McpList, &json!({})).unwrap(),
            ControlPlaneDetail::McpList { server: None }
        );
        assert_eq!(
            approval_detail(Method::McpDescribe, &json!({ "server": "docs" })).unwrap(),
            ControlPlaneDetail::McpDescribe {
                server: "docs".to_string(),
                tool: None,
            }
        );
        assert_eq!(
            approval_detail(
                Method::OpenInBrowser,
                &json!({ "target": "https://example.com" }),
            )
            .unwrap(),
            ControlPlaneDetail::OpenInBrowser {
                target: "https://example.com".to_string(),
            }
        );
        assert_eq!(
            approval_detail(
                Method::SubagentSpawn,
                &json!({ "prompt": "inspect\nsrc\u{7} lib", "name": " audit " }),
            )
            .unwrap(),
            ControlPlaneDetail::SubagentSpawn {
                name: Some("audit".to_string()),
                prompt_preview: "inspect src lib".to_string(),
            }
        );
    }

    #[test]
    fn approval_details_strip_controls_and_bound_long_text() {
        use crate::ctl::approval::{ControlPlaneDetail, MAX_DETAIL_CHARS};

        let prompt = format!("line1\nline2\t{}", "x".repeat(1000));
        let detail = approval_detail(
            Method::SubagentSpawn,
            &json!({ "prompt": prompt, "name": "a\u{1b}b" }),
        )
        .unwrap();
        let ControlPlaneDetail::SubagentSpawn {
            name,
            prompt_preview,
        } = detail
        else {
            panic!("wrong detail variant");
        };
        assert_eq!(name.as_deref(), Some("a b"));
        assert!(!prompt_preview.chars().any(char::is_control));
        assert!(prompt_preview.chars().count() <= MAX_DETAIL_CHARS);
        assert!(prompt_preview.ends_with('…'), "{prompt_preview}");
    }
}
