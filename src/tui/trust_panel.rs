//! Right-rail trust panel: live telemetry, sandbox posture, session/VCS
//! provenance, project instructions, skills, and the face image.
//!
//! [`plan`] owns the rail's fit policy and computes every reserved rectangle
//! (face, sections, pixel micro-cards) from [`TrustInfo`]; [`render`] is a text
//! adapter over that plan. Values that the provider has not reported yet render
//! as `—`, never as fabricated zeroes. The rail also returns [`CopyHitbox`]es
//! for its full session GUID and temp path so the shell can wire mouse clicks
//! (and a focused-key shortcut) to OSC 52.

use std::path::{Path, PathBuf};
use std::time::Duration;

use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph, Wrap};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::graphics::{RailCard, Rgba};
use super::theme;
use crate::instructions::{InstructionSet, InstructionSource};
use crate::session::Session;

/// Stable chrome keys for the trust-rail sections, in reading order.
pub const KEY_POSTURE: &str = "rail:posture";
pub const KEY_TELEMETRY: &str = "rail:telemetry";
pub const KEY_PROVENANCE: &str = "rail:provenance";
pub const KEY_INSTRUCTIONS: &str = "rail:instructions";
pub const KEY_SKILLS: &str = "rail:skills";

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

/// The trust rail's layout for one frame: the face reservation and every
/// section rectangle, in reading order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RailPlan {
    /// The rail rectangle this plan was computed for.
    pub area: Rect,
    /// Reserved face rectangle, when the rail can afford one.
    pub face: Option<Rect>,
    /// Sections in reading order; each becomes one pixel micro-card.
    pub cards: Vec<RailCard>,
    /// Whether provenance uses the single-line compact layout.
    pub provenance_compact: bool,
}

impl RailPlan {
    fn card(&self, key: &'static str) -> Option<Rect> {
        self.cards
            .iter()
            .find(|card| card.key == key)
            .map(|card| card.rect)
    }
}

/// Semantic accent for a theme color, with the muted rail color as fallback.
fn accent(color: Color) -> Rgba {
    Rgba::from_color(color).unwrap_or(Rgba::new(0x6f, 0x7a, 0x8c, 255))
}

/// Sandbox posture accent: healthy green when confined, amber when not.
fn sandbox_accent(healthy: bool) -> Color {
    if healthy {
        theme::HEALTHY
    } else {
        theme::WARN
    }
}

/// Provenance accent: the cool session accent while sandboxed, amber when not.
fn provenance_accent(healthy: bool) -> Color {
    if healthy {
        theme::ACCENT_DIM
    } else {
        theme::WARN
    }
}

/// The values the trust panel displays.
#[derive(Debug, Clone)]
pub struct TrustInfo {
    /// Active model identifier.
    pub model: String,
    /// Sandbox posture string (`bubblewrap` or `unsafe`).
    pub posture: String,
    /// Whether the live sandbox exposes a host SSH agent. Derived from the
    /// running [`crate::sandbox::Sandbox`] seed and refreshed on every sandbox
    /// rebuild, so the rail cannot disagree with bwrap's argv.
    pub ssh_forwarding: bool,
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
    /// Agent turns (provider round trips) used this session.
    pub turns_used: u32,
    /// Configured session agent-turn cap.
    pub turn_cap: u32,
    /// `AGENTS.md` files loaded for this session:
    /// `(file name, source, truncated)`.
    pub instructions: Vec<(String, InstructionSource, bool)>,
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

    /// Records the session's `AGENTS.md` files in the rail.
    pub fn set_instructions(&mut self, instructions: &InstructionSet) {
        self.instructions = instructions.rail_lines();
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

    /// The posture line shown in the card. SSH agent forwarding is named
    /// plainly when the sandbox can reach host SSH keys.
    pub fn posture_line(&self) -> String {
        if self.is_sandboxed() {
            if self.ssh_forwarding {
                "🛡 BUBBLEWRAP + SSH AGENT".to_string()
            } else {
                "🛡 BUBBLEWRAP (isolated)".to_string()
            }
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

    /// Turns still available under the session cap.
    pub fn turns_left(&self) -> u32 {
        self.turn_cap.saturating_sub(self.turns_used)
    }

    /// Tokens still free in the context window, or `None` before usage.
    pub fn context_left_line(&self) -> Option<String> {
        self.has_usage()
            .then(|| format_tokens(self.context_window.saturating_sub(self.context_used)))
    }

    /// Cached tokens reported by the provider, when any.
    pub fn cache_saved_line(&self) -> Option<String> {
        self.cached_tokens.map(format_token_count)
    }

    /// Average tokens per agent turn (input + output), once turns exist.
    pub fn tokens_per_turn_line(&self) -> Option<String> {
        if !self.has_usage() || self.turns_used == 0 {
            return None;
        }
        let total = self.tokens_in.saturating_add(self.tokens_out) as f64;
        let per_turn = (total / self.turns_used as f64).round() as usize;
        Some(format!("{}/turn", format_tokens(per_turn)))
    }

    /// The measured usage window, as a compact duration.
    pub fn elapsed_line(&self) -> Option<String> {
        self.elapsed.map(|elapsed| {
            let seconds = elapsed.as_secs();
            if seconds >= 60 {
                format!("{}m {:02}s", seconds / 60, seconds % 60)
            } else {
                format!("{seconds}s")
            }
        })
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

/// Draws the section header and returns the content rectangle.
///
/// Text mode keeps the box-drawn card. Pixel mode replaces only the top border
/// row with a typographic header — an accent dot plus a muted label — so the
/// content rectangle, and therefore every value, stays byte-for-byte in place.
fn section_header(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &'static str,
    accent: Color,
    pixel_chrome: bool,
) -> Rect {
    let inner = Block::bordered().inner(area);
    if !pixel_chrome {
        let block = card(title, accent);
        frame.render_widget(block, area);
        return inner;
    }
    let header = Rect::new(
        area.x.saturating_add(1),
        area.y,
        area.width.saturating_sub(2),
        1,
    );
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("● ", Style::default().fg(accent)),
            Span::styled(title, theme::muted()),
        ])),
        header,
    );
    inner
}

/// The telemetry hairline follows the budget closest to its limit: the context
/// window (purple) or the session turn cap (cyan, amber, then red).
fn telemetry_accent(info: &TrustInfo) -> Color {
    let context = info.context_fraction();
    let turns = info.turns_fraction();
    if turns > context {
        turns_color(turns)
    } else {
        context_color(context)
    }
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

/// Computes the trust rail's layout for one frame.
///
/// This is the single owner of the fit policy: which sections survive at a
/// given height, how tall the face is, whether provenance renders compact, and
/// the exact rectangle of every section. The text renderer and the shell's
/// pixel-chrome hints both consume this plan.
pub fn plan(area: Rect, info: &TrustInfo) -> RailPlan {
    let mut plan = RailPlan {
        area,
        ..RailPlan::default()
    };
    if area.width < 12 || area.height < 3 {
        return plan;
    }

    let inner = Block::bordered().inner(area);
    let height = inner.height;
    let mut remaining = inner;
    let size = rail_size(height);
    let compact = size == RailSize::Compact;

    // Face: the portrait is the rail's identity, so every size class gets
    // double its old height. Posture and telemetry are the rail's core, so on
    // rails too short to fit a doubled face alongside them the face gives way
    // first instead of pushing telemetry off the rail.
    let face_height = face_height_for(height);
    if remaining.height > 0 && face_height > 0 {
        let face = take(&mut remaining, face_height);
        plan.face = Some(face);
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
        plan.cards.push(RailCard {
            key: KEY_POSTURE,
            rect: area,
            accent: accent(sandbox_accent(info.is_sandboxed())),
        });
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
        plan.cards.push(RailCard {
            key: KEY_TELEMETRY,
            rect: area,
            accent: accent(telemetry_accent(info)),
        });
    }

    // Provenance (full GUID/path + copy affordances): use the wrapped card
    // when it fits with a separating gap, otherwise a single-line-per-value
    // card so both values and copy targets stay visible. Dropping the whole
    // card is the last resort.
    const COMPACT_PROVENANCE_HEIGHT: u16 = 8;
    let full_provenance = provenance_height(info, remaining.width);
    let (provenance_height, compact_provenance) = if remaining.height > full_provenance {
        (full_provenance, false)
    } else if remaining.height >= COMPACT_PROVENANCE_HEIGHT {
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
        plan.cards.push(RailCard {
            key: KEY_PROVENANCE,
            rect: area,
            accent: accent(provenance_accent(info.is_sandboxed())),
        });
        plan.provenance_compact = compact_provenance;
    }

    // Project instructions: what repo content is steering the agent, so the
    // user always knows which files were read. Rendered above skills, so on a
    // rail too short for both it is the skills card that gives way.
    let instructions_height = if size == RailSize::Tall { 5 } else { 3 };
    let needed = instructions_height + u16::from(remaining.height > 0);
    if remaining.height >= needed {
        gap(&mut remaining);
        let area = take(&mut remaining, instructions_height);
        plan.cards.push(RailCard {
            key: KEY_INSTRUCTIONS,
            rect: area,
            accent: accent(theme::WARN),
        });
    }

    // Skills last: useful, but the first card to drop when the doubled face
    // uses the room.
    let skills_height = if size == RailSize::Tall { 5 } else { 3 };
    let needed = skills_height + u16::from(remaining.height > 0);
    if remaining.height >= needed {
        gap(&mut remaining);
        let area = take(&mut remaining, skills_height);
        plan.cards.push(RailCard {
            key: KEY_SKILLS,
            rect: area,
            accent: accent(theme::CONTEXT),
        });
    }

    plan
}

fn gap(area: &mut Rect) {
    if area.height > 0 {
        area.y = area.y.saturating_add(1);
        area.height = area.height.saturating_sub(1);
    }
}

/// Renders the trust rail from its layout plan, returning the `[copy]`
/// hitboxes placed by provenance.
pub fn render(
    frame: &mut Frame<'_>,
    plan: &RailPlan,
    info: &TrustInfo,
    highlighted_copy: Option<CopyField>,
    pixel_chrome: bool,
) -> Vec<CopyHitbox> {
    let area = plan.area;
    if area.width < 12 || area.height < 3 {
        return Vec::new();
    }

    // The pixel card owns the rail outline when graphics are active. Keep the
    // same inner rectangle as the text card so the face and cards do not move.
    if pixel_chrome {
        frame.render_widget(Block::default().style(Style::default().bg(theme::BG)), area);
    } else {
        let outer = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::border())
            .style(Style::default().bg(theme::BG));
        frame.render_widget(outer, area);
    }

    if let Some(area) = plan.face {
        render_face(frame, area, pixel_chrome);
    }

    if let Some(area) = plan.card(KEY_POSTURE) {
        render_posture(frame, area, info, pixel_chrome);
    }
    if let Some(area) = plan.card(KEY_TELEMETRY) {
        render_metrics(frame, area, info, pixel_chrome);
    }
    let mut copies = Vec::new();
    if let Some(area) = plan.card(KEY_PROVENANCE) {
        copies = render_provenance(
            frame,
            area,
            info,
            highlighted_copy,
            plan.provenance_compact,
            pixel_chrome,
        );
    }
    if let Some(area) = plan.card(KEY_INSTRUCTIONS) {
        render_instructions(frame, area, info, pixel_chrome);
    }
    if let Some(area) = plan.card(KEY_SKILLS) {
        render_skills(frame, area, info, pixel_chrome);
    }

    copies
}

fn render_face(frame: &mut Frame<'_>, area: Rect, face_pixels: bool) {
    if area.height < 3 || area.width < 8 {
        return;
    }
    if face_pixels {
        // The pixel face is placed by the shared graphics layer. Blank the
        // reserved cells with the rail card's surface so the space around the
        // fitted portrait matches the face matte.
        frame.render_widget(
            Block::default().style(Style::default().bg(theme::PANEL)),
            area,
        );
        return;
    }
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

fn render_posture(frame: &mut Frame<'_>, area: Rect, info: &TrustInfo, pixel_chrome: bool) {
    if area.height < 3 {
        return;
    }
    let color = sandbox_accent(info.is_sandboxed());
    let inner = section_header(frame, area, "SANDBOX POSTURE", color, pixel_chrome);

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

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|span| span.content.width()).sum()
}

/// Places `left` and `right` at opposite ends of one row, dropping `right`
/// when both would not fit.
fn edge_line(left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: u16) -> Line<'static> {
    let left_width = spans_width(&left);
    let right_width = spans_width(&right);
    if right.is_empty() || left_width + right_width + 1 > width as usize {
        return Line::from(left);
    }
    let pad = width as usize - left_width - right_width;
    let mut spans = left;
    spans.push(Span::raw(" ".repeat(pad)));
    spans.extend(right);
    Line::from(spans)
}

fn split_columns(width: u16) -> (u16, u16, u16) {
    const GUTTER: u16 = 1;
    let left = width.saturating_sub(GUTTER) / 2;
    (left, GUTTER, width.saturating_sub(left + GUTTER))
}

/// Two left-aligned columns, each ellipsized to its half of the row.
fn dual_text_line(
    left: String,
    left_style: Style,
    right: String,
    right_style: Style,
    width: u16,
) -> Line<'static> {
    let (left_width, gutter, right_width) = split_columns(width);
    let left = ellipsize(&left, left_width);
    let right = ellipsize(&right, right_width);
    let pad = (left_width as usize).saturating_sub(left.width()) + gutter as usize;
    Line::from(vec![
        Span::styled(left, left_style),
        Span::raw(" ".repeat(pad)),
        Span::styled(right, right_style),
    ])
}

fn dual_bar_line(
    left: f64,
    right: f64,
    width: u16,
    left_color: Color,
    right_color: Color,
) -> Line<'static> {
    let (left_width, gutter, right_width) = split_columns(width);
    let mut spans = bar_spans(left, left_width as usize, left_color);
    spans.push(Span::raw(" ".repeat(gutter as usize)));
    spans.extend(bar_spans(right, right_width as usize, right_color));
    Line::from(spans)
}

fn gauge_style(color: Color) -> Style {
    Style::default().fg(color).add_modifier(Modifier::BOLD)
}

/// Joins `·`-separated groups in priority order, keeping only those that fit.
fn packed_line(groups: &[Vec<Span<'static>>], width: u16) -> Line<'static> {
    let width = width as usize;
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    for group in groups {
        let group_width = spans_width(group);
        let extra = if spans.is_empty() {
            group_width
        } else {
            3 + group_width
        };
        if used + extra > width {
            continue;
        }
        if !spans.is_empty() {
            spans.push(Span::styled(" · ", theme::muted()));
            used += 3;
        }
        spans.extend(group.iter().cloned());
        used += group_width;
    }
    Line::from(spans)
}

fn percent_text(info: &TrustInfo) -> String {
    info.context_usage_percent()
        .map(|percent| format!("{percent:.1}%"))
        .unwrap_or_else(|| "—".to_string())
}

fn context_used_text(info: &TrustInfo) -> String {
    let used = if info.has_usage() {
        format_tokens(info.context_used)
    } else {
        "—".to_string()
    };
    format!("{used} / {}", format_tokens(info.context_window))
}

fn context_free_text(info: &TrustInfo) -> Option<String> {
    info.context_left_line().map(|left| format!("{left} free"))
}

fn context_summary(info: &TrustInfo) -> String {
    match context_free_text(info) {
        Some(free) => format!("{} · {free}", percent_text(info)),
        None => percent_text(info),
    }
}

fn turns_ratio_text(info: &TrustInfo) -> String {
    format!("{} / {}", info.turns_used, info.turn_cap)
}

fn turns_left_text(info: &TrustInfo) -> String {
    format!("{} left", info.turns_left())
}

fn model_left(info: &TrustInfo) -> Vec<Span<'static>> {
    vec![
        Span::styled("Model  ", theme::muted()),
        Span::styled(info.model.clone(), theme::accent_bold()),
    ]
}

fn speed_right(info: &TrustInfo) -> Vec<Span<'static>> {
    info.tok_per_sec_line()
        .map(|rate| vec![Span::styled(rate, theme::accent())])
        .unwrap_or_default()
}

fn model_speed_line(info: &TrustInfo, width: u16) -> Line<'static> {
    edge_line(model_left(info), speed_right(info), width)
}

fn cache_chip(info: &TrustInfo) -> Option<Vec<Span<'static>>> {
    info.cache_hit_percent()
        .map(|percent| vec![Span::styled(format!("{percent:.0}%c"), theme::accent())])
}

fn token_groups(info: &TrustInfo, width: u16, include_cache: bool) -> Vec<Vec<Span<'static>>> {
    let mut groups = vec![
        vec![
            Span::styled("in ", theme::muted()),
            Span::styled(info.tokens_in_line(), theme::accent_bold()),
        ],
        vec![
            Span::styled("out ", theme::muted()),
            Span::styled(info.tokens_out_line(), theme::accent_bold()),
        ],
    ];
    if include_cache {
        groups.extend(cache_chip(info));
    }
    if width >= 41 {
        if let Some(saved) = info.cache_saved_line() {
            groups.push(vec![Span::styled(format!("saved {saved}"), theme::muted())]);
        }
    }
    groups
}

fn derived_groups(info: &TrustInfo, include_speed: bool) -> Vec<Vec<Span<'static>>> {
    let mut groups = Vec::new();
    if include_speed {
        groups.extend(speed_right(info).into_iter().map(|span| vec![span]));
    }
    if let Some(elapsed) = info.elapsed_line() {
        groups.push(vec![
            Span::styled("elapsed ", theme::muted()),
            Span::styled(elapsed, theme::text()),
        ]);
    }
    if let Some(per_turn) = info.tokens_per_turn_line() {
        groups.push(vec![Span::styled(per_turn, theme::muted())]);
    }
    groups
}

fn gauge_header(label: &str, value: &str, width: u16, color: Color) -> Line<'static> {
    edge_line(
        vec![Span::styled(label.to_string(), gauge_style(color))],
        vec![Span::styled(value.to_string(), gauge_style(color))],
        width,
    )
}

/// Side-by-side gauges for the widest rails.
fn layout_wide(info: &TrustInfo, width: u16) -> Vec<Line<'static>> {
    let context_fraction = info.context_fraction();
    let turn_fraction = info.turns_fraction();
    let context_color = context_color(context_fraction);
    let turns_color = turns_color(turn_fraction);
    let turns_summary = match info.tok_per_sec_line() {
        Some(rate) => format!("{} · {rate}", turns_left_text(info)),
        None => turns_left_text(info),
    };
    vec![
        model_line(info),
        dual_text_line(
            "CONTEXT".to_string(),
            gauge_style(context_color),
            "TURNS".to_string(),
            gauge_style(turns_color),
            width,
        ),
        dual_text_line(
            context_used_text(info),
            theme::text(),
            turns_ratio_text(info),
            theme::text(),
            width,
        ),
        dual_bar_line(
            context_fraction,
            turn_fraction,
            width,
            context_color,
            turns_color,
        ),
        dual_text_line(
            context_summary(info),
            gauge_style(context_color),
            turns_summary,
            theme::muted(),
            width,
        ),
        Line::from(""),
        packed_line(&token_groups(info, width, true), width),
        packed_line(&derived_groups(info, false), width),
    ]
}

/// Stacked gauges for tall-but-narrow rails.
fn layout_full(info: &TrustInfo, width: u16) -> Vec<Line<'static>> {
    let context_fraction = info.context_fraction();
    let turn_fraction = info.turns_fraction();
    let context_color = context_color(context_fraction);
    let turns_color = turns_color(turn_fraction);
    let turns_header = format!("{} · {}", turns_ratio_text(info), turns_left_text(info));
    vec![
        model_speed_line(info, width),
        gauge_header("CONTEXT", &percent_text(info), width, context_color),
        edge_line(
            vec![Span::styled(context_used_text(info), theme::text())],
            context_free_text(info)
                .map(|free| vec![Span::styled(free, theme::muted())])
                .unwrap_or_default(),
            width,
        ),
        bar_line(context_fraction, width, context_color),
        edge_line(
            vec![Span::styled("TURNS", gauge_style(turns_color))],
            vec![Span::styled(turns_header, theme::muted())],
            width,
        ),
        bar_line(turn_fraction, width, turns_color),
        packed_line(&token_groups(info, width, true), width),
        packed_line(&derived_groups(info, false), width),
    ]
}

/// Compact gauges with a header and bar per budget.
fn layout_compact(info: &TrustInfo, width: u16, height: u16) -> Vec<Line<'static>> {
    let context_fraction = info.context_fraction();
    let turn_fraction = info.turns_fraction();
    let context_color = context_color(context_fraction);
    let turns_color = turns_color(turn_fraction);
    let turns_header = format!("{} · {}", turns_ratio_text(info), turns_left_text(info));
    let mut lines = vec![
        model_speed_line(info, width),
        gauge_header("CONTEXT", &percent_text(info), width, context_color),
        bar_line(context_fraction, width, context_color),
        edge_line(
            vec![Span::styled("TURNS", gauge_style(turns_color))],
            vec![Span::styled(turns_header, theme::muted())],
            width,
        ),
        bar_line(turn_fraction, width, turns_color),
    ];
    if height >= 6 {
        lines.push(packed_line(&token_groups(info, width, true), width));
    }
    if height >= 7 {
        lines.push(packed_line(&derived_groups(info, true), width));
    }
    lines
}

/// Inline meters for the shortest rails.
fn layout_tiny(info: &TrustInfo, width: u16, height: u16) -> Vec<Line<'static>> {
    let context_fraction = info.context_fraction();
    let turn_fraction = info.turns_fraction();
    let context_color = context_color(context_fraction);
    let turns_color = turns_color(turn_fraction);
    let left = model_left(info);
    let mut right = cache_chip(info).unwrap_or_default();
    let speed = speed_right(info);
    if !speed.is_empty() {
        let combined = spans_width(&right)
            + usize::from(!right.is_empty())
            + spans_width(&speed)
            + spans_width(&left)
            + 1;
        if combined <= width as usize {
            if !right.is_empty() {
                right.push(Span::raw(" "));
            }
            right.extend(speed);
        } else if right.is_empty() {
            right = speed;
        }
    }
    let mut lines = vec![edge_line(left, right, width)];
    let context_value = match (info.context_usage_percent(), width >= 34) {
        (Some(percent), true) => match context_free_text(info) {
            Some(free) => format!("{percent:.1}% · {free}"),
            None => format!("{percent:.1}%"),
        },
        (Some(percent), false) => format!("{percent:.1}%"),
        (None, _) => "—".to_string(),
    };
    lines.push(compact_metric_line(
        "Ctx",
        &context_value,
        context_fraction,
        width,
        context_color,
    ));
    let turns_value = format!(
        "{}/{} · {} left",
        info.turns_used,
        info.turn_cap,
        info.turns_left()
    );
    lines.push(compact_metric_line(
        "Turns",
        &turns_value,
        turn_fraction,
        width,
        turns_color,
    ));
    if height >= 4 {
        let mut groups = token_groups(info, width, false);
        groups.extend(derived_groups(info, false));
        lines.push(packed_line(&groups, width));
    }
    lines
}

fn bar_line(fraction: f64, width: u16, color: Color) -> Line<'static> {
    bar_spans(fraction, width as usize, color)
        .into_iter()
        .collect::<Line<'static>>()
}

fn bar_spans(fraction: f64, width: usize, color: Color) -> Vec<Span<'static>> {
    let filled = ((width as f64) * fraction.clamp(0.0, 1.0)).round() as usize;
    let empty = width.saturating_sub(filled);
    let mut spans: Vec<Span<'static>> = Vec::with_capacity(filled.min(1) + 1);
    if filled > 0 {
        // The filled run brightens toward its leading edge, so a budget reads
        // as a lit meter instead of a flat block of colour. One span per cell
        // keeps the ramp smooth at every rail width.
        let ramp = theme::ramp(color, theme::lighten(color, 0.4), filled);
        for tint in ramp {
            spans.push(Span::styled("▰", Style::default().fg(tint)));
        }
    }
    if empty > 0 {
        spans.push(Span::styled("▱".repeat(empty), theme::border()));
    }
    spans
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

fn render_metrics(frame: &mut Frame<'_>, area: Rect, info: &TrustInfo, pixel_chrome: bool) {
    if area.height < 3 {
        return;
    }
    let inner = section_header(
        frame,
        area,
        "TELEMETRY",
        telemetry_accent(info),
        pixel_chrome,
    );

    let width = inner.width;
    let lines = if inner.height >= 8 && width >= 38 {
        layout_wide(info, width)
    } else if inner.height >= 8 {
        layout_full(info, width)
    } else if inner.height >= 5 {
        layout_compact(info, width, inner.height)
    } else {
        layout_tiny(info, width, inner.height)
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
    pixel_chrome: bool,
) -> Vec<CopyHitbox> {
    if area.height < 3 {
        return Vec::new();
    }
    let color = provenance_accent(info.is_sandboxed());
    let inner = section_header(frame, area, "SESSION & VCS PROVENANCE", color, pixel_chrome);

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

fn render_instructions(frame: &mut Frame<'_>, area: Rect, info: &TrustInfo, pixel_chrome: bool) {
    if area.height < 3 {
        return;
    }
    let inner = section_header(frame, area, "INSTRUCTIONS", theme::WARN, pixel_chrome);

    let mut lines = Vec::new();
    if info.instructions.is_empty() {
        lines.push(Line::from(Span::styled(
            "— no AGENTS.md loaded",
            theme::muted(),
        )));
    } else {
        for (name, source, truncated) in &info.instructions {
            let style = if source.is_untrusted() {
                theme::warn()
            } else {
                theme::healthy()
            };
            let mut spans = vec![
                Span::styled(format!("{name} "), theme::text()),
                Span::styled(format!("[{}]", source.as_str()), style),
            ];
            if *truncated {
                spans.push(Span::styled(" (capped)", theme::muted()));
            }
            lines.push(Line::from(spans));
        }
    }
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::PANEL)),
        inner,
    );
}

fn render_skills(frame: &mut Frame<'_>, area: Rect, info: &TrustInfo, pixel_chrome: bool) {
    if area.height < 3 {
        return;
    }
    let inner = section_header(frame, area, "SKILLS INVOKED", theme::CONTEXT, pixel_chrome);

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
            ssh_forwarding: false,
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
            instructions: Vec::new(),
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
        info.instructions = vec![("AGENTS.md".to_string(), InstructionSource::Workspace, false)];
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
                let area = super::super::layout(frame.area(), 2).trust;
                let rail = plan(area, info);
                render(frame, &rail, info, None, false);
            })
            .unwrap();
        buffer_text(terminal.backend().buffer())
    }

    #[test]
    fn gauge_fill_brightens_toward_its_leading_edge() {
        let spans = bar_spans(1.0, 8, theme::CONTEXT);
        assert_eq!(spans.len(), 8, "one span per filled cell");
        let colors: Vec<Color> = spans.iter().filter_map(|span| span.style.fg).collect();
        assert_eq!(colors.len(), 8);
        assert_eq!(colors.first(), Some(&theme::CONTEXT));
        assert_ne!(colors.first(), colors.last());
        // Each cell is brighter than the one before it.
        let luminance = |color: Color| match color {
            Color::Rgb(r, g, b) => u32::from(r) + u32::from(g) + u32::from(b),
            _ => 0,
        };
        assert!(
            colors
                .windows(2)
                .all(|pair| luminance(pair[0]) <= luminance(pair[1])),
            "fill is a monotonic ramp: {colors:?}"
        );
        let empty = bar_spans(0.0, 6, theme::CONTEXT);
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].content.as_ref(), "▱▱▱▱▱▱");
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
    fn posture_line_names_ssh_agent_only_when_forwarding_is_active() {
        let mut forwarded = populated();
        forwarded.ssh_forwarding = true;
        // Off stays byte-identical to the plain posture line.
        assert_eq!(populated().posture_line(), "🛡 BUBBLEWRAP (isolated)");
        assert_eq!(forwarded.posture_line(), "🛡 BUBBLEWRAP + SSH AGENT");
        // The unsafe posture never claims forwarding.
        let mut unsafe_posture = info("unsafe");
        unsafe_posture.ssh_forwarding = false;
        assert!(unsafe_posture.posture_line().contains("UNSAFE"));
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
        assert_eq!(info.tokens_in_line(), "—");
        assert_eq!(info.tokens_out_line(), "—");
        assert_eq!(info.context_usage_percent(), None);
        assert_eq!(info.context_line(), "Context Window   — / 200.0k");
        assert_eq!(info.tok_per_sec_line(), None);
    }

    #[test]
    fn cache_math_reports_percent() {
        let mut info = info("bubblewrap");
        info.tokens_in = 48_200;
        info.tokens_out = 8_200;
        info.cached_tokens = Some(40_600);
        info.usage_reported = true;

        assert_eq!(info.cache_line(), "84.2%");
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

        info.tokens_out = 820;
        info.usage_reported = true;
        assert_eq!(info.tok_per_sec(), None, "no elapsed time");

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
                let area = super::super::layout(frame.area(), 2).trust;
                let rail = plan(area, &info);
                hitboxes = render(frame, &rail, &info, None, false);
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
    fn plan_reserves_the_face_rows_and_gives_none_when_too_small() {
        let area = Rect::new(80, 1, 40, 24);
        let rail = plan(area, &info("bubblewrap"));
        let face = rail.face.expect("rail reserves a face");
        assert_eq!(face.x, area.x + 1);
        assert_eq!(face.y, area.y + 1);
        assert_eq!(face.width, area.width - 2);
        assert_eq!(face.height, face_height_for(area.height - 2));
        assert!(face.bottom() < area.bottom());

        assert_eq!(plan(Rect::new(0, 0, 8, 4), &info("bubblewrap")).face, None);
        assert_eq!(plan(Rect::new(0, 0, 40, 3), &info("bubblewrap")).face, None);
    }

    #[test]
    fn plan_drops_low_priority_sections_before_core_telemetry() {
        let area = Rect::new(0, 0, 40, 20);
        let rail = plan(area, &populated());
        let keys: Vec<&str> = rail.cards.iter().map(|card| card.key).collect();
        assert_eq!(keys, vec![KEY_POSTURE, KEY_TELEMETRY]);
        assert!(rail.face.is_some());
        for card in &rail.cards {
            assert!(area.contains(card.rect.as_position()));
            assert!(card.rect.right() <= area.right());
            assert!(card.rect.bottom() <= area.bottom());
        }
    }

    #[test]
    fn plan_keeps_provenance_copy_layout_inside_a_compact_rail() {
        let area = Rect::new(0, 0, 40, 34);
        let rail = plan(area, &populated());
        let provenance = rail
            .cards
            .iter()
            .find(|card| card.key == KEY_PROVENANCE)
            .expect("mid rail keeps provenance");
        assert_eq!(provenance.rect.height, 8);
        assert!(rail.provenance_compact);

        let tall = plan(Rect::new(0, 0, 40, 50), &populated());
        let tall_provenance = tall
            .cards
            .iter()
            .find(|card| card.key == KEY_PROVENANCE)
            .expect("tall rail keeps provenance");
        assert!(tall_provenance.rect.height > provenance.rect.height);
        assert!(!tall.provenance_compact);
    }

    #[test]
    fn plan_sections_never_overlap_and_follow_reading_order() {
        for height in [20u16, 24, 30, 40, 50, 70] {
            let rail = plan(Rect::new(4, 1, 40, height), &populated());
            let mut cursor = rail.area.y + 1;
            if let Some(face) = rail.face {
                assert!(face.y >= cursor);
                cursor = face.bottom();
            }
            for card in &rail.cards {
                assert!(
                    card.rect.y >= cursor,
                    "height {height}: {} overlaps the previous section",
                    card.key
                );
                cursor = card.rect.bottom();
            }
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
    fn short_rails_keep_the_model_and_budget_visible() {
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
        assert!(text.contains("84%c"), "cache chip stays visible: {text}");
        assert!(text.contains("Ctx"), "context meter stays visible: {text}");
        assert!(text.contains("Turns"), "turn meter stays visible: {text}");
    }

    #[test]
    fn compact_telemetry_keeps_large_token_values_unclipped() {
        let mut info = populated();
        info.context_used = 199_800;
        info.tokens_in = 250_000;
        info.tokens_out = 50_000;
        let text = draw(&info, 80, 24);
        assert!(
            text.contains("in 250.0k · out 50.0k"),
            "large values fit the compact row: {text}"
        );
    }

    #[test]
    fn budget_helpers_expose_headroom_and_rates() {
        let mut sample = populated();
        sample.context_used = 55_100;
        assert_eq!(sample.context_left_line().as_deref(), Some("144.9k"));
        assert_eq!(sample.turns_left(), 36);
        assert_eq!(sample.tokens_per_turn_line().as_deref(), Some("4.0k/turn"));
        assert_eq!(sample.cache_saved_line().as_deref(), Some("40.6k"));
        assert_eq!(sample.elapsed_line().as_deref(), Some("10s"));

        let empty = info("bubblewrap");
        assert_eq!(empty.context_left_line(), None);
        assert_eq!(empty.turns_left(), 250);
        assert_eq!(empty.tokens_per_turn_line(), None);
        assert_eq!(empty.cache_saved_line(), None);
        assert_eq!(empty.elapsed_line(), None);
    }

    fn draw_pixel(info: &TrustInfo, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let area = super::super::layout(frame.area(), 2).trust;
                let rail = plan(area, info);
                render(frame, &rail, info, None, true);
            })
            .unwrap();
        buffer_text(terminal.backend().buffer())
    }

    fn render_at(
        info: &TrustInfo,
        width: u16,
        height: u16,
        pixel_chrome: bool,
    ) -> (String, Vec<CopyHitbox>) {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut result = None;
        terminal
            .draw(|frame| {
                let area = super::super::layout(frame.area(), 2).trust;
                let rail = plan(area, info);
                result = Some(render(frame, &rail, info, None, pixel_chrome));
            })
            .unwrap();
        (
            buffer_text(terminal.backend().buffer()),
            result.expect("trust render ran"),
        )
    }

    #[test]
    fn plan_exposes_a_semantic_micro_card_per_section() {
        let area = Rect::new(0, 0, 40, 68);
        let rail = plan(area, &populated());
        let keys: Vec<&str> = rail.cards.iter().map(|card| card.key).collect();
        assert_eq!(
            keys,
            vec![
                KEY_POSTURE,
                KEY_TELEMETRY,
                KEY_PROVENANCE,
                KEY_INSTRUCTIONS,
                KEY_SKILLS
            ],
            "every section is a micro-card in reading order"
        );

        let accents: Vec<Rgba> = rail.cards.iter().map(|card| card.accent).collect();
        for pair in accents.windows(2) {
            assert_ne!(pair[0], pair[1], "each section carries its own accent");
        }
        assert_eq!(
            rail.cards[0].accent,
            Rgba::from_color(theme::HEALTHY).unwrap(),
            "sandbox posture is healthy green"
        );
        assert_eq!(
            rail.cards[2].accent,
            Rgba::from_color(theme::ACCENT_DIM).unwrap(),
            "sandboxed provenance is the quiet accent"
        );
        assert_eq!(
            rail.cards[3].accent,
            Rgba::from_color(theme::WARN).unwrap(),
            "instructions carry the warning hue: repo content steers the agent"
        );
        assert_eq!(
            rail.cards[4].accent,
            Rgba::from_color(theme::CONTEXT).unwrap(),
            "skills keep the context hue"
        );

        // Cards stay inside the rail and keep a printable height.
        for card in &rail.cards {
            assert!(card.rect.width > 0 && card.rect.height >= 3, "{card:?}");
        }
        assert!(
            rail.cards
                .windows(2)
                .all(|pair| pair[0].rect.y + pair[0].rect.height <= pair[1].rect.y),
            "micro-cards never overlap: {:?}",
            rail.cards
        );
        let (_, copies) = render_at(&populated(), 180, 70, true);
        assert_eq!(copies.len(), 2, "copy affordances survive");
    }

    #[test]
    fn the_instructions_card_names_each_loaded_file_and_its_trust() {
        let mut info = populated();
        info.instructions = vec![
            ("AGENTS.md".to_string(), InstructionSource::User, false),
            ("CLAUDE.md".to_string(), InstructionSource::Workspace, true),
        ];

        let (text, _) = render_at(&info, 180, 70, false);
        let area = super::super::layout(Rect::new(0, 0, 180, 70), 2).trust;
        let rail = plan(area, &info);

        assert!(text.contains("INSTRUCTIONS"), "{text}");
        assert!(text.contains("AGENTS.md"), "{text}");
        assert!(text.contains("CLAUDE.md"), "{text}");
        assert!(
            text.contains("[user]") && text.contains("[workspace]"),
            "each file carries its source: {text}"
        );
        assert!(text.contains("(capped)"), "a capped file says so: {text}");
        assert!(
            rail.cards.iter().any(|card| card.key == KEY_INSTRUCTIONS),
            "the section is exposed to the shell"
        );
    }

    #[test]
    fn the_instructions_card_says_so_when_no_file_was_loaded() {
        let (text, _) = render_at(&info("bubblewrap"), 180, 70, false);

        assert!(
            text.contains("no AGENTS.md loaded"),
            "an empty set is explicit, not a blank card: {text}"
        );
    }

    #[test]
    fn set_instructions_replaces_the_rail_rows_from_the_loader() {
        let mut info = info("bubblewrap");
        let set = InstructionSet::from_files(vec![crate::instructions::Instructions {
            path: PathBuf::from("/work/AGENTS.md"),
            source: InstructionSource::Workspace,
            body: "rules\n".to_string(),
        }]);

        info.set_instructions(&set);

        assert_eq!(info.instructions.len(), 1);
        assert_eq!(info.instructions[0].0, "AGENTS.md");
        assert_eq!(info.instructions[0].1, InstructionSource::Workspace);
    }

    #[test]
    fn pixel_mode_drops_borders_and_keeps_values_in_place() {
        let (text, _) = render_at(&populated(), 180, 70, false);
        let (pixel, _) = render_at(&populated(), 180, 70, true);

        assert!(text.contains('╭'), "text mode keeps box-drawn cards");
        for glyph in ['╭', '╮', '╰', '╯', '│', '─'] {
            assert!(
                !pixel.contains(glyph),
                "pixel mode drops every box glyph {glyph:?}: {pixel}"
            );
        }
        assert!(pixel.contains('●'), "headers use an accent dot: {pixel}");
        assert!(
            pixel.contains("SANDBOX POSTURE")
                && pixel.contains("TELEMETRY")
                && pixel.contains("SESSION & VCS PROVENANCE")
                && pixel.contains("SKILLS INVOKED"),
            "typographic headers replace the box titles: {pixel}"
        );

        // Values keep the same row and column: the bordered inner rectangle is
        // still the text area in both modes.
        let position = |text: &str, needle: &str| {
            text.lines().enumerate().find_map(|(row, line)| {
                line.find(needle)
                    .map(|byte| (row, line[..byte].chars().count()))
            })
        };
        for needle in ["gpt-5", "Git Branch", "deploy"] {
            assert_eq!(
                position(&text, needle),
                position(&pixel, needle),
                "{needle:?} must not move between text and pixel mode"
            );
        }
    }

    #[test]
    fn pixel_mode_preserves_the_copy_hitboxes() {
        let (_, text) = render_at(&populated(), 180, 50, false);
        let (_, pixel) = render_at(&populated(), 180, 50, true);
        let copies = |copies: &[CopyHitbox]| {
            copies
                .iter()
                .map(|copy| (copy.field, copy.rect, copy.value.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(copies(&pixel), copies(&text));
        assert_eq!(pixel.len(), 2);
    }

    #[test]
    fn rail_pixel_snapshot_80x24_populated() {
        insta::assert_snapshot!(
            "rail_pixel_80x24_populated",
            draw_pixel(&populated(), 80, 24)
        );
    }

    #[test]
    fn rail_pixel_snapshot_120x40_populated() {
        insta::assert_snapshot!(
            "rail_pixel_120x40_populated",
            draw_pixel(&populated(), 120, 40)
        );
    }

    #[test]
    fn rail_pixel_snapshot_120x20_populated() {
        // Short rail: compact height class drops provenance and skills, so the
        // pixel snapshot proves the sections that remain still read as cards.
        insta::assert_snapshot!(
            "rail_pixel_120x20_populated",
            draw_pixel(&populated(), 120, 20)
        );
    }

    #[test]
    fn rail_pixel_snapshot_180x50_populated() {
        insta::assert_snapshot!(
            "rail_pixel_180x50_populated",
            draw_pixel(&populated(), 180, 50)
        );
    }

    fn ssh_forwarding_populated() -> TrustInfo {
        let mut info = populated();
        info.ssh_forwarding = true;
        info
    }

    #[test]
    fn rail_snapshot_80x24_populated_ssh_forwarding() {
        insta::assert_snapshot!(
            "rail_80x24_populated_ssh_forwarding",
            draw(&ssh_forwarding_populated(), 80, 24)
        );
    }

    #[test]
    fn rail_snapshot_120x40_populated_ssh_forwarding() {
        insta::assert_snapshot!(
            "rail_120x40_populated_ssh_forwarding",
            draw(&ssh_forwarding_populated(), 120, 40)
        );
    }

    #[test]
    fn rail_pixel_snapshot_80x24_populated_ssh_forwarding() {
        insta::assert_snapshot!(
            "rail_pixel_80x24_populated_ssh_forwarding",
            draw_pixel(&ssh_forwarding_populated(), 80, 24)
        );
    }

    #[test]
    fn rail_pixel_snapshot_120x40_populated_ssh_forwarding() {
        insta::assert_snapshot!(
            "rail_pixel_120x40_populated_ssh_forwarding",
            draw_pixel(&ssh_forwarding_populated(), 120, 40)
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
