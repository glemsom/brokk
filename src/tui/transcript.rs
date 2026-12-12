//! Structured transcript artifact and frame-level interaction registry.
//!
//! Rendering the transcript produces a [`TranscriptArtifact`]: the exact plain
//! text of every visible row, the styled spans used to draw it, and the
//! interactive hitboxes attached to rows. Copy, selection, links, and future
//! transcript controls all read from that one artifact, so they can never
//! disagree about what is on screen.
//!
//! [`InteractionRegistry`] composes the artifact's hitboxes with the shell's
//! active controls (tabs, trust copy) into screen space and resolves a mouse
//! position with explicit precedence: an open overlay wins, then active
//! controls, then the transcript itself. Drag-selection is handled by the shell
//! before hitbox activation, so a drag across a row always copies instead of
//! clicking whatever lives under the pointer.

use std::path::PathBuf;

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::markdown;
use super::selection::Selection;
use super::theme;
use super::{AgentTab, BlockKind};

/// Priority of a transcript hitbox (links, expand controls, code copy).
pub const PRIORITY_TRANSCRIPT: u8 = 1;
/// Priority of an active shell control (tabs, trust copy).
pub const PRIORITY_CONTROL: u8 = 2;
/// Priority of an open overlay (settings, pickers, mission control).
pub const PRIORITY_OVERLAY: u8 = 3;

/// One styled transcript row plus its exact plain copy text.
#[derive(Debug, Clone)]
pub struct TranscriptRow {
    /// Exact plain copy text for this row.
    pub text: String,
    /// Styled spans used to render the row.
    pub spans: Vec<Span<'static>>,
    /// Optional rich metadata (links and future inline controls).
    pub links: Vec<LinkRange>,
}

impl TranscriptRow {
    /// Builds a row from spans, deriving the plain copy text from them.
    pub fn from_spans(spans: Vec<Span<'static>>) -> Self {
        let text = spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        Self {
            text,
            spans,
            links: Vec::new(),
        }
    }
}

/// A span range inside a row that targets a link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRange {
    /// Start column (inclusive).
    pub start: usize,
    /// End column (exclusive).
    pub end: usize,
    /// What activating the link should do.
    pub target: LinkTarget,
}

/// Where a link points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    /// An `http(s)` URL.
    Url(String),
    /// A local file path.
    File(PathBuf),
}

/// What activating a hitbox does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitboxAction {
    /// Copy already-rendered plain text.
    Copy(String),
    /// Open a link target.
    OpenLink(LinkTarget),
    /// Expand a collapsible region keyed by stable identity.
    Expand {
        /// Stable expansion key.
        key: String,
    },
    /// Collapse a collapsible region keyed by stable identity.
    Collapse {
        /// Stable expansion key.
        key: String,
    },
    /// Retry a failed tool call.
    Retry {
        /// Stable provider tool-call id.
        call_id: String,
    },
    /// Switch to a tab.
    ActivateTab(usize),
    /// Focus a toast.
    FocusToast(usize),
    /// Focus a mission-control card.
    MissionCard(usize),
}

/// A clickable rectangle in either transcript or screen space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hitbox {
    /// Covered rectangle.
    pub rect: Rect,
    /// What a click does.
    pub action: HitboxAction,
    /// Precedence; higher wins. See [`PRIORITY_OVERLAY`] and friends.
    pub priority: u8,
    /// Paint order; breaks ties between same-priority hitboxes.
    pub z: u8,
}

/// The structured result of rendering one transcript.
#[derive(Debug, Clone, Default)]
pub struct TranscriptArtifact {
    /// Every display row, in order.
    pub rows: Vec<TranscriptRow>,
    /// Hitboxes in transcript row/column space (`rect.y` is the row index).
    pub hitboxes: Vec<Hitbox>,
}

impl TranscriptArtifact {
    /// An artifact containing just the rows.
    pub fn from_rows(rows: Vec<TranscriptRow>) -> Self {
        Self {
            rows,
            hitboxes: Vec::new(),
        }
    }

    /// The exact plain rows, joined for copy/selection.
    pub fn plain_rows(&self) -> Vec<String> {
        self.rows.iter().map(|row| row.text.clone()).collect()
    }

    /// Converts transcript-relative hitboxes into screen space for `area`,
    /// culling anything scrolled out of view or clipped at the edges.
    pub fn screen_hitboxes(&self, area: Rect, scroll: usize) -> Vec<Hitbox> {
        if area.width == 0 || area.height == 0 {
            return Vec::new();
        }
        self.hitboxes
            .iter()
            .filter_map(|hitbox| {
                let row = hitbox.rect.y as usize;
                let visible_row = row.checked_sub(scroll)?;
                if visible_row >= area.height as usize {
                    return None;
                }
                let x = area.x.checked_add(hitbox.rect.x)?;
                let y = area.y.checked_add(visible_row as u16)?;
                if x >= area.right() {
                    return None;
                }
                let width = hitbox.rect.width.min(area.right() - x);
                let height = hitbox.rect.height.min(1);
                if width == 0 || height == 0 {
                    return None;
                }
                Some(Hitbox {
                    rect: Rect::new(x, y, width, height),
                    action: hitbox.action.clone(),
                    priority: hitbox.priority,
                    z: hitbox.z,
                })
            })
            .collect()
    }
}

/// Screen-space hitboxes for the current frame, rebuilt during rendering.
#[derive(Debug, Clone, Default)]
pub struct InteractionRegistry {
    /// Screen-space hitboxes.
    pub hitboxes: Vec<Hitbox>,
    frame: Rect,
}

impl InteractionRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a frame. A changed frame size drops last frame's hitboxes so a
    /// resize can never leave stale controls clickable.
    pub fn begin_frame(&mut self, frame: Rect) {
        if self.frame != frame {
            self.hitboxes.clear();
        }
        self.frame = frame;
    }

    /// Removes every hitbox.
    pub fn clear(&mut self) {
        self.hitboxes.clear();
    }

    /// Adds one hitbox.
    pub fn push(&mut self, hitbox: Hitbox) {
        self.hitboxes.push(hitbox);
    }

    /// Adds a batch of hitboxes.
    pub fn extend(&mut self, hitboxes: impl IntoIterator<Item = Hitbox>) {
        self.hitboxes.extend(hitboxes);
    }

    /// Returns the highest-precedence hitbox under `column`/`row`.
    ///
    /// Overlays beat active controls, which beat transcript hitboxes. Ties are
    /// broken by `z`, then by insertion order (later wins).
    pub fn hit(&self, column: u16, row: u16) -> Option<&Hitbox> {
        if !self.frame.contains((column, row).into()) {
            return None;
        }
        self.hitboxes
            .iter()
            .enumerate()
            .filter(|(_, hitbox)| hitbox.rect.contains((column, row).into()))
            .max_by_key(|(index, hitbox)| (hitbox.priority, hitbox.z, *index))
            .map(|(_, hitbox)| hitbox)
    }
}

fn blank_row() -> TranscriptRow {
    TranscriptRow {
        text: String::new(),
        spans: Vec::new(),
        links: Vec::new(),
    }
}

pub(crate) fn plain_row(text: impl Into<String>, style: Style) -> TranscriptRow {
    let text = text.into();
    TranscriptRow {
        spans: vec![Span::styled(text.clone(), style)],
        text,
        links: Vec::new(),
    }
}

fn spans_row(spans: Vec<Span<'static>>) -> TranscriptRow {
    TranscriptRow::from_spans(spans)
}

/// Centers a span line inside `width`, preserving each span's style.
fn centered_row(mut spans: Vec<Span<'static>>, width: usize) -> TranscriptRow {
    let used: usize = spans.iter().map(|span| span.content.width()).sum();
    let pad = width.saturating_sub(used) / 2;
    if pad > 0 {
        spans.insert(0, Span::raw(" ".repeat(pad)));
    }
    spans_row(spans)
}

const WORDMARK: [&str; 5] = [
    "  ██████  ██████   ██████  ██   ██ ██   ██  ",
    "  ██   ██ ██   ██ ██    ██ ██  ██  ██  ██   ",
    "  ██████  ██████  ██    ██ █████   █████    ",
    "  ██   ██ ██   ██ ██    ██ ██  ██  ██  ██   ",
    "  ██████  ██   ██  ██████  ██   ██ ██   ██  ",
];

/// The designed empty state: wordmark, welcome, hints, and the current
/// workspace/posture. Lines are centered and padded to `width`.
pub fn welcome_rows(
    width: usize,
    height: usize,
    workspace: &str,
    posture: &str,
) -> TranscriptArtifact {
    let mut rows = Vec::new();
    let wide = width >= 52 && height >= 18;
    // A single quiet row gives the landing page breathing room without
    // pushing the wordmark into the middle of a tall terminal.
    let top_pad = usize::from(height >= 10);
    for _ in 0..top_pad {
        rows.push(blank_row());
    }

    if wide {
        for line in WORDMARK {
            rows.push(centered_row(
                vec![Span::styled(line, theme::accent_bold())],
                width,
            ));
        }
    } else {
        rows.push(centered_row(
            vec![Span::styled("◈  B R O K K  ◈", theme::accent_bold())],
            width,
        ));
    }
    rows.push(centered_row(
        vec![Span::styled(
            "terminal-native coding assistant",
            theme::muted(),
        )],
        width,
    ));
    rows.push(blank_row());
    rows.push(centered_row(
        vec![Span::styled("Ready when you are.", theme::text())],
        width,
    ));
    rows.push(blank_row());
    let hints = if width >= 60 {
        Line::from(vec![
            Span::styled("Enter", theme::accent()),
            Span::styled(" send    ", theme::muted()),
            Span::styled("@", theme::accent()),
            Span::styled(" files    ", theme::muted()),
            Span::styled("/", theme::accent()),
            Span::styled(" skills    ", theme::muted()),
            Span::styled("⇧Enter", theme::accent()),
            Span::styled(" newline", theme::muted()),
        ])
    } else if width >= 36 {
        Line::from(vec![
            Span::styled("Enter", theme::accent()),
            Span::styled(" send  ·  ", theme::muted()),
            Span::styled("@", theme::accent()),
            Span::styled(" files  ·  ", theme::muted()),
            Span::styled("/", theme::accent()),
            Span::styled(" skills", theme::muted()),
        ])
    } else {
        Line::from(vec![
            Span::styled("Enter", theme::accent()),
            Span::styled(" send  ·  ", theme::muted()),
            Span::styled("@", theme::accent()),
            Span::styled(" files", theme::muted()),
        ])
    };
    rows.push(centered_row(hints.spans, width));
    rows.push(blank_row());
    let posture_text = if posture.eq_ignore_ascii_case("bubblewrap") {
        "bubblewrap · isolated"
    } else {
        "unsafe · no sandbox"
    };
    let posture_style = if posture.eq_ignore_ascii_case("bubblewrap") {
        theme::healthy()
    } else {
        theme::warn()
    };
    if width >= 76 {
        rows.push(centered_row(
            vec![
                Span::styled("workspace  ", theme::muted()),
                Span::styled(workspace.to_string(), theme::faint()),
                Span::styled("    sandbox  ", theme::muted()),
                Span::styled(posture_text, posture_style),
            ],
            width,
        ));
    } else {
        rows.push(centered_row(
            vec![
                Span::styled("workspace  ", theme::muted()),
                Span::styled(workspace.to_string(), theme::faint()),
            ],
            width,
        ));
        rows.push(centered_row(
            vec![
                Span::styled("sandbox  ", theme::muted()),
                Span::styled(posture_text, posture_style),
            ],
            width,
        ));
    }
    TranscriptArtifact::from_rows(rows)
}

/// Classifies an error for the block header. Provider, network, and harness
/// failures read differently but stay calm — never a raw stack dump.
pub(crate) fn error_heading(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    if lower.contains("network")
        || lower.contains("connect")
        || lower.contains("dns")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("offline")
    {
        "⇅ network error"
    } else if lower.contains("provider")
        || lower.contains("api ")
        || lower.contains("model")
        || lower.contains("http")
        || lower.contains("unauthorized")
        || lower.contains("context window")
    {
        "◆ provider error"
    } else if lower.contains("sandbox")
        || lower.contains("bwrap")
        || lower.contains("harness")
        || lower.contains("socket")
    {
        "⚙ harness error"
    } else {
        "✖ error"
    }
}

fn append_block_rows(artifact: &mut TranscriptArtifact, kind: BlockKind, body: &str, width: usize) {
    let (header, header_style, body_style, gutter_style) = match kind {
        BlockKind::Welcome => (
            "✦ brokk",
            theme::accent_bold(),
            theme::text(),
            theme::border(),
        ),
        BlockKind::User => (
            "▸ you",
            theme::accent_bold(),
            theme::text(),
            theme::accent_dim(),
        ),
        BlockKind::Assistant => (
            "◆ brokk",
            theme::accent_bold(),
            theme::text(),
            theme::border(),
        ),
        BlockKind::Tool => (
            "⌘ bash",
            theme::accent_bold(),
            theme::faint(),
            theme::accent_dim(),
        ),
        BlockKind::Error => (
            error_heading(body),
            theme::error().add_modifier(Modifier::BOLD),
            theme::text(),
            theme::error(),
        ),
        BlockKind::Notice => (
            "• notice",
            theme::warn().add_modifier(Modifier::BOLD),
            theme::warn(),
            theme::warn(),
        ),
        BlockKind::Skill => (
            "✦ skill",
            theme::context().add_modifier(Modifier::BOLD),
            theme::context(),
            theme::context(),
        ),
    };
    artifact.rows.push(plain_row(header, header_style));

    if kind == BlockKind::Assistant {
        for markdown::MarkdownRow {
            spans,
            copy,
            wrappable,
        } in markdown::render_code_aware(body, body_style, width as u16)
        {
            if wrappable {
                let line = Line::from(spans);
                for wrapped in wrap_line_spans(&line, width) {
                    artifact.rows.push(TranscriptRow::from_spans(wrapped));
                }
            } else {
                if let Some(copy) = copy {
                    artifact.hitboxes.push(Hitbox {
                        rect: Rect::new(
                            copy.start.min(u16::MAX as usize) as u16,
                            artifact.rows.len().min(u16::MAX as usize) as u16,
                            copy.width.min(u16::MAX as usize) as u16,
                            1,
                        ),
                        action: HitboxAction::Copy(copy.text),
                        priority: PRIORITY_TRANSCRIPT,
                        z: 0,
                    });
                }
                artifact.rows.push(TranscriptRow::from_spans(spans));
            }
        }
    } else {
        for line in body.split('\n') {
            for wrapped in wrap_text(line, width.saturating_sub(2)) {
                artifact.rows.push(spans_row(vec![
                    Span::styled("│ ", gutter_style),
                    Span::styled(wrapped, body_style),
                ]));
            }
        }
    }
    artifact.rows.push(blank_row());
}

/// Builds the structured artifact for one agent tab at `width` columns.
pub fn build_transcript_rows(tab: &AgentTab, width: usize) -> TranscriptArtifact {
    let mut artifact = TranscriptArtifact::default();
    for block in &tab.blocks {
        append_block_rows(&mut artifact, block.kind, &block.body, width);
    }
    if let Some(streaming) = &tab.streaming {
        append_block_rows(&mut artifact, BlockKind::Assistant, streaming, width);
    }
    if artifact.rows.is_empty() {
        artifact.rows.push(blank_row());
    }
    artifact
}

/// Wraps a styled markdown line to `width` columns, preserving span styles.
pub(crate) fn wrap_line_spans(line: &Line<'static>, width: usize) -> Vec<Vec<Span<'static>>> {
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

/// Applies the drag-selection highlight to one transcript row.
pub fn styled_transcript_row(
    row: &TranscriptRow,
    index: usize,
    selection: &Selection,
) -> Line<'static> {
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
pub fn tool_block_body(command: &str, outcome: &crate::bash::BashOutcome) -> String {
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

    fn hit(rect: Rect, priority: u8, z: u8, action: HitboxAction) -> Hitbox {
        Hitbox {
            rect,
            action,
            priority,
            z,
        }
    }

    #[test]
    fn row_text_is_exactly_the_concatenated_spans() {
        let row = TranscriptRow::from_spans(vec![
            Span::styled("▸ ", theme::accent_bold()),
            Span::styled("hello world", theme::text()),
        ]);
        assert_eq!(row.text, "▸ hello world");
        assert_eq!(
            row.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            row.text
        );
    }

    #[test]
    fn welcome_artifact_plain_rows_match_their_spans() {
        let artifact = welcome_rows(80, 30, "/tmp/work", "bubblewrap");
        assert!(!artifact.rows.is_empty());
        for row in &artifact.rows {
            let from_spans: String = row.spans.iter().map(|span| span.content.as_ref()).collect();
            assert_eq!(row.text, from_spans);
        }
    }

    #[test]
    fn registry_prefers_overlays_then_controls_then_transcript() {
        let area = Rect::new(0, 0, 40, 20);
        let rect = Rect::new(2, 3, 5, 1);
        let mut registry = InteractionRegistry::new();
        registry.begin_frame(area);
        registry.push(hit(
            rect,
            PRIORITY_TRANSCRIPT,
            9,
            HitboxAction::Expand { key: "code".into() },
        ));
        registry.push(hit(rect, PRIORITY_CONTROL, 1, HitboxAction::ActivateTab(1)));
        registry.push(hit(rect, PRIORITY_OVERLAY, 0, HitboxAction::FocusToast(0)));

        assert_eq!(registry.hit(3, 3).unwrap().priority, PRIORITY_OVERLAY);

        registry.hitboxes.retain(|h| h.priority != PRIORITY_OVERLAY);
        assert_eq!(
            registry.hit(3, 3).unwrap().action,
            HitboxAction::ActivateTab(1)
        );

        registry.hitboxes.retain(|h| h.priority != PRIORITY_CONTROL);
        assert_eq!(
            registry.hit(3, 3).unwrap().action,
            HitboxAction::Expand { key: "code".into() }
        );

        assert!(registry.hit(20, 10).is_none());
    }

    #[test]
    fn registry_breaks_priority_ties_by_z_then_insertion() {
        let area = Rect::new(0, 0, 20, 10);
        let rect = Rect::new(1, 1, 3, 1);
        let mut registry = InteractionRegistry::new();
        registry.begin_frame(area);
        registry.push(hit(rect, PRIORITY_CONTROL, 1, HitboxAction::ActivateTab(0)));
        registry.push(hit(rect, PRIORITY_CONTROL, 2, HitboxAction::ActivateTab(1)));
        registry.push(hit(rect, PRIORITY_CONTROL, 2, HitboxAction::ActivateTab(2)));
        assert_eq!(
            registry.hit(2, 1).unwrap().action,
            HitboxAction::ActivateTab(2)
        );
    }

    #[test]
    fn stale_hitboxes_are_dropped_when_the_frame_resizes() {
        let mut registry = InteractionRegistry::new();
        registry.begin_frame(Rect::new(0, 0, 40, 20));
        registry.push(hit(
            Rect::new(0, 0, 40, 20),
            PRIORITY_CONTROL,
            0,
            HitboxAction::ActivateTab(1),
        ));
        assert!(registry.hit(5, 5).is_some());

        // A resize before the next frame drops last frame's controls.
        registry.begin_frame(Rect::new(0, 0, 10, 4));
        assert!(registry.hitboxes.is_empty());
        assert!(registry.hit(5, 5).is_none());

        // A position outside the current frame never hits, even if a hitbox
        // somehow survived.
        registry.push(hit(
            Rect::new(0, 0, 80, 40),
            PRIORITY_CONTROL,
            0,
            HitboxAction::ActivateTab(1),
        ));
        assert!(registry.hit(20, 10).is_none());
    }

    fn assistant_tab(body: &str) -> AgentTab {
        let mut tab = AgentTab::new("main", "main");
        tab.blocks.push(super::super::TranscriptBlock {
            kind: BlockKind::Assistant,
            body: body.to_string(),
        });
        tab
    }

    #[test]
    fn code_card_hitbox_copies_exact_code_and_rows_stay_plain() {
        let code = "fn main() {\n    println!(\"hi\");\n}";
        let tab = assistant_tab(&format!("```rust title=src/main.rs\n{code}\n```\n"));
        let artifact = build_transcript_rows(&tab, 80);

        let copy = artifact
            .hitboxes
            .iter()
            .find_map(|hitbox| match &hitbox.action {
                HitboxAction::Copy(text) => Some((hitbox, text)),
                _ => None,
            })
            .expect("code card copy hitbox");
        assert_eq!(copy.1, code);
        assert_eq!(copy.0.priority, PRIORITY_TRANSCRIPT);
        assert!(copy.0.rect.width > 0);

        let visible = artifact.plain_rows().join("\n");
        assert!(visible.contains("rust"), "{visible}");
        assert!(visible.contains("src/main.rs"), "{visible}");
        assert!(visible.contains("3 lines"), "{visible}");
        assert!(!visible.contains('\u{1b}'), "escape sequence in rows");
        for row in &artifact.rows {
            assert!(row.links.is_empty(), "code rows must not carry links");
        }
    }

    #[test]
    fn diff_card_copies_the_original_patch_text() {
        let patch = "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n-old();\n+new();";
        let tab = assistant_tab(&format!("```diff\n{patch}\n```\n"));
        let artifact = build_transcript_rows(&tab, 80);

        let copied = artifact
            .hitboxes
            .iter()
            .find_map(|hitbox| match &hitbox.action {
                HitboxAction::Copy(text) => Some(text.clone()),
                _ => None,
            })
            .expect("diff copy hitbox");
        assert_eq!(copied, patch);
        let visible = artifact.plain_rows().join("\n");
        assert!(visible.contains("+new();"), "{visible}");
        assert!(visible.contains("-old();"), "{visible}");
    }

    #[test]
    fn transcript_hitboxes_map_into_screen_space_and_scroll_out() {
        let mut artifact = TranscriptArtifact::default();
        artifact.hitboxes.push(hit(
            Rect::new(3, 2, 4, 1),
            PRIORITY_TRANSCRIPT,
            0,
            HitboxAction::Copy("x".into()),
        ));
        let area = Rect::new(10, 5, 30, 6);

        let at_top = artifact.screen_hitboxes(area, 0);
        assert_eq!(at_top.len(), 1);
        assert_eq!(at_top[0].rect, Rect::new(13, 7, 4, 1));

        assert!(artifact.screen_hitboxes(area, 3).is_empty());
    }
}
