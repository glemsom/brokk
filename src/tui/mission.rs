//! Mission control overlay and agent toasts.
//!
//! Pressing `F3` opens a centered overlay listing every agent tab (`main` and
//! all subagents) as a card. Cards are built from the *same* per-tab state the
//! top rail and the trust panel render: [`AgentTab::status`], the tab's turn
//! count and cap, tokens, and elapsed time. There is deliberately no second
//! counter that could drift from the rail.
//!
//! The rail is an inspector for the active tab. Each mission-control card
//! shows that tab's own values; switching to a card makes the rail show the
//! same values.
//!
//! Every non-main card carries a clickable close affordance. `x`/`Delete`
//! closes the selected subagent, `X` closes every finished subagent, and the
//! main tab is always protected.
//!
//! Subagent completion/failure raises a toast. The stack is capped at
//! [`MAX_TOASTS`], auto-dismisses after [`TOAST_TTL`], pauses while hovered,
//! and a click focuses the toast's tab and dismisses that toast. Toasts are
//! rendered inside the main/transcript area only, so they can never cover the
//! composer. Both the clock and the TTL are injectable for tests.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::tui::theme;
use crate::tui::transcript::{Hitbox, HitboxAction, PRIORITY_OVERLAY};

use super::{AgentTab, App, AppAction, BlockKind};

/// Maximum number of toasts visible at once. Older toasts are dropped first.
pub const MAX_TOASTS: usize = 3;

/// Default auto-dismiss delay for one toast.
pub const TOAST_TTL: Duration = Duration::from_secs(5);

/// Rows per mission-control card.
const CARD_HEIGHT: u16 = 3;

/// Preferred mission-control card width, clamped to the frame.
const OVERLAY_MAX_WIDTH: u16 = 76;

/// Preferred toast width, clamped to the main area.
const TOAST_MAX_WIDTH: u16 = 38;

/// Mission-control overlay state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MissionControl {
    pub open: bool,
    /// Index into the tab list (which is also the card order).
    pub selected: usize,
}

impl MissionControl {
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the overlay, preselecting the active tab.
    pub fn open(&mut self, tab_count: usize, active_tab: usize) {
        self.open = tab_count > 0;
        self.selected = active_tab.min(tab_count.saturating_sub(1));
    }

    /// Closes the overlay.
    pub fn close(&mut self) {
        self.open = false;
        self.selected = 0;
    }

    /// Moves the selection by `delta`, clamping at both ends.
    pub fn move_selection(&mut self, delta: isize, tab_count: usize) {
        if tab_count == 0 {
            self.selected = 0;
            return;
        }
        let next = self.selected as isize + delta;
        self.selected = next.clamp(0, tab_count as isize - 1) as usize;
    }

    /// The selected tab index, or `None` for an empty tab list.
    pub fn selected_tab(&self, tab_count: usize) -> Option<usize> {
        (self.selected < tab_count).then_some(self.selected)
    }
}

/// One card's display values, derived from the rail/trust state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissionCard {
    /// Stable tab identity the card activates.
    pub tab_id: super::TabId,
    /// Agent name (`main` for the orchestrator).
    pub name: String,
    /// Short role shown next to the tab name.
    pub role: String,
    /// Status label, identical to [`TabStatus::label`](super::TabStatus::label).
    pub status: String,
    pub status_style: Style,
    /// Runtime agent turns as `used / cap`.
    pub turns: String,
    pub tokens_in: String,
    pub tokens_out: String,
    /// This tab's measured elapsed time, or `—` before usage arrives.
    pub elapsed: String,
    /// First line of the tab's most recent transcript block.
    pub activity: String,
    /// Whether this card offers a close affordance (the main tab never does).
    pub closable: bool,
}

/// Builds one card per agent tab from each tab's own metrics.
pub fn cards(tabs: &[AgentTab]) -> Vec<MissionCard> {
    tabs.iter()
        .map(|tab| {
            // Prefer the live runtime counter once it exists; fall back to the
            // tab's last reported event before a turn has started.
            // Prefer the live runtime counter once it exists; fall back to the
            // tab's last reported event before a turn has started.
            let snapshot = tab.transcript_snapshot();
            let telemetry = snapshot
                .telemetry()
                .clone()
                .with_runtime_turns(snapshot.runtime().map(|runtime| runtime.turns_used()));
            MissionCard {
                tab_id: tab.id,
                name: snapshot.name.to_string(),
                role: snapshot.role.to_string(),
                status: snapshot.status.label().to_string(),
                status_style: snapshot.status.style(),
                turns: telemetry.turns_ratio(),
                tokens_in: telemetry.tokens_in_line(),
                tokens_out: telemetry.tokens_out_line(),
                elapsed: telemetry.elapsed_line(),
                activity: snapshot
                    .activity_line()
                    .map(str::to_string)
                    .unwrap_or_else(|| "no activity yet".to_string()),
                closable: !snapshot.is_main(),
            }
        })
        .collect()
}

/// The centered mission-control card rectangle.
pub fn overlay_area(area: Rect, tab_count: usize) -> Option<Rect> {
    if tab_count == 0 || area.width < 32 || area.height < 6 {
        return None;
    }
    let width = area.width.saturating_sub(4).min(OVERLAY_MAX_WIDTH);
    let wanted = 2 + tab_count as u16 * CARD_HEIGHT;
    let height = wanted.min(area.height.saturating_sub(2)).max(5);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Some(Rect::new(x, y, width, height))
}

/// Screen-space rectangles drawn by mission control for the current frame.
#[derive(Debug, Default)]
pub struct MissionRects {
    /// One card rectangle per visible card, paired with its stable tab id.
    pub cards: Vec<(Rect, super::TabId)>,
    /// One close-affordance rectangle per closable card.
    pub close_rects: Vec<(Rect, super::TabId)>,
}

/// Draws mission control and returns the card and close-affordance rectangles,
/// each paired with the stable tab identity it targets.
pub fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    mission: &MissionControl,
    cards: &[MissionCard],
    selection: Style,
) -> MissionRects {
    let Some(overlay) = overlay_area(area, cards.len()) else {
        return MissionRects::default();
    };
    frame.render_widget(Clear, overlay);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border())
        .style(theme::elevated())
        .title(Line::from(vec![
            Span::styled(" ⚑ mission control ", theme::accent_bold()),
            Span::styled(format!("· {} agents ", cards.len()), theme::muted()),
        ]))
        .title_bottom(Line::from(Span::styled(
            " ↑↓ select · Enter focus · x/Delete/× close · X close finished · Esc ",
            theme::muted(),
        )));
    let inner = block.inner(overlay);
    frame.render_widget(block, overlay);

    if inner.width == 0 || inner.height == 0 {
        return MissionRects::default();
    }

    let width = inner.width as usize;
    let mut rects = MissionRects::default();
    let mut y = inner.y;
    for (index, card) in cards.iter().enumerate() {
        if y.saturating_add(CARD_HEIGHT) > inner.bottom() {
            break;
        }
        let rect = Rect::new(inner.x, y, inner.width, CARD_HEIGHT);
        let selected = index == mission.selected;
        let close_width = if card.closable && inner.width >= 4 {
            2u16
        } else {
            0
        };
        frame.render_widget(
            Paragraph::new(card_lines(
                card,
                selected,
                width.saturating_sub(close_width as usize),
                selection,
            ))
            .style(theme::panel()),
            rect,
        );
        rects.cards.push((rect, card.tab_id));
        if close_width > 0 {
            let close = Rect::new(
                rect.right().saturating_sub(close_width),
                rect.y,
                close_width,
                1,
            );
            let style = if selected { selection } else { theme::faint() };
            frame.render_widget(Paragraph::new(Span::styled(" ×", style)), close);
            rects.close_rects.push((close, card.tab_id));
        }
        y = y.saturating_add(CARD_HEIGHT);
    }
    rects
}

fn card_lines(
    card: &MissionCard,
    selected: bool,
    width: usize,
    selection: Style,
) -> Vec<Line<'static>> {
    let marker = if selected { "▸ " } else { "  " };
    let role = format!(" ({})", card.role);
    let status = card.status.as_str();

    let marker_width = UnicodeWidthStr::width(marker);
    let role_width = UnicodeWidthStr::width(role.as_str());
    let status_width = UnicodeWidthStr::width(status);
    let name_budget = width
        .saturating_sub(marker_width + role_width + status_width + 1)
        .max(1);
    let name = fit(&card.name, name_budget);

    let left_width = marker_width + UnicodeWidthStr::width(name.as_str()) + role_width;
    let pad = width.saturating_sub(left_width + status_width).max(1);

    let pick = |unselected: Style| if selected { selection } else { unselected };
    let marker_style = pick(theme::accent_bold());
    let name_style = pick(theme::text().add_modifier(ratatui::style::Modifier::BOLD));
    let role_style = pick(theme::muted());
    let status_style = pick(card.status_style);
    let base = pick(theme::text());

    let first = Line::from(vec![
        Span::styled(marker.to_string(), marker_style),
        Span::styled(name, name_style),
        Span::styled(role, role_style),
        Span::styled(" ".repeat(pad), base),
        Span::styled(status.to_string(), status_style),
    ]);

    let second = Line::from(Span::styled(
        fit(
            &format!(
                "  turns {} · tokens in {} out {} · elapsed {}",
                card.turns, card.tokens_in, card.tokens_out, card.elapsed
            ),
            width,
        ),
        pick(theme::muted()),
    ));
    let third = Line::from(Span::styled(
        fit(&format!("  last  {}", card.activity), width),
        pick(theme::faint()),
    ));

    vec![first, second, third]
}

/// Stable identifier for one toast, used by hitboxes without casts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ToastId(pub u64);

/// One transient agent toast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    /// Stable id (also used by [`HitboxAction::FocusToast`]).
    pub id: ToastId,
    /// Short headline (`subagent <name> done`).
    pub title: String,
    /// One-line detail (last answer/error line).
    pub body: String,
    /// Stable tab identity a click focuses.
    pub target_tab: super::TabId,
    /// Creation instant, pushed forward by hover time.
    pub created: Instant,
    pub hovered: bool,
    hovered_since: Option<Instant>,
}

/// Capped, ordered toast stack with hover-aware auto-dismiss.
#[derive(Debug, Clone)]
pub struct ToastStack {
    toasts: Vec<Toast>,
    next_id: u64,
    ttl: Duration,
}

impl ToastStack {
    pub fn new() -> Self {
        Self::with_ttl(TOAST_TTL)
    }

    /// Creates an empty stack with an explicit TTL (tests).
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            toasts: Vec::new(),
            next_id: 0,
            ttl,
        }
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    pub fn len(&self) -> usize {
        self.toasts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.toasts.is_empty()
    }

    /// Live toasts, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = &Toast> {
        self.toasts.iter()
    }

    pub fn get(&self, id: ToastId) -> Option<&Toast> {
        self.toasts.iter().find(|toast| toast.id == id)
    }

    /// Raises a toast at the wall clock.
    pub fn push(
        &mut self,
        title: impl Into<String>,
        body: impl Into<String>,
        target_tab: super::TabId,
    ) -> ToastId {
        self.push_at(title, body, target_tab, Instant::now())
    }

    /// Raises a toast at an explicit instant (tests).
    pub fn push_at(
        &mut self,
        title: impl Into<String>,
        body: impl Into<String>,
        target_tab: super::TabId,
        now: Instant,
    ) -> ToastId {
        if self.toasts.len() >= MAX_TOASTS {
            self.toasts.remove(0);
        }
        self.next_id = self.next_id.wrapping_add(1);
        let id = ToastId(self.next_id);
        self.toasts.push(Toast {
            id,
            title: title.into(),
            body: body.into(),
            target_tab,
            created: now,
            hovered: false,
            hovered_since: None,
        });
        id
    }

    /// Removes and returns one toast.
    pub fn dismiss(&mut self, id: ToastId) -> Option<Toast> {
        let index = self.toasts.iter().position(|toast| toast.id == id)?;
        Some(self.toasts.remove(index))
    }

    /// Drops every toast that targets a closed tab. Returns how many were
    /// removed.
    pub fn dismiss_for_tab(&mut self, tab: super::TabId) -> usize {
        let before = self.toasts.len();
        self.toasts.retain(|toast| toast.target_tab != tab);
        before - self.toasts.len()
    }

    /// Marks exactly `id` (or none) as hovered. Hovering pauses the timer;
    /// leaving resumes it by shifting `created` forward by the hovered span.
    pub fn set_hover(&mut self, id: Option<ToastId>, now: Instant) {
        for toast in &mut self.toasts {
            let hovered = id == Some(toast.id);
            if hovered && !toast.hovered {
                toast.hovered = true;
                toast.hovered_since = Some(now);
            } else if !hovered && toast.hovered {
                toast.hovered = false;
                if let Some(since) = toast.hovered_since.take() {
                    toast.created += now.saturating_duration_since(since);
                }
            }
        }
    }

    /// Drops every non-hovered toast whose TTL elapsed. Returns how many were
    /// removed.
    pub fn tick(&mut self, now: Instant) -> usize {
        let before = self.toasts.len();
        let ttl = self.ttl;
        self.toasts
            .retain(|toast| toast.hovered || now.saturating_duration_since(toast.created) < ttl);
        before - self.toasts.len()
    }
}

impl Default for ToastStack {
    fn default() -> Self {
        Self::new()
    }
}

/// Draws the toast stack inside the transcript/main area and returns one
/// `(rect, toast id)` per visible toast.
///
/// `area` is the main window rectangle, which always ends above the composer,
/// so a toast can never cover it.
pub fn render_toasts(
    frame: &mut Frame<'_>,
    area: Rect,
    stack: &ToastStack,
) -> Vec<(Rect, ToastId)> {
    if stack.is_empty() || area.width < 20 || area.height < 4 {
        return Vec::new();
    }
    let width = 8
        .max(area.width.saturating_sub(2).min(TOAST_MAX_WIDTH))
        .min(area.width.saturating_sub(1));
    if width < 16 {
        return Vec::new();
    }
    let x = area.right().saturating_sub(width + 1);
    let mut y = area.y.saturating_add(1);
    let mut rects = Vec::new();
    for toast in stack.iter() {
        if y.saturating_add(3) > area.bottom() {
            break;
        }
        let rect = Rect::new(x, y, width, 3);
        frame.render_widget(Clear, rect);
        let title_style = if toast.hovered {
            theme::accent_bold()
        } else {
            theme::muted()
        };
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::border())
            .style(theme::elevated())
            .title(Line::from(Span::styled(
                format!(" {} ", toast.title),
                title_style,
            )));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        if inner.width > 0 && inner.height > 0 {
            frame.render_widget(
                Paragraph::new(fit(&toast.body, inner.width as usize)).style(theme::text()),
                inner,
            );
        }
        rects.push((rect, toast.id));
        y = y.saturating_add(4);
    }
    rects
}

/// Truncates plain text to `width` terminal columns.
fn fit(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + ch_width > width {
            break;
        }
        out.push(ch);
        used += ch_width;
    }
    out
}

impl App {
    /// Opens mission control over the current tabs.
    pub fn open_mission_control(&mut self) {
        self.autocomplete.close();
        self.clear_inline_images();
        self.toasts.set_hover(None, Instant::now());
        self.mission.open(self.tabs.len(), self.active_tab);
    }

    /// Closes mission control.
    pub fn close_mission_control(&mut self) {
        self.mission.close();
    }

    /// The card list for the current tabs/trust state.
    pub fn mission_cards(&self) -> Vec<MissionCard> {
        cards(&self.tabs)
    }

    /// Handles one key while mission control owns input.
    pub fn handle_mission_key(&mut self, key: KeyEvent) -> AppAction {
        match key.code {
            KeyCode::Esc | KeyCode::F(3) => self.mission.close(),
            KeyCode::Up | KeyCode::Char('p') => self.mission.move_selection(-1, self.tabs.len()),
            KeyCode::Down | KeyCode::Char('n') => self.mission.move_selection(1, self.tabs.len()),
            KeyCode::Home => self.mission.selected = 0,
            KeyCode::End => {
                self.mission.selected = self.tabs.len().saturating_sub(1);
            }
            KeyCode::Enter => {
                if let Some(index) = self.mission.selected_tab(self.tabs.len()) {
                    if let Some(id) = self.tab_id_at(index) {
                        self.mission.close();
                        self.activate_tab_id(id);
                    }
                }
            }
            KeyCode::Char('X') => {
                self.close_finished_tabs();
            }
            KeyCode::Char('x') | KeyCode::Delete => {
                if let Some(index) = self.mission.selected_tab(self.tabs.len()) {
                    if let Some(id) = self.tab_id_at(index) {
                        self.close_tab(id);
                    }
                }
            }
            _ => {}
        }
        AppAction::None
    }

    /// Handles one mouse event while mission control owns input. Only card
    /// hits do anything; clicks elsewhere are ignored so no selection starts
    /// behind the overlay.
    pub fn handle_mission_mouse(&mut self, mouse: MouseEvent) -> AppAction {
        if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
            return AppAction::None;
        }
        let hit = self
            .interaction
            .hit(mouse.column, mouse.row)
            .filter(|hit| {
                matches!(
                    hit.action,
                    HitboxAction::MissionCard(_) | HitboxAction::CloseTab(_)
                )
            })
            .cloned();
        match hit {
            Some(hit) => self.activate_hitbox(&hit),
            None => AppAction::None,
        }
    }

    /// Raises the completion/failure toast for a finished subagent tab.
    pub fn raise_subagent_toast(&mut self, id: super::TabId, failed: bool) {
        let Some(tab) = self.tab_mut(id) else {
            return;
        };
        let snapshot = tab.transcript_snapshot();
        let name = snapshot.name.to_string();
        let body = snapshot
            .blocks
            .iter()
            .rev()
            .find(|block| {
                matches!(block.kind, BlockKind::Assistant | BlockKind::Error)
                    && !block.body.trim().is_empty()
            })
            .and_then(|block| block.body.lines().find(|line| !line.trim().is_empty()))
            .map(|line| line.trim().to_string())
            .unwrap_or_else(|| format!("click to focus {name}"));
        let title = format!("subagent {name} {}", if failed { "failed" } else { "done" });
        self.toasts.push(title, body, id);
    }

    /// Advances toast auto-dismiss at an explicit instant (tests and the
    /// event-loop tick).
    pub fn tick_toasts(&mut self, now: Instant) -> usize {
        self.toasts.tick(now)
    }

    /// Updates which toast is hovered from the last frame's toast rectangles.
    /// Hover is visual/timer-only and never starts a selection.
    pub fn hover_toast_at(&mut self, column: u16, row: u16, now: Instant) {
        let id = self
            .toast_hitboxes
            .iter()
            .find(|(rect, _)| rect.contains((column, row).into()))
            .map(|(_, id)| *id);
        self.toasts.set_hover(id, now);
    }
}

/// Screen-space hitboxes for the mission cards, close affordances, and toasts
/// of the last frame.
pub(crate) fn overlay_hitboxes(
    mission_card_rects: &[(Rect, super::TabId)],
    mission_close_rects: &[(Rect, super::TabId)],
    toast_hitboxes: &[(Rect, ToastId)],
) -> Vec<Hitbox> {
    let mut hitboxes: Vec<Hitbox> = mission_card_rects
        .iter()
        .map(|(rect, id)| Hitbox {
            rect: *rect,
            action: HitboxAction::MissionCard(*id),
            priority: PRIORITY_OVERLAY,
            z: 3,
        })
        .collect();
    hitboxes.extend(mission_close_rects.iter().map(|(rect, id)| Hitbox {
        rect: *rect,
        action: HitboxAction::CloseTab(*id),
        priority: PRIORITY_OVERLAY,
        z: 5,
    }));
    hitboxes.extend(toast_hitboxes.iter().map(|(rect, id)| Hitbox {
        rect: *rect,
        action: HitboxAction::FocusToast(*id),
        priority: PRIORITY_OVERLAY,
        z: 4,
    }));
    hitboxes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::ProviderFactory;
    use crate::skills::SkillLoader;
    use crate::tui::tab_session::TelemetrySeed;
    use crate::tui::AgentTab;
    use crate::tui::{render, TuiDeps};
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::Terminal;
    use std::path::PathBuf;
    use std::sync::{Arc, RwLock};

    fn fixed_deps() -> TuiDeps {
        let root = std::env::temp_dir().join("brokk-mission-tests");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let session = crate::session::Session::create_in(&root.join("sessions")).unwrap();
        let config = crate::config::Config::default();
        let sandbox = crate::sandbox::Sandbox::with_brokk_exe(
            &config,
            &workspace,
            session.dir(),
            crate::sandbox::Posture::Unsafe,
            &std::env::current_exe().unwrap(),
        )
        .unwrap();
        let provider_factory: ProviderFactory =
            Arc::new(|_, _| Err(anyhow::anyhow!("no provider in TUI tests")));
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
            subagent_events: None,
            skill_invocations: None,
            skills,
            instructions: crate::instructions::InstructionSet::default(),
            config_path: None,
        }
    }

    fn app() -> App {
        let mut app = App::new(fixed_deps());
        // Deterministic identity for snapshots.
        app.tabs[0]
            .session_mut()
            .set_session_id("018f0a2c-1234-7abc-9def-0123456789ab".to_string());
        app.tabs[0]
            .session_mut()
            .set_session_dir(PathBuf::from("/run/brokk/018f0a2c"));
        app.trust.git_branch = "main".to_string();
        app
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Real identity from a real tab, for stack-only tests.
    fn any_tab_id() -> crate::tui::TabId {
        AgentTab::new("tab", "role").id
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
        terminal.draw(|frame| render(frame, app)).unwrap();
        buffer_text(terminal.backend().buffer())
    }

    fn with_tabs(count: usize) -> App {
        let mut app = app();
        for index in 1..count {
            let mut tab = AgentTab::new(format!("worker{index}"), "subagent");
            tab.session_mut().set_status(super::super::TabStatus::Done);
            let turn_cap = app.tabs[0].transcript_snapshot().telemetry().turn_cap;
            tab.session_mut().set_turn_cap(turn_cap);
            tab.session_mut()
                .push_block(BlockKind::Assistant, format!("worker {index} result line"));
            app.tabs.push(tab);
        }
        app
    }

    #[test]
    fn f3_opens_and_esc_closes_mission_control() {
        let mut app = app();
        assert!(!app.mission.open);

        app.handle_key(key(KeyCode::F(3)));
        assert!(app.mission.open);

        app.handle_key(key(KeyCode::Esc));
        assert!(!app.mission.open);
    }

    #[test]
    fn every_tab_appears_as_a_card_and_values_agree_with_the_rail() {
        let mut app = with_tabs(3);
        app.tabs[0].session_mut().seed_telemetry(TelemetrySeed {
            tokens_in: 12_345,
            tokens_out: 678,
            cached_tokens: None,
            context_used: 0,
            turns_used: 4,
            elapsed: Duration::from_millis(1500),
        });
        app.tabs[0].session_mut().set_turn_cap(100);
        app.tabs[1].session_mut().seed_telemetry(TelemetrySeed {
            tokens_in: 2_000,
            tokens_out: 90,
            cached_tokens: None,
            context_used: 0,
            turns_used: 0,
            elapsed: Duration::from_millis(2500),
        });
        app.tabs[1].session_mut().set_turn_cap(100);
        app.tabs[2].session_mut().seed_telemetry(TelemetrySeed {
            tokens_in: 4_000,
            tokens_out: 180,
            cached_tokens: None,
            context_used: 0,
            turns_used: 0,
            elapsed: Duration::from_millis(3500),
        });
        app.tabs[2].session_mut().set_turn_cap(100);

        let cards = app.mission_cards();
        assert_eq!(cards.len(), app.tabs.len());
        for (index, card) in cards.iter().enumerate() {
            assert_eq!(card.tab_id, app.tabs[index].id);
            assert_eq!(card.name, app.tabs[index].transcript_snapshot().name);
            assert_eq!(card.role, app.tabs[index].transcript_snapshot().role);
            assert_eq!(
                card.status,
                app.tabs[index].transcript_snapshot().status.label()
            );
            assert_eq!(
                card.tokens_in,
                app.tabs[index]
                    .transcript_snapshot()
                    .telemetry()
                    .tokens_in_line()
            );
            assert_eq!(
                card.tokens_out,
                app.tabs[index]
                    .transcript_snapshot()
                    .telemetry()
                    .tokens_out_line()
            );
            assert_eq!(
                card.elapsed,
                app.tabs[index]
                    .transcript_snapshot()
                    .telemetry()
                    .elapsed_line()
            );
        }
        assert_eq!(
            cards[0].tokens_in,
            app.active_trust().telemetry.tokens_in_line()
        );
        assert_eq!(
            cards[0].tokens_out,
            app.active_trust().telemetry.tokens_out_line()
        );
        assert_ne!(cards[1].tokens_in, cards[0].tokens_in);
        assert_ne!(cards[2].elapsed, cards[0].elapsed);
        assert_eq!(cards[0].turns, "4 / 100");
        assert_eq!(cards[1].turns, "0 / 100");
        assert_eq!(cards[0].activity, "Brokk is ready.");
        assert_eq!(cards[2].activity, "worker 2 result line");
    }

    #[test]
    fn enter_activates_the_selected_card_and_closes_the_overlay() {
        let mut app = with_tabs(3);
        app.handle_key(key(KeyCode::F(3)));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.mission.selected, 2);

        app.handle_key(key(KeyCode::Enter));
        assert!(!app.mission.open);
        assert_eq!(app.active_tab, 2);
    }

    #[test]
    fn selection_clamps_at_both_ends() {
        let mut app = with_tabs(2);
        app.handle_key(key(KeyCode::F(3)));
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.mission.selected, 0);
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.mission.selected, 1);
    }

    #[test]
    fn single_tab_case_opens_and_activates_main() {
        let mut app = app();
        app.handle_key(key(KeyCode::F(3)));
        assert!(app.mission.open);
        assert_eq!(app.mission_cards().len(), 1);

        app.handle_key(key(KeyCode::Enter));
        assert!(!app.mission.open);
        assert_eq!(app.active_tab, 0);
    }

    #[test]
    fn clicking_a_card_focuses_that_tab_and_closes() {
        let mut app = with_tabs(2);
        app.handle_key(key(KeyCode::F(3)));
        let text = draw(&mut app, 120, 40);
        assert!(text.contains("mission control"), "{text}");

        let rect = app.mission_card_rects[1].0;
        let mouse = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 2,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(mouse);

        assert_eq!(app.active_tab, 1);
        assert!(!app.mission.open);
    }

    #[test]
    fn only_subagent_cards_render_a_close_affordance() {
        let mut app = with_tabs(2);
        app.handle_key(key(KeyCode::F(3)));
        let text = draw(&mut app, 120, 40);
        assert!(text.contains('×'), "{text}");
        assert!(text.contains("x/Delete/× close"), "{text}");
        assert!(text.contains("X close finished"), "{text}");

        assert_eq!(app.mission_close_rects.len(), 1);
        assert_eq!(app.mission_close_rects[0].1, app.tabs[1].id);
        assert_ne!(app.mission_close_rects[0].1, app.tabs[0].id);
    }

    #[test]
    fn palette_mission_entry_opens_the_overlay() {
        let mut app = app();
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert!(app.palette.open);
        for ch in "mission".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(
            app.palette.selected_match().map(|hit| hit.entry.label),
            Some("Mission control")
        );
        app.handle_key(key(KeyCode::Enter));

        assert!(!app.palette.open);
        assert!(app.mission.open);
    }

    #[test]
    fn overlay_works_with_graphics_off() {
        let mut app = with_tabs(2);
        // TestBackend apps default to text-only capabilities.
        assert!(app.chrome().layer().placements().next().is_none());
        app.handle_key(key(KeyCode::F(3)));
        let text = draw(&mut app, 80, 24);
        assert!(text.contains("mission control"), "{text}");
        assert!(text.contains("main"), "{text}");
        assert!(text.contains("worker1"), "{text}");
    }

    #[test]
    fn toast_stack_is_capped_and_ordered_oldest_first() {
        let mut stack = ToastStack::with_ttl(TOAST_TTL);
        let now = Instant::now();
        let target = any_tab_id();
        for index in 0..5 {
            stack.push_at(
                format!("toast {index}"),
                format!("body {index}"),
                target,
                now,
            );
        }
        assert_eq!(stack.len(), MAX_TOASTS);
        let titles: Vec<_> = stack.iter().map(|toast| toast.title.as_str()).collect();
        assert_eq!(titles, ["toast 2", "toast 3", "toast 4"]);
    }

    #[test]
    fn toasts_auto_dismiss_after_the_ttl() {
        let mut stack = ToastStack::with_ttl(Duration::from_secs(2));
        let now = Instant::now();
        stack.push_at("done", "body", any_tab_id(), now);
        assert_eq!(stack.tick(now + Duration::from_millis(1999)), 0);
        assert_eq!(stack.len(), 1);
        assert_eq!(stack.tick(now + Duration::from_secs(2)), 1);
        assert!(stack.is_empty());
    }

    #[test]
    fn hover_pauses_auto_dismiss_and_leave_resumes_it() {
        let mut stack = ToastStack::with_ttl(Duration::from_secs(2));
        let now = Instant::now();
        stack.push_at("done", "body", any_tab_id(), now);

        stack.set_hover(Some(ToastId(1)), now + Duration::from_millis(500));
        assert_eq!(stack.tick(now + Duration::from_secs(30)), 0);
        assert_eq!(stack.len(), 1);
        assert!(stack.get(ToastId(1)).unwrap().hovered);

        stack.set_hover(None, now + Duration::from_secs(30));
        assert!(!stack.get(ToastId(1)).unwrap().hovered);
        // Remaining 1.5s from the moment the pointer left.
        assert_eq!(stack.tick(now + Duration::from_secs(31)), 0);
        assert_eq!(stack.tick(now + Duration::from_secs(32)), 1);
    }

    #[test]
    fn hovering_a_toast_never_starts_a_selection() {
        let mut app = app();
        app.toasts.push("done", "body", app.tabs[0].id);
        let _ = draw(&mut app, 120, 40);
        let rect = app.toast_hitboxes[0].0;

        let mouse = MouseEvent {
            kind: MouseEventKind::Moved,
            column: rect.x + 2,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(mouse);

        assert!(app.toasts.iter().next().unwrap().hovered);
        assert!(!app.selection.dragging);
    }

    #[test]
    fn clicking_a_toast_focuses_its_tab_and_dismisses_it() {
        let mut app = with_tabs(2);
        app.toasts
            .push("subagent worker1 done", "result", app.tabs[1].id);
        let _ = draw(&mut app, 120, 40);
        assert_eq!(app.toast_hitboxes.len(), 1);
        let rect = app.toast_hitboxes[0].0;

        let mouse = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 2,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(mouse);

        assert_eq!(app.active_tab, 1);
        assert!(app.toasts.is_empty());
    }

    #[test]
    fn toasts_never_cover_the_composer() {
        let mut app = with_tabs(3);
        let now = Instant::now();
        app.toasts = ToastStack::with_ttl(TOAST_TTL);
        for index in 0..3 {
            app.toasts
                .push_at(format!("toast {index}"), "body", app.tabs[index].id, now);
        }
        let _ = draw(&mut app, 120, 40);

        assert_eq!(app.toast_hitboxes.len(), 3);
        let composer = app.layout.composer_input;
        for (rect, _) in &app.toast_hitboxes {
            assert!(
                rect.bottom() <= composer.y,
                "toast {rect:?} overlaps composer {composer:?}"
            );
        }
    }

    #[test]
    fn subagent_finish_raises_a_toast_only_for_done_or_failed() {
        let mut app = app();
        let mut tab = AgentTab::new("worker", "subagent");
        tab.session_mut()
            .push_block(BlockKind::Assistant, "the answer".to_string());
        app.tabs.push(tab);
        app.subagent_tabs
            .insert("job-1".to_string(), app.tabs[1].id);

        app.apply_subagent_event(crate::subagent::SubagentUiEvent::Finished {
            id: "job-1".to_string(),
            state: crate::subagent::JobState::Done,
        });
        assert_eq!(app.toasts.len(), 1);
        let toast = app.toasts.iter().next().unwrap();
        assert_eq!(toast.target_tab, app.tabs[1].id);
        assert!(toast.title.contains("done"), "{}", toast.title);
        assert_eq!(toast.body, "the answer");
    }

    #[test]
    fn mission_cards_share_tab_telemetry_without_rendering() {
        let mut app = app();
        let zero = app.mission_cards().remove(0);
        assert_eq!(zero.tokens_in, "—");
        assert_eq!(zero.tokens_out, "—");
        assert_eq!(zero.elapsed, "—");

        app.tabs[0].session_mut().seed_telemetry(TelemetrySeed {
            tokens_in: 1_000,
            tokens_out: 200,
            cached_tokens: Some(250),
            context_used: 1_200,
            turns_used: 4,
            elapsed: Duration::from_secs(2),
        });
        app.tabs[0].session_mut().set_turn_cap(50);
        let card = app.mission_cards().remove(0);
        assert_eq!(card.tokens_in, "1.0k");
        assert_eq!(card.tokens_out, "200");
        assert_eq!(card.elapsed, "2.0s");
        assert_eq!(card.turns, "4 / 50");
        let rail = app.active_trust().telemetry;
        assert_eq!(rail.cache_line(), "25.0%");
        assert_eq!(rail.context_percent_line(), "0.6%");
        assert_eq!(rail.elapsed_line(), "2.0s");

        let id = app.tabs[0].id;
        app.apply_agent_event(
            id,
            crate::agent::AgentEvent::UsageWithPurpose {
                usage: crate::provider::Usage {
                    input_tokens: 600,
                    output_tokens: 40,
                    cached_tokens: Some(50),
                },
                purpose: crate::provider::UsagePurpose::Compaction,
            },
        );
        let card = app.mission_cards().remove(0);
        assert_eq!(card.tokens_in, "1.6k");
        assert_eq!(card.tokens_out, "240");
        let rail = app.active_trust().telemetry;
        assert_eq!(rail.context_percent_line(), "0.6%");
        assert_eq!(rail.context_used, 1_200);
    }

    #[test]
    fn mission_cards_prefer_live_runtime_turns_over_stored_turns() {
        let mut app = app();
        let runtime = crate::agent::AgentRuntime::new(
            crate::agent::AgentParams {
                provider_factory: app.deps.provider_factory.clone(),
                sandbox: app.deps.sandbox.clone(),
                session: app.deps.session.clone(),
                config: app.deps.config.clone(),
                initial_context: String::new(),
                skills_catalog: String::new(),
            },
            "You are Brokk.",
        );
        app.tabs[0].session_mut().set_runtime(runtime);
        app.tabs[0].session_mut().set_turn_cap(50);
        app.tabs[0].session_mut().seed_telemetry(TelemetrySeed {
            tokens_in: 0,
            tokens_out: 0,
            cached_tokens: None,
            context_used: 0,
            turns_used: 4,
            elapsed: Duration::ZERO,
        });
        let card = app.mission_cards().remove(0);
        assert_eq!(card.turns, "0 / 50");
    }

    #[test]
    fn mission_overlay_snapshot() {
        let mut app = with_tabs(3);
        app.tabs[0].session_mut().seed_telemetry(TelemetrySeed {
            tokens_in: 22_000,
            tokens_out: 1_400,
            cached_tokens: None,
            context_used: 0,
            turns_used: 2,
            elapsed: Duration::from_millis(3400),
        });
        app.tabs[1].session_mut().seed_telemetry(TelemetrySeed {
            tokens_in: 2_000,
            tokens_out: 90,
            cached_tokens: None,
            context_used: 0,
            turns_used: 0,
            elapsed: Duration::from_millis(2500),
        });
        app.tabs[2].session_mut().seed_telemetry(TelemetrySeed {
            tokens_in: 4_000,
            tokens_out: 180,
            cached_tokens: None,
            context_used: 0,
            turns_used: 0,
            elapsed: Duration::from_millis(3500),
        });
        app.handle_key(key(KeyCode::F(3)));
        let text = draw(&mut app, 120, 40);
        insta::assert_snapshot!("mission_overlay_120x40", text);
    }

    #[test]
    fn toast_stack_snapshot() {
        let mut app = with_tabs(2);
        let now = Instant::now();
        app.toasts = ToastStack::with_ttl(TOAST_TTL);
        app.toasts.push_at(
            "subagent worker1 done",
            "worker 1 result line",
            app.tabs[1].id,
            now,
        );
        app.toasts.push_at(
            "subagent worker2 failed",
            "exit code 1: could not build",
            app.tabs[1].id,
            now,
        );
        let text = draw(&mut app, 120, 40);
        insta::assert_snapshot!("toast_stack_120x40", text);
    }

    #[test]
    fn overlay_hitboxes_are_overlay_priority() {
        let tab = any_tab_id();
        let hitboxes = overlay_hitboxes(
            &[(Rect::new(1, 1, 10, 3), tab)],
            &[(Rect::new(9, 1, 2, 1), tab)],
            &[(Rect::new(20, 1, 10, 3), ToastId(7))],
        );
        assert_eq!(hitboxes.len(), 3);
        assert!(hitboxes.iter().all(|hit| hit.priority == PRIORITY_OVERLAY));
        assert_eq!(hitboxes[0].action, HitboxAction::MissionCard(tab));
        assert_eq!(hitboxes[1].action, HitboxAction::CloseTab(tab));
        assert_eq!(hitboxes[2].action, HitboxAction::FocusToast(ToastId(7)));
    }
}
