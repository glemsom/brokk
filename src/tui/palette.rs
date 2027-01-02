//! `Ctrl+K` command palette.
//!
//! The palette is the keyboard-first surface for actions that also have direct
//! shortcuts (tab switching, copy, scrolling, settings, quit). It owns every
//! key while open, so filter text never reaches the composer, the skill picker,
//! or the transcript.
//!
//! Matching reuses `nucleo-matcher`, the fuzzy engine already used by the `@`
//! autocomplete and the `/` skill picker. Results stay grouped in the declared
//! group order; within a group the best fuzzy score wins. Matched characters
//! come back as indices so the renderer can highlight them.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::tui::theme;

/// One thing the palette can do, shared with every other input surface.
pub use crate::tui::input::Command as PaletteAction;

/// A static palette entry: group, label, shortcut hint, and action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteEntry {
    pub group: &'static str,
    /// Action label shown to the user and matched against the query.
    pub label: &'static str,
    pub shortcut: &'static str,
    pub action: PaletteAction,
}

const ENTRIES: &[PaletteEntry] = &[
    PaletteEntry {
        group: "Navigation",
        label: "Next tab",
        shortcut: "Ctrl+Tab",
        action: PaletteAction::NextTab,
    },
    PaletteEntry {
        group: "Navigation",
        label: "Previous tab",
        shortcut: "Ctrl+Shift+Tab",
        action: PaletteAction::PreviousTab,
    },
    PaletteEntry {
        group: "Navigation",
        label: "Main tab",
        shortcut: "F1",
        action: PaletteAction::MainTab,
    },
    PaletteEntry {
        group: "Navigation",
        label: "Mission control",
        shortcut: "F3",
        action: PaletteAction::MissionControl,
    },
    PaletteEntry {
        group: "Navigation",
        label: "Close tab",
        shortcut: "Ctrl+W",
        action: PaletteAction::CloseActiveTab,
    },
    PaletteEntry {
        group: "Session",
        label: "Compact context",
        shortcut: "/compact",
        action: PaletteAction::Compact,
    },
    PaletteEntry {
        group: "Session",
        label: "Refresh skills",
        shortcut: "/refresh-skills",
        action: PaletteAction::RefreshSkills,
    },
    PaletteEntry {
        group: "Session",
        label: "Copy conversation",
        shortcut: "whole transcript",
        action: PaletteAction::CopyConversation,
    },
    PaletteEntry {
        group: "Session",
        label: "Copy all rows",
        shortcut: "raw rows",
        action: PaletteAction::CopyAllRows,
    },
    PaletteEntry {
        group: "Session",
        label: "Copy session id",
        shortcut: "F6 Ctrl+Y",
        action: PaletteAction::CopySessionId,
    },
    PaletteEntry {
        group: "Session",
        label: "Copy session temp",
        shortcut: "F6 Ctrl+Y",
        action: PaletteAction::CopySessionTemp,
    },
    PaletteEntry {
        group: "View",
        label: "Scroll to top",
        shortcut: "Home",
        action: PaletteAction::ScrollTop,
    },
    PaletteEntry {
        group: "View",
        label: "Scroll to bottom",
        shortcut: "End",
        action: PaletteAction::ScrollBottom,
    },
    PaletteEntry {
        group: "View",
        label: "Page up",
        shortcut: "PgUp",
        action: PaletteAction::PageUp,
    },
    PaletteEntry {
        group: "View",
        label: "Page down",
        shortcut: "PgDn",
        action: PaletteAction::PageDown,
    },
    PaletteEntry {
        group: "Settings",
        label: "Open settings",
        shortcut: "Ctrl+S",
        action: PaletteAction::Settings,
    },
    PaletteEntry {
        group: "Quit",
        label: "Quit Brokk",
        shortcut: "Ctrl+C",
        action: PaletteAction::Quit,
    },
];

/// A fuzzy match with the character positions to highlight in its label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteMatch {
    pub entry: PaletteEntry,
    pub label_indices: Vec<usize>,
}

/// What the palette did with one key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteOutcome {
    /// The key only moved the selection or edited the query.
    None,
    /// Esc (or a second Ctrl+K): close without side effects.
    Close,
    /// Enter: run this action after the palette closes.
    Run(PaletteAction),
}

/// The command palette state.
pub struct CommandPalette {
    pub open: bool,
    pub query: String,
    /// Entries matching the query, grouped and best-scored first.
    pub matches: Vec<PaletteMatch>,
    /// Index into [`matches`](Self::matches).
    pub selected: usize,
    matcher: Matcher,
}

impl CommandPalette {
    pub fn new() -> Self {
        Self {
            open: false,
            query: String::new(),
            matches: Vec::new(),
            selected: 0,
            matcher: Matcher::new(Config::DEFAULT),
        }
    }

    /// Opens the palette with the full grouped action list.
    pub fn open(&mut self) {
        self.open = true;
        self.query.clear();
        self.selected = 0;
        self.matches = ENTRIES
            .iter()
            .map(|entry| PaletteMatch {
                entry: entry.clone(),
                label_indices: Vec::new(),
            })
            .collect();
    }

    /// Closes the palette and clears transient state.
    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.matches.clear();
        self.selected = 0;
    }

    pub fn selected_match(&self) -> Option<&PaletteMatch> {
        self.matches.get(self.selected)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PaletteOutcome {
        if key.kind == KeyEventKind::Release {
            return PaletteOutcome::None;
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => PaletteOutcome::Close,
            KeyCode::Char('k') if ctrl => PaletteOutcome::Close,
            KeyCode::Up => {
                if self.selected > 0 {
                    self.selected -= 1;
                }
                PaletteOutcome::None
            }
            KeyCode::Down => {
                if self.selected + 1 < self.matches.len() {
                    self.selected += 1;
                }
                PaletteOutcome::None
            }
            KeyCode::Enter => match self.selected_match() {
                Some(hit) => PaletteOutcome::Run(hit.entry.action.clone()),
                None => PaletteOutcome::None,
            },
            KeyCode::Backspace => {
                self.query.pop();
                self.refilter();
                PaletteOutcome::None
            }
            KeyCode::Char(ch)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.query.push(ch);
                self.refilter();
                PaletteOutcome::None
            }
            _ => PaletteOutcome::None,
        }
    }

    fn refilter(&mut self) {
        if self.query.trim().is_empty() {
            self.matches = ENTRIES
                .iter()
                .map(|entry| PaletteMatch {
                    entry: entry.clone(),
                    label_indices: Vec::new(),
                })
                .collect();
            self.selected = 0;
            return;
        }

        let pattern = Pattern::parse(&self.query, CaseMatching::Smart, Normalization::Smart);
        let mut scored: Vec<(usize, u32, Vec<usize>)> = Vec::new();
        let mut buffer = Vec::new();
        let mut indices = Vec::new();
        for (order, entry) in ENTRIES.iter().enumerate() {
            indices.clear();
            let haystack = Utf32Str::new(entry.label, &mut buffer);
            if let Some(score) = pattern.indices(haystack, &mut self.matcher, &mut indices) {
                indices.sort_unstable();
                indices.dedup();
                scored.push((
                    order,
                    score,
                    indices.iter().map(|index| *index as usize).collect(),
                ));
            }
        }

        // Keep the declared group order; only rank within a group. This keeps
        // headings stable while typing instead of interleaving groups.
        scored.sort_by(|a, b| {
            group_rank(ENTRIES[a.0].group)
                .cmp(&group_rank(ENTRIES[b.0].group))
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.0.cmp(&b.0))
        });
        self.matches = scored
            .into_iter()
            .map(|(order, _, label_indices)| PaletteMatch {
                entry: ENTRIES[order].clone(),
                label_indices,
            })
            .collect();
        self.selected = 0;
    }
}

impl Default for CommandPalette {
    fn default() -> Self {
        Self::new()
    }
}

fn group_rank(group: &str) -> usize {
    ENTRIES
        .iter()
        .position(|entry| entry.group == group)
        .unwrap_or(usize::MAX)
}

/// The centered palette overlay rectangle, or `None` when the frame is too
/// small for a bordered card.
pub fn overlay_area(area: Rect, palette: &CommandPalette) -> Option<Rect> {
    if !palette.open || area.width < 12 || area.height < 4 {
        return None;
    }
    let width = area.width.saturating_sub(4).min(72);
    let rows = display_rows(palette);
    let max_visible = area.height.saturating_sub(2).max(1) as usize;
    let visible = rows.len().min(max_visible);
    let height = visible as u16 + 2;
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Some(Rect::new(x, y, width, height))
}

/// Draws the palette as a centered elevated overlay over `area`.
///
/// `selection` is the caller's shared overlay row style; see
/// [`theme::selection`] for why it depends on pixel chrome.
pub fn render(frame: &mut Frame<'_>, area: Rect, palette: &CommandPalette, selection: Style) {
    let Some(overlay) = overlay_area(area, palette) else {
        return;
    };
    let width = overlay.width;
    let inner_width = width.saturating_sub(2) as usize;
    let rows = display_rows(palette);
    let selected_row = rows
        .iter()
        .position(|row| matches!(row, DisplayRow::Match(index) if *index == palette.selected))
        .unwrap_or(0);
    let max_visible = area.height.saturating_sub(2).max(1) as usize;
    let visible = rows.len().min(max_visible);
    let start = selected_row.saturating_sub(visible.saturating_sub(1));

    frame.render_widget(Clear, area);

    let lines: Vec<Line<'static>> = if rows.is_empty() {
        vec![Line::from(Span::styled(
            "  no matching commands — Esc closes ",
            theme::muted(),
        ))]
    } else {
        rows.iter()
            .skip(start)
            .take(visible)
            .map(|row| match row {
                DisplayRow::Group(group) => Line::from(Span::styled(
                    format!("  {group}"),
                    theme::muted().add_modifier(Modifier::BOLD),
                )),
                DisplayRow::Match(index) => match_line(
                    &palette.matches[*index],
                    *index == palette.selected,
                    inner_width,
                    selection,
                ),
            })
            .collect()
    };

    let meta = if palette.query.is_empty() {
        format!("{} commands ", palette.matches.len())
    } else {
        format!("{} · {} matches ", palette.query, palette.matches.len())
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border())
        .style(theme::elevated())
        .title(Line::from(vec![
            Span::styled(" ⌘ commands ", theme::accent_bold()),
            Span::styled(meta, theme::muted()),
        ]))
        .title_bottom(Line::from(Span::styled(
            " ↑↓ move · Enter run · Esc close ",
            theme::muted(),
        )));
    frame.render_widget(Paragraph::new(lines).block(block), overlay);
}

#[derive(Debug, Clone, Copy)]
enum DisplayRow {
    Group(&'static str),
    Match(usize),
}

fn display_rows(palette: &CommandPalette) -> Vec<DisplayRow> {
    let mut rows = Vec::new();
    let mut current: Option<&'static str> = None;
    for (index, hit) in palette.matches.iter().enumerate() {
        if current != Some(hit.entry.group) {
            rows.push(DisplayRow::Group(hit.entry.group));
            current = Some(hit.entry.group);
        }
        rows.push(DisplayRow::Match(index));
    }
    rows
}

fn match_line(hit: &PaletteMatch, selected: bool, width: usize, selection: Style) -> Line<'static> {
    // The card already paints `theme::elevated()`, so row text must not carry a
    // surface of its own: a span background overrides the card's, and the
    // selected row would show the surface behind the overlay instead of the
    // accent bar.
    let base = row_style(selected, selection);
    // On the selected row the card is the accent bar, so the shortcut stays
    // readable with the bar's own colours rather than `theme::selected()`.
    let shortcut = if selected { selection } else { theme::muted() };
    let mut spans = vec![Span::styled(
        if selected { "▸ " } else { "  " },
        theme::accent_bold(),
    )];
    spans.extend(label_spans(hit, selected, selection));
    let used = 2 + hit.entry.label.width() + hit.entry.shortcut.width();
    let padding = width.saturating_sub(used);
    if padding > 0 {
        spans.push(Span::styled(" ".repeat(padding), base));
    }
    spans.push(Span::styled(hit.entry.shortcut, shortcut));
    Line::from(spans)
}

/// The row's base style: the shared overlay selection when selected, otherwise
/// surface-free body text so the card's own surface shows through.
fn row_style(selected: bool, selection: Style) -> Style {
    if selected {
        selection
    } else {
        theme::body()
    }
}

fn label_spans(hit: &PaletteMatch, selected: bool, selection: Style) -> Vec<Span<'static>> {
    let base = row_style(selected, selection);
    let highlight = if selected {
        selection.add_modifier(Modifier::UNDERLINED)
    } else {
        theme::accent_bold()
    };
    let mut spans = Vec::new();
    let mut run = String::new();
    let mut run_matched: Option<bool> = None;
    for (index, ch) in hit.entry.label.chars().enumerate() {
        let matched = hit.label_indices.contains(&index);
        if run_matched.is_some_and(|previous| previous != matched) {
            let style = if run_matched == Some(true) {
                highlight
            } else {
                base
            };
            spans.push(Span::styled(std::mem::take(&mut run), style));
        }
        run_matched = Some(matched);
        run.push(ch);
    }
    if !run.is_empty() {
        let style = if run_matched == Some(true) {
            highlight
        } else {
            base
        };
        spans.push(Span::styled(run, style));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_text(palette: &mut CommandPalette, text: &str) {
        for ch in text.chars() {
            palette.handle_key(key(KeyCode::Char(ch)));
        }
    }

    fn open_palette() -> CommandPalette {
        let mut palette = CommandPalette::new();
        palette.open();
        palette
    }

    #[test]
    fn opening_lists_every_action_grouped_in_order() {
        let palette = open_palette();

        assert!(palette.open);
        assert_eq!(palette.matches.len(), ENTRIES.len());
        assert_eq!(palette.matches[0].entry.group, "Navigation");
        assert_eq!(palette.matches[0].entry.label, "Next tab");
        assert!(palette.matches.iter().any(|hit| hit.entry.group == "Quit"));
    }

    #[test]
    fn typing_filters_fuzzily_and_records_highlight_indices() {
        let mut palette = open_palette();
        type_text(&mut palette, "sess");

        assert!(palette.matches.len() >= 2);
        assert!(palette
            .matches
            .iter()
            .all(|hit| hit.entry.group == "Session"));
        let first = &palette.matches[0];
        assert!(!first.label_indices.is_empty());
        let matched: String = first
            .entry
            .label
            .chars()
            .enumerate()
            .filter(|(index, _)| first.label_indices.contains(index))
            .map(|(_, ch)| ch.to_ascii_lowercase())
            .collect();
        assert_eq!(matched, "sess");
    }

    #[test]
    fn arrows_move_the_selection_and_clamp() {
        let mut palette = open_palette();
        assert_eq!(palette.selected, 0);

        palette.handle_key(key(KeyCode::Down));
        assert_eq!(palette.selected, 1);
        palette.handle_key(key(KeyCode::Up));
        assert_eq!(palette.selected, 0);
        palette.handle_key(key(KeyCode::Up));
        assert_eq!(palette.selected, 0, "does not wrap above the first match");

        for _ in 0..100 {
            palette.handle_key(key(KeyCode::Down));
        }
        assert_eq!(palette.selected, palette.matches.len() - 1);
    }

    #[test]
    fn enter_runs_the_selected_action_and_esc_dismisses() {
        let mut palette = open_palette();
        type_text(&mut palette, "quit");

        assert_eq!(
            palette.handle_key(key(KeyCode::Enter)),
            PaletteOutcome::Run(PaletteAction::Quit)
        );
        assert_eq!(palette.handle_key(key(KeyCode::Esc)), PaletteOutcome::Close);
        assert_eq!(
            palette.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL)),
            PaletteOutcome::Close
        );
    }

    #[test]
    fn close_tab_entry_mirrors_ctrl_w() {
        let mut palette = open_palette();
        type_text(&mut palette, "close tab");

        let hit = palette.selected_match().expect("close tab entry");
        assert_eq!(hit.entry.label, "Close tab");
        assert_eq!(hit.entry.shortcut, "Ctrl+W");
        assert_eq!(
            palette.handle_key(key(KeyCode::Enter)),
            PaletteOutcome::Run(PaletteAction::CloseActiveTab)
        );
    }

    #[test]
    fn copy_entries_resolve_to_conversation_and_all_rows() {
        let mut palette = open_palette();
        type_text(&mut palette, "copy conversation");
        assert_eq!(
            palette.selected_match().unwrap().entry.action,
            PaletteAction::CopyConversation
        );
        assert_eq!(
            palette.handle_key(key(KeyCode::Enter)),
            PaletteOutcome::Run(PaletteAction::CopyConversation)
        );

        let mut palette = open_palette();
        type_text(&mut palette, "copy all rows");
        assert_eq!(
            palette.selected_match().unwrap().entry.action,
            PaletteAction::CopyAllRows
        );
        assert_eq!(
            palette.handle_key(key(KeyCode::Enter)),
            PaletteOutcome::Run(PaletteAction::CopyAllRows)
        );
    }

    #[test]
    fn enter_with_no_match_does_nothing() {
        let mut palette = open_palette();
        type_text(&mut palette, "zzzz");
        assert!(palette.matches.is_empty());

        assert_eq!(
            palette.handle_key(key(KeyCode::Enter)),
            PaletteOutcome::None
        );
    }

    #[test]
    fn rendering_shows_groups_query_and_highlights() {
        let mut palette = open_palette();
        type_text(&mut palette, "copy");
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, frame.area(), &palette, theme::selected()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }

        assert!(text.contains("commands"), "{text}");
        assert!(text.contains("copy"), "{text}");
        assert!(text.contains("Session"), "{text}");
        assert!(text.contains("Copy conversation"), "{text}");
        assert!(text.contains("Copy all rows"), "{text}");
        assert!(!text.contains("Next tab"), "filtered out: {text}");
    }
}
