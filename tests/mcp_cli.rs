//! Binary-level tests for `brokk mcp` over the real CtlServer, shared
//! McpManager, and a fixture stdio MCP server script.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use async_trait::async_trait;
use brokk::config::{McpConfig, McpServerConfig};
use brokk::ctl::{CtlError, CtlHandler, CtlResult, CtlServer, CtlServerHandle};
use brokk::mcp::{McpCtl, McpManager};
use brokk::session::Session;
use predicates::prelude::*;
use serde_json::{json, Value};
use tokio::runtime::Runtime;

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

fn fixture_script() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mcp_server.py")
        .to_string_lossy()
        .into_owned()
}

fn stdio_server(script: &str, env_from: Vec<&str>) -> McpServerConfig {
    McpServerConfig::stdio(
        "python3",
        vec![script.to_string()],
        env_from.into_iter().map(str::to_string).collect(),
    )
}

fn stdio_server_with_args(
    script: &str,
    extra_args: Vec<String>,
    env_from: Vec<&str>,
) -> McpServerConfig {
    let mut args = vec![script.to_string()];
    args.extend(extra_args);
    McpServerConfig::stdio(
        "python3",
        args,
        env_from.into_iter().map(str::to_string).collect(),
    )
}

struct McpFixture {
    _tmp: tempfile::TempDir,
    session: Session,
    socket: PathBuf,
    runtime: Runtime,
    manager: Arc<McpManager>,
    handle: Option<CtlServerHandle>,
}

impl McpFixture {
    fn start() -> Self {
        let servers = BTreeMap::from([(
            "fixture".to_string(),
            stdio_server(&fixture_script(), Vec::new()),
        )]);
        Self::start_with(servers, Duration::from_secs(10))
    }

    fn start_with(servers: BTreeMap<String, McpServerConfig>, timeout: Duration) -> Self {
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
            session,
            socket,
            runtime,
            manager,
            handle: Some(handle),
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::cargo_bin("brokk").unwrap();
        command.env("BROKK_SOCK", &self.socket);
        command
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

/// Two real session sockets (main + subagent) served by separate session-bound
/// `McpCtl` handlers over one shared `McpManager`.
struct SharedMcpFixture {
    _tmp: tempfile::TempDir,
    sessions: [Session; 2],
    sockets: [PathBuf; 2],
    runtime: Runtime,
    manager: Arc<McpManager>,
    handles: Vec<Option<CtlServerHandle>>,
}

impl SharedMcpFixture {
    fn start(servers: BTreeMap<String, McpServerConfig>, timeout: Duration) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let main_session = Session::create_in(&tmp.path().join("main-sessions")).unwrap();
        let sub_session = Session::create_in(&tmp.path().join("sub-sessions")).unwrap();
        let main_socket = main_session.dir().join("main.sock");
        let sub_socket = sub_session.dir().join("sub.sock");
        let manager = Arc::new(
            McpManager::new(McpConfig {
                enabled: true,
                workspace_servers: false,
                servers,
            })
            .with_timeout(timeout),
        );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let mut handles = Vec::new();
        for (socket, session) in [
            (main_socket.clone(), main_session.clone()),
            (sub_socket.clone(), sub_session.clone()),
        ] {
            let handler: Arc<dyn CtlHandler> =
                Arc::new(McpCtl::new(MockCtl, manager.clone(), session.clone()));
            let handle = {
                let _guard = runtime.enter();
                CtlServer::start(socket, handler).expect("start shared ctl server")
            };
            handles.push(Some(handle));
        }
        Self {
            _tmp: tmp,
            sessions: [main_session, sub_session],
            sockets: [main_socket, sub_socket],
            runtime,
            manager,
            handles,
        }
    }

    fn command(&self, socket_index: usize) -> Command {
        let mut command = Command::cargo_bin("brokk").unwrap();
        command.env("BROKK_SOCK", &self.sockets[socket_index]);
        command
    }
}

impl Drop for SharedMcpFixture {
    fn drop(&mut self) {
        self.runtime.block_on(self.manager.shutdown());
        for handle in self.handles.iter_mut().filter_map(Option::take) {
            let _ = self.runtime.block_on(handle.shutdown());
        }
    }
}

fn bare_command() -> Command {
    let mut command = Command::cargo_bin("brokk").unwrap();
    command.env_remove("BROKK_SOCK");
    command
}

fn parse_stdout(output: &std::process::Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("stdout must be exactly one JSON value")
}

fn poll_file_contains(path: &Path, needle: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(path) {
            if text.contains(needle) {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

#[test]
fn call_happy_path_reads_json_args_and_prints_normalized_json() {
    let fixture = McpFixture::start();
    fixture
        .command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin(r#"{"message":"hello"}"#)
        .assert()
        .success()
        .stdout(predicate::function(|bytes: &[u8]| {
            let value: Value = serde_json::from_slice(bytes).unwrap();
            value["content"][0]["text"] == "hello"
                && value["structuredContent"]["arguments"]["message"] == "hello"
        }));
}

#[test]
fn call_empty_stdin_means_empty_object() {
    let fixture = McpFixture::start();
    let output = fixture
        .command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin("  \n")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let value = parse_stdout(&output);
    assert_eq!(value["content"][0]["text"], "ok");
    assert_eq!(value["structuredContent"]["arguments"], json!({}));
}

#[test]
fn call_is_error_exits_1_with_stderr_and_no_stdout() {
    let fixture = McpFixture::start();
    fixture
        .command()
        .args(["mcp", "call", "fixture", "fail"])
        .write_stdin("{}")
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("tool exploded"));
}

#[test]
fn is_error_text_mentioning_unknown_tool_stays_protocol_error_exit_1() {
    let fixture = McpFixture::start();
    fixture
        .command()
        .args(["mcp", "call", "fixture", "fail"])
        .write_stdin(r#"{"message":"Unknown tool: ghost"}"#)
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("Unknown tool: ghost"))
        .stderr(predicate::str::contains("failed"));
}

#[test]
fn bad_usage_exits_2_for_invalid_json_missing_args_and_no_command() {
    let fixture = McpFixture::start();
    for stdin in ["[]", "not json", "null", "\"text\""] {
        fixture
            .command()
            .args(["mcp", "call", "fixture", "echo"])
            .write_stdin(stdin)
            .assert()
            .code(2)
            .stderr(predicate::str::contains("JSON object"));
    }
    bare_command()
        .args(["mcp", "call", "fixture"])
        .assert()
        .code(2);
    bare_command().arg("mcp").assert().code(2);
}

#[test]
fn missing_or_nonexistent_socket_exits_3() {
    bare_command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin("{}")
        .assert()
        .code(3)
        .stderr(predicate::str::contains("BROKK_SOCK"));

    let dir = tempfile::tempdir().unwrap();
    bare_command()
        .env("BROKK_SOCK", dir.path().join("missing.sock"))
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin("{}")
        .assert()
        .code(3)
        .stderr(predicate::str::contains("cannot connect"));
}

#[test]
fn unknown_server_and_tool_exit_4_with_actionable_hints() {
    let fixture = McpFixture::start();
    fixture
        .command()
        .args(["mcp", "call", "missing", "echo"])
        .write_stdin("{}")
        .assert()
        .code(4)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("missing"))
        .stderr(predicate::str::contains("brokk mcp list"))
        .stderr(predicate::str::contains("brokk mcp describe"));

    fixture
        .command()
        .args(["mcp", "call", "fixture", "no_such_tool"])
        .write_stdin("{}")
        .assert()
        .code(4)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("no_such_tool"))
        .stderr(predicate::str::contains("brokk mcp describe"));

    fixture
        .command()
        .args(["mcp", "describe", "fixture", "no_such_tool"])
        .assert()
        .code(4)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("no_such_tool"))
        .stderr(predicate::str::contains("brokk mcp describe"))
        .stderr(predicate::str::contains("brokk mcp list"));

    fixture
        .command()
        .args(["mcp", "list", "--server", "missing"])
        .assert()
        .code(4)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("missing"))
        .stderr(predicate::str::contains("brokk mcp list"))
        .stderr(predicate::str::contains("brokk mcp describe"));

    fixture
        .command()
        .args(["mcp", "describe", "missing"])
        .assert()
        .code(4)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("missing"))
        .stderr(predicate::str::contains("brokk mcp list"))
        .stderr(predicate::str::contains("brokk mcp describe"));
}

#[test]
fn binary_blocks_are_saved_under_session_temp_and_base64_is_never_printed() {
    let fixture = McpFixture::start();
    let output = fixture
        .command()
        .args(["mcp", "call", "fixture", "binary"])
        .write_stdin("{}")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    for encoded in ["UE5HLURBVEE=", "QVVESU8tREFUQQ==", "UkVTT1VSQ0UtREFUQQ=="] {
        assert!(!stdout.contains(encoded), "raw base64 leaked: {stdout}");
    }
    let value = parse_stdout(&output);
    assert_eq!(value["content"][0]["text"], "binary result");
    assert_eq!(value["structuredContent"]["kind"], "binary");

    let image_path = value["content"][1]["path"].as_str().unwrap();
    assert_eq!(std::fs::read(image_path).unwrap(), b"PNG-DATA");
    assert!(image_path.starts_with(fixture.session.dir().join("mcp").to_string_lossy().as_ref()));
    let audio_path = value["content"][2]["path"].as_str().unwrap();
    assert_eq!(std::fs::read(audio_path).unwrap(), b"AUDIO-DATA");
    let resource_path = value["content"][3]["resource"]["path"].as_str().unwrap();
    assert_eq!(std::fs::read(resource_path).unwrap(), b"RESOURCE-DATA");
}

#[test]
fn invalid_binary_content_is_a_protocol_error_without_leaking_payload() {
    let fixture = McpFixture::start();
    fixture
        .command()
        .args(["mcp", "call", "fixture", "invalid_binary"])
        .write_stdin("{}")
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("invalid base64"))
        .stderr(predicate::str::contains("not*base64").not());
}

#[test]
fn killing_the_client_cancels_the_in_flight_request_and_manager_stays_usable() {
    let dir = tempfile::tempdir().unwrap();
    let cancel_log = dir.path().join("cancel.log");
    let start_log = dir.path().join("start.log");
    let server = stdio_server_with_args(
        &fixture_script(),
        vec![
            "--cancel-log".to_string(),
            cancel_log.to_string_lossy().into_owned(),
            "--start-log".to_string(),
            start_log.to_string_lossy().into_owned(),
        ],
        Vec::new(),
    );
    let fixture = McpFixture::start_with(
        BTreeMap::from([("fixture".to_string(), server)]),
        Duration::from_secs(10),
    );

    let mut child = StdCommand::new(env!("CARGO_BIN_EXE_brokk"))
        .args(["mcp", "call", "fixture", "slow"])
        .env("BROKK_SOCK", &fixture.socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    {
        use std::io::Write as _;
        let stdin = child.stdin.as_mut().unwrap();
        stdin.write_all(b"{}").unwrap();
    }
    drop(child.stdin.take());
    assert!(
        poll_file_contains(&start_log, "start ", Duration::from_secs(5)),
        "fixture server never saw slow call"
    );
    child.kill().unwrap();
    let _ = child.wait();
    assert!(
        poll_file_contains(&cancel_log, "cancelled ", Duration::from_secs(5)),
        "fixture server never saw cancellation"
    );

    fixture
        .command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin(r#"{"message":"after cancel"}"#)
        .assert()
        .success()
        .stdout(predicate::str::contains("after cancel"));
}

#[test]
fn per_call_timeout_is_enforced_and_sends_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let cancel_log = dir.path().join("cancel-timeout.log");
    let start_log = dir.path().join("start-timeout.log");
    let server = stdio_server_with_args(
        &fixture_script(),
        vec![
            "--cancel-log".to_string(),
            cancel_log.to_string_lossy().into_owned(),
            "--start-log".to_string(),
            start_log.to_string_lossy().into_owned(),
        ],
        Vec::new(),
    );
    let fixture = McpFixture::start_with(
        BTreeMap::from([("fixture".to_string(), server)]),
        Duration::from_millis(250),
    );

    fixture
        .command()
        .args(["mcp", "call", "fixture", "slow"])
        .write_stdin("{}")
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("timed out"));
    assert!(
        poll_file_contains(&cancel_log, "cancelled ", Duration::from_secs(5)),
        "timeout did not send notifications/cancelled"
    );

    fixture
        .command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin(r#"{"message":"after timeout"}"#)
        .assert()
        .success()
        .stdout(predicate::str::contains("after timeout"));
}

#[test]
fn per_server_timeout_secs_overrides_manager_default_for_calls() {
    let dir = tempfile::tempdir().unwrap();
    let cancel_log = dir.path().join("cancel-per-server.log");
    let start_log = dir.path().join("start-per-server.log");
    let mut server = stdio_server_with_args(
        &fixture_script(),
        vec![
            "--cancel-log".to_string(),
            cancel_log.to_string_lossy().into_owned(),
            "--start-log".to_string(),
            start_log.to_string_lossy().into_owned(),
        ],
        Vec::new(),
    );
    server.timeout_secs = Some(1);
    let fixture = McpFixture::start_with(
        BTreeMap::from([("fixture".to_string(), server)]),
        Duration::from_secs(10),
    );

    let started = Instant::now();
    fixture
        .command()
        .args(["mcp", "call", "fixture", "slow"])
        .write_stdin("{}")
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("timed out after 1000 ms"));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "per-server timeout did not override the 10s manager default: {:?}",
        started.elapsed()
    );
    assert!(
        poll_file_contains(&cancel_log, "cancelled ", Duration::from_secs(5)),
        "per-server timeout did not send notifications/cancelled"
    );

    fixture
        .command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin(r#"{"message":"after server timeout"}"#)
        .assert()
        .success()
        .stdout(predicate::str::contains("after server timeout"));
}

#[test]
fn server_crash_is_contained_and_next_call_respawns() {
    let fixture = McpFixture::start();
    fixture
        .command()
        .args(["mcp", "call", "fixture", "crash"])
        .write_stdin("{}")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("unavailable"))
        .stderr(predicate::str::contains("panic").not());

    fixture
        .command()
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin(r#"{"message":"respawned"}"#)
        .assert()
        .success()
        .stdout(predicate::str::contains("respawned"));
}

#[test]
fn failed_spawn_is_reported_as_unavailable_without_crashing() {
    let bad = McpServerConfig::stdio(
        "definitely-not-a-real-brokk-mcp-command",
        Vec::new(),
        Vec::new(),
    );
    let fixture = McpFixture::start_with(
        BTreeMap::from([("broken".to_string(), bad)]),
        Duration::from_secs(1),
    );
    fixture
        .command()
        .args(["mcp", "call", "broken", "echo"])
        .write_stdin("{}")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("unavailable"));

    let output = fixture.command().args(["mcp", "list"]).output().unwrap();
    assert!(
        output.status.success(),
        "list must not fail for unavailable server"
    );
    let value = parse_stdout(&output);
    assert_eq!(value["servers"][0]["name"], "broken");
    assert_eq!(value["servers"][0]["available"], false);
    assert_eq!(value["servers"][0]["tools"], json!([]));
    assert!(value["servers"][0]["error"]
        .as_str()
        .unwrap()
        .contains("unavailable"));

    let per_server = fixture
        .command()
        .args(["mcp", "list", "--server", "broken"])
        .output()
        .unwrap();
    assert!(
        per_server.status.success(),
        "per-server list must not fail for unavailable server: {per_server:?}"
    );
    let value = parse_stdout(&per_server);
    assert_eq!(value["servers"].as_array().unwrap().len(), 1);
    assert_eq!(value["servers"][0]["name"], "broken");
    assert_eq!(value["servers"][0]["available"], false);
    assert_eq!(value["servers"][0]["tools"], json!([]));
    assert!(value["servers"][0]["error"]
        .as_str()
        .unwrap()
        .contains("unavailable"));

    fixture
        .command()
        .args(["mcp", "describe", "broken"])
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("broken"))
        .stderr(predicate::str::contains("unavailable"))
        .stderr(predicate::str::contains("panic").not());

    fixture
        .command()
        .args(["mcp", "describe", "broken", "echo"])
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("unavailable"))
        .stderr(predicate::str::contains("panic").not());
}

#[test]
fn list_and_describe_print_json_and_paginate_tools() {
    let fixture = McpFixture::start();
    let output = fixture.command().args(["mcp", "list"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let list_stdout = String::from_utf8(output.stdout.clone()).unwrap();
    assert!(
        !list_stdout.contains("inputSchema"),
        "list must not print full schemas: {list_stdout}"
    );
    assert!(!list_stdout.contains("\"properties\""));
    assert!(!list_stdout.contains("\"required\""));
    let value = parse_stdout(&output);
    let server = &value["servers"][0];
    assert_eq!(server["name"], "fixture");
    assert_eq!(server["provenance"], "user");
    assert_eq!(server["available"], true);
    let tools = server["tools"].as_array().unwrap();
    let tool_names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(tool_names.contains(&"sampling"), "{tool_names:?}");
    assert!(tool_names.contains(&"echo"), "{tool_names:?}");
    for tool in tools {
        let fields = tool.as_object().unwrap();
        assert_eq!(fields.len(), 2, "list only has name/description: {tool}");
        assert!(tool.get("inputSchema").is_none());
        assert!(!tool["description"].as_str().unwrap().is_empty());
        assert!(!tool["description"].as_str().unwrap().contains('\n'));
    }
    let structured = tools
        .iter()
        .find(|tool| tool["name"] == "structured")
        .unwrap();
    assert_eq!(
        structured["description"],
        "Return structured content across multiple lines"
    );
    let echo = tools.iter().find(|tool| tool["name"] == "echo").unwrap();
    assert_eq!(echo["description"], "Echo a message");

    let described = fixture
        .command()
        .args(["mcp", "describe", "fixture", "echo"])
        .output()
        .unwrap();
    assert!(described.status.success(), "{described:?}");
    let value = parse_stdout(&described);
    assert_eq!(value["tool"]["name"], "echo");
    assert_eq!(value["tool"]["description"], "Echo a message");
    assert_eq!(
        value["tool"]["inputSchema"]["properties"]["message"]["type"],
        "string"
    );
    assert_eq!(value["tool"]["inputSchema"]["required"], json!(["message"]));

    let all = fixture
        .command()
        .args(["mcp", "describe", "fixture"])
        .output()
        .unwrap();
    assert!(all.status.success(), "{all:?}");
    let value = parse_stdout(&all);
    let tools = value["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 9);
    for tool in tools {
        assert!(tool["name"].as_str().is_some_and(|name| !name.is_empty()));
        assert!(tool["description"].is_string());
        let schema = tool["inputSchema"].as_object().unwrap();
        assert_eq!(schema["type"], "object");
        assert!(schema.get("properties").is_some());
    }
    let structured = tools
        .iter()
        .find(|tool| tool["name"] == "structured")
        .unwrap();
    assert_eq!(
        structured["description"],
        "Return structured content\nacross multiple lines"
    );

    let filtered = fixture
        .command()
        .args(["mcp", "list", "--server", "fixture"])
        .output()
        .unwrap();
    assert!(filtered.status.success(), "{filtered:?}");
    let value = parse_stdout(&filtered);
    assert_eq!(value["servers"].as_array().unwrap().len(), 1);
    assert_eq!(value["servers"][0]["name"], "fixture");
    assert_eq!(value["servers"][0]["available"], true);
}

#[test]
fn list_and_describe_spawn_lazily_and_reuse_the_shared_connection() {
    let dir = tempfile::tempdir().unwrap();
    let listed_init = dir.path().join("listed-init.log");
    let described_init = dir.path().join("described-init.log");
    let listed = stdio_server_with_args(
        &fixture_script(),
        vec![
            "--init-log".to_string(),
            listed_init.to_string_lossy().into_owned(),
        ],
        Vec::new(),
    );
    let described = stdio_server_with_args(
        &fixture_script(),
        vec![
            "--init-log".to_string(),
            described_init.to_string_lossy().into_owned(),
        ],
        Vec::new(),
    );
    let fixture = McpFixture::start_with(
        BTreeMap::from([
            ("listed".to_string(), listed),
            ("described".to_string(), described),
        ]),
        Duration::from_secs(5),
    );
    assert!(
        !listed_init.exists() && !described_init.exists(),
        "servers must not spawn when the manager is constructed"
    );

    let output = fixture
        .command()
        .args(["mcp", "list", "--server", "listed"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let value = parse_stdout(&output);
    assert_eq!(value["servers"].as_array().unwrap().len(), 1);
    assert_eq!(value["servers"][0]["name"], "listed");
    assert!(
        poll_file_contains(&listed_init, "initialize", Duration::from_secs(5)),
        "list did not spawn the requested server lazily"
    );
    assert!(
        !described_init.exists(),
        "listing one server must not spawn another"
    );

    // A second list and a describe reuse the already-spawned connection.
    fixture
        .command()
        .args(["mcp", "list", "--server", "listed"])
        .assert()
        .success();
    fixture
        .command()
        .args(["mcp", "describe", "listed"])
        .assert()
        .success();
    let init_lines = std::fs::read_to_string(&listed_init).unwrap();
    assert_eq!(
        init_lines
            .lines()
            .filter(|line| *line == "initialize")
            .count(),
        1,
        "manager must reuse one connection: {init_lines}"
    );

    let output = fixture
        .command()
        .args(["mcp", "describe", "described"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let value = parse_stdout(&output);
    assert_eq!(value["server"], "described");
    assert_eq!(value["tools"].as_array().unwrap().len(), 9);
    assert!(
        poll_file_contains(&described_init, "initialize", Duration::from_secs(5)),
        "describe did not spawn its server lazily"
    );

    let all = fixture.command().args(["mcp", "list"]).output().unwrap();
    assert!(all.status.success(), "{all:?}");
    let value = parse_stdout(&all);
    assert_eq!(value["servers"].as_array().unwrap().len(), 2);
}

#[test]
fn two_session_sockets_share_one_manager_and_one_server_process() {
    let dir = tempfile::tempdir().unwrap();
    let init_log = dir.path().join("init.log");
    let server = stdio_server_with_args(
        &fixture_script(),
        vec![
            "--init-log".to_string(),
            init_log.to_string_lossy().into_owned(),
        ],
        Vec::new(),
    );
    let fixture = SharedMcpFixture::start(
        BTreeMap::from([("fixture".to_string(), server)]),
        Duration::from_secs(5),
    );

    let main_call = fixture
        .command(0)
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin(r#"{"message":"from-main"}"#)
        .output()
        .unwrap();
    assert!(main_call.status.success(), "{main_call:?}");
    assert_eq!(parse_stdout(&main_call)["content"][0]["text"], "from-main");

    let sub_list = fixture.command(1).args(["mcp", "list"]).output().unwrap();
    assert!(sub_list.status.success(), "{sub_list:?}");
    let listed = parse_stdout(&sub_list);
    assert_eq!(listed["servers"][0]["name"], "fixture");
    assert_eq!(listed["servers"][0]["available"], true);

    let sub_call = fixture
        .command(1)
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin(r#"{"message":"from-sub"}"#)
        .output()
        .unwrap();
    assert!(sub_call.status.success(), "{sub_call:?}");
    assert_eq!(parse_stdout(&sub_call)["content"][0]["text"], "from-sub");

    let main_list = fixture
        .command(0)
        .args(["mcp", "list", "--server", "fixture"])
        .output()
        .unwrap();
    assert!(main_list.status.success(), "{main_list:?}");
    assert_eq!(parse_stdout(&main_list)["servers"][0]["available"], true);

    // Binary content is normalized into the calling session's own temp dir.
    let sub_binary = fixture
        .command(1)
        .args(["mcp", "call", "fixture", "binary"])
        .write_stdin("{}")
        .output()
        .unwrap();
    assert!(sub_binary.status.success(), "{sub_binary:?}");
    let binary = parse_stdout(&sub_binary);
    let image_path = binary["content"][1]["path"].as_str().unwrap();
    assert_eq!(std::fs::read(image_path).unwrap(), b"PNG-DATA");
    assert!(
        image_path.starts_with(
            fixture.sessions[1]
                .dir()
                .join("mcp")
                .to_string_lossy()
                .as_ref()
        ),
        "{image_path}"
    );
    assert!(
        !fixture.sessions[0].dir().join("mcp").exists(),
        "subagent binary artifacts must stay in the subagent session temp dir"
    );

    let init_lines = std::fs::read_to_string(&init_log).unwrap();
    assert_eq!(
        init_lines
            .lines()
            .filter(|line| *line == "initialize")
            .count(),
        1,
        "both session sockets must reuse one server process: {init_lines}"
    );
}

#[test]
fn unavailable_or_failing_shared_server_isolated_across_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let init_log = dir.path().join("init.log");
    let healthy = stdio_server_with_args(
        &fixture_script(),
        vec![
            "--init-log".to_string(),
            init_log.to_string_lossy().into_owned(),
        ],
        Vec::new(),
    );
    let broken = McpServerConfig::stdio(
        "python3",
        vec![
            "-c".to_string(),
            "import sys; sys.stderr.write('boom\\n'); sys.exit(1)".to_string(),
        ],
        Vec::new(),
    );
    let fixture = SharedMcpFixture::start(
        BTreeMap::from([
            ("broken".to_string(), broken),
            ("fixture".to_string(), healthy),
        ]),
        Duration::from_secs(5),
    );

    for socket in [0, 1] {
        fixture
            .command(socket)
            .args(["mcp", "call", "broken", "echo"])
            .write_stdin(r#"{"message":"nope"}"#)
            .assert()
            .code(1)
            .stdout(predicate::str::is_empty());

        fixture
            .command(socket)
            .args(["mcp", "call", "fixture", "fail"])
            .write_stdin("{}")
            .assert()
            .code(1)
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::contains("tool exploded"));
    }

    for (socket, message) in [(0, "main-still-ok"), (1, "sub-still-ok")] {
        let output = fixture
            .command(socket)
            .args(["mcp", "call", "fixture", "echo"])
            .write_stdin(format!(r#"{{"message":"{message}"}}"#))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(parse_stdout(&output)["content"][0]["text"], message);
    }

    let listed = fixture.command(1).args(["mcp", "list"]).output().unwrap();
    assert!(listed.status.success(), "{listed:?}");
    let value = parse_stdout(&listed);
    let servers = value["servers"].as_array().unwrap();
    let broken = servers.iter().find(|s| s["name"] == "broken").unwrap();
    let healthy = servers.iter().find(|s| s["name"] == "fixture").unwrap();
    assert_eq!(broken["available"], false);
    assert!(broken["error"].as_str().is_some_and(|e| !e.is_empty()));
    assert_eq!(healthy["available"], true);

    let init_lines = std::fs::read_to_string(&init_log).unwrap();
    assert_eq!(
        init_lines
            .lines()
            .filter(|line| *line == "initialize")
            .count(),
        1,
        "failure isolation must not respawn the healthy server: {init_lines}"
    );
}

#[test]
fn env_from_resolves_host_variables_without_logging_secrets() {
    std::env::set_var("MCP_TEST_TOKEN", "s3cr3t-value");
    let server = stdio_server(&fixture_script(), vec!["MCP_TEST_TOKEN"]);
    let fixture = McpFixture::start_with(
        BTreeMap::from([("fixture".to_string(), server)]),
        Duration::from_secs(5),
    );
    let output = fixture
        .command()
        .args(["mcp", "call", "fixture", "env"])
        .write_stdin(r#"{"name":"MCP_TEST_TOKEN"}"#)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let value = parse_stdout(&output);
    assert_eq!(value["content"][0]["text"], "present");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("s3cr3t-value"));

    let missing_id = fixture
        .command()
        .args(["mcp", "call", "fixture", "fail"])
        .write_stdin("{}")
        .output()
        .unwrap();
    assert!(!missing_id.status.success());
    assert!(!String::from_utf8_lossy(&missing_id.stderr).contains("s3cr3t-value"));
    std::env::remove_var("MCP_TEST_TOKEN");
}

#[test]
fn sampling_server_request_is_declined_without_hanging_call() {
    let dir = tempfile::tempdir().unwrap();
    let request_log = dir.path().join("requests.log");
    let server = stdio_server_with_args(
        &fixture_script(),
        vec![
            "--server-request-log".to_string(),
            request_log.to_string_lossy().into_owned(),
        ],
        Vec::new(),
    );
    let fixture = McpFixture::start_with(
        BTreeMap::from([("fixture".to_string(), server)]),
        Duration::from_secs(5),
    );
    let output = fixture
        .command()
        .args(["mcp", "call", "fixture", "sampling"])
        .write_stdin("{}")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let value = parse_stdout(&output);
    assert_eq!(value["content"][0]["text"], "sampling declined");
    assert!(
        poll_file_contains(&request_log, "\"id\":9001", Duration::from_secs(5)),
        "server request response not sent"
    );
    let logged = std::fs::read_to_string(&request_log).unwrap();
    assert!(logged.contains("\"error\""), "{logged}");
}

#[test]
fn help_documents_commands_and_exit_codes() {
    bare_command()
        .args(["mcp", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("brokk mcp call"))
        .stdout(predicate::str::contains("brokk mcp list"))
        .stdout(predicate::str::contains("brokk mcp describe"))
        .stdout(predicate::str::contains("4  unknown server or tool"));
    bare_command()
        .args(["mcp", "--list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("brokk mcp call"));
}

#[test]
fn mcp_cli_is_stateless_and_ignores_broken_config() {
    let fixture = McpFixture::start();
    let dir = tempfile::tempdir().unwrap();
    let broken_config = dir.path().join("config.toml");
    std::fs::write(&broken_config, "this is not toml [").unwrap();
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    Command::cargo_bin("brokk")
        .unwrap()
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", path_var)
        .env("BROKK_SOCK", &fixture.socket)
        .env("BROKK_CONFIG", &broken_config)
        .args(["mcp", "call", "fixture", "echo"])
        .write_stdin(r#"{"message":"stateless"}"#)
        .assert()
        .success()
        .stdout(predicate::str::contains("stateless"));
}
