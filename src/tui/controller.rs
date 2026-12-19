//! TUI controller seams extracted from the shell.
//!
//! These are `App` state transitions grouped out of the render/event-loop
//! shell: settings application and persistence, subagent bridge routing, and
//! queued-message dispatch. `tui/mod.rs` still owns layout, rendering, and
//! input mapping.

use super::*;
use crate::subagent::JobState;
use crate::tui::tab_session::AutoCloseDisposition;

/// A subagent that reached a terminal state, for out-of-band notifications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedSubagent {
    pub name: String,
    pub failed: bool,
}

impl App {
    /// Persists and applies a settings config without resetting the session.
    ///
    /// The sandbox is rebuilt only when a field baked into it at
    /// construction changed (writable paths, forwarding, agent socket), and
    /// the main runtime's stable system prompt and sandbox are pointed at the
    /// new environment for its next turn. Subagent tabs are spawn-frozen: they
    /// keep the sandbox and system prompt they were created with. Provider,
    /// model, and context settings are read from the shared config at each
    /// turn start, so only the shared `Arc<RwLock<Config>>` needs updating for
    /// them to take effect.
    pub(crate) fn save_settings(&mut self, config: Config) {
        let extras_changed = {
            let current = self
                .deps
                .config
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Every field is baked into the sandbox at construction, so a
            // change to any of them requires a rebuild.
            current.sandbox.extra_writable_paths != config.sandbox.extra_writable_paths
                || current.sandbox.forward_ssh_agent != config.sandbox.forward_ssh_agent
                || current.sandbox.ssh_agent_socket != config.sandbox.ssh_agent_socket
                || current.sandbox.forward_keyring != config.sandbox.forward_keyring
                || current.sandbox.keyring_bus_address != config.sandbox.keyring_bus_address
                || current.sandbox.shadow_ssh_config != config.sandbox.shadow_ssh_config
        };

        let new_sandbox = if extras_changed {
            let posture = if self.deps.sandbox_posture == Posture::Unsafe.label() {
                Posture::Unsafe
            } else {
                Posture::Bubblewrap
            };
            match Sandbox::with_posture(
                &config,
                &self.deps.workspace,
                self.deps.session.dir(),
                posture,
            ) {
                Ok(sandbox) => Some(sandbox),
                Err(error) => {
                    let message = format!("cannot apply sandbox settings: {error:#}");
                    if let Some(settings) = self.input.settings.as_mut() {
                        settings.set_error(message.clone());
                    }
                    self.set_status(message, Duration::from_secs(6));
                    return;
                }
            }
        } else {
            None
        };

        if let Err(error) = persist_config(&config, self.deps.config_path.as_ref()) {
            let message = format!("could not save config: {error:#}");
            if let Some(settings) = self.input.settings.as_mut() {
                settings.set_error(message.clone());
            }
            self.set_status(message, Duration::from_secs(6));
            return;
        }

        *self
            .deps
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = config.clone();
        if config.subagent_auto_close == AutoCloseMode::Off {
            for tab in &mut self.tabs {
                tab.session_mut().clear_auto_close_deferral();
            }
        }
        if let Some(sandbox) = new_sandbox {
            self.deps.sandbox = Arc::new(sandbox);
        }
        // Re-derive the rail's forwarding indicators from the sandbox that now
        // governs execution: the same rebuilt sandbox the agent runs bash
        // through, so the rail can never disagree with the mount and
        // environment passed to bwrap.
        self.trust.ssh_forwarding = self.deps.sandbox.forwards_ssh_agent();
        self.trust.keyring_forwarding = self.deps.sandbox.forwards_keyring();
        // Rebuild only from workspace/sandbox: the stable system
        // prompt never embeds project instructions or the skills catalog.
        self.deps.system_prompt = crate::prompt::system_prompt(
            &self.deps.workspace,
            &self.deps.sandbox,
            &self.deps.session.context_path(),
        );

        for tab in &mut self.tabs {
            if tab.is_main() {
                if let Some(runtime) = tab.session_mut().runtime_mut() {
                    runtime
                        .update_session(self.deps.sandbox.clone(), self.deps.system_prompt.clone());
                }
            }
        }

        // Main's rail telemetry follows the saved config immediately (the next
        // turn picks it up). Subagent tabs keep their spawn-frozen values.
        if let Some(main) = self.tabs.first_mut() {
            main.session_mut().update_limits(
                config.provider.model.clone(),
                config.provider.context_window,
                config.session_turn_cap,
            );
        }
        self.input.settings = None;
        self.set_status(
            "✔ settings saved — provider/model apply to the next turn",
            Duration::from_secs(4),
        );
    }

    /// Takes the prompts whose turns became due, for the event loop to start.
    pub fn drain_pending_dispatches(&mut self) -> Vec<(TabId, QueuedMessage)> {
        let pending = std::mem::take(&mut self.pending_dispatches);
        for (id, _) in &pending {
            if let Some(index) = self.tab_index(*id) {
                self.tabs[index].session_mut().set_dispatch_pending(false);
            }
        }
        pending
    }

    /// Starts every due queued turn, restoring the queue entry on failure.
    ///
    /// Targets are resolved by stable identity at dispatch time. A queued
    /// message for a tab removed in the meantime is dropped safely.
    pub(crate) fn dispatch_pending(&mut self, ui_tx: &mpsc::UnboundedSender<(TabId, AgentEvent)>) {
        for (id, message) in self.drain_pending_dispatches() {
            if let Err(error) = self.start_turn_in_with_attachments(
                id,
                message.text.clone(),
                message.attachments.clone(),
                ui_tx,
            ) {
                if let Some(tab) = self.tab_mut(id) {
                    tab.session_mut().requeue_front(message);
                }
                self.apply_agent_event(id, AgentEvent::Error(error.to_string()));
            }
        }
    }

    /// Applies one bridge event from the subagent manager.
    ///
    /// A spawned job becomes a tab after `main`; its runtime is the job's own,
    /// so `start_turn_in` and the per-tab queue work unchanged. Job events are
    /// routed through the same [`Self::apply_agent_event`] path as the main
    /// agent, so markdown/tool/error rendering is identical.
    pub fn apply_subagent_event(&mut self, event: SubagentUiEvent) -> Option<FinishedSubagent> {
        match event {
            SubagentUiEvent::Spawned(info) => {
                self.add_subagent_tab(info);
                None
            }
            SubagentUiEvent::Event { id, event } => {
                if let Some(tab_id) = self.subagent_tabs.get(&id).copied() {
                    self.apply_agent_event(tab_id, event);
                }
                None
            }
            SubagentUiEvent::Finished { id, state } => {
                let tab_id = self.subagent_tabs.get(&id).copied()?;
                if self.closing_tabs.remove(&tab_id) {
                    // A close requested while this job was running wins over
                    // its finish marker and toast.
                    self.remove_tab(tab_id);
                    return None;
                }
                let index = self.tab_index(tab_id)?;
                let terminal = self.tabs[index].session_mut().note_job_state(state);
                let name = self.tabs[index].transcript_snapshot().name.to_string();
                if index == self.active_tab {
                    self.set_status(
                        format!("subagent {name} {}", state.as_str()),
                        Duration::from_secs(3),
                    );
                }
                // Completion and failure raise a capped, clickable toast.
                // Running finishes are not a terminal transition.
                let finished = match state {
                    JobState::Done => {
                        self.raise_subagent_toast(tab_id, false);
                        Some(FinishedSubagent {
                            name,
                            failed: false,
                        })
                    }
                    JobState::Failed => {
                        self.raise_subagent_toast(tab_id, true);
                        Some(FinishedSubagent { name, failed: true })
                    }
                    JobState::Running => None,
                };
                // Toast/notification paths have already run; closing the tab
                // now keeps its completion toast alive for the fallback.
                if terminal {
                    self.consider_auto_close(tab_id);
                }
                finished
            }
        }
    }

    /// Emits the optional desktop notification for a finished subagent.
    ///
    /// The in-app toast is always raised; this only adds the out-of-band
    /// notification path, gated by focus, settings, and the shared rate limit.
    pub fn notify_subagent_finished(
        &mut self,
        finished: &FinishedSubagent,
        effects: &mut effects::Effects,
        now: Instant,
    ) -> bool {
        self.terminal_chrome.notify_subagent_finished(
            finished.name.clone(),
            finished.failed,
            effects,
            now,
        )
    }

    fn add_subagent_tab(&mut self, info: SubagentTabInfo) {
        let tab = AgentTab::from_subagent(info);
        let tab_id = tab.id;
        let job_id = tab
            .transcript_snapshot()
            .job_id()
            .expect("subagent spawn carries job identity")
            .to_string();
        self.tabs.push(tab);
        self.subagent_tabs.insert(job_id.clone(), tab_id);
        self.set_status(
            format!("subagent {} spawned", job_id),
            Duration::from_secs(3),
        );
    }

    /// Applies the live auto-close policy to one settled tab.
    ///
    /// Only subagent tabs are eligible, never main. Active tabs are deferred
    /// until the user switches away so a result is never yanked from under the
    /// reader. A queued follow-up means the job is not finished; its turn is
    /// dispatched normally instead.
    pub(crate) fn consider_auto_close(&mut self, id: TabId) {
        let mode = self
            .deps
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .subagent_auto_close;
        let Some(index) = self.tab_index(id) else {
            return;
        };
        let disposition = self.tabs[index]
            .transcript_snapshot()
            .auto_close_disposition(mode, index == self.active_tab);
        match disposition {
            AutoCloseDisposition::Inapplicable => {}
            AutoCloseDisposition::Disqualified => {
                self.tabs[index].session_mut().clear_auto_close_deferral();
            }
            AutoCloseDisposition::Deferred => {
                if self.tabs[index].session_mut().defer_auto_close() {
                    let name = self.tabs[index].transcript_snapshot().name.to_string();
                    self.set_status(
                        format!("{name} finished · closes when you switch tabs"),
                        Duration::from_secs(4),
                    );
                }
            }
            AutoCloseDisposition::CloseNow => {
                self.tabs[index].session_mut().clear_auto_close_deferral();
                self.auto_close_tab(id);
            }
        }
    }

    /// Closes a settled tab after auto-close decided it may go.
    ///
    /// The completion toast targeting this tab is intentionally kept so its
    /// click falls back to main with a status note instead of dead-ending.
    fn auto_close_tab(&mut self, id: TabId) {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) else {
            return;
        };
        let snapshot = tab.transcript_snapshot();
        if snapshot.is_main() {
            return;
        }
        let name = snapshot.name.to_string();
        if self.remove_tab_with(id, Dismiss::Keep).is_some() {
            self.set_status(
                format!("auto-closed {name} · result stays available to main"),
                Duration::from_secs(3),
            );
        }
    }

    /// Closes deferred tabs once the user has activated another tab.
    pub(crate) fn close_deferred_auto_closes(&mut self, newly_active: TabId) {
        let deferred: Vec<TabId> = self
            .tabs
            .iter()
            .filter(|tab| tab.id != newly_active && tab.transcript_snapshot().auto_close_deferred())
            .map(|tab| tab.id)
            .collect();
        for id in deferred {
            // Re-check the live policy: turning auto-close off cancels pending
            // closes without closing anything.
            self.consider_auto_close(id);
        }
    }
}

/// Persists config without stalling the async TUI event loop.
///
/// The write is tiny, but `block_in_place` keeps it off the reactor thread on
/// the multi-thread runtime. Tests and sync callers (no runtime, or a
/// current-thread runtime where `block_in_place` panics) write directly.
fn persist_config(config: &Config, path: Option<&PathBuf>) -> crate::error::Result<()> {
    let save = || match path {
        Some(path) => config.save_to(path),
        None => config.save(),
    };

    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(save)
        }
        _ => save(),
    }
}

#[cfg(test)]
mod tests {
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
            session.dir(),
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
            config_path: Some(config_path.clone()),
        };
        (deps, config_path)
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
            app.trust.ssh_forwarding,
            "the trust rail must reflect the rebuilt sandbox, not a stale flag"
        );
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

    fn keyring_proxy_socket_from_argv(sandbox: &crate::sandbox::Sandbox) -> PathBuf {
        let argv = sandbox.argv("true");
        argv.windows(3)
            .find(|window| window[0] == "--ro-bind" && window[2] == crate::sandbox::SANDBOX_KEYRING)
            .map(|window| PathBuf::from(&window[1]))
            .unwrap_or_else(|| panic!("missing keyring proxy mount in argv: {argv:?}"))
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
        assert!(!app.trust.keyring_forwarding);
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
        assert!(app.trust.keyring_forwarding);
        let first_proxy = keyring_proxy_socket_from_argv(&app.deps.sandbox);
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
        let second_proxy = keyring_proxy_socket_from_argv(&app.deps.sandbox);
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
        assert!(!app.trust.keyring_forwarding);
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
        let proxy_socket = keyring_proxy_socket_from_argv(&app.deps.sandbox);
        let trust_on = app.trust.keyring_forwarding;
        app.save_settings(Config::default());
        let toggle_off_status = app
            .status
            .as_ref()
            .map(|line| line.text.clone())
            .unwrap_or_default();
        let disabled = app.deps.sandbox.forwards_keyring();
        let trust_off = app.trust.keyring_forwarding;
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
        let old_proxy = keyring_proxy_socket_from_argv(&app.deps.sandbox);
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
        let new_proxy = keyring_proxy_socket_from_argv(&app.deps.sandbox);
        assert_ne!(old_proxy, new_proxy);
        assert!(new_proxy.exists());
        assert!(
            old_proxy.exists(),
            "old proxy socket disappeared while a frozen clone still holds it"
        );
        let old_client = std::os::unix::net::UnixStream::connect(&old_proxy)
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
        assert!(!app.trust.keyring_forwarding);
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
            app.trust.ssh_forwarding,
            "the trust rail must reflect the rebuilt sandbox, not a stale flag"
        );
        drop(listener);
    }
}
