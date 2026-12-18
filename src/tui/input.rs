//! Modal input ownership and the single command seam.
//!
//! A single decision answers which modal surface owns terminal input for the
//! current state. Key, mouse, and paste handlers consult this instead of each
//! re-encoding the priority order. Keyboard shortcuts, palette entries, and
//! hitbox activations all normalize to one [`Command`] value, applied in one
//! place.

use crate::config::Config;
use crate::skills::Skill;
use crate::tui::mission::ToastId;
use crate::tui::tab_session::BlockKind;
use crate::tui::transcript::LinkTarget;
use crate::tui::trust_panel::CopyField;
use crate::tui::TabId;

use super::App;

/// A modal surface that can take input away from the composer and transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSurface {
    Settings,
    SkillPicker,
    CommandPalette,
    MissionControl,
    Zoom,
}

/// The terminal input channel being routed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    Key,
    Mouse,
    Paste,
}

/// One command value produced by keyboard, palette, or hitbox input.
///
/// Variants that correspond to terminal side effects (`Copy`, `OpenLink`,
/// `ReadClipboard`, `Quit`) are returned to the shell; all other variants are
/// applied by [`App::apply_command`] and produce [`Command::None`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    None,
    Quit,
    Copy(String),
    CopyTrust(CopyField),
    Submit(String),
    InvokeSkill { skill: Skill, args: String },
    OpenLink(LinkTarget),
    ReadClipboard { mime_types: Vec<String> },
    NextTab,
    PreviousTab,
    MainTab,
    ActivateTab(TabId),
    CloseActiveTab,
    CloseTab(TabId),
    MissionControl,
    CloseMission,
    MissionMove(isize),
    MissionHome,
    MissionEnd,
    CloseFinishedTabs,
    Settings,
    CloseSettings,
    SaveSettings(Box<Config>),
    OpenPalette,
    ClosePalette,
    OpenSkillPicker,
    CloseSkillPicker,
    SkillPickerCancel,
    SkillPickerSelect(String),
    SkillPickerUnknown(String),
    RemoveAttachment,
    CopyTranscript,
    CopySessionId,
    CopySessionTemp,
    ScrollTop,
    ScrollBottom,
    PageUp,
    PageDown,
    ScrollRows(isize),
    Expand { key: String },
    Collapse { key: String },
    Retry { call_id: String },
    ZoomImage { id: String },
    CloseZoom,
    MissionCard(TabId),
    FocusToast(ToastId),
    InterruptTurn,
    QueueComposer,
    AcceptAutocomplete,
    SyncAutocomplete,
    CloseAutocomplete,
}

// Modal surfaces are normally mutually exclusive; these orders preserve the
// established precedence if a test or a race opens two at once. Zoom is modal
// only for pointer presses; keys still belong to the shell and paste passes
// through (Esc closes zoom in the ordinary key path).
const KEY_PRIORITY: &[InputSurface] = &[
    InputSurface::Settings,
    InputSurface::SkillPicker,
    InputSurface::CommandPalette,
    InputSurface::MissionControl,
];

const MOUSE_PRIORITY: &[InputSurface] = &[
    InputSurface::CommandPalette,
    InputSurface::Settings,
    InputSurface::SkillPicker,
    InputSurface::MissionControl,
    InputSurface::Zoom,
];

const PASTE_PRIORITY: &[InputSurface] = &[
    InputSurface::Settings,
    InputSurface::SkillPicker,
    InputSurface::CommandPalette,
    InputSurface::MissionControl,
];

impl App {
    /// Returns the surface that owns `kind` input right now, if any.
    ///
    /// Mouse wheel scrolling is resolved before this decision because it moves
    /// the transcript even while an overlay is open.
    pub(crate) fn input_owner(&self, kind: InputKind) -> Option<InputSurface> {
        let priority = match kind {
            InputKind::Key => KEY_PRIORITY,
            InputKind::Mouse => MOUSE_PRIORITY,
            InputKind::Paste => PASTE_PRIORITY,
        };
        priority
            .iter()
            .copied()
            .find(|surface| self.surface_is_open(*surface))
    }

    fn surface_is_open(&self, surface: InputSurface) -> bool {
        match surface {
            InputSurface::Settings => self.settings.is_some(),
            InputSurface::SkillPicker => self.picker.open,
            InputSurface::CommandPalette => self.palette.open,
            InputSurface::MissionControl => self.mission.open,
            InputSurface::Zoom => self.zoom.is_some(),
        }
    }

    /// Applies one command's state transitions and returns the residual
    /// terminal/async side effect for the shell, if any.
    pub fn apply_command(&mut self, command: Command) -> Command {
        use Command::*;
        match command {
            None => None,
            Quit => {
                self.quit = true;
                Quit
            }
            Copy(value) => {
                let chars = value.chars().count();
                self.set_status(
                    format!("✔ copied {chars} chars to clipboard"),
                    std::time::Duration::from_millis(1500),
                );
                Copy(value)
            }
            CopyTrust(field) => {
                self.trust_copy_focus = Some(field);
                let value = self.active_trust().copy_value(field);
                self.set_status(
                    format!("✔ copied {}", field.label()),
                    std::time::Duration::from_millis(1500),
                );
                Copy(value)
            }
            Submit(text) => self.apply_submit(text),
            InvokeSkill { skill, args } => InvokeSkill { skill, args },
            OpenLink(target) => {
                let raw = match &target {
                    LinkTarget::Url(url) => url.clone(),
                    LinkTarget::File(path) => path.display().to_string(),
                };
                if crate::ctl::methods::safe_target(&raw).is_none() {
                    self.set_status("ignored unsafe link", std::time::Duration::from_secs(4));
                    return None;
                }
                OpenLink(target)
            }
            ReadClipboard { mime_types } => {
                self.set_status("reading clipboard…", std::time::Duration::from_secs(2));
                ReadClipboard { mime_types }
            }
            NextTab => {
                let next = (self.active_tab + 1) % self.tabs.len();
                self.activate_tab(next);
                None
            }
            PreviousTab => {
                let previous = if self.active_tab == 0 {
                    self.tabs.len() - 1
                } else {
                    self.active_tab - 1
                };
                self.activate_tab(previous);
                None
            }
            MainTab => {
                self.activate_tab(0);
                None
            }
            ActivateTab(id) => {
                self.activate_tab_id(id);
                None
            }
            CloseActiveTab => {
                let id = self.active().id;
                self.close_tab(id);
                None
            }
            CloseTab(id) => {
                self.close_tab(id);
                None
            }
            MissionControl => {
                self.open_mission_control();
                None
            }
            CloseMission => {
                self.mission.close();
                None
            }
            MissionMove(delta) => {
                self.mission.move_selection(delta, self.tabs.len());
                None
            }
            MissionHome => {
                self.mission.selected = 0;
                None
            }
            MissionEnd => {
                self.mission.selected = self.tabs.len().saturating_sub(1);
                None
            }
            CloseFinishedTabs => {
                self.close_finished_tabs();
                None
            }
            Settings => {
                self.open_settings();
                None
            }
            CloseSettings => {
                self.settings = Option::None;
                None
            }
            SaveSettings(config) => {
                self.save_settings(*config);
                None
            }
            OpenPalette => {
                self.autocomplete.close();
                self.clear_inline_images();
                self.palette.open();
                None
            }
            ClosePalette => {
                self.palette.close();
                None
            }
            OpenSkillPicker => {
                self.open_skill_picker();
                None
            }
            CloseSkillPicker => {
                self.picker.close();
                None
            }
            SkillPickerCancel => {
                self.picker.close();
                self.composer.set_text("");
                None
            }
            SkillPickerSelect(name) => {
                self.picker.close();
                self.composer.set_text(&format!("/{name} "));
                None
            }
            SkillPickerUnknown(query) => {
                self.picker.close();
                self.composer.set_text(&format!("/{query}"));
                let message = format!("unknown skill: /{query}");
                self.push_block(BlockKind::Error, message.clone());
                self.set_status(message, std::time::Duration::from_secs(5));
                None
            }
            RemoveAttachment => {
                self.remove_last_attachment();
                None
            }
            CopyTranscript => {
                let text = self.rendered_rows.join("\n");
                if text.is_empty() {
                    self.set_status("nothing to copy yet", std::time::Duration::from_secs(2));
                    None
                } else {
                    let rows = self.rendered_rows.len();
                    self.set_status(
                        format!("✔ copied {rows} transcript rows"),
                        std::time::Duration::from_millis(1500),
                    );
                    Copy(text)
                }
            }
            CopySessionId => self.apply_command(CopyTrust(CopyField::SessionGuid)),
            CopySessionTemp => self.apply_command(CopyTrust(CopyField::SessionTemp)),
            ScrollTop => {
                self.scroll = 0;
                self.follow_tail = false;
                None
            }
            ScrollBottom => {
                self.scroll_to_end();
                None
            }
            PageUp => {
                let step = self.layout.main_inner.height.max(1) as isize;
                self.scroll_by(-step);
                None
            }
            PageDown => {
                let step = self.layout.main_inner.height.max(1) as isize;
                self.scroll_by(step);
                None
            }
            ScrollRows(delta) => {
                self.scroll_by(delta);
                None
            }
            Expand { key } => {
                self.tabs[self.active_tab].session_mut().expand_call(key);
                if self.follow_tail {
                    self.scroll_to_end();
                }
                None
            }
            Collapse { key } => {
                self.tabs[self.active_tab].session_mut().collapse_call(&key);
                if self.follow_tail {
                    self.scroll_to_end();
                }
                None
            }
            Retry { call_id } => self.apply_retry(&call_id),
            ZoomImage { id } => {
                self.open_zoom(&id);
                None
            }
            CloseZoom => {
                self.close_zoom();
                None
            }
            MissionCard(id) => {
                self.mission.close();
                self.activate_tab_id(id);
                None
            }
            FocusToast(id) => {
                if let Some(toast) = self.toasts.dismiss(id) {
                    let target = toast.target_tab;
                    if self.tab_index(target).is_some() {
                        self.activate_tab_id(target);
                    } else {
                        self.activate_tab(0);
                        self.set_status(
                            "subagent tab auto-closed · result is available to the main agent",
                            std::time::Duration::from_secs(4),
                        );
                    }
                }
                None
            }
            InterruptTurn => {
                if self.tabs[self.active_tab].session_mut().interrupt_turn() {
                    self.chrome_interrupted = true;
                    self.set_status("interrupting…", std::time::Duration::from_secs(2));
                }
                None
            }
            QueueComposer => {
                let text = self.composer.take_text();
                let attachments = std::mem::take(&mut self.attachments);
                self.autocomplete.close();
                if !text.trim().is_empty() || !attachments.is_empty() {
                    self.enqueue_message(text, attachments);
                }
                None
            }
            AcceptAutocomplete => {
                self.accept_autocomplete();
                None
            }
            SyncAutocomplete => {
                self.sync_autocomplete();
                None
            }
            CloseAutocomplete => {
                self.autocomplete.close();
                None
            }
        }
    }

    fn apply_submit(&mut self, text: String) -> Command {
        self.autocomplete.close();
        // Slash commands are a main-tab affordance. A subagent tab sends
        // `/...` literally as follow-up text.
        if self.active_tab == 0 && self.attachments.is_empty() {
            if let Some((name, args)) = super::parse_skill_command(&text) {
                return match self.resolve_skill(name) {
                    Some(skill) => Command::InvokeSkill {
                        skill,
                        args: args.to_string(),
                    },
                    None => {
                        self.composer.set_text(&text);
                        let message = format!("unknown skill: /{name}");
                        self.push_block(BlockKind::Error, message.clone());
                        self.set_status(message, std::time::Duration::from_secs(5));
                        return Command::None;
                    }
                };
            }
        }
        if !text.trim().is_empty() || !self.attachments.is_empty() {
            let recorded = self.attachments.clone();
            self.tabs[self.active_tab]
                .session_mut()
                .submit_message(&text, recorded);
            self.scroll_to_end();
            Command::Submit(text)
        } else {
            Command::None
        }
    }

    fn apply_retry(&mut self, call_id: &str) -> Command {
        let index = self.active_tab;
        let Some(retry) = self.tabs[index]
            .transcript_snapshot()
            .retry_call(call_id)
            .cloned()
        else {
            return Command::None;
        };
        let prompt = retry.prompt();
        let notice = format!("↻ retry requested · {call_id} · {}", retry.summary());
        {
            let welcome = self.tabs[index].transcript_snapshot().is_welcome();
            let session = self.tabs[index].session_mut();
            if welcome {
                session.remove_first_block();
            }
            session.push_block(BlockKind::Notice, notice.clone());
        }
        if index == 0 {
            let _ = self
                .deps
                .session
                .record(&crate::session::TranscriptEvent::notice(notice));
        }

        if self.tabs[index].is_busy() {
            self.enqueue_message(prompt, Vec::new());
            self.set_status(
                "retry queued · dispatches when the turn ends",
                std::time::Duration::from_secs(3),
            );
            return Command::None;
        }

        self.tabs[index]
            .session_mut()
            .push_user_message(prompt.clone());
        self.scroll_to_end();
        Command::Submit(prompt)
    }

    /// Performs the async/terminal side effects of a residual command and
    /// applies the single submit-recovery path for failed turn starts.
    pub(crate) fn finish_command(
        &mut self,
        command: Command,
        ui_tx: &tokio::sync::mpsc::UnboundedSender<(TabId, crate::agent::AgentEvent)>,
    ) -> Command {
        match command {
            Command::Submit(prompt) => {
                if let Err(error) = self.start_turn(prompt.clone(), ui_tx) {
                    self.restore_after_failed_submit(prompt);
                    self.push_block(BlockKind::Error, error.to_string());
                    self.set_status("could not start turn", std::time::Duration::from_secs(4));
                }
                Command::None
            }
            Command::InvokeSkill { skill, args } => {
                if let Err(error) = self.invoke_skill(skill, args, ui_tx) {
                    self.apply_command(Command::CloseSkillPicker);
                    self.push_block(BlockKind::Error, error.to_string());
                    self.set_status("could not start turn", std::time::Duration::from_secs(4));
                }
                Command::None
            }
            other => other,
        }
    }
}
