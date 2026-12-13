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
use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::inline_images::{self, InlineImage};
use super::markdown;
use super::selection::Selection;
use super::theme;
use super::{AgentTab, BlockKind};
use crate::attachment::Attachment;
use crate::bash::BashOutcome;

/// Output longer than this many logical lines switches a failure preview from
/// a tail to a head-plus-tail view.
pub const COLLAPSE_THRESHOLD_ROWS: usize = 12;
/// Number of trailing output lines shown for a moderate failure preview.
pub const PREVIEW_TAIL_ROWS: usize = 6;
/// Number of leading and trailing output lines shown for very large output.
pub const PREVIEW_EDGE_ROWS: usize = 2;
/// Minimum card width that keeps the header's right-edge copy action.
const HEADER_ACTIONS_MIN_WIDTH: usize = 60;
/// Minimum card width that keeps the retry action on a failed call.
const HEADER_RETRY_MIN_WIDTH: usize = 40;
/// Minimum card width that keeps the running timeout in the header.
const HEADER_TIMEOUT_MIN_WIDTH: usize = 80;

/// How one `bash` call should appear in the transcript.
///
/// This is the single presentation decision: callers and follow-on affordances
/// should ask [`ToolCard::presentation`] rather than re-deriving the rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolCallPresentation {
    /// A successful, unexpanded call collapses to one quiet row.
    CompactRow,
    /// Every other state (running, failed, timed out, interrupted, expanded)
    /// keeps the full framed card.
    Card,
}

/// The output preview a card body renders for one outcome and expansion state.
///
/// This is the single preview-selection policy; the renderer consumes it rather
/// than slicing output lines itself. It exists so the outcome-shaped rules are
/// testable without going through a full transcript render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ToolOutputPreview {
    /// Nothing to show: empty output, or a quiet success whose row carries the
    /// result hint.
    None,
    /// Non-inline output is represented by its capture-file pointer only.
    Pointer(PathBuf),
    /// Expanded output shows every line.
    All(Vec<String>),
    /// A moderate failure shows its tail with an exact hidden-line count.
    Tail { hidden: usize, lines: Vec<String> },
    /// Very large output shows both edges with an exact elided-line count.
    HeadTail {
        head: Vec<String>,
        elided: usize,
        tail: Vec<String>,
    },
}

impl ToolOutputPreview {
    /// Total logical lines behind this preview, for size hints and controls.
    fn total_lines(&self) -> usize {
        match self {
            Self::None | Self::Pointer(_) => 0,
            Self::All(lines) => lines.len(),
            Self::Tail { hidden, lines } => hidden + lines.len(),
            Self::HeadTail { head, elided, tail } => head.len() + elided + tail.len(),
        }
    }

    /// Lines omitted from a hidden preview, or zero when everything is shown.
    fn hidden_count(&self) -> usize {
        match self {
            Self::Tail { hidden, .. } => *hidden,
            Self::HeadTail { elided, .. } => *elided,
            _ => 0,
        }
    }

    /// Whether this preview omits any output lines.
    fn hides_output(&self) -> bool {
        matches!(self, Self::Tail { .. } | Self::HeadTail { .. })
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
    /// Effective timeout advertised when the call started.
    pub timeout_secs: u64,
    /// When the call started, recorded from [`ToolCallStarted`].
    ///
    /// [`ToolCallStarted`]: crate::agent::AgentEvent::ToolCallStarted
    pub started: Instant,
    /// Optional fixed elapsed time for deterministic rendering.
    pub fixed_elapsed: Option<Duration>,
    /// Completion outcome, or `None` while running.
    pub outcome: Option<BashOutcome>,
}

impl ToolCard {
    /// Creates a running card, capturing the current instant.
    pub fn new(call_id: impl Into<String>, command: impl Into<String>, timeout_secs: u64) -> Self {
        Self {
            call_id: call_id.into(),
            command: command.into(),
            timeout_secs,
            started: Instant::now(),
            fixed_elapsed: None,
            outcome: None,
        }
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

    /// The elapsed time shown on the card.
    pub fn elapsed(&self, now: Instant) -> Duration {
        self.fixed_elapsed
            .unwrap_or_else(|| now.saturating_duration_since(self.started))
    }

    /// Whether the call is still running.
    pub fn is_running(&self) -> bool {
        self.outcome.is_none()
    }

    /// The stable expansion key for this call.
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

    /// Chooses the one presentation for this call's state and expansion.
    ///
    /// Only a quietly successful call may collapse; expanding it always
    /// restores the framed card.
    pub(crate) fn presentation(&self, expanded: bool) -> ToolCallPresentation {
        if !expanded && self.is_quiet_success() {
            ToolCallPresentation::CompactRow
        } else {
            ToolCallPresentation::Card
        }
    }
}

/// Formats an elapsed duration as a compact card timer.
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

/// Whether an outcome finished cleanly enough to collapse to a quiet row.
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
    /// Provider call id the failed card used.
    pub call_id: String,
    /// Exact command the model originally asked to run.
    pub command: String,
    /// Completion outcome captured at `ToolCallFinished`.
    pub outcome: BashOutcome,
}

impl RetryCall {
    /// Captures retry data for a failed card.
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

/// Leading output lines included in a retry message.
pub const RETRY_ERROR_LINES: usize = 3;
/// Maximum characters per output line included in a retry message.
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
/// The outcome decides the shape, not the expansion alone:
/// - non-inline output always points at its capture file;
/// - empty output shows nothing;
/// - expanded output shows everything;
/// - a quiet success shows nothing (its compact row carries the size hint);
/// - a failure, timeout, or interrupt shows the tail, or both edges when the
///   output is very large, so the line explaining the failure survives.
pub(crate) fn tool_output_preview(outcome: &BashOutcome, expanded: bool) -> ToolOutputPreview {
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
    if expanded {
        return ToolOutputPreview::All(lines);
    }
    if is_quiet_success_outcome(outcome) {
        return ToolOutputPreview::None;
    }
    if lines.len() <= PREVIEW_TAIL_ROWS {
        ToolOutputPreview::All(lines)
    } else if lines.len() <= COLLAPSE_THRESHOLD_ROWS {
        let split = lines.len() - PREVIEW_TAIL_ROWS;
        ToolOutputPreview::Tail {
            hidden: split,
            lines: lines[split..].to_vec(),
        }
    } else {
        let tail_start = lines.len() - PREVIEW_EDGE_ROWS;
        ToolOutputPreview::HeadTail {
            head: lines[..PREVIEW_EDGE_ROWS].to_vec(),
            elided: tail_start - PREVIEW_EDGE_ROWS,
            tail: lines[tail_start..].to_vec(),
        }
    }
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

/// Appends a successful call's single quiet row and its whole-row expand hitbox.
struct CompactCallRow<'a> {
    indent: &'a str,
    command: &'a str,
    status: &'a str,
    status_style: Style,
    hint: Option<&'a str>,
    action: Option<HitboxAction>,
}

/// Appends one compact call row: optional indent, command, status, and hint.
///
/// Shared by standalone quiet-success rows, folded-run rows, and replayed rows.
/// The hint is kept whenever it fits and the command is clipped to make room;
/// at the narrowest widths only the status badge survives.
fn append_compact_call_row(
    artifact: &mut TranscriptArtifact,
    width: usize,
    row: CompactCallRow<'_>,
) {
    let CompactCallRow {
        indent,
        command,
        status,
        status_style,
        hint,
        action,
    } = row;
    let row_index = artifact.rows.len();
    let width = width.max(1);
    let prefix = "⌘ ";
    let separator = " · ";
    let base = indent.width() + prefix.width() + separator.width() + status.width();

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
        if !indent.is_empty() {
            spans.push(Span::styled(indent.to_string(), theme::border()));
        }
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
    let status = format!("✓ {}", format_elapsed(card.elapsed(now)));
    let command = card.command.lines().next().unwrap_or("");
    let hint = card.outcome.as_ref().and_then(compact_tool_hint);
    append_compact_call_row(
        artifact,
        width,
        CompactCallRow {
            indent: "",
            command,
            status: &status,
            status_style: theme::healthy(),
            hint: hint.as_deref(),
            action: Some(HitboxAction::Expand {
                key: card.key().to_string(),
            }),
        },
    );
}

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
    /// Set a multi-call tool run's expansion, keyed by stable run identity.
    SetRunExpanded {
        /// Stable run key.
        key: String,
        /// Whether the run should be expanded.
        expanded: bool,
    },
    /// Switch to a tab with this stable identity.
    ActivateTab(super::TabId),
    /// Focus a toast.
    FocusToast(super::mission::ToastId),
    /// Focus a mission-control card with this stable tab identity.
    MissionCard(super::TabId),
    /// Close the tab with this stable identity from mission control.
    CloseTab(super::TabId),
    /// Open the zoom overlay for an inline attachment.
    ZoomImage {
        /// Stable attachment id.
        id: String,
    },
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
    /// Inline image blocks reserved in the rows, in display order.
    pub images: Vec<InlineImage>,
}

impl TranscriptArtifact {
    /// An artifact containing just the rows.
    pub fn from_rows(rows: Vec<TranscriptRow>) -> Self {
        Self {
            rows,
            hitboxes: Vec::new(),
            images: Vec::new(),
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

/// Builds a row from spans, clipping the concatenated content to `width`.
fn clipped_spans_row(spans: Vec<Span<'static>>, width: usize) -> TranscriptRow {
    let width = width.max(1);
    let mut used = 0usize;
    let mut clipped = Vec::new();
    for span in spans {
        if used >= width {
            break;
        }
        let remaining = width - used;
        let text = span.content.to_string();
        if text.width() <= remaining {
            used += text.width();
            clipped.push(span);
        } else {
            let text = markdown::clip_to_width(&text, remaining);
            clipped.push(Span::styled(text, span.style));
            break;
        }
    }
    spans_row(clipped)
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
            links,
            wrappable,
        } in markdown::render_code_aware(body, body_style, width as u16)
        {
            if wrappable {
                let line = Line::from(spans);
                for (wrapped, offset) in wrap_line_spans_with_offsets(&line, width) {
                    let row_index = artifact.rows.len();
                    let mut row = TranscriptRow::from_spans(wrapped);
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
    for wrapped in wrap_text(line, inner) {
        append_card_body(
            artifact,
            vec![markdown::CardPiece::new(wrapped, theme::faint())],
            width,
        );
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
    show_toggle: bool,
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

/// The status text used by a framed card's header.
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

/// The shorter status text used by a folded run row.
fn run_status_text(kind: ToolStatusKind, elapsed: &str) -> String {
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
        show_toggle,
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

    // The identity prefix is dropped before the status when the left edge runs
    // out of room, so the badge is the last thing to go.
    let status_width = status_text.width();
    let name = "⌘ bash · ";
    let mut left = Vec::new();
    if name.width() + status_width <= markdown::card_left_width(width, &right) {
        left.push(markdown::CardPiece::new("⌘ bash", theme::accent_bold()));
        left.push(markdown::CardPiece::new(" · ", theme::border()));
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
        let wrapped = wrap_text(line, wrap_width);
        for (wrapped_index, segment) in wrapped.iter().enumerate() {
            let prefix = if wrapped_index == 0 { prefix } else { "  " };
            let row = append_card_body(
                artifact,
                vec![
                    markdown::CardPiece::new(prefix, theme::accent_dim()),
                    markdown::CardPiece::new(segment.clone(), theme::text()),
                ],
                width,
            );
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

    // The preview shape follows the outcome, not just the expansion. A quiet
    // body row separates it from the command when anything is shown, matching
    // the card's visual rhythm; empty output renders no blank row.
    let mut bottom_left = Vec::new();
    if let Some(outcome) = &card.outcome {
        let preview = tool_output_preview(outcome, expanded);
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
            ToolOutputPreview::Tail {
                hidden,
                lines: tail,
            } => {
                append_card_output_line(
                    artifact,
                    &format!("… {hidden} lines hidden"),
                    inner,
                    width,
                );
                for line in tail {
                    append_card_output_line(artifact, line, inner, width);
                }
            }
            ToolOutputPreview::HeadTail { head, elided, tail } => {
                for line in head {
                    append_card_output_line(artifact, line, inner, width);
                }
                append_card_output_line(
                    artifact,
                    &format!("⋮ {elided} lines elided"),
                    inner,
                    width,
                );
                for line in tail {
                    append_card_output_line(artifact, line, inner, width);
                }
            }
        }
        // Any preview that hides lines needs an expand control; an expanded
        // card whose collapsed form hid lines needs the matching collapse
        // control. Non-inline pointers never expand into inline output.
        let total = preview.total_lines();
        let collapsible = preview.hides_output() || (expanded && total > PREVIEW_TAIL_ROWS);
        if show_toggle && collapsible {
            let label = if expanded {
                format!("… {total} lines · collapse")
            } else {
                format!("… {} lines hidden · expand", preview.hidden_count())
            };
            bottom_left.push(markdown::CardPiece::tagged(
                label,
                theme::accent_dim(),
                "toggle",
            ));
        } else if show_toggle && expanded && card.is_quiet_success() {
            // A quietly successful call has no collapsible output, but it can
            // still return to its quiet row, so the card keeps a collapse
            // control and its size hint.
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
        }
    }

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

/// One maximal run of adjacent tool blocks.
struct ToolRun {
    start: usize,
    end: usize,
}

impl ToolRun {
    fn count(&self) -> usize {
        self.end - self.start
    }

    /// Stable identity across renders: the first live call id, or the first
    /// block index for a replayed run with no live card.
    fn key(&self, tab: &AgentTab) -> String {
        match tab.tool_cards.get(&self.start) {
            Some(card) => format!("run:{}", card.key()),
            None => format!("run:block:{}", self.start),
        }
    }

    fn is_newest(&self, tab: &AgentTab) -> bool {
        tab.blocks[self.end..]
            .iter()
            .all(|block| block.kind != BlockKind::Tool)
    }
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

fn run_failure_count(tab: &AgentTab, run: &ToolRun) -> usize {
    (run.start..run.end)
        .filter(|index| match tab.tool_cards.get(index) {
            // An explicit user interrupt is not a failure; timeouts are.
            Some(card) => card
                .outcome
                .as_ref()
                .is_some_and(|outcome| tool_call_failed(outcome) && !outcome.interrupted),
            None => replay_tool_call(&tab.blocks[*index].body).failed,
        })
        .count()
}

fn run_total_elapsed(tab: &AgentTab, run: &ToolRun, now: Instant) -> Option<Duration> {
    let mut total = Duration::ZERO;
    for index in run.start..run.end {
        total += tab.tool_cards.get(&index)?.elapsed(now);
    }
    Some(total)
}

fn run_expanded(tab: &AgentTab, run: &ToolRun, key: &str, failed: usize) -> bool {
    if let Some(state) = tab.run_expansion.get(key) {
        return *state;
    }
    if failed > 0 {
        return true;
    }
    run.is_newest(tab) && tab.is_busy()
}

fn append_run_header(
    artifact: &mut TranscriptArtifact,
    run: &ToolRun,
    expanded: bool,
    elapsed: Option<Duration>,
    failed: usize,
    width: usize,
    key: &str,
) {
    let width = width.max(1);
    let row_index = artifact.rows.len();
    let mut spans = vec![
        Span::styled("⌘ ", theme::accent_dim()),
        Span::styled(format!("{} calls", run.count()), theme::accent_bold()),
    ];
    if let Some(elapsed) = elapsed {
        spans.push(Span::styled(" · ", theme::border()));
        spans.push(Span::styled(format_elapsed(elapsed), theme::muted()));
    } else {
        // A replayed run has no timing; show an explicit placeholder instead of
        // claiming zero or dropping the elapsed segment from the header.
        spans.push(Span::styled(" · —", theme::muted()));
    }
    if failed > 0 {
        spans.push(Span::styled(" · ", theme::border()));
        spans.push(Span::styled(format!("{failed} failed"), theme::error()));
    }
    artifact.rows.push(clipped_spans_row(spans, width));
    let action = HitboxAction::SetRunExpanded {
        key: key.to_string(),
        expanded: !expanded,
    };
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

fn run_status_badge(card: &ToolCard, now: Instant) -> (String, Style) {
    let kind = tool_status_kind(card);
    (
        run_status_text(kind, &format_elapsed(card.elapsed(now))),
        tool_status_style(kind),
    )
}

/// Appends one folded-run call row: indent, command, status badge, and hint.
fn append_run_call_row(
    artifact: &mut TranscriptArtifact,
    card: &ToolCard,
    width: usize,
    now: Instant,
) {
    let (status, status_style) = run_status_badge(card, now);
    let command = card.command.lines().next().unwrap_or("");
    let hint = card
        .outcome
        .as_ref()
        .filter(|_| card.is_quiet_success())
        .and_then(compact_tool_hint);
    append_compact_call_row(
        artifact,
        width,
        CompactCallRow {
            indent: "  ",
            command,
            status: &status,
            status_style,
            hint: hint.as_deref(),
            action: Some(HitboxAction::Expand {
                key: card.key().to_string(),
            }),
        },
    );
}

/// Appends one replay call row inside a folded run; replay rows have no
/// per-call state, so they carry no hitbox.
fn append_replay_run_row(artifact: &mut TranscriptArtifact, call: &ReplayToolCall, width: usize) {
    let style = if call.failed {
        theme::error()
    } else {
        theme::muted()
    };
    append_compact_call_row(
        artifact,
        width,
        CompactCallRow {
            indent: "  ",
            command: &call.command,
            status: &call.status,
            status_style: style,
            hint: None,
            action: None,
        },
    );
}

fn append_expanded_run(
    artifact: &mut TranscriptArtifact,
    tab: &AgentTab,
    run: &ToolRun,
    width: usize,
    now: Instant,
) {
    for index in run.start..run.end {
        match tab.tool_cards.get(&index) {
            Some(card) => append_tool_card_rows(
                artifact,
                card,
                ToolCardRender {
                    expanded: true,
                    can_retry: !tab.is_busy() && tab.retry_calls.contains_key(card.key()),
                    show_toggle: false,
                    trailing_blank: false,
                },
                width,
                now,
            ),
            None => {
                append_block_rows(artifact, BlockKind::Tool, &tab.blocks[index].body, width);
                if artifact.rows.last().is_some_and(|row| row.text.is_empty()) {
                    artifact.rows.pop();
                }
            }
        }
    }
}

fn append_collapsed_run(
    artifact: &mut TranscriptArtifact,
    tab: &AgentTab,
    run: &ToolRun,
    width: usize,
    now: Instant,
) {
    for index in run.start..run.end {
        match tab.tool_cards.get(&index) {
            Some(card) => {
                if tab.expanded_calls.contains(card.key()) {
                    append_tool_card_rows(
                        artifact,
                        card,
                        ToolCardRender {
                            expanded: true,
                            can_retry: !tab.is_busy() && tab.retry_calls.contains_key(card.key()),
                            show_toggle: true,
                            trailing_blank: false,
                        },
                        width,
                        now,
                    );
                } else {
                    append_run_call_row(artifact, card, width, now);
                }
            }
            None => {
                let call = replay_tool_call(&tab.blocks[index].body);
                append_replay_run_row(artifact, &call, width);
            }
        }
    }
}

/// Appends one ordinary transcript block (a tool card or any other block).
fn append_block_entry(
    artifact: &mut TranscriptArtifact,
    tab: &AgentTab,
    index: usize,
    width: usize,
    now: Instant,
    cell: super::effects::CellSize,
) {
    let block = &tab.blocks[index];
    match tab.tool_cards.get(&index) {
        Some(card) => append_tool_card_rows(
            artifact,
            card,
            ToolCardRender {
                expanded: tab.expanded_calls.contains(card.key()),
                can_retry: !tab.is_busy() && tab.retry_calls.contains_key(card.key()),
                show_toggle: true,
                trailing_blank: true,
            },
            width,
            now,
        ),
        None => {
            append_block_rows(artifact, block.kind, &block.body, width);
            if let Some(attachments) = tab.block_attachments.get(&index) {
                for attachment in attachments {
                    append_attachment_rows(artifact, attachment, width, cell);
                }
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
    let mut artifact = TranscriptArtifact::default();
    let mut index = 0;
    while index < tab.blocks.len() {
        if tab.blocks[index].kind == BlockKind::Tool {
            let mut end = index + 1;
            while end < tab.blocks.len() && tab.blocks[end].kind == BlockKind::Tool {
                end += 1;
            }
            let run = ToolRun { start: index, end };
            if run.count() == 1 {
                append_block_entry(&mut artifact, tab, index, width, now, cell);
            } else {
                let key = run.key(tab);
                let failed = run_failure_count(tab, &run);
                let expanded = run_expanded(tab, &run, &key, failed);
                let elapsed = run_total_elapsed(tab, &run, now);
                append_run_header(&mut artifact, &run, expanded, elapsed, failed, width, &key);
                if expanded {
                    append_expanded_run(&mut artifact, tab, &run, width, now);
                } else {
                    append_collapsed_run(&mut artifact, tab, &run, width, now);
                }
            }
            index = end;
        } else {
            append_block_entry(&mut artifact, tab, index, width, now, cell);
            index += 1;
        }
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

/// Applies the drag-selection highlight to one transcript row.
pub fn styled_transcript_row(
    row: &TranscriptRow,
    index: usize,
    selection: &Selection,
) -> Line<'static> {
    styled_transcript_row_with_hover(row, index, selection, None)
}

/// Applies selection and hover styling to one transcript row.
///
/// Selection wins over hover, so a drag never loses its highlight to a
/// pointer resting over a hitbox.
pub fn styled_transcript_row_with_hover(
    row: &TranscriptRow,
    index: usize,
    selection: &Selection,
    hover: Option<(usize, usize)>,
) -> Line<'static> {
    if row.text.is_empty() || (selection.is_empty() && hover.is_none()) {
        return Line::from(row.spans.clone());
    }

    let mut spans = Vec::new();
    let mut col = 0usize;
    for span in &row.spans {
        let mut buffer = String::new();
        let mut run_state: Option<(bool, bool)> = None;
        for ch in span.content.chars() {
            let ch_width = ch.width().unwrap_or(0);
            let selected = !selection.is_empty()
                && (selection.contains(index, col)
                    || (ch_width > 1 && selection.contains(index, col.saturating_add(1))));
            let hovered = hover.is_some_and(|(start, end)| col >= start && col < end);
            if let Some(previous) = run_state {
                if previous != (selected, hovered) {
                    let style = row_char_style(selected, hovered, span.style);
                    spans.push(Span::styled(std::mem::take(&mut buffer), style));
                }
            }
            run_state = Some((selected, hovered));
            buffer.push(ch);
            col += ch_width;
        }
        if !buffer.is_empty() {
            let (selected, hovered) = run_state.unwrap_or((false, false));
            spans.push(Span::styled(
                buffer,
                row_char_style(selected, hovered, span.style),
            ));
        }
    }
    Line::from(spans)
}

fn row_char_style(selected: bool, hovered: bool, base: Style) -> Style {
    if selected {
        Style::default().fg(theme::BG).bg(theme::ACCENT)
    } else if hovered {
        theme::hover()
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

    /// Real identity from a real tab, for registry tests that need an opaque id.
    fn tab_id() -> crate::tui::TabId {
        AgentTab::new("tab", "role").id
    }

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
        let tab = tab_id();
        registry.begin_frame(area);
        registry.push(hit(
            rect,
            PRIORITY_TRANSCRIPT,
            9,
            HitboxAction::Expand { key: "code".into() },
        ));
        registry.push(hit(
            rect,
            PRIORITY_CONTROL,
            1,
            HitboxAction::ActivateTab(tab),
        ));
        registry.push(hit(
            rect,
            PRIORITY_OVERLAY,
            0,
            HitboxAction::FocusToast(crate::tui::mission::ToastId(0)),
        ));

        assert_eq!(registry.hit(3, 3).unwrap().priority, PRIORITY_OVERLAY);

        registry.hitboxes.retain(|h| h.priority != PRIORITY_OVERLAY);
        assert_eq!(
            registry.hit(3, 3).unwrap().action,
            HitboxAction::ActivateTab(tab)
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
        let first = tab_id();
        let second = tab_id();
        let third = tab_id();
        registry.begin_frame(area);
        registry.push(hit(
            rect,
            PRIORITY_CONTROL,
            1,
            HitboxAction::ActivateTab(first),
        ));
        registry.push(hit(
            rect,
            PRIORITY_CONTROL,
            2,
            HitboxAction::ActivateTab(second),
        ));
        registry.push(hit(
            rect,
            PRIORITY_CONTROL,
            2,
            HitboxAction::ActivateTab(third),
        ));
        assert_eq!(
            registry.hit(2, 1).unwrap().action,
            HitboxAction::ActivateTab(third)
        );
    }

    #[test]
    fn stale_hitboxes_are_dropped_when_the_frame_resizes() {
        let mut registry = InteractionRegistry::new();
        let tab = tab_id();
        registry.begin_frame(Rect::new(0, 0, 40, 20));
        registry.push(hit(
            Rect::new(0, 0, 40, 20),
            PRIORITY_CONTROL,
            0,
            HitboxAction::ActivateTab(tab),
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
            HitboxAction::ActivateTab(tab),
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
    fn assistant_markdown_links_produce_open_link_hitboxes_without_leaking_targets() {
        let tab = assistant_tab("Read [the docs](https://example.com/secret) now.");
        let artifact = build_transcript_rows(&tab, 80);

        let (row_index, row) = artifact
            .rows
            .iter()
            .enumerate()
            .find(|(_, row)| row.text.contains("the docs"))
            .expect("row with link label");
        assert_eq!(row.links.len(), 1);
        let link = &row.links[0];
        assert_eq!(
            link.target,
            LinkTarget::Url("https://example.com/secret".into())
        );
        assert_eq!(&row.text[link.start..link.end], "the docs");

        let hit = artifact
            .hitboxes
            .iter()
            .find(|hitbox| hitbox.action == HitboxAction::OpenLink(link.target.clone()))
            .expect("open-link hitbox");
        assert_eq!(hit.rect.y as usize, row_index);
        assert_eq!(hit.rect.x as usize, link.start);
        assert_eq!(hit.rect.width as usize, link.end - link.start);

        // Copy text is exactly the visible row: no escapes and no hidden URL
        // metadata beyond whatever the renderer actually shows.
        assert_eq!(artifact.plain_rows()[row_index], row.text);
        assert!(!artifact.plain_rows()[row_index].contains('\u{1b}'));
    }

    #[test]
    fn wrapped_link_rows_keep_ranges_aligned_to_the_right_row() {
        let tab = assistant_tab("prefix words before [docs](https://example.com) after");
        let artifact = build_transcript_rows(&tab, 20);
        let links: Vec<_> = artifact
            .rows
            .iter()
            .flat_map(|row| row.links.iter())
            .collect();
        assert_eq!(links.len(), 1, "a wrapped link should still map: {links:?}");
        let row = artifact
            .rows
            .iter()
            .find(|row| !row.links.is_empty())
            .unwrap();
        assert_eq!(&row.text[links[0].start..links[0].end], "docs");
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

    #[test]
    fn multi_row_hitboxes_clip_to_the_visible_part_of_a_scrolled_image() {
        let mut artifact = TranscriptArtifact::default();
        artifact.hitboxes.push(hit(
            Rect::new(0, 0, 20, 8),
            PRIORITY_TRANSCRIPT,
            0,
            HitboxAction::ZoomImage { id: "demo".into() },
        ));
        let area = Rect::new(0, 10, 40, 6);

        let visible = artifact.screen_hitboxes(area, 0);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].rect, Rect::new(0, 10, 20, 6));

        // Only the last two rows of the image remain visible at scroll 6.
        let visible = artifact.screen_hitboxes(area, 6);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].rect, Rect::new(0, 10, 20, 2));

        assert!(artifact.screen_hitboxes(area, 8).is_empty());
    }

    fn outcome_with_lines(lines: &[String], exit_code: i32) -> BashOutcome {
        BashOutcome {
            exit_code: Some(exit_code),
            signal: None,
            output: format!("exit code: {exit_code}\n\n{}\n", lines.join("\n")),
            inline: true,
            path: Some(PathBuf::from("/tmp/session/output/0.log")),
            bytes: lines.join("\n").len() as u64,
            lines: lines.len() as u64,
            truncated: false,
            timed_out: false,
            interrupted: false,
        }
    }

    fn image_attachment(id: &str, width: u32, height: u32) -> Attachment {
        Attachment {
            id: id.to_string(),
            mime: "image/png".to_string(),
            bytes: 2048,
            width,
            height,
            path: PathBuf::from(format!("/tmp/attachments/{id}.png")),
            origin: crate::attachment::AttachmentOrigin::Paste,
            animated: false,
            note: None,
        }
    }

    #[test]
    fn user_message_attachment_reserves_an_image_block_after_the_text() {
        let mut tab = AgentTab::new("main", "main");
        tab.blocks.push(super::super::TranscriptBlock {
            kind: BlockKind::User,
            body: "what is this?".to_string(),
        });
        tab.block_attachments
            .insert(0, vec![image_attachment("demo", 800, 400)]);

        let artifact = build_transcript_rows(&tab, 80);

        assert_eq!(artifact.images.len(), 1);
        let image = &artifact.images[0];
        assert!(image.top_row > 0, "the image follows the user text");
        assert_eq!(image.attachment.id, "demo");
        assert!(image.display_width <= 56);
        assert!(image.rows >= 1);
        assert!(image.reserved_rows >= image.rows);
        assert!(
            artifact
                .hitboxes
                .iter()
                .any(|hitbox| hitbox.action == HitboxAction::ZoomImage { id: "demo".into() }),
            "the whole placeholder is a zoom target: {:?}",
            artifact.hitboxes
        );
        let open = artifact
            .hitboxes
            .iter()
            .find(|hitbox| matches!(hitbox.action, HitboxAction::OpenLink(LinkTarget::File(_))))
            .expect("open attachment hitbox");
        assert!(
            matches!(&open.action, HitboxAction::OpenLink(LinkTarget::File(path)) if path.ends_with("demo.png")),
            "{:?}",
            open.action
        );
        let copy = artifact
            .hitboxes
            .iter()
            .find(|hitbox| matches!(&hitbox.action, HitboxAction::Copy(text) if text.ends_with("demo.png")))
            .expect("copy attachment hitbox");
        assert!(
            open.z > 1 && copy.z > 1,
            "actions sit above the zoom target"
        );
        let visible = artifact.plain_rows().join("\n");
        assert!(visible.contains("demo.png"), "{visible}");
        assert!(visible.contains("PNG"), "{visible}");
        assert!(visible.contains("800×400"), "{visible}");
        assert!(
            visible.contains("open") && visible.contains("copy"),
            "{visible}"
        );
        assert!(!visible.contains('\u{1b}'), "escape sequence in rows");
    }

    #[test]
    fn animated_attachment_rows_state_motion_is_not_preserved_once() {
        let mut tab = AgentTab::new("main", "main");
        tab.blocks.push(super::super::TranscriptBlock {
            kind: BlockKind::User,
            body: "look".to_string(),
        });
        let mut attachment = image_attachment("motion", 800, 400);
        attachment.animated = true;
        attachment.note = Some("GIF flattened to first frame; motion is not preserved".to_string());
        tab.block_attachments.insert(0, vec![attachment]);

        let artifact = build_transcript_rows(&tab, 80);
        let visible = artifact.plain_rows().join("\n");

        assert_eq!(
            visible.matches("motion is not preserved").count(),
            1,
            "the note appears once per attachment: {visible}"
        );
    }

    #[test]
    fn inline_image_rows_stay_stable_while_only_text_streams() {
        let mut tab = AgentTab::new("main", "main");
        tab.blocks.push(super::super::TranscriptBlock {
            kind: BlockKind::User,
            body: "look".to_string(),
        });
        tab.block_attachments
            .insert(0, vec![image_attachment("stable", 800, 400)]);
        let first = build_transcript_rows(&tab, 80);
        let first_top = first.images[0].top_row;
        let first_rows = first.images[0].reserved_rows;

        tab.streaming = Some("streaming answer text".to_string());
        let second = build_transcript_rows(&tab, 80);

        assert_eq!(second.images[0].top_row, first_top);
        assert_eq!(second.images[0].reserved_rows, first_rows);
    }

    fn tool_tab(card: ToolCard) -> AgentTab {
        let mut tab = AgentTab::new("main", "main");
        let index = tab.blocks.len();
        tab.blocks.push(super::super::TranscriptBlock {
            kind: BlockKind::Tool,
            body: String::new(),
        });
        tab.tool_cards.insert(index, card);
        tab
    }

    fn numbered_lines(count: usize) -> Vec<String> {
        (0..count).map(|i| format!("line {i}")).collect()
    }

    #[test]
    fn successful_unexpanded_call_renders_one_quiet_row() {
        let mut card = ToolCard::new("call-quiet", "rg --files src", 120)
            .with_fixed_elapsed(Duration::from_millis(300));
        card.finish(outcome_with_lines(&numbered_lines(3), 0));
        let tab = tool_tab(card);

        let artifact = build_transcript_rows(&tab, 80);
        let rows = artifact.plain_rows();

        assert_eq!(
            rows.len(),
            1,
            "quiet row must not add adjacent rows: {rows:#?}"
        );
        let row = &rows[0];
        assert!(row.contains('⌘'), "{row}");
        assert!(row.contains("rg --files src"), "{row}");
        assert!(row.contains("✓ 0.3s"), "{row}");
        assert!(row.contains("3 lines"), "{row}");
        assert!(!row.contains('╭'), "{row}");
        assert!(!row.contains('╰'), "{row}");
        assert!(!row.contains('│'), "{row}");
        let expand = artifact
            .hitboxes
            .iter()
            .find(|hitbox| {
                hitbox.action
                    == HitboxAction::Expand {
                        key: "call-quiet".into(),
                    }
            })
            .expect("quiet row expand hitbox");
        assert_eq!(expand.rect.width, 80, "the row hitbox must span the row");
        assert_eq!(expand.priority, PRIORITY_TRANSCRIPT);
    }

    fn quiet_card(call_id: &str, command: &str, lines: usize, elapsed_ms: u64) -> ToolCard {
        let mut card = ToolCard::new(call_id, command, 120)
            .with_fixed_elapsed(Duration::from_millis(elapsed_ms));
        card.finish(outcome_with_lines(&numbered_lines(lines), 0));
        card
    }

    fn failed_card(call_id: &str, command: &str, exit_code: i32, elapsed_ms: u64) -> ToolCard {
        let mut card = ToolCard::new(call_id, command, 120)
            .with_fixed_elapsed(Duration::from_millis(elapsed_ms));
        card.finish(outcome_with_lines(&numbered_lines(2), exit_code));
        card
    }

    fn run_tab(cards: Vec<ToolCard>) -> AgentTab {
        let mut tab = AgentTab::new("main", "main");
        for card in cards {
            let index = tab.blocks.len();
            tab.blocks.push(super::super::TranscriptBlock {
                kind: BlockKind::Tool,
                body: String::new(),
            });
            tab.tool_cards.insert(index, card);
        }
        tab
    }

    #[test]
    fn adjacent_tool_calls_group_under_one_header_and_narration_splits_runs() {
        let mut tab = run_tab(vec![
            quiet_card("call-a", "cargo test", 2, 300),
            quiet_card("call-b", "rg --files", 24, 400),
        ]);
        tab.blocks.push(super::super::TranscriptBlock {
            kind: BlockKind::Assistant,
            body: "between the runs".to_string(),
        });
        let index = tab.blocks.len();
        tab.blocks.push(super::super::TranscriptBlock {
            kind: BlockKind::Tool,
            body: String::new(),
        });
        tab.tool_cards
            .insert(index, quiet_card("call-c", "git status", 2, 500));

        let artifact = build_transcript_rows(&tab, 80);
        let rows = artifact.plain_rows();
        let joined = rows.join("\n");

        assert_eq!(
            rows.iter().filter(|row| row.contains("calls")).count(),
            1,
            "only the two-call run carries a header: {rows:#?}"
        );
        assert!(joined.contains("⌘ 2 calls · 0.7s"), "{joined}");
        assert!(
            !joined.contains("1 calls"),
            "a single-call run gets no group header: {joined}"
        );
        assert!(joined.contains("between the runs"), "{joined}");
        assert_eq!(
            rows.iter().filter(|row| row.contains("cargo test")).count(),
            1,
            "the run renders each call once: {rows:#?}"
        );
    }

    #[test]
    fn run_header_counts_failures_only_when_non_zero() {
        let mut tab = run_tab(vec![
            quiet_card("call-a", "cargo test", 2, 300),
            failed_card("call-b", "rg --files", 101, 2100),
            quiet_card("call-c", "git status", 2, 500),
        ]);
        tab.blocks.push(super::super::TranscriptBlock {
            kind: BlockKind::Assistant,
            body: "done".to_string(),
        });

        let artifact = build_transcript_rows(&tab, 100);
        let joined = artifact.plain_rows().join("\n");

        assert!(joined.contains("⌘ 3 calls · 2.9s · 1 failed"), "{joined}");
        assert!(!joined.contains("0 failed"), "{joined}");
    }

    #[test]
    fn newest_run_expands_while_busy_and_settles_to_collapsed() {
        let mut tab = run_tab(vec![
            quiet_card("call-a", "cargo test", 2, 300),
            quiet_card("call-b", "rg --files", 24, 400),
        ]);
        tab.cancel = Some(tokio_util::sync::CancellationToken::new());

        let busy = build_transcript_rows(&tab, 100);
        let busy_rows = busy.plain_rows();
        assert!(busy_rows.join("\n").contains("⌘ 2 calls · 0.7s"));
        assert!(
            busy_rows.iter().any(|row| row.contains("$ cargo test")),
            "the live newest run renders its cards: {busy_rows:#?}"
        );
        assert!(
            busy_rows.iter().any(|row| row.contains("$ rg --files")),
            "the live newest run renders its cards: {busy_rows:#?}"
        );

        tab.cancel = None;
        let settled = build_transcript_rows(&tab, 100);
        let settled_rows = settled.plain_rows();
        assert!(settled_rows.join("\n").contains("⌘ 2 calls · 0.7s"));
        assert!(
            !settled_rows.iter().any(|row| row.contains("$ cargo test")),
            "a settled run folds to rows: {settled_rows:#?}"
        );
        assert!(
            settled_rows
                .iter()
                .any(|row| row.contains("⌘ cargo test") && row.starts_with("  ")),
            "the folded run keeps one indented row per call: {settled_rows:#?}"
        );
    }

    #[test]
    fn newest_run_stays_expanded_while_busy_even_after_narration() {
        let mut tab = run_tab(vec![
            quiet_card("call-a", "cargo test", 2, 300),
            quiet_card("call-b", "rg --files", 24, 400),
        ]);
        tab.blocks.push(super::super::TranscriptBlock {
            kind: BlockKind::Assistant,
            body: "narration after the newest run".to_string(),
        });
        tab.cancel = Some(tokio_util::sync::CancellationToken::new());

        let rows = build_transcript_rows(&tab, 100).plain_rows();
        assert!(
            rows.iter().any(|row| row.contains("$ cargo test")),
            "the newest run stays expanded while the turn is live: {rows:#?}"
        );
        assert!(rows.join("\n").contains("narration after the newest run"));
    }

    #[test]
    fn interrupted_run_is_not_counted_as_a_failure() {
        let mut interrupted = quiet_card("call-a", "sleep 30", 0, 700);
        let mut outcome = outcome_with_lines(&numbered_lines(2), 124);
        outcome.interrupted = true;
        interrupted.finish(outcome);
        let mut tab = run_tab(vec![
            interrupted,
            quiet_card("call-b", "rg --files", 2, 400),
        ]);
        tab.blocks.push(super::super::TranscriptBlock {
            kind: BlockKind::Assistant,
            body: "settled".to_string(),
        });

        let artifact = build_transcript_rows(&tab, 100);
        let rows = artifact.plain_rows();
        assert!(!rows.join("\n").contains("failed"), "{rows:#?}");
        assert!(
            !rows.iter().any(|row| row.contains("$ sleep 30")),
            "a settled interrupted run folds like a success: {rows:#?}"
        );
    }

    #[test]
    fn settled_failing_run_stays_expanded_and_manual_state_overrides_it() {
        let mut tab = run_tab(vec![
            quiet_card("call-a", "cargo test", 2, 300),
            failed_card("call-b", "rg --files", 101, 2100),
        ]);
        tab.blocks.push(super::super::TranscriptBlock {
            kind: BlockKind::Assistant,
            body: "done".to_string(),
        });

        let artifact = build_transcript_rows(&tab, 100);
        let rows = artifact.plain_rows();
        assert!(rows.join("\n").contains("⌘ 2 calls · 2.4s · 1 failed"));
        assert!(
            rows.iter().any(|row| row.contains("$ rg --files")),
            "a settled failing run keeps its cards visible: {rows:#?}"
        );
        assert!(artifact.hitboxes.iter().any(|hitbox| matches!(
            &hitbox.action,
            HitboxAction::SetRunExpanded { key, expanded: false } if key == "run:call-a"
        )));

        tab.run_expansion.insert("run:call-a".to_string(), false);
        let folded = build_transcript_rows(&tab, 100);
        let folded_rows = folded.plain_rows();
        assert!(
            !folded_rows.iter().any(|row| row.contains("$ rg --files")),
            "manual collapse overrides the failure default: {folded_rows:#?}"
        );
        assert!(folded.hitboxes.iter().any(|hitbox| matches!(
            &hitbox.action,
            HitboxAction::SetRunExpanded { key, expanded: true } if key == "run:call-a"
        )));

        tab.run_expansion.insert("run:call-a".to_string(), true);
        let reopened = build_transcript_rows(&tab, 100);
        assert!(
            reopened
                .plain_rows()
                .iter()
                .any(|row| row.contains("$ rg --files")),
            "manual expand overrides the settled default"
        );
    }

    #[test]
    fn expanded_run_renders_cards_in_order_without_per_call_toggles() {
        let mut tab = run_tab(vec![
            quiet_card("call-a", "first command", 2, 300),
            quiet_card("call-b", "second command", 2, 400),
        ]);
        tab.run_expansion.insert("run:call-a".to_string(), true);

        let artifact = build_transcript_rows(&tab, 100);
        let rows = artifact.plain_rows();
        let first = rows.iter().position(|row| row.contains("$ first command"));
        let second = rows.iter().position(|row| row.contains("$ second command"));
        assert!(first.is_some() && second.is_some(), "{rows:#?}");
        assert!(first < second, "cards keep their original order: {rows:#?}");
        assert!(
            !artifact.hitboxes.iter().any(|hitbox| matches!(
                hitbox.action,
                HitboxAction::Collapse { .. } | HitboxAction::Expand { .. }
            )),
            "the run header is the single toggle; cards carry no per-call toggle"
        );
        assert!(artifact.hitboxes.iter().any(|hitbox| matches!(
            &hitbox.action,
            HitboxAction::SetRunExpanded { key, expanded: false } if key == "run:call-a"
        )));
    }

    #[test]
    fn replay_tool_blocks_without_cards_group_by_adjacency() {
        let mut tab = AgentTab::new("main", "main");
        for body in [
            "$ cargo test\n  ✓ exit 0 · 120 bytes · 2 lines",
            "$ rg --files\n  ✖ exit 1 · 40 bytes · 0 lines",
        ] {
            tab.blocks.push(super::super::TranscriptBlock {
                kind: BlockKind::Tool,
                body: body.to_string(),
            });
        }
        tab.run_expansion.insert("run:block:0".to_string(), false);

        let artifact = build_transcript_rows(&tab, 100);
        let rows = artifact.plain_rows();
        let joined = rows.join("\n");
        assert!(joined.contains("⌘ 2 calls · — · 1 failed"), "{rows:#?}");
        assert!(
            !joined.contains("0.0s"),
            "replayed calls without live state show — rather than claiming zero: {rows:#?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("⌘ cargo test") && row.starts_with("  ")),
            "{rows:#?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("⌘ rg --files") && row.starts_with("  ")),
            "{rows:#?}"
        );
        assert!(
            !artifact
                .hitboxes
                .iter()
                .any(|hitbox| matches!(hitbox.action, HitboxAction::Expand { .. })),
            "replayed rows have no live per-call state to expand"
        );
    }

    #[test]
    fn folded_run_renders_a_five_call_burst_far_shorter_than_expanded_cards() {
        let cards = (0..5)
            .map(|index| {
                quiet_card(
                    &format!("call-{index}"),
                    &format!("command {index}"),
                    2,
                    300,
                )
            })
            .collect();
        let mut tab = run_tab(cards);

        let folded = build_transcript_rows(&tab, 100);
        assert_eq!(
            folded.rows.len(),
            6,
            "five folded calls are one header plus five rows: {:#?}",
            folded.plain_rows()
        );

        tab.run_expansion.insert("run:call-0".to_string(), true);
        let expanded = build_transcript_rows(&tab, 100);
        assert!(
            expanded.rows.len() > folded.rows.len() * 2,
            "expanded full cards must be materially taller: folded={} expanded={}",
            folded.rows.len(),
            expanded.rows.len()
        );
    }

    #[test]
    fn per_call_expansion_opens_one_card_inside_a_folded_run() {
        let mut tab = run_tab(vec![
            quiet_card("call-a", "first command", 2, 300),
            quiet_card("call-b", "second command", 2, 400),
        ]);
        tab.expanded_calls.insert("call-a".to_string());

        let artifact = build_transcript_rows(&tab, 100);
        let rows = artifact.plain_rows();
        assert!(rows.join("\n").contains("⌘ 2 calls · 0.7s"));
        assert!(
            rows.iter().any(|row| row.contains("$ first command")),
            "{rows:#?}"
        );
        assert!(
            !rows.iter().any(|row| row.contains("$ second command")),
            "only the clicked call opens; the other stays a folded row: {rows:#?}"
        );
        assert!(artifact.hitboxes.iter().any(|hitbox| matches!(
            &hitbox.action,
            HitboxAction::Collapse { key } if key == "call-a"
        )));
        assert!(artifact.hitboxes.iter().any(|hitbox| matches!(
            &hitbox.action,
            HitboxAction::Expand { key } if key == "call-b"
        )));
    }

    #[test]
    fn narrow_runs_clip_every_row_to_the_width_without_losing_the_badge() {
        let cards = (0..3)
            .map(|index| {
                quiet_card(
                    &format!("call-{index}"),
                    "a very long command line that must be clipped",
                    24,
                    300,
                )
            })
            .collect();
        let mut tab = run_tab(cards);
        let width = 20;

        let folded = build_transcript_rows(&tab, width);
        assert!(
            folded.rows.iter().all(|row| row.text.width() <= width),
            "{:#?}",
            folded.plain_rows()
        );
        assert!(folded.plain_rows()[0].contains("3 calls"));
        assert!(
            folded.plain_rows()[1].contains('✓'),
            "the status badge survives narrow widths: {:#?}",
            folded.plain_rows()
        );

        tab.run_expansion.insert("run:call-0".to_string(), true);
        let expanded = build_transcript_rows(&tab, width);
        assert!(
            expanded.rows.iter().all(|row| row.text.width() <= width),
            "{:#?}",
            expanded.plain_rows()
        );
    }

    #[test]
    fn presentation_collapses_only_successful_unexpanded_calls() {
        let running = ToolCard::new("running", "sleep 2", 30);
        assert_eq!(running.presentation(false), ToolCallPresentation::Card);

        let mut success = ToolCard::new("success", "true", 30);
        success.finish(outcome_with_lines(&[], 0));
        assert_eq!(
            success.presentation(false),
            ToolCallPresentation::CompactRow
        );
        assert_eq!(success.presentation(true), ToolCallPresentation::Card);

        let mut failed = ToolCard::new("failed", "false", 30);
        failed.finish(outcome_with_lines(&[], 1));
        assert_eq!(failed.presentation(false), ToolCallPresentation::Card);

        let mut timed_out = ToolCard::new("timeout", "sleep 2", 30);
        let mut outcome = outcome_with_lines(&[], 124);
        outcome.timed_out = true;
        timed_out.finish(outcome);
        assert_eq!(timed_out.presentation(false), ToolCallPresentation::Card);

        let mut interrupted = ToolCard::new("interrupt", "sleep 2", 30);
        let mut outcome = outcome_with_lines(&[], 124);
        outcome.interrupted = true;
        interrupted.finish(outcome);
        assert_eq!(interrupted.presentation(false), ToolCallPresentation::Card);
    }

    #[test]
    fn tool_output_preview_points_at_non_inline_output_and_hides_empty_output() {
        let mut pointer = outcome_with_lines(&numbered_lines(2), 0);
        pointer.inline = false;
        pointer.path = Some(PathBuf::from("/tmp/session/output/42.log"));
        assert_eq!(
            tool_output_preview(&pointer, false),
            ToolOutputPreview::Pointer(PathBuf::from("/tmp/session/output/42.log"))
        );
        assert_eq!(
            tool_output_preview(&pointer, true),
            ToolOutputPreview::Pointer(PathBuf::from("/tmp/session/output/42.log")),
            "the card never inlines non-inline output, even expanded"
        );

        let empty = outcome_with_lines(&[], 0);
        assert_eq!(tool_output_preview(&empty, false), ToolOutputPreview::None);
        assert_eq!(tool_output_preview(&empty, true), ToolOutputPreview::None);
    }

    #[test]
    fn tool_output_preview_shows_all_only_for_expanded_or_short_failures() {
        let success = outcome_with_lines(&numbered_lines(8), 0);
        assert_eq!(
            tool_output_preview(&success, false),
            ToolOutputPreview::None,
            "a quiet success carries its hint on the row, not a preview"
        );
        assert_eq!(
            tool_output_preview(&success, true),
            ToolOutputPreview::All(numbered_lines(8))
        );

        let short_failure = outcome_with_lines(&numbered_lines(6), 101);
        assert_eq!(
            tool_output_preview(&short_failure, false),
            ToolOutputPreview::All(numbered_lines(6)),
            "a short failure fits without a marker"
        );
    }

    #[test]
    fn tool_output_preview_shows_a_failure_tail_with_an_exact_hidden_count() {
        let moderate = numbered_lines(10);
        let outcome = outcome_with_lines(&moderate, 101);
        assert_eq!(
            tool_output_preview(&outcome, false),
            ToolOutputPreview::Tail {
                hidden: 4,
                lines: moderate[4..].to_vec(),
            }
        );

        // The policy boundaries: the tail threshold still fits whole, one more
        // line starts hiding, and the collapse threshold switches to head/tail.
        let at_tail = outcome_with_lines(&numbered_lines(PREVIEW_TAIL_ROWS), 101);
        assert_eq!(
            tool_output_preview(&at_tail, false),
            ToolOutputPreview::All(numbered_lines(PREVIEW_TAIL_ROWS))
        );
        let just_over = outcome_with_lines(&numbered_lines(PREVIEW_TAIL_ROWS + 1), 101);
        assert_eq!(
            tool_output_preview(&just_over, false),
            ToolOutputPreview::Tail {
                hidden: 1,
                lines: numbered_lines(PREVIEW_TAIL_ROWS + 1)[1..].to_vec(),
            }
        );
        let at_collapse = outcome_with_lines(&numbered_lines(COLLAPSE_THRESHOLD_ROWS), 101);
        assert_eq!(
            tool_output_preview(&at_collapse, false),
            ToolOutputPreview::Tail {
                hidden: COLLAPSE_THRESHOLD_ROWS - PREVIEW_TAIL_ROWS,
                lines: numbered_lines(COLLAPSE_THRESHOLD_ROWS)
                    [(COLLAPSE_THRESHOLD_ROWS - PREVIEW_TAIL_ROWS)..]
                    .to_vec(),
            }
        );
    }

    #[test]
    fn tool_output_preview_shows_both_edges_of_a_huge_failure() {
        let huge = numbered_lines(30);
        let outcome = outcome_with_lines(&huge, 101);
        assert_eq!(
            tool_output_preview(&outcome, false),
            ToolOutputPreview::HeadTail {
                head: huge[..PREVIEW_EDGE_ROWS].to_vec(),
                elided: 30 - 2 * PREVIEW_EDGE_ROWS,
                tail: huge[30 - PREVIEW_EDGE_ROWS..].to_vec(),
            }
        );

        let just_over = outcome_with_lines(&numbered_lines(COLLAPSE_THRESHOLD_ROWS + 1), 101);
        assert_eq!(
            tool_output_preview(&just_over, false),
            ToolOutputPreview::HeadTail {
                head: numbered_lines(COLLAPSE_THRESHOLD_ROWS + 1)[..PREVIEW_EDGE_ROWS].to_vec(),
                elided: COLLAPSE_THRESHOLD_ROWS + 1 - 2 * PREVIEW_EDGE_ROWS,
                tail: numbered_lines(COLLAPSE_THRESHOLD_ROWS + 1)
                    [COLLAPSE_THRESHOLD_ROWS + 1 - PREVIEW_EDGE_ROWS..]
                    .to_vec(),
            }
        );
    }

    #[test]
    fn tool_output_preview_expands_failures_and_treats_timeouts_and_interrupts_as_failures() {
        let lines = numbered_lines(20);
        let failed = outcome_with_lines(&lines, 101);
        assert_eq!(
            tool_output_preview(&failed, true),
            ToolOutputPreview::All(lines.clone())
        );

        let mut timed_out = outcome_with_lines(&lines, 124);
        timed_out.timed_out = true;
        assert!(matches!(
            tool_output_preview(&timed_out, false),
            ToolOutputPreview::HeadTail { .. }
        ));

        let mut interrupted = outcome_with_lines(&lines, 124);
        interrupted.interrupted = true;
        assert!(matches!(
            tool_output_preview(&interrupted, false),
            ToolOutputPreview::HeadTail { .. }
        ));
    }

    #[test]
    fn quiet_row_clips_command_without_losing_the_status_or_overflowing() {
        let mut card = ToolCard::new(
            "call-narrow-row",
            "rg --files --hidden --glob '!target' --glob '!node_modules' src tests",
            120,
        )
        .with_fixed_elapsed(Duration::from_millis(1200));
        card.finish(outcome_with_lines(&numbered_lines(3), 0));
        let tab = tool_tab(card);

        for width in [60, 40, 24] {
            let artifact = build_transcript_rows(&tab, width);
            let rows = artifact.plain_rows();
            assert_eq!(rows.len(), 1, "{width}: {rows:#?}");
            assert!(rows[0].width() <= width, "{width}: {:?}", rows[0]);
            assert!(rows[0].contains("✓ 1.2s"), "{width}: {:?}", rows[0]);
            assert!(rows[0].contains("3 lines"), "{width}: {:?}", rows[0]);
            assert!(rows[0].contains('…'), "{width}: {:?}", rows[0]);
        }

        // When even the hint cannot fit, the status still survives and the
        // command takes the remaining columns.
        let artifact = build_transcript_rows(&tab, 16);
        let rows = artifact.plain_rows();
        assert_eq!(rows.len(), 1, "{rows:#?}");
        assert!(rows[0].width() <= 16, "{rows:?}");
        assert!(rows[0].contains("✓ 1.2s"), "{rows:?}");
        assert!(!rows[0].contains("3 lines"), "{rows:?}");
    }

    #[test]
    fn quiet_row_shows_the_non_inline_output_pointer() {
        let mut card = ToolCard::new("call-path", "cargo test", 120)
            .with_fixed_elapsed(Duration::from_millis(300));
        let mut outcome = outcome_with_lines(&[], 0);
        outcome.inline = false;
        outcome.path = Some(PathBuf::from("/tmp/session/output/42.log"));
        card.finish(outcome);
        let tab = tool_tab(card);

        let row = build_transcript_rows(&tab, 100).plain_rows().join("\n");
        assert!(row.contains("→ /tmp/session/output/42.log"), "{row}");
        assert!(!row.contains("0 lines"), "{row}");
    }

    #[test]
    fn quiet_row_omits_the_hint_when_there_is_no_output() {
        let mut card =
            ToolCard::new("call-empty", "true", 120).with_fixed_elapsed(Duration::from_millis(300));
        card.finish(outcome_with_lines(&[], 0));
        let tab = tool_tab(card);

        let row = build_transcript_rows(&tab, 80).plain_rows().join("\n");
        assert!(row.contains("✓ 0.3s"), "{row}");
        assert!(!row.contains("lines"), "{row}");
        assert!(!row.contains('→'), "{row}");
    }

    #[test]
    fn quiet_row_falls_back_to_bytes_for_unterminated_output() {
        let mut card = ToolCard::new("call-bytes", "printf hi", 120)
            .with_fixed_elapsed(Duration::from_millis(300));
        let mut outcome = outcome_with_lines(&[], 0);
        outcome.output = "exit code: 0\n\nhi".to_string();
        outcome.lines = 0;
        outcome.bytes = 2;
        card.finish(outcome);
        let tab = tool_tab(card);

        let row = build_transcript_rows(&tab, 80).plain_rows().join("\n");
        assert!(row.contains("2 bytes"), "{row}");
    }

    #[test]
    fn finished_call_freezes_its_elapsed_time() {
        let mut card = ToolCard::new("call-frozen", "true", 120);
        card.started -= Duration::from_secs(5);
        card.finish(outcome_with_lines(&[], 0));
        let frozen = card.elapsed(Instant::now());
        assert!(frozen >= Duration::from_secs(5), "{frozen:?}");
        assert_eq!(
            card.elapsed(Instant::now() + Duration::from_secs(10)),
            frozen,
            "a finished call's duration must not keep growing"
        );
    }

    #[test]
    fn running_and_failed_calls_keep_framed_cards() {
        let running =
            ToolCard::new("call-running", "sleep 2", 30).with_fixed_elapsed(Duration::from_secs(1));
        let running_rows = build_transcript_rows(&tool_tab(running), 80)
            .plain_rows()
            .join("\n");
        assert!(running_rows.contains('╭'), "{running_rows}");
        assert!(running_rows.contains("● running 1.0s"), "{running_rows}");
        assert!(running_rows.contains("timeout 30s"), "{running_rows}");

        let mut failed =
            ToolCard::new("call-failed", "false", 30).with_fixed_elapsed(Duration::from_secs(1));
        failed.finish(outcome_with_lines(&["boom".to_string()], 101));
        let failed_rows = build_transcript_rows(&tool_tab(failed), 80)
            .plain_rows()
            .join("\n");
        assert!(failed_rows.contains('╭'), "{failed_rows}");
        assert!(failed_rows.contains("✖ exit 101 · 1.0s"), "{failed_rows}");
    }

    #[test]
    fn expanded_quiet_success_card_still_offers_collapse() {
        let mut card = ToolCard::new("call-expanded-quiet", "rg --files src", 120)
            .with_fixed_elapsed(Duration::from_millis(300));
        card.finish(outcome_with_lines(&numbered_lines(3), 0));
        let mut tab = tool_tab(card);
        tab.expanded_calls.insert("call-expanded-quiet".to_string());

        let artifact = build_transcript_rows(&tab, 80);
        let visible = artifact.plain_rows().join("\n");
        assert!(visible.contains('╭'), "{visible}");
        assert!(visible.contains("$ rg --files src"), "{visible}");
        assert!(visible.contains("collapse"), "{visible}");
        assert!(!visible.contains("lines hidden"), "{visible}");
        assert!(artifact.hitboxes.iter().any(|hitbox| {
            hitbox.action
                == HitboxAction::Collapse {
                    key: "call-expanded-quiet".into(),
                }
        }));
    }

    #[test]
    fn expanded_empty_success_card_still_offers_collapse() {
        let mut card = ToolCard::new("call-empty-expanded", "true", 120)
            .with_fixed_elapsed(Duration::from_millis(300));
        card.finish(outcome_with_lines(&[], 0));
        let mut tab = tool_tab(card);
        tab.expanded_calls.insert("call-empty-expanded".to_string());

        let artifact = build_transcript_rows(&tab, 80);
        assert!(artifact.plain_rows().join("\n").contains("collapse"));
        assert!(artifact.hitboxes.iter().any(|hitbox| {
            hitbox.action
                == HitboxAction::Collapse {
                    key: "call-empty-expanded".into(),
                }
        }));
    }

    #[test]
    fn quiet_success_row_does_not_show_preview_until_expanded() {
        let lines = numbered_lines(30);
        let mut card =
            ToolCard::new("call-1", "seq 30", 120).with_fixed_elapsed(Duration::from_millis(1200));
        card.finish(outcome_with_lines(&lines, 0));
        let mut tab = tool_tab(card);

        let artifact = build_transcript_rows(&tab, 80);
        let visible = artifact.plain_rows().join("\n");
        assert_eq!(artifact.rows.len(), 1, "{visible}");
        assert!(visible.contains("30 lines"), "{visible}");
        assert!(!visible.contains("line 0"), "{visible}");
        assert!(artifact.hitboxes.iter().any(|hitbox| {
            hitbox.action
                == HitboxAction::Expand {
                    key: "call-1".into(),
                }
        }));

        tab.expanded_calls.insert("call-1".to_string());
        let expanded = build_transcript_rows(&tab, 80).plain_rows().join("\n");
        assert!(expanded.contains("line 0"), "{expanded}");
        assert!(expanded.contains("line 29"), "{expanded}");
        assert!(expanded.contains("30 lines · collapse"), "{expanded}");
    }

    #[test]
    fn expanded_tool_card_shows_every_output_line_and_a_collapse_control() {
        let lines = numbered_lines(30);
        let mut card =
            ToolCard::new("call-1", "seq 30", 120).with_fixed_elapsed(Duration::from_millis(1200));
        card.finish(outcome_with_lines(&lines, 0));
        let mut tab = tool_tab(card);
        tab.expanded_calls.insert("call-1".to_string());

        let artifact = build_transcript_rows(&tab, 80);
        let visible = artifact.plain_rows().join("\n");

        assert!(visible.contains("line 15"), "{visible}");
        assert!(!visible.contains("lines hidden"), "{visible}");
        assert!(visible.contains("30 lines · collapse"), "{visible}");
        assert!(artifact.hitboxes.iter().any(|hitbox| {
            hitbox.action
                == HitboxAction::Collapse {
                    key: "call-1".into(),
                }
        }));
    }

    #[test]
    fn tool_card_copies_the_command_exactly_without_prompt_or_chrome() {
        let command = "cargo test -- --nocapture";
        let card =
            ToolCard::new("call-9", command, 120).with_fixed_elapsed(Duration::from_millis(500));
        let tab = tool_tab(card);

        let artifact = build_transcript_rows(&tab, 80);
        let copied = artifact
            .hitboxes
            .iter()
            .find_map(|hitbox| match &hitbox.action {
                HitboxAction::Copy(text) => Some(text.clone()),
                _ => None,
            })
            .expect("command copy hitbox");
        assert_eq!(copied, command);
        assert!(!copied.contains("$ "));
        let visible = artifact.plain_rows().join("\n");
        assert!(visible.contains("$ cargo test"), "{visible}");
        assert!(!visible.contains('\u{1b}'), "escape sequence in rows");
    }

    #[test]
    fn running_tool_card_shows_live_elapsed_indicator_and_timeout() {
        let card =
            ToolCard::new("call-2", "sleep 2", 30).with_fixed_elapsed(Duration::from_millis(1200));
        let tab = tool_tab(card);

        let visible = build_transcript_rows(&tab, 80).plain_rows().join("\n");
        assert!(
            visible.contains("● running 1.2s · timeout 30s"),
            "{visible}"
        );
    }

    #[test]
    fn failed_tool_card_uses_error_badge_and_exit_code() {
        let mut card =
            ToolCard::new("call-3", "false", 30).with_fixed_elapsed(Duration::from_millis(2500));
        card.finish(outcome_with_lines(&["boom".to_string()], 101));
        let tab = tool_tab(card);

        let visible = build_transcript_rows(&tab, 80).plain_rows().join("\n");
        assert!(visible.contains("✖ exit 101 · 2.5s"), "{visible}");
        assert!(visible.contains("boom"), "{visible}");
    }

    fn output_rows(rows: &[String]) -> Vec<&String> {
        rows.iter().filter(|row| row.contains("line ")).collect()
    }

    #[test]
    fn failed_card_shows_head_and_tail_with_an_elided_count() {
        let mut card =
            ToolCard::new("call-huge", "seq 30", 120).with_fixed_elapsed(Duration::from_secs(1));
        card.finish(outcome_with_lines(&numbered_lines(30), 101));
        let tab = tool_tab(card);

        let artifact = build_transcript_rows(&tab, 120);
        let visible = artifact.plain_rows().join("\n");
        assert!(visible.contains("⋮ 26 lines elided"), "{visible}");
        assert!(visible.contains("… 26 lines hidden · expand"), "{visible}");

        let rows = artifact.plain_rows();
        let output = output_rows(&rows);
        assert_eq!(output.len(), 4, "only both edges are shown: {output:#?}");
        assert!(output[0].contains("line 0"), "{:?}", output[0]);
        assert!(output[1].contains("line 1"), "{:?}", output[1]);
        assert!(output[2].contains("line 28"), "{:?}", output[2]);
        assert!(output[3].contains("line 29"), "{:?}", output[3]);
    }

    #[test]
    fn failed_card_shows_its_tail_with_a_hidden_count() {
        let mut card =
            ToolCard::new("call-tail", "seq 10", 120).with_fixed_elapsed(Duration::from_secs(1));
        card.finish(outcome_with_lines(&numbered_lines(10), 101));
        let tab = tool_tab(card);

        let artifact = build_transcript_rows(&tab, 120);
        let visible = artifact.plain_rows().join("\n");
        assert!(visible.contains("… 4 lines hidden"), "{visible}");

        let rows = artifact.plain_rows();
        let output = output_rows(&rows);
        assert_eq!(output.len(), 6, "{output:#?}");
        assert!(output[0].contains("line 4"), "{:?}", output[0]);
        assert!(output[5].contains("line 9"), "{:?}", output[5]);
        for hidden in 0..4 {
            assert!(
                !visible.contains(&format!("line {hidden} ")),
                "leading line {hidden} leaked: {visible}"
            );
        }
    }

    #[test]
    fn moderate_failure_tail_keeps_an_expand_control_to_show_everything() {
        let mut card = ToolCard::new("call-tail-toggle", "seq 10", 120)
            .with_fixed_elapsed(Duration::from_secs(1));
        card.finish(outcome_with_lines(&numbered_lines(10), 101));
        let mut tab = tool_tab(card);

        let artifact = build_transcript_rows(&tab, 120);
        assert!(artifact.hitboxes.iter().any(|hitbox| {
            hitbox.action
                == HitboxAction::Expand {
                    key: "call-tail-toggle".into(),
                }
        }));

        tab.expanded_calls.insert("call-tail-toggle".to_string());
        let artifact = build_transcript_rows(&tab, 120);
        let visible = artifact.plain_rows().join("\n");
        assert!(visible.contains("line 0"), "{visible}");
        assert!(visible.contains("line 9"), "{visible}");
        assert!(!visible.contains("lines hidden"), "{visible}");
        assert!(artifact.hitboxes.iter().any(|hitbox| {
            hitbox.action
                == HitboxAction::Collapse {
                    key: "call-tail-toggle".into(),
                }
        }));
    }

    #[test]
    fn non_inline_failed_card_shows_only_the_pointer() {
        let mut card = ToolCard::new("call-pointer", "cargo test", 120)
            .with_fixed_elapsed(Duration::from_secs(1));
        let mut outcome = outcome_with_lines(&numbered_lines(20), 101);
        outcome.inline = false;
        outcome.path = Some(PathBuf::from("/tmp/session/output/42.log"));
        card.finish(outcome);
        let tab = tool_tab(card);

        let visible = build_transcript_rows(&tab, 120).plain_rows().join("\n");
        assert!(
            visible.contains("→ /tmp/session/output/42.log"),
            "{visible}"
        );
        assert!(!visible.contains("line 0"), "{visible}");
        assert!(!visible.contains("line 19"), "{visible}");
        assert!(!visible.contains("elided"), "{visible}");
        assert!(!visible.contains("hidden"), "{visible}");
    }

    #[test]
    fn empty_failure_card_renders_no_blank_preview_row() {
        let mut card = ToolCard::new("call-empty-failure", "false", 120)
            .with_fixed_elapsed(Duration::from_secs(1));
        card.finish(outcome_with_lines(&[], 101));
        let tab = tool_tab(card);

        let artifact = build_transcript_rows(&tab, 120);
        let rows = artifact.plain_rows();
        assert_eq!(
            rows.len(),
            4,
            "header, command, bottom border, trailing blank only: {rows:#?}"
        );
        assert!(rows[0].contains('╭'), "{rows:#?}");
        assert!(rows[1].contains("$ false"), "{rows:#?}");
        assert!(rows[2].contains('╰'), "{rows:#?}");
    }

    #[test]
    fn wrapped_failure_tail_rows_stay_inside_the_card() {
        let long = "q".repeat(200);
        let mut card = ToolCard::new("call-long-tail", "cat long.txt", 120)
            .with_fixed_elapsed(Duration::from_secs(1));
        card.finish(outcome_with_lines(std::slice::from_ref(&long), 101));
        let tab = tool_tab(card);

        let width = 60;
        let artifact = build_transcript_rows(&tab, width);
        let rows = artifact.plain_rows();
        assert!(rows.iter().all(|row| row.width() <= width), "{rows:#?}");
        let q_rows: Vec<&String> = rows.iter().filter(|row| row.contains('q')).collect();
        assert!(q_rows.len() > 1, "the tail did not wrap: {rows:#?}");
        for row in q_rows {
            assert!(
                row.trim_end().ends_with('│'),
                "wrapped row lost its right border: {row:?}"
            );
        }
    }

    #[test]
    fn tool_card_header_is_one_framed_row_with_status_and_no_floating_status_line() {
        let card =
            ToolCard::new("call-4", "sleep 2", 30).with_fixed_elapsed(Duration::from_millis(1200));
        let tab = tool_tab(card);

        let rows = build_transcript_rows(&tab, 80).plain_rows();
        let headers: Vec<&String> = rows.iter().filter(|row| row.contains("⌘ bash")).collect();
        assert_eq!(headers.len(), 1, "expected one header row: {rows:#?}");
        assert!(headers[0].starts_with("  ╭─ "), "{:?}", headers[0]);
        assert!(headers[0].contains("● running 1.2s"), "{:?}", headers[0]);
        assert!(headers[0].trim_end().ends_with('╮'), "{:?}", headers[0]);
        assert!(!rows.iter().any(|row| row.trim_start().starts_with("● ")));
    }

    #[test]
    fn long_tool_output_wraps_inside_the_card_without_breaking_the_right_border() {
        let long = "q".repeat(200);
        let mut card = ToolCard::new("call-long", "cat long.txt", 30)
            .with_fixed_elapsed(Duration::from_secs(1));
        card.finish(outcome_with_lines(std::slice::from_ref(&long), 0));
        let mut tab = tool_tab(card);
        tab.expanded_calls.insert("call-long".to_string());

        let width = 60;
        let rows = build_transcript_rows(&tab, width).plain_rows();

        assert!(
            rows.iter().all(|row| row.width() <= width),
            "a row overflowed the pane: {:?}",
            rows.iter()
                .map(|row| (row.width(), row.as_str()))
                .collect::<Vec<_>>()
        );
        let output_rows: Vec<&String> = rows.iter().filter(|row| row.contains('q')).collect();
        assert!(output_rows.len() > 1, "long output did not wrap: {rows:#?}");
        for row in &output_rows {
            assert!(
                row.trim_end().ends_with('│'),
                "wrapped row lost its right border: {row:?}"
            );
        }
        let q_count: usize = output_rows.iter().map(|row| row.matches('q').count()).sum();
        assert_eq!(q_count, long.len());
    }

    #[test]
    fn narrow_tool_card_header_drops_actions_before_the_status() {
        let card = ToolCard::new("call-narrow", "cargo test", 30)
            .with_fixed_elapsed(Duration::from_secs(1));
        let tab = tool_tab(card);

        let visible = build_transcript_rows(&tab, 40).plain_rows().join("\n");
        assert!(visible.contains("● running 1.0s"), "{visible}");
        assert!(!visible.contains("copy cmd"), "{visible}");

        // Even at a very narrow width the identity prefix yields before the
        // badge, so the status survives.
        let visible = build_transcript_rows(&tab, 24).plain_rows().join("\n");
        assert!(visible.contains("● running 1.0s"), "{visible}");
        assert!(!visible.contains("⌘ bash"), "{visible}");
    }

    #[test]
    fn narrow_failed_tool_card_keeps_retry_after_copy_is_dropped() {
        let mut card = ToolCard::new("call-retry-narrow", "cargo test", 120)
            .with_fixed_elapsed(Duration::from_secs(1));
        card.finish(outcome_with_lines(&["boom".to_string()], 101));
        let mut tab = tool_tab(card.clone());
        tab.retry_calls
            .insert("call-retry-narrow".into(), retry_from(&card));

        let visible = build_transcript_rows(&tab, 50).plain_rows().join("\n");
        assert!(visible.contains("↻ retry"), "{visible}");
        assert!(!visible.contains("copy cmd"), "{visible}");
        assert!(visible.contains("✖ exit 101 · 1.0s"), "{visible}");
    }

    fn retry_from(card: &ToolCard) -> RetryCall {
        RetryCall::new(
            card.call_id.clone(),
            card.command.clone(),
            card.outcome.clone().expect("completed card"),
        )
    }

    #[test]
    fn retry_affordance_is_offered_only_for_a_recorded_failed_call() {
        let mut failed =
            ToolCard::new("call-1", "cargo test", 30).with_fixed_elapsed(Duration::from_secs(1));
        failed.finish(outcome_with_lines(&["boom".to_string()], 101));
        let mut tab = tool_tab(failed.clone());

        let artifact = build_transcript_rows(&tab, 80);
        assert!(artifact
            .hitboxes
            .iter()
            .all(|hitbox| !matches!(hitbox.action, HitboxAction::Retry { .. })));
        assert!(!artifact.plain_rows().join("\n").contains("retry"));

        tab.retry_calls.insert("call-1".into(), retry_from(&failed));
        let artifact = build_transcript_rows(&tab, 80);
        assert!(artifact.plain_rows().join("\n").contains("↻ retry"));
        assert!(artifact.hitboxes.iter().any(|hitbox| {
            hitbox.action
                == HitboxAction::Retry {
                    call_id: "call-1".into(),
                }
        }));
    }

    #[test]
    fn retry_affordance_is_hidden_while_the_tab_is_busy() {
        let mut failed =
            ToolCard::new("call-1", "cargo test", 30).with_fixed_elapsed(Duration::from_secs(1));
        failed.finish(outcome_with_lines(&["boom".to_string()], 101));
        let mut tab = tool_tab(failed.clone());
        tab.retry_calls.insert("call-1".into(), retry_from(&failed));
        tab.cancel = Some(tokio_util::sync::CancellationToken::new());

        let artifact = build_transcript_rows(&tab, 80);
        assert!(artifact
            .hitboxes
            .iter()
            .all(|hitbox| !matches!(hitbox.action, HitboxAction::Retry { .. })));
    }

    #[test]
    fn retry_prompt_carries_the_command_and_compact_failure_summary() {
        let outcome = outcome_with_lines(
            &[
                "error: expected `;`".to_string(),
                "error: aborting due to previous error".to_string(),
                "third line".to_string(),
                "fourth line".to_string(),
            ],
            101,
        );
        let retry = RetryCall::new("call-1", "cargo check", outcome);
        let prompt = retry.prompt();

        assert!(prompt.contains("Command:\ncargo check"), "{prompt}");
        assert!(prompt.contains("Failure: exit 101"), "{prompt}");
        assert!(prompt.contains("error: expected `;`"), "{prompt}");
        assert!(prompt.contains("third line"), "{prompt}");
        assert!(!prompt.contains("fourth line"), "{prompt}");
    }

    #[test]
    fn failure_summary_covers_signal_timeout_and_interrupt() {
        let mut outcome = outcome_with_lines(&[], 1);
        outcome.exit_code = None;
        outcome.signal = Some(9);
        assert_eq!(RetryCall::new("c", "x", outcome).summary(), "signal 9");

        let mut outcome = outcome_with_lines(&[], 124);
        outcome.timed_out = true;
        assert_eq!(
            RetryCall::new("c", "x", outcome).summary(),
            "timed out (exit 124)"
        );

        let mut outcome = outcome_with_lines(&[], 124);
        outcome.interrupted = true;
        assert_eq!(RetryCall::new("c", "x", outcome).summary(), "interrupted");
    }
}
