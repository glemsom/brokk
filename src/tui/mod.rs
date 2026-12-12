//! Terminal UI shell (ticket #4): top rail, main window, trust rail, composer,
//! and terminal ownership.
//!
//! The agent loop is wired in here (#8): each tab lazily owns an
//! [`AgentRuntime`], composer submissions spawn turns, and one UI channel
//! carries every tab's events into the event loop. Streaming assistant text is
//! re-rendered as markdown each frame; tool runs, errors, notices, and live
//! trust metrics all have distinct surfaces.
//!
//! Later tickets extend this module with settings (#14), composer
//! autocomplete/queue (#15), and the final polish (#17). The seams those
//! tickets need are deliberately small:
//!
//! - [`TuiDeps`] is the only constructor input; add fields additively.
//! - [`App::handle_key`], [`App::handle_mouse`], and [`App::handle_paste`]
//!   turn terminal input into state changes and return copy requests.
//! - [`App::apply_agent_event`] is the single place agent events mutate the UI.
//! - [`render`] is a pure function of `&mut App` and a [`ratatui::Frame`], so
//!   frame snapshots use `TestBackend` without a real terminal.

pub mod autocomplete;
pub mod composer;
pub mod markdown;
pub mod selection;
pub mod settings;
pub mod skill_picker;
pub mod terminal;
pub mod theme;
pub mod trust_panel;

use std::collections::HashMap;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use futures::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph};
use ratatui::{Frame, Terminal};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::agent::{AgentEvent, AgentParams, AgentRuntime, ProviderFactory};
use crate::config::Config;
use crate::sandbox::Sandbox;
use crate::skills::{Skill, SkillLoader, MAX_BODY_BYTES};
use crate::tui::composer::{Composer, ComposerAction};
use crate::tui::selection::{selected_text, Position, Selection};
use crate::tui::skill_picker::{PickerAction, SkillPicker};
use crate::tui::terminal::TerminalGuard;
use crate::tui::trust_panel::{Face, TrustInfo};

/// Everything the TUI needs from the rest of the program.
///
/// Additive by design: later tickets add settings and skill state here rather
/// than introducing a second constructor.
pub struct TuiDeps {
    /// Shared configuration (settings edits land in ticket #14).
    pub config: Arc<RwLock<Config>>,
    /// This run's session (id + temp directory).
    pub session: crate::session::Session,
    /// Workspace directory the session was launched from.
    pub workspace: PathBuf,
    /// Sandbox posture string: `bubblewrap` or `unsafe`.
    pub sandbox_posture: String,
    /// Builds a provider from the current config at the start of every turn.
    pub provider_factory: ProviderFactory,
    /// Sandbox used for every `bash` call.
    pub sandbox: Arc<Sandbox>,
    /// Rendered system prompt for the agent.
    pub system_prompt: String,
    /// Shared skill loader; the composer picker rescans it on open.
    pub skills: Arc<RwLock<SkillLoader>>,
}

/// The type of a transcript block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    /// Placeholder/welcome content.
    Welcome,
    /// User message.
    User,
    /// Assistant message.
    Assistant,
    /// A `bash` tool run.
    Tool,
    /// Non-fatal error block.
    Error,
    /// Notice/status event.
    Notice,
    /// A skill invocation (slash command or model-initiated).
    Skill,
}

/// One transcript block in an agent tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptBlock {
    /// Block kind, controlling the header and color.
    pub kind: BlockKind,
    /// Body text; assistant bodies are rendered as markdown.
    pub body: String,
}

/// One agent tab in the top rail.
#[derive(Clone)]
pub struct AgentTab {
    /// Agent name (`main` for the orchestrator).
    pub name: String,
    /// Short role description shown next to the tab.
    pub role: String,
    /// Transcript blocks for this agent.
    pub blocks: Vec<TranscriptBlock>,
    /// Accumulated assistant text while a response is streaming.
    pub streaming: Option<String>,
    /// Lazily created agent runtime.
    pub runtime: Option<AgentRuntime>,
    /// Cancellation token for the running turn, if any.
    pub cancel: Option<CancellationToken>,
    /// Tool call id -> block index, so a finish can update its start block.
    pub tool_blocks: HashMap<String, usize>,
}

impl std::fmt::Debug for AgentTab {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentTab")
            .field("name", &self.name)
            .field("role", &self.role)
            .field("blocks", &self.blocks.len())
            .field("streaming", &self.streaming.is_some())
            .field("busy", &self.is_busy())
            .finish()
    }
}

impl AgentTab {
    /// Creates an empty agent tab.
    pub fn new(name: impl Into<String>, role: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            role: role.into(),
            blocks: Vec::new(),
            streaming: None,
            runtime: None,
            cancel: None,
            tool_blocks: HashMap::new(),
        }
    }

    /// Creates the main orchestrator tab with its welcome placeholder.
    pub fn main(workspace: &std::path::Path, posture: &str) -> Self {
        let body = format!(
            "Brokk is ready.\n\
             \n\
             Type a message and press Enter to start a turn. Brokk streams the answer,\n\
             runs bash calls in the workspace, and keeps going until it has a final answer.\n\
             Esc interrupts a running turn; Ctrl+C quits.\n\
             \n\
             workspace   {}\n\
             posture     {}\n\
             \n\
             Shift+Enter adds a newline. Drag across these rows to copy them with OSC 52.",
            workspace.display(),
            posture
        );
        let mut tab = Self::new("main", "main orchestrator");
        tab.blocks.push(TranscriptBlock {
            kind: BlockKind::Welcome,
            body,
        });
        tab
    }

    /// Whether a turn is running in this tab.
    pub fn is_busy(&self) -> bool {
        self.cancel.is_some() || self.runtime.as_ref().is_some_and(AgentRuntime::is_busy)
    }
}

/// A transient status hint in the footer.
#[derive(Debug, Clone)]
pub struct StatusLine {
    /// Text shown to the user.
    pub text: String,
    /// When it should disappear.
    pub until: Instant,
}

/// The layout computed for one frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayoutAreas {
    /// Top rail (tabs + model chip).
    pub top_rail: Rect,
    /// Main conversation window including its border.
    pub main: Rect,
    /// Inner area of the main window.
    pub main_inner: Rect,
    /// Right trust rail.
    pub trust: Rect,
    /// Composer panel including its border.
    pub composer_input: Rect,
    /// Footer hint line below the composer.
    pub footer: Rect,
}

/// What input handling asks the event loop to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    /// Nothing beyond the state change.
    None,
    /// Quit the TUI (Ctrl+C for now).
    Quit,
    /// Copy this plain text with OSC 52.
    Copy(String),
    /// Start a turn with this prompt.
    Submit(String),
    /// Invoke a slash-command skill, passing the trailing text.
    InvokeSkill {
        /// Resolved skill.
        skill: Skill,
        /// Text typed after `/<name>`.
        args: String,
    },
}

/// The live TUI state.
pub struct App {
    /// Shared dependencies; retained for settings/model changes in later
    /// tickets.
    pub deps: TuiDeps,
    /// Open agent tabs; the main agent is always index 0.
    pub tabs: Vec<AgentTab>,
    /// Active tab index.
    pub active_tab: usize,
    /// Multiline composer.
    pub composer: Composer,
    /// `/` skill picker.
    pub picker: SkillPicker,
    /// Values shown in the trust rail.
    pub trust: TrustInfo,
    /// Face image state; `None` renders the text placeholder.
    pub face: Option<Face>,
    /// Drag-selection over the transcript.
    pub selection: Selection,
    /// Transcript scroll offset in rows.
    pub scroll: usize,
    /// Exact plain rows rendered last frame (the copy source).
    pub rendered_rows: Vec<String>,
    /// Last frame's layout.
    pub layout: LayoutAreas,
    /// Clickable tab rectangles with their tab index.
    pub tab_hitboxes: Vec<(Rect, usize)>,
    /// Transient footer status.
    pub status: Option<StatusLine>,
    /// Frame counter for the busy spinner.
    pub spinner: usize,
    /// Set by Ctrl+C.
    pub quit: bool,
}

impl App {
    /// Builds the shell from [`TuiDeps`].
    pub fn new(deps: TuiDeps, face: Option<Face>) -> Self {
        let (model, context_window, turn_cap) = {
            let config = deps
                .config
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                config.provider.model.clone(),
                config.provider.context_window,
                config.session_turn_cap,
            )
        };
        let trust = TrustInfo {
            model,
            posture: deps.sandbox_posture.clone(),
            workspace: deps.workspace.clone(),
            git_branch: crate::tui::trust_panel::read_git_branch(&deps.workspace),
            session_id: deps.session.id().to_string(),
            session_dir: deps.session.dir().to_path_buf(),
            context_window,
            context_used: 0,
            tokens_in: 0,
            tokens_out: 0,
            cached_tokens: None,
            turns_used: 0,
            turn_cap,
            skills: Vec::new(),
        };
        let tab = AgentTab::main(&deps.workspace, &deps.sandbox_posture);
        Self {
            deps,
            tabs: vec![tab],
            active_tab: 0,
            composer: Composer::new(),
            picker: SkillPicker::new(),
            trust,
            face,
            selection: Selection::default(),
            scroll: 0,
            rendered_rows: Vec::new(),
            layout: LayoutAreas::default(),
            tab_hitboxes: Vec::new(),
            status: None,
            spinner: 0,
            quit: false,
        }
    }

    /// The active tab.
    pub fn active(&self) -> &AgentTab {
        &self.tabs[self.active_tab.min(self.tabs.len() - 1)]
    }

    /// Scrolls by `delta` rows (positive scrolls down).
    pub fn scroll_by(&mut self, delta: isize) {
        let next = self.scroll as isize + delta;
        self.scroll = next.max(0) as usize;
    }

    /// Scrolls to the end; rendering clamps to the real maximum.
    pub fn scroll_to_end(&mut self) {
        self.scroll = usize::MAX;
    }

    /// Removes expired status hints and advances the busy spinner.
    pub fn tick(&mut self) {
        self.spinner = self.spinner.wrapping_add(1);
        if let Some(status) = &self.status {
            if Instant::now() >= status.until {
                self.status = None;
            }
        }
    }

    fn set_status(&mut self, text: impl Into<String>, duration: Duration) {
        self.status = Some(StatusLine {
            text: text.into(),
            until: Instant::now() + duration,
        });
    }

    /// Switches to a tab by index.
    pub fn activate_tab(&mut self, index: usize) {
        if index < self.tabs.len() {
            self.active_tab = index;
            self.scroll = 0;
            self.selection.clear();
        }
    }

    /// Handles one key press.
    pub fn handle_key(&mut self, key: KeyEvent) -> AppAction {
        if key.kind == crossterm::event::KeyEventKind::Release {
            return AppAction::None;
        }

        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return AppAction::Quit;
        }

        // The picker owns every key while it is open so filter text never leaks
        // into the composer.
        if self.picker.open {
            return match self.picker.handle_key(key) {
                PickerAction::None => AppAction::None,
                PickerAction::Cancel => {
                    self.picker.close();
                    self.composer.set_text("");
                    AppAction::None
                }
                PickerAction::Select(name) => {
                    self.picker.close();
                    self.composer.set_text(&format!("/{name} "));
                    AppAction::None
                }
                PickerAction::Unknown(query) => {
                    self.picker.close();
                    self.composer.set_text(&format!("/{query}"));
                    let message = format!("unknown skill: /{query}");
                    self.push_block(BlockKind::Error, message.clone());
                    self.set_status(message, Duration::from_secs(5));
                    AppAction::None
                }
            };
        }

        match key.code {
            KeyCode::PageUp => {
                let step = self.layout.main_inner.height.max(1) as isize;
                self.scroll_by(-step);
                return AppAction::None;
            }
            KeyCode::PageDown => {
                let step = self.layout.main_inner.height.max(1) as isize;
                self.scroll_by(step);
                return AppAction::None;
            }
            KeyCode::Home => {
                self.scroll = 0;
                return AppAction::None;
            }
            KeyCode::End => {
                self.scroll_to_end();
                return AppAction::None;
            }
            KeyCode::F(1) => {
                self.activate_tab(0);
                return AppAction::None;
            }
            KeyCode::F(2) => {
                self.set_status(
                    "Settings pane arrives with ticket #14",
                    Duration::from_secs(2),
                );
                return AppAction::None;
            }
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let next = (self.active_tab + 1) % self.tabs.len();
                self.activate_tab(next);
                return AppAction::None;
            }
            KeyCode::BackTab if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let previous = if self.active_tab == 0 {
                    self.tabs.len() - 1
                } else {
                    self.active_tab - 1
                };
                self.activate_tab(previous);
                return AppAction::None;
            }
            KeyCode::Esc => {
                if let Some(cancel) = self.tabs[self.active_tab].cancel.clone() {
                    cancel.cancel();
                    self.set_status("interrupting…", Duration::from_secs(2));
                }
                return AppAction::None;
            }
            _ => {}
        }

        // `/` at the start of an empty composer opens the skill picker.
        if key.code == KeyCode::Char('/') && key.modifiers.is_empty() && self.composer.is_empty() {
            self.open_skill_picker();
            return AppAction::None;
        }

        // Do not start a second concurrent turn. Ticket #15 will queue input.
        if key.code == KeyCode::Enter
            && !key.modifiers.contains(KeyModifiers::SHIFT)
            && self.active().is_busy()
        {
            if !self.composer.is_empty() {
                self.set_status(
                    "agent is busy — wait for it or press Esc",
                    Duration::from_secs(2),
                );
            }
            return AppAction::None;
        }

        match self.composer.handle_key(key) {
            ComposerAction::Handled => AppAction::None,
            ComposerAction::Submit(text) => {
                if let Some((name, args)) = parse_skill_command(&text) {
                    return match self.resolve_skill(name) {
                        Some(skill) => AppAction::InvokeSkill {
                            skill,
                            args: args.to_string(),
                        },
                        None => {
                            // Unknown skill: keep the typed text, send nothing.
                            self.composer.set_text(&text);
                            let message = format!("unknown skill: /{name}");
                            self.push_block(BlockKind::Error, message.clone());
                            self.set_status(message, Duration::from_secs(5));
                            AppAction::None
                        }
                    };
                }
                if !text.trim().is_empty() {
                    self.tabs[self.active_tab].blocks.push(TranscriptBlock {
                        kind: BlockKind::User,
                        body: text.clone(),
                    });
                    self.scroll_to_end();
                    AppAction::Submit(text)
                } else {
                    AppAction::None
                }
            }
        }
    }

    /// Opens the `/` picker, rescanning the loader first.
    pub fn open_skill_picker(&mut self) {
        let catalog = {
            let mut loader = self
                .deps
                .skills
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.picker.open(&mut loader);
            loader.catalog()
        };
        self.refresh_system_prompt(&catalog);
    }

    /// Looks up a skill by name in the shared loader.
    pub fn resolve_skill(&self, name: &str) -> Option<Skill> {
        self.deps
            .skills
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(name)
            .cloned()
    }

    /// Rebuilds the system prompt with `catalog` and pushes it to live runtimes.
    pub fn refresh_system_prompt(&mut self, catalog: &str) {
        let mut context =
            crate::prompt::PromptContext::for_session(&self.deps.workspace, &self.deps.sandbox);
        context.skills_catalog = catalog.to_string();
        let prompt = crate::prompt::render(&context);
        self.deps.system_prompt = prompt.clone();
        for tab in &mut self.tabs {
            if let Some(runtime) = &tab.runtime {
                runtime.set_system_prompt(prompt.clone());
            }
        }
    }

    /// Records a skill invocation in the transcript and trust panel.
    pub fn note_skill_invoked(&mut self, skill: &Skill) {
        let marker = skill.source.marker();
        if let Some(entry) = self
            .trust
            .skills
            .iter_mut()
            .find(|(name, _)| name == &skill.name)
        {
            entry.1 = marker;
        } else {
            self.trust.skills.push((skill.name.clone(), marker));
        }
        let _ = self
            .deps
            .session
            .record(&crate::session::TranscriptEvent::skill_invoked(
                &skill.name,
                skill.dir.display().to_string(),
                skill.source.as_str(),
                skill.bytes,
            ));
    }

    /// Invokes `skill`: records the event, shows a self-describing block,
    /// injects the body as its own message, and starts a turn with `args`.
    pub fn invoke_skill(
        &mut self,
        skill: Skill,
        args: String,
        ui_tx: &mpsc::UnboundedSender<(usize, AgentEvent)>,
    ) -> anyhow::Result<()> {
        let index = self.active_tab;
        self.note_skill_invoked(&skill);

        self.tabs[index].blocks.push(TranscriptBlock {
            kind: BlockKind::Skill,
            body: skill_block_body(&skill),
        });
        self.scroll_to_end();

        let prompt = if args.trim().is_empty() {
            format!("Use the `{}` skill.", skill.name)
        } else {
            args
        };
        self.tabs[index].blocks.push(TranscriptBlock {
            kind: BlockKind::User,
            body: prompt.clone(),
        });

        self.ensure_runtime(index);
        if let Some(runtime) = &self.tabs[index].runtime {
            runtime.inject_user_message(skill.context_message());
        }
        self.start_turn(prompt, ui_tx)
    }

    /// Handles a bracketed paste.
    pub fn handle_paste(&mut self, text: &str) {
        self.composer.insert_text(text);
    }

    /// Handles one mouse event.
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> AppAction {
        let layout = self.layout;
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some((_, index)) = self
                    .tab_hitboxes
                    .iter()
                    .find(|(rect, _)| rect.contains((mouse.column, mouse.row).into()))
                    .cloned()
                {
                    self.activate_tab(index);
                    return AppAction::None;
                }
                if layout.main_inner.contains((mouse.column, mouse.row).into()) {
                    let pos = self.position_at(mouse.column, mouse.row);
                    self.selection.start(pos);
                } else {
                    self.selection.clear();
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.selection.dragging && layout.main_inner.width > 0 {
                    let pos = self.position_at_clamped(mouse.column, mouse.row);
                    self.selection.drag_to(pos);
                }
            }
            MouseEventKind::Up(MouseButton::Left) if self.selection.dragging => {
                self.selection.finish();
                let text = selected_text(&self.rendered_rows, &self.selection);
                if !text.is_empty() {
                    let chars = text.chars().count();
                    self.set_status(
                        format!("✔ copied {chars} chars to clipboard"),
                        Duration::from_millis(1500),
                    );
                    return AppAction::Copy(text);
                }
            }
            _ => {}
        }
        AppAction::None
    }

    fn position_at(&self, column: u16, row: u16) -> Position {
        let inner = self.layout.main_inner;
        Position::new(
            self.scroll + row.saturating_sub(inner.y) as usize,
            column.saturating_sub(inner.x) as usize,
        )
    }

    fn position_at_clamped(&self, column: u16, row: u16) -> Position {
        let inner = self.layout.main_inner;
        let x = column.clamp(
            inner.x,
            inner.x.saturating_add(inner.width.saturating_sub(1)),
        );
        let y = row.clamp(
            inner.y,
            inner.y.saturating_add(inner.height.saturating_sub(1)),
        );
        self.position_at(x, y)
    }

    /// Appends a notice/error block without going through the composer.
    pub fn push_block(&mut self, kind: BlockKind, body: impl Into<String>) {
        self.tabs[self.active_tab].blocks.push(TranscriptBlock {
            kind,
            body: body.into(),
        });
        self.scroll_to_end();
    }

    fn ensure_runtime(&mut self, index: usize) {
        if self.tabs[index].runtime.is_some() {
            return;
        }
        let runtime = AgentRuntime::new(AgentParams {
            provider_factory: self.deps.provider_factory.clone(),
            sandbox: self.deps.sandbox.clone(),
            session: self.deps.session.clone(),
            config: self.deps.config.clone(),
            system_prompt: self.deps.system_prompt.clone(),
        });
        self.tabs[index].runtime = Some(runtime);
    }

    /// Starts a turn in the active tab and forwards its events into `ui_tx`.
    ///
    /// The caller has already appended the user block. On failure the composer
    /// text is restored (see [`restore_after_failed_submit`](Self::restore_after_failed_submit)).
    pub fn start_turn(
        &mut self,
        prompt: String,
        ui_tx: &mpsc::UnboundedSender<(usize, AgentEvent)>,
    ) -> anyhow::Result<()> {
        // A new turn uses the catalog as it stands now (including a rescan the
        // picker just performed).
        let catalog = self
            .deps
            .skills
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .catalog();
        self.refresh_system_prompt(&catalog);

        let index = self.active_tab;
        self.ensure_runtime(index);
        let runtime = self.tabs[index]
            .runtime
            .as_ref()
            .expect("runtime was just ensured")
            .clone();
        let handle = runtime.spawn_turn(prompt)?;
        self.tabs[index].cancel = Some(handle.cancel.clone());
        self.trust.turns_used = runtime.turns_used();
        self.set_status("thinking…", Duration::from_secs(2));

        let tx = ui_tx.clone();
        let crate::agent::AgentHandle {
            mut events, join, ..
        } = handle;
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if tx.send((index, event)).is_err() {
                    break;
                }
            }
            let _ = join.await;
        });
        Ok(())
    }

    /// Undoes a user block for a turn that could not start and restores the
    /// composer text.
    pub fn restore_after_failed_submit(&mut self, prompt: String) {
        let index = self.active_tab;
        if let Some(last) = self.tabs[index].blocks.last() {
            if last.kind == BlockKind::User && last.body == prompt {
                self.tabs[index].blocks.pop();
            }
        }
        self.composer.insert_text(&prompt);
        self.scroll_to_end();
    }

    /// Applies one agent event for `index` to the UI state.
    pub fn apply_agent_event(&mut self, index: usize, event: AgentEvent) {
        if index >= self.tabs.len() {
            return;
        }
        let is_active = index == self.active_tab;
        let mut scroll = false;

        match event {
            AgentEvent::Status(text) => {
                if is_active {
                    self.set_status(text, Duration::from_secs(2));
                }
            }
            AgentEvent::TextDelta(delta) => {
                let tab = &mut self.tabs[index];
                tab.streaming
                    .get_or_insert_with(String::new)
                    .push_str(&delta);
                scroll = true;
            }
            AgentEvent::AssistantComplete(text) => {
                let tab = &mut self.tabs[index];
                tab.streaming = None;
                if !text.is_empty() {
                    tab.blocks.push(TranscriptBlock {
                        kind: BlockKind::Assistant,
                        body: text,
                    });
                }
                scroll = true;
            }
            AgentEvent::ToolCallStarted {
                call_id,
                command,
                timeout_secs,
            } => {
                let tab = &mut self.tabs[index];
                let block_index = tab.blocks.len();
                tab.blocks.push(TranscriptBlock {
                    kind: BlockKind::Tool,
                    body: format!("$ {command}\n  running · timeout {timeout_secs}s"),
                });
                tab.tool_blocks.insert(call_id, block_index);
                scroll = true;
            }
            AgentEvent::ToolCallFinished { call_id, outcome } => {
                let tab = &mut self.tabs[index];
                if let Some(block_index) = tab.tool_blocks.remove(&call_id) {
                    if let Some(block) = tab.blocks.get_mut(block_index) {
                        let command = block
                            .body
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .trim_start_matches("$ ")
                            .to_string();
                        block.body = tool_block_body(&command, &outcome);
                    }
                }
                scroll = true;
            }
            AgentEvent::Usage(usage) => {
                self.trust.tokens_in = self.trust.tokens_in.saturating_add(usage.input_tokens);
                self.trust.tokens_out = self.trust.tokens_out.saturating_add(usage.output_tokens);
                if let Some(cached) = usage.cached_tokens {
                    self.trust.cached_tokens =
                        Some(self.trust.cached_tokens.unwrap_or(0).saturating_add(cached));
                }
                self.trust.context_used =
                    usage.input_tokens.saturating_add(usage.output_tokens) as usize;
            }
            AgentEvent::Error(message) => {
                {
                    let tab = &mut self.tabs[index];
                    tab.blocks.push(TranscriptBlock {
                        kind: BlockKind::Error,
                        body: message.clone(),
                    });
                }
                if is_active {
                    let first = message.lines().next().unwrap_or(&message);
                    self.set_status(format!("error: {first}"), Duration::from_secs(5));
                }
                scroll = is_active;
            }
            AgentEvent::Notice(message) => {
                self.tabs[index].blocks.push(TranscriptBlock {
                    kind: BlockKind::Notice,
                    body: message.clone(),
                });
                if is_active {
                    self.set_status(message, Duration::from_secs(4));
                }
                scroll = is_active;
            }
            AgentEvent::Done => {
                let turns_used = {
                    let tab = &mut self.tabs[index];
                    tab.cancel = None;
                    if let Some(text) = tab.streaming.take() {
                        if !text.is_empty() {
                            tab.blocks.push(TranscriptBlock {
                                kind: BlockKind::Assistant,
                                body: text,
                            });
                        }
                    }
                    tab.runtime.as_ref().map(AgentRuntime::turns_used)
                };
                if let Some(turns_used) = turns_used {
                    self.trust.turns_used = turns_used;
                }
                scroll = is_active;
            }
        }

        if scroll && is_active {
            self.scroll_to_end();
        }
    }
}

/// Runs the TUI until the user quits.
pub async fn run(deps: TuiDeps) -> anyhow::Result<()> {
    if !io::stdout().is_terminal() {
        return Ok(());
    }

    let manage_colors = deps
        .config
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .terminal
        .manage_colors;

    let mut guard = TerminalGuard::enter(manage_colors)?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    // Query graphics only after entering the alternate screen; a failure or a
    // halfblock-only terminal simply yields the styled text placeholder.
    let face = ratatui_image::picker::Picker::from_query_stdio()
        .ok()
        .and_then(|picker| Face::load(&picker));

    let mut app = App::new(deps, face);
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<(usize, AgentEvent)>();
    let result = event_loop(&mut terminal, &mut app, &ui_tx, &mut ui_rx).await;
    guard.restore();
    result
}

type UiEvents = mpsc::UnboundedReceiver<(usize, AgentEvent)>;

async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    ui_tx: &mpsc::UnboundedSender<(usize, AgentEvent)>,
    ui_rx: &mut UiEvents,
) -> anyhow::Result<()> {
    let mut terminal_events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        terminal.draw(|frame| {
            render(frame, app);
        })?;
        if app.quit {
            break;
        }

        tokio::select! {
            maybe = terminal_events.next() => {
                match maybe {
                    Some(Ok(Event::Key(key))) => {
                        match app.handle_key(key) {
                            AppAction::Copy(text) => write_clipboard(&text)?,
                            AppAction::Submit(prompt) => {
                                if let Err(error) = app.start_turn(prompt.clone(), ui_tx) {
                                    app.restore_after_failed_submit(prompt);
                                    app.push_block(BlockKind::Error, error.to_string());
                                    app.set_status("could not start turn", Duration::from_secs(4));
                                }
                            }
                            AppAction::InvokeSkill { skill, args } => {
                                if let Err(error) = app.invoke_skill(skill, args, ui_tx) {
                                    app.picker.close();
                                    app.push_block(BlockKind::Error, error.to_string());
                                    app.set_status("could not start turn", Duration::from_secs(4));
                                }
                            }
                            AppAction::Quit | AppAction::None => {}
                        }
                    }
                    Some(Ok(Event::Mouse(mouse))) => {
                        if let AppAction::Copy(text) = app.handle_mouse(mouse) {
                            write_clipboard(&text)?;
                        }
                    }
                    Some(Ok(Event::Paste(text))) => app.handle_paste(&text),
                    Some(Ok(Event::Resize(_, _))) => {}
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(error.into()),
                    None => break,
                }
            }
            maybe = ui_rx.recv() => {
                if let Some((index, event)) = maybe {
                    app.apply_agent_event(index, event);
                }
            }
            _ = tick.tick() => {}
        }
        app.tick();
    }
    Ok(())
}

fn write_clipboard(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout();
    stdout.write_all(terminal::osc52_sequence(text).as_bytes())?;
    stdout.flush()
}

/// Computes the responsive shell layout.
pub fn layout(area: Rect, composer_rows: u16) -> LayoutAreas {
    if area.width == 0 || area.height == 0 {
        return LayoutAreas::default();
    }

    let composer_rows = composer_rows.clamp(2, 8);
    // Composer = top border + text rows + bottom border + footer hint.
    let composer_height = composer_rows + 3;
    let top_height = 2.min(area.height);
    let composer_height = composer_height.min(area.height.saturating_sub(top_height));
    let body_height = area.height.saturating_sub(top_height + composer_height);

    let top_rail = Rect::new(area.x, area.y, area.width, top_height);
    let body = Rect::new(
        area.x,
        area.y.saturating_add(top_height),
        area.width,
        body_height,
    );
    let composer = Rect::new(
        area.x,
        area.y.saturating_add(top_height + body_height),
        area.width,
        composer_height,
    );
    let footer_height = composer_height.min(1);
    let composer_input = Rect::new(
        composer.x,
        composer.y,
        composer.width,
        composer_height.saturating_sub(footer_height),
    );
    let footer = Rect::new(
        composer.x,
        composer.y.saturating_add(composer_input.height),
        composer.width,
        footer_height,
    );

    // The trust rail needs room to be useful; below 64 columns the main window
    // takes the full width instead of squeezing into an unreadable strip.
    let (main, trust) = if body.width >= 64 {
        let trust_width = 34u16.min(body.width / 3).max(24);
        let gap = 2u16;
        let main_width = body.width.saturating_sub(trust_width + gap);
        (
            Rect::new(body.x, body.y, main_width, body.height),
            Rect::new(
                body.x.saturating_add(main_width + gap),
                body.y,
                trust_width,
                body.height,
            ),
        )
    } else {
        (body, Rect::new(body.x, body.y, 0, 0))
    };

    LayoutAreas {
        top_rail,
        main,
        main_inner: Rect::default(),
        trust,
        composer_input,
        footer,
    }
}

/// Renders one frame and records the layout and copyable rows on `app`.
pub fn render(frame: &mut Frame<'_>, app: &mut App) {
    let rows_wanted = app.composer.rows();
    let mut areas = layout(frame.area(), rows_wanted);
    frame.render_widget(
        Block::default().style(Style::default().bg(theme::BG)),
        frame.area(),
    );

    render_top_rail(frame, &mut areas, app);
    render_main(frame, &mut areas, app);
    trust_panel::render(frame, areas.trust, &app.trust, &mut app.face);
    render_composer(frame, &areas, app);
    render_skill_picker(frame, &areas, app);
    app.layout = areas;
}

fn render_top_rail(frame: &mut Frame<'_>, areas: &mut LayoutAreas, app: &mut App) {
    let area = areas.top_rail;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let rail = Block::default()
        .borders(Borders::BOTTOM)
        .border_style(theme::border())
        .style(Style::default().bg(theme::ELEVATED));
    frame.render_widget(rail, area);

    let row = Rect::new(area.x, area.y, area.width, 1);
    let chip = format!("{}  ·  kitty-gfx: active ", app.trust.model);
    let chip_width = chip.width() as u16;
    let chip_area = Rect::new(
        row.x
            .saturating_add(row.width.saturating_sub(chip_width.saturating_add(1))),
        row.y,
        chip_width.min(row.width),
        1,
    );
    frame.render_widget(
        Paragraph::new(Span::styled(chip, theme::accent_bold())).alignment(Alignment::Right),
        chip_area,
    );

    let tabs_area = Rect::new(
        row.x.saturating_add(1),
        row.y,
        row.width.saturating_sub(chip_width.saturating_add(2)),
        1,
    );
    let mut x = tabs_area.x;
    let mut hitboxes = Vec::new();
    for (index, tab) in app.tabs.iter().enumerate() {
        let active = index == app.active_tab;
        let label = if active {
            format!(" ▸ {} ", tab.name)
        } else {
            format!("   {} ", tab.name)
        };
        let role = format!(" ({}) ", tab.role);
        let label_width = label.width() as u16;
        let role_width = role.width() as u16;
        let total = label_width + role_width;
        if x + total > tabs_area.right() {
            break;
        }
        let chip_style = if active {
            Style::default()
                .fg(theme::BG)
                .bg(theme::ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme::MUTED).bg(theme::ELEVATED)
        };
        frame.render_widget(
            Paragraph::new(Span::styled(label, chip_style)),
            Rect::new(x, row.y, label_width, 1),
        );
        frame.render_widget(
            Paragraph::new(Span::styled(
                role,
                if active {
                    theme::accent()
                } else {
                    theme::muted()
                },
            )),
            Rect::new(
                x + label_width,
                row.y,
                role_width.min(tabs_area.right() - x - label_width),
                1,
            ),
        );
        hitboxes.push((Rect::new(x, row.y, total, 1), index));
        x += total + 2;
    }
    app.tab_hitboxes = hitboxes;

    if area.height > 1 {
        let second = Rect::new(area.x + 1, area.y + 1, area.width.saturating_sub(2), 1);
        let left = format!(" {} ", app.deps.workspace.display());
        let right = "● LIVE 250ms ";
        frame.render_widget(
            Paragraph::new(vec![Line::from(vec![
                Span::styled(left, theme::muted()),
                Span::styled("  ", theme::muted()),
            ])]),
            Rect::new(
                second.x,
                second.y,
                second.width.saturating_sub(right.width() as u16),
                1,
            ),
        );
        frame.render_widget(
            Paragraph::new(Span::styled(right, theme::healthy())).alignment(Alignment::Right),
            second,
        );
    }
}

fn render_main(frame: &mut Frame<'_>, areas: &mut LayoutAreas, app: &mut App) {
    let area = areas.main;
    if area.width < 4 || area.height < 3 {
        return;
    }
    let tab = app.active();
    let (tab_name, tab_role) = (tab.name.clone(), tab.role.clone());
    let title = Line::from(vec![
        Span::styled(format!(" {tab_name} "), theme::accent_bold()),
        Span::styled(format!("({tab_role}) "), theme::muted()),
    ]);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border_focused())
        .style(Style::default().bg(theme::PANEL))
        .title(title)
        .title_bottom(Line::from(Span::styled(
            " drag to copy · PgUp/PgDn scroll ",
            theme::muted(),
        )));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    areas.main_inner = inner;
    app.layout.main_inner = inner;

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let width = inner.width as usize;
    let rows = {
        let tab = app.active();
        build_transcript_rows(tab, width)
    };
    let max_scroll = rows.len().saturating_sub(inner.height as usize);
    if app.scroll > max_scroll {
        app.scroll = max_scroll;
    }

    let lines: Vec<Line<'static>> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| styled_transcript_row(row, index, &app.selection))
        .collect();
    app.rendered_rows = rows.into_iter().map(|row| row.text).collect();

    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().bg(theme::PANEL))
            .scroll((app.scroll.min(u16::MAX as usize) as u16, 0)),
        inner,
    );
}

fn render_composer(frame: &mut Frame<'_>, areas: &LayoutAreas, app: &mut App) {
    let area = areas.composer_input;
    if area.width < 8 || area.height < 2 {
        return;
    }
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border_focused())
        .style(Style::default().bg(theme::ELEVATED));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let chip_width = 8u16.min(inner.width.saturating_sub(1));
    if chip_width >= 6 {
        frame.render_widget(
            Paragraph::new(Span::styled(
                " ▸ main ",
                Style::default()
                    .fg(theme::BG)
                    .bg(theme::ACCENT_DIM)
                    .add_modifier(Modifier::BOLD),
            )),
            Rect::new(inner.x, inner.y, chip_width, 1),
        );
    }
    let input = Rect::new(
        inner.x.saturating_add(chip_width),
        inner.y,
        inner.width.saturating_sub(chip_width),
        inner.height,
    );
    if input.width > 0 && input.height > 0 {
        frame.render_widget(app.composer.textarea(), input);
    }

    let footer = areas.footer;
    if footer.width == 0 || footer.height == 0 {
        return;
    }
    let busy = app.active().is_busy();
    if let Some(status) = &app.status {
        frame.render_widget(
            Paragraph::new(Span::styled(
                status.text.clone(),
                theme::healthy().add_modifier(Modifier::BOLD),
            ))
            .alignment(Alignment::Right),
            footer,
        );
        return;
    }

    if busy {
        const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let glyph = FRAMES[app.spinner % FRAMES.len()];
        let line = Line::from(vec![
            Span::styled(format!(" {glyph} agent working "), theme::accent_bold()),
            Span::styled("· Esc to interrupt", theme::muted()),
        ]);
        frame.render_widget(Paragraph::new(line), footer);
        return;
    }

    let hints = Line::from(vec![
        Span::styled("Enter", theme::accent()),
        Span::styled(" send   ", theme::muted()),
        Span::styled("Shift+Enter", theme::accent()),
        Span::styled(" newline   ", theme::muted()),
        Span::styled("@", theme::accent()),
        Span::styled(" files   ", theme::muted()),
        Span::styled("/", theme::accent()),
        Span::styled(" skills", theme::muted()),
    ]);
    let right = if footer.width < 100 {
        "Esc · Ctrl+C · F2 "
    } else {
        "Esc interrupt · Ctrl+C quit · F2 settings "
    };
    let left_area = Rect::new(
        footer.x.saturating_add(1),
        footer.y,
        footer.width.saturating_sub(right.width() as u16),
        1,
    );
    frame.render_widget(Paragraph::new(hints), left_area);
    frame.render_widget(
        Paragraph::new(Span::styled(right, theme::muted())).alignment(Alignment::Right),
        footer,
    );
}

/// Draws the `/` skill picker over the bottom of the conversation window.
fn render_skill_picker(frame: &mut Frame<'_>, areas: &LayoutAreas, app: &App) {
    if !app.picker.open || areas.main.width < 8 || areas.main.height < 4 {
        return;
    }
    let visible = app.picker.matches.len().min(8) as u16;
    let height = (visible + 2).min(areas.main.height);
    let area = Rect::new(
        areas.main.x,
        areas.main.y + areas.main.height.saturating_sub(height),
        areas.main.width,
        height,
    );
    frame.render_widget(Clear, area);

    let items: Vec<ListItem> = app
        .picker
        .matches
        .iter()
        .map(|skill| {
            ListItem::new(Line::from(vec![
                Span::styled(format!("{:<18}", skill.name), theme::accent_bold()),
                Span::styled(skill.description.clone(), theme::muted()),
            ]))
        })
        .collect();
    let list = List::new(items)
        .block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(theme::border_focused())
                .style(Style::default().bg(theme::ELEVATED))
                .title(Span::styled(" / skills ", theme::accent_bold()))
                .title_bottom(Line::from(Span::styled(
                    " ↑↓ move · Tab/Enter select · Esc close ",
                    theme::muted(),
                ))),
        )
        .highlight_style(Style::default().fg(theme::BG).bg(theme::ACCENT))
        .highlight_symbol("▸ ");
    let mut state = ListState::default();
    if !app.picker.matches.is_empty() {
        state.select(Some(
            app.picker
                .selected
                .min(app.picker.matches.len().saturating_sub(1)),
        ));
    }
    frame.render_stateful_widget(list, area, &mut state);
}

#[derive(Debug, Clone)]
struct RenderedRow {
    text: String,
    spans: Vec<Span<'static>>,
}

fn blank_row() -> RenderedRow {
    RenderedRow {
        text: String::new(),
        spans: Vec::new(),
    }
}

fn plain_row(text: impl Into<String>, style: Style) -> RenderedRow {
    let text = text.into();
    RenderedRow {
        spans: vec![Span::styled(text.clone(), style)],
        text,
    }
}

fn append_block_rows(rows: &mut Vec<RenderedRow>, kind: BlockKind, body: &str, width: usize) {
    let (header, header_style, body_style) = match kind {
        BlockKind::Welcome => ("✦ brokk", theme::accent_bold(), theme::text()),
        BlockKind::User => ("▸ you", theme::accent_bold(), theme::accent()),
        BlockKind::Assistant => ("◆ brokk", theme::accent_bold(), theme::text()),
        BlockKind::Tool => (
            "⌘ bash",
            theme::accent_bold(),
            Style::default().fg(theme::ACCENT_DIM),
        ),
        BlockKind::Error => (
            "✖ error",
            theme::error().add_modifier(Modifier::BOLD),
            theme::error(),
        ),
        BlockKind::Notice => (
            "• notice",
            theme::warn().add_modifier(Modifier::BOLD),
            theme::warn(),
        ),
        BlockKind::Skill => (
            "✦ skill",
            theme::context().add_modifier(Modifier::BOLD),
            theme::context(),
        ),
    };
    rows.push(plain_row(header, header_style));

    if kind == BlockKind::Assistant {
        for line in markdown::render(body, body_style) {
            for wrapped in wrap_line_spans(&line, width) {
                let text = wrapped
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>();
                rows.push(RenderedRow {
                    text,
                    spans: wrapped,
                });
            }
        }
    } else {
        for line in body.split('\n') {
            for wrapped in wrap_text(line, width) {
                rows.push(plain_row(wrapped, body_style));
            }
        }
    }
    rows.push(blank_row());
}

fn build_transcript_rows(tab: &AgentTab, width: usize) -> Vec<RenderedRow> {
    let mut rows = Vec::new();
    for block in &tab.blocks {
        append_block_rows(&mut rows, block.kind, &block.body, width);
    }
    if let Some(streaming) = &tab.streaming {
        append_block_rows(&mut rows, BlockKind::Assistant, streaming, width);
    }
    if rows.is_empty() {
        rows.push(blank_row());
    }
    rows
}

/// Wraps a styled markdown line to `width` columns, preserving span styles.
fn wrap_line_spans(line: &Line<'static>, width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut current_width = 0usize;

    for span in &line.spans {
        let mut buffer = String::new();
        for ch in span.content.chars() {
            let ch_width = ch.width().unwrap_or(0);
            if current_width > 0 && current_width + ch_width > width {
                if !buffer.is_empty() {
                    current.push(Span::styled(std::mem::take(&mut buffer), span.style));
                }
                rows.push(std::mem::take(&mut current));
                current_width = 0;
            }
            buffer.push(ch);
            current_width += ch_width;
        }
        if !buffer.is_empty() {
            current.push(Span::styled(buffer, span.style));
        }
    }

    if !current.is_empty() || rows.is_empty() {
        rows.push(current);
    }
    rows
}

fn styled_transcript_row(row: &RenderedRow, index: usize, selection: &Selection) -> Line<'static> {
    if row.text.is_empty() || selection.is_empty() {
        return Line::from(row.spans.clone());
    }

    let mut spans = Vec::new();
    let mut col = 0usize;
    for span in &row.spans {
        let mut buffer = String::new();
        let mut run_selected: Option<bool> = None;
        for ch in span.content.chars() {
            let ch_width = ch.width().unwrap_or(0);
            let selected = selection.contains(index, col)
                || (ch_width > 1 && selection.contains(index, col.saturating_add(1)));
            if let Some(previous) = run_selected {
                if previous != selected {
                    let style = if previous {
                        run_style(true, span.style)
                    } else {
                        span.style
                    };
                    spans.push(Span::styled(std::mem::take(&mut buffer), style));
                }
            }
            run_selected = Some(selected);
            buffer.push(ch);
            col += ch_width;
        }
        if !buffer.is_empty() {
            let style = if run_selected == Some(true) {
                run_style(true, span.style)
            } else {
                span.style
            };
            spans.push(Span::styled(buffer, style));
        }
    }
    Line::from(spans)
}

fn run_style(selected: bool, base: Style) -> Style {
    if selected {
        Style::default().fg(theme::BG).bg(theme::ACCENT)
    } else {
        base
    }
}

/// Formats one tool block body from a start command and the finished outcome.
fn tool_block_body(command: &str, outcome: &crate::bash::BashOutcome) -> String {
    let (icon, status) = if outcome.interrupted {
        ("✖", "interrupted".to_string())
    } else if outcome.timed_out {
        ("✖", "timed out".to_string())
    } else {
        match outcome.exit_code {
            Some(0) => ("✓", "exit 0".to_string()),
            Some(code) => ("✖", format!("exit {code}")),
            None => match outcome.signal {
                Some(signal) => ("✖", format!("signal {signal}")),
                None => ("✖", "finished".to_string()),
            },
        }
    };

    let mut body = format!(
        "$ {command}\n  {icon} {status} · {} bytes · {} lines",
        outcome.bytes, outcome.lines
    );

    if outcome.inline {
        if let Some((_, content)) = outcome.output.split_once("\n\n") {
            let all: Vec<&str> = content.lines().collect();
            let total = all.len();
            for line in all.iter().take(12) {
                body.push_str("\n  ");
                body.push_str(line);
            }
            if total > 12 {
                body.push_str(&format!("\n  … {} more lines", total - 12));
            }
        } else if outcome.output.starts_with("error:") {
            body.push_str("\n  ");
            body.push_str(&outcome.output);
        }
    } else if let Some(path) = &outcome.path {
        body.push_str(&format!("\n  → {}", path.display()));
    }

    const MAX_CHARS: usize = 1800;
    if body.chars().count() > MAX_CHARS {
        body = body.chars().take(MAX_CHARS).collect();
        body.push('…');
    }
    body
}

/// Parses `/<name> trailing text` into the name and trailing arguments.
///
/// Returns `None` for anything that does not start with a non-empty skill name
/// at the first character; such text is sent as a normal message.
pub fn parse_skill_command(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix('/')?;
    let (name, args) = match rest.find(char::is_whitespace) {
        Some(index) => (&rest[..index], rest[index..].trim_start()),
        None => (rest, ""),
    };
    if name.is_empty() {
        return None;
    }
    Some((name, args))
}

/// A self-describing transcript block for a skill invocation.
fn skill_block_body(skill: &Skill) -> String {
    let mut body = format!(
        "{}  [{}]\n{}\n{}\n{} bytes",
        skill.name,
        skill.source.as_str(),
        skill.description,
        skill.dir.display(),
        skill.bytes
    );
    if skill.bytes > MAX_BODY_BYTES as u64 {
        body.push_str("\nbody truncated to 32 KiB in context");
    }
    body
}

/// Wraps one logical line to `width` display columns, preserving words where
/// possible and splitting overlong words.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if text.is_empty() {
        return vec![String::new()];
    }

    let mut out = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;

    for word in text.split(' ') {
        let word_width = word.width();
        if current_width > 0 && current_width + 1 + word_width > width {
            out.push(std::mem::take(&mut current));
            current_width = 0;
        }
        if current_width > 0 {
            current.push(' ');
            current_width += 1;
        }
        if word_width <= width {
            current.push_str(word);
            current_width += word_width;
        } else {
            for ch in word.chars() {
                let ch_width = ch.width().unwrap_or(0);
                if current_width > 0 && current_width + ch_width > width {
                    out.push(std::mem::take(&mut current));
                    current_width = 0;
                }
                current.push(ch);
                current_width += ch_width;
            }
        }
    }
    if !current.is_empty() || out.is_empty() {
        out.push(current);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyEventKind, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;

    fn fixed_deps() -> TuiDeps {
        let root = std::env::temp_dir().join("brokk-tui-tests");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let session = crate::session::Session::create_in(&root.join("sessions")).unwrap();
        let config = Config::default();
        let sandbox = crate::sandbox::Sandbox::with_brokk_exe(
            &config,
            &workspace,
            session.dir(),
            crate::sandbox::Posture::Unsafe,
            &std::env::current_exe().unwrap(),
        )
        .unwrap();
        let provider_factory: ProviderFactory =
            Arc::new(|_| Err(anyhow::anyhow!("no provider in TUI tests")));
        let skills = Arc::new(RwLock::new(SkillLoader::with_roots(
            root.join("user-skills"),
            workspace.join(".agents/skills"),
        )));
        TuiDeps {
            config: Arc::new(RwLock::new(config)),
            session,
            workspace,
            sandbox_posture: "bubblewrap".to_string(),
            provider_factory,
            sandbox: Arc::new(sandbox),
            system_prompt: "You are Brokk.".to_string(),
            skills,
        }
    }

    fn sample_app() -> App {
        let mut app = App::new(fixed_deps(), None);
        // Keep snapshots deterministic: a real session has a time-ordered id
        // and a temp path, so pin the displayed values.
        app.trust.session_id = "018f0a2c-1234-7abc-9def-0123456789ab".to_string();
        app.trust.session_dir = PathBuf::from("/run/brokk/018f0a2c");
        app.trust.git_branch = "main".to_string();
        app
    }

    fn app_with_fixture_skill() -> App {
        let root = tempfile::tempdir().unwrap().keep();
        let workspace = root.join("workspace");
        let deploy = workspace.join(".agents/skills/deploy");
        std::fs::create_dir_all(&deploy).unwrap();
        std::fs::write(
            deploy.join(crate::skills::SKILL_FILE),
            "---\nname: deploy\ndescription: Deploy the app to staging\n---\n\nRun scripts/deploy.sh\n",
        )
        .unwrap();
        let session = crate::session::Session::create_in(&root.join("sessions")).unwrap();
        let config = Config::default();
        let sandbox = crate::sandbox::Sandbox::with_brokk_exe(
            &config,
            &workspace,
            session.dir(),
            crate::sandbox::Posture::Unsafe,
            &std::env::current_exe().unwrap(),
        )
        .unwrap();
        let loader =
            SkillLoader::with_roots(root.join("user-skills"), workspace.join(".agents/skills"));
        let provider_factory: ProviderFactory =
            Arc::new(|_| Err(anyhow::anyhow!("no provider in TUI tests")));
        App::new(
            TuiDeps {
                config: Arc::new(RwLock::new(config)),
                session,
                workspace,
                sandbox_posture: "bubblewrap".to_string(),
                provider_factory,
                sandbox: Arc::new(sandbox),
                system_prompt: "You are Brokk.".to_string(),
                skills: Arc::new(RwLock::new(loader)),
            },
            None,
        )
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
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

    fn draw(app: &mut App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render(frame, app);
            })
            .unwrap();
        buffer_text(terminal.backend().buffer())
    }

    #[test]
    fn layout_keeps_the_trust_rail_on_wide_terminals() {
        let areas = layout(Rect::new(0, 0, 120, 40), 2);
        assert!(areas.trust.width >= 24);
        assert!(areas.main.width >= 40);
        assert_eq!(areas.main.x + areas.main.width + 2, areas.trust.x);
    }

    #[test]
    fn layout_collapses_the_trust_rail_on_narrow_terminals() {
        let areas = layout(Rect::new(0, 0, 50, 20), 2);
        assert_eq!(areas.trust.width, 0);
        assert_eq!(areas.main.width, 50);
    }

    #[test]
    fn tiny_terminals_do_not_panic_and_render_something() {
        for (w, h) in [(1, 1), (10, 3), (20, 5), (40, 8)] {
            let mut app = sample_app();
            let text = draw(&mut app, w, h);
            assert_eq!(text.lines().count(), h as usize);
        }
    }

    #[test]
    fn enter_appends_a_user_message_and_clears_the_composer() {
        let mut app = sample_app();
        let _ = draw(&mut app, 100, 30);
        for ch in "list the files".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(action, AppAction::Submit("list the files".to_string()));
        assert!(app.composer.is_empty());
        let last = app.tabs[0].blocks.last().unwrap();
        assert_eq!(last.kind, BlockKind::User);
        assert_eq!(last.body, "list the files");
    }

    #[test]
    fn slash_opens_the_picker_and_enter_completes_the_skill_name() {
        let mut app = app_with_fixture_skill();

        assert_eq!(
            app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE)),
            AppAction::None
        );
        assert!(app.picker.open);
        assert_eq!(app.picker.matches.len(), 1);

        app.handle_key(key(KeyCode::Char('d'), KeyModifiers::NONE));
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert!(!app.picker.open);
        assert_eq!(app.composer.text(), "/deploy ");
    }

    #[test]
    fn unknown_slash_error_keeps_the_typed_text_and_sends_nothing() {
        let mut app = app_with_fixture_skill();

        app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
        for ch in "zzz".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(action, AppAction::None);
        assert!(!app.picker.open);
        assert_eq!(app.composer.text(), "/zzz");
        assert!(app.tabs[0]
            .blocks
            .iter()
            .any(|block| block.kind == BlockKind::Error
                && block.body.contains("unknown skill: /zzz")));
        assert!(app.tabs[0]
            .blocks
            .iter()
            .all(|block| block.kind != BlockKind::User));
    }

    #[test]
    fn slash_with_trailing_text_builds_an_invocation() {
        let mut app = app_with_fixture_skill();
        app.handle_paste("/deploy fix staging");

        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        let AppAction::InvokeSkill { skill, args } = action else {
            panic!("expected an invocation, got {action:?}");
        };
        assert_eq!(skill.name, "deploy");
        assert_eq!(args, "fix staging");
        assert!(app.composer.is_empty());
    }

    #[tokio::test]
    async fn invocation_records_the_event_injects_the_body_and_starts_a_turn() {
        let mut app = app_with_fixture_skill();
        let (tx, _rx) = mpsc::unbounded_channel();
        app.handle_paste("/deploy fix staging");
        let AppAction::InvokeSkill { skill, args } =
            app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE))
        else {
            panic!("expected an invocation");
        };

        app.invoke_skill(skill, args, &tx).unwrap();

        let transcript = std::fs::read_to_string(app.deps.session.transcript_path()).unwrap();
        assert!(
            transcript.contains("\"type\":\"skill_invoked\""),
            "{transcript}"
        );
        assert!(transcript.contains("\"name\":\"deploy\""), "{transcript}");
        assert!(
            transcript.contains("\"source\":\"workspace\""),
            "{transcript}"
        );
        assert_eq!(app.trust.skills, vec![("deploy".to_string(), 'W')]);

        let blocks = &app.tabs[0].blocks;
        assert!(blocks.iter().any(|block| block.kind == BlockKind::Skill
            && block.body.contains("Deploy the app to staging")
            && block.body.contains("workspace")));
        assert!(blocks
            .iter()
            .any(|block| block.kind == BlockKind::User && block.body == "fix staging"));

        let history = app.tabs[0].runtime.as_ref().unwrap().history();
        assert_eq!(history[0].role, crate::provider::Role::User);
        assert!(history[0].content.contains("[skill: deploy]"));
        assert!(history[0].content.contains("Run scripts/deploy.sh"));
    }

    #[test]
    fn parse_skill_command_splits_name_and_trailing_arguments() {
        assert_eq!(
            parse_skill_command("/deploy fix staging"),
            Some(("deploy", "fix staging"))
        );
        assert_eq!(parse_skill_command("/deploy"), Some(("deploy", "")));
        assert_eq!(parse_skill_command("deploy"), None);
        assert_eq!(parse_skill_command("/"), None);
        assert_eq!(parse_skill_command("/ deploy"), None);
    }

    #[test]
    fn ctrl_c_quits() {
        let mut app = sample_app();
        let action = app.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(action, AppAction::Quit);
        assert!(app.quit);
    }

    #[test]
    fn tab_click_hitboxes_switch_the_active_tab() {
        let mut app = sample_app();
        let mut tab = AgentTab::new("researcher", "subagent");
        tab.blocks.push(TranscriptBlock {
            kind: BlockKind::Notice,
            body: "looking around".to_string(),
        });
        app.tabs.push(tab);
        let _ = draw(&mut app, 120, 40);

        let target = app.tab_hitboxes[1].0;
        let mouse = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: target.x + 1,
            row: target.y,
            modifiers: KeyModifiers::NONE,
        };
        let action = app.handle_mouse(mouse);

        assert_eq!(action, AppAction::None);
        assert_eq!(app.active_tab, 1);
        assert_eq!(app.active().name, "researcher");
    }

    #[test]
    fn drag_select_copies_the_rendered_rows() {
        let mut app = sample_app();
        let _ = draw(&mut app, 120, 40);
        let inner = app.layout.main_inner;
        let target_row = inner.y + 1;
        let start = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: inner.x,
            row: target_row,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(start);
        let drag = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: inner.x + 8,
            row: target_row,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(drag);
        let up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: inner.x + 8,
            row: target_row,
            modifiers: KeyModifiers::NONE,
        };

        let action = app.handle_mouse(up);

        let AppAction::Copy(text) = action else {
            panic!("expected a copy action, got {action:?}");
        };
        let expected: String = app.rendered_rows[1].chars().take(8).collect();
        assert_eq!(text, expected);
        assert!(app.status.as_ref().unwrap().text.contains("copied"));
    }

    #[test]
    fn page_keys_scroll_the_transcript() {
        let mut app = sample_app();
        let _ = draw(&mut app, 100, 24);
        app.tabs[0].blocks.push(TranscriptBlock {
            kind: BlockKind::Tool,
            body: (0..60)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
        });
        let _ = draw(&mut app, 100, 24);
        assert_eq!(app.scroll, 0);

        app.handle_key(key(KeyCode::PageDown, KeyModifiers::NONE));
        assert!(app.scroll > 0);
        let scrolled = app.scroll;
        app.handle_key(key(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(app.scroll, 0);
        app.handle_key(key(KeyCode::End, KeyModifiers::NONE));
        let _ = draw(&mut app, 100, 24);
        assert!(app.scroll >= scrolled);
    }

    #[test]
    fn wrap_text_splits_at_words_and_overlong_words() {
        assert_eq!(wrap_text("hello world", 7), vec!["hello", "world"]);
        assert_eq!(wrap_text("abcdef", 3), vec!["abc", "def"]);
        assert_eq!(wrap_text("", 10), vec![""]);
    }

    fn tool_outcome() -> crate::bash::BashOutcome {
        crate::bash::BashOutcome {
            exit_code: Some(0),
            signal: None,
            output: "exit code: 0\n\nhello\n".to_string(),
            inline: true,
            path: Some(PathBuf::from("/tmp/session/output/0.log")),
            bytes: 6,
            lines: 1,
            truncated: false,
            timed_out: false,
            interrupted: false,
        }
    }

    #[test]
    fn agent_events_update_blocks_and_live_trust_metrics() {
        let mut app = sample_app();
        let _ = draw(&mut app, 120, 40);

        app.apply_agent_event(
            0,
            AgentEvent::Usage(crate::provider::Usage {
                input_tokens: 1_000,
                output_tokens: 200,
                cached_tokens: Some(250),
            }),
        );
        app.apply_agent_event(0, AgentEvent::TextDelta("# Heading\n\nbody".to_string()));
        assert_eq!(app.tabs[0].streaming.as_deref(), Some("# Heading\n\nbody"));

        app.apply_agent_event(
            0,
            AgentEvent::AssistantComplete("# Heading\n\nbody".to_string()),
        );
        assert!(app.tabs[0].streaming.is_none());
        assert_eq!(
            app.tabs[0].blocks.last().unwrap().kind,
            BlockKind::Assistant
        );

        app.apply_agent_event(
            0,
            AgentEvent::ToolCallStarted {
                call_id: "c1".to_string(),
                command: "echo hello".to_string(),
                timeout_secs: 120,
            },
        );
        app.apply_agent_event(
            0,
            AgentEvent::ToolCallFinished {
                call_id: "c1".to_string(),
                outcome: tool_outcome(),
            },
        );
        let tool = app.tabs[0]
            .blocks
            .iter()
            .find(|block| block.kind == BlockKind::Tool)
            .unwrap();
        assert!(tool.body.contains("echo hello"), "{}", tool.body);
        assert!(tool.body.contains('✓'), "{}", tool.body);
        assert!(tool.body.contains("hello"), "{}", tool.body);

        app.apply_agent_event(0, AgentEvent::Error("network down".to_string()));
        app.apply_agent_event(0, AgentEvent::Notice("interrupted".to_string()));
        app.apply_agent_event(0, AgentEvent::Done);

        assert_eq!(app.trust.tokens_in, 1_000);
        assert_eq!(app.trust.tokens_out, 200);
        assert_eq!(app.trust.cached_tokens, Some(250));
        assert_eq!(app.trust.context_used, 1_200);
        assert_eq!(app.trust.cache_line(), "25.0%");
        assert!(app.tabs[0]
            .blocks
            .iter()
            .any(|block| block.kind == BlockKind::Error && block.body.contains("network down")));
        assert!(app.tabs[0]
            .blocks
            .iter()
            .any(|block| block.kind == BlockKind::Notice && block.body == "interrupted"));
        assert!(app.tabs[0].cancel.is_none());
    }

    #[test]
    fn streaming_assistant_text_renders_as_markdown_with_code() {
        let mut app = sample_app();
        let _ = draw(&mut app, 120, 40);
        app.apply_agent_event(
            0,
            AgentEvent::TextDelta("```rust\nfn main() {}\n```\n".to_string()),
        );

        let text = draw(&mut app, 120, 40);

        assert!(text.contains("fn main"), "{text}");
    }

    #[test]
    fn errors_render_as_a_distinct_red_block_and_status() {
        let mut app = sample_app();
        let _ = draw(&mut app, 120, 40);
        app.apply_agent_event(0, AgentEvent::Error("provider exploded".to_string()));

        let text = draw(&mut app, 120, 40);

        assert!(text.contains("provider exploded"), "{text}");
        assert!(text.contains("error"), "{text}");
        assert!(app
            .status
            .as_ref()
            .unwrap()
            .text
            .contains("provider exploded"));
    }

    #[test]
    fn esc_cancels_the_running_turn_and_is_a_noop_when_idle() {
        let mut app = sample_app();
        assert_eq!(
            app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE)),
            AppAction::None
        );

        let cancel = CancellationToken::new();
        app.tabs[0].cancel = Some(cancel.clone());
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

        assert!(cancel.is_cancelled());
        assert!(app.status.as_ref().unwrap().text.contains("interrupt"));
    }

    #[test]
    fn submitting_while_busy_keeps_the_composer_text() {
        let mut app = sample_app();
        app.tabs[0].cancel = Some(CancellationToken::new());
        for ch in "do not lose me".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }

        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(action, AppAction::None);
        assert_eq!(app.composer.text(), "do not lose me");
        assert!(app.status.as_ref().unwrap().text.contains("busy"));
    }

    #[test]
    fn markdown_line_wrapping_preserves_span_text() {
        let line = Line::from(vec![
            Span::styled("hello ", Style::default()),
            Span::styled("world", Style::default()),
        ]);
        let rows = wrap_line_spans(&line, 6);
        let joined: Vec<String> = rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert_eq!(joined, vec!["hello ", "world"]);
    }

    #[test]
    fn frame_80x24_snapshot() {
        let mut app = sample_app();
        let text = draw(&mut app, 80, 24);
        insta::assert_snapshot!("frame_80x24", text);
    }

    #[test]
    fn frame_120x40_snapshot() {
        let mut app = sample_app();
        let text = draw(&mut app, 120, 40);
        insta::assert_snapshot!("frame_120x40", text);
    }

    #[test]
    fn frame_180x50_snapshot() {
        let mut app = sample_app();
        let text = draw(&mut app, 180, 50);
        insta::assert_snapshot!("frame_180x50", text);
    }

    #[test]
    fn key_event_release_is_ignored() {
        let mut app = sample_app();
        let event = KeyEvent {
            code: KeyCode::Char('x'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: crossterm::event::KeyEventState::NONE,
        };
        assert_eq!(app.handle_key(event), AppAction::None);
        assert_eq!(app.composer.text(), "");
    }
}
