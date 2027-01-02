//! Settings overlay for non-secret configuration.
//!
//! The pane edits the same typed [`Config`] the rest of Brokk uses. It never
//! reads or stores an API key: [`Config::provider`] only carries the *name* of
//! the environment variable that holds the secret, and the pane shows that name
//! read-only with an explicit note.
//!
//! `Enter` edits a text value (or toggles a switch), `Esc` closes without
//! saving, and `Ctrl+S` validates and hands the new config back to the TUI,
//! committing the in-progress edit first. `Ctrl+S` is the only save path, so
//! the pane has no action rows; the footer is the only place the key is
//! advertised. The pane itself touches no files: the caller writes
//! `config.toml`, swaps the shared config, rebuilds the sandbox/system prompt,
//! and therefore makes provider/model changes visible to the next turn.

use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use ratatui::Frame;

use crate::config::{validate_env_name, Config, ReasoningEffort, WireFormat};
use crate::tui::theme;

/// What the pane asks the TUI to do after a key or mouse event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsAction {
    None,
    Close,
    Save(Box<Config>),
}

/// A selectable row in the pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    ProviderName,
    BaseUrl,
    Model,
    /// `chat` / `responses` toggle.
    WireFormat,
    /// Reasoning effort level.
    ReasoningEffort,
    /// Context window in tokens.
    ContextWindow,
    /// Smart-zone maintenance trigger percentage of the context window.
    SmartZonePercent,
    /// Environment variable name that holds the key (read-only).
    ApiKeyEnv,
    SessionTurnCap,
    /// Maximum parallel subagent jobs.
    SubagentMaxJobs,
    /// One extra writable sandbox path, by index.
    Extra(usize),
    AddExtra,
    /// One allowlisted sandbox environment variable name, by index.
    Env(usize),
    AddEnv,
    /// Forward the host SSH agent into the sandbox.
    ForwardSshAgent,
    /// Forward the host session bus keyring through the scoped proxy.
    ForwardKeyring,
    /// Keep the host network namespace inside the sandbox.
    SandboxNetwork,
    SkillsEnabled,
    /// `AGENTS.md` project-instruction toggle.
    InstructionsEnabled,
    Notifications,
    /// Auto-close finished subagent tabs (`off` / `successful` / `all`).
    AutoClose,
    /// Auto-approve sandbox `open_in_browser` requests.
    AutoApproveOpenInBrowser,
    /// Auto-approve sandbox `mcp_list` / `mcp_describe` requests.
    AutoApproveMcpMetadata,
    /// Auto-approve sandbox `mcp_call` requests.
    AutoApproveMcpCall,
    /// Auto-approve sandbox `subagent_spawn` requests.
    AutoApproveSubagentSpawn,
    /// Master switch for all MCP servers.
    McpEnabled,
    /// Allow untrusted workspace root `.mcp.json` MCP servers.
    McpWorkspaceServers,
    Vision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextTarget {
    ProviderName,
    BaseUrl,
    Model,
    ContextWindow,
    SmartZonePercent,
    SessionTurnCap,
    SubagentMaxJobs,
    ExtraPath,
    EnvName,
}

/// Cap for one paste. Values render on a single row, so an oversized
/// clipboard payload must not flood the edit buffer.
const PASTE_LIMIT: usize = 4096;

#[derive(Debug, Clone)]
struct Edit {
    target: TextTarget,
    buffer: String,
    cursor: usize,
}

/// The live settings overlay state.
#[derive(Debug, Clone)]
pub struct SettingsPane {
    config: Config,
    /// Whether workspace `.mcp.json` was already enabled when the pane opened.
    initial_workspace_mcp_servers: bool,
    /// True while the explicit workspace `.mcp.json` execution warning awaits
    /// confirmation before save.
    pending_workspace_mcp_confirmation: bool,
    /// Index into [`SettingsPane::targets`].
    selected: usize,
    edit: Option<Edit>,
    error: Option<String>,
    scroll: usize,
    hitboxes: Vec<(Rect, usize)>,
}

impl SettingsPane {
    pub fn new(config: &Config) -> Self {
        Self {
            config: config.clone(),
            initial_workspace_mcp_servers: config.mcp.workspace_servers,
            pending_workspace_mcp_confirmation: false,
            selected: 0,
            edit: None,
            error: None,
            scroll: 0,
            hitboxes: Vec::new(),
        }
    }

    /// The working copy being edited (not yet saved).
    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Records an error from the save/apply step and keeps the pane open.
    pub fn set_error(&mut self, message: impl Into<String>) {
        self.error = Some(message.into());
    }

    pub fn is_editing(&self) -> bool {
        self.edit.is_some()
    }

    pub fn selected_target(&self) -> Target {
        let targets = self.targets();
        targets
            .get(self.selected.min(targets.len().saturating_sub(1)))
            .cloned()
            .unwrap_or(Target::ProviderName)
    }

    fn targets(&self) -> Vec<Target> {
        let mut targets = vec![
            Target::ProviderName,
            Target::BaseUrl,
            Target::Model,
            Target::WireFormat,
            Target::ReasoningEffort,
            Target::ContextWindow,
            Target::SmartZonePercent,
            Target::ApiKeyEnv,
            Target::SessionTurnCap,
            Target::SubagentMaxJobs,
        ];
        targets.extend((0..self.config.sandbox.extra_writable_paths.len()).map(Target::Extra));
        targets.push(Target::AddExtra);
        targets.extend((0..self.config.sandbox.env_allowlist.len()).map(Target::Env));
        targets.extend([
            Target::AddEnv,
            Target::ForwardSshAgent,
            Target::ForwardKeyring,
            Target::SandboxNetwork,
            Target::SkillsEnabled,
            Target::InstructionsEnabled,
            Target::Notifications,
            Target::AutoClose,
            Target::AutoApproveOpenInBrowser,
            Target::AutoApproveMcpMetadata,
            Target::AutoApproveMcpCall,
            Target::AutoApproveSubagentSpawn,
            Target::McpEnabled,
            Target::McpWorkspaceServers,
            Target::Vision,
        ]);
        targets
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SettingsAction {
        if key.kind == crossterm::event::KeyEventKind::Release {
            return SettingsAction::None;
        }
        if self.pending_workspace_mcp_confirmation {
            return match key.code {
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.cancel_workspace_mcp_confirmation();
                    SettingsAction::None
                }
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.confirm_workspace_mcp_save()
                }
                _ => SettingsAction::None,
            };
        }
        if self.edit.is_some() {
            return self.handle_edit_key(key);
        }

        if key.code == KeyCode::Char('s') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.save();
        }

        match key.code {
            KeyCode::Esc => SettingsAction::Close,
            KeyCode::Up => {
                self.move_selection(-1);
                SettingsAction::None
            }
            KeyCode::Down => {
                self.move_selection(1);
                SettingsAction::None
            }
            KeyCode::Home => {
                self.selected = 0;
                SettingsAction::None
            }
            KeyCode::End => {
                self.selected = self.targets().len().saturating_sub(1);
                SettingsAction::None
            }
            KeyCode::Left | KeyCode::Right => {
                self.toggle_if_toggle();
                SettingsAction::None
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.activate(),
            KeyCode::Delete | KeyCode::Backspace => {
                match self.selected_target() {
                    Target::Extra(index) => self.remove_extra(index),
                    Target::Env(index) => self.remove_env(index),
                    _ => {}
                }
                SettingsAction::None
            }
            _ => SettingsAction::None,
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> SettingsAction {
        if !matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            return SettingsAction::None;
        }
        let Some((_, index)) = self
            .hitboxes
            .iter()
            .find(|(rect, _)| rect.contains((mouse.column, mouse.row).into()))
            .copied()
        else {
            return SettingsAction::None;
        };
        self.selected = index;
        self.activate()
    }

    /// Inserts clipboard text at the cursor while a field is being edited.
    /// Control characters (bracketed-paste escapes, newlines, tabs) flatten
    /// to spaces because values render on one line, and payloads longer than
    /// [`PASTE_LIMIT`] characters are truncated.
    pub fn handle_paste(&mut self, text: &str) -> SettingsAction {
        let Some(edit) = self.edit.as_mut() else {
            return SettingsAction::None;
        };
        let pasted: String = text
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .take(PASTE_LIMIT)
            .collect();
        if pasted.is_empty() {
            return SettingsAction::None;
        }
        let byte = byte_index(&edit.buffer, edit.cursor);
        edit.buffer.insert_str(byte, &pasted);
        edit.cursor += pasted.chars().count();
        self.error = None;
        SettingsAction::None
    }

    fn move_selection(&mut self, delta: isize) {
        let count = self.targets().len();
        if count == 0 {
            return;
        }
        let next = (self.selected as isize + delta).rem_euclid(count as isize);
        self.selected = next as usize;
        self.error = None;
    }

    fn toggle_if_toggle(&mut self) {
        match self.selected_target() {
            Target::WireFormat => {
                self.config.provider.wire_format = match self.config.provider.wire_format {
                    WireFormat::Chat => WireFormat::Responses,
                    WireFormat::Responses => WireFormat::Chat,
                };
                self.error = None;
            }
            Target::ReasoningEffort => {
                self.config.provider.reasoning_effort =
                    self.config.provider.reasoning_effort.next();
                self.error = None;
            }
            Target::ForwardSshAgent => {
                self.config.sandbox.forward_ssh_agent = !self.config.sandbox.forward_ssh_agent;
                self.error = None;
            }
            Target::ForwardKeyring => {
                self.config.sandbox.forward_keyring = !self.config.sandbox.forward_keyring;
                self.error = None;
            }
            Target::SandboxNetwork => {
                self.config.sandbox.network = !self.config.sandbox.network;
                self.error = None;
            }
            Target::SkillsEnabled => {
                self.config.skills.enabled = !self.config.skills.enabled;
                self.error = None;
            }
            Target::InstructionsEnabled => {
                self.config.instructions.enabled = !self.config.instructions.enabled;
                self.error = None;
            }
            Target::Notifications => {
                self.config.terminal.notifications = !self.config.terminal.notifications;
                self.error = None;
            }
            Target::AutoClose => {
                self.config.subagent_auto_close = self.config.subagent_auto_close.next();
                self.error = None;
            }
            Target::AutoApproveOpenInBrowser => {
                self.config.approval.auto_approve_open_in_browser =
                    !self.config.approval.auto_approve_open_in_browser;
                self.error = None;
            }
            Target::AutoApproveMcpMetadata => {
                self.config.approval.auto_approve_mcp_metadata =
                    !self.config.approval.auto_approve_mcp_metadata;
                self.error = None;
            }
            Target::AutoApproveMcpCall => {
                self.config.approval.auto_approve_mcp_call =
                    !self.config.approval.auto_approve_mcp_call;
                self.error = None;
            }
            Target::AutoApproveSubagentSpawn => {
                self.config.approval.auto_approve_subagent_spawn =
                    !self.config.approval.auto_approve_subagent_spawn;
                self.error = None;
            }
            Target::McpEnabled => {
                self.config.mcp.enabled = !self.config.mcp.enabled;
                self.error = None;
            }
            Target::McpWorkspaceServers => {
                self.config.mcp.workspace_servers = !self.config.mcp.workspace_servers;
                self.error = None;
            }
            Target::Vision => {
                self.config.provider.vision = !self.config.provider.vision;
                self.error = None;
            }
            _ => {}
        }
    }

    fn activate(&mut self) -> SettingsAction {
        match self.selected_target() {
            Target::ProviderName => self.begin_edit(TextTarget::ProviderName),
            Target::BaseUrl => self.begin_edit(TextTarget::BaseUrl),
            Target::Model => self.begin_edit(TextTarget::Model),
            Target::ContextWindow => self.begin_edit(TextTarget::ContextWindow),
            Target::SmartZonePercent => self.begin_edit(TextTarget::SmartZonePercent),
            Target::SessionTurnCap => self.begin_edit(TextTarget::SessionTurnCap),
            Target::SubagentMaxJobs => self.begin_edit(TextTarget::SubagentMaxJobs),
            Target::AddExtra => self.begin_edit(TextTarget::ExtraPath),
            Target::AddEnv => self.begin_edit(TextTarget::EnvName),
            Target::WireFormat
            | Target::ReasoningEffort
            | Target::ForwardSshAgent
            | Target::ForwardKeyring
            | Target::SandboxNetwork
            | Target::SkillsEnabled
            | Target::InstructionsEnabled
            | Target::Notifications
            | Target::AutoClose
            | Target::AutoApproveOpenInBrowser
            | Target::AutoApproveMcpMetadata
            | Target::AutoApproveMcpCall
            | Target::AutoApproveSubagentSpawn
            | Target::McpEnabled
            | Target::McpWorkspaceServers
            | Target::Vision => {
                self.toggle_if_toggle();
            }
            // The API key env var name is deliberately read-only, and existing
            // extra paths/env names are removed with Delete/Backspace.
            Target::ApiKeyEnv | Target::Extra(_) | Target::Env(_) => {}
        }
        SettingsAction::None
    }

    fn begin_edit(&mut self, target: TextTarget) {
        let buffer = match target {
            TextTarget::ProviderName => self.config.provider.name.clone(),
            TextTarget::BaseUrl => self.config.provider.base_url.clone(),
            TextTarget::Model => self.config.provider.model.clone(),
            TextTarget::ContextWindow => self.config.provider.context_window.to_string(),
            TextTarget::SmartZonePercent => self
                .config
                .context_maintenance
                .smart_zone_percent
                .to_string(),
            TextTarget::SessionTurnCap => self.config.session_turn_cap.to_string(),
            TextTarget::SubagentMaxJobs => self.config.subagent_max_concurrent_jobs.to_string(),
            TextTarget::ExtraPath => String::new(),
            TextTarget::EnvName => String::new(),
        };
        let cursor = buffer.chars().count();
        self.edit = Some(Edit {
            target,
            buffer,
            cursor,
        });
        self.error = None;
    }

    fn handle_edit_key(&mut self, key: KeyEvent) -> SettingsAction {
        if key.code == KeyCode::Char('s') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.commit_edit();
            if self.edit.is_some() {
                return SettingsAction::None;
            }
            return self.save();
        }
        match key.code {
            KeyCode::Esc => {
                self.edit = None;
                self.error = None;
            }
            KeyCode::Enter => self.commit_edit(),
            KeyCode::Left => {
                if let Some(edit) = &mut self.edit {
                    edit.cursor = edit.cursor.saturating_sub(1);
                }
            }
            KeyCode::Right => {
                if let Some(edit) = &mut self.edit {
                    let length = edit.buffer.chars().count();
                    edit.cursor = (edit.cursor + 1).min(length);
                }
            }
            KeyCode::Home => {
                if let Some(edit) = &mut self.edit {
                    edit.cursor = 0;
                }
            }
            KeyCode::End => {
                if let Some(edit) = &mut self.edit {
                    edit.cursor = edit.buffer.chars().count();
                }
            }
            KeyCode::Backspace => {
                if let Some(edit) = &mut self.edit {
                    if edit.cursor > 0 {
                        let byte = byte_index(&edit.buffer, edit.cursor - 1);
                        let next = byte_index(&edit.buffer, edit.cursor);
                        edit.buffer.replace_range(byte..next, "");
                        edit.cursor -= 1;
                    }
                }
            }
            KeyCode::Delete => {
                if let Some(edit) = &mut self.edit {
                    let length = edit.buffer.chars().count();
                    if edit.cursor < length {
                        let byte = byte_index(&edit.buffer, edit.cursor);
                        let next = byte_index(&edit.buffer, edit.cursor + 1);
                        edit.buffer.replace_range(byte..next, "");
                    }
                }
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if let Some(edit) = &mut self.edit {
                    let byte = byte_index(&edit.buffer, edit.cursor);
                    edit.buffer.insert(byte, ch);
                    edit.cursor += 1;
                }
            }
            _ => {}
        }
        SettingsAction::None
    }

    fn commit_edit(&mut self) {
        let Some(edit) = self.edit.take() else {
            return;
        };
        match self.apply_edit(&edit) {
            Ok(()) => self.error = None,
            Err(message) => {
                self.error = Some(message);
                // Keep the field open so the user can correct it.
                self.edit = Some(edit);
            }
        }
    }

    fn apply_edit(&mut self, edit: &Edit) -> Result<(), String> {
        let value = edit.buffer.trim().to_string();
        match edit.target {
            TextTarget::ProviderName => {
                if value.is_empty() {
                    return Err("provider name cannot be empty".to_string());
                }
                self.config.provider.name = value;
            }
            TextTarget::BaseUrl => {
                if value.is_empty() {
                    return Err("base URL cannot be empty".to_string());
                }
                if !(value.starts_with("http://") || value.starts_with("https://")) {
                    return Err("base URL must start with http:// or https://".to_string());
                }
                self.config.provider.base_url = value;
            }
            TextTarget::Model => {
                if value.is_empty() {
                    return Err("model cannot be empty".to_string());
                }
                self.config.provider.model = value;
            }
            TextTarget::ContextWindow => {
                let parsed = value
                    .parse::<usize>()
                    .map_err(|_| "context window must be a positive integer".to_string())?;
                if parsed == 0 {
                    return Err("context window must be greater than zero".to_string());
                }
                self.config.provider.context_window = parsed;
            }
            TextTarget::SmartZonePercent => {
                let parsed = value
                    .parse::<u8>()
                    .map_err(|_| "smart zone percent must be a whole number".to_string())?;
                crate::config::validate_smart_zone_percent(parsed)?;
                self.config.context_maintenance.smart_zone_percent = parsed;
            }
            TextTarget::SessionTurnCap => {
                let parsed = value
                    .parse::<u32>()
                    .map_err(|_| "session turn cap must be a positive integer".to_string())?;
                if parsed == 0 {
                    return Err("session turn cap must be greater than zero".to_string());
                }
                self.config.session_turn_cap = parsed;
            }
            TextTarget::SubagentMaxJobs => {
                let parsed = value.parse::<usize>().map_err(|_| {
                    "max concurrent subagents must be a positive integer".to_string()
                })?;
                if parsed == 0 {
                    return Err("max concurrent subagents must be greater than zero".to_string());
                }
                self.config.subagent_max_concurrent_jobs = parsed;
            }
            TextTarget::ExtraPath => {
                let path = PathBuf::from(&value);
                if value.is_empty() {
                    return Err("extra path cannot be empty".to_string());
                }
                if !path.is_absolute() {
                    return Err(format!("extra path must be absolute: {value}"));
                }
                if self.config.sandbox.extra_writable_paths.contains(&path) {
                    return Err(format!("extra path is already listed: {value}"));
                }
                self.config.sandbox.extra_writable_paths.push(path);
            }
            TextTarget::EnvName => {
                let name = edit.buffer.as_str();
                if name.is_empty() {
                    return Err("env var name cannot be empty".to_string());
                }
                if validate_env_name(name).is_err() {
                    return Err(format!(
                        "invalid env var name {name:?}: names cannot contain whitespace, '=' or NUL"
                    ));
                }
                if self
                    .config
                    .sandbox
                    .env_allowlist
                    .iter()
                    .any(|existing| existing == name)
                {
                    return Err(format!(
                        "env var name is a duplicate (already listed): {name}"
                    ));
                }
                self.config.sandbox.env_allowlist.push(name.to_string());
            }
        }
        Ok(())
    }

    fn remove_extra(&mut self, index: usize) {
        if index >= self.config.sandbox.extra_writable_paths.len() {
            return;
        }
        self.config.sandbox.extra_writable_paths.remove(index);
        let targets = self.targets();
        self.selected = targets
            .iter()
            .position(|target| *target == Target::AddExtra)
            .unwrap_or(0);
        self.error = None;
    }

    fn remove_env(&mut self, index: usize) {
        if index >= self.config.sandbox.env_allowlist.len() {
            return;
        }
        self.config.sandbox.env_allowlist.remove(index);
        let targets = self.targets();
        self.selected = targets
            .iter()
            .position(|target| *target == Target::AddEnv)
            .unwrap_or(0);
        self.error = None;
    }

    fn save(&mut self) -> SettingsAction {
        let Some(config) = self.validated_or_record_error() else {
            return SettingsAction::None;
        };
        if config.mcp.workspace_servers && !self.initial_workspace_mcp_servers {
            self.pending_workspace_mcp_confirmation = true;
            self.error = None;
            return SettingsAction::None;
        }
        SettingsAction::Save(Box::new(config))
    }

    fn cancel_workspace_mcp_confirmation(&mut self) {
        self.pending_workspace_mcp_confirmation = false;
        self.config.mcp.workspace_servers = self.initial_workspace_mcp_servers;
    }

    fn confirm_workspace_mcp_save(&mut self) -> SettingsAction {
        self.pending_workspace_mcp_confirmation = false;
        match self.validated_or_record_error() {
            Some(config) => SettingsAction::Save(Box::new(config)),
            None => SettingsAction::None,
        }
    }

    fn validated_or_record_error(&mut self) -> Option<Config> {
        match self.validated() {
            Ok(config) => Some(config),
            Err(message) => {
                self.error = Some(message);
                None
            }
        }
    }

    fn validated(&self) -> Result<Config, String> {
        let provider = &self.config.provider;
        if provider.name.trim().is_empty() {
            return Err("provider name cannot be empty".to_string());
        }
        if provider.base_url.trim().is_empty() {
            return Err("base URL cannot be empty".to_string());
        }
        if !(provider.base_url.starts_with("http://") || provider.base_url.starts_with("https://"))
        {
            return Err("base URL must start with http:// or https://".to_string());
        }
        if provider.model.trim().is_empty() {
            return Err("model cannot be empty".to_string());
        }
        if provider.context_window == 0 {
            return Err("context window must be greater than zero".to_string());
        }
        if self.config.session_turn_cap == 0 {
            return Err("session turn cap must be greater than zero".to_string());
        }
        self.config.context_maintenance.validate()?;
        let mut seen = Vec::new();
        for path in &self.config.sandbox.extra_writable_paths {
            if !path.is_absolute() {
                return Err(format!("extra path must be absolute: {}", path.display()));
            }
            if seen.contains(path) {
                return Err(format!("extra path is listed twice: {}", path.display()));
            }
            seen.push(path.clone());
        }
        let mut seen_envs: Vec<&String> = Vec::new();
        for name in &self.config.sandbox.env_allowlist {
            if validate_env_name(name).is_err() {
                return Err(format!(
                    "invalid env var name {name:?}: names cannot contain whitespace, '=' or NUL"
                ));
            }
            if seen_envs.contains(&name) {
                return Err(format!(
                    "env var name is a duplicate (already listed): {name}"
                ));
            }
            seen_envs.push(name);
        }
        Ok(self.config.clone())
    }

    /// The centered popup rectangle for `area`, or `None` when the terminal is
    /// too small to render the pane.
    pub fn popup_area(&self, area: Rect) -> Option<Rect> {
        if area.width < 20 || area.height < 6 {
            return None;
        }
        let desired_height = (self.rows().len() as u16).saturating_add(4);
        let width = area.width.saturating_sub(4).clamp(16, 88);
        let height = desired_height
            .min(area.height.saturating_sub(2))
            .max(6)
            .min(area.height);
        Some(Rect::new(
            area.x + area.width.saturating_sub(width) / 2,
            area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        ))
    }

    /// Renders the centered overlay.
    ///
    /// `selection` is the shared overlay row style from [`theme::selection`];
    /// under pixel chrome it carries the emphasis in the foreground so the
    /// selected row paints no fill of its own.
    pub fn render(&mut self, frame: &mut Frame<'_>, area: Rect, selection: Style) {
        self.hitboxes.clear();
        let Some(popup) = self.popup_area(area) else {
            return;
        };
        let rows = self.rows();

        frame.render_widget(Clear, popup);
        let title = Line::from(vec![
            Span::styled(" ⚙ settings ", theme::accent_bold()),
            Span::styled("non-secret configuration ", theme::muted()),
        ]);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::accent())
            .style(Style::default().bg(theme::PANEL))
            .title(title);
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        let footer_height = 2.min(inner.height);
        let body = Rect::new(
            inner.x,
            inner.y,
            inner.width,
            inner.height.saturating_sub(footer_height),
        );
        let footer = Rect::new(inner.x, inner.y + body.height, inner.width, footer_height);

        let body_height = body.height as usize;
        if body_height > 0 {
            if let Some(selected_row) = rows
                .iter()
                .position(|row| row.target == Some(self.selected))
            {
                if selected_row < self.scroll {
                    self.scroll = selected_row;
                } else if selected_row >= self.scroll + body_height {
                    self.scroll = selected_row + 1 - body_height;
                }
            }
            self.scroll = self.scroll.min(rows.len().saturating_sub(body_height));
            for (row_index, row) in rows.iter().enumerate().skip(self.scroll).take(body_height) {
                let y = body.y + (row_index - self.scroll) as u16;
                let rect = Rect::new(body.x, y, body.width, 1);
                self.render_row(frame, rect, row, selection);
                if let Some(target) = row.target {
                    self.hitboxes.push((rect, target));
                }
            }
        }

        self.render_footer(frame, footer);
    }

    fn render_row(&self, frame: &mut Frame<'_>, rect: Rect, row: &Row, selection: Style) {
        let line = match &row.kind {
            RowKind::Header(text) => Line::from(vec![
                Span::styled("── ", theme::border()),
                Span::styled(text.clone(), theme::accent_bold()),
                Span::styled(" ──", theme::border()),
            ]),
            RowKind::Note(text) => Line::from(Span::styled(format!("  {text}"), theme::muted())),
            RowKind::Warning(text) => Line::from(Span::styled(
                format!("  ⚠ {text}"),
                theme::warn().add_modifier(Modifier::BOLD),
            )),
            RowKind::Field {
                label,
                value,
                readonly,
            } => {
                let selected = row.target == Some(self.selected);
                let label_width = (rect.width as usize / 2).clamp(10, 26);
                let marker = if selected { "▸ " } else { "  " };
                let marker_style = if selected { selection } else { theme::accent() };
                let label_style = if selected {
                    selection
                } else if *readonly {
                    theme::muted().add_modifier(Modifier::DIM)
                } else {
                    theme::muted()
                };
                let value_style = if selected {
                    selection
                } else if *readonly {
                    theme::muted()
                } else {
                    theme::text()
                };
                Line::from(vec![
                    Span::styled(marker, marker_style),
                    Span::styled(
                        format!(
                            "{:<width$}",
                            label,
                            width = label_width.saturating_sub(marker.chars().count())
                        ),
                        label_style,
                    ),
                    Span::styled(value.clone(), value_style),
                ])
            }
        };
        let style = if row.target == Some(self.selected) {
            selection
        } else {
            theme::panel()
        };
        frame.render_widget(Paragraph::new(line).style(style), rect);
    }

    fn render_footer(&self, frame: &mut Frame<'_>, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let first = if let Some(error) = &self.error {
            Line::from(vec![
                Span::styled("✖ ", theme::error().add_modifier(Modifier::BOLD)),
                Span::styled(error.clone(), theme::error()),
            ])
        } else if self.pending_workspace_mcp_confirmation {
            Line::from(vec![
                Span::styled("Enter", theme::accent()),
                Span::styled(" confirm save   ", theme::muted()),
                Span::styled("Esc", theme::accent()),
                Span::styled(" cancel", theme::muted()),
            ])
        } else if self.edit.is_some() {
            Line::from(vec![
                Span::styled("Enter", theme::accent()),
                Span::styled(" apply   ", theme::muted()),
                Span::styled("Esc", theme::accent()),
                Span::styled(" cancel edit", theme::muted()),
            ])
        } else {
            Line::from(vec![
                Span::styled("↑/↓", theme::accent()),
                Span::styled(" move   ", theme::muted()),
                Span::styled("Enter", theme::accent()),
                Span::styled(" edit/toggle   ", theme::muted()),
                Span::styled("Del", theme::accent()),
                Span::styled(" remove row   ", theme::muted()),
                Span::styled("Ctrl+S", theme::accent()),
                Span::styled(" save   ", theme::muted()),
                Span::styled("Esc", theme::accent()),
                Span::styled(" cancel", theme::muted()),
            ])
        };
        frame.render_widget(
            Paragraph::new(first).style(Style::default().bg(theme::PANEL)),
            Rect::new(area.x, area.y, area.width, 1),
        );
        if area.height > 1 {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    "  🔒 keys stay in env vars — never stored in config.toml",
                    theme::muted(),
                ))
                .style(Style::default().bg(theme::PANEL)),
                Rect::new(area.x, area.y + 1, area.width, 1),
            );
        }
    }

    fn rows(&self) -> Vec<Row> {
        if self.pending_workspace_mcp_confirmation {
            return vec![
                Row {
                    kind: RowKind::Header("MCP WORKSPACE WARNING".to_string()),
                    target: None,
                },
                Row {
                    kind: RowKind::Warning(
                        "workspace .mcp.json lets this repository run host commands".to_string(),
                    ),
                    target: None,
                },
                Row {
                    kind: RowKind::Warning(
                        "outside the sandbox; only enable it for repositories you trust"
                            .to_string(),
                    ),
                    target: None,
                },
                Row {
                    kind: RowKind::Note(
                        "workspace servers run as your user and stay untrusted".to_string(),
                    ),
                    target: None,
                },
            ];
        }
        let targets = self.targets();
        let index = |target: Target| targets.iter().position(|item| *item == target);
        let field = |target: Target, label: &str, value: String, readonly: bool| Row {
            kind: RowKind::Field {
                label: label.to_string(),
                value,
                readonly,
            },
            target: index(target),
        };
        let header = |text: &str| Row {
            kind: RowKind::Header(text.to_string()),
            target: None,
        };
        let note = |text: String| Row {
            kind: RowKind::Note(text),
            target: None,
        };

        let provider = &self.config.provider;
        let mut rows = vec![
            header("Provider"),
            field(Target::ProviderName, "name", provider.name.clone(), false),
            field(
                Target::BaseUrl,
                "base_url",
                provider.base_url.clone(),
                false,
            ),
            field(Target::Model, "model", provider.model.clone(), false),
            field(
                Target::WireFormat,
                "wire_format",
                match provider.wire_format {
                    WireFormat::Chat => "chat".to_string(),
                    WireFormat::Responses => "responses".to_string(),
                },
                false,
            ),
            field(
                Target::ReasoningEffort,
                "reasoning_effort",
                match provider.reasoning_effort {
                    ReasoningEffort::Auto => "auto · provider default (field omitted)".to_string(),
                    ReasoningEffort::None => "none · explicitly disable reasoning".to_string(),
                    effort => effort.as_str().to_string(),
                },
                false,
            ),
            field(
                Target::ContextWindow,
                "context_window",
                provider.context_window.to_string(),
                false,
            ),
            field(
                Target::SmartZonePercent,
                "smart_zone_percent",
                format!(
                    "{}% of context window",
                    self.config.context_maintenance.smart_zone_percent
                ),
                false,
            ),
            field(
                Target::ApiKeyEnv,
                "api_key_env",
                if provider.api_key_env.is_empty() {
                    "(empty — GitHub Copilot via gh auth token)".to_string()
                } else {
                    provider.api_key_env.clone()
                },
                true,
            ),
            note(if provider.api_key_env.is_empty() {
                "secret source: gh auth token (never stored in config)".to_string()
            } else {
                format!(
                    "secret source: ${} (never stored in config)",
                    provider.api_key_env
                )
            }),
            header("Session"),
            field(
                Target::SessionTurnCap,
                "session_turn_cap",
                self.config.session_turn_cap.to_string(),
                false,
            ),
            field(
                Target::SubagentMaxJobs,
                "max subagents",
                self.config.subagent_max_concurrent_jobs.to_string(),
                false,
            ),
            header("Sandbox"),
        ];

        if self.config.sandbox.extra_writable_paths.is_empty() {
            rows.push(note("none configured".to_string()));
        } else {
            for (extra_index, path) in self.config.sandbox.extra_writable_paths.iter().enumerate() {
                rows.push(field(
                    Target::Extra(extra_index),
                    &format!("extra {}", extra_index + 1),
                    path.display().to_string(),
                    false,
                ));
            }
        }
        rows.push(field(
            Target::AddExtra,
            "add path",
            "Enter an absolute path · Del removes".to_string(),
            false,
        ));
        if self.config.sandbox.env_allowlist.is_empty() {
            rows.push(note("no env names configured".to_string()));
        } else {
            for (env_index, name) in self.config.sandbox.env_allowlist.iter().enumerate() {
                rows.push(field(
                    Target::Env(env_index),
                    &format!("env {}", env_index + 1),
                    name.clone(),
                    false,
                ));
            }
        }
        rows.push(field(
            Target::AddEnv,
            "add env",
            "Enter an env var name (never its value) · Del removes".to_string(),
            false,
        ));
        rows.push(field(
            Target::ForwardSshAgent,
            "SSH agent",
            if self.config.sandbox.forward_ssh_agent {
                "forwarded · sandbox keys (git push, signing)".to_string()
            } else {
                "off · sandbox cannot reach agent keys".to_string()
            },
            false,
        ));
        rows.push(field(
            Target::ForwardKeyring,
            "keyring",
            if self.config.sandbox.forward_keyring {
                "forwarded · Secret Service secrets readable".to_string()
            } else {
                "off · sandbox cannot reach keyring".to_string()
            },
            false,
        ));
        rows.push(field(
            Target::SandboxNetwork,
            "network",
            if self.config.sandbox.network {
                "on · sandbox shares the host network".to_string()
            } else {
                "off · sandbox has no route (kills fetch, clone, push)".to_string()
            },
            false,
        ));
        rows.push(header("Features"));
        rows.push(field(
            Target::SkillsEnabled,
            "skills",
            if self.config.skills.enabled {
                "enabled".to_string()
            } else {
                "disabled".to_string()
            },
            false,
        ));
        rows.push(field(
            Target::InstructionsEnabled,
            "AGENTS.md",
            if self.config.instructions.enabled {
                "enabled · read at startup".to_string()
            } else {
                "disabled".to_string()
            },
            false,
        ));
        rows.push(field(
            Target::Notifications,
            "notifications",
            if self.config.terminal.notifications {
                "enabled".to_string()
            } else {
                "disabled".to_string()
            },
            false,
        ));
        rows.push(field(
            Target::AutoClose,
            "auto-close tabs",
            format!(
                "{} · {}",
                self.config.subagent_auto_close.label(),
                self.config.subagent_auto_close.description()
            ),
            false,
        ));
        rows.push(header("Approval"));
        rows.push(field(
            Target::AutoApproveOpenInBrowser,
            "auto-approve browser",
            if self.config.approval.auto_approve_open_in_browser {
                "on · open_in_browser skips confirmation".to_string()
            } else {
                "off · sandbox open_in_browser asks".to_string()
            },
            false,
        ));
        rows.push(field(
            Target::AutoApproveMcpMetadata,
            "auto-approve MCP info",
            if self.config.approval.auto_approve_mcp_metadata {
                "on · mcp list/describe skip confirmation".to_string()
            } else {
                "off · confirm sandbox mcp list/describe".to_string()
            },
            false,
        ));
        rows.push(field(
            Target::AutoApproveMcpCall,
            "auto-approve MCP calls",
            if self.config.approval.auto_approve_mcp_call {
                "on · mcp_call skips confirmation".to_string()
            } else {
                "off · sandbox mcp_call asks".to_string()
            },
            false,
        ));
        rows.push(field(
            Target::AutoApproveSubagentSpawn,
            "auto-approve subagents",
            if self.config.approval.auto_approve_subagent_spawn {
                "on · subagent spawn skips confirmation".to_string()
            } else {
                "off · confirm sandbox subagent spawn".to_string()
            },
            false,
        ));
        rows.push(note(
            "applies to sandbox/unclassified callers; host terminal calls are never prompted"
                .to_string(),
        ));
        rows.push(field(
            Target::McpEnabled,
            "MCP enabled",
            if self.config.mcp.enabled {
                "enabled · user-configured and allowed workspace servers".to_string()
            } else {
                "disabled · all MCP servers off".to_string()
            },
            false,
        ));
        rows.push(field(
            Target::McpWorkspaceServers,
            ".mcp.json",
            if !self.config.mcp.enabled {
                "inactive · MCP is disabled".to_string()
            } else if self.config.mcp.workspace_servers {
                "on · run workspace servers (untrusted)".to_string()
            } else {
                "off · ignore workspace servers (untrusted)".to_string()
            },
            false,
        ));
        rows.push(field(
            Target::Vision,
            "vision",
            if self.config.provider.vision {
                "images enabled · paste attaches a thumbnail chip".to_string()
            } else {
                "disabled · image attachments are rejected before a turn".to_string()
            },
            false,
        ));

        // Show the in-progress value in place of the target's stored value.
        if let Some(edit) = &self.edit {
            let target = match edit.target {
                TextTarget::ProviderName => Target::ProviderName,
                TextTarget::BaseUrl => Target::BaseUrl,
                TextTarget::Model => Target::Model,
                TextTarget::ContextWindow => Target::ContextWindow,
                TextTarget::SmartZonePercent => Target::SmartZonePercent,
                TextTarget::SessionTurnCap => Target::SessionTurnCap,
                TextTarget::SubagentMaxJobs => Target::SubagentMaxJobs,
                TextTarget::ExtraPath => Target::AddExtra,
                TextTarget::EnvName => Target::AddEnv,
            };
            for row in &mut rows {
                if row.target == index(target.clone()) {
                    if let RowKind::Field { value, .. } = &mut row.kind {
                        *value = format!("{}▏", edit.buffer);
                    }
                }
            }
        }
        rows
    }
}

#[derive(Debug, Clone)]
struct Row {
    kind: RowKind,
    target: Option<usize>,
}

#[derive(Debug, Clone)]
enum RowKind {
    Header(String),
    Note(String),
    Warning(String),
    Field {
        label: String,
        value: String,
        readonly: bool,
    },
}

fn byte_index(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map(|(index, _)| index)
        .unwrap_or(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AutoCloseMode, ReasoningEffort};
    use crossterm::event::{KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::Terminal;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn plain(code: KeyCode) -> KeyEvent {
        key(code, KeyModifiers::NONE)
    }

    fn type_text(pane: &mut SettingsPane, text: &str) {
        for ch in text.chars() {
            pane.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
    }

    fn clear_edit(pane: &mut SettingsPane) {
        pane.handle_key(plain(KeyCode::Home));
        for _ in 0..200 {
            pane.handle_key(plain(KeyCode::Delete));
        }
    }

    fn navigate_to(pane: &mut SettingsPane, target: Target) {
        for _ in 0..64 {
            if pane.selected_target() == target {
                return;
            }
            pane.handle_key(plain(KeyCode::Down));
        }
        panic!("target {:?} not reachable", target);
    }

    fn buffer_text(buffer: &Buffer) -> String {
        let area = buffer.area;
        let mut out = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn draw(pane: &mut SettingsPane, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, frame.area(), theme::selection(false)))
            .unwrap();
        buffer_text(terminal.backend().buffer())
    }

    #[test]
    fn navigation_skips_headers_and_wraps() {
        let mut pane = SettingsPane::new(&Config::default());
        assert_eq!(pane.selected_target(), Target::ProviderName);

        pane.handle_key(plain(KeyCode::Down));
        assert_eq!(pane.selected_target(), Target::BaseUrl);
        pane.handle_key(plain(KeyCode::Up));
        assert_eq!(pane.selected_target(), Target::ProviderName);
        pane.handle_key(plain(KeyCode::Up));
        assert_eq!(pane.selected_target(), Target::Vision);
        pane.handle_key(plain(KeyCode::End));
        assert_eq!(pane.selected_target(), Target::Vision);
        pane.handle_key(plain(KeyCode::Home));
        assert_eq!(pane.selected_target(), Target::ProviderName);
    }

    #[test]
    fn editing_a_text_field_updates_the_working_config() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::Model);
        assert_eq!(pane.handle_key(plain(KeyCode::Enter)), SettingsAction::None);
        assert!(pane.is_editing());

        clear_edit(&mut pane);
        type_text(&mut pane, "next-model");
        pane.handle_key(plain(KeyCode::Enter));

        assert!(!pane.is_editing());
        assert_eq!(pane.config().provider.model, "next-model");
        assert!(pane.error().is_none());
    }

    #[test]
    fn smart_zone_percent_edits_validates_range_and_saves() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::SmartZonePercent);
        assert_eq!(pane.handle_key(plain(KeyCode::Enter)), SettingsAction::None);
        assert!(pane.is_editing());
        assert_eq!(pane.config().context_maintenance.smart_zone_percent, 75);

        for invalid in ["49", "86"] {
            clear_edit(&mut pane);
            type_text(&mut pane, invalid);
            pane.handle_key(plain(KeyCode::Enter));
            assert!(pane.is_editing(), "{invalid} keeps the field open");
            assert!(
                pane.error()
                    .is_some_and(|error| error.contains("between 50 and 85")),
                "{:?}",
                pane.error()
            );
        }

        clear_edit(&mut pane);
        type_text(&mut pane, "60");
        pane.handle_key(plain(KeyCode::Enter));
        assert!(!pane.is_editing());
        assert_eq!(pane.config().context_maintenance.smart_zone_percent, 60);

        let action = pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        let SettingsAction::Save(config) = action else {
            panic!("expected save, got {action:?}");
        };
        assert_eq!(config.context_maintenance.smart_zone_percent, 60);

        let mut invalid = Config::default();
        invalid.context_maintenance.smart_zone_percent = 90;
        let mut invalid_pane = SettingsPane::new(&invalid);
        assert_eq!(
            invalid_pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            SettingsAction::None
        );
        assert!(invalid_pane
            .error()
            .is_some_and(|error| error.contains("between 50 and 85")));
    }

    #[test]
    fn toggles_flip_wire_format_skills_instructions_and_terminal_notifications() {
        let mut pane = SettingsPane::new(&Config::default());

        navigate_to(&mut pane, Target::WireFormat);
        pane.handle_key(plain(KeyCode::Enter));
        assert_eq!(pane.config().provider.wire_format, WireFormat::Responses);
        pane.handle_key(plain(KeyCode::Char(' ')));
        assert_eq!(pane.config().provider.wire_format, WireFormat::Chat);

        navigate_to(&mut pane, Target::SkillsEnabled);
        pane.handle_key(plain(KeyCode::Enter));
        assert!(!pane.config().skills.enabled);

        navigate_to(&mut pane, Target::InstructionsEnabled);
        pane.handle_key(plain(KeyCode::Enter));
        assert!(!pane.config().instructions.enabled);
        pane.handle_key(plain(KeyCode::Enter));
        assert!(pane.config().instructions.enabled);

        navigate_to(&mut pane, Target::Notifications);
        pane.handle_key(plain(KeyCode::Enter));
        assert!(!pane.config().terminal.notifications);
        pane.handle_key(plain(KeyCode::Right));
        assert!(pane.config().terminal.notifications);

        navigate_to(&mut pane, Target::ForwardSshAgent);
        pane.handle_key(plain(KeyCode::Right));
        assert!(pane.config().sandbox.forward_ssh_agent);
        pane.handle_key(plain(KeyCode::Enter));
        assert!(!pane.config().sandbox.forward_ssh_agent);

        navigate_to(&mut pane, Target::ForwardKeyring);
        assert!(!pane.config().sandbox.forward_keyring);
        pane.handle_key(plain(KeyCode::Right));
        assert!(pane.config().sandbox.forward_keyring);
        pane.handle_key(plain(KeyCode::Enter));
        assert!(!pane.config().sandbox.forward_keyring);

        navigate_to(&mut pane, Target::Vision);
        pane.handle_key(plain(KeyCode::Enter));
        assert!(!pane.config().provider.vision);
    }

    #[test]
    fn workspace_mcp_toggle_defaults_off_flips_and_is_saved() {
        let mut pane = SettingsPane::new(&Config::default());
        assert!(!pane.config().mcp.workspace_servers);
        let text = draw(&mut pane, 120, 40);
        assert!(text.contains(".mcp.json"), "{text}");
        assert!(
            text.contains("off · ignore workspace servers (untrusted)"),
            "{text}"
        );

        navigate_to(&mut pane, Target::McpWorkspaceServers);
        pane.handle_key(plain(KeyCode::Enter));
        assert!(pane.config().mcp.workspace_servers);
        let on = draw(&mut pane, 120, 40);
        assert!(
            on.contains("on · run workspace servers (untrusted)"),
            "{on}"
        );

        assert_eq!(
            pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            SettingsAction::None,
            "enabling workspace servers needs confirmation"
        );
        let action = pane.handle_key(plain(KeyCode::Enter));
        let SettingsAction::Save(config) = action else {
            panic!("expected save, got {action:?}");
        };
        assert!(config.mcp.workspace_servers);

        pane.handle_key(plain(KeyCode::Char(' ')));
        let action = pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        let SettingsAction::Save(config) = action else {
            panic!("expected save, got {action:?}");
        };
        assert!(!config.mcp.workspace_servers);
    }

    #[test]
    fn enabling_workspace_mcp_warns_and_cancel_does_not_save() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::McpWorkspaceServers);
        pane.handle_key(plain(KeyCode::Enter));
        assert!(pane.config().mcp.workspace_servers);

        let attempted = pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(attempted, SettingsAction::None);
        let warning = draw(&mut pane, 120, 35);
        assert!(warning.contains(".mcp.json"), "{warning}");
        assert!(
            warning.contains("outside the sandbox"),
            "the warning names host execution outside the sandbox: {warning}"
        );
        assert!(warning.contains("host commands"), "{warning}");
        assert!(warning.contains("Enter confirm"), "{warning}");
        assert!(warning.contains("Esc cancel"), "{warning}");

        assert_eq!(pane.handle_key(plain(KeyCode::Esc)), SettingsAction::None);
        assert!(!pane.is_editing());
        assert!(!pane.config().mcp.workspace_servers);

        // A second attempt confirms through the existing save action.
        pane.handle_key(plain(KeyCode::Char(' ')));
        assert!(pane.config().mcp.workspace_servers);
        assert_eq!(
            pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            SettingsAction::None
        );
        let action = pane.handle_key(plain(KeyCode::Enter));
        let SettingsAction::Save(config) = action else {
            panic!("expected save, got {action:?}");
        };
        assert!(config.mcp.workspace_servers);
    }

    #[test]
    fn workspace_mcp_confirmation_snapshot_80x25() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::McpWorkspaceServers);
        pane.handle_key(plain(KeyCode::Enter));
        pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        let text = draw(&mut pane, 80, 25);
        insta::assert_snapshot!("settings_workspace_mcp_confirm_80x25", text);
    }

    #[test]
    fn workspace_mcp_confirmation_snapshot_120x35() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::McpWorkspaceServers);
        pane.handle_key(plain(KeyCode::Enter));
        pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        let text = draw(&mut pane, 120, 35);
        insta::assert_snapshot!("settings_workspace_mcp_confirm_120x35", text);
    }

    #[test]
    fn approval_auto_approve_toggles_defaults_and_save() {
        let mut pane = SettingsPane::new(&Config::default());
        assert!(!pane.config().approval.auto_approve_open_in_browser);
        assert!(pane.config().approval.auto_approve_mcp_metadata);
        assert!(!pane.config().approval.auto_approve_mcp_call);
        assert!(pane.config().approval.auto_approve_subagent_spawn);

        let text = draw(&mut pane, 120, 40);
        assert!(text.contains("auto-approve browser"), "{text}");
        assert!(text.contains("sandbox open_in_browser asks"), "{text}");
        assert!(text.contains("auto-approve MCP info"), "{text}");
        assert!(
            text.contains("mcp list/describe skip confirmation"),
            "{text}"
        );
        assert!(text.contains("auto-approve MCP calls"), "{text}");
        assert!(text.contains("sandbox mcp_call asks"), "{text}");
        assert!(text.contains("auto-approve subagents"), "{text}");
        assert!(text.contains("subagent spawn skips confirmation"), "{text}");
        assert!(
            text.contains(
                "applies to sandbox/unclassified callers; host terminal calls are never prompted"
            ),
            "{text}"
        );

        navigate_to(&mut pane, Target::AutoApproveOpenInBrowser);
        pane.handle_key(plain(KeyCode::Right));
        assert!(pane.config().approval.auto_approve_open_in_browser);
        let on = draw(&mut pane, 120, 40);
        assert!(on.contains("open_in_browser skips confirmation"), "{on}");

        navigate_to(&mut pane, Target::AutoApproveMcpMetadata);
        pane.handle_key(plain(KeyCode::Right));
        assert!(!pane.config().approval.auto_approve_mcp_metadata);
        assert!(pane.config().approval.auto_approve_subagent_spawn);
        let off = draw(&mut pane, 120, 40);
        assert!(off.contains("confirm sandbox mcp list/describe"), "{off}");

        navigate_to(&mut pane, Target::AutoApproveMcpCall);
        pane.handle_key(plain(KeyCode::Enter));
        assert!(pane.config().approval.auto_approve_mcp_call);
        let on = draw(&mut pane, 120, 40);
        assert!(on.contains("mcp_call skips confirmation"), "{on}");

        navigate_to(&mut pane, Target::AutoApproveSubagentSpawn);
        pane.handle_key(plain(KeyCode::Enter));
        assert!(!pane.config().approval.auto_approve_subagent_spawn);
        let off = draw(&mut pane, 120, 40);
        assert!(off.contains("confirm sandbox subagent spawn"), "{off}");

        let action = pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        let SettingsAction::Save(config) = action else {
            panic!("expected save, got {action:?}");
        };
        assert!(config.approval.auto_approve_open_in_browser);
        assert!(!config.approval.auto_approve_mcp_metadata);
        assert!(config.approval.auto_approve_mcp_call);
        assert!(!config.approval.auto_approve_subagent_spawn);
    }

    #[test]
    fn auto_close_toggle_cycles_three_states_and_is_saved() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::AutoClose);
        assert_eq!(pane.config().subagent_auto_close, AutoCloseMode::Off);

        pane.handle_key(plain(KeyCode::Right));
        assert_eq!(pane.config().subagent_auto_close, AutoCloseMode::Successful);
        pane.handle_key(plain(KeyCode::Enter));
        assert_eq!(pane.config().subagent_auto_close, AutoCloseMode::All);
        pane.handle_key(plain(KeyCode::Char(' ')));
        assert_eq!(pane.config().subagent_auto_close, AutoCloseMode::Off);
        pane.handle_key(plain(KeyCode::Right));

        let action = pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        let SettingsAction::Save(config) = action else {
            panic!("expected save, got {action:?}");
        };
        assert_eq!(config.subagent_auto_close, AutoCloseMode::Successful);
    }

    #[test]
    fn reasoning_effort_cycles_all_five_states_and_is_saved() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::ReasoningEffort);
        assert_eq!(
            pane.config().provider.reasoning_effort,
            ReasoningEffort::Auto
        );

        for level in [
            ReasoningEffort::None,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::Auto,
        ] {
            pane.handle_key(plain(KeyCode::Right));
            assert_eq!(pane.config().provider.reasoning_effort, level);
        }

        pane.handle_key(plain(KeyCode::Enter));
        assert_eq!(
            pane.config().provider.reasoning_effort,
            ReasoningEffort::None
        );
        pane.handle_key(plain(KeyCode::Left));
        assert_eq!(
            pane.config().provider.reasoning_effort,
            ReasoningEffort::Low
        );
        pane.handle_key(plain(KeyCode::Char(' ')));
        assert_eq!(
            pane.config().provider.reasoning_effort,
            ReasoningEffort::Medium
        );
        pane.handle_key(plain(KeyCode::Enter));
        assert_eq!(
            pane.config().provider.reasoning_effort,
            ReasoningEffort::High
        );

        let action = pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        let SettingsAction::Save(config) = action else {
            panic!("expected save, got {action:?}");
        };
        assert_eq!(config.provider.reasoning_effort, ReasoningEffort::High);
    }

    #[test]
    fn reasoning_effort_row_distinguishes_auto_from_none() {
        let mut pane = SettingsPane::new(&Config::default());
        let auto = draw(&mut pane, 120, 35);
        assert!(auto.contains("reasoning_effort"), "{auto}");
        assert!(
            auto.contains("auto · provider default (field omitted)"),
            "{auto}"
        );

        navigate_to(&mut pane, Target::ReasoningEffort);
        pane.handle_key(plain(KeyCode::Right));
        let none = draw(&mut pane, 120, 35);
        assert!(none.contains("reasoning_effort"), "{none}");
        assert!(
            none.contains("none · explicitly disable reasoning"),
            "{none}"
        );
        assert!(!none.contains("auto · provider default"), "{none}");
    }

    #[test]
    fn invalid_numbers_are_rejected_inline_and_keep_the_field_open() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::ContextWindow);
        pane.handle_key(plain(KeyCode::Enter));
        clear_edit(&mut pane);
        type_text(&mut pane, "0");
        pane.handle_key(plain(KeyCode::Enter));

        assert!(pane.is_editing());
        assert!(pane.error().unwrap().contains("context window"));
        assert_eq!(pane.config().provider.context_window, 200_000);
    }

    #[test]
    fn invalid_base_url_is_rejected() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::BaseUrl);
        pane.handle_key(plain(KeyCode::Enter));
        clear_edit(&mut pane);
        type_text(&mut pane, "not-a-url");
        pane.handle_key(plain(KeyCode::Enter));

        assert!(pane.is_editing());
        assert!(pane.error().unwrap().contains("http"));
    }

    #[test]
    fn extra_paths_require_absolute_paths_and_can_be_removed() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::AddExtra);
        pane.handle_key(plain(KeyCode::Enter));
        type_text(&mut pane, "relative/path");
        pane.handle_key(plain(KeyCode::Enter));

        assert!(pane.is_editing());
        assert!(pane.error().unwrap().contains("absolute"));
        assert!(pane.config().sandbox.extra_writable_paths.is_empty());
        pane.handle_key(plain(KeyCode::Esc));

        pane.handle_key(plain(KeyCode::Enter));
        type_text(&mut pane, "/tmp/brokk-settings-extra");
        pane.handle_key(plain(KeyCode::Enter));
        assert_eq!(
            pane.config().sandbox.extra_writable_paths,
            vec![PathBuf::from("/tmp/brokk-settings-extra")]
        );

        navigate_to(&mut pane, Target::Extra(0));
        pane.handle_key(plain(KeyCode::Delete));
        assert!(pane.config().sandbox.extra_writable_paths.is_empty());
        assert_eq!(pane.selected_target(), Target::AddExtra);
    }

    #[test]
    fn env_allowlist_names_add_validate_deduplicate_and_remove() {
        let mut pane = SettingsPane::new(&Config::default());
        let text = draw(&mut pane, 120, 40);
        assert!(text.contains("no env names configured"), "{text}");
        assert!(text.contains("add env"), "{text}");

        navigate_to(&mut pane, Target::AddEnv);
        pane.handle_key(plain(KeyCode::Enter));
        type_text(&mut pane, "BAD NAME");
        pane.handle_key(plain(KeyCode::Enter));
        assert!(pane.is_editing());
        assert!(pane.error().unwrap().contains("env var name"));
        assert!(pane.config().sandbox.env_allowlist.is_empty());

        clear_edit(&mut pane);
        type_text(&mut pane, "BAD=NAME");
        pane.handle_key(plain(KeyCode::Enter));
        assert!(pane.is_editing());
        assert!(pane.config().sandbox.env_allowlist.is_empty());

        clear_edit(&mut pane);
        pane.handle_key(plain(KeyCode::Enter));
        assert!(pane.is_editing());
        assert!(pane.error().unwrap().contains("cannot be empty"));
        assert!(pane.config().sandbox.env_allowlist.is_empty());

        clear_edit(&mut pane);
        type_text(&mut pane, "CARGO_HOME");
        pane.handle_key(plain(KeyCode::Enter));
        assert!(!pane.is_editing());
        assert_eq!(
            pane.config().sandbox.env_allowlist,
            vec!["CARGO_HOME".to_string()]
        );

        navigate_to(&mut pane, Target::AddEnv);
        pane.handle_key(plain(KeyCode::Enter));
        type_text(&mut pane, "CARGO_HOME");
        pane.handle_key(plain(KeyCode::Enter));
        assert!(pane.is_editing());
        assert!(pane.error().unwrap().contains("already listed"));
        pane.handle_key(plain(KeyCode::Esc));

        let text = draw(&mut pane, 120, 40);
        assert!(text.contains("env 1"), "{text}");
        assert!(text.contains("CARGO_HOME"), "{text}");

        // Saving returns the new allowlist.
        let action = pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        let SettingsAction::Save(config) = action else {
            panic!("expected save, got {action:?}");
        };
        assert_eq!(config.sandbox.env_allowlist, vec!["CARGO_HOME".to_string()]);

        navigate_to(&mut pane, Target::Env(0));
        pane.handle_key(plain(KeyCode::Backspace));
        assert!(pane.config().sandbox.env_allowlist.is_empty());
        assert_eq!(pane.selected_target(), Target::AddEnv);
    }

    #[test]
    fn validated_rejects_hand_edited_bad_env_allowlists() {
        for (names, expected) in [
            (vec!["".to_string()], "env var name"),
            (vec!["A B".to_string()], "env var name"),
            (vec!["A=B".to_string()], "env var name"),
            (vec!["A\0B".to_string()], "env var name"),
            (vec!["DUP".to_string(), "DUP".to_string()], "already listed"),
        ] {
            let config = Config {
                sandbox: crate::config::SandboxConfig {
                    env_allowlist: names,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut pane = SettingsPane::new(&config);
            let action = pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
            assert_eq!(action, SettingsAction::None);
            let error = pane.error().unwrap_or("");
            assert!(error.contains(expected), "{error:?} missing {expected:?}");
        }
    }

    #[test]
    fn env_allowlist_row_never_renders_host_values() {
        std::env::set_var("BROKK_SETTINGS_ENV_VALUE", "super-secret-value");
        let config = Config {
            sandbox: crate::config::SandboxConfig {
                env_allowlist: vec!["BROKK_SETTINGS_ENV_VALUE".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pane = SettingsPane::new(&config);
        let text = draw(&mut pane, 120, 40);
        std::env::remove_var("BROKK_SETTINGS_ENV_VALUE");
        assert!(text.contains("BROKK_SETTINGS_ENV_VALUE"), "{text}");
        assert!(!text.contains("super-secret-value"), "{text}");
    }

    #[test]
    fn mcp_master_toggle_disables_mcp_and_marks_workspace_row_inactive() {
        let mut pane = SettingsPane::new(&Config::default());
        assert!(pane.config().mcp.enabled);
        let enabled = draw(&mut pane, 120, 40);
        assert!(
            enabled.contains("enabled · user-configured and allowed workspace servers"),
            "{enabled}"
        );

        navigate_to(&mut pane, Target::McpEnabled);
        pane.handle_key(plain(KeyCode::Enter));
        assert!(!pane.config().mcp.enabled);
        pane.handle_key(plain(KeyCode::Char(' ')));
        assert!(pane.config().mcp.enabled);
        pane.handle_key(plain(KeyCode::Right));
        assert!(!pane.config().mcp.enabled);
        let disabled = draw(&mut pane, 120, 40);
        assert!(
            disabled.contains("disabled · all MCP servers off"),
            "{disabled}"
        );
        assert!(
            disabled.contains("inactive · MCP is disabled"),
            "{disabled}"
        );

        let action = pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        let SettingsAction::Save(config) = action else {
            panic!("expected save, got {action:?}");
        };
        assert!(!config.mcp.enabled);

        pane.handle_key(plain(KeyCode::Left));
        assert!(pane.config().mcp.enabled);
        let action = pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        let SettingsAction::Save(config) = action else {
            panic!("expected save, got {action:?}");
        };
        assert!(config.mcp.enabled);
    }

    #[test]
    fn max_concurrent_subagent_jobs_edits_and_validates() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::SubagentMaxJobs);
        pane.handle_key(plain(KeyCode::Enter));
        clear_edit(&mut pane);
        type_text(&mut pane, "0");
        pane.handle_key(plain(KeyCode::Enter));

        assert!(pane.is_editing());
        assert!(pane.error().unwrap().contains("greater than zero"));

        pane.handle_key(plain(KeyCode::Esc));
        pane.handle_key(plain(KeyCode::Enter));
        clear_edit(&mut pane);
        type_text(&mut pane, "2");
        pane.handle_key(plain(KeyCode::Enter));

        assert_eq!(pane.config().subagent_max_concurrent_jobs, 2);
        assert!(pane.error().is_none());
    }

    #[test]
    fn the_api_key_env_row_is_read_only() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::ApiKeyEnv);
        pane.handle_key(plain(KeyCode::Enter));

        assert!(!pane.is_editing());
        assert_eq!(pane.config().provider.api_key_env, "OPENAI_API_KEY");
    }

    #[test]
    fn ctrl_s_while_editing_commits_and_saves() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::Model);
        pane.handle_key(plain(KeyCode::Enter));
        clear_edit(&mut pane);
        type_text(&mut pane, "saved-from-edit");

        let action = pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));

        let SettingsAction::Save(config) = action else {
            panic!("expected save, got {action:?}");
        };
        assert_eq!(config.provider.model, "saved-from-edit");
        assert!(!pane.is_editing());
    }

    #[test]
    fn save_returns_a_validated_config_and_esc_cancels() {
        let mut pane = SettingsPane::new(&Config::default());
        assert_eq!(
            pane.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            SettingsAction::Save(Box::default())
        );

        assert_eq!(pane.handle_key(plain(KeyCode::Esc)), SettingsAction::Close);
    }

    #[test]
    fn numeric_fields_render_their_typed_values() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::SessionTurnCap);
        pane.handle_key(plain(KeyCode::Enter));
        clear_edit(&mut pane);
        type_text(&mut pane, "99");
        pane.handle_key(plain(KeyCode::Enter));

        assert_eq!(pane.config().session_turn_cap, 99);
    }

    #[test]
    fn pane_never_renders_secret_values() {
        std::env::set_var("BROKK_SETTINGS_TEST_SECRET", "sk-live-should-never-render");
        let config = Config {
            provider: crate::config::ProviderConfig {
                api_key_env: "BROKK_SETTINGS_TEST_SECRET".to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pane = SettingsPane::new(&config);
        let text = draw(&mut pane, 100, 30);
        std::env::remove_var("BROKK_SETTINGS_TEST_SECRET");

        assert!(text.contains("BROKK_SETTINGS_TEST_SECRET"), "{text}");
        assert!(text.contains("never"), "{text}");
        assert!(!text.contains("sk-live-should-never-render"), "{text}");
    }

    #[test]
    fn keyring_toggle_wording_names_the_grant_without_overselling() {
        let mut pane = SettingsPane::new(&Config::default());
        let off = draw(&mut pane, 120, 35);
        assert!(off.contains("keyring"), "{off}");
        assert!(off.contains("off · sandbox cannot reach keyring"), "{off}");

        navigate_to(&mut pane, Target::ForwardKeyring);
        pane.handle_key(plain(KeyCode::Enter));
        let on = draw(&mut pane, 120, 35);
        assert!(
            on.contains("forwarded · Secret Service secrets readable"),
            "{on}"
        );
        assert!(!on.to_ascii_lowercase().contains("gh auth"), "{on}");
    }

    #[test]
    fn paste_inserts_at_the_cursor_in_the_editing_field() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::Model);
        pane.handle_key(plain(KeyCode::Enter));
        clear_edit(&mut pane);
        type_text(&mut pane, "claude-");
        pane.handle_paste("sonnet 4.5");

        pane.handle_key(plain(KeyCode::Enter));

        assert!(!pane.is_editing());
        assert_eq!(pane.config().provider.model, "claude-sonnet 4.5");
        assert!(pane.error().is_none());
    }

    #[test]
    fn paste_is_ignored_outside_edit_mode_and_sanitized_inside() {
        let mut pane = SettingsPane::new(&Config::default());
        pane.handle_paste("ignored");
        assert!(!pane.is_editing());

        navigate_to(&mut pane, Target::Model);
        pane.handle_key(plain(KeyCode::Enter));
        clear_edit(&mut pane);
        pane.handle_paste("a\nb\u{7}c");
        pane.handle_key(plain(KeyCode::Enter));
        assert_eq!(pane.config().provider.model, "a b c");
    }

    #[test]
    fn oversized_pastes_are_truncated() {
        let mut pane = SettingsPane::new(&Config::default());
        navigate_to(&mut pane, Target::Model);
        pane.handle_key(plain(KeyCode::Enter));
        clear_edit(&mut pane);
        pane.handle_paste(&"x".repeat(PASTE_LIMIT + 500));
        pane.handle_key(plain(KeyCode::Enter));

        assert_eq!(pane.config().provider.model.len(), PASTE_LIMIT);
    }

    #[test]
    fn removed_terminal_ownership_rows_are_not_shown() {
        let mut pane = SettingsPane::new(&Config::default());
        let text = draw(&mut pane, 120, 40);
        assert!(!text.contains("terminal colors"), "{text}");
        assert!(!text.contains("mouse capture"), "{text}");
        assert!(!text.contains("graphics"), "{text}");
        assert!(text.contains("notifications"), "{text}");
    }

    #[test]
    fn pane_snapshot_80x25() {
        let mut pane = SettingsPane::new(&Config::default());
        let text = draw(&mut pane, 80, 25);
        insta::assert_snapshot!("settings_80x25", text);
    }

    #[test]
    fn pane_snapshot_120x35() {
        let mut pane = SettingsPane::new(&Config::default());
        let text = draw(&mut pane, 120, 35);
        insta::assert_snapshot!("settings_120x35", text);
    }
}
