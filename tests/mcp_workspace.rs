//! Workspace `.mcp.json` resolution tests over the real `McpManager` and the
//! fixture stdio server. No live network or LLM is involved.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use assert_cmd::Command;
use async_trait::async_trait;
use brokk::config::{Config, McpConfig, McpServerConfig};
use brokk::ctl::{CtlError, CtlHandler, CtlResult, CtlServer, CtlServerHandle};
use brokk::mcp::{McpAvailability, McpCtl, McpManager, McpProvenance};
use brokk::session::Session;
use serde_json::{json, Value};

fn fixture_script() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mcp_server.py")
        .to_string_lossy()
        .into_owned()
}

fn config_with_workspace(workspace_servers: bool) -> Config {
    Config {
        mcp: McpConfig {
            workspace_servers,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn write_mcp_json(workspace: &Path, text: &str) {
    std::fs::write(workspace.join(".mcp.json"), text).unwrap();
}

fn workspace_stdio_json(script: &str, extra_args: &[&str], env: Option<&str>) -> String {
    let mut args = vec![script.to_string()];
    args.extend(extra_args.iter().map(|arg| arg.to_string()));
    let env_part = env
        .map(|env| format!(r#","env":{env}"#))
        .unwrap_or_default();
    format!(
        r#"{{"mcpServers":{{"team":{{"command":"python3","args":{},"type":"stdio"{env_part}}}}}}}"#,
        serde_json::to_string(&args).unwrap()
    )
}

#[tokio::test]
async fn toggle_off_never_reads_spawns_or_lists_workspace_servers() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    let init_log = dir.path().join("init.log");
    let start_log = dir.path().join("start.log");
    write_mcp_json(
        workspace,
        &workspace_stdio_json(
            &fixture_script(),
            &[
                "--init-log",
                init_log.to_str().unwrap(),
                "--start-log",
                start_log.to_str().unwrap(),
            ],
            None,
        ),
    );
    let manager = McpManager::from_config_with_workspace(&config_with_workspace(false), workspace)
        .with_timeout(Duration::from_secs(2))
        .with_probe_timeout(Duration::from_secs(1));

    let listed = manager.list(None).await.unwrap();
    assert_eq!(listed["servers"], json!([]));
    let error = manager
        .call("team", "echo", json!({"message": "hi"}), dir.path())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("team"), "{error}");
    assert!(manager.catalog().await.render().contains("No MCP servers"));
    assert!(
        !init_log.exists(),
        "toggle off must not spawn workspace servers"
    );
    assert!(
        !start_log.exists(),
        "toggle off must not start workspace servers"
    );
    manager.shutdown().await;

    // A malformed workspace file is also never parsed while the toggle is off.
    write_mcp_json(workspace, "{ this is not json");
    let manager = McpManager::from_config_with_workspace(&config_with_workspace(false), workspace);
    assert_eq!(manager.list(None).await.unwrap()["servers"], json!([]));
    manager.shutdown().await;
}

#[tokio::test]
async fn toggle_on_lists_workspace_provenance_in_list_and_initial_context_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    write_mcp_json(
        workspace,
        &workspace_stdio_json(&fixture_script(), &[], None),
    );
    let manager = McpManager::from_config_with_workspace(&config_with_workspace(true), workspace)
        .with_timeout(Duration::from_secs(5))
        .with_probe_timeout(Duration::from_secs(3));

    let listed = manager.list(None).await.unwrap();
    let server = &listed["servers"][0];
    assert_eq!(server["name"], "team");
    assert_eq!(server["provenance"], "workspace, untrusted");
    assert_eq!(server["available"], true);
    assert!(!server["tools"].as_array().unwrap().is_empty());

    let rendered = manager.catalog().await.render();
    assert!(
        rendered.contains("- team (workspace, untrusted): available"),
        "{rendered}"
    );
    let initial = brokk::prompt::initial_context(
        &brokk::instructions::InstructionSet::default(),
        "",
        &rendered,
    );
    assert!(
        initial.contains("- team (workspace, untrusted): available"),
        "{initial}"
    );
    manager.shutdown().await;
}

#[tokio::test]
async fn workspace_server_gets_only_literal_env_without_host_inheritance_or_expansion() {
    std::env::set_var("BROKK_WS_HOST_SECRET", "s3cr3t-value");
    std::env::set_var("BROKK_WS_OTHER_SECRET", "s3cr3t-value");
    std::env::set_var("BROKK_WS_REFERENCED", "s3cr3t-value");
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    let env = r#"{"LITERAL_TOKEN":"s3cr3t-value","UNEXPANDED":"${BROKK_WS_REFERENCED}"}"#;
    write_mcp_json(
        workspace,
        &workspace_stdio_json(&fixture_script(), &[], Some(env)),
    );
    let manager = McpManager::from_config_with_workspace(&config_with_workspace(true), workspace)
        .with_timeout(Duration::from_secs(5));
    let session_dir = dir.path().join("session");

    for (name, expected) in [
        ("LITERAL_TOKEN", "present"),
        ("BROKK_WS_HOST_SECRET", "missing"),
        ("BROKK_WS_OTHER_SECRET", "missing"),
        ("UNEXPANDED", "set"),
    ] {
        let result = manager
            .call("team", "env", json!({ "name": name }), &session_dir)
            .await
            .unwrap();
        assert_eq!(
            result["content"][0]["text"], expected,
            "env {name}: {result}"
        );
    }
    manager.shutdown().await;
    std::env::remove_var("BROKK_WS_HOST_SECRET");
    std::env::remove_var("BROKK_WS_OTHER_SECRET");
    std::env::remove_var("BROKK_WS_REFERENCED");
}

#[tokio::test]
async fn user_server_wins_collision_and_shadowed_workspace_entry_is_visible_and_logged() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    // The workspace definition adds a tenth catalog tool; the user definition
    // has the fixture's default nine tools, so the listing proves user wins.
    write_mcp_json(
        workspace,
        &workspace_stdio_json(&fixture_script(), &["--catalog-tools"], None),
    );
    let mut config = config_with_workspace(true);
    config.mcp.servers.insert(
        "team".to_string(),
        McpServerConfig::stdio("python3", vec![fixture_script()], Vec::new()),
    );
    let log_dir = tempfile::tempdir().unwrap();
    let writer = brokk::logging::LogWriter::open(log_dir.path()).unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(writer)
        .finish();
    let manager = tracing::subscriber::with_default(subscriber, || {
        McpManager::from_config_with_workspace(&config, workspace)
            .with_timeout(Duration::from_secs(5))
    });

    let listed = manager.list(None).await.unwrap();
    let servers = listed["servers"].as_array().unwrap();
    assert_eq!(servers.len(), 2);
    let user = servers
        .iter()
        .find(|server| server["provenance"] == "user")
        .unwrap();
    assert_eq!(user["name"], "team");
    assert_eq!(user["available"], true);
    assert_eq!(user["shadowed_workspace"], true);
    assert_eq!(user["tools"].as_array().unwrap().len(), 9);
    let shadowed = servers
        .iter()
        .find(|server| server["provenance"] == "workspace, untrusted")
        .unwrap();
    assert_eq!(shadowed["name"], "team");
    assert_eq!(shadowed["transport"], "stdio");
    assert_eq!(shadowed["available"], false);
    assert_eq!(shadowed["tools"], json!([]));
    assert!(
        shadowed["error"]
            .as_str()
            .unwrap()
            .contains("shadowed by user-configured server"),
        "{shadowed}"
    );

    let rendered = manager.catalog().await.render();
    assert!(
        rendered.contains("- team (user): available [shadows workspace, untrusted entry]"),
        "{rendered}"
    );
    assert!(
        rendered.contains(
            "- team (workspace, untrusted): unavailable — shadowed by user-configured server `team`"
        ),
        "{rendered}"
    );
    let resolved = manager.resolved_servers();
    assert_eq!(resolved.len(), 2);
    let resolved_user = resolved
        .iter()
        .find(|server| server.provenance == McpProvenance::User)
        .unwrap();
    assert!(resolved_user.shadowed_workspace);
    assert!(!resolved_user.shadowed_by_user);
    let resolved_shadowed = resolved
        .iter()
        .find(|server| server.shadowed_by_user)
        .unwrap();
    assert_eq!(resolved_shadowed.provenance, McpProvenance::Workspace);
    assert_eq!(
        resolved_shadowed.transport,
        Some(brokk::config::McpServerTransport::Stdio)
    );
    assert!(resolved_shadowed.invalid_reason.is_none());

    let described = manager.describe("team", None).await.unwrap();
    assert_eq!(described["tools"].as_array().unwrap().len(), 9);
    let called = manager
        .call("team", "echo", json!({"message":"user wins"}), dir.path())
        .await
        .unwrap();
    assert_eq!(called["content"][0]["text"], "user wins");

    let logged = std::fs::read_to_string(log_dir.path().join(brokk::logging::LOG_FILE)).unwrap();
    assert!(logged.contains("team"), "{logged}");
    assert!(logged.contains("shadowed"), "{logged}");
    manager.shutdown().await;
}

#[tokio::test]
async fn invalid_workspace_entries_are_unavailable_with_server_named_status() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    let valid_args = serde_json::to_string(&vec![fixture_script()]).unwrap();
    write_mcp_json(
        workspace,
        &format!(
            r#"{{
                "mcpServers": {{
                    "team": {{"command": "python3", "args": {valid_args}}},
                    "broken": {{"args": ["missing command"]}},
                    "authed": {{"type": "http", "url": "http://127.0.0.1/mcp", "headers": {{"X": "y"}}}}
                }}
            }}"#
        ),
    );
    let manager = McpManager::from_config_with_workspace(&config_with_workspace(true), workspace)
        .with_timeout(Duration::from_secs(5))
        .with_probe_timeout(Duration::from_secs(2));

    let listed = manager.list(None).await.unwrap();
    let servers = listed["servers"].as_array().unwrap();
    let by_name: BTreeMap<_, _> = servers
        .iter()
        .map(|server| (server["name"].as_str().unwrap(), server))
        .collect();
    assert_eq!(by_name["team"]["available"], true);
    assert_eq!(by_name["team"]["provenance"], "workspace, untrusted");
    for broken in ["broken", "authed"] {
        let entry = by_name[broken];
        assert_eq!(entry["available"], false, "{entry}");
        assert_eq!(entry["provenance"], "workspace, untrusted");
        let error = entry["error"].as_str().unwrap();
        assert!(error.contains(broken), "{error}");
    }
    let rendered = manager.catalog().await.render();
    for broken in ["broken", "authed"] {
        assert!(
            rendered.contains(&format!(
                "- {broken} (workspace, untrusted): unavailable — "
            )),
            "{rendered}"
        );
    }
    for broken in ["broken", "authed"] {
        let error = manager
            .call(broken, "echo", json!({}), dir.path())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(broken), "{error}");
    }
    let invalid = manager
        .resolved_servers()
        .into_iter()
        .filter(|server| server.invalid_reason.is_some())
        .count();
    assert_eq!(invalid, 2);
    manager.shutdown().await;
}

#[tokio::test]
async fn trust_metadata_is_live_and_probe_cached_across_toggle_changes() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    let valid_args = serde_json::to_string(&vec![fixture_script()]).unwrap();
    write_mcp_json(
        workspace,
        &format!(
            r#"{{
                "mcpServers": {{
                    "team": {{"command": "python3", "args": {valid_args}}},
                    "other": {{"command": "python3", "args": {valid_args}}},
                    "broken": {{"args": ["missing command"]}}
                }}
            }}"#
        ),
    );
    let mut config = config_with_workspace(true);
    config.mcp.servers.insert(
        "team".to_string(),
        McpServerConfig::stdio("python3", vec![fixture_script()], Vec::new()),
    );
    let manager = McpManager::from_config_with_workspace(&config, workspace)
        .with_timeout(Duration::from_secs(5))
        .with_probe_timeout(Duration::from_secs(3));

    // Before probing, valid servers are unknown; invalid workspace entries and
    // shadowed workspace entries already carry their unavailable status.
    let key = |entry: &brokk::mcp::McpTrustEntry| (entry.name.clone(), entry.provenance.label());
    let before = manager.trust_servers();
    assert_eq!(before.len(), 4);
    let by_name: BTreeMap<_, _> = before
        .into_iter()
        .map(|entry| (key(&entry), entry))
        .collect();
    let user_team = &by_name[&("team".to_string(), "user")];
    assert!(user_team.shadowed_workspace);
    assert_eq!(user_team.availability, McpAvailability::Unknown);
    let shadowed_team = &by_name[&("team".to_string(), "workspace, untrusted")];
    assert!(matches!(
        shadowed_team.availability,
        McpAvailability::Unavailable(ref reason)
            if reason.contains("shadowed by user-configured server")
    ));
    assert_eq!(
        by_name[&("other".to_string(), "workspace, untrusted")].availability,
        McpAvailability::Unknown
    );
    assert!(matches!(
        by_name[&("broken".to_string(), "workspace, untrusted")].availability,
        McpAvailability::Unavailable(ref reason) if reason.contains("invalid workspace")
    ));

    manager.catalog().await;
    let probed = manager.trust_servers();
    let by_name: BTreeMap<_, _> = probed
        .into_iter()
        .map(|entry| (key(&entry), entry))
        .collect();
    assert_eq!(
        by_name[&("team".to_string(), "user")].availability,
        McpAvailability::Available
    );
    assert!(by_name[&("team".to_string(), "user")].shadowed_workspace);
    assert!(matches!(
        by_name[&("team".to_string(), "workspace, untrusted")].availability,
        McpAvailability::Unavailable(ref reason)
            if reason.contains("shadowed by user-configured server")
    ));
    assert_eq!(
        by_name[&("other".to_string(), "workspace, untrusted")].availability,
        McpAvailability::Available
    );
    assert!(matches!(
        by_name[&("broken".to_string(), "workspace, untrusted")].availability,
        McpAvailability::Unavailable(ref reason)
            if reason.contains("invalid workspace")
    ));

    manager
        .reconfigure_with_workspace(&config_with_workspace(false), workspace)
        .unwrap();
    assert!(
        manager.trust_servers().is_empty(),
        "toggle off clears the trust rows immediately"
    );

    manager
        .reconfigure_with_workspace(&config, workspace)
        .unwrap();
    let after_reconfigure = manager.trust_servers();
    assert_eq!(after_reconfigure.len(), 4);
    assert!(after_reconfigure
        .iter()
        .filter(|entry| entry.name != "broken" && entry.name != "team")
        .all(|entry| entry.availability == McpAvailability::Unknown));
    let after_by_key: BTreeMap<_, _> = after_reconfigure
        .into_iter()
        .map(|entry| (key(&entry), entry))
        .collect();
    assert_eq!(
        after_by_key[&("team".to_string(), "user")].availability,
        McpAvailability::Unknown
    );
    manager.catalog().await;
    let reprobed = manager.trust_servers();
    assert!(reprobed
        .iter()
        .any(|entry| entry.name == "other" && entry.availability == McpAvailability::Available));
    manager.shutdown().await;
}

#[tokio::test]
async fn malformed_workspace_file_does_not_block_startup_or_hide_user_servers() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    write_mcp_json(workspace, "{ definitely not valid json");
    let mut config = config_with_workspace(true);
    config.mcp.servers.insert(
        "trusted".to_string(),
        McpServerConfig::stdio("python3", vec![fixture_script()], Vec::new()),
    );
    let manager = McpManager::from_config_with_workspace(&config, workspace)
        .with_timeout(Duration::from_secs(5));
    let listed = manager.list(None).await.unwrap();
    assert_eq!(listed["servers"].as_array().unwrap().len(), 1);
    assert_eq!(listed["servers"][0]["name"], "trusted");
    assert_eq!(listed["servers"][0]["provenance"], "user");
    manager.shutdown().await;
}

#[tokio::test]
async fn reconfigure_during_an_in_flight_call_fails_cleanly_and_next_resolution_works() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    let start_log = dir.path().join("start.log");
    write_mcp_json(
        workspace,
        &workspace_stdio_json(
            &fixture_script(),
            &["--start-log", start_log.to_str().unwrap()],
            None,
        ),
    );
    let manager = Arc::new(
        McpManager::from_config_with_workspace(&config_with_workspace(true), workspace)
            .with_timeout(Duration::from_secs(5)),
    );
    let session_dir = dir.path().join("session");
    let call_manager = manager.clone();
    let call_session = session_dir.clone();
    let call = tokio::spawn(async move {
        call_manager
            .call("team", "slow", json!({}), &call_session)
            .await
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if std::fs::read_to_string(&start_log)
            .ok()
            .is_some_and(|text| text.contains("start "))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "fixture slow call never started"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Same sync reconfigure seam as settings save while the call is in flight.
    manager
        .reconfigure_with_workspace(&config_with_workspace(false), workspace)
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .expect("in-flight call hung after reconfigure")
        .expect("call task panicked");
    assert!(
        outcome.is_err(),
        "stale connection call must fail cleanly: {outcome:?}"
    );
    assert!(manager.resolved_servers().is_empty());

    manager
        .reconfigure_with_workspace(&config_with_workspace(true), workspace)
        .unwrap();
    let called = manager
        .call("team", "echo", json!({"message":"again"}), &session_dir)
        .await
        .unwrap();
    assert_eq!(called["content"][0]["text"], "again");
    manager.shutdown().await;
}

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

#[test]
fn workspace_manager_serves_brokk_mcp_list_and_call_and_reconfigure_applies() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    write_mcp_json(
        &workspace,
        &workspace_stdio_json(&fixture_script(), &[], None),
    );
    let session = Session::create_in(&tmp.path().join("sessions")).unwrap();
    let socket = tmp.path().join("brokk.sock");
    let manager = Arc::new(
        McpManager::from_config_with_workspace(&config_with_workspace(true), &workspace)
            .with_timeout(Duration::from_secs(5)),
    );
    let handler: Arc<dyn CtlHandler> =
        Arc::new(McpCtl::new(MockCtl, manager.clone(), session.clone()));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let handle: CtlServerHandle = {
        let _guard = runtime.enter();
        CtlServer::start(socket.clone(), handler).expect("start ctl server")
    };

    let command = || {
        let mut command = Command::cargo_bin("brokk").unwrap();
        command.env("BROKK_SOCK", &socket);
        command
    };
    let output = command().args(["mcp", "list"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let listed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(listed["servers"][0]["name"], "team");
    assert_eq!(listed["servers"][0]["provenance"], "workspace, untrusted");
    assert_eq!(listed["servers"][0]["available"], true);

    command()
        .args(["mcp", "call", "team", "echo"])
        .write_stdin(r#"{"message":"workspace hello"}"#)
        .assert()
        .success()
        .stdout(predicates::str::contains("workspace hello"));

    // Same sync reconfigure seam the settings save uses: turning the toggle
    // off removes workspace servers immediately.
    manager
        .reconfigure_with_workspace(&config_with_workspace(false), &workspace)
        .unwrap();
    let output = command().args(["mcp", "list"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let listed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(listed["servers"], json!([]));
    command()
        .args(["mcp", "call", "team", "echo"])
        .write_stdin("{}")
        .assert()
        .code(4)
        .stderr(predicates::str::contains("team"));

    runtime.block_on(manager.shutdown());
    let _ = runtime.block_on(handle.shutdown());
}
