//! Structured transcript artifact and frame-level interaction registry.
//!
//! Rendering the transcript produces a [`TranscriptArtifact`]: the exact plain
//! text of every visible row, the styled spans used to draw it, and the
//! interactive hitboxes attached to rows. Copy, selection, links, and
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
use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::inline_images::{self, InlineImage};
use super::markdown;
use super::selection::{Selection, WrapJoin};
use super::tab_session::{TabSessionSnapshot, TranscriptBlock};
use super::theme;
use super::{AgentTab, BlockKind};
use crate::attachment::Attachment;
use crate::bash::BashOutcome;

/// The glyph that marks every `bash` call. The tool card header, the compact
/// call row, and a replayed block's expanded header all paint this one glyph.
const TOOL_GLYPH: &str = "⌘";

const HEADER_ACTIONS_MIN_WIDTH: usize = 60;
const HEADER_RETRY_MIN_WIDTH: usize = 40;
const HEADER_TIMEOUT_MIN_WIDTH: usize = 80;

/// How one `bash` call should appear in the transcript.
///
/// This is the single presentation decision: callers and follow-on affordances
/// should ask [`ToolCard::presentation`] rather than re-deriving the rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolCallPresentation {
    /// An unexpanded call collapses to one row in every state, including while
    /// it runs and after a failure.
    CompactRow,
    /// Expanded calls keep the full framed card.
    Card,
}

/// The output preview a card body renders for one outcome.
///
/// This is the single preview-selection policy; the renderer consumes it rather
/// than slicing output lines itself. It exists so the outcome-shaped rules are
/// testable without going through a full transcript render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ToolOutputPreview {
    /// Nothing to show: empty output.
    None,
    /// Non-inline output is represented by its capture-file pointer only.
    Pointer(PathBuf),
    /// Expanded output shows every line.
    All(Vec<String>),
}

impl ToolOutputPreview {
    fn total_lines(&self) -> usize {
        match self {
            Self::None | Self::Pointer(_) => 0,
            Self::All(lines) => lines.len(),
        }
    }
}

/// Structured state for one `bash` tool call rendered as a status card.
///
/// The card keeps its own start instant so a finish event can update the same
/// block without losing the running timer. `fixed_elapsed` lets snapshots and
/// deterministic tests pin the elapsed text instead of reading the wall clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCard {
    /// Stable provider call id; also the expansion key.
    pub call_id: String,
    /// The exact command, copied without the `$ ` prompt or card chrome.
    pub command: String,
    /// The description from [`ToolCallStarted`], used as the card label when
    /// non-blank.
    ///
    /// [`ToolCallStarted`]: crate::agent::AgentEvent::ToolCallStarted
    pub description: String,
    /// Effective timeout advertised when the call started.
    pub timeout_secs: u64,
    /// When the call started, recorded from [`ToolCallStarted`].
    ///
    /// [`ToolCallStarted`]: crate::agent::AgentEvent::ToolCallStarted
    pub started: Instant,
    /// Optional fixed elapsed time for deterministic rendering.
    pub fixed_elapsed: Option<Duration>,
    pub outcome: Option<BashOutcome>,
}

impl ToolCard {
    /// Creates a running card, capturing the current instant.
    pub fn new(call_id: impl Into<String>, command: impl Into<String>, timeout_secs: u64) -> Self {
        Self {
            call_id: call_id.into(),
            command: command.into(),
            description: String::new(),
            timeout_secs,
            started: Instant::now(),
            fixed_elapsed: None,
            outcome: None,
        }
    }

    /// Blank descriptions are treated as absent when rendered.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// The first trimmed description line, or `None` when none was supplied.
    pub(crate) fn description_label(&self) -> Option<&str> {
        let description = self.description.trim();
        if description.is_empty() {
            return None;
        }
        Some(description.lines().next().unwrap_or_default().trim())
    }

    /// The primary label: description when present, else the command's first line.
    pub(crate) fn label(&self) -> &str {
        self.description_label()
            .unwrap_or_else(|| self.command.lines().next().unwrap_or(""))
    }

    /// Pins the elapsed time for deterministic rendering/snapshots.
    pub fn with_fixed_elapsed(mut self, elapsed: Duration) -> Self {
        self.fixed_elapsed = Some(elapsed);
        self
    }

    /// Marks the call complete and freezes its elapsed time.
    ///
    /// A finished call's duration must not keep growing on every re-render; a
    /// pinned [`fixed_elapsed`](Self::fixed_elapsed) (tests, snapshots) wins.
    pub fn finish(&mut self, outcome: BashOutcome) {
        if self.fixed_elapsed.is_none() {
            self.fixed_elapsed = Some(self.started.elapsed());
        }
        self.outcome = Some(outcome);
    }

    pub fn elapsed(&self, now: Instant) -> Duration {
        self.fixed_elapsed
            .unwrap_or_else(|| now.saturating_duration_since(self.started))
    }

    pub fn is_running(&self) -> bool {
        self.outcome.is_none()
    }

    pub fn key(&self) -> &str {
        &self.call_id
    }

    /// Whether this call finished with a quiet success.
    ///
    /// Timeouts and interrupts report exit 124, so [`tool_call_failed`] covers
    /// them; the explicit flags keep the predicate honest if that changes.
    pub(crate) fn is_quiet_success(&self) -> bool {
        self.outcome.as_ref().is_some_and(is_quiet_success_outcome)
    }

    /// Chooses the one presentation for this call's expansion.
    ///
    /// Every call starts collapsed; expanding it restores the framed card.
    pub(crate) fn presentation(&self, expanded: bool) -> ToolCallPresentation {
        if expanded {
            ToolCallPresentation::Card
        } else {
            ToolCallPresentation::CompactRow
        }
    }
}

pub fn format_elapsed(elapsed: Duration) -> String {
    format!("{:.1}s", elapsed.as_secs_f64())
}

/// Whether a completed outcome represents a failed call worth retrying.
///
/// `exit_code` is `None` when a signal Brokk did not send killed the process;
/// timeouts and interrupts both report exit 124, so they count as failures too.
pub fn tool_call_failed(outcome: &BashOutcome) -> bool {
    !matches!(outcome.exit_code, Some(0))
}

fn is_quiet_success_outcome(outcome: &BashOutcome) -> bool {
    !tool_call_failed(outcome) && !outcome.interrupted && !outcome.timed_out
}

/// Stable per-call data needed to retry a failed `bash` call after its turn
/// ends, keyed by provider call id on the tab.
///
/// Retry never re-runs the shell from the UI: it builds a compact message with
/// the original command and a short failure summary, then starts a normal
/// agent turn through [`crate::tui::App::start_turn_in`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryCall {
    pub call_id: String,
    pub command: String,
    pub outcome: BashOutcome,
}

impl RetryCall {
    pub fn new(
        call_id: impl Into<String>,
        command: impl Into<String>,
        outcome: BashOutcome,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            command: command.into(),
            outcome,
        }
    }

    /// A compact one-line failure summary (exit code, signal, timeout, or
    /// interrupt).
    pub fn summary(&self) -> String {
        let outcome = &self.outcome;
        if outcome.interrupted {
            "interrupted".to_string()
        } else if outcome.timed_out {
            "timed out (exit 124)".to_string()
        } else if let Some(code) = outcome.exit_code {
            format!("exit {code}")
        } else if let Some(signal) = outcome.signal {
            format!("signal {signal}")
        } else {
            "failed".to_string()
        }
    }

    /// The first non-empty output lines, capped for a compact retry message.
    pub fn error_lines(&self) -> Vec<String> {
        let lines = if self.outcome.inline {
            tool_output_lines(&self.outcome)
        } else {
            Vec::new()
        };
        lines
            .into_iter()
            .filter(|line| !line.trim().is_empty())
            .take(RETRY_ERROR_LINES)
            .map(|line| {
                if line.chars().count() > RETRY_ERROR_LINE_WIDTH {
                    let mut shortened: String = line.chars().take(RETRY_ERROR_LINE_WIDTH).collect();
                    shortened.push('…');
                    shortened
                } else {
                    line
                }
            })
            .collect()
    }

    /// Builds the visible user message a retry starts a turn with.
    pub fn prompt(&self) -> String {
        let mut prompt =
            String::from("Retry this failed bash call. Diagnose the failure and try again.\n\n");
        prompt.push_str("Command:\n");
        prompt.push_str(&self.command);
        prompt.push_str("\n\nFailure: ");
        prompt.push_str(&self.summary());
        let lines = self.error_lines();
        if !lines.is_empty() {
            prompt.push_str("\nFirst output lines:\n");
            for line in lines {
                prompt.push_str(&line);
                prompt.push('\n');
            }
        }
        prompt.pop();
        prompt
    }
}

pub const RETRY_ERROR_LINES: usize = 3;
pub const RETRY_ERROR_LINE_WIDTH: usize = 200;

/// Extracts the plain output lines a completed card should show.
pub fn tool_output_lines(outcome: &BashOutcome) -> Vec<String> {
    if !outcome.inline {
        return outcome
            .path
            .as_ref()
            .map(|path| vec![format!("→ {}", path.display())])
            .unwrap_or_default();
    }
    let content = outcome
        .output
        .split_once("\n\n")
        .map(|(_, content)| content)
        .unwrap_or(outcome.output.as_str());
    content
        .lines()
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
}

/// Chooses the output preview a card body should render.
///
/// The outcome decides the shape: non-inline output always points at its
/// capture file; empty output shows nothing; inline output shows every line.
pub(crate) fn tool_output_preview(outcome: &BashOutcome) -> ToolOutputPreview {
    if !outcome.inline {
        return match &outcome.path {
            Some(path) => ToolOutputPreview::Pointer(path.clone()),
            None => ToolOutputPreview::None,
        };
    }
    let lines = tool_output_lines(outcome);
    if lines.iter().all(|line| line.trim().is_empty()) {
        return ToolOutputPreview::None;
    }
    ToolOutputPreview::All(lines)
}

/// The short result hint shown at the end of a quiet tool row.
///
/// Non-inline output points at its capture file; otherwise the hint is the
/// capture's line count, falling back to bytes for a single unterminated line.
fn compact_tool_hint(outcome: &BashOutcome) -> Option<String> {
    if !outcome.inline {
        return outcome
            .path
            .as_ref()
            .map(|path| format!("→ {}", path.display()));
    }
    if outcome.lines == 0 {
        if outcome.bytes == 0 {
            return None;
        }
        let noun = if outcome.bytes == 1 { "byte" } else { "bytes" };
        return Some(format!("{} {noun}", outcome.bytes));
    }
    let noun = if outcome.lines == 1 { "line" } else { "lines" };
    Some(format!("{} {noun}", outcome.lines))
}

/// Appends one call's single compact row and its whole-row expand hitbox.
struct CompactCallRow<'a> {
    command: &'a str,
    status: &'a str,
    status_style: Style,
    hint: Option<&'a str>,
    action: Option<HitboxAction>,
}

/// Appends one compact call row: command, status, and hint.
///
/// Shared by live tool cards and replayed tool blocks. The hint is kept
/// whenever it fits and the command is clipped to make room; at the narrowest
/// widths only the status badge survives.
fn append_compact_call_row(
    artifact: &mut TranscriptArtifact,
    width: usize,
    row: CompactCallRow<'_>,
) {
    let CompactCallRow {
        command,
        status,
        status_style,
        hint,
        action,
    } = row;
    let row_index = artifact.rows.len();
    let width = width.max(1);
    let prefix = format!("{TOOL_GLYPH} ");
    let separator = " · ";
    let base = prefix.width() + separator.width() + status.width();

    let mut spans = Vec::new();
    if width < base {
        // No room for the command; the status is the last thing to survive.
        spans.push(Span::styled(
            markdown::clip_to_width(status, width),
            status_style,
        ));
    } else {
        let hint = hint.filter(|hint| base + separator.width() + hint.width() <= width);
        let hint_width = hint
            .as_ref()
            .map_or(0, |hint| separator.width() + hint.width());
        let command_width = width.saturating_sub(base + hint_width);
        spans.push(Span::styled(prefix, theme::accent_dim()));
        spans.push(Span::styled(
            markdown::clip_to_width(command, command_width),
            theme::faint(),
        ));
        spans.push(Span::styled(separator, theme::border()));
        spans.push(Span::styled(status.to_string(), status_style));
        if let Some(hint) = hint {
            spans.push(Span::styled(separator, theme::border()));
            spans.push(Span::styled(hint.to_string(), theme::muted()));
        }
    }
    artifact.rows.push(spans_row(spans));
    if let Some(action) = action {
        artifact.hitboxes.push(Hitbox {
            rect: Rect::new(
                0,
                row_index.min(u16::MAX as usize) as u16,
                width.min(u16::MAX as usize) as u16,
                1,
            ),
            action,
            priority: PRIORITY_TRANSCRIPT,
            z: 1,
        });
    }
}

fn append_compact_tool_row(
    artifact: &mut TranscriptArtifact,
    card: &ToolCard,
    width: usize,
    now: Instant,
) {
    let status_kind = tool_status_kind(card);
    let status = compact_status_text(status_kind, &format_elapsed(card.elapsed(now)));
    let label = card.label();
    let hint = card
        .outcome
        .as_ref()
        .filter(|_| card.is_quiet_success())
        .and_then(compact_tool_hint);
    append_compact_call_row(
        artifact,
        width,
        CompactCallRow {
            command: label,
            status: &status,
            status_style: tool_status_style(status_kind),
            hint: hint.as_deref(),
            action: Some(HitboxAction::Expand {
                key: card.key().to_string(),
            }),
        },
    );
}

pub const PRIORITY_TRANSCRIPT: u8 = 1;
pub const PRIORITY_CONTROL: u8 = 2;
pub const PRIORITY_OVERLAY: u8 = 3;

/// One styled transcript row plus its exact plain copy text.
#[derive(Debug, Clone)]
pub struct TranscriptRow {
    pub text: String,
    pub spans: Vec<Span<'static>>,
    pub links: Vec<LinkRange>,
    /// How this row joins the previous row when copied across a soft wrap.
    pub join: WrapJoin,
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
            join: WrapJoin::Hard,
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
    Url(String),
    File(PathBuf),
}

/// What activating a hitbox does.
///
/// Hitbox actions are commands too: activation feeds the same dispatcher as
/// keyboard and palette input.
pub use crate::tui::input::Command as HitboxAction;

/// A clickable rectangle in either transcript or screen space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hitbox {
    pub rect: Rect,
    pub action: HitboxAction,
    /// Precedence; higher wins. See [`PRIORITY_OVERLAY`] and friends.
    pub priority: u8,
    /// Paint order; breaks ties between same-priority hitboxes.
    pub z: u8,
}

/// The structured result of rendering one transcript.
#[derive(Debug, Clone, Default)]
pub struct TranscriptArtifact {
    pub rows: Vec<TranscriptRow>,
    /// Hitboxes in transcript row/column space (`rect.y` is the row index).
    pub hitboxes: Vec<Hitbox>,
    /// Inline image blocks reserved in the rows, in display order.
    pub images: Vec<InlineImage>,
}

impl TranscriptArtifact {
    pub fn from_rows(rows: Vec<TranscriptRow>) -> Self {
        Self {
            rows,
            hitboxes: Vec::new(),
            images: Vec::new(),
        }
    }

    pub fn plain_rows(&self) -> Vec<String> {
        self.rows.iter().map(|row| row.text.clone()).collect()
    }

    /// How each row joins the row before it when reconstructing copied text.
    pub fn row_joins(&self) -> Vec<WrapJoin> {
        self.rows.iter().map(|row| row.join).collect()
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
                let top = hitbox.rect.y as isize - scroll as isize;
                let bottom = top.saturating_add(hitbox.rect.height as isize);
                let visible_top = top.max(0);
                let visible_bottom = bottom.min(area.height as isize);
                if visible_bottom <= visible_top {
                    return None;
                }
                let x = area.x.checked_add(hitbox.rect.x)?;
                let y = area.y.checked_add(visible_top as u16)?;
                if x >= area.right() {
                    return None;
                }
                let width = hitbox.rect.width.min(area.right() - x);
                let height = (visible_bottom - visible_top) as u16;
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
    pub hitboxes: Vec<Hitbox>,
    frame: Rect,
}

impl InteractionRegistry {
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

    pub fn clear(&mut self) {
        self.hitboxes.clear();
    }

    pub fn push(&mut self, hitbox: Hitbox) {
        self.hitboxes.push(hitbox);
    }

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
        join: WrapJoin::Hard,
    }
}

pub(crate) fn plain_row(text: impl Into<String>, style: Style) -> TranscriptRow {
    let text = text.into();
    TranscriptRow {
        spans: vec![Span::styled(text.clone(), style)],
        text,
        links: Vec::new(),
        join: WrapJoin::Hard,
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

/// One machine/event voice in the transcript: the badge a non-conversation
/// block paints and the rail drawn beside its plain-text body.
///
/// Conversation turns are composed by dedicated renderers and carry no speaker
/// badge; only event and status blocks need naming.
struct Speaker {
    /// One-cell glyph naming the event.
    marker: &'static str,
    /// Name shown after the marker.
    label: &'static str,
    style: Style,
    /// Style of the rail drawn beside the block's body.
    gutter: Style,
}

impl Speaker {
    /// Resolves the event voice for `kind`, or `None` for conversation turns.
    fn event(kind: BlockKind, body: &str) -> Option<Self> {
        match kind {
            BlockKind::Assistant | BlockKind::User | BlockKind::Welcome => None,
            BlockKind::Tool => Some(Self {
                marker: TOOL_GLYPH,
                label: "BASH",
                style: theme::accent_bold(),
                gutter: theme::accent_dim(),
            }),
            BlockKind::Error => {
                let (marker, label) = error_kind(body);
                Some(Self {
                    marker,
                    label,
                    style: theme::error().add_modifier(Modifier::BOLD),
                    gutter: theme::error(),
                })
            }
            BlockKind::Notice => Some(Self {
                marker: "•",
                label: "NOTICE",
                style: theme::warn().add_modifier(Modifier::BOLD),
                gutter: theme::warn(),
            }),
            BlockKind::Skill => Some(Self {
                marker: "✦",
                label: "SKILL",
                style: theme::context().add_modifier(Modifier::BOLD),
                gutter: theme::context(),
            }),
        }
    }
}

/// Builds one compact event badge row: a marker followed by the event name.
fn speaker_row(marker: &str, label: &str, style: Style) -> TranscriptRow {
    TranscriptRow::from_spans(vec![
        Span::styled(format!("{marker} "), style),
        Span::styled(label.to_string(), style),
    ])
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
        // The wordmark is the landing page's hero: a vertical cyan→violet
        // ramp makes the block read as one lit object rather than five
        // unrelated rows of accent text.
        let colors = theme::ramp(theme::ACCENT, theme::CONTEXT, WORDMARK.len());
        for (line, color) in WORDMARK.iter().zip(colors) {
            rows.push(centered_row(
                vec![Span::styled(
                    *line,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                )],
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
    // The sandbox guarantee is write-scope, not isolation: the host root is
    // read-only, but network, processes, and host reads are not hidden.
    let posture_text = if posture.eq_ignore_ascii_case("bubblewrap") {
        "bubblewrap · read-only"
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

/// Classifies an error into the marker and name its speaker header paints.
///
/// Provider, network, and harness failures read differently but stay calm —
/// never a raw stack dump.
pub(crate) fn error_kind(message: &str) -> (&'static str, &'static str) {
    let lower = message.to_ascii_lowercase();
    if lower.contains("network")
        || lower.contains("connect")
        || lower.contains("dns")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("offline")
    {
        ("⇅", "NETWORK ERROR")
    } else if lower.contains("provider")
        || lower.contains("api ")
        || lower.contains("model")
        || lower.contains("http")
        || lower.contains("unauthorized")
        || lower.contains("context window")
    {
        ("◆", "PROVIDER ERROR")
    } else if lower.contains("sandbox")
        || lower.contains("bwrap")
        || lower.contains("harness")
        || lower.contains("socket")
    {
        ("⚙", "HARNESS ERROR")
    } else {
        ("✖", "ERROR")
    }
}

/// Appends the text placeholder rows for one attached image and records the
/// inline image geometry plus its zoom hitbox.
fn append_attachment_rows(
    artifact: &mut TranscriptArtifact,
    attachment: &Attachment,
    width: usize,
    cell: super::effects::CellSize,
) {
    let (display_width, image_rows) = inline_images::inline_cells(attachment, width, cell);
    let note_rows = u16::from(attachment.note.is_some());
    let reserved_rows = image_rows
        .max(inline_images::MIN_PLACEHOLDER_ROWS)
        .saturating_add(note_rows);
    let top_row = artifact.rows.len();
    let placeholder = inline_images::placeholder_rows(attachment, display_width, reserved_rows);
    let hint = placeholder.hint.clone();
    let hint_index = hint
        .as_ref()
        .and_then(|hint| placeholder.lines().iter().position(|line| line == hint));
    let mut lines = placeholder.lines();
    let available = reserved_rows as usize;
    if lines.len() > available {
        lines.truncate(available);
    }
    while lines.len() < available {
        lines.push(String::new());
    }
    for (index, line) in lines.into_iter().enumerate() {
        let style = if index == 0 {
            theme::border()
        } else {
            theme::muted()
        };
        artifact.rows.push(plain_row(line, style));
    }

    let rect_width = display_width.min(width.max(1).min(u16::MAX as usize) as u16);
    artifact.hitboxes.push(Hitbox {
        rect: Rect::new(
            0,
            top_row.min(u16::MAX as usize) as u16,
            rect_width,
            reserved_rows,
        ),
        action: HitboxAction::ZoomImage {
            id: attachment.id.clone(),
        },
        priority: PRIORITY_TRANSCRIPT,
        z: 1,
    });

    // The hint row carries open/copy affordances on top of the zoom hitbox.
    // They are ordinary transcript hitboxes, so a drag still selects text and
    // a press without a drag activates them.
    if let (Some(index), Some(hint)) = (hint_index, hint.as_deref()) {
        let hint_row = top_row.saturating_add(index);
        let copy_text = attachment.path.display().to_string();
        let actions = [
            (
                "open",
                HitboxAction::OpenLink(LinkTarget::File(attachment.path.clone())),
            ),
            ("copy", HitboxAction::Copy(copy_text)),
        ];
        for (label, action) in actions {
            if let Some(byte) = hint.find(label) {
                let start = hint[..byte].width() as u16;
                artifact.hitboxes.push(Hitbox {
                    rect: Rect::new(
                        start,
                        hint_row.min(u16::MAX as usize) as u16,
                        label.width() as u16,
                        1,
                    ),
                    action,
                    priority: PRIORITY_TRANSCRIPT,
                    z: 2,
                });
            }
        }
    }

    artifact.images.push(InlineImage {
        attachment: attachment.clone(),
        top_row,
        rows: image_rows,
        reserved_rows,
        display_width,
    });
    artifact.rows.push(blank_row());
}

fn append_block_rows(artifact: &mut TranscriptArtifact, kind: BlockKind, body: &str, width: usize) {
    match kind {
        BlockKind::Assistant => append_assistant_rows(artifact, body, width),
        BlockKind::User => append_user_prompt_rows(artifact, body, width),
        BlockKind::Welcome => append_unmarked_plain_rows(artifact, body, width),
        _ => {
            let speaker = Speaker::event(kind, body)
                .expect("conversation blocks were handled by their dedicated renderers");
            artifact
                .rows
                .push(speaker_row(speaker.marker, speaker.label, speaker.style));
            for line in body.split('\n') {
                for (wrapped, join) in wrap_text_with_joins(line, width.saturating_sub(2)) {
                    // The rail is chrome beside the words, so the row's copy
                    // text carries the words alone: a drag across a block
                    // pastes the block, not a column of `│`.
                    let mut row = spans_row(vec![
                        Span::styled("│ ", speaker.gutter),
                        Span::styled(wrapped.clone(), theme::body()),
                    ]);
                    row.text = wrapped;
                    row.join = join;
                    artifact.rows.push(row);
                }
            }
        }
    }
    artifact.rows.push(blank_row());
}

/// Renders one user turn as a quiet prompt strip: a lifted surface with the
/// `❯` prompt glyph on its first line, echoing the composer.
///
/// The glyph and trailing surface padding are chrome, so a drag across the
/// strip copies the prompt words alone.
fn append_user_prompt_rows(artifact: &mut TranscriptArtifact, body: &str, width: usize) {
    let surface = theme::prompt_surface();
    let glyph = theme::prompt_glyph();
    let inner_width = width.saturating_sub(2);
    let mut first_row = true;
    for line in body.split('\n') {
        for (wrapped, join) in wrap_text_with_joins(line, inner_width) {
            let prefix = if first_row { "❯ " } else { "  " };
            let used = prefix.width() + wrapped.width();
            let mut spans = vec![
                Span::styled(prefix.to_string(), if first_row { glyph } else { surface }),
                Span::styled(wrapped.clone(), surface),
            ];
            if used < width {
                spans.push(Span::styled(" ".repeat(width - used), surface));
            }
            let mut row = spans_row(spans);
            row.text = wrapped;
            row.join = join;
            artifact.rows.push(row);
            first_row = false;
        }
    }
}

/// Renders an assistant turn as plain top-level markdown: no speaker banner,
/// no rail, and no indentation, because Brokk's answer is the content itself.
fn append_assistant_rows(artifact: &mut TranscriptArtifact, body: &str, width: usize) {
    for markdown::MarkdownRow {
        spans,
        copy,
        links,
        wrappable,
    } in markdown::render_code_aware(body, theme::text(), width as u16)
    {
        if wrappable {
            let line = Line::from(spans);
            for (row_in_line, (wrapped, offset)) in wrap_line_spans_with_offsets(&line, width)
                .into_iter()
                .enumerate()
            {
                let row_index = artifact.rows.len();
                let mut row = TranscriptRow::from_spans(wrapped);
                row.join = if row_in_line == 0 {
                    WrapJoin::Hard
                } else {
                    WrapJoin::None
                };
                let row_width = row.text.width();
                for link in &links {
                    let start = link.start.max(offset);
                    let end = link.end.min(offset + row_width);
                    if start >= end {
                        continue;
                    }
                    let range = LinkRange {
                        start: start - offset,
                        end: end - offset,
                        target: link.target.clone(),
                    };
                    let rect_width = (range.end - range.start).min(u16::MAX as usize) as u16;
                    if rect_width > 0 {
                        artifact.hitboxes.push(Hitbox {
                            rect: Rect::new(
                                range.start.min(u16::MAX as usize) as u16,
                                row_index.min(u16::MAX as usize) as u16,
                                rect_width,
                                1,
                            ),
                            action: HitboxAction::OpenLink(range.target.clone()),
                            priority: PRIORITY_TRANSCRIPT,
                            z: 2,
                        });
                    }
                    row.links.push(range);
                }
                artifact.rows.push(row);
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
}

/// Renders unmarked plain text at the transcript's content column.
fn append_unmarked_plain_rows(artifact: &mut TranscriptArtifact, body: &str, width: usize) {
    for line in body.split('\n') {
        for (wrapped, join) in wrap_text_with_joins(line, width) {
            let mut row = spans_row(vec![Span::styled(wrapped.clone(), theme::body())]);
            row.text = wrapped;
            row.join = join;
            artifact.rows.push(row);
        }
    }
}

fn append_card_body(
    artifact: &mut TranscriptArtifact,
    content: Vec<markdown::CardPiece>,
    width: usize,
) -> usize {
    let row_index = artifact.rows.len();
    let line = markdown::card_body_line(content, width);
    artifact.rows.push(spans_row(line.spans));
    row_index
}

fn append_card_output_line(
    artifact: &mut TranscriptArtifact,
    line: &str,
    inner: usize,
    width: usize,
) {
    for (wrapped, join) in wrap_text_with_joins(line, inner) {
        let row = append_card_body(
            artifact,
            vec![markdown::CardPiece::new(wrapped, theme::faint())],
            width,
        );
        artifact.rows[row].join = join;
    }
}

fn card_rect(start: usize, row: usize, width: usize) -> Rect {
    Rect::new(
        start.min(u16::MAX as usize) as u16,
        row.min(u16::MAX as usize) as u16,
        width.min(u16::MAX as usize) as u16,
        1,
    )
}

fn card_slot_hitbox(row: usize, slot: &markdown::CardSlot, action: HitboxAction, z: u8) -> Hitbox {
    Hitbox {
        rect: card_rect(slot.start, row, slot.width),
        action,
        priority: PRIORITY_TRANSCRIPT,
        z,
    }
}

/// Per-render flags for one tool card.
#[derive(Clone, Copy)]
struct ToolCardRender {
    expanded: bool,
    can_retry: bool,
    trailing_blank: bool,
}

/// The semantic state behind a tool call's status badge.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolStatusKind {
    Running,
    Interrupted,
    TimedOut,
    Success,
    Exit(i32),
    Signal(i32),
    Failed,
}

fn tool_status_kind(card: &ToolCard) -> ToolStatusKind {
    match &card.outcome {
        None => ToolStatusKind::Running,
        Some(outcome) if outcome.interrupted => ToolStatusKind::Interrupted,
        Some(outcome) if outcome.timed_out => ToolStatusKind::TimedOut,
        Some(outcome) => match outcome.exit_code {
            Some(0) => ToolStatusKind::Success,
            Some(code) => ToolStatusKind::Exit(code),
            None => match outcome.signal {
                Some(signal) => ToolStatusKind::Signal(signal),
                None => ToolStatusKind::Failed,
            },
        },
    }
}

fn tool_status_style(kind: ToolStatusKind) -> Style {
    match kind {
        ToolStatusKind::Running => theme::accent(),
        ToolStatusKind::Success => theme::healthy(),
        ToolStatusKind::Exit(_) => theme::error(),
        ToolStatusKind::Interrupted
        | ToolStatusKind::TimedOut
        | ToolStatusKind::Signal(_)
        | ToolStatusKind::Failed => theme::muted(),
    }
}

fn card_status_text(kind: ToolStatusKind, elapsed: &str) -> String {
    match kind {
        ToolStatusKind::Running => format!("● running {elapsed}"),
        ToolStatusKind::Interrupted => format!("✖ interrupted · {elapsed}"),
        ToolStatusKind::TimedOut => format!("✖ timed out · exit 124 · {elapsed}"),
        ToolStatusKind::Success => format!("✓ exit 0 · {elapsed}"),
        ToolStatusKind::Exit(code) => format!("✖ exit {code} · {elapsed}"),
        ToolStatusKind::Signal(signal) => format!("✖ failed · signal {signal} · {elapsed}"),
        ToolStatusKind::Failed => format!("✖ failed · {elapsed}"),
    }
}

fn compact_status_text(kind: ToolStatusKind, elapsed: &str) -> String {
    match kind {
        ToolStatusKind::Running => format!("● running {elapsed}"),
        ToolStatusKind::Interrupted => format!("✖ interrupted · {elapsed}"),
        ToolStatusKind::TimedOut => format!("✖ timed out · {elapsed}"),
        ToolStatusKind::Success => format!("✓ {elapsed}"),
        ToolStatusKind::Exit(code) => format!("✖ exit {code} · {elapsed}"),
        ToolStatusKind::Signal(signal) => format!("✖ signal {signal} · {elapsed}"),
        ToolStatusKind::Failed => format!("✖ failed · {elapsed}"),
    }
}

fn append_tool_card_rows(
    artifact: &mut TranscriptArtifact,
    card: &ToolCard,
    render: ToolCardRender,
    width: usize,
    now: Instant,
) {
    let ToolCardRender {
        expanded,
        can_retry,
        trailing_blank,
    } = render;
    if card.presentation(expanded) == ToolCallPresentation::CompactRow {
        append_compact_tool_row(artifact, card, width, now);
        return;
    }

    let inner = markdown::card_body_width(width);
    let elapsed = format_elapsed(card.elapsed(now));
    let status_kind = tool_status_kind(card);
    let status_text = card_status_text(status_kind, &elapsed);
    let status_style = match status_kind {
        ToolStatusKind::Success | ToolStatusKind::Exit(_) => {
            tool_status_style(status_kind).add_modifier(Modifier::BOLD)
        }
        _ => tool_status_style(status_kind),
    };

    // Actions sit on the header's right edge. Narrow terminals drop the copy
    // label first; retry and the status badge survive longest.
    let mut right = Vec::new();
    if can_retry && width >= HEADER_RETRY_MIN_WIDTH {
        right.push(markdown::CardPiece::tagged(
            "[↻ retry]",
            theme::accent(),
            "retry",
        ));
    }
    if width >= HEADER_ACTIONS_MIN_WIDTH {
        right.push(markdown::CardPiece::tagged(
            "[copy cmd]",
            theme::accent(),
            "copy",
        ));
    }

    // The label yields before the status when the left edge runs out of room,
    // so the badge is the last thing to go.
    let status_width = status_text.width();
    let left_width = markdown::card_left_width(width, &right);
    let mut left = Vec::new();
    match card.description_label() {
        None => {
            let name = format!("{TOOL_GLYPH} bash · ");
            if name.width() + status_width <= left_width {
                left.push(markdown::CardPiece::new(
                    format!("{TOOL_GLYPH} bash"),
                    theme::accent_bold(),
                ));
                left.push(markdown::CardPiece::new(" · ", theme::border()));
            }
        }
        Some(description) => {
            let available_left = if right.is_empty() {
                left_width.saturating_sub(1)
            } else {
                left_width
            };
            let fixed = TOOL_GLYPH.width() + " · ".width() + status_width;
            if available_left > fixed {
                let label = markdown::clip_to_width(description, available_left - fixed);
                left.push(markdown::CardPiece::new(
                    format!("{TOOL_GLYPH} {label}"),
                    theme::accent_bold(),
                ));
                left.push(markdown::CardPiece::new(" · ", theme::border()));
            }
        }
    }
    left.push(markdown::CardPiece::new(status_text, status_style));
    if card.is_running() && width >= HEADER_TIMEOUT_MIN_WIDTH {
        left.push(markdown::CardPiece::new(
            format!(" · timeout {}s", card.timeout_secs),
            theme::border(),
        ));
    }

    let header = markdown::card_top_border(left, right, width);
    let header_row = artifact.rows.len();
    if let Some(slot) = header.slot("copy") {
        artifact.hitboxes.push(card_slot_hitbox(
            header_row,
            slot,
            HitboxAction::Copy(card.command.clone()),
            0,
        ));
    }
    if let Some(slot) = header.slot("retry") {
        artifact.hitboxes.push(card_slot_hitbox(
            header_row,
            slot,
            HitboxAction::Retry {
                call_id: card.key().to_string(),
            },
            0,
        ));
    }
    artifact.rows.push(spans_row(header.spans));

    // The command is the first body row. Every wrapped row stays
    // click-to-copy with the exact raw command, never the prompt or chrome.
    let content_start = markdown::card_body_origin();
    let command_lines: Vec<&str> = if card.command.is_empty() {
        vec![""]
    } else {
        card.command.lines().collect()
    };
    for (index, line) in command_lines.iter().enumerate() {
        let prefix = if index == 0 { "$ " } else { "  " };
        let wrap_width = inner.saturating_sub(prefix.width());
        let wrapped = wrap_text_with_joins(line, wrap_width);
        for (wrapped_index, (segment, join)) in wrapped.into_iter().enumerate() {
            let prefix = if wrapped_index == 0 { prefix } else { "  " };
            let row = append_card_body(
                artifact,
                vec![
                    markdown::CardPiece::new(prefix, theme::accent_dim()),
                    markdown::CardPiece::new(segment, theme::text()),
                ],
                width,
            );
            artifact.rows[row].join = join;
            if inner > 0 {
                artifact.hitboxes.push(Hitbox {
                    rect: card_rect(content_start, row, inner),
                    action: HitboxAction::Copy(card.command.clone()),
                    priority: PRIORITY_TRANSCRIPT,
                    z: 1,
                });
            }
        }
    }

    // The preview shape follows the outcome. A quiet body row separates it
    // from the command when anything is shown, matching the card's visual
    // rhythm; empty output renders no blank row.
    let mut bottom_left = Vec::new();
    let mut total = 0;
    if let Some(outcome) = &card.outcome {
        let preview = tool_output_preview(outcome);
        if !matches!(preview, ToolOutputPreview::None) {
            append_card_body(artifact, Vec::new(), width);
        }
        match &preview {
            ToolOutputPreview::None => {}
            ToolOutputPreview::Pointer(path) => {
                let pointer = format!("→ {}", path.display());
                append_card_output_line(artifact, &pointer, inner, width);
            }
            ToolOutputPreview::All(lines) => {
                for line in lines {
                    append_card_output_line(artifact, line, inner, width);
                }
            }
        }
        total = preview.total_lines();
    }
    // Every expanded card offers the matching collapse control, including a
    // running call with no outcome yet.
    let label = if total > 0 {
        format!("… {total} lines · collapse")
    } else {
        "collapse".to_string()
    };
    bottom_left.push(markdown::CardPiece::tagged(
        label,
        theme::accent_dim(),
        "toggle",
    ));

    let bottom = markdown::card_bottom_border(bottom_left, Vec::new(), width);
    let bottom_row = artifact.rows.len();
    if let Some(slot) = bottom.slot("toggle") {
        let action = if expanded {
            HitboxAction::Collapse {
                key: card.key().to_string(),
            }
        } else {
            HitboxAction::Expand {
                key: card.key().to_string(),
            }
        };
        artifact
            .hitboxes
            .push(card_slot_hitbox(bottom_row, slot, action, 1));
    }
    artifact.rows.push(spans_row(bottom.spans));

    if trailing_blank {
        artifact.rows.push(blank_row());
    }
}

/// Stable expansion key for a replayed tool block with no live card state.
///
/// The block stores its own expansion flag; this key only routes hitbox input
/// back to the block at its current index.
fn replay_key(index: usize) -> String {
    format!("block:{index}")
}

/// A replayed tool block parsed back into a command and status line.
struct ReplayToolCall {
    command: String,
    status: String,
    failed: bool,
}

fn replay_tool_call(body: &str) -> ReplayToolCall {
    let mut lines = body.lines();
    let first = lines.next().unwrap_or_default();
    let command = first.strip_prefix("$ ").unwrap_or(first).trim().to_string();
    let status = lines
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_string();
    ReplayToolCall {
        command,
        status: status.clone(),
        failed: status.starts_with('✖'),
    }
}

/// Appends one replayed tool block as a compact row, revealing its persisted
/// body underneath while expanded.
///
/// Without a live card, the body text is a one-way persisted/display
/// representation; [`replay_tool_call`] parses the command and status back out
/// of it.
fn append_replay_tool_block(
    artifact: &mut TranscriptArtifact,
    block: &TranscriptBlock,
    index: usize,
    width: usize,
) {
    let key = replay_key(index);
    let expanded = block.is_expanded();
    let call = replay_tool_call(&block.body);
    let status_style = if call.failed {
        theme::error()
    } else {
        theme::healthy()
    };
    let action = if expanded {
        HitboxAction::Collapse { key }
    } else {
        HitboxAction::Expand { key }
    };
    append_compact_call_row(
        artifact,
        width,
        CompactCallRow {
            command: &call.command,
            status: &call.status,
            status_style,
            hint: None,
            action: Some(action),
        },
    );
    if expanded {
        append_block_rows(artifact, BlockKind::Tool, &block.body, width);
        if artifact.rows.last().is_some_and(|row| row.text.is_empty()) {
            artifact.rows.pop();
        }
    }
}

/// Appends one ordinary transcript block (a tool card or any other block).
fn append_block_entry(
    artifact: &mut TranscriptArtifact,
    snapshot: &TabSessionSnapshot<'_>,
    busy: bool,
    index: usize,
    width: usize,
    now: Instant,
    cell: super::effects::CellSize,
) {
    let block = &snapshot.blocks[index];
    match block.card() {
        Some(card) => append_tool_card_rows(
            artifact,
            card,
            ToolCardRender {
                expanded: block.is_expanded(),
                can_retry: !busy && snapshot.can_retry(card.key()),
                trailing_blank: true,
            },
            width,
            now,
        ),
        None if block.kind == BlockKind::Tool => {
            append_replay_tool_block(artifact, block, index, width);
        }
        None => {
            append_block_rows(artifact, block.kind, &block.body, width);
            for attachment in block.attachments() {
                append_attachment_rows(artifact, attachment, width, cell);
            }
        }
    }
}

/// Builds the structured artifact for one agent tab at `width` columns.
///
/// Uses the current instant for running tool timers; see
/// [`build_transcript_rows_at`] for deterministic rendering.
pub fn build_transcript_rows(tab: &AgentTab, width: usize) -> TranscriptArtifact {
    build_transcript_rows_at(tab, width, Instant::now())
}

/// Builds the structured artifact using `now` for live tool-call timers.
pub fn build_transcript_rows_at(tab: &AgentTab, width: usize, now: Instant) -> TranscriptArtifact {
    build_transcript_rows_with_cell(tab, width, now, super::graphics::DEFAULT_CELL_SIZE)
}

/// Builds the structured artifact with an explicit terminal cell size, so
/// inline images keep their pixel aspect ratio on the target terminal.
pub fn build_transcript_rows_with_cell(
    tab: &AgentTab,
    width: usize,
    now: Instant,
    cell: super::effects::CellSize,
) -> TranscriptArtifact {
    let snapshot = tab.transcript_snapshot();
    build_transcript_rows_from_snapshot_with_cell(&snapshot, tab.is_busy(), width, now, cell)
}

/// Builds the structured artifact from a snapshot using `now` for timers.
pub fn build_transcript_rows_from_snapshot_at(
    snapshot: &TabSessionSnapshot<'_>,
    busy: bool,
    width: usize,
    now: Instant,
) -> TranscriptArtifact {
    build_transcript_rows_from_snapshot_with_cell(
        snapshot,
        busy,
        width,
        now,
        super::graphics::DEFAULT_CELL_SIZE,
    )
}

/// Builds the structured artifact from a snapshot with an explicit terminal
/// cell size, so inline images keep their pixel aspect ratio.
pub fn build_transcript_rows_from_snapshot_with_cell(
    snapshot: &TabSessionSnapshot<'_>,
    busy: bool,
    width: usize,
    now: Instant,
    cell: super::effects::CellSize,
) -> TranscriptArtifact {
    let mut artifact = TranscriptArtifact::default();
    for index in 0..snapshot.blocks.len() {
        append_block_entry(&mut artifact, snapshot, busy, index, width, now, cell);
    }
    if let Some(streaming) = snapshot.streaming {
        append_block_rows(&mut artifact, BlockKind::Assistant, streaming, width);
    }
    if artifact.rows.is_empty() {
        artifact.rows.push(blank_row());
    }
    artifact
}

/// Wraps a styled markdown line to `width` columns, preserving span styles.
#[cfg(test)]
pub(crate) fn wrap_line_spans(line: &Line<'static>, width: usize) -> Vec<Vec<Span<'static>>> {
    wrap_line_spans_with_offsets(line, width)
        .into_iter()
        .map(|(spans, _)| spans)
        .collect()
}

/// Wraps a styled line, returning each wrapped row together with the display
/// column offset where it starts in the original unwrapped row.
pub(crate) fn wrap_line_spans_with_offsets(
    line: &Line<'static>,
    width: usize,
) -> Vec<(Vec<Span<'static>>, usize)> {
    let width = width.max(1);
    let mut rows: Vec<(Vec<Span<'static>>, usize)> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut current_width = 0usize;
    let mut row_offset = 0usize;

    for span in &line.spans {
        let mut buffer = String::new();
        for ch in span.content.chars() {
            let ch_width = ch.width().unwrap_or(0);
            if current_width > 0 && current_width + ch_width > width {
                if !buffer.is_empty() {
                    current.push(Span::styled(std::mem::take(&mut buffer), span.style));
                }
                rows.push((std::mem::take(&mut current), row_offset));
                row_offset += current_width;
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
        rows.push((current, row_offset));
    }
    rows
}

/// Applies selection and hover styling to one transcript row.
///
/// Selection wins over hover, so a drag never loses its highlight to a
/// pointer resting over a hitbox. `pixel_chrome` selects the visible-surface
/// form of the selection style: on a graphical terminal the chrome backdrop
/// covers cell backgrounds, so the highlight must move into the foreground.
pub fn styled_transcript_row_with_hover(
    row: &TranscriptRow,
    index: usize,
    selection: &Selection,
    hover: Option<(usize, usize)>,
    pixel_chrome: bool,
) -> Line<'static> {
    if row.text.is_empty() || (selection.is_empty() && hover.is_none()) {
        return Line::from(row.spans.clone());
    }

    let mut spans = Vec::new();
    let mut col = 0usize;
    for span in &row.spans {
        let mut buffer = String::new();
        let mut run_state: Option<(bool, bool)> = None;
        for grapheme in span.content.graphemes(true) {
            let width = grapheme.width();
            let selected = !selection.is_empty() && selection.contains(index, col);
            let hovered = hover.is_some_and(|(start, end)| col >= start && col < end);
            if let Some(previous) = run_state {
                if previous != (selected, hovered) {
                    let style = row_char_style(previous.0, previous.1, span.style, pixel_chrome);
                    spans.push(Span::styled(std::mem::take(&mut buffer), style));
                }
            }
            run_state = Some((selected, hovered));
            buffer.push_str(grapheme);
            col += width;
        }
        if !buffer.is_empty() {
            let (selected, hovered) = run_state.unwrap_or((false, false));
            spans.push(Span::styled(
                buffer,
                row_char_style(selected, hovered, span.style, pixel_chrome),
            ));
        }
    }
    Line::from(spans)
}

fn row_char_style(selected: bool, hovered: bool, base: Style, pixel_chrome: bool) -> Style {
    if selected {
        theme::selection(pixel_chrome)
    } else if hovered {
        theme::hover(base, pixel_chrome)
    } else {
        base
    }
}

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
    wrap_text_with_joins(text, width)
        .into_iter()
        .map(|(line, _)| line)
        .collect()
}

/// Wraps one logical line like [`wrap_text`], also reporting how each emitted
/// row joins the row before it. The first row of the logical line is always
/// [`WrapJoin::Hard`]; a wrap at a space is [`WrapJoin::Space`], and a split
/// inside an overlong word is [`WrapJoin::None`].
pub fn wrap_text_with_joins(text: &str, width: usize) -> Vec<(String, WrapJoin)> {
    let width = width.max(1);
    if text.is_empty() {
        return vec![(String::new(), WrapJoin::Hard)];
    }

    let mut out: Vec<(String, WrapJoin)> = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;
    let mut current_join = WrapJoin::Hard;

    for word in text.split(' ') {
        let word_width = word.width();
        if current_width > 0 && current_width + 1 + word_width > width {
            out.push((std::mem::take(&mut current), current_join));
            current_width = 0;
            current_join = WrapJoin::Space;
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
                    out.push((std::mem::take(&mut current), current_join));
                    current_width = 0;
                    current_join = WrapJoin::None;
                }
                current.push(ch);
                current_width += ch_width;
            }
        }
    }
    if !current.is_empty() || out.is_empty() {
        out.push((current, current_join));
    }
    out
}

#[cfg(test)]
mod tests;
