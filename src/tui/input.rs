//! Modal input ownership and the single command seam.
//!
//! A single decision answers which modal surface owns terminal input for the
//! current state. Key, mouse, and paste handlers consult this instead of each
//! re-encoding the priority order. Keyboard shortcuts, palette entries, and
//! hitbox activations all normalize to one [`Command`] value, applied in one
//! place.
//!
//! [`InputOwner`] owns the modal state (settings, palette, mission control,
//! skill picker, autocomplete, zoom) and the dispatch interface for key, mouse,
//! and paste input. The shell keeps layout, rendering, and event-loop
//! sequencing.

use std::time::{Duration, Instant};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;

use crate::attachment::{self, AttachmentOrigin, ClipboardPush};
use crate::config::Config;
use crate::skills::Skill;
use crate::tui::autocomplete::Autocomplete;
use crate::tui::composer::ComposerAction;
use crate::tui::inline_images::ZoomImage;
use crate::tui::mission::{MissionControl, ToastId};
use crate::tui::palette::{CommandPalette, PaletteOutcome};
use crate::tui::selection::selected_text;
use crate::tui::settings::{SettingsAction, SettingsPane};
use crate::tui::skill_picker::{PickerAction, SkillPicker};
use crate::tui::tab_session::BlockKind;
use crate::tui::transcript::{Hitbox, HitboxAction, LinkTarget, PRIORITY_TRANSCRIPT};
use crate::tui::trust_panel::CopyField;
use crate::tui::TabId;

use super::{parse_skill_command, App};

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

/// The modal and anchored-overlay state together with the dispatch interface
/// that turns key, mouse, and paste input into [`Command`]s.
pub struct InputOwner {
    /// Open settings overlay, if any.
    pub settings: Option<SettingsPane>,
    /// `Ctrl+K` command palette.
    pub palette: CommandPalette,
    /// `F3` mission-control overlay.
    pub mission: MissionControl,
    /// `/` skill picker.
    pub picker: SkillPicker,
    /// `@` file/folder picker anchored above the composer.
    pub autocomplete: Autocomplete,
    /// Zoom overlay over one inline transcript image.
    pub zoom: Option<ZoomImage>,
    /// Screen rectangle of the zoom overlay from the last frame.
    pub zoom_rect: Option<Rect>,
}

impl InputOwner {
    pub fn new(autocomplete: Autocomplete) -> Self {
        Self {
            settings: None,
            palette: CommandPalette::new(),
            mission: MissionControl::new(),
            picker: SkillPicker::new(),
            autocomplete,
            zoom: None,
            zoom_rect: None,
        }
    }

    /// Returns the surface that owns `kind` input right now, if any.
    ///
    /// Mouse wheel scrolling is resolved before this decision because it moves
    /// the transcript even while an overlay is open.
    pub fn modal_owner(&self, kind: InputKind) -> Option<InputSurface> {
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

    /// Whether any modal or anchored overlay owns the frame right now.
    pub fn overlay_open(&self) -> bool {
        self.settings.is_some()
            || self.palette.open
            || self.mission.open
            || self.picker.open
            || self.autocomplete.is_open()
    }

    /// Closes the zoom overlay and reports whether it was open.
    pub fn close_zoom(&mut self) -> bool {
        if self.zoom.take().is_some() {
            self.zoom_rect = None;
            true
        } else {
            false
        }
    }

    /// Returns true when a modal surface consumed this paste.
    pub fn handle_paste(&mut self, _text: &str) -> bool {
        self.modal_owner(InputKind::Paste).is_some()
    }

    /// Handles a key press owned by a modal surface.
    ///
    /// Returns `None` when no modal owns keys (the shell's ordinary key path
    /// should run), or `Some(command)` when the modal consumed the key.
    pub fn handle_key(&mut self, key: KeyEvent, tab_ids: &[TabId]) -> Option<Command> {
        let owner = self.modal_owner(InputKind::Key)?;
        let command = match owner {
            InputSurface::Settings => {
                let action = self.settings.as_mut().map(|pane| pane.handle_key(key));
                self.settings_command(action)
            }
            InputSurface::SkillPicker => match self.picker.handle_key(key) {
                PickerAction::None => Command::None,
                PickerAction::Cancel => {
                    self.picker.close();
                    Command::SkillPickerCancel
                }
                PickerAction::Select(name) => {
                    self.picker.close();
                    Command::SkillPickerSelect(name)
                }
                PickerAction::Unknown(query) => {
                    self.picker.close();
                    Command::SkillPickerUnknown(query)
                }
            },
            InputSurface::CommandPalette => match self.palette.handle_key(key) {
                PaletteOutcome::None => Command::None,
                PaletteOutcome::Close => {
                    self.palette.close();
                    Command::None
                }
                PaletteOutcome::Run(action) => {
                    self.palette.close();
                    action
                }
            },
            InputSurface::MissionControl => self.handle_mission_key(key, tab_ids),
            InputSurface::Zoom => Command::None,
        };
        Some(command)
    }

    /// Handles a mouse event owned by a modal surface.
    ///
    /// `hit` is the resolved interaction hitbox at the pointer, if any. Returns
    /// `None` when no modal surface owns pointer presses, or `Some(command)`
    /// when the press was consumed.
    pub fn handle_mouse(&mut self, mouse: MouseEvent, hit: Option<&Hitbox>) -> Option<Command> {
        let owner = self.modal_owner(InputKind::Mouse)?;
        let command = match owner {
            InputSurface::CommandPalette | InputSurface::SkillPicker => Command::None,
            InputSurface::Settings => {
                let action = self.settings.as_mut().map(|pane| pane.handle_mouse(mouse));
                self.settings_command(action)
            }
            InputSurface::MissionControl => {
                if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
                    Command::None
                } else {
                    match hit.map(|hit| &hit.action) {
                        Some(Command::MissionCard(id)) => {
                            let id = *id;
                            self.mission.close();
                            Command::MissionCard(id)
                        }
                        Some(action @ Command::CloseTab(_)) => action.clone(),
                        _ => Command::None,
                    }
                }
            }
            InputSurface::Zoom => {
                if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
                    self.close_zoom();
                }
                Command::None
            }
        };
        Some(command)
    }

    fn settings_command(&mut self, action: Option<SettingsAction>) -> Command {
        match action {
            Some(SettingsAction::Close) => {
                self.settings = None;
                Command::None
            }
            Some(SettingsAction::Save(config)) => Command::SaveSettings(config),
            Some(SettingsAction::None) | None => Command::None,
        }
    }

    fn handle_mission_key(&mut self, key: KeyEvent, tab_ids: &[TabId]) -> Command {
        match key.code {
            KeyCode::Esc | KeyCode::F(3) => {
                self.mission.close();
                Command::None
            }
            KeyCode::Up | KeyCode::Char('p') => {
                self.mission.move_selection(-1, tab_ids.len());
                Command::None
            }
            KeyCode::Down | KeyCode::Char('n') => {
                self.mission.move_selection(1, tab_ids.len());
                Command::None
            }
            KeyCode::Home => {
                self.mission.selected = 0;
                Command::None
            }
            KeyCode::End => {
                self.mission.selected = tab_ids.len().saturating_sub(1);
                Command::None
            }
            KeyCode::Enter => {
                let command = self
                    .mission
                    .selected_tab(tab_ids.len())
                    .and_then(|index| tab_ids.get(index))
                    .copied()
                    .map(Command::MissionCard)
                    .unwrap_or(Command::None);
                if command != Command::None {
                    self.mission.close();
                }
                command
            }
            KeyCode::Char('X') => Command::CloseFinishedTabs,
            KeyCode::Char('x') | KeyCode::Delete => self
                .mission
                .selected_tab(tab_ids.len())
                .and_then(|index| tab_ids.get(index))
                .copied()
                .map(Command::CloseTab)
                .unwrap_or(Command::None),
            _ => Command::None,
        }
    }
}

impl App {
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
                    Duration::from_millis(1500),
                );
                Copy(value)
            }
            CopyTrust(field) => {
                self.trust_copy_focus = Some(field);
                let value = self.active_trust().copy_value(field);
                self.set_status(
                    format!("✔ copied {}", field.label()),
                    Duration::from_millis(1500),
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
                    self.set_status("ignored unsafe link", Duration::from_secs(4));
                    return None;
                }
                OpenLink(target)
            }
            ReadClipboard { mime_types } => {
                self.set_status("reading clipboard…", Duration::from_secs(2));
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
                self.input.mission.close();
                None
            }
            MissionMove(delta) => {
                self.input.mission.move_selection(delta, self.tabs.len());
                None
            }
            MissionHome => {
                self.input.mission.selected = 0;
                None
            }
            MissionEnd => {
                self.input.mission.selected = self.tabs.len().saturating_sub(1);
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
                self.input.settings = Option::None;
                None
            }
            SaveSettings(config) => {
                self.save_settings(*config);
                None
            }
            OpenPalette => {
                self.input.autocomplete.close();
                self.clear_inline_images();
                self.input.palette.open();
                None
            }
            ClosePalette => {
                self.input.palette.close();
                None
            }
            OpenSkillPicker => {
                self.open_skill_picker();
                None
            }
            CloseSkillPicker => {
                self.input.picker.close();
                None
            }
            SkillPickerCancel => {
                self.input.picker.close();
                self.composer.set_text("");
                None
            }
            SkillPickerSelect(name) => {
                self.input.picker.close();
                self.composer.set_text(&format!("/{name} "));
                None
            }
            SkillPickerUnknown(query) => {
                self.input.picker.close();
                self.composer.set_text(&format!("/{query}"));
                let message = format!("unknown skill: /{query}");
                self.push_block(BlockKind::Error, message.clone());
                self.set_status(message, Duration::from_secs(5));
                None
            }
            RemoveAttachment => {
                self.remove_last_attachment();
                None
            }
            CopyTranscript => {
                let text = self.rendered_rows.join("\n");
                if text.is_empty() {
                    self.set_status("nothing to copy yet", Duration::from_secs(2));
                    None
                } else {
                    let rows = self.rendered_rows.len();
                    self.set_status(
                        format!("✔ copied {rows} transcript rows"),
                        Duration::from_millis(1500),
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
                self.input.close_zoom();
                None
            }
            MissionCard(id) => {
                self.input.mission.close();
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
                            Duration::from_secs(4),
                        );
                    }
                }
                None
            }
            InterruptTurn => {
                if self.tabs[self.active_tab].session_mut().interrupt_turn() {
                    self.chrome_interrupted = true;
                    self.set_status("interrupting…", Duration::from_secs(2));
                }
                None
            }
            QueueComposer => {
                let text = self.composer.take_text();
                let attachments = std::mem::take(&mut self.attachments);
                self.input.autocomplete.close();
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
                self.input.autocomplete.close();
                None
            }
        }
    }

    fn apply_submit(&mut self, text: String) -> Command {
        self.input.autocomplete.close();
        // Slash commands are a main-tab affordance. A subagent tab sends
        // `/...` literally as follow-up text.
        if self.active_tab == 0 && self.attachments.is_empty() {
            if let Some((name, args)) = parse_skill_command(&text) {
                return match self.resolve_skill(name) {
                    Some(skill) => Command::InvokeSkill {
                        skill,
                        args: args.to_string(),
                    },
                    None => {
                        self.composer.set_text(&text);
                        let message = format!("unknown skill: /{name}");
                        self.push_block(BlockKind::Error, message.clone());
                        self.set_status(message, Duration::from_secs(5));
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
                Duration::from_secs(3),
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
                    self.set_status("could not start turn", Duration::from_secs(4));
                }
                Command::None
            }
            Command::InvokeSkill { skill, args } => {
                if let Err(error) = self.invoke_skill(skill, args, ui_tx) {
                    self.apply_command(Command::CloseSkillPicker);
                    self.push_block(BlockKind::Error, error.to_string());
                    self.set_status("could not start turn", Duration::from_secs(4));
                }
                Command::None
            }
            other => other,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Command {
        use Command as C;
        if key.kind == KeyEventKind::Release {
            return C::None;
        }

        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.apply_command(C::Quit);
        }

        if self.input.modal_owner(InputKind::Key).is_some() {
            let tab_ids: Vec<TabId> = self.tabs.iter().map(|tab| tab.id).collect();
            let command = self.input.handle_key(key, &tab_ids).unwrap_or(C::None);
            return self.apply_command(command);
        }
        if key.code == KeyCode::F(3) {
            return self.apply_command(C::MissionControl);
        }

        // Ordinary keys are composed in the composer.
        if key.code == KeyCode::Char('k') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.apply_command(C::OpenPalette);
        }

        // Ctrl+V explicitly requests clipboard image data from the terminal.
        // Bracketed text paste stays on the ordinary paste path.
        if key.code == KeyCode::Char('v') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.apply_command(C::ReadClipboard {
                mime_types: vec![
                    "image/png".to_string(),
                    "image/jpeg".to_string(),
                    "image/gif".to_string(),
                    "image/webp".to_string(),
                ],
            });
        }

        // Ctrl+X removes the most recently attached image. It is always
        // consumed so the control key never leaks into the textarea.
        if key.code == KeyCode::Char('x') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.apply_command(C::RemoveAttachment);
        }

        // The `@` popup owns navigation/acceptance keys while it is open.
        if self.input.autocomplete.is_open() {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Esc => {
                    return self.apply_command(C::CloseAutocomplete);
                }
                KeyCode::Up => {
                    self.input.autocomplete.move_selection(-1);
                    return C::None;
                }
                KeyCode::Down => {
                    self.input.autocomplete.move_selection(1);
                    return C::None;
                }
                KeyCode::Char('p') if ctrl => {
                    self.input.autocomplete.move_selection(-1);
                    return C::None;
                }
                KeyCode::Char('n') if ctrl => {
                    self.input.autocomplete.move_selection(1);
                    return C::None;
                }
                KeyCode::Tab => {
                    return self.apply_command(C::AcceptAutocomplete);
                }
                KeyCode::Enter
                    if !key.modifiers.contains(KeyModifiers::SHIFT)
                        && self.input.autocomplete.selected_match().is_some() =>
                {
                    return self.apply_command(C::AcceptAutocomplete);
                }
                _ => {}
            }
        }

        if key.code == KeyCode::F(2)
            || (key.code == KeyCode::Char('s') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            return self.apply_command(C::Settings);
        }

        // Tooltips and transcript keyboard focus are dismissed before any
        // global shortcut runs, so Esc never interrupts a turn just to close
        // a hover affordance.
        if key.code == KeyCode::Esc {
            if self.hover_tab_index.is_some() || self.hover_tab_rect.is_some() {
                self.hover_tab_index = None;
                self.hover_tab_rect = None;
                return C::None;
            }
            if self.transcript_focus.is_some() {
                self.transcript_focus = None;
                return C::None;
            }
        }

        // Alt+Left/Right walks interactive transcript controls. The composer
        // only sees ordinary text keys, so typing still works while focused.
        if key.modifiers.contains(KeyModifiers::ALT) {
            match key.code {
                KeyCode::Left => {
                    self.move_transcript_focus(-1);
                    return C::None;
                }
                KeyCode::Right => {
                    self.move_transcript_focus(1);
                    return C::None;
                }
                _ => {}
            }
        }

        // Enter activates the focused transcript control instead of submitting.
        if key.code == KeyCode::Enter && self.transcript_focus.is_some() {
            if let Some(hit) = self.focused_transcript_hitbox() {
                return self.activate_hitbox(&hit);
            }
            self.transcript_focus = None;
        }

        match key.code {
            KeyCode::PageUp => {
                return self.apply_command(C::PageUp);
            }
            KeyCode::PageDown => {
                return self.apply_command(C::PageDown);
            }
            KeyCode::Home => {
                return self.apply_command(C::ScrollTop);
            }
            KeyCode::End => {
                return self.apply_command(C::ScrollBottom);
            }
            KeyCode::F(1) => {
                return self.apply_command(C::MainTab);
            }
            KeyCode::F(6) => {
                self.cycle_trust_copy_focus();
                return C::None;
            }
            KeyCode::Char('y') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(field) = self.trust_copy_focus {
                    return self.apply_command(C::CopyTrust(field));
                }
                return C::None;
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return self.apply_command(C::CloseActiveTab);
            }
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return self.apply_command(C::NextTab);
            }
            KeyCode::BackTab if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return self.apply_command(C::PreviousTab);
            }
            KeyCode::Esc => {
                if self.input.zoom.is_some() {
                    return self.apply_command(C::CloseZoom);
                }
                return self.apply_command(C::InterruptTurn);
            }
            _ => {}
        }

        // `/` at the start of an empty composer opens the skill picker — but
        // only on the main tab. On subagent tabs `/` is ordinary text.
        if self.active_tab == 0
            && key.code == KeyCode::Char('/')
            && key.modifiers.is_empty()
            && self.composer.is_empty()
        {
            return self.apply_command(C::OpenSkillPicker);
        }

        // Never start a second concurrent turn: queue the message and let the
        // tab's `Done` event dispatch it.
        if key.code == KeyCode::Enter
            && !key.modifiers.contains(KeyModifiers::SHIFT)
            && self.active().is_busy()
        {
            return self.apply_command(C::QueueComposer);
        }

        match self.composer.handle_key(key) {
            ComposerAction::Handled => self.apply_command(C::SyncAutocomplete),
            ComposerAction::Submit(text) => self.apply_command(C::Submit(text)),
        }
    }

    /// Handles a bracketed paste.
    ///
    /// Kitty clipboard replies are chunked `OSC 5522` packets; image chunks are
    /// stored as attachments, and anything else remains ordinary text paste.
    pub fn handle_paste(&mut self, text: &str) {
        // A modal surface owns the input channel: pasted text must not land
        // in the composer or in a modal's own text while it is open.
        if self.input.handle_paste(text) {
            return;
        }
        // Terminals that advertise drag-and-drop deliver a path or `file://` URL
        // as a bracketed paste. Route it through the same validation/storage
        // path as a clipboard image instead of inserting the raw path as text.
        if let Some(drop) = attachment::normalize_drop_paths(text) {
            if drop.paths.is_empty() && drop.explicit {
                self.set_status(
                    format!(
                        "dropped file is not a supported image — use PNG, JPEG, GIF, or WebP · {}",
                        attachment::LIMITS_HINT
                    ),
                    Duration::from_secs(5),
                );
                return;
            }
            let _ = self.attach_image_paths(&drop.paths, AttachmentOrigin::DragDrop);
            return;
        }
        match self.clipboard.push(text) {
            ClipboardPush::Ignored => {}
            ClipboardPush::Pending => return,
            ClipboardPush::Complete(clipboard) => {
                let mime = clipboard.mime.as_deref();
                if mime.is_some_and(|mime| mime.starts_with("image/")) {
                    let _ = self.attach_image_bytes(&clipboard.data, mime);
                } else {
                    // A text/plain clipboard reply is still a normal paste.
                    self.composer
                        .insert_text(&String::from_utf8_lossy(&clipboard.data));
                    self.sync_autocomplete();
                }
                return;
            }
            ClipboardPush::Error(error) => {
                self.set_status(format!("clipboard: {error}"), Duration::from_secs(5));
                return;
            }
        }
        self.composer.insert_text(text);
        self.sync_autocomplete();
    }

    /// Handles one mouse event.
    ///
    /// Resolution order is explicit: a mouse wheel is resolved first and scrolls
    /// the active tab's transcript wherever the pointer lands, so it still works
    /// with an open overlay; then an overlay owns the frame for every other press;
    /// then the shared interaction registry resolves active controls and
    /// transcript hitboxes by precedence. Drag-selection starts only on a press,
    /// never on hover, and a drag always copies instead of activating a
    /// transcript hitbox under the pointer.
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Command {
        // The wheel is the pointer form of PgUp/PgDn and is resolved before every
        // overlay: it scrolls the active tab's transcript wherever the pointer
        // lands, so a wheel over mission control, settings, or the palette still
        // scrolls. It never starts a selection and never activates the control
        // under the pointer. A notch moves [`WHEEL_SCROLL_ROWS`] rows; scrolling
        // away from the tail detaches the view and reaching the tail re-attaches
        // it through [`App::scroll_by`], the rule PgUp/PgDn already follow.
        if let Some(delta) = super::wheel_delta(mouse.kind) {
            return self.apply_command(Command::ScrollRows(delta * super::WHEEL_SCROLL_ROWS));
        }
        let modal_hit = self.interaction.hit(mouse.column, mouse.row).cloned();
        if let Some(command) = self.input.handle_mouse(mouse, modal_hit.as_ref()) {
            return self.apply_command(command);
        }

        let layout = self.layout;
        let point = (mouse.column, mouse.row).into();
        match mouse.kind {
            MouseEventKind::Moved => {
                // Hover is visual only. It updates highlight/tooltip state and
                // never starts selection or captures the drag.
                self.hover_toast_at(mouse.column, mouse.row, Instant::now());
                let hit = self.interaction.hit(mouse.column, mouse.row).cloned();
                self.hover_hitbox = hit.clone();
                if let Some((id, rect)) = hit.as_ref().and_then(|hit| match &hit.action {
                    HitboxAction::ActivateTab(id) => Some((*id, hit.rect)),
                    _ => None,
                }) {
                    self.hover_tab_index = self.tab_index(id);
                    self.hover_tab_rect = Some(rect);
                } else {
                    self.hover_tab_index = None;
                    self.hover_tab_rect = None;
                }
                return Command::None;
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(hit) = self.interaction.hit(mouse.column, mouse.row).cloned() {
                    if hit.priority <= PRIORITY_TRANSCRIPT {
                        // A transcript hitbox is activated on release so a
                        // drag that starts on it still selects text.
                        self.pending_hitbox = None;
                        if layout.main_inner.contains(point) {
                            let pos = self.position_at(mouse.column, mouse.row);
                            self.selection.start(pos);
                            self.pending_hitbox = Some(hit);
                        } else {
                            self.selection.clear();
                        }
                    } else {
                        self.pending_hitbox = None;
                        return self.activate_hitbox(&hit);
                    }
                } else if layout.main_inner.contains(point) {
                    self.pending_hitbox = None;
                    let pos = self.position_at(mouse.column, mouse.row);
                    self.selection.start(pos);
                } else {
                    self.pending_hitbox = None;
                    self.selection.clear();
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.selection.dragging && layout.main_inner.width > 0 {
                    let pos = self.position_at_clamped(mouse.column, mouse.row);
                    self.selection.drag_to(pos);
                    self.pending_hitbox = None;
                }
            }
            MouseEventKind::Up(MouseButton::Left) if self.selection.dragging => {
                self.selection.finish();
                let text = selected_text(&self.rendered_rows, &self.selection);
                if !text.is_empty() {
                    self.pending_hitbox = None;
                    return self.apply_command(Command::Copy(text));
                }
                // A press with no drag over a transcript hitbox activates it.
                if let Some(hit) = self.pending_hitbox.take() {
                    return self.activate_hitbox(&hit);
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.pending_hitbox = None;
            }
            _ => {}
        }
        Command::None
    }

    pub(crate) fn activate_hitbox(&mut self, hit: &Hitbox) -> Command {
        let command = match &hit.action {
            HitboxAction::Copy(value) => {
                match self
                    .trust_copy_hitboxes
                    .iter()
                    .find(|copy| copy.rect == hit.rect && copy.value == *value)
                {
                    Some(copy) => Command::CopyTrust(copy.field),
                    None => Command::Copy(value.clone()),
                }
            }
            action => action.clone(),
        };
        self.apply_command(command)
    }
}
