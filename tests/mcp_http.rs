//! Binary-level tests for streamable-HTTP MCP servers over the real
//! `CtlServer` + shared `McpManager`, against an in-process loopback stub.
//! No test contacts an external network host.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use async_trait::async_trait;
use brokk::config::{McpConfig, McpServerConfig};
use brokk::ctl::{CtlError, CtlHandler, CtlResult, CtlServer, CtlServerHandle};
use brokk::mcp::{McpCtl, McpManager};
use brokk::session::Session;
use serde_json::{json, Value};
use tokio::runtime::Runtime;

const SESSION_ID: &str = "stub-session-42";
const SESSION_HEADER: &str = "mcp-session-id";
const PROTOCOL_HEADER: &str = "mcp-protocol-version";
const PROTOCOL_VERSION: &str = "2025-03-26";

struct MockCtl;

#[async_trait]
impl CtlHandler for MockCtl {
    async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
        Ok(json!({ "opened": target }))
    }

    async fn notify(&self, _title: String, _body: String) -> CtlResult<Value> {
        Err(CtlError::method("notifications are disabled"))
    }
}

#[derive(Clone, Debug)]
struct Record {
    headers: HashMap<String, String>,
    body: Value,
}

impl Record {
    fn method(&self) -> Option<&str> {
        self.body.get("method").and_then(Value::as_str)
    }

    fn id(&self) -> Option<u64> {
        self.body.get("id").and_then(Value::as_u64)
    }

    fn tool(&self) -> Option<&str> {
        if self.method() != Some("tools/call") {
            return None;
        }
        self.body
            .get("params")
            .and_then(|params| params.get("name"))
            .and_then(Value::as_str)
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

#[derive(Default)]
struct StubState {
    requests: Vec<Record>,
    cancelled: Vec<u64>,
    server_responses: Vec<Value>,
    expected_auth: Option<String>,
    emit_list_changed: bool,
    fail_cancel: bool,
    stop: bool,
}

struct StubShared {
    state: Mutex<StubState>,
    wake: Condvar,
}

struct StubResponse {
    status: u16,
    content_type: &'static str,
    extra_headers: Vec<(&'static str, String)>,
    body: String,
}

impl StubResponse {
    fn json(status: u16, value: &Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            extra_headers: Vec::new(),
            body: serde_json::to_string(value).unwrap(),
        }
    }

    fn empty(status: u16) -> Self {
        Self {
            status,
            content_type: "text/plain",
            extra_headers: Vec::new(),
            body: String::new(),
        }
    }

    fn sse(body: String) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            extra_headers: Vec::new(),
            body,
        }
    }

    fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.extra_headers.push((name, value.into()));
        self
    }
}

struct StubServer {
    addr: SocketAddr,
    shared: Arc<StubShared>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl StubServer {
    fn start() -> Self {
        Self::start_with_auth(None)
    }

    fn start_with_auth(expected_auth: Option<&str>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback stub");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let shared = Arc::new(StubShared {
            state: Mutex::new(StubState {
                expected_auth: expected_auth.map(str::to_string),
                ..Default::default()
            }),
            wake: Condvar::new(),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let thread_shared = shared.clone();
        let thread_stop = stop.clone();
        let thread = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let shared = thread_shared.clone();
                        std::thread::spawn(move || handle_connection(stream, shared));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            shared,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    fn set_emit_list_changed(&self, emit: bool) {
        self.shared.state.lock().unwrap().emit_list_changed = emit;
    }

    fn set_fail_cancel(&self) {
        self.shared.state.lock().unwrap().fail_cancel = true;
    }

    fn requests(&self) -> Vec<Record> {
        self.shared.state.lock().unwrap().requests.clone()
    }

    fn wait_until<F>(&self, timeout: Duration, mut predicate: F) -> bool
    where
        F: FnMut(&StubState) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            if predicate(&self.shared.state.lock().unwrap()) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_tool_call(&self, tool: &str, timeout: Duration) -> Option<u64> {
        let deadline = Instant::now() + timeout;
        loop {
            {
                let state = self.shared.state.lock().unwrap();
                if let Some(id) = state
                    .requests
                    .iter()
                    .find(|record| record.tool() == Some(tool))
                    .and_then(Record::id)
                {
                    return Some(id);
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_cancel(&self, request_id: u64, timeout: Duration) -> bool {
        self.wait_until(timeout, |state| state.cancelled.contains(&request_id))
    }

    fn server_responses(&self) -> Vec<Value> {
        self.shared.state.lock().unwrap().server_responses.clone()
    }
}

impl Drop for StubServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        {
            let mut state = self.shared.state.lock().unwrap();
            state.stop = true;
            self.shared.wake.notify_all();
        }
        let _ = TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, HashMap<String, String>, Vec<u8>)> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        raw.extend_from_slice(&buffer[..read]);
        if let Some(position) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    while raw.len() < header_end + content_length {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&buffer[..read]);
    }
    let body = raw[header_end..raw.len().min(header_end + content_length)].to_vec();
    Some((path, headers, body))
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

fn write_response(mut stream: TcpStream, response: StubResponse) {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        status_reason(response.status),
        response.content_type,
        response.body.len()
    );
    for (name, value) in response.extra_headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(response.body.as_bytes());
    let _ = stream.flush();
}

fn sse_event(value: &Value) -> String {
    format!(
        "event: message\ndata: {}\n\n",
        serde_json::to_string(value).unwrap()
    )
}

fn text_result(id: u64, text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {"content": [{"type": "text", "text": text}]},
    })
}

fn handle_connection(mut stream: TcpStream, shared: Arc<StubShared>) {
    let Some((_path, headers, body_bytes)) = read_http_request(&mut stream) else {
        return;
    };
    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
    let record = Record {
        headers: headers.clone(),
        body: body.clone(),
    };
    let method = record.method().map(str::to_string);
    let fail_cancel;

    {
        let mut state = shared.state.lock().unwrap();
        state.requests.push(record.clone());
        let auth_ok = match &state.expected_auth {
            Some(expected) => {
                headers.get("authorization").map(String::as_str) == Some(expected.as_str())
            }
            None => true,
        };
        if !auth_ok {
            drop(state);
            write_response(
                stream,
                StubResponse::json(401, &json!({"error": "unauthorized"})),
            );
            return;
        }
        if let Some(method) = method.as_deref() {
            let is_initialize = method == "initialize";
            let session_ok = is_initialize
                || headers.get(SESSION_HEADER).map(String::as_str) == Some(SESSION_ID);
            if !session_ok {
                drop(state);
                write_response(stream, StubResponse::empty(400));
                return;
            }
        }
        if method.is_none() {
            state.server_responses.push(body.clone());
        }
        if method.as_deref() == Some("notifications/cancelled") {
            if let Some(id) = body
                .get("params")
                .and_then(|params| params.get("requestId"))
                .and_then(Value::as_u64)
            {
                state.cancelled.push(id);
                shared.wake.notify_all();
            }
        }
        fail_cancel = state.fail_cancel && method.as_deref() == Some("notifications/cancelled");
    }

    let Some(method) = method.as_deref() else {
        // Response to a server-initiated request.
        write_response(stream, StubResponse::empty(202));
        return;
    };
    match method {
        "initialize" => {
            let protocol = body
                .get("params")
                .and_then(|params| params.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION);
            let response = json!({
                "jsonrpc": "2.0",
                "id": record.id(),
                "result": {
                    "protocolVersion": protocol,
                    "capabilities": {"tools": {"listChanged": true}},
                    "serverInfo": {"name": "http-fixture", "version": "0.1.0"},
                },
            });
            write_response(
                stream,
                StubResponse::json(200, &response).with_header("Mcp-Session-Id", SESSION_ID),
            );
        }
        "notifications/initialized" => {
            write_response(stream, StubResponse::empty(202));
        }
        "notifications/cancelled" => {
            if fail_cancel {
                write_response(
                    stream,
                    StubResponse::json(500, &json!({"error": "cancel failed"})),
                );
            } else {
                write_response(stream, StubResponse::empty(202));
            }
        }
        "tools/list" => {
            let cursor = body
                .get("params")
                .and_then(|params| params.get("cursor"))
                .and_then(Value::as_str);
            let result = if cursor.is_none() {
                json!({
                    "tools": [
                        {
                            "name": "echo",
                            "description": "Echo a message",
                            "inputSchema": {
                                "type": "object",
                                "properties": {"message": {"type": "string"}},
                                "required": ["message"],
                            },
                        },
                        {
                            "name": "sse",
                            "description": "Respond over an SSE stream",
                            "inputSchema": {"type": "object", "properties": {}},
                        },
                    ],
                    "nextCursor": "page2",
                })
            } else {
                json!({
                    "tools": [
                        {
                            "name": "slow",
                            "description": "Wait for cancellation or timeout",
                            "inputSchema": {"type": "object", "properties": {}},
                        },
                    ],
                })
            };
            let mut events = String::new();
            if shared.state.lock().unwrap().emit_list_changed {
                events.push_str(&sse_event(&json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/tools/list_changed",
                })));
            }
            events.push_str(&sse_event(&json!({
                "jsonrpc": "2.0",
                "id": record.id(),
                "result": result,
            })));
            write_response(stream, StubResponse::sse(events));
        }
        "tools/call" => match record.tool().unwrap_or_default() {
            "echo" => {
                let arguments = body
                    .get("params")
                    .and_then(|params| params.get("arguments"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let message = arguments
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("ok");
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": record.id(),
                    "result": {
                        "content": [{"type": "text", "text": message}],
                        "structuredContent": {
                            "echo": message,
                            "arguments": arguments,
                        },
                    },
                });
                write_response(stream, StubResponse::json(200, &response));
            }
            "sse" => {
                let mut events = sse_event(&json!({
                    "jsonrpc": "2.0",
                    "id": 9001,
                    "method": "sampling/createMessage",
                    "params": {"messages": []},
                }));
                events.push_str(&sse_event(&text_result(
                    record.id().unwrap_or_default(),
                    "sse ok",
                )));
                write_response(stream, StubResponse::sse(events));
            }
            "slow" => {
                let request_id = record.id().unwrap_or_default();
                let mut state = shared.state.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(10);
                while !state.stop && !state.cancelled.contains(&request_id) {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let (guard, _) = shared.wake.wait_timeout(state, deadline - now).unwrap();
                    state = guard;
                }
                drop(state);
                write_response(
                    stream,
                    StubResponse::json(200, &text_result(request_id, "slow done")),
                );
            }
            other => {
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": record.id(),
                    "error": {"code": -32602, "message": format!("Unknown tool: {other}")},
                });
                write_response(stream, StubResponse::json(200, &response));
            }
        },
        _ => {
            let response = json!({
                "jsonrpc": "2.0",
                "id": record.id(),
                "error": {"code": -32601, "message": "Method not found"},
            });
            write_response(stream, StubResponse::json(200, &response));
        }
    }
}

struct McpFixture {
    _tmp: tempfile::TempDir,
    socket: PathBuf,
    runtime: Runtime,
    manager: Arc<McpManager>,
    handle: Option<CtlServerHandle>,
    server: Option<StubServer>,
}

impl McpFixture {
    fn start(server: StubServer, bearer_token_env: Option<&str>, timeout: Duration) -> Self {
        let config = McpServerConfig::http(server.url(), bearer_token_env.map(str::to_string));
        Self::build(
            BTreeMap::from([("fixture".to_string(), config)]),
            timeout,
            Some(server),
        )
    }

    fn start_only(servers: BTreeMap<String, McpServerConfig>, timeout: Duration) -> Self {
        Self::build(servers, timeout, None)
    }

    fn build(
        servers: BTreeMap<String, McpServerConfig>,
        timeout: Duration,
        server: Option<StubServer>,
    ) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(&tmp.path().join("sessions")).unwrap();
        let socket = tmp.path().join("brokk.sock");
        let manager = Arc::new(
            McpManager::new(McpConfig {
                enabled: true,
                workspace_servers: false,
                servers,
            })
            .with_timeout(timeout),
        );
        let handler: Arc<dyn CtlHandler> =
            Arc::new(McpCtl::new(MockCtl, manager.clone(), session.clone()));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = {
            let _guard = runtime.enter();
            CtlServer::start(socket.clone(), handler).expect("start ctl server")
        };
        Self {
            _tmp: tmp,
            socket,
            runtime,
            manager,
            handle: Some(handle),
            server,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::cargo_bin("brokk").unwrap();
        command.env("BROKK_SOCK", &self.socket);
        command
    }

    fn server(&self) -> &StubServer {
        self.server.as_ref().expect("fixture has stub server")
    }
}

impl Drop for McpFixture {
    fn drop(&mut self) {
        self.runtime.block_on(self.manager.shutdown());
        if let Some(handle) = self.handle.take() {
            let _ = self.runtime.block_on(handle.shutdown());
        }
    }
}

fn parse_stdout(output: &std::process::Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("stdout must be exactly one JSON value")
}

#[test]
fn http_list_describe_call_cover_json_sse_and_session_propagation() {
    let fixture = McpFixture::start(StubServer::start(), None, Duration::from_secs(5));

    let listed = fixture.command().args(["mcp", "list"]).output().unwrap();
    assert!(listed.status.success(), "{listed:?}");
    let value = parse_stdout(&listed);
    let server = &value["servers"][0];
    assert_eq!(server["name"], "fixture");
    assert_eq!(server["transport"], "http");
    assert_eq!(server["provenance"], "user");
    assert_eq!(server["available"], true);
    let tool_names: Vec<&str> = server["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(tool_names, vec!["echo", "sse", "slow"]);

    let described = fixture
        .command()
        .args(["mcp", "describe", "fixture", "echo"])
        .output()
        .unwrap();
    assert!(described.status.success(), "{described:?}");
    let value = parse_stdout(&described);
    assert_eq!(value["tool"]["name"], "echo");
    assert_eq!(
        value["tool"]["inputSchema"]["properties"]["message"]["type"],
        "string"
    );

    let called = fixture
        .command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin(r#"{"message":"hello-http"}"#)
        .output()
        .unwrap();
    assert!(called.status.success(), "{called:?}");
    let value = parse_stdout(&called);
    assert_eq!(value["content"][0]["text"], "hello-http");
    assert_eq!(
        value["structuredContent"]["arguments"]["message"],
        "hello-http"
    );

    let called = fixture
        .command()
        .args(["mcp", "call", "fixture", "sse"])
        .write_stdin("{}")
        .output()
        .unwrap();
    assert!(called.status.success(), "{called:?}");
    let value = parse_stdout(&called);
    assert_eq!(value["content"][0]["text"], "sse ok");
    assert!(
        fixture
            .server()
            .wait_until(Duration::from_secs(5), |state| {
                state.server_responses.iter().any(|response| {
                    response.get("id").and_then(Value::as_u64) == Some(9001)
                        && response.get("error").is_some()
                })
            }),
        "server request was not declined: {:?}",
        fixture.server().server_responses()
    );

    let requests = fixture.server().requests();
    let initialize = requests
        .iter()
        .find(|record| record.method() == Some("initialize"))
        .expect("initialize request");
    assert_eq!(initialize.header("content-type"), Some("application/json"));
    let accept = initialize.header("accept").unwrap_or_default();
    assert!(accept.contains("application/json"), "{accept}");
    assert!(accept.contains("text/event-stream"), "{accept}");
    assert_eq!(initialize.header(SESSION_HEADER), None);
    assert_eq!(initialize.header("authorization"), None);

    let tools_list = requests
        .iter()
        .find(|record| record.method() == Some("tools/list"))
        .expect("tools/list request");
    assert_eq!(tools_list.header(SESSION_HEADER), Some(SESSION_ID));
    assert_eq!(tools_list.header(PROTOCOL_HEADER), Some(PROTOCOL_VERSION));

    for record in requests
        .iter()
        .filter(|record| record.method() != Some("initialize"))
    {
        assert_eq!(record.header(SESSION_HEADER), Some(SESSION_ID));
        assert_eq!(record.header(PROTOCOL_HEADER), Some(PROTOCOL_VERSION));
    }
}

#[test]
fn http_bearer_token_is_attached_and_never_printed() {
    let variable = "BROKK_TEST_HTTP_BEARER_TOKEN";
    let token = "top-secret-http-token-value";
    std::env::set_var(variable, token);
    let fixture = McpFixture::start(
        StubServer::start_with_auth(Some(&format!("Bearer {token}"))),
        Some(variable),
        Duration::from_secs(5),
    );

    let output = fixture
        .command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin(r#"{"message":"authorized"}"#)
        .output()
        .unwrap();
    std::env::remove_var(variable);
    assert!(output.status.success(), "{output:?}");
    let value = parse_stdout(&output);
    assert_eq!(value["content"][0]["text"], "authorized");
    assert!(!String::from_utf8_lossy(&output.stdout).contains(token));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(token));

    let expected_auth = format!("Bearer {token}");
    let requests = fixture.server().requests();
    assert!(!requests.is_empty());
    for record in &requests {
        assert_eq!(record.header("authorization"), Some(expected_auth.as_str()));
    }
}

#[test]
fn missing_bearer_env_and_auth_failure_are_secret_free_unavailable() {
    let missing = "BROKK_TEST_HTTP_MISSING_BEARER";
    std::env::remove_var(missing);
    let fixture = McpFixture::start(StubServer::start(), Some(missing), Duration::from_secs(5));
    let output = fixture
        .command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin("{}")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unavailable"), "{stderr}");
    assert!(stderr.contains(missing), "{stderr}");
    assert!(fixture.server().requests().is_empty());
    drop(fixture);

    let variable = "BROKK_TEST_HTTP_WRONG_BEARER";
    let token = "sensitive-wrong-token-value";
    std::env::set_var(variable, token);
    let fixture = McpFixture::start(
        StubServer::start_with_auth(Some("Bearer expected-other-token")),
        Some(variable),
        Duration::from_secs(5),
    );
    let output = fixture
        .command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin("{}")
        .output()
        .unwrap();
    std::env::remove_var(variable);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unavailable"), "{stderr}");
    assert!(
        stderr.contains("401") || stderr.contains("authentication"),
        "{stderr}"
    );
    assert!(!stderr.contains(token), "{stderr}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains(token));
}

#[test]
fn unreachable_http_server_is_unavailable_and_list_does_not_fail() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let config = McpServerConfig::http(format!("http://{addr}/mcp"), None);
    let fixture = McpFixture::start_only(
        BTreeMap::from([("fixture".to_string(), config)]),
        Duration::from_secs(2),
    );

    let output = fixture
        .command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin("{}")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unavailable"), "{stderr}");
    assert!(!stderr.contains("panic"), "{stderr}");

    let listed = fixture.command().args(["mcp", "list"]).output().unwrap();
    assert!(listed.status.success(), "{listed:?}");
    let value = parse_stdout(&listed);
    assert_eq!(value["servers"][0]["transport"], "http");
    assert_eq!(value["servers"][0]["available"], false);
    assert!(value["servers"][0]["error"]
        .as_str()
        .unwrap_or_default()
        .contains("unavailable"));
}

#[test]
fn http_timeout_sends_cancellation_and_connection_remains_usable() {
    let fixture = McpFixture::start(StubServer::start(), None, Duration::from_millis(250));
    let output = fixture
        .command()
        .args(["mcp", "call", "fixture", "slow"])
        .write_stdin("{}")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("timed out"));

    let slow_id = fixture
        .server()
        .wait_for_tool_call("slow", Duration::from_secs(2))
        .expect("stub never saw slow call");
    assert!(
        fixture
            .server()
            .wait_for_cancel(slow_id, Duration::from_secs(5)),
        "timeout did not POST notifications/cancelled"
    );

    let called = fixture
        .command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin(r#"{"message":"after timeout"}"#)
        .output()
        .unwrap();
    assert!(called.status.success(), "{called:?}");
    let value = parse_stdout(&called);
    assert_eq!(value["content"][0]["text"], "after timeout");

    let requests = fixture.server().requests();
    let cancel = requests
        .iter()
        .find(|record| record.method() == Some("notifications/cancelled"))
        .expect("stub did not receive cancellation request");
    assert_eq!(cancel.header(SESSION_HEADER), Some(SESSION_ID));
}

#[test]
fn failed_cancel_notification_post_does_not_kill_the_connection() {
    let fixture = McpFixture::start(StubServer::start(), None, Duration::from_millis(250));
    fixture.server().set_fail_cancel();
    let output = fixture
        .command()
        .args(["mcp", "call", "fixture", "slow"])
        .write_stdin("{}")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("timed out"));

    let slow_id = fixture
        .server()
        .wait_for_tool_call("slow", Duration::from_secs(2))
        .expect("stub never saw slow call");
    assert!(
        fixture
            .server()
            .wait_for_cancel(slow_id, Duration::from_secs(5)),
        "timeout did not POST notifications/cancelled"
    );
    let cancel_responded = fixture
        .server()
        .wait_until(Duration::from_secs(5), |state| {
            state
                .requests
                .iter()
                .filter(|record| record.method() == Some("notifications/cancelled"))
                .count()
                >= 1
        });
    assert!(cancel_responded, "stub never recorded cancellation");
    // Give the client task time to observe the 500 cancellation response.
    std::thread::sleep(Duration::from_millis(150));

    let called = fixture
        .command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin(r#"{"message":"after failed cancel"}"#)
        .output()
        .unwrap();
    assert!(called.status.success(), "{called:?}");
    let value = parse_stdout(&called);
    assert_eq!(value["content"][0]["text"], "after failed cancel");

    let requests = fixture.server().requests();
    let initialize_count = requests
        .iter()
        .filter(|record| record.method() == Some("initialize"))
        .count();
    assert_eq!(
        initialize_count, 1,
        "failed cancellation POST must not tear down and respawn the connection: {requests:?}"
    );
}

#[test]
fn killing_client_posts_cancellation_and_connection_stays_usable() {
    let fixture = McpFixture::start(StubServer::start(), None, Duration::from_secs(10));
    let mut child = StdCommand::new(env!("CARGO_BIN_EXE_brokk"))
        .args(["mcp", "call", "fixture", "slow"])
        .env("BROKK_SOCK", &fixture.socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        stdin.write_all(b"{}").unwrap();
    }
    drop(child.stdin.take());
    let slow_id = fixture
        .server()
        .wait_for_tool_call("slow", Duration::from_secs(5))
        .expect("stub never saw slow call");
    child.kill().unwrap();
    let _ = child.wait();
    assert!(
        fixture
            .server()
            .wait_for_cancel(slow_id, Duration::from_secs(5)),
        "killing client did not POST notifications/cancelled"
    );

    let called = fixture
        .command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin(r#"{"message":"after cancel"}"#)
        .output()
        .unwrap();
    assert!(called.status.success(), "{called:?}");
    let value = parse_stdout(&called);
    assert_eq!(value["content"][0]["text"], "after cancel");
}

#[test]
fn sse_list_changed_notification_reaches_manager_hook() {
    let fixture = McpFixture::start(StubServer::start(), None, Duration::from_secs(5));
    fixture.server().set_emit_list_changed(true);
    let mut changes = fixture.manager.subscribe_list_changed();
    let baseline = changes.borrow_and_update().generation;
    let outcome = fixture.runtime.block_on(async {
        let changed = changes.changed();
        tokio::pin!(changed);
        let list = fixture.manager.list(None);
        tokio::pin!(list);
        tokio::select! {
            result = &mut changed => {
                assert!(result.is_ok(), "list-changed channel closed");
                true
            }
            result = &mut list => {
                assert!(result.is_ok(), "list failed: {result:?}");
                false
            }
        }
    });
    assert!(
        outcome,
        "tools/list_changed notification did not reach manager hook"
    );
    let event = changes.borrow_and_update().clone();
    assert_eq!(event.server, "fixture");
    assert!(event.generation > baseline);
}

#[test]
fn http_config_validation_errors_name_server_and_hide_url_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        r#"
[mcp.servers.remote]
transport = "http"
url = "http://user:url-secret@127.0.0.1:9/mcp"
"#,
    )
    .unwrap();
    let error = brokk::config::Config::load_from(&path)
        .unwrap_err()
        .to_string();
    assert!(error.contains("remote"), "{error}");
    assert!(!error.contains("url-secret"), "{error}");
}
