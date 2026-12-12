//! Terminal UI shell (ticket #4): top rail, main window, trust rail, composer,
//! and terminal ownership.
//!
//! Later tickets extend this module with the trust panel (#9), composer
//! autocomplete/skill picker (#9), settings (#14), markdown/streaming polish
//! (#15/#17), and the agent loop integration (#8). The seams those tickets
//! need are deliberately small:
//!
//! - [`TuiDeps`] is the only constructor input; add fields additively.
//! - [`App::handle_key`], [`App::handle_mouse`], and [`App::handle_paste`]
//!   turn terminal input into state changes and return copy requests.
//! - [`render`] is a pure function of `&mut App` and a [`ratatui::Frame`], so
//!   frame snapshots use `TestBackend` without a real terminal.

pub mod autocomplete;
pub mod composer;
pub mod markdown;
pub mod selection;
pub mod settings;
pub mod terminal;
pub mod theme;
pub mod trust_panel;

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::{Frame, Terminal};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::config::Config;
use crate::tui::composer::{Composer, ComposerAction};
use crate::tui::selection::{selected_text, Position, Selection};
use crate::tui::terminal::TerminalGuard;
use crate::tui::trust_panel::{Face, TrustInfo};

/// Everything the TUI needs from the rest of the program.
///
/// Ticket #4 ships the shell before the provider, sandbox, and skill types are
/// wired in. Later tickets extend this struct additively:
/// `provider: Arc<dyn Provider>` (#7/#16), `sandbox: Arc<Sandbox>` (#5), and
/// `skills: SkillLoader` (#11).
pub struct TuiDeps {
    /// Shared configuration (settings edits land in ticket #14).
    pub config: Arc<RwLock<Config>>,
    /// This run's session (id + temp directory).
    pub session: crate::session::Session,
    /// Workspace directory the session was launched from.
    pub workspace: PathBuf,
    /// Sandbox posture string: `bubblewrap` or `unsafe`.
    pub sandbox_posture: String,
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
    /// Non-fatal error block.
    Error,
    /// Notice/status event.
    Notice,
}

/// One transcript block in an agent tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptBlock {
    /// Block kind, controlling the header and color.
    pub kind: BlockKind,
    /// Body text (plain; markdown rendering arrives in #15).
    pub body: String,
}

/// One agent tab in the top rail.
#[derive(Debug, Clone)]
pub struct AgentTab {
    /// Agent name (`main` for the orchestrator).
    pub name: String,
    /// Short role description shown next to the tab.
    pub role: String,
    /// Transcript blocks for this agent.
    pub blocks: Vec<TranscriptBlock>,
}

impl AgentTab {
    /// Creates the main orchestrator tab with its welcome placeholder.
    pub fn main(workspace: &std::path::Path, posture: &str) -> Self {
        let body = format!(
            "Brokk is ready.\n\
             \n\
             This shell already owns the terminal, the brand palette, and the copy pipeline.\n\
             The agent loop, streaming, and interrupts arrive with ticket #8 — for now Enter\n\
             appends a user message to this tab and clears the composer.\n\
             \n\
             workspace   {}\n\
             posture     {}\n\
             \n\
             Try it: type a message, press Enter. Shift+Enter adds a newline. Drag across\n\
             these rows to copy them with OSC 52.",
            workspace.display(),
            posture
        );
        Self {
            name: "main".to_string(),
            role: "main orchestrator".to_string(),
            blocks: vec![TranscriptBlock {
                kind: BlockKind::Welcome,
                body,
            }],
        }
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
            trust,
            face,
            selection: Selection::default(),
            scroll: 0,
            rendered_rows: Vec::new(),
            layout: LayoutAreas::default(),
            tab_hitboxes: Vec::new(),
            status: None,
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

    /// Removes expired status hints.
    pub fn tick(&mut self) {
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
                self.set_status(
                    "Esc is reserved for interrupting the turn (#8)",
                    Duration::from_secs(2),
                );
                return AppAction::None;
            }
            _ => {}
        }

        match self.composer.handle_key(key) {
            ComposerAction::Handled => AppAction::None,
            ComposerAction::Submit(text) => {
                if !text.trim().is_empty() {
                    self.tabs[self.active_tab].blocks.push(TranscriptBlock {
                        kind: BlockKind::User,
                        body: text,
                    });
                    self.scroll_to_end();
                }
                AppAction::None
            }
        }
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
    let result = event_loop(&mut terminal, &mut app).await;
    guard.restore();
    result
}

async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> anyhow::Result<()> {
    loop {
        terminal.draw(|frame| {
            render(frame, app);
        })?;
        if app.quit {
            break;
        }

        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Key(key) => {
                    if let AppAction::Copy(text) = app.handle_key(key) {
                        write_clipboard(&text)?;
                    }
                }
                Event::Mouse(mouse) => {
                    if let AppAction::Copy(text) = app.handle_mouse(mouse) {
                        write_clipboard(&text)?;
                    }
                }
                Event::Paste(text) => app.handle_paste(&text),
                Event::Resize(_, _) => {}
                _ => {}
            }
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

#[derive(Debug, Clone)]
struct RenderedRow {
    text: String,
    style: Style,
}

fn blank_row() -> RenderedRow {
    RenderedRow {
        text: String::new(),
        style: theme::text(),
    }
}

fn build_transcript_rows(tab: &AgentTab, width: usize) -> Vec<RenderedRow> {
    let mut rows = Vec::new();
    for block in &tab.blocks {
        let (header, header_style, body_style) = match block.kind {
            BlockKind::Welcome => ("✦ brokk", theme::accent_bold(), theme::text()),
            BlockKind::User => ("▸ you", theme::accent_bold(), theme::accent()),
            BlockKind::Assistant => ("◆ brokk", theme::accent_bold(), theme::text()),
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
        };
        rows.push(RenderedRow {
            text: header.to_string(),
            style: header_style,
        });
        for line in block.body.split('\n') {
            for wrapped in wrap_text(line, width) {
                rows.push(RenderedRow {
                    text: wrapped,
                    style: body_style,
                });
            }
        }
        rows.push(blank_row());
    }
    if rows.is_empty() {
        rows.push(blank_row());
    }
    rows
}

fn styled_transcript_row(row: &RenderedRow, index: usize, selection: &Selection) -> Line<'static> {
    if row.text.is_empty() || selection.is_empty() {
        return Line::from(Span::styled(row.text.clone(), row.style));
    }

    let mut spans = Vec::new();
    let mut buffer = String::new();
    let mut selected_run = false;
    let mut col = 0usize;
    let mut started = false;
    for ch in row.text.chars() {
        let width = ch.width().unwrap_or(0);
        let selected = selection.contains(index, col)
            || (width > 1 && selection.contains(index, col.saturating_add(1)));
        if started && selected != selected_run {
            spans.push(Span::styled(
                buffer.clone(),
                run_style(selected_run, row.style),
            ));
            buffer.clear();
        }
        started = true;
        selected_run = selected;
        buffer.push(ch);
        col += width;
    }
    if !buffer.is_empty() {
        spans.push(Span::styled(buffer, run_style(selected_run, row.style)));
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
        let session =
            crate::session::Session::create_in(&std::env::temp_dir().join("brokk-tui-tests"))
                .unwrap();
        TuiDeps {
            config: Arc::new(RwLock::new(Config::default())),
            session,
            workspace: PathBuf::from("/home/brokk/workspace"),
            sandbox_posture: "bubblewrap".to_string(),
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

        assert_eq!(action, AppAction::None);
        assert!(app.composer.is_empty());
        let last = app.tabs[0].blocks.last().unwrap();
        assert_eq!(last.kind, BlockKind::User);
        assert_eq!(last.body, "list the files");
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
        app.tabs.push(AgentTab {
            name: "researcher".to_string(),
            role: "subagent".to_string(),
            blocks: vec![TranscriptBlock {
                kind: BlockKind::Notice,
                body: "looking around".to_string(),
            }],
        });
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
            kind: BlockKind::Assistant,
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
