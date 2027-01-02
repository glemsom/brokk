use super::*;
use crate::agent::ProviderFactory;

/// Deps mirroring `src/tui/mod.rs`'s `fixed_deps`, with private roots so
/// settings can be persisted, and extra writable paths kept tiny so the
/// Unix-socket path limits hold. Returns the config path they persist to;
/// the temp dir is kept alive (leaked) so paths stay valid for the test.
fn deps() -> (TuiDeps, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let kept = tmp.keep();
    let config_path = kept.join("config.toml");
    let workspace = kept.join("w");
    std::fs::create_dir_all(&workspace).unwrap();
    let session = crate::session::Session::create_in(&kept.join("s")).unwrap();
    let config = Config::default();
    let sandbox = crate::sandbox::Sandbox::with_brokk_exe(
        &config,
        &workspace,
        session.layout(),
        crate::sandbox::Posture::Bubblewrap,
        &std::env::current_exe().unwrap(),
    )
    .unwrap();
    let provider_factory: ProviderFactory =
        Arc::new(|_, _| Err(anyhow::anyhow!("no provider in controller tests")));
    let skills = Arc::new(RwLock::new(crate::skills::SkillLoader::with_roots(
        kept.join("u"),
        workspace.join(".agents/skills"),
    )));
    let deps = TuiDeps {
        config: Arc::new(RwLock::new(config)),
        session,
        workspace,
        sandbox_posture: "bubblewrap".to_string(),
        provider_factory,
        sandbox: Arc::new(sandbox),
        system_prompt: "You are Brokk.".to_string(),
        subagent_events: None,
        skill_invocations: None,
        compact_requests: None,
        skills,
        instructions: crate::instructions::InstructionSet::default(),
        mcp_catalog: String::new(),
        mcp_manager: None,
        mcp_catalog_updates: None,
        config_path: Some(config_path.clone()),
        resume: false,
        control_plane: crate::ctl::ControlPlaneObserver::new(),
        control_plane_approvals: None,
    };
    (deps, config_path)
}

#[test]
fn active_trust_surfaces_latest_control_plane_caller() {
    let (mut deps, _config_path) = deps();
    let observer = crate::ctl::ControlPlaneObserver::new();
    observer.record_accepted(&crate::ctl::PeerIdentity {
        origin: crate::ctl::PeerOrigin::Sandbox,
        pid: Some(4242),
        uid: 1000,
    });
    deps.control_plane = observer;
    let app = App::new(deps);

    let last = app
        .active_trust()
        .control_plane
        .last
        .expect("control-plane caller is visible on the trust rail");
    assert_eq!(last.identity.origin, crate::ctl::PeerOrigin::Sandbox);
    assert_eq!(last.identity.pid, Some(4242));
}

#[test]
fn settings_save_rebuilds_the_sandbox_when_forwarding_changes() {
    let (deps, config_path) = deps();
    // A live host agent for the bubblewrap rebuild to validate against.
    let tmp = tempfile::tempdir().unwrap();
    let host_sock = tmp.path().join("agent.sock");
    let listener = std::os::unix::net::UnixListener::bind(&host_sock).unwrap();
    std::env::set_var("SSH_AUTH_SOCK", &host_sock);

    let mut app = App::new(deps);
    assert!(!app.deps.sandbox.forwards_ssh_agent());

    let mut config = Config::default();
    config.sandbox.forward_ssh_agent = true;
    app.save_settings(config);

    std::env::remove_var("SSH_AUTH_SOCK");
    drop(listener);

    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(
        status.contains("settings saved"),
        "settings save failed: {status:?}"
    );
    // The persisted config carries the toggle.
    let saved = Config::load_from(&config_path).unwrap();
    assert!(saved.sandbox.forward_ssh_agent);
    // The rebuilt sandbox forwards at the fixed path.
    assert!(app.deps.sandbox.forwards_ssh_agent());
    let argv = app.deps.sandbox.argv("true");
    assert!(
        argv.iter()
            .any(|arg| arg == crate::sandbox::SANDBOX_SSH_AGENT),
        "rebuilt argv lost the ssh mount: {argv:?}"
    );
    // The trust rail's indicator is derived from the live rebuilt sandbox.
    assert!(
        app.active_trust().ssh_forwarding,
        "the trust rail must reflect the rebuilt sandbox, not a stale flag"
    );
}

#[test]
fn settings_save_rebuilds_the_sandbox_when_env_allowlist_changes() {
    let name = "BROKK_CONTROLLER_ENV_ALLOWLIST_TEST";
    std::env::set_var(name, "from-host");
    let (deps, config_path) = deps();
    let mut app = App::new(deps);
    let before = app.deps.sandbox.argv("true");
    assert!(
        !before
            .windows(2)
            .any(|w| w[0] == "--setenv" && w[1] == name),
        "default sandbox must not expose {name}: {before:?}"
    );

    let mut config = Config::default();
    config.sandbox.env_allowlist = vec![name.to_string()];
    app.save_settings(config);
    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(
        status.contains("settings saved"),
        "settings save failed: {status:?}"
    );
    let saved = Config::load_from(&config_path).unwrap();
    assert_eq!(saved.sandbox.env_allowlist, vec![name.to_string()]);
    let argv = app.deps.sandbox.argv("true");
    assert!(
        argv.windows(3)
            .any(|w| w[0] == "--setenv" && w[1] == name && w[2] == "from-host"),
        "rebuilt sandbox argv must carry allowlisted env value: {argv:?}"
    );

    // Removing the name rebuilds again so the variable disappears.
    app.save_settings(Config::default());
    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(
        status.contains("settings saved"),
        "settings save failed: {status:?}"
    );
    let argv = app.deps.sandbox.argv("true");
    assert!(
        !argv.windows(2).any(|w| w[0] == "--setenv" && w[1] == name),
        "rebuilt sandbox must drop removed env names: {argv:?}"
    );
    std::env::remove_var(name);
}

#[test]
fn settings_save_mcp_master_toggle_disables_and_reenables_servers() {
    let (mut deps, config_path) = deps();
    let workspace = deps.workspace.clone();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_server.py");
    let script_json = serde_json::to_string(&script.to_string_lossy().into_owned()).unwrap();
    std::fs::write(
        workspace.join(".mcp.json"),
        format!(r#"{{"mcpServers":{{"team":{{"command":"python3","args":[{script_json}]}}}}}}"#),
    )
    .unwrap();
    let mut initial = Config::default();
    initial.mcp.workspace_servers = true;
    let manager = Arc::new(crate::mcp::McpManager::from_config_with_workspace(
        &initial, &workspace,
    ));
    deps.mcp_manager = Some(manager.clone());
    let mut app = App::new(deps);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    assert_eq!(manager.resolved_servers().len(), 1);

    let mut disabled = initial.clone();
    disabled.mcp.enabled = false;
    app.save_settings(disabled);
    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(
        status.contains("settings saved"),
        "master-off save failed: {status:?}"
    );
    let saved = Config::load_from(&config_path).unwrap();
    assert!(!saved.mcp.enabled);
    assert!(saved.mcp.workspace_servers, "workspace toggle is preserved");
    assert!(
        manager.resolved_servers().is_empty(),
        "master off resolves no MCP servers"
    );
    assert!(app.active_trust().mcp_servers.is_empty());
    assert!(
        app.deps.mcp_catalog.contains("No MCP servers enabled."),
        "{}",
        app.deps.mcp_catalog
    );

    let mut reenabled = initial.clone();
    reenabled.mcp.enabled = true;
    app.save_settings(reenabled);
    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(
        status.contains("settings saved"),
        "master-on save failed: {status:?}"
    );
    assert!(Config::load_from(&config_path).unwrap().mcp.enabled);
    let resolved = manager.resolved_servers();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].name, "team");
    assert!(
        app.deps
            .mcp_catalog
            .contains("- team (workspace, untrusted): available"),
        "{}",
        app.deps.mcp_catalog
    );
    assert_eq!(app.active_trust().mcp_servers.len(), 1);
    runtime.block_on(manager.shutdown());
}

fn keyring_proxy_sockets(session_dir: &std::path::Path) -> Vec<PathBuf> {
    std::fs::read_dir(session_dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("keyring-") && name.ends_with(".sock"))
        })
        .collect()
}

fn keyring_proxy_socket_from_mounts(sandbox: &crate::sandbox::Sandbox) -> PathBuf {
    let mount = sandbox
        .mounts()
        .into_iter()
        .find(|mount| {
            mount.target == std::path::Path::new(crate::sandbox::SANDBOX_KEYRING) && mount.read_only
        })
        .unwrap_or_else(|| panic!("no read-only keyring mount: {:?}", sandbox.mounts()));
    mount.source
}

#[tokio::test]
async fn settings_save_rebuilds_the_sandbox_when_keyring_bus_address_changes() {
    let (deps, config_path) = deps();
    let tmp = tempfile::tempdir().unwrap();
    let first_bus = tmp.path().join("first-bus");
    let second_bus = tmp.path().join("second-bus");
    let _first_listener = std::os::unix::net::UnixListener::bind(&first_bus).unwrap();
    let _second_listener = std::os::unix::net::UnixListener::bind(&second_bus).unwrap();

    let mut app = App::new(deps);
    assert!(!app.deps.sandbox.forwards_keyring());
    assert!(!app.active_trust().keyring_forwarding);
    assert!(keyring_proxy_sockets(app.deps.session.dir()).is_empty());

    let mut config = Config::default();
    config.sandbox.forward_keyring = true;
    config.sandbox.keyring_bus_address = Some(format!("unix:path={}", first_bus.display()));
    app.save_settings(config);
    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(status.contains("settings saved"), "save failed: {status:?}");
    assert!(app.deps.sandbox.forwards_keyring());
    assert!(app.active_trust().keyring_forwarding);
    let first_proxy = keyring_proxy_socket_from_mounts(&app.deps.sandbox);
    assert!(
        first_proxy.exists(),
        "first proxy socket missing: {first_proxy:?}"
    );
    assert_eq!(
        Config::load_from(&config_path)
            .unwrap()
            .sandbox
            .keyring_bus_address,
        Some(format!("unix:path={}", first_bus.display()))
    );

    let mut config = Config::default();
    config.sandbox.forward_keyring = true;
    config.sandbox.keyring_bus_address = Some(format!("unix:path={}", second_bus.display()));
    app.save_settings(config);
    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(status.contains("settings saved"), "save failed: {status:?}");
    assert!(app.deps.sandbox.forwards_keyring());
    let second_proxy = keyring_proxy_socket_from_mounts(&app.deps.sandbox);
    assert_ne!(first_proxy, second_proxy);
    assert!(second_proxy.exists());
    assert!(
        !first_proxy.exists(),
        "replaced sandbox's proxy socket must be cleaned up: {first_proxy:?}"
    );

    app.save_settings(Config::default());
    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(status.contains("settings saved"), "save failed: {status:?}");
    assert!(!app.deps.sandbox.forwards_keyring());
    assert!(!app.active_trust().keyring_forwarding);
    assert!(
        !second_proxy.exists(),
        "disabling keyring must shut down the old proxy: {second_proxy:?}"
    );
    assert!(keyring_proxy_sockets(app.deps.session.dir()).is_empty());
}

#[tokio::test]
async fn settings_save_rebuilds_the_sandbox_when_forward_keyring_toggle_changes() {
    let (deps, _config_path) = deps();
    let tmp = tempfile::tempdir().unwrap();
    let host_bus = tmp.path().join("session-bus");
    let _listener = std::os::unix::net::UnixListener::bind(&host_bus).unwrap();
    let previous = std::env::var_os("DBUS_SESSION_BUS_ADDRESS");
    std::env::set_var(
        "DBUS_SESSION_BUS_ADDRESS",
        format!("unix:path={}", host_bus.display()),
    );

    let mut app = App::new(deps);
    let mut config = Config::default();
    config.sandbox.forward_keyring = true;
    app.save_settings(config);

    let toggle_on_status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    let enabled = app.deps.sandbox.forwards_keyring();
    let proxy_socket = keyring_proxy_socket_from_mounts(&app.deps.sandbox);
    let trust_on = app.active_trust().keyring_forwarding;
    app.save_settings(Config::default());
    let toggle_off_status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    let disabled = app.deps.sandbox.forwards_keyring();
    let trust_off = app.active_trust().keyring_forwarding;
    let socket_gone = !proxy_socket.exists();

    match previous {
        Some(value) => std::env::set_var("DBUS_SESSION_BUS_ADDRESS", value),
        None => std::env::remove_var("DBUS_SESSION_BUS_ADDRESS"),
    }

    assert!(
        toggle_on_status.contains("settings saved"),
        "{toggle_on_status:?}"
    );
    assert!(enabled, "toggle on must rebuild with keyring forwarding");
    assert!(
        trust_on,
        "trust rail must reflect enabled keyring forwarding"
    );
    assert!(
        toggle_off_status.contains("settings saved"),
        "{toggle_off_status:?}"
    );
    assert!(
        !disabled,
        "toggle off must rebuild without keyring forwarding"
    );
    assert!(
        !trust_off,
        "trust rail must reflect disabled keyring forwarding"
    );
    assert!(socket_gone, "disabling must clean up the old proxy socket");
}

#[test]
fn active_trust_surfaces_ssh_key_hiding_bypass_from_live_sandbox() {
    let (mut deps, _config_path) = deps();
    let mut config = Config::default();
    config.sandbox.extra_writable_paths.push(PathBuf::from("/"));
    let sandbox = crate::sandbox::Sandbox::with_brokk_exe(
        &config,
        &deps.workspace,
        deps.session.layout(),
        crate::sandbox::Posture::Bubblewrap,
        &std::env::current_exe().unwrap(),
    )
    .unwrap();
    assert!(sandbox.ssh_key_hiding_warning().is_some());
    deps.sandbox = Arc::new(sandbox);
    let app = App::new(deps);

    assert!(matches!(
        app.active_trust().ssh_key_warning,
        Some(crate::sandbox::SshKeyHidingWarning::WritablePath(_))
    ));
}

#[test]
fn active_trust_surfaces_git_hook_warning_from_live_sandbox() {
    let (deps, _config_path) = deps();
    deps.sandbox
        .record_git_hook_warning(crate::git_hooks::GitHookWarning::new(vec![
            "core.hooksPath changed from unset to /tmp/evil".to_string(),
        ]));
    let app = App::new(deps);

    let warning = app
        .active_trust()
        .git_hook_warning
        .expect("trust rail must reflect the live sandbox hook warning");
    assert!(warning.to_string().contains("core.hooksPath"));
    assert!(warning.to_string().contains("/tmp/evil"));
}

#[test]
fn settings_save_rebuild_preserves_shared_git_hook_warning() {
    let (deps, _config_path) = deps();
    deps.sandbox
        .record_git_hook_warning(crate::git_hooks::GitHookWarning::new(vec![
            "new hook /work/.git/hooks/pre-commit".to_string(),
        ]));
    let mut app = App::new(deps);
    let mut config = app
        .deps
        .config
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    config
        .sandbox
        .extra_writable_paths
        .push(app.deps.workspace.join("extra-writable"));
    app.save_settings(config);

    let warning = app
        .active_trust()
        .git_hook_warning
        .expect("rebuilding the sandbox must keep the shared hook warning");
    assert!(warning.to_string().contains("pre-commit"));
}

#[test]
fn active_trust_agrees_with_sandbox_posture_for_descendant_writable_ssh_path() {
    let (mut deps, _config_path) = deps();
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    let keys = ssh.join("keys");
    std::fs::create_dir_all(&keys).unwrap();
    let host_etc_ssh = home.path().join("etc-ssh");
    std::fs::create_dir_all(&host_etc_ssh).unwrap();
    let mut host: std::collections::HashMap<std::ffi::OsString, std::ffi::OsString> =
        std::env::vars_os().collect();
    host.insert(
        std::ffi::OsString::from("HOME"),
        home.path().as_os_str().to_os_string(),
    );
    let mut config = Config::default();
    config.sandbox.extra_writable_paths.push(keys.clone());
    let sandbox = crate::sandbox::Sandbox::build_with_test_host(
        &config,
        &deps.workspace,
        deps.session.layout(),
        crate::sandbox::Posture::Bubblewrap,
        &std::env::current_exe().unwrap(),
        &host,
        &host_etc_ssh,
        Some(&ssh),
    )
    .unwrap();
    assert!(
        !sandbox.hides_ssh_keys(),
        "a writable descendant of ~/.ssh must disable the hiding claim"
    );
    assert_eq!(
        sandbox.ssh_key_hiding_warning(),
        Some(&crate::sandbox::SshKeyHidingWarning::WritablePath(
            keys.clone()
        ))
    );
    deps.sandbox = Arc::new(sandbox);
    let app = App::new(deps);

    let trust = app.active_trust();
    assert_eq!(
        trust.ssh_key_warning,
        Some(crate::sandbox::SshKeyHidingWarning::WritablePath(keys))
    );
    assert_eq!(
        trust.ssh_key_warning.as_ref(),
        app.deps.sandbox.ssh_key_hiding_warning(),
        "the trust rail must report the same SSH hiding posture as the live sandbox"
    );
    assert!(
        !app.deps.sandbox.hides_ssh_keys(),
        "the sandbox must not claim key hiding while the rail shows a bypass"
    );
}

#[test]
fn settings_save_reconfigures_mcp_workspace_resolution_and_refreshes_catalog() {
    let (mut deps, config_path) = deps();
    let workspace = deps.workspace.clone();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_server.py");
    let script_json = serde_json::to_string(&script.to_string_lossy().into_owned()).unwrap();
    std::fs::write(
        workspace.join(".mcp.json"),
        format!(r#"{{"mcpServers":{{"team":{{"command":"python3","args":[{script_json}]}}}}}}"#),
    )
    .unwrap();
    let manager = Arc::new(crate::mcp::McpManager::from_config_with_workspace(
        &Config::default(),
        &workspace,
    ));
    deps.mcp_manager = Some(manager.clone());
    let session_dir = deps.session.dir().to_path_buf();
    let mut app = App::new(deps);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    assert!(
        app.active_trust().mcp_servers.is_empty(),
        "toggle off shows no MCP servers on the trust rail"
    );

    let mut config = Config::default();
    config.mcp.workspace_servers = true;
    app.save_settings(config);
    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(status.contains("settings saved"), "save failed: {status:?}");
    assert!(
        Config::load_from(&config_path)
            .unwrap()
            .mcp
            .workspace_servers
    );
    let resolved = manager.resolved_servers();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].name, "team");
    assert_eq!(resolved[0].provenance, crate::mcp::McpProvenance::Workspace);
    let trust_servers = app.active_trust().mcp_servers;
    assert_eq!(
        trust_servers,
        vec![crate::mcp::McpTrustEntry {
            name: "team".to_string(),
            provenance: crate::mcp::McpProvenance::Workspace,
            availability: crate::mcp::McpAvailability::Available,
            shadowed_workspace: false,
        }],
        "trust rail reflects the saved toggle and probed catalog without a restart"
    );
    assert!(
        app.deps
            .mcp_catalog
            .contains("- team (workspace, untrusted): available"),
        "{}",
        app.deps.mcp_catalog
    );
    let listed = runtime.block_on(manager.list(None)).unwrap();
    assert_eq!(listed["servers"][0]["name"], "team");
    assert_eq!(listed["servers"][0]["available"], true);
    let called = runtime
        .block_on(manager.call(
            "team",
            "echo",
            serde_json::json!({"message":"on"}),
            &session_dir,
        ))
        .unwrap();
    assert_eq!(called["content"][0]["text"], "on");

    app.save_settings(Config::default());
    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(status.contains("settings saved"), "save failed: {status:?}");
    assert!(
        !Config::load_from(&config_path)
            .unwrap()
            .mcp
            .workspace_servers
    );
    assert!(manager.resolved_servers().is_empty());
    assert!(
        app.active_trust().mcp_servers.is_empty(),
        "turning the toggle back off removes the MCP rows without a restart"
    );
    assert!(
        app.deps.mcp_catalog.contains("No MCP servers enabled."),
        "{}",
        app.deps.mcp_catalog
    );
    assert!(!app.deps.mcp_catalog.contains("team"));
    let error = runtime
        .block_on(manager.call("team", "echo", serde_json::json!({}), &session_dir))
        .unwrap_err()
        .to_string();
    assert!(error.contains("team"), "{error}");
    runtime.block_on(manager.shutdown());
}

#[test]
fn settings_save_surfaces_malformed_workspace_mcp_and_keeps_pane_open() {
    let (mut deps, config_path) = deps();
    std::fs::write(deps.workspace.join(".mcp.json"), "{ not json").unwrap();
    let manager = Arc::new(crate::mcp::McpManager::from_config_with_workspace(
        &Config::default(),
        &deps.workspace,
    ));
    deps.mcp_manager = Some(manager.clone());
    let mut app = App::new(deps);
    app.input.settings = Some(crate::tui::settings::SettingsPane::new(&Config::default()));

    let mut config = Config::default();
    config.mcp.workspace_servers = true;
    app.save_settings(config);

    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(status.contains("cannot apply MCP settings"), "{status:?}");
    assert!(status.contains(".mcp.json"), "{status:?}");
    assert!(
        !config_path.exists(),
        "failed MCP resolution must not persist config"
    );
    assert!(app.input.settings.is_some(), "settings pane must stay open");
    assert!(app
        .input
        .settings
        .as_ref()
        .and_then(|settings| settings.error())
        .is_some_and(|error| error.contains("cannot apply MCP settings")));
    assert!(manager.resolved_servers().is_empty());
}

#[test]
fn settings_save_persist_failure_leaves_config_catalog_and_live_manager_unchanged() {
    let (mut deps, config_path) = deps();
    let workspace = deps.workspace.clone();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_server.py");
    let script_json = serde_json::to_string(&script.to_string_lossy().into_owned()).unwrap();
    let init_log = workspace.join("init.log");
    let init_log_json = serde_json::to_string(&init_log.to_string_lossy().into_owned()).unwrap();
    std::fs::write(
        workspace.join(".mcp.json"),
        format!(
            r#"{{"mcpServers":{{"team":{{"command":"python3","args":[{script_json},"--init-log",{init_log_json}]}}}}}}"#
        ),
    )
    .unwrap();
    let mut initial_config = Config::default();
    initial_config.mcp.workspace_servers = true;
    deps.config = Arc::new(RwLock::new(initial_config.clone()));
    deps.mcp_catalog = "existing catalog".to_string();
    let manager = Arc::new(
        crate::mcp::McpManager::from_config_with_workspace(&initial_config, &workspace)
            .with_timeout(std::time::Duration::from_secs(5)),
    );
    deps.mcp_manager = Some(manager.clone());
    let session_dir = deps.session.dir().to_path_buf();
    let mut app = App::new(deps);
    app.input.settings = Some(crate::tui::settings::SettingsPane::new(&initial_config));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let before = runtime
        .block_on(manager.call(
            "team",
            "echo",
            serde_json::json!({"message":"before"}),
            &session_dir,
        ))
        .unwrap();
    assert_eq!(before["content"][0]["text"], "before");

    // Force config persistence to fail after MCP resolution succeeds.
    std::fs::create_dir(&config_path).unwrap();
    let mut changed = initial_config.clone();
    changed.mcp.workspace_servers = false;
    app.save_settings(changed);

    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(status.contains("could not save config"), "{status:?}");
    assert!(app.input.settings.is_some(), "settings pane must stay open");
    assert!(app
        .input
        .settings
        .as_ref()
        .and_then(|settings| settings.error())
        .is_some_and(|error| error.contains("could not save config")));
    assert!(
        app.deps.config.read().unwrap().mcp.workspace_servers,
        "shared config must not change on persist failure"
    );
    assert_eq!(app.deps.mcp_catalog, "existing catalog");
    let resolved = manager.resolved_servers();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].provenance, crate::mcp::McpProvenance::Workspace);
    assert!(
        app.active_trust()
            .mcp_servers
            .iter()
            .any(|entry| entry.provenance == crate::mcp::McpProvenance::Workspace),
        "live manager resolution must not be swapped on persist failure"
    );

    let after = runtime
        .block_on(manager.call(
            "team",
            "echo",
            serde_json::json!({"message":"after"}),
            &session_dir,
        ))
        .unwrap();
    assert_eq!(after["content"][0]["text"], "after");
    let init_lines = std::fs::read_to_string(&init_log).unwrap_or_default();
    assert_eq!(
        init_lines
            .lines()
            .filter(|line| *line == "initialize")
            .count(),
        1,
        "failed save must not close and respawn the live connection: {init_lines}"
    );
    runtime.block_on(manager.shutdown());
}

#[tokio::test]
async fn settings_save_keeps_old_keyring_proxy_alive_for_a_frozen_subagent_clone() {
    let (deps, _config_path) = deps();
    let tmp = tempfile::tempdir().unwrap();
    let first_bus = tmp.path().join("first-bus");
    let second_bus = tmp.path().join("second-bus");
    let _first_listener = std::os::unix::net::UnixListener::bind(&first_bus).unwrap();
    let _second_listener = std::os::unix::net::UnixListener::bind(&second_bus).unwrap();

    let mut app = App::new(deps);
    let mut config = Config::default();
    config.sandbox.forward_keyring = true;
    config.sandbox.keyring_bus_address = Some(format!("unix:path={}", first_bus.display()));
    app.save_settings(config);
    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(status.contains("settings saved"), "save failed: {status:?}");
    let old_proxy = keyring_proxy_socket_from_mounts(&app.deps.sandbox);
    assert!(old_proxy.exists());

    // A spawn-frozen subagent keeps the old sandbox (and proxy Arc) alive
    // across the main session's rebuild.
    let frozen_subagent_sandbox = app.deps.sandbox.clone();

    let mut config = Config::default();
    config.sandbox.forward_keyring = true;
    config.sandbox.keyring_bus_address = Some(format!("unix:path={}", second_bus.display()));
    app.save_settings(config);
    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(status.contains("settings saved"), "save failed: {status:?}");
    let new_proxy = keyring_proxy_socket_from_mounts(&app.deps.sandbox);
    assert_ne!(old_proxy, new_proxy);
    assert!(new_proxy.exists());
    assert!(
        old_proxy.exists(),
        "old proxy socket disappeared while a frozen clone still holds it"
    );
    let old_client = crate::ctl::longpath::connect_socket(&old_proxy)
        .expect("old proxy must stay usable while a frozen clone holds it");

    drop(old_client);
    drop(frozen_subagent_sandbox);
    assert!(
        !old_proxy.exists(),
        "dropping the last clone must remove the old proxy socket"
    );
    assert!(new_proxy.exists());
}

#[tokio::test]
async fn settings_save_reports_keyring_resolution_error_without_persisting() {
    let (deps, config_path) = deps();
    let mut app = App::new(deps);
    let mut config = Config::default();
    config.sandbox.forward_keyring = true;
    config.sandbox.keyring_bus_address = Some("tcp:host=127.0.0.1,port=1234".to_string());

    app.save_settings(config);

    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(
        status.contains("cannot apply sandbox settings"),
        "save error must surface in status: {status:?}"
    );
    assert!(
        status.contains("sandbox.keyring_bus_address"),
        "error must name the setting: {status:?}"
    );
    assert!(
        !config_path.exists(),
        "failed sandbox rebuild must not persist config"
    );
    assert!(app
        .deps
        .config
        .read()
        .unwrap()
        .sandbox
        .keyring_bus_address
        .is_none());
    assert!(!app.deps.sandbox.forwards_keyring());
    assert!(!app.active_trust().keyring_forwarding);
}

/// `ssh_agent_socket` is as baked into the sandbox at construction as
/// `forward_ssh_agent`, so editing it alone must also rebuild. Without a
/// rebuild trigger, a settings save persists a socket the live session
/// ignores and the trust rail disagrees with the mount.
#[test]
fn settings_save_rebuilds_the_sandbox_when_ssh_agent_socket_changes() {
    let (deps, config_path) = deps();
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("agent.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

    let mut app = App::new(deps);
    // A socket change alone, with forwarding left off, must still rebuild.
    let mut config = Config::default();
    config.sandbox.ssh_agent_socket = Some(socket.clone());
    app.save_settings(config);

    let status = app
        .status
        .as_ref()
        .map(|line| line.text.clone())
        .unwrap_or_default();
    assert!(
        status.contains("settings saved"),
        "settings save failed: {status:?}"
    );
    // The persisted config carries the explicit socket.
    let saved = Config::load_from(&config_path).unwrap();
    assert_eq!(saved.sandbox.ssh_agent_socket, Some(socket.clone()));
    // The rebuilt sandbox forwards at the fixed path.
    assert!(
        app.deps.sandbox.forwards_ssh_agent(),
        "a changed ssh_agent_socket must rebuild the sandbox"
    );
    let argv = app.deps.sandbox.argv("true");
    assert!(
        argv.iter()
            .any(|arg| arg == socket.to_string_lossy().as_ref()),
        "rebuilt argv did not pick up the explicit socket: {argv:?}"
    );
    // The trust rail's indicator is derived from the live rebuilt sandbox.
    assert!(
        app.active_trust().ssh_forwarding,
        "the trust rail must reflect the rebuilt sandbox, not a stale flag"
    );
    drop(listener);
}
