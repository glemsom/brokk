//! TUI controller seams extracted from the shell.
//!
//! These are still `App` state transitions, but they are cohesive groups that
//! do not belong in the render/event-loop shell: settings application and
//! persistence, subagent bridge routing, and queued-message dispatch. Keeping
//! them here narrows the surface of `tui/mod.rs` without changing behavior.
//!
//! Known debt: `tui/mod.rs` still owns layout, rendering, and input mapping.
//! A larger split (transcript rendering, permissions) is intentionally out of
//! scope for this correctness pass.

use super::*;
use crate::subagent::JobState;
use crate::tui::settings::SettingsAction;

/// A subagent that reached a terminal state, for out-of-band notifications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedSubagent {
    /// The subagent tab's name.
    pub name: String,
    /// Whether the job failed.
    pub failed: bool,
}

impl App {
    pub(crate) fn apply_settings_action(&mut self, action: Option<SettingsAction>) -> AppAction {
        match action {
            Some(SettingsAction::Close) => {
                self.settings = None;
                AppAction::None
            }
            Some(SettingsAction::Save(config)) => {
                self.save_settings(*config);
                AppAction::None
            }
            Some(SettingsAction::None) | None => AppAction::None,
        }
    }

    /// Persists and applies a settings config without resetting the session.
    ///
    /// The sandbox is rebuilt only when a field baked into it at
    /// construction changed (writable paths, forwarding, agent socket), the
    /// system prompt is re-rendered, and every live runtime is pointed at the
    /// new environment for its next turn. Provider/model/context settings are
    /// read from the shared config at each turn start, so only the shared
    /// `Arc<RwLock<Config>>` needs updating for them to take effect.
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
                    if let Some(settings) = self.settings.as_mut() {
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
            if let Some(settings) = self.settings.as_mut() {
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
            self.pending_auto_close.clear();
        }
        if let Some(sandbox) = new_sandbox {
            self.deps.sandbox = Arc::new(sandbox);
        }
        // Re-derive the rail's ssh indicator from the sandbox that now governs
        // execution: the same rebuilt sandbox the agent runs bash through, so
        // the rail can never disagree with the mount and environment passed to
        // bwrap.
        self.trust.ssh_forwarding = self.deps.sandbox.forwards_ssh_agent();
        // Rebuild from the session's own parts: the instruction set and the
        // skill catalog both survive a settings save, exactly as they do for a
        // catalog rescan.
        let catalog = self
            .deps
            .skills
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .catalog();
        self.deps.system_prompt = crate::prompt::system_prompt_with_parts(
            &self.deps.workspace,
            &self.deps.sandbox,
            &catalog,
            &self.deps.instructions,
            config.prompt_profile,
        );

        for tab in &mut self.tabs {
            if let Some(runtime) = tab.runtime.as_mut() {
                runtime.update_session(self.deps.sandbox.clone(), self.deps.system_prompt.clone());
            }
        }

        // Main's rail telemetry follows the saved config immediately (the next
        // turn picks it up). Subagent tabs keep their spawn-frozen values.
        if let Some(main) = self.tabs.first_mut() {
            main.model = config.provider.model.clone();
            main.context_window = config.provider.context_window;
            main.turn_cap = config.session_turn_cap;
        }
        self.settings = None;
        self.set_status(
            "✔ settings saved — provider/model apply to the next turn",
            Duration::from_secs(4),
        );
    }

    /// Takes the prompts whose turns became due, for the event loop to start.
    pub fn drain_pending_dispatches(&mut self) -> Vec<(TabId, QueuedMessage)> {
        std::mem::take(&mut self.pending_dispatches)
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
                    tab.queue.push_front(message);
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
                let terminal = !matches!(state, JobState::Running);
                let name = {
                    let tab = &mut self.tabs[index];
                    // A queued follow-up may already have started on this
                    // tab; do not let the old job's finish overwrite it.
                    if tab.cancel.is_none() {
                        tab.status = match state {
                            JobState::Running => TabStatus::Running,
                            JobState::Done => TabStatus::Done,
                            JobState::Failed => TabStatus::Failed,
                        };
                    }
                    tab.job_finished |= terminal;
                    tab.name.clone()
                };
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
        let mut tab = AgentTab::new(info.name, info.role);
        tab.status = TabStatus::Running;
        tab.runtime = Some(info.runtime);
        tab.cancel = Some(info.cancel);
        tab.session_id = info.session_id;
        tab.session_dir = info.session_dir;
        tab.model = info.model;
        tab.context_window = info.context_window;
        tab.turn_cap = info.turn_cap;
        tab.blocks.push(TranscriptBlock {
            kind: BlockKind::User,
            body: info.prompt,
        });
        let tab_id = tab.id;
        self.tabs.push(tab);
        self.subagent_tabs.insert(info.id.clone(), tab_id);
        self.set_status(
            format!("subagent {} spawned", info.id),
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
        if mode == AutoCloseMode::Off {
            self.pending_auto_close.remove(&id);
            return;
        }
        let Some(index) = self.tab_index(id) else {
            return;
        };
        let tab = &self.tabs[index];
        if tab.is_main() || tab.is_running() {
            return;
        }
        if !matches!(tab.status, TabStatus::Done | TabStatus::Failed) {
            return;
        }
        if !tab.queue.is_empty()
            || self
                .pending_dispatches
                .iter()
                .any(|(target, _)| *target == id)
        {
            // The queued turn starts instead of closing; it is not finished.
            self.pending_auto_close.remove(&id);
            return;
        }
        let successful = tab.status == TabStatus::Done && !tab.interrupted;
        if !mode.should_close(successful) {
            self.pending_auto_close.remove(&id);
            return;
        }
        if index == self.active_tab {
            if self.pending_auto_close.insert(id) {
                let name = self.tabs[index].name.clone();
                self.set_status(
                    format!("{name} finished · closes when you switch tabs"),
                    Duration::from_secs(4),
                );
            }
            return;
        }
        self.pending_auto_close.remove(&id);
        self.auto_close_tab(id);
    }

    /// Closes a settled tab after auto-close decided it may go.
    ///
    /// The completion toast targeting this tab is intentionally kept so its
    /// click falls back to main with a status note instead of dead-ending.
    fn auto_close_tab(&mut self, id: TabId) {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) else {
            return;
        };
        if tab.is_main() {
            return;
        }
        let name = tab.name.clone();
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
            .pending_auto_close
            .iter()
            .copied()
            .filter(|id| *id != newly_active)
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
    /// Unix-socket path limits hold.
    /// Deps plus the config path they persist to. The temp dir is kept alive
    /// (leaked) so the paths inside it stay valid for the test body.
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

    /// S5: `ssh_agent_socket` is as baked into the sandbox at construction as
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
