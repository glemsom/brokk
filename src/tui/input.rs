//! Input ownership and the single command seam.
//!
//! See `docs/architecture/tui.md` for the shared contract.

use std::time::{Duration, Instant};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;

use crate::attachment::{self, AttachmentOrigin, ClipboardPush};
use crate::config::Config;
use crate::skills::{Skill, SkillLoader};
use crate::tui::approval::ApprovalPane;
use crate::tui::autocomplete::Autocomplete;
use crate::tui::composer::ComposerAction;
use crate::tui::inline_images::ZoomImage;
use crate::tui::mission::{MissionControl, ToastId};
use crate::tui::palette::{CommandPalette, PaletteOutcome};
use crate::tui::selection::{selected_text, trimmed_joined_text, Position};
use crate::tui::settings::{SettingsAction, SettingsPane};
use crate::tui::skill_picker::{PickerAction, SkillPicker};
use crate::tui::tab_session::{BlockKind, SubmissionReceipt};
use crate::tui::transcript::{Hitbox, HitboxAction, LinkTarget, PRIORITY_TRANSCRIPT};
use crate::tui::trust_panel::CopyField;
use crate::tui::TabId;

use super::{is_compact_command, is_refresh_skills_command, parse_skill_command, App};

pub(crate) const SELECTION_DRAG_HINT: &str = "release to copy · Esc cancel";

/// A modal or anchored surface that can take input from the composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSurface {
    Approval,
    Settings,
    SkillPicker,
    CommandPalette,
    MissionControl,
    Autocomplete,
    Zoom,
}

/// The terminal input channel being routed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    Key,
    Mouse,
    Paste,
}

/// Shell-supplied context for one input decision.
#[derive(Debug, Clone, Copy, Default)]
pub struct InputContext<'a> {
    /// Stable tab identities in rail order, for mission-control commands.
    pub tab_ids: &'a [TabId],
    pub hit: Option<&'a Hitbox>,
    /// Shell hover affordance is active and Esc should dismiss it first.
    pub hover_pending: bool,
    /// Shell transcript focus is active and Esc should clear it first.
    pub transcript_focus: bool,
}

impl<'a> InputContext<'a> {
    pub fn keys(tab_ids: &'a [TabId]) -> Self {
        Self {
            tab_ids,
            hit: None,
            hover_pending: false,
            transcript_focus: false,
        }
    }

    pub fn pointer(hit: Option<&'a Hitbox>) -> Self {
        Self {
            tab_ids: &[],
            hit,
            hover_pending: false,
            transcript_focus: false,
        }
    }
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
    /// Residual submit after the user block was appended, carrying the receipt
    /// that rolls back exactly that block if the turn cannot start.
    Submit {
        prompt: String,
        receipt: SubmissionReceipt,
    },
    /// Run manual context compaction on the active tab.
    Compact,
    /// Rescan skill files and broadcast the updated catalog to live runtimes.
    RefreshSkills,
    InvokeSkill {
        skill: Skill,
        args: String,
    },
    OpenLink(LinkTarget),
    ReadClipboard {
        mime_types: Vec<String>,
    },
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
    ApproveControlPlane,
    DenyControlPlane,
    Settings,
    CloseSettings,
    SaveSettings(Box<Config>),
    OpenPalette,
    ClosePalette,
    PaletteRun(Box<Command>),
    OpenSkillPicker,
    CloseSkillPicker,
    SkillPickerCancel,
    SkillPickerSelect(String),
    SkillPickerUnknown(String),
    RemoveAttachment,
    CopyConversation,
    CopyAllRows,
    CopySessionId,
    CopySessionTemp,
    ScrollTop,
    ScrollBottom,
    PageUp,
    PageDown,
    ScrollRows(isize),
    Expand {
        key: String,
    },
    Collapse {
        key: String,
    },
    Retry {
        call_id: String,
    },
    ZoomImage {
        id: String,
    },
    CloseZoom,
    MissionCard(TabId),
    FocusToast(ToastId),
    InterruptTurn,
    QueueComposer,
    ComposerKey(KeyEvent),
    PasteText(String),
    AcceptAutocomplete,
    SyncAutocomplete,
    CloseAutocomplete,
    AutocompleteMove(isize),
    CycleTrustCopyFocus,
    MoveTranscriptFocus(isize),
    ClearTranscriptFocus,
    DismissHoverTab,
    MouseHover {
        column: u16,
        row: u16,
    },
    ActivateHitbox {
        hit: Box<Hitbox>,
        clear_pending: bool,
    },
    SelectionStart {
        position: Option<Position>,
        pending: Option<Box<Hitbox>>,
    },
    SelectionDrag {
        position: Position,
    },
    SelectionFinish,
    ClearPendingHitbox,
}

// Precedence is encoded once here. Surfaces normally cannot overlap because
// opening one closes the others; these orders preserve the baseline behavior
// if they do. Autocomplete and zoom claim only their own keys, and mouse/paste
// owners remain the established baseline sets (skill picker is keyboard/paste
// modal only).
const KEY_PRIORITY: &[InputSurface] = &[
    InputSurface::Approval,
    InputSurface::Settings,
    InputSurface::SkillPicker,
    InputSurface::CommandPalette,
    InputSurface::MissionControl,
    InputSurface::Autocomplete,
    InputSurface::Zoom,
];

const MOUSE_PRIORITY: &[InputSurface] = &[
    InputSurface::Approval,
    InputSurface::CommandPalette,
    InputSurface::Settings,
    InputSurface::MissionControl,
    InputSurface::Zoom,
];

const PASTE_PRIORITY: &[InputSurface] = &[
    InputSurface::Approval,
    InputSurface::Settings,
    InputSurface::SkillPicker,
    InputSurface::CommandPalette,
    InputSurface::MissionControl,
];

/// Owns modal/overlay state and turns key, mouse, and paste input into
/// [`Command`]s. The shell renders from this state and applies the commands.
pub struct InputOwner {
    pub approval: ApprovalPane,
    pub settings: Option<SettingsPane>,
    pub palette: CommandPalette,
    pub mission: MissionControl,
    pub picker: SkillPicker,
    pub autocomplete: Autocomplete,
    pub zoom: Option<ZoomImage>,
}

impl InputOwner {
    pub fn new(autocomplete: Autocomplete) -> Self {
        Self {
            approval: ApprovalPane::new(),
            settings: None,
            palette: CommandPalette::new(),
            mission: MissionControl::new(),
            picker: SkillPicker::new(),
            autocomplete,
            zoom: None,
        }
    }

    /// The surface that owns `kind` input right now, if any.
    ///
    /// Wheel scrolling is resolved before this decision in the shell.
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
            InputSurface::Approval => self.approval.is_open(),
            InputSurface::Settings => self.settings.is_some(),
            InputSurface::SkillPicker => self.picker.open,
            InputSurface::CommandPalette => self.palette.open,
            InputSurface::MissionControl => self.mission.open,
            InputSurface::Autocomplete => self.autocomplete.is_open(),
            InputSurface::Zoom => self.zoom.is_some(),
        }
    }

    /// Whether a frame-dimming overlay owns the shell frame.
    ///
    /// Zoom is an input overlay rendered on the shell, not a frame-dimming
    /// overlay, so it is excluded here.
    pub fn overlay_open(&self) -> bool {
        self.approval.is_open()
            || self.settings.is_some()
            || self.palette.open
            || self.mission.open
            || self.picker.open
            || self.autocomplete.is_open()
    }

    /// Whether the composer (and the inline transcript beneath it) is unobscured.
    pub fn composer_focused(&self) -> bool {
        !self.approval.is_open()
            && self.settings.is_none()
            && !self.palette.open
            && !self.mission.open
            && !self.picker.open
    }

    /// The screen card rectangle of the topmost frame overlay, matching what
    /// its renderer draws. This is render geometry, not input dispatch.
    pub fn overlay_card(
        &self,
        viewport: Rect,
        layout: &super::LayoutAreas,
        tab_count: usize,
    ) -> Option<Rect> {
        if let Some(approval) = self.approval.popup_area(viewport) {
            return Some(approval);
        }
        if self.mission.open {
            return crate::tui::mission::overlay_area(viewport, tab_count);
        }
        if let Some(settings) = &self.settings {
            return settings.popup_area(viewport);
        }
        if self.palette.open {
            return crate::tui::palette::overlay_area(viewport, &self.palette);
        }
        if self.autocomplete.is_open() {
            let anchor = super::autocomplete_anchor(layout);
            let area = self.autocomplete.popup_area(anchor);
            return (area.width >= 12 && area.height >= 3).then_some(area);
        }
        if self.picker.open {
            return super::skill_picker_area(layout, &self.picker);
        }
        None
    }

    pub fn close_zoom(&mut self) -> bool {
        self.zoom.take().is_some()
    }

    pub fn open_settings(&mut self, config: &Config) {
        self.close_zoom();
        self.settings = Some(SettingsPane::new(config));
    }

    pub fn open_palette(&mut self) {
        self.autocomplete.close();
        self.close_zoom();
        self.palette.open();
    }

    pub fn open_mission_control(&mut self, tab_count: usize, active_tab: usize) {
        self.autocomplete.close();
        self.close_zoom();
        self.mission.open(tab_count, active_tab);
    }

    pub fn open_skill_picker(&mut self, loader: &SkillLoader) {
        self.close_zoom();
        self.picker.open(loader);
    }

    pub fn open_zoom(&mut self, attachment: crate::attachment::Attachment) {
        self.zoom = Some(ZoomImage::new(attachment));
    }

    pub fn handle_paste(&mut self, text: &str) -> Command {
        match self.modal_owner(InputKind::Paste) {
            Some(InputSurface::Approval) => Command::None,
            Some(InputSurface::Settings) => {
                let action = self.settings.as_mut().map(|pane| pane.handle_paste(text));
                self.settings_command(action)
            }
            Some(_) => Command::None,
            None => Command::PasteText(text.to_string()),
        }
    }

    /// Dispatches a key press owned by a modal surface.
    ///
    /// `None` means the surface lets this key pass through to the shell
    /// (autocomplete navigation claims only its own keys; zoom claims Esc).
    pub fn handle_key(&mut self, key: KeyEvent, ctx: &InputContext<'_>) -> Option<Command> {
        let owner = self.modal_owner(InputKind::Key)?;
        match owner {
            InputSurface::Approval => Some(match self.approval.handle_key(key) {
                Some(true) => Command::ApproveControlPlane,
                Some(false) => Command::DenyControlPlane,
                None => Command::None,
            }),
            InputSurface::Settings => {
                let action = self.settings.as_mut().map(|pane| pane.handle_key(key));
                Some(self.settings_command(action))
            }
            InputSurface::SkillPicker => {
                let action = self.picker.handle_key(key);
                // A built-in row closes the picker and runs its command instead
                // of completing `/<name> ` into the composer.
                if matches!(action, PickerAction::Builtin(_)) {
                    self.picker.close();
                }
                Some(match action {
                    PickerAction::None => Command::None,
                    PickerAction::Cancel => Command::SkillPickerCancel,
                    PickerAction::Select(name) => Command::SkillPickerSelect(name),
                    PickerAction::Builtin(command) => command,
                    PickerAction::Unknown(query) => Command::SkillPickerUnknown(query),
                })
            }
            InputSurface::CommandPalette => Some(match self.palette.handle_key(key) {
                PaletteOutcome::None => Command::None,
                PaletteOutcome::Close => Command::ClosePalette,
                PaletteOutcome::Run(action) => Command::PaletteRun(Box::new(action)),
            }),
            InputSurface::MissionControl => Some(self.handle_mission_key(key, ctx.tab_ids)),
            InputSurface::Autocomplete => self.handle_autocomplete_key(key),
            InputSurface::Zoom => {
                if key.code != KeyCode::Esc {
                    return None;
                }
                if ctx.hover_pending {
                    Some(Command::DismissHoverTab)
                } else if ctx.transcript_focus {
                    Some(Command::ClearTranscriptFocus)
                } else {
                    Some(Command::CloseZoom)
                }
            }
        }
    }

    /// Dispatches a pointer event owned by a modal surface.
    pub fn handle_mouse(&mut self, mouse: MouseEvent, ctx: &InputContext<'_>) -> Option<Command> {
        let owner = self.modal_owner(InputKind::Mouse)?;
        let command = match owner {
            InputSurface::Approval => Command::None,
            InputSurface::CommandPalette => Command::None,
            InputSurface::Settings => {
                let action = self.settings.as_mut().map(|pane| pane.handle_mouse(mouse));
                self.settings_command(action)
            }
            InputSurface::MissionControl => {
                if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
                    Command::None
                } else {
                    match ctx.hit.map(|hit| &hit.action) {
                        Some(Command::MissionCard(id)) => Command::MissionCard(*id),
                        Some(Command::CloseTab(id)) => Command::CloseTab(*id),
                        _ => Command::None,
                    }
                }
            }
            InputSurface::Zoom => {
                if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
                    Command::CloseZoom
                } else {
                    Command::None
                }
            }
            InputSurface::SkillPicker | InputSurface::Autocomplete => Command::None,
        };
        Some(command)
    }

    fn handle_autocomplete_key(&self, key: KeyEvent) -> Option<Command> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => Some(Command::CloseAutocomplete),
            KeyCode::Up => Some(Command::AutocompleteMove(-1)),
            KeyCode::Down => Some(Command::AutocompleteMove(1)),
            KeyCode::Char('p') if ctrl => Some(Command::AutocompleteMove(-1)),
            KeyCode::Char('n') if ctrl => Some(Command::AutocompleteMove(1)),
            KeyCode::Tab => Some(Command::AcceptAutocomplete),
            KeyCode::Enter
                if !key.modifiers.contains(KeyModifiers::SHIFT)
                    && self.autocomplete.selected_match().is_some() =>
            {
                Some(Command::AcceptAutocomplete)
            }
            _ => None,
        }
    }

    fn settings_command(&mut self, action: Option<SettingsAction>) -> Command {
        match action {
            Some(SettingsAction::Close) => Command::CloseSettings,
            Some(SettingsAction::Save(config)) => Command::SaveSettings(config),
            Some(SettingsAction::None) | None => Command::None,
        }
    }

    fn handle_mission_key(&mut self, key: KeyEvent, tab_ids: &[TabId]) -> Command {
        match key.code {
            KeyCode::Esc | KeyCode::F(3) => Command::CloseMission,
            KeyCode::Up | KeyCode::Char('p') => Command::MissionMove(-1),
            KeyCode::Down | KeyCode::Char('n') => Command::MissionMove(1),
            KeyCode::Home => Command::MissionHome,
            KeyCode::End => Command::MissionEnd,
            KeyCode::Enter => self
                .mission
                .selected_tab(tab_ids.len())
                .and_then(|index| tab_ids.get(index))
                .copied()
                .map(Command::MissionCard)
                .unwrap_or(Command::None),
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
    pub fn open_settings(&mut self) {
        self.clear_inline_images();
        let config = self
            .deps
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        self.input.open_settings(&config);
    }

    pub fn open_mission_control(&mut self) {
        self.clear_inline_images();
        self.toasts.set_hover(None, Instant::now());
        self.input
            .open_mission_control(self.tabs.len(), self.active_tab());
    }

    pub fn close_mission_control(&mut self) {
        self.input.mission.close();
    }

    pub fn open_skill_picker(&mut self) {
        if self.active_tab() != 0 {
            return;
        }
        self.clear_inline_images();
        let loader = self
            .deps
            .skills
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.input.open_skill_picker(&loader);
    }

    /// Explicitly rescans skill files and broadcasts the updated catalog to
    /// every live runtime for delivery at its next turn boundary.
    pub fn refresh_skills(&mut self) {
        let catalog = {
            let mut loader = self
                .deps
                .skills
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loader.refresh();
            loader.catalog()
        };
        self.broadcast_skill_catalog(catalog);
        self.set_status("skills refreshed", Duration::from_secs(3));
    }

    pub fn open_zoom(&mut self, id: &str) -> bool {
        let attachment = self
            .active()
            .transcript_snapshot()
            .find_attachment(id)
            .cloned();
        match attachment {
            Some(attachment) => {
                self.input.open_zoom(attachment);
                true
            }
            None => {
                self.set_status("image is no longer available", Duration::from_secs(3));
                false
            }
        }
    }

    pub fn close_zoom(&mut self) {
        self.input.close_zoom();
        self.frame.zoom_rect = None;
    }

    pub fn zoom_open(&self) -> bool {
        self.input.zoom.is_some()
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
                self.pending_copy_status = Some(format!("✔ copied {chars} chars to clipboard"));
                Copy(value)
            }
            CopyTrust(field) => {
                self.trust_copy_focus = Some(field);
                let value = self.active_trust().copy_value(field);
                self.pending_copy_status = Some(format!("✔ copied {}", field.label()));
                Copy(value)
            }
            Submit { prompt, receipt } => Submit { prompt, receipt },
            Compact => Compact,
            RefreshSkills => {
                self.refresh_skills();
                None
            }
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
                let next = (self.active_tab() + 1) % self.tabs.len();
                self.activate_tab(next);
                None
            }
            PreviousTab => {
                let previous = if self.active_tab() == 0 {
                    self.tabs.len() - 1
                } else {
                    self.active_tab() - 1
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
            ApproveControlPlane => {
                self.input.approval.resolve(true);
                None
            }
            DenyControlPlane => {
                self.input.approval.resolve(false);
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
                self.clear_inline_images();
                self.input.open_palette();
                None
            }
            ClosePalette => {
                self.input.palette.close();
                None
            }
            PaletteRun(action) => {
                let _ = self.apply_command(ClosePalette);
                self.apply_command(*action)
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
            CopyConversation => {
                let only_welcome = self
                    .tabs
                    .active()
                    .transcript_snapshot()
                    .blocks
                    .iter()
                    .all(|block| block.kind == BlockKind::Welcome);
                if only_welcome {
                    self.set_status("nothing to copy yet", Duration::from_secs(2));
                    return None;
                }
                match trimmed_joined_text(&self.frame.rendered_rows, &self.frame.rendered_row_joins)
                {
                    Some((text, rows)) => {
                        self.pending_copy_status =
                            Some(format!("✔ copied {rows} conversation rows"));
                        Copy(text)
                    }
                    Option::None => {
                        self.set_status("nothing to copy yet", Duration::from_secs(2));
                        None
                    }
                }
            }
            CopyAllRows => {
                let text = self.frame.rendered_rows.join("\n");
                if text.is_empty() {
                    self.set_status("nothing to copy yet", Duration::from_secs(2));
                    None
                } else {
                    let rows = self.frame.rendered_rows.len();
                    self.pending_copy_status = Some(format!("✔ copied {rows} transcript rows"));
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
                let step = self.frame.layout.main_inner.height.max(1) as isize;
                self.scroll_by(-step);
                None
            }
            PageDown => {
                let step = self.frame.layout.main_inner.height.max(1) as isize;
                self.scroll_by(step);
                None
            }
            ScrollRows(delta) => {
                self.scroll_by(delta);
                None
            }
            Expand { key } => {
                self.tabs.active_mut().expand_call(key);
                if self.follow_tail {
                    self.scroll_to_end();
                }
                None
            }
            Collapse { key } => {
                self.tabs.active_mut().collapse_call(&key);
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
                if self.tabs.active_mut().interrupt_turn() {
                    self.chrome_interrupted = true;
                    self.set_status("interrupting…", Duration::from_secs(2));
                }
                None
            }
            QueueComposer => {
                let text = self.composer.take_text();
                let attachments = self.attachments.take_all();
                self.input.autocomplete.close();
                if !text.trim().is_empty() || !attachments.is_empty() {
                    self.composer.record_submit(&text);
                    self.enqueue_message(text, attachments);
                }
                None
            }
            ComposerKey(key) => match self.composer.handle_key(key) {
                ComposerAction::Handled => self.apply_command(SyncAutocomplete),
                ComposerAction::Submit(text) => self.apply_submit(text),
            },
            PasteText(text) => self.apply_paste_text(&text),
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
            AutocompleteMove(delta) => {
                self.input.autocomplete.move_selection(delta);
                None
            }
            CycleTrustCopyFocus => {
                self.cycle_trust_copy_focus();
                None
            }
            MoveTranscriptFocus(delta) => {
                self.move_transcript_focus(delta);
                None
            }
            ClearTranscriptFocus => {
                self.transcript_focus = Option::None;
                None
            }
            DismissHoverTab => {
                self.hover_tab_index = Option::None;
                self.hover_tab_rect = Option::None;
                None
            }
            MouseHover { column, row } => {
                self.hover_toast_at(column, row, Instant::now());
                let hit = self.frame.interaction.hit(column, row).cloned();
                self.hover_hitbox = hit.clone();
                if let Some((id, rect)) = hit.as_ref().and_then(|hit| match &hit.action {
                    HitboxAction::ActivateTab(id) => Some((*id, hit.rect)),
                    _ => Option::None,
                }) {
                    self.hover_tab_index = self.tab_index(id);
                    self.hover_tab_rect = Some(rect);
                } else {
                    self.hover_tab_index = Option::None;
                    self.hover_tab_rect = Option::None;
                }
                None
            }
            ActivateHitbox { hit, clear_pending } => {
                if clear_pending {
                    self.pending_hitbox = Option::None;
                }
                let command = match &hit.action {
                    HitboxAction::Copy(value) => self
                        .frame
                        .trust_copy_hitboxes
                        .iter()
                        .find(|copy| copy.rect == hit.rect && copy.value == *value)
                        .map(|copy| Command::CopyTrust(copy.field))
                        .unwrap_or_else(|| Command::Copy(value.clone())),
                    action => action.clone(),
                };
                self.apply_command(command)
            }
            SelectionStart { position, pending } => {
                match position {
                    Some(position) => {
                        self.pending_hitbox = pending.map(|hit| *hit);
                        self.selection.start(position);
                        self.selection_view = Some(self.selection_view_signature());
                        self.set_status(SELECTION_DRAG_HINT, Duration::from_secs(30));
                    }
                    Option::None => self.clear_selection_state(),
                }
                None
            }
            SelectionDrag { position } => {
                if self.selection.dragging && self.frame.layout.main_inner.width > 0 {
                    self.selection.drag_to(position);
                    self.selection_view = Some(self.selection_view_signature());
                    self.pending_hitbox = Option::None;
                }
                None
            }
            SelectionFinish => {
                self.clear_selection_drag_status();
                self.selection.finish();
                let text = selected_text(
                    &self.frame.rendered_rows,
                    &self.frame.rendered_row_joins,
                    &self.selection,
                );
                if !text.is_empty() {
                    self.pending_hitbox = Option::None;
                    return self.apply_command(Copy(text));
                }
                if let Some(hit) = self.pending_hitbox.take() {
                    return self.activate_hitbox(&hit);
                }
                None
            }
            ClearPendingHitbox => {
                self.pending_hitbox = Option::None;
                None
            }
        }
    }

    fn apply_paste_text(&mut self, text: &str) -> Command {
        if let Some(drop) = attachment::normalize_drop_paths(text) {
            if drop.paths.is_empty() && drop.explicit {
                self.set_status(
                    format!(
                        "dropped file is not a supported image — use PNG, JPEG, GIF, or WebP · {}",
                        attachment::LIMITS_HINT
                    ),
                    Duration::from_secs(5),
                );
                return Command::None;
            }
            let _ = self.attach_image_paths(&drop.paths, AttachmentOrigin::DragDrop);
            return Command::None;
        }
        match self.clipboard.push(text) {
            ClipboardPush::Ignored => {}
            ClipboardPush::Pending => return Command::None,
            ClipboardPush::Complete(clipboard) => {
                let mime = clipboard.mime.as_deref();
                if mime.is_some_and(|mime| mime.starts_with("image/")) {
                    let _ = self.attach_image_bytes(&clipboard.data, mime);
                } else {
                    self.composer
                        .insert_text(&String::from_utf8_lossy(&clipboard.data));
                    let _ = self.apply_command(Command::SyncAutocomplete);
                }
                return Command::None;
            }
            ClipboardPush::Error(error) => {
                self.set_status(format!("clipboard: {error}"), Duration::from_secs(5));
                return Command::None;
            }
        }
        self.composer.insert_text(text);
        let _ = self.apply_command(Command::SyncAutocomplete);
        Command::None
    }

    fn apply_submit(&mut self, text: String) -> Command {
        self.composer.record_submit(&text);
        self.input.autocomplete.close();
        if self.active_tab() == 0 && is_compact_command(&text) {
            return Command::Compact;
        }
        if self.active_tab() == 0 && is_refresh_skills_command(&text) {
            return self.apply_command(Command::RefreshSkills);
        }
        if self.active_tab() == 0 && self.attachments.is_empty() {
            if let Some((name, args)) = parse_skill_command(&text) {
                return match self.resolve_skill(name) {
                    Some(skill) if skill.user_invocable => Command::InvokeSkill {
                        skill,
                        args: args.to_string(),
                    },
                    Some(_) => {
                        self.composer.set_text(&text);
                        let message = format!("not a user-invocable skill: /{name}");
                        self.push_block(BlockKind::Error, message.clone());
                        self.set_status(message, Duration::from_secs(5));
                        return Command::None;
                    }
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
            let recorded = self.attachments.as_slice().to_vec();
            let receipt = self.tabs.active_mut().submit_message(&text, recorded);
            self.scroll_to_end();
            Command::Submit {
                prompt: text,
                receipt,
            }
        } else {
            Command::None
        }
    }

    fn apply_retry(&mut self, call_id: &str) -> Command {
        let Some(id) = self.tabs.active_id() else {
            return Command::None;
        };
        let Some(retry) = self
            .tabs
            .tab(id)
            .and_then(|tab| tab.transcript_snapshot().retry_call(call_id).cloned())
        else {
            return Command::None;
        };
        let prompt = retry.prompt();
        let notice = format!("↻ retry requested · {call_id} · {}", retry.summary());
        if let Some(tab) = self.tabs.tab_mut(id) {
            tab.announce_on_welcome(&notice);
        }
        if self.tabs.active().is_main() {
            let _ = self
                .deps
                .session
                .record(&crate::session::TranscriptEvent::notice(notice));
        }

        if self.tabs.tab(id).is_some_and(|tab| tab.is_busy()) {
            self.enqueue_message(prompt, Vec::new());
            self.set_status(
                "retry queued · dispatches when the turn ends",
                Duration::from_secs(3),
            );
            return Command::None;
        }

        let Some(tab) = self.tabs.tab_mut(id) else {
            return Command::None;
        };
        let receipt = tab.submit_message(&prompt, Vec::new());
        self.scroll_to_end();
        Command::Submit { prompt, receipt }
    }

    /// Performs the async/terminal side effects of a residual command and
    /// applies the single submit-recovery path for failed turn starts.
    pub(crate) fn finish_command(
        &mut self,
        command: Command,
        ui_tx: &tokio::sync::mpsc::UnboundedSender<(TabId, crate::agent::AgentEvent)>,
    ) -> Command {
        match command {
            Command::Submit { prompt, receipt } => {
                if let Err(error) = self.start_turn(prompt, ui_tx) {
                    self.restore_after_failed_submit(&receipt);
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
            Command::Compact => {
                if let Err(error) = self.start_compaction(ui_tx) {
                    let message = error.to_string();
                    self.push_block(BlockKind::Error, message.clone());
                    self.set_status(message, Duration::from_secs(5));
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
            let ctx = InputContext {
                tab_ids: &tab_ids,
                hit: None,
                hover_pending: self.hover_tab_index.is_some() || self.hover_tab_rect.is_some(),
                transcript_focus: self.transcript_focus.is_some(),
            };
            if let Some(command) = self.input.handle_key(key, &ctx) {
                return self.apply_command(command);
            }
        }
        if key.code == KeyCode::Esc && (self.selection.dragging || !self.selection.is_empty()) {
            self.clear_selection_state();
            return C::None;
        }

        if key.code == KeyCode::F(3) {
            return self.apply_command(C::MissionControl);
        }

        if key.code == KeyCode::Char('k') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.apply_command(C::OpenPalette);
        }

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

        if key.code == KeyCode::Char('x') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.apply_command(C::RemoveAttachment);
        }

        if key.code == KeyCode::F(2)
            || (key.code == KeyCode::Char('s') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            return self.apply_command(C::Settings);
        }

        if key.code == KeyCode::Esc {
            if self.hover_tab_index.is_some() || self.hover_tab_rect.is_some() {
                return self.apply_command(C::DismissHoverTab);
            }
            if self.transcript_focus.is_some() {
                return self.apply_command(C::ClearTranscriptFocus);
            }
        }

        if key.modifiers.contains(KeyModifiers::ALT) {
            match key.code {
                KeyCode::Left => {
                    return self.apply_command(C::MoveTranscriptFocus(-1));
                }
                KeyCode::Right => {
                    return self.apply_command(C::MoveTranscriptFocus(1));
                }
                _ => {}
            }
        }

        if key.code == KeyCode::Enter && self.transcript_focus.is_some() {
            if let Some(hit) = self.focused_transcript_hitbox() {
                return self.activate_hitbox(&hit);
            }
            let _ = self.apply_command(C::ClearTranscriptFocus);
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
                return self.apply_command(C::CycleTrustCopyFocus);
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
                return self.apply_command(C::InterruptTurn);
            }
            _ => {}
        }

        if self.active_tab() == 0
            && key.code == KeyCode::Char('/')
            && key.modifiers.is_empty()
            && self.composer.is_empty()
        {
            return self.apply_command(C::OpenSkillPicker);
        }

        if key.code == KeyCode::Enter
            && !key.modifiers.contains(KeyModifiers::SHIFT)
            && self.active().is_busy()
        {
            if self.active_tab() == 0 && is_compact_command(&self.composer.text()) {
                let text = self.composer.take_text();
                return self.apply_submit(text);
            }
            return self.apply_command(C::QueueComposer);
        }

        self.apply_command(C::ComposerKey(key))
    }

    pub fn handle_paste(&mut self, text: &str) {
        let command = self.input.handle_paste(text);
        let _ = self.apply_command(command);
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Command {
        if let Some(delta) = super::wheel_delta(mouse.kind) {
            return self.apply_command(Command::ScrollRows(delta * super::WHEEL_SCROLL_ROWS));
        }
        let modal_hit = if self.input.modal_owner(InputKind::Mouse).is_some() {
            self.frame.interaction.hit(mouse.column, mouse.row).cloned()
        } else {
            None
        };
        let ctx = InputContext::pointer(modal_hit.as_ref());
        if let Some(command) = self.input.handle_mouse(mouse, &ctx) {
            return self.apply_command(command);
        }

        let layout = self.frame.layout;
        let point = (mouse.column, mouse.row).into();
        match mouse.kind {
            MouseEventKind::Moved => self.apply_command(Command::MouseHover {
                column: mouse.column,
                row: mouse.row,
            }),
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(hit) = self.frame.interaction.hit(mouse.column, mouse.row).cloned() {
                    if hit.priority <= PRIORITY_TRANSCRIPT {
                        if layout.main_inner.contains(point) {
                            let position = self.position_at(mouse.column, mouse.row);
                            self.apply_command(Command::SelectionStart {
                                position: Some(position),
                                pending: Some(Box::new(hit)),
                            })
                        } else {
                            self.apply_command(Command::SelectionStart {
                                position: None,
                                pending: None,
                            })
                        }
                    } else {
                        self.apply_command(Command::ActivateHitbox {
                            hit: Box::new(hit),
                            clear_pending: true,
                        })
                    }
                } else if layout.main_inner.contains(point) {
                    let position = self.position_at(mouse.column, mouse.row);
                    self.apply_command(Command::SelectionStart {
                        position: Some(position),
                        pending: None,
                    })
                } else {
                    self.apply_command(Command::SelectionStart {
                        position: None,
                        pending: None,
                    })
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let position = self.position_at_clamped(mouse.column, mouse.row);
                self.apply_command(Command::SelectionDrag { position })
            }
            MouseEventKind::Up(MouseButton::Left) if self.selection.dragging => {
                self.apply_command(Command::SelectionFinish)
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.apply_command(Command::ClearPendingHitbox)
            }
            _ => Command::None,
        }
    }

    pub(crate) fn activate_hitbox(&mut self, hit: &Hitbox) -> Command {
        self.apply_command(Command::ActivateHitbox {
            hit: Box::new(hit.clone()),
            clear_pending: false,
        })
    }
}
