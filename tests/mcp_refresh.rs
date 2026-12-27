//! Mid-session MCP catalog refresh tests over the real `McpManager` and the
//! fixture stdio server. No live network or LLM is involved.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use brokk::config::{McpConfig, McpServerConfig};
use brokk::mcp::McpManager;
use serde_json::json;

fn fixture_script() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mcp_server.py")
        .to_string_lossy()
        .into_owned()
}

fn fixture_server(extra_args: &[&str]) -> McpServerConfig {
    let mut args = vec![fixture_script()];
    args.extend(extra_args.iter().map(|arg| arg.to_string()));
    McpServerConfig::stdio("python3", args, Vec::new())
}

fn manager(extra_args: &[&str]) -> Arc<McpManager> {
    let servers = BTreeMap::from([("fixture".to_string(), fixture_server(extra_args))]);
    Arc::new(
        McpManager::new(McpConfig {
            enabled: true,
            workspace_servers: false,
            servers,
        })
        .with_timeout(Duration::from_secs(5))
        .with_probe_timeout(Duration::from_secs(3)),
    )
}

#[tokio::test]
async fn fixture_tools_list_changed_invalidates_catalog_and_notifies_watchers() {
    let manager = manager(&["--list-changed"]);
    let mut changes = manager.subscribe_list_changed();
    let baseline = changes.borrow_and_update().generation;

    let initial = manager.refresh_catalog().await;
    assert!(
        initial.contains("announce_change() — Add a tool"),
        "{initial}"
    );
    assert!(!initial.contains("added_after_change"), "{initial}");

    let dir = tempfile::tempdir().unwrap();
    let called = manager
        .call("fixture", "announce_change", json!({}), dir.path())
        .await
        .unwrap();
    assert_eq!(called["content"][0]["text"], "tools changed");

    tokio::time::timeout(Duration::from_secs(5), changes.changed())
        .await
        .expect("list_changed notification timed out")
        .expect("list-changed channel closed");
    let event = changes.borrow_and_update().clone();
    assert_eq!(event.server, "fixture");
    assert!(event.generation > baseline);
    assert!(manager.list_changed_generation() > baseline);

    // The next catalog/list reflects the server's new tool list.
    let refreshed = manager.refresh_catalog().await;
    assert!(
        refreshed
            .contains("added_after_change(value) — Tool added after a list_changed notification"),
        "{refreshed}"
    );
    let listed = manager.list(Some("fixture")).await.unwrap();
    assert!(
        listed["servers"][0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "added_after_change"),
        "{listed}"
    );
    manager.shutdown().await;
}

#[tokio::test]
async fn refresh_task_delivers_updated_catalog_and_contains_probe_failures() {
    let mut servers = BTreeMap::new();
    servers.insert("fixture".to_string(), fixture_server(&["--list-changed"]));
    servers.insert(
        "broken".to_string(),
        McpServerConfig::stdio(
            "python3",
            vec!["-c".to_string(), "import sys; sys.exit(1)".to_string()],
            Vec::new(),
        ),
    );
    let manager = Arc::new(
        McpManager::new(McpConfig {
            enabled: true,
            workspace_servers: false,
            servers,
        })
        .with_timeout(Duration::from_secs(5))
        .with_probe_timeout(Duration::from_secs(2)),
    );
    let changes = manager.subscribe_list_changed();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    let initial = manager.refresh_catalog().await;
    assert!(!initial.contains("added_after_change"), "{initial}");
    let task = manager.spawn_catalog_refresh_task(changes, tx);

    let dir = tempfile::tempdir().unwrap();
    let called = manager
        .call("fixture", "announce_change", json!({}), dir.path())
        .await
        .unwrap();
    assert_eq!(called["content"][0]["text"], "tools changed");

    let refreshed = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("catalog refresh timed out")
        .expect("catalog update channel closed");
    assert!(
        refreshed.contains("added_after_change(value)"),
        "{refreshed}"
    );
    assert!(
        refreshed.contains("- broken (user): unavailable"),
        "probe failure must stay contained in the refreshed catalog: {refreshed}"
    );
    assert!(
        refreshed.contains("- fixture (user): available"),
        "{refreshed}"
    );

    task.abort();
    let _ = task.await;
    manager.shutdown().await;
}
