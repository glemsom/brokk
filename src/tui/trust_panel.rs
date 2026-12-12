//! Right-rail trust panel: live telemetry, sandbox posture, session/VCS
//! provenance, skills, and the face image (ticket #9).
//!
//! The panel is a pure renderer over [`TrustInfo`]. Values that the provider
//! has not reported yet render as `—`, never as fabricated zeroes. The rail
//! also returns [`CopyHitbox`]es for its full session GUID and temp path so the
//! shell can wire mouse clicks (and a focused-key shortcut) to OSC 52.

use std::path::{Path, PathBuf};
use std::time::Duration;

use ratatui::layout::{Alignment, Rect, Size};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph, Wrap};
use ratatui::Frame;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::StatefulProtocol;
use ratatui_image::{Resize, StatefulImage};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::theme;
use crate::assets;
use crate::session::Session;

/// The provenance values with a copy affordance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyField {
    /// Full session GUID.
    SessionGuid,
    /// Full session temp directory (absolute).
    SessionTemp,
}

impl CopyField {
    /// Human-readable name for status messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::SessionGuid => "session GUID",
            Self::SessionTemp => "session temp path",
        }
    }
}

/// A clickable `[copy]` affordance produced while rendering the rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyHitbox {
    /// Which value the hitbox copies.
    pub field: CopyField,
    /// The cell range covered by `[copy]`.
    pub rect: Rect,
    /// The full value to put on the clipboard.
    pub value: String,
}

/// The values the trust panel displays.
#[derive(Debug, Clone)]
pub struct TrustInfo {
    /// Active model identifier.
    pub model: String,
    /// Sandbox posture string (`bubblewrap` or `unsafe`).
    pub posture: String,
    /// Workspace path.
    pub workspace: PathBuf,
    /// Git branch, or `—` when unavailable.
    pub git_branch: String,
    /// Session GUID string.
    pub session_id: String,
    /// Session temp directory.
    pub session_dir: PathBuf,
    /// Provider context window in tokens.
    pub context_window: usize,
    /// Tokens currently in context (last reported input + output).
    pub context_used: usize,
    /// Cumulative input tokens reported by the provider.
    pub tokens_in: u64,
    /// Cumulative output tokens reported by the provider.
    pub tokens_out: u64,
    /// Cumulative cached tokens, when the provider reports them.
    pub cached_tokens: Option<u64>,
    /// Turns used this session.
    pub turns_used: u32,
    /// Configured session turn cap.
    pub turn_cap: u32,
    /// Skills invoked this session: `(name, source marker U/W)`.
    pub skills: Vec<(String, char)>,
    /// Writable paths in effect for the sandbox (workspace, session temp,
    /// extras).
    pub writable_paths: Vec<PathBuf>,
    /// Whether the provider has reported usage for this session.
    pub usage_reported: bool,
    /// Measured elapsed time covered by the reported usage, for tok/s.
    pub elapsed: Option<Duration>,
}

impl TrustInfo {
    /// Whether any provider usage has been observed.
    ///
    /// The explicit flag covers providers that report a zero-token usage
    /// event; the value checks keep manually constructed info useful in tests.
    pub fn has_usage(&self) -> bool {
        self.usage_reported
            || self.tokens_in > 0
            || self.tokens_out > 0
            || self.cached_tokens.is_some()
            || self.context_used > 0
    }

    /// Threads a real [`Session`] into the display values.
    pub fn set_session(&mut self, session: &Session) {
        self.session_id = session.id().to_string();
        self.session_dir = session.dir().to_path_buf();
    }

    /// The full value behind a copy affordance.
    pub fn copy_value(&self, field: CopyField) -> String {
        match field {
            CopyField::SessionGuid => self.session_id.clone(),
            CopyField::SessionTemp => self.session_dir.display().to_string(),
        }
    }

    /// The workspace's display name: its final path component, or the full
    /// path when there is none (for example the filesystem root).
    fn workspace_name(&self) -> String {
        self.workspace
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.workspace.display().to_string())
    }

    /// Records a skill invocation; repeated invocations update the source
    /// marker rather than duplicating the row.
    pub fn note_skill(&mut self, name: impl Into<String>, source: &str) {
        let name = name.into();
        let marker = source_marker(source);
        if let Some(existing) = self
            .skills
            .iter_mut()
            .find(|(existing_name, _)| *existing_name == name)
        {
            existing.1 = marker;
        } else {
            self.skills.push((name, marker));
        }
    }

    /// Whether the session is running sandboxed.
    pub fn is_sandboxed(&self) -> bool {
        self.posture.eq_ignore_ascii_case("bubblewrap")
    }

    /// The posture line shown in the card.
    pub fn posture_line(&self) -> String {
        if self.is_sandboxed() {
            "🛡 BUBBLEWRAP (isolated)".to_string()
        } else {
            "⚠ UNSAFE (no sandbox)".to_string()
        }
    }

    /// The posture description; network wording is shared/unfiltered, matching
    /// the `--share-net` sandbox.
    pub fn posture_description(&self) -> &'static str {
        if self.is_sandboxed() {
            "Filesystem: workspace + session temp writable. Network: shared / unfiltered."
        } else {
            "bash runs with your privileges and full filesystem access. Network: shared / unfiltered."
        }
    }

    /// Short network line for compact rails.
    pub fn network_line(&self) -> &'static str {
        "Network: shared / unfiltered"
    }

    /// Compact writable-path summary for the posture card.
    pub fn writable_summary(&self) -> String {
        match self.writable_paths.len() {
            0 => "—".to_string(),
            1 => "workspace".to_string(),
            2 => "workspace + tmp".to_string(),
            n => format!("workspace + tmp + {}x", n - 2),
        }
    }

    /// `used / window` for the context row, with `—` before usage arrives.
    pub fn context_line(&self) -> String {
        let used = if self.has_usage() {
            format_tokens(self.context_used)
        } else {
            "—".to_string()
        };
        format!(
            "Context Window   {} / {}",
            used,
            format_tokens(self.context_window)
        )
    }

    /// Percentage of the context window currently used.
    pub fn context_percent(&self) -> f64 {
        if self.context_window == 0 {
            return 0.0;
        }
        (self.context_used as f64 / self.context_window as f64) * 100.0
    }

    /// Context percentage, or `None` until usage is reported.
    pub fn context_usage_percent(&self) -> Option<f64> {
        self.has_usage().then(|| self.context_percent())
    }

    /// Context bar fraction, clamped to `0.0..=1.0`.
    pub fn context_fraction(&self) -> f64 {
        if self.context_window == 0 {
            return 0.0;
        }
        (self.context_used as f64 / self.context_window as f64).clamp(0.0, 1.0)
    }

    /// Cache hit percentage (`cached / input`), when reported.
    pub fn cache_hit_percent(&self) -> Option<f64> {
        if !self.has_usage() {
            return None;
        }
        match self.cached_tokens {
            Some(cached) if self.tokens_in > 0 => {
                Some((cached as f64 / self.tokens_in as f64) * 100.0)
            }
            _ => None,
        }
    }

    /// The cache row value: a percentage or `—`.
    pub fn cache_line(&self) -> String {
        match self.cache_hit_percent() {
            Some(percent) => format!("{percent:.1}%"),
            None => "—".to_string(),
        }
    }

    /// The number of tokens served from cache, when reported.
    pub fn cache_saved_tokens(&self) -> Option<u64> {
        if self.has_usage() {
            self.cached_tokens
        } else {
            None
        }
    }

    /// `40.6k saved`, or `None` when the provider has not reported cache use.
    pub fn cache_saved_line(&self) -> Option<String> {
        self.cache_saved_tokens()
            .map(|tokens| format!("{} saved", format_token_count(tokens)))
    }

    /// Cache bar fraction (`0.0..=1.0`).
    pub fn cache_fraction(&self) -> f64 {
        self.cache_hit_percent()
            .map(|percent| (percent / 100.0).clamp(0.0, 1.0))
            .unwrap_or(0.0)
    }

    /// Cumulative input tokens, or `—` before usage arrives.
    pub fn tokens_in_line(&self) -> String {
        if self.has_usage() {
            format_token_count(self.tokens_in)
        } else {
            "—".to_string()
        }
    }

    /// Cumulative output tokens, or `—` before usage arrives.
    pub fn tokens_out_line(&self) -> String {
        if self.has_usage() {
            format_token_count(self.tokens_out)
        } else {
            "—".to_string()
        }
    }

    /// `turns / cap`.
    pub fn turns_line(&self) -> String {
        format!(
            "Turns / Session Cap   {} / {}",
            self.turns_used, self.turn_cap
        )
    }

    /// Turn bar fraction, clamped to `0.0..=1.0`.
    pub fn turns_fraction(&self) -> f64 {
        if self.turn_cap == 0 {
            0.0
        } else {
            (self.turns_used as f64 / self.turn_cap as f64).clamp(0.0, 1.0)
        }
    }

    /// Output tokens per second over the measured usage window.
    ///
    /// Only available once the provider reports usage and time has elapsed;
    /// there is deliberately no synthetic estimate.
    pub fn tok_per_sec(&self) -> Option<f64> {
        if !self.has_usage() || self.tokens_out == 0 {
            return None;
        }
        let seconds = self.elapsed?.as_secs_f64();
        (seconds > 0.0).then(|| self.tokens_out as f64 / seconds)
    }

    /// `92 tok/s`, or `None` when it cannot be derived.
    pub fn tok_per_sec_line(&self) -> Option<String> {
        self.tok_per_sec().map(|rate| format!("{rate:.0} tok/s"))
    }

    /// Cost estimate. Brokk has no pricing config, so this is a tasteful dash
    /// whenever usage is visible rather than an invented number.
    pub fn cost_line(&self) -> Option<&'static str> {
        self.has_usage().then_some("—")
    }

    /// A short session id for narrow rails.
    pub fn short_session_id(&self) -> &str {
        self.session_id.get(..8).unwrap_or(&self.session_id)
    }
}

/// Normalizes a skill source to the panel's `U`/`W` marker.
pub fn source_marker(source: &str) -> char {
    match source.trim().to_ascii_lowercase().as_str() {
        "workspace" | "w" => 'W',
        "user" | "u" => 'U',
        other => other
            .chars()
            .next()
            .map(|ch| ch.to_ascii_uppercase())
            .unwrap_or('?'),
    }
}

/// Formats a token count compactly (`200.0k`, `1.2m`).
pub fn format_tokens(tokens: usize) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}m", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// Formats a cumulative token count (`u64`) compactly.
pub fn format_token_count(tokens: u64) -> String {
    format_tokens(tokens.min(usize::MAX as u64) as usize)
}

/// Reads `.git/HEAD` (walking up from `workspace`) without shelling out.
pub fn read_git_branch(workspace: &Path) -> String {
    for dir in workspace.ancestors() {
        let head = dir.join(".git").join("HEAD");
        if let Ok(text) = std::fs::read_to_string(&head) {
            let text = text.trim();
            if let Some(reference) = text.strip_prefix("ref: refs/heads/") {
                return reference.to_string();
            }
            if !text.is_empty() {
                return text.chars().take(8).collect();
            }
        }
    }
    "—".to_string()
}

/// The loaded face image protocol. `None` means the terminal has no supported
/// graphics protocol; the panel then draws a styled text placeholder.
pub struct Face {
    protocol: StatefulProtocol,
}

impl Face {
    /// Loads `face.png` with the detected picker.
    ///
    /// Only Kitty, Sixel, and iTerm2 are accepted. Halfblocks are deliberately
    /// rejected: the accepted visual is real graphics or a text placeholder,
    /// never a blocky approximation.
    pub fn load(picker: &Picker) -> Option<Self> {
        if picker.protocol_type() == ProtocolType::Halfblocks {
            return None;
        }
        let image = image::load_from_memory(assets::face_png_bytes()).ok()?;
        Some(Self {
            protocol: picker.new_resize_protocol(image),
        })
    }
}

/// Which graphic protocols Brokk will use for the face.
pub fn supports_graphics(protocol: ProtocolType) -> bool {
    matches!(
        protocol,
        ProtocolType::Kitty | ProtocolType::Sixel | ProtocolType::Iterm2
    )
}

fn card(title: &'static str, color: Color) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color))
        .style(Style::default().bg(theme::PANEL))
        .title(Span::styled(
            format!(" {title} "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ))
}

fn take(area: &mut Rect, height: u16) -> Rect {
    let height = height.min(area.height);
    let out = Rect { height, ..*area };
    area.y = area.y.saturating_add(height);
    area.height = area.height.saturating_sub(height);
    out
}

/// Rail height classes used to size every section consistently.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RailSize {
    Compact,
    Mid,
    Tall,
}

fn rail_size(height: u16) -> RailSize {
    if height < 20 {
        RailSize::Compact
    } else if height >= 39 {
        RailSize::Tall
    } else {
        RailSize::Mid
    }
}

/// Desired face height for a rail inner height: double the previous 3/4/7
/// values. Kept separate so the doubling is testable.
fn desired_face_height(height: u16) -> u16 {
    match rail_size(height) {
        RailSize::Compact => 6,
        RailSize::Mid => 8,
        RailSize::Tall => 14,
    }
}

/// Reserves at least three rows for posture and five for telemetry. On a rail
/// too short for the doubled face, the face shrinks rather than starving the
/// sections the rail must keep.
fn face_height_for(height: u16) -> u16 {
    const MIN_POSTURE: u16 = 3;
    const MIN_TELEMETRY: u16 = 5;
    let desired = desired_face_height(height);
    let allowed = height.saturating_sub(MIN_POSTURE + MIN_TELEMETRY);
    let height = desired.min(allowed);
    if height >= 3 {
        height
    } else {
        0
    }
}

/// Places a fitted image in the middle of its area instead of the top-left.
fn centered(area: Rect, size: Size) -> Rect {
    let width = size.width.min(area.width);
    let height = size.height.min(area.height);
    Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    )
}

fn gap(area: &mut Rect) {
    if area.height > 0 {
        area.y = area.y.saturating_add(1);
        area.height = area.height.saturating_sub(1);
    }
}

/// Renders the trust rail into `area`, returning the `[copy]` hitboxes it
/// placed so the shell can wire clicks/keys.
pub fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    info: &TrustInfo,
    face: &mut Option<Face>,
    focused_copy: Option<CopyField>,
) -> Vec<CopyHitbox> {
    if area.width < 12 || area.height < 3 {
        return Vec::new();
    }

    let outer = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border())
        .style(Style::default().bg(theme::BG));
    let inner = outer.inner(area);
    frame.render_widget(outer, area);

    let height = inner.height;
    let mut remaining = inner;
    let mut copies = Vec::new();
    let size = rail_size(height);
    let compact = size == RailSize::Compact;

    // Face: the portrait is the rail's identity, so every size class gets
    // double its old height. Posture and telemetry are the rail's core, so on
    // rails too short to fit a doubled face alongside them the face gives way
    // first instead of pushing telemetry off the rail.
    let face_height = face_height_for(height);
    if remaining.height > 0 && face_height > 0 {
        let area = take(&mut remaining, face_height);
        render_face(frame, area, face);
        if size == RailSize::Tall {
            gap(&mut remaining);
        }
    }

    // Posture: badge + writable summary + network wording.
    let posture_height = match size {
        RailSize::Compact => 3,
        RailSize::Mid => 4,
        RailSize::Tall => 5,
    };
    if remaining.height >= 3 {
        let area = take(&mut remaining, posture_height);
        render_posture(frame, area, info);
        if !compact {
            gap(&mut remaining);
        }
    }

    // Telemetry is the live core; keep it even on short terminals.
    let metrics_height = match size {
        RailSize::Compact => 6,
        RailSize::Tall => 11,
        RailSize::Mid if height >= 24 => 10,
        RailSize::Mid => 6,
    };
    if remaining.height >= 3 {
        let area = take(&mut remaining, metrics_height);
        render_metrics(frame, area, info);
    }

    // Provenance (full GUID/path + copy affordances): use the wrapped card
    // when it fits with a separating gap, otherwise a single-line-per-value
    // card so both values and copy targets stay visible. Dropping the whole
    // card is the last resort.
    const COMPACT_PROVENANCE_HEIGHT: u16 = 8;
    let full_provenance = provenance_height(info, remaining.width);
    let (provenance_height, compact_provenance) = if remaining.height > full_provenance {
        (full_provenance, false)
    } else if remaining.height > COMPACT_PROVENANCE_HEIGHT {
        (COMPACT_PROVENANCE_HEIGHT, true)
    } else if remaining.height >= full_provenance {
        (full_provenance, false)
    } else {
        (0, false)
    };
    if provenance_height > 0 {
        if remaining.height > provenance_height {
            gap(&mut remaining);
        }
        let area = take(&mut remaining, provenance_height);
        copies = render_provenance(frame, area, info, focused_copy, compact_provenance);
    }

    // Skills last: useful, but the first card to drop when the doubled face
    // uses the room.
    let skills_height = if size == RailSize::Tall { 5 } else { 3 };
    let needed = skills_height + u16::from(remaining.height > 0);
    if remaining.height >= needed {
        gap(&mut remaining);
        let area = take(&mut remaining, skills_height);
        render_skills(frame, area, info);
    }

    copies
}

fn render_face(frame: &mut Frame<'_>, area: Rect, face: &mut Option<Face>) {
    if area.height < 3 || area.width < 8 {
        return;
    }
    match face {
        Some(face) if area.width > 2 && area.height > 2 => {
            let fitted = face
                .protocol
                .size_for(Resize::Fit(None), Size::new(area.width, area.height));
            let image_area = centered(area, fitted);
            if image_area.width > 0 && image_area.height > 0 {
                frame.render_stateful_widget(
                    StatefulImage::new().resize(Resize::Fit(None)),
                    image_area,
                    &mut face.protocol,
                );
            }
        }
        _ => {
            let mut lines = Vec::new();
            let padding = area.height.saturating_sub(1) / 2;
            for _ in 0..padding {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(Span::styled(
                "◈ BROKK ◈",
                Style::default()
                    .fg(theme::ACCENT)
                    .add_modifier(Modifier::BOLD),
            )));
            let placeholder = Paragraph::new(lines)
                .alignment(Alignment::Center)
                .style(Style::default().bg(theme::BG));
            frame.render_widget(placeholder, area);
        }
    }
}

fn render_posture(frame: &mut Frame<'_>, area: Rect, info: &TrustInfo) {
    if area.height < 3 {
        return;
    }
    let color = if info.is_sandboxed() {
        theme::HEALTHY
    } else {
        theme::WARN
    };
    let block = card("SANDBOX POSTURE", color);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let line_style = Style::default().fg(color).add_modifier(Modifier::BOLD);
    let mut lines = vec![Line::from(Span::styled(info.posture_line(), line_style))];
    if inner.height >= 2 {
        lines.push(Line::from(vec![
            Span::styled("Writable  ", theme::muted()),
            Span::styled(info.writable_summary(), theme::text()),
        ]));
    }
    if inner.height >= 3 {
        lines.push(Line::from(Span::styled(
            info.network_line(),
            theme::muted(),
        )));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().bg(theme::PANEL))
            .wrap(Wrap { trim: true }),
        inner,
    );
}

fn model_line(info: &TrustInfo) -> Line<'static> {
    Line::from(vec![
        Span::styled("Model  ", theme::muted()),
        Span::styled(info.model.clone(), theme::accent_bold()),
    ])
}

fn cache_header(info: &TrustInfo, include_saved: bool) -> Line<'static> {
    let mut spans = vec![
        Span::styled("Cache Hit  ", theme::muted()),
        Span::styled(info.cache_line(), theme::accent_bold()),
    ];
    if include_saved {
        if let Some(saved) = info.cache_saved_line() {
            spans.push(Span::styled(format!(" · {saved}"), theme::muted()));
        }
    }
    Line::from(spans)
}

fn token_line(info: &TrustInfo) -> Line<'static> {
    Line::from(vec![
        Span::styled("IN  ", theme::muted()),
        Span::styled(info.tokens_in_line(), theme::accent_bold()),
        Span::styled("    OUT  ", theme::muted()),
        Span::styled(info.tokens_out_line(), theme::accent_bold()),
    ])
}

fn derived_line(info: &TrustInfo) -> Line<'static> {
    let mut spans = Vec::new();
    if let Some(cost) = info.cost_line() {
        spans.push(Span::styled("cost ", theme::muted()));
        spans.push(Span::styled(cost, theme::text()));
    }
    if let Some(rate) = info.tok_per_sec_line() {
        if !spans.is_empty() {
            spans.push(Span::styled(" · ", theme::muted()));
        }
        spans.push(Span::styled(rate, theme::accent()));
    }
    Line::from(spans)
}

fn context_line(info: &TrustInfo) -> Line<'static> {
    let used = if info.has_usage() {
        format_tokens(info.context_used)
    } else {
        "—".to_string()
    };
    let percent = info
        .context_usage_percent()
        .map(|percent| format!("{percent:.1}%"))
        .unwrap_or_else(|| "—".to_string());
    Line::from(vec![
        Span::styled("Context ", theme::muted()),
        Span::styled(used, theme::text()),
        Span::styled(" / ", theme::muted()),
        Span::styled(format_tokens(info.context_window), theme::text()),
        Span::styled(" · ", theme::muted()),
        Span::styled(percent, theme::context()),
    ])
}

fn context_line_compact(info: &TrustInfo) -> Line<'static> {
    let used = if info.has_usage() {
        format_tokens(info.context_used)
    } else {
        "—".to_string()
    };
    let percent = info
        .context_usage_percent()
        .map(|percent| format!("{percent:.1}%"))
        .unwrap_or_else(|| "—".to_string());
    Line::from(vec![
        Span::styled("Ctx ", theme::muted()),
        Span::styled(used, theme::text()),
        Span::styled("/", theme::muted()),
        Span::styled(format_tokens(info.context_window), theme::text()),
        Span::styled(" ", theme::muted()),
        Span::styled(percent, theme::context()),
    ])
}

/// Fits token in/out and context onto one row for the shortest telemetry
/// cards, where a separate token row would not fit. Falls back to the token
/// pair alone when even the labelled form would clip.
fn compact_usage_line(info: &TrustInfo, width: u16) -> Line<'static> {
    let percent = info
        .context_usage_percent()
        .map(|percent| format!("{percent:.1}%"))
        .unwrap_or_else(|| "—".to_string());
    let tokens_in = info.tokens_in_line();
    let tokens_out = info.tokens_out_line();
    let pair = format!("{tokens_in}/{tokens_out}");
    let labelled = format!("Ctx {percent} · {pair}");
    let with_unit = format!("Ctx {percent} · tok {pair}");
    if with_unit.width() <= width as usize {
        Line::from(vec![
            Span::styled("Ctx ", theme::muted()),
            Span::styled(percent, theme::context()),
            Span::styled(" · tok ", theme::muted()),
            Span::styled(tokens_in, theme::accent_bold()),
            Span::styled("/", theme::muted()),
            Span::styled(tokens_out, theme::accent_bold()),
        ])
    } else if labelled.width() <= width as usize {
        Line::from(vec![
            Span::styled("Ctx ", theme::muted()),
            Span::styled(percent, theme::context()),
            Span::styled(" · ", theme::muted()),
            Span::styled(tokens_in, theme::accent_bold()),
            Span::styled("/", theme::muted()),
            Span::styled(tokens_out, theme::accent_bold()),
        ])
    } else {
        Line::from(vec![
            Span::styled(tokens_in, theme::accent_bold()),
            Span::styled("/", theme::muted()),
            Span::styled(tokens_out, theme::accent_bold()),
        ])
    }
}

fn bar_line(fraction: f64, width: u16, color: Color) -> Line<'static> {
    bar_spans(fraction, width as usize, color)
        .into_iter()
        .collect::<Line<'static>>()
}

fn bar_spans(fraction: f64, width: usize, color: Color) -> Vec<Span<'static>> {
    let filled = ((width as f64) * fraction.clamp(0.0, 1.0)).round() as usize;
    let empty = width.saturating_sub(filled);
    vec![
        Span::styled("▰".repeat(filled), Style::default().fg(color)),
        Span::styled("▱".repeat(empty), theme::border()),
    ]
}

fn compact_metric_line(
    label: &str,
    value: &str,
    fraction: f64,
    width: u16,
    color: Color,
) -> Line<'static> {
    let prefix = format!("{label} {value}");
    let used = prefix.width();
    let available = width.saturating_sub(used as u16 + 1) as usize;
    let bar_width = available.min(10);
    let mut spans = vec![
        Span::styled(format!("{label} "), theme::muted()),
        Span::styled(value.to_string(), theme::text()),
    ];
    if bar_width > 0 {
        spans.push(Span::raw(" "));
        spans.extend(bar_spans(fraction, bar_width, color));
    }
    Line::from(spans)
}

fn context_color(fraction: f64) -> Color {
    if fraction >= 0.95 {
        theme::ERROR
    } else if fraction >= 0.80 {
        theme::WARN
    } else {
        theme::CONTEXT
    }
}

fn turns_color(fraction: f64) -> Color {
    if fraction >= 1.0 {
        theme::ERROR
    } else if fraction >= 0.80 {
        theme::WARN
    } else {
        theme::ACCENT
    }
}

fn render_metrics(frame: &mut Frame<'_>, area: Rect, info: &TrustInfo) {
    if area.height < 3 {
        return;
    }
    let block = card("TELEMETRY", theme::ACCENT_DIM);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let context_fraction = info.context_fraction();
    let turn_fraction = info.turns_fraction();
    let width = inner.width;
    let turns_label = if width < 32 {
        format!("Turns  {} / {}", info.turns_used, info.turn_cap)
    } else {
        info.turns_line()
    };
    let context = if width < 34 {
        context_line_compact(info)
    } else {
        context_line(info)
    };
    let lines = if inner.height >= 9 {
        vec![
            model_line(info),
            cache_header(info, width >= 36),
            bar_line(info.cache_fraction(), width, theme::ACCENT),
            Line::from(Span::styled(turns_label.clone(), theme::muted())),
            bar_line(turn_fraction, width, turns_color(turn_fraction)),
            token_line(info),
            derived_line(info),
            context.clone(),
            bar_line(context_fraction, width, context_color(context_fraction)),
        ]
    } else if inner.height >= 8 {
        vec![
            model_line(info),
            cache_header(info, width >= 36),
            bar_line(info.cache_fraction(), width, theme::ACCENT),
            Line::from(Span::styled(turns_label.clone(), theme::muted())),
            bar_line(turn_fraction, width, turns_color(turn_fraction)),
            token_line(info),
            context.clone(),
            bar_line(context_fraction, width, context_color(context_fraction)),
        ]
    } else {
        let turns = format!("{} / {}", info.turns_used, info.turn_cap);
        let context_value = info
            .context_usage_percent()
            .map(|percent| format!("{percent:.1}%"))
            .unwrap_or_else(|| "—".to_string());
        let mut lines = vec![model_line(info)];
        if inner.height >= 3 {
            lines.push(compact_metric_line(
                "Cache",
                &info.cache_line(),
                info.cache_fraction(),
                width,
                theme::ACCENT,
            ));
        }
        if inner.height >= 4 {
            lines.push(compact_metric_line(
                "Turns",
                &turns,
                turn_fraction,
                width,
                turns_color(turn_fraction),
            ));
        }
        if inner.height >= 5 {
            lines.push(token_line(info));
            lines.push(compact_metric_line(
                "Context",
                &context_value,
                context_fraction,
                width,
                context_color(context_fraction),
            ));
        } else {
            lines.push(compact_usage_line(info, width));
        }
        lines
    };

    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::PANEL)),
        inner,
    );
}

fn wrap_text(value: &str, width: u16) -> Vec<String> {
    let width = width.max(1) as usize;
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;
    for ch in value.chars() {
        if ch == '\n' {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
            continue;
        }
        let char_width = ch.width().unwrap_or(0);
        if current_width + char_width > width && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        }
        current.push(ch);
        current_width += char_width;
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

/// Fits a single value into one line, marking truncation with an ellipsis.
fn ellipsize(value: &str, width: u16) -> String {
    let max = width as usize;
    if value.width() <= max {
        return value.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in value.chars() {
        let char_width = ch.width().unwrap_or(0);
        if used + char_width > max - 1 {
            break;
        }
        out.push(ch);
        used += char_width;
    }
    out.push('…');
    out
}

fn copy_row(
    label: &'static str,
    field: CopyField,
    width: u16,
    focused: Option<CopyField>,
) -> (Line<'static>, Option<(CopyField, u16)>) {
    let label_width = label.width() as u16;
    let copy_style = if focused == Some(field) {
        theme::accent_bold()
    } else {
        theme::muted()
    };
    const COPY_WIDTH: u16 = 6;
    let (spaces, offset) = if width > label_width + COPY_WIDTH {
        let spaces = width - label_width - COPY_WIDTH;
        (spaces, label_width + spaces)
    } else {
        (1, label_width + 1)
    };
    let line = Line::from(vec![
        Span::styled(label, theme::muted()),
        Span::raw(" ".repeat(spaces as usize)),
        Span::styled("[copy]", copy_style),
    ]);
    let template = (offset + COPY_WIDTH <= width).then_some((field, offset));
    (line, template)
}

/// Workspace row prefix in the provenance card. Kept as named pieces so the
/// label/icon and the width reserved for the name cannot drift apart.
const WORKSPACE_LABEL: &str = "Workspace   ";
const WORKSPACE_ICON: &str = "⌂ ";

fn provenance_height(info: &TrustInfo, width: u16) -> u16 {
    let inner_width = width.saturating_sub(2).max(1);
    let temp = info.session_dir.display().to_string();
    let content = 1
        + 1
        + 1
        + wrap_text(&info.session_id, inner_width).len()
        + 1
        + wrap_text(&temp, inner_width).len();
    (content as u16).saturating_add(2)
}

fn render_provenance(
    frame: &mut Frame<'_>,
    area: Rect,
    info: &TrustInfo,
    focused: Option<CopyField>,
    compact: bool,
) -> Vec<CopyHitbox> {
    if area.height < 3 {
        return Vec::new();
    }
    let block = card(
        "SESSION & VCS PROVENANCE",
        if info.is_sandboxed() {
            theme::ACCENT_DIM
        } else {
            theme::WARN
        },
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let width = inner.width;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut templates: Vec<Option<(CopyField, u16)>> = Vec::new();

    lines.push(Line::from(vec![
        Span::styled("Git Branch  ", theme::muted()),
        Span::styled("⑂ ", theme::accent()),
        Span::styled(info.git_branch.clone(), theme::accent()),
    ]));
    templates.push(None);

    lines.push(Line::from(vec![
        Span::styled(WORKSPACE_LABEL, theme::muted()),
        Span::styled(WORKSPACE_ICON, theme::accent()),
        Span::styled(
            ellipsize(
                &info.workspace_name(),
                width
                    .saturating_sub(WORKSPACE_LABEL.width() as u16 + WORKSPACE_ICON.width() as u16),
            ),
            theme::text(),
        ),
    ]));
    templates.push(None);

    let (guid_label, guid_template) =
        copy_row("Session GUID", CopyField::SessionGuid, width, focused);
    lines.push(guid_label);
    templates.push(guid_template);
    let guid_chunks = if compact {
        vec![ellipsize(&info.session_id, width)]
    } else {
        wrap_text(&info.session_id, width)
    };
    for chunk in guid_chunks {
        lines.push(Line::from(Span::styled(chunk, theme::text())));
        templates.push(None);
    }

    let (temp_label, temp_template) = copy_row("Temp Path", CopyField::SessionTemp, width, focused);
    lines.push(temp_label);
    templates.push(temp_template);
    let temp = info.session_dir.display().to_string();
    let temp_chunks = if compact {
        vec![ellipsize(&temp, width)]
    } else {
        wrap_text(&temp, width)
    };
    for chunk in temp_chunks {
        lines.push(Line::from(Span::styled(chunk, theme::text())));
        templates.push(None);
    }

    let visible = inner.height as usize;
    lines.truncate(visible);
    templates.truncate(visible);

    let mut copies = Vec::new();
    for (index, template) in templates.into_iter().enumerate() {
        let Some((field, offset)) = template else {
            continue;
        };
        const COPY_WIDTH: u16 = 6;
        if offset + COPY_WIDTH <= width {
            copies.push(CopyHitbox {
                field,
                rect: Rect::new(
                    inner.x.saturating_add(offset),
                    inner.y.saturating_add(index as u16),
                    COPY_WIDTH,
                    1,
                ),
                value: info.copy_value(field),
            });
        }
    }

    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::PANEL)),
        inner,
    );
    copies
}

fn render_skills(frame: &mut Frame<'_>, area: Rect, info: &TrustInfo) {
    if area.height < 3 {
        return;
    }
    let block = card("SKILLS INVOKED", theme::CONTEXT);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines = Vec::new();
    if info.skills.is_empty() {
        lines.push(Line::from(Span::styled(
            "— none this session",
            theme::muted(),
        )));
    } else {
        for (name, source) in &info.skills {
            let style = if *source == 'W' {
                theme::warn()
            } else {
                theme::healthy()
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{name} "), theme::text()),
                Span::styled(format!("[{source}]"), style),
            ]));
        }
    }
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::PANEL)),
        inner,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::Terminal;

    fn info(posture: &str) -> TrustInfo {
        TrustInfo {
            model: "gpt-5".to_string(),
            posture: posture.to_string(),
            workspace: PathBuf::from("/work"),
            git_branch: "main".to_string(),
            session_id: "018f0a2c-1234-7abc-9def-0123456789ab".to_string(),
            session_dir: PathBuf::from("/tmp/brokk/018f0a2c"),
            context_window: 200_000,
            context_used: 0,
            tokens_in: 0,
            tokens_out: 0,
            cached_tokens: None,
            turns_used: 0,
            turn_cap: 250,
            skills: Vec::new(),
            writable_paths: vec![PathBuf::from("/work"), PathBuf::from("/tmp/brokk/018f0a2c")],
            usage_reported: false,
            elapsed: None,
        }
    }

    fn populated() -> TrustInfo {
        let mut info = info("bubblewrap");
        info.workspace = PathBuf::from("/home/user/project");
        info.git_branch = "feat/trust-panel".to_string();
        info.session_id = "0192c1c4-407a-7d91-a3e8-7c10f29bd401".to_string();
        info.session_dir = PathBuf::from(
            "/home/user/.local/state/brokk/sessions/0192c1c4-407a-7d91-a3e8-7c10f29bd401",
        );
        info.writable_paths = vec![
            PathBuf::from("/home/user/project"),
            info.session_dir.clone(),
            PathBuf::from("/var/cache/project"),
        ];
        info.context_used = 55_100;
        info.tokens_in = 48_200;
        info.tokens_out = 8_200;
        info.cached_tokens = Some(40_600);
        info.turns_used = 14;
        info.turn_cap = 50;
        info.skills = vec![("deploy".to_string(), 'W'), ("review".to_string(), 'U')];
        info.usage_reported = true;
        info.elapsed = Some(Duration::from_secs(10));
        info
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

    fn draw(info: &TrustInfo, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let mut face = None;
                let area = super::super::layout(frame.area(), 2).trust;
                render(frame, area, info, &mut face, None);
            })
            .unwrap();
        buffer_text(terminal.backend().buffer())
    }

    #[test]
    fn posture_wording_never_claims_network_filtering() {
        for posture in ["bubblewrap", "unsafe"] {
            let info = info(posture);
            let text = info.posture_description().to_lowercase();
            assert!(text.contains("shared / unfiltered"));
            assert!(!text.contains("network: filtered"));
            assert!(info
                .network_line()
                .to_lowercase()
                .contains("shared / unfiltered"));
        }
    }

    #[test]
    fn posture_labels_mark_the_sandbox_state() {
        assert_eq!(info("bubblewrap").posture_line(), "🛡 BUBBLEWRAP (isolated)");
        assert!(info("unsafe").posture_line().contains("UNSAFE"));
        assert!(info("bubblewrap").is_sandboxed());
        assert!(!info("unsafe").is_sandboxed());
    }

    #[test]
    fn writable_summary_stays_compact() {
        let mut info = info("bubblewrap");
        assert_eq!(info.writable_summary(), "workspace + tmp");
        info.writable_paths.push(PathBuf::from("/extra/a"));
        info.writable_paths.push(PathBuf::from("/extra/b"));
        assert_eq!(info.writable_summary(), "workspace + tmp + 2x");
    }

    #[test]
    fn placeholder_rows_are_dashes_never_zeroes() {
        let info = info("bubblewrap");
        assert!(!info.has_usage());
        assert_eq!(info.cache_line(), "—");
        assert_eq!(info.cache_saved_line(), None);
        assert_eq!(info.tokens_in_line(), "—");
        assert_eq!(info.tokens_out_line(), "—");
        assert_eq!(info.context_usage_percent(), None);
        assert_eq!(info.context_line(), "Context Window   — / 200.0k");
        assert_eq!(info.cost_line(), None);
        assert_eq!(info.tok_per_sec_line(), None);
    }

    #[test]
    fn cache_math_reports_percent_and_saved_tokens() {
        let mut info = info("bubblewrap");
        info.tokens_in = 48_200;
        info.tokens_out = 8_200;
        info.cached_tokens = Some(40_600);
        info.usage_reported = true;

        assert_eq!(info.cache_line(), "84.2%");
        assert_eq!(info.cache_saved_line().as_deref(), Some("40.6k saved"));
        assert!((info.cache_hit_percent().unwrap() - 84.232).abs() < 0.01);
        assert!(info.cache_fraction() > 0.84 && info.cache_fraction() < 0.85);
    }

    #[test]
    fn context_math_clamps_the_bar_but_keeps_the_real_percentage() {
        let mut info = info("bubblewrap");
        info.usage_reported = true;
        info.context_used = 25_000;
        assert_eq!(info.context_percent(), 12.5);
        assert_eq!(info.context_usage_percent(), Some(12.5));
        assert_eq!(info.context_fraction(), 0.125);

        info.context_used = 300_000;
        assert_eq!(info.context_percent(), 150.0);
        assert_eq!(info.context_fraction(), 1.0);
    }

    #[test]
    fn derived_metrics_need_reported_usage_and_elapsed_time() {
        let mut info = info("bubblewrap");
        assert_eq!(info.tok_per_sec(), None);
        assert_eq!(info.cost_line(), None);

        info.tokens_out = 820;
        info.usage_reported = true;
        assert_eq!(info.tok_per_sec(), None, "no elapsed time");
        assert_eq!(info.cost_line(), Some("—"), "no pricing config");

        info.elapsed = Some(Duration::from_secs(10));
        assert_eq!(info.tok_per_sec_line().as_deref(), Some("82 tok/s"));
    }

    #[test]
    fn turns_progress_is_clamped() {
        let mut info = info("bubblewrap");
        info.turns_used = 3;
        assert_eq!(info.turns_line(), "Turns / Session Cap   3 / 250");
        assert!((info.turns_fraction() - 0.012).abs() < 0.001);

        info.turns_used = 500;
        assert_eq!(info.turns_fraction(), 1.0);
    }

    #[test]
    fn skill_sources_normalize_to_user_or_workspace_markers() {
        assert_eq!(source_marker("workspace"), 'W');
        assert_eq!(source_marker("user"), 'U');
        assert_eq!(source_marker("W"), 'W');
        assert_eq!(source_marker("U"), 'U');

        let mut info = info("bubblewrap");
        info.note_skill("deploy", "user");
        info.note_skill("review", "workspace");
        info.note_skill("deploy", "workspace");
        assert_eq!(
            info.skills,
            vec![("deploy".to_string(), 'W'), ("review".to_string(), 'W')]
        );
    }

    #[test]
    fn short_session_id_is_bounded_but_copy_uses_the_full_value() {
        let info = info("bubblewrap");
        assert_eq!(info.short_session_id(), "018f0a2c");
        assert_eq!(info.copy_value(CopyField::SessionGuid), info.session_id);
        assert_eq!(
            info.copy_value(CopyField::SessionTemp),
            info.session_dir.display().to_string()
        );
    }

    #[test]
    fn only_real_graphics_protocols_are_supported() {
        assert!(supports_graphics(ProtocolType::Kitty));
        assert!(supports_graphics(ProtocolType::Sixel));
        assert!(supports_graphics(ProtocolType::Iterm2));
        assert!(!supports_graphics(ProtocolType::Halfblocks));
    }

    #[test]
    fn halfblocks_never_loads_a_face() {
        let mut picker = Picker::halfblocks();
        assert!(Face::load(&picker).is_none());

        picker.set_protocol_type(ProtocolType::Kitty);
        assert!(Face::load(&picker).is_some());
    }

    #[test]
    fn provenance_shows_the_workspace_name_next_to_the_branch() {
        let info = populated();
        assert_eq!(info.workspace_name(), "project");
        let text = draw(&info, 120, 40);
        let lines: Vec<&str> = text.lines().collect();
        let branch = lines
            .iter()
            .position(|line| line.contains("Git Branch"))
            .unwrap_or_else(|| panic!("git branch row: {text}"));
        assert!(
            lines[branch].contains("feat/trust-p"),
            "branch row: {}",
            lines[branch]
        );
        let workspace = lines
            .get(branch + 1)
            .unwrap_or_else(|| panic!("workspace row: {text}"));
        assert!(
            workspace.contains("Workspace"),
            "workspace row: {workspace}"
        );
        assert!(workspace.contains("project"), "workspace name: {workspace}");
    }

    #[test]
    fn workspace_name_falls_back_to_the_full_path_without_a_final_component() {
        let mut info = info("bubblewrap");
        info.workspace = PathBuf::from("/");
        assert_eq!(info.workspace_name(), "/");
    }

    #[test]
    fn reads_the_branch_from_a_git_head_file() {
        let dir = tempfile::tempdir().unwrap();
        let git = dir.path().join(".git");
        std::fs::create_dir(&git).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        assert_eq!(read_git_branch(dir.path()), "feature/x");
    }

    #[test]
    fn missing_git_dir_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_git_branch(dir.path()), "—");
    }

    #[test]
    fn copy_affordances_expose_the_full_values_and_clickable_rects() {
        let info = populated();
        let backend = TestBackend::new(180, 50);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut hitboxes = Vec::new();
        terminal
            .draw(|frame| {
                let mut face = None;
                let area = super::super::layout(frame.area(), 2).trust;
                hitboxes = render(frame, area, &info, &mut face, None);
            })
            .unwrap();

        assert_eq!(hitboxes.len(), 2);
        let guid = hitboxes
            .iter()
            .find(|hit| hit.field == CopyField::SessionGuid)
            .unwrap();
        let temp = hitboxes
            .iter()
            .find(|hit| hit.field == CopyField::SessionTemp)
            .unwrap();
        assert_eq!(guid.value, info.session_id);
        assert_eq!(temp.value, info.session_dir.display().to_string());
        assert_eq!(guid.rect.width, 6);
        assert_eq!(temp.rect.width, 6);
        assert!(guid.rect.y >= 2 && guid.rect.y < 50);
        assert!(temp.rect.y > guid.rect.y);
    }

    #[test]
    fn face_renders_without_a_card_and_the_fallback_is_a_quiet_mark() {
        let text = draw(&info("bubblewrap"), 80, 24);
        assert!(!text.contains("FACE"), "no face card title: {text}");
        assert!(
            !text.contains("graphics unavailable"),
            "no extra fallback hint text: {text}"
        );
        assert!(text.contains("◈ BROKK ◈"), "fallback mark: {text}");
    }

    #[test]
    fn face_height_doubles_at_every_rail_size_class() {
        assert_eq!(desired_face_height(15), 3 * 2);
        assert_eq!(desired_face_height(31), 4 * 2);
        assert_eq!(desired_face_height(41), 7 * 2);
    }

    #[test]
    fn short_rails_shrink_the_face_before_starving_core_sections() {
        assert_eq!(face_height_for(11), 3);
        assert_eq!(face_height_for(13), 5);
        assert_eq!(face_height_for(15), 6);
        assert_eq!(face_height_for(41), 14);
    }

    #[test]
    fn fitted_face_is_centered_in_its_area() {
        let area = Rect::new(10, 5, 30, 8);
        assert_eq!(centered(area, Size::new(12, 8)), Rect::new(19, 5, 12, 8));
        assert_eq!(centered(area, Size::new(40, 8)), Rect::new(10, 5, 30, 8));
        assert_eq!(centered(area, Size::new(12, 2)), Rect::new(19, 8, 12, 2));
    }

    #[test]
    fn graphics_face_renders_at_every_rail_size() {
        let mut picker = Picker::halfblocks();
        picker.set_protocol_type(ProtocolType::Kitty);
        for (width, height) in [(80u16, 24u16), (120, 40), (180, 50)] {
            let mut face = Face::load(&picker);
            assert!(face.is_some(), "kitty picker loads the face");
            let backend = TestBackend::new(width, height);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| {
                    let area = super::super::layout(frame.area(), 2).trust;
                    render(frame, area, &populated(), &mut face, None);
                })
                .unwrap();
        }
    }

    #[test]
    fn outer_border_has_no_title_and_no_live_indicator() {
        let text = draw(&populated(), 180, 50);
        assert!(!text.contains("TRUST"), "no rail title: {text}");
        assert!(!text.contains("LIVE"), "no live indicator: {text}");
        assert!(text.contains('╭'), "rounded outer border remains");
    }

    #[test]
    fn telemetry_leads_with_the_active_model_at_every_rail_height() {
        for (width, height) in [(80u16, 24u16), (120, 40), (180, 50)] {
            let text = draw(&populated(), width, height);
            let lines: Vec<&str> = text.lines().collect();
            let title = lines
                .iter()
                .position(|line| line.contains("TELEMETRY"))
                .unwrap_or_else(|| panic!("telemetry card at {width}x{height}: {text}"));
            let first = lines
                .get(title + 1)
                .unwrap_or_else(|| panic!("telemetry content at {width}x{height}"));
            assert!(
                first.contains("gpt-5"),
                "model leads telemetry at {width}x{height}: {first:?}\n{text}"
            );
        }
    }

    #[test]
    fn short_rails_keep_the_model_and_cache_visible() {
        let text = draw(&populated(), 120, 20);
        let lines: Vec<&str> = text.lines().collect();
        let title = lines
            .iter()
            .position(|line| line.contains("TELEMETRY"))
            .unwrap_or_else(|| panic!("telemetry card: {text}"));
        assert!(
            lines
                .get(title + 1)
                .is_some_and(|line| line.contains("gpt-5")),
            "model leads telemetry: {text}"
        );
        assert!(
            lines
                .get(title + 2)
                .is_some_and(|line| line.contains("Cache")),
            "cache stays visible on short rails: {text}"
        );
    }

    #[test]
    fn compact_telemetry_keeps_large_token_values_unclipped() {
        let mut info = populated();
        info.context_used = 199_800;
        info.tokens_in = 250_000;
        info.tokens_out = 50_000;
        let text = draw(&info, 80, 24);
        assert!(
            text.contains("Ctx 99.9% · 250.0k/50.0k"),
            "large values fit the compact row: {text}"
        );
    }

    #[test]
    fn rail_snapshot_80x24_empty() {
        insta::assert_snapshot!("rail_80x24_empty", draw(&info("bubblewrap"), 80, 24));
    }

    #[test]
    fn rail_snapshot_80x24_populated() {
        insta::assert_snapshot!("rail_80x24_populated", draw(&populated(), 80, 24));
    }

    #[test]
    fn rail_snapshot_120x40_empty() {
        insta::assert_snapshot!("rail_120x40_empty", draw(&info("bubblewrap"), 120, 40));
    }

    #[test]
    fn rail_snapshot_120x40_populated() {
        insta::assert_snapshot!("rail_120x40_populated", draw(&populated(), 120, 40));
    }

    #[test]
    fn rail_snapshot_180x50_empty() {
        insta::assert_snapshot!("rail_180x50_empty", draw(&info("bubblewrap"), 180, 50));
    }

    #[test]
    fn rail_snapshot_180x50_populated() {
        insta::assert_snapshot!("rail_180x50_populated", draw(&populated(), 180, 50));
    }

    #[test]
    fn narrow_and_short_rails_never_panic() {
        for (width, height) in [(12u16, 3u16), (20, 8), (24, 12), (34, 20), (40, 30)] {
            let text = draw(&populated(), width, height);
            assert_eq!(text.lines().count(), height as usize);
        }
    }
}
