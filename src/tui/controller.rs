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
                self.save_settings(config);
                AppAction::None
            }
            Some(SettingsAction::None) | None => AppAction::None,
        }
    }

    /// Persists and applies a settings config without resetting the session.
    ///
    /// The sandbox is rebuilt only when the writable-path set changed, the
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
            current.sandbox.extra_writable_paths != config.sandbox.extra_writable_paths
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
                    let message = format!("cannot apply sandbox extras: {error:#}");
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
        if let Some(sandbox) = new_sandbox {
            self.deps.sandbox = Arc::new(sandbox);
        }
        self.deps.system_prompt =
            crate::prompt::system_prompt(&self.deps.workspace, &self.deps.sandbox);

        for tab in &mut self.tabs {
            if let Some(runtime) = tab.runtime.as_mut() {
                runtime.update_session(self.deps.sandbox.clone(), self.deps.system_prompt.clone());
            }
        }

        self.trust.model = config.provider.model.clone();
        self.trust.context_window = config.provider.context_window;
        self.trust.turn_cap = config.session_turn_cap;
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
                match state {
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
                }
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
