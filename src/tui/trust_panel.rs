//! Right-rail trust panel: live telemetry, sandbox posture, session/VCS
//! provenance, project instructions, skills, and the face image. Telemetry,
//! session provenance, and skills describe the active agent tab; posture,
//! workspace/branch, writable paths, and instructions are session-wide.
//!
//! [`plan`] owns the rail's fit policy and content plan: every reserved
//! rectangle (face, sections, pixel micro-cards), the telemetry layout class,
//! and the wrapped provenance lines are computed from [`TrustInfo`]; [`render`]
//! is a text adapter over that plan. Values that the provider has not reported
//! yet render as `—`, never as fabricated zeroes. The rail also returns [`CopyHitbox`]es
//! for its full session GUID and temp path so the shell can wire mouse clicks
//! (and a focused-key shortcut) to OSC 52.

use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph, Wrap};
use ratatui::Frame;
use std::path::{Path, PathBuf};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::graphics::{RailCard, Rgba};
use super::tab_session::TabTelemetry;
use super::theme;
use crate::instructions::{InstructionSet, InstructionSource};

/// Stable chrome keys for the trust-rail sections, in reading order.
pub const KEY_POSTURE: &str = "rail:posture";
pub const KEY_TELEMETRY: &str = "rail:telemetry";
pub const KEY_PROVENANCE: &str = "rail:provenance";
pub const KEY_INSTRUCTIONS: &str = "rail:instructions";
pub const KEY_SKILLS: &str = "rail:skills";

/// The provenance values with a copy affordance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyField {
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
    pub field: CopyField,
    /// The cell range covered by `[copy]`.
    pub rect: Rect,
    pub value: String,
}

/// Telemetry card layout selected by the planned card's inner geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TelemetryLayout {
    Wide,
    Full,
    Compact,
    #[default]
    Tiny,
}

/// Provenance card content planned ahead of rendering: either wrapped full
/// values or one ellipsized line per value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProvenanceLayout {
    pub compact: bool,
    pub guid_lines: Vec<String>,
    pub temp_lines: Vec<String>,
}

impl ProvenanceLayout {
    /// Card height including the two border rows.
    fn height(&self) -> u16 {
        let content = 1 + 1 + 1 + self.guid_lines.len() + 1 + self.temp_lines.len();
        (content as u16).saturating_add(2)
    }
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
    /// The telemetry card's selected layout.
    pub telemetry_layout: TelemetryLayout,
    /// Planned provenance content, when the provenance card is present.
    pub provenance: Option<ProvenanceLayout>,
}

impl RailPlan {
    fn card(&self, key: &'static str) -> Option<Rect> {
        self.cards
            .iter()
            .find(|card| card.key == key)
            .map(|card| card.rect)
    }
}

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

/// The shared session facts plus active-tab telemetry shown by the trust panel.
#[derive(Debug, Clone)]
pub struct TrustInfo {
    /// Active tab name, shown in the telemetry header so the rail's scope is
    /// explicit even when the tab bar is crowded.
    pub agent_name: String,
    /// Sandbox posture string (`bubblewrap` or `unsafe`).
    pub posture: String,
    /// Whether the live sandbox exposes a host SSH agent. Derived from the
    /// running [`crate::sandbox::Sandbox`] seed and refreshed on every sandbox
    /// rebuild, so the rail cannot disagree with bwrap's argv.
    pub ssh_forwarding: bool,
    /// Whether the live sandbox exposes the scoped host keyring proxy.
    pub keyring_forwarding: bool,
    pub workspace: PathBuf,
    /// Git branch, or `—` when unavailable.
    pub git_branch: String,
    /// `AGENTS.md` files loaded for this session:
    /// `(file name, source, truncated)`.
    pub instructions: Vec<(String, InstructionSource, bool)>,
    /// Writable paths in effect for the sandbox (workspace, session temp,
    /// extras).
    pub writable_paths: Vec<PathBuf>,
    /// Active-tab telemetry, provenance, and invoked skills.
    pub telemetry: TabTelemetry,
}

impl TrustInfo {
    pub fn copy_value(&self, field: CopyField) -> String {
        match field {
            CopyField::SessionGuid => self.telemetry.session_id.clone(),
            CopyField::SessionTemp => self.telemetry.session_dir.display().to_string(),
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

    pub fn is_sandboxed(&self) -> bool {
        self.posture.eq_ignore_ascii_case("bubblewrap")
    }

    /// The posture line shown in the card. Forwarded host capabilities are
    /// named plainly when the sandbox can reach them.
    pub fn posture_line(&self) -> String {
        if !self.is_sandboxed() {
            return "⚠ UNSAFE (no sandbox)".to_string();
        }
        match (self.ssh_forwarding, self.keyring_forwarding) {
            (false, false) => "🛡 BUBBLEWRAP (isolated)".to_string(),
            (true, false) => "🛡 BUBBLEWRAP + SSH AGENT".to_string(),
            (false, true) => "🛡 BUBBLEWRAP + KEYRING".to_string(),
            (true, true) => "🛡 BUBBLEWRAP + SSH/KEYRING".to_string(),
        }
    }

    /// The posture description; network wording is shared/unfiltered, matching
    /// the `--share-net` sandbox. Keyring forwarding is named only when active.
    pub fn posture_description(&self) -> &'static str {
        if !self.is_sandboxed() {
            return "bash runs with your privileges and full filesystem access. Network: shared / unfiltered.";
        }
        if self.keyring_forwarding {
            "Filesystem: workspace + session temp writable. Network: shared / unfiltered. Keyring: Secret Service proxied."
        } else {
            "Filesystem: workspace + session temp writable. Network: shared / unfiltered."
        }
    }

    pub fn network_line(&self) -> &'static str {
        "Network: shared / unfiltered"
    }

    pub fn writable_summary(&self) -> String {
        match self.writable_paths.len() {
            0 => "—".to_string(),
            1 => "workspace".to_string(),
            2 => "workspace + tmp".to_string(),
            n => format!("workspace + tmp + {}x", n - 2),
        }
    }
}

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

fn card(title: &str, color: Color) -> Block<'static> {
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
    title: &str,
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
            Span::styled(title.to_string(), theme::muted()),
        ])),
        header,
    );
    inner
}

/// The telemetry hairline follows the budget closest to its limit: the context
/// window (purple) or the active agent's turn cap (cyan, amber, then red).
fn telemetry_accent(info: &TrustInfo) -> Color {
    let context = info.telemetry.context_fraction();
    let turns = info.telemetry.turns_fraction();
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

/// Desired face height for a rail inner height. Kept separate so the size
/// policy is testable.
fn desired_face_height(height: u16) -> u16 {
    match rail_size(height) {
        RailSize::Compact => 6,
        RailSize::Mid => 8,
        RailSize::Tall => 14,
    }
}

/// Reserves at least three rows for posture and five for telemetry. On a rail
/// too short for the desired face, the face shrinks rather than starving the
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
/// given height, how tall the face is, the telemetry layout class, the wrapped
/// or compact provenance content, and the exact rectangle of every section.
/// The text renderer and the shell's pixel-chrome hints both consume this plan.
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

    // Face: the portrait is the rail's identity, so every size class reserves
    // a generous height. Posture and telemetry are the rail's core, so on rails
    // too short to fit that face alongside them the face gives way first
    // instead of pushing telemetry off the rail.
    let face_height = face_height_for(height);
    if remaining.height > 0 && face_height > 0 {
        let face = take(&mut remaining, face_height);
        plan.face = Some(face);
        if size == RailSize::Tall {
            gap(&mut remaining);
        }
    }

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
        RailSize::Compact => 5,
        // Wide rails render the six-line side-by-side layout (8 rows with
        // card chrome); narrow tall rails keep the stacked layout, whose
        // cache line needs the extra row.
        RailSize::Tall if remaining.width >= 38 => 8,
        RailSize::Tall => 9,
        RailSize::Mid => 5,
    };
    if remaining.height >= 3 {
        let area = take(&mut remaining, metrics_height);
        let inner_width = area.width.saturating_sub(2);
        let inner_height = area.height.saturating_sub(2);
        plan.telemetry_layout = if inner_height >= 6 && inner_width >= 38 {
            TelemetryLayout::Wide
        } else if inner_height >= 7 {
            TelemetryLayout::Full
        } else if inner_height >= 5 {
            TelemetryLayout::Compact
        } else {
            TelemetryLayout::Tiny
        };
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
    let inner_width = remaining.width.saturating_sub(2).max(1);
    let session_id = info.telemetry.session_id.clone();
    let temp = info.telemetry.session_dir.display().to_string();
    let full_provenance = ProvenanceLayout {
        compact: false,
        guid_lines: wrap_text(&session_id, inner_width),
        temp_lines: wrap_text(&temp, inner_width),
    };
    let compact_provenance = ProvenanceLayout {
        compact: true,
        guid_lines: vec![ellipsize(&session_id, inner_width)],
        temp_lines: vec![ellipsize(&temp, inner_width)],
    };
    let full_height = full_provenance.height();
    let selected_provenance = if remaining.height > full_height {
        Some(full_provenance)
    } else if remaining.height >= COMPACT_PROVENANCE_HEIGHT {
        Some(compact_provenance)
    } else if remaining.height >= full_height {
        Some(full_provenance)
    } else {
        None
    };
    if let Some(provenance) = selected_provenance {
        let provenance_height = provenance.height();
        if remaining.height > provenance_height {
            gap(&mut remaining);
        }
        let area = take(&mut remaining, provenance_height);
        plan.cards.push(RailCard {
            key: KEY_PROVENANCE,
            rect: area,
            accent: accent(provenance_accent(info.is_sandboxed())),
        });
        plan.provenance = Some(provenance);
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

    // Skills last: useful, but the first card to drop when the face uses the
    // room.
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
        render_metrics(frame, area, info, plan.telemetry_layout, pixel_chrome);
    }
    let mut copies = Vec::new();
    if let (Some(area), Some(provenance)) = (plan.card(KEY_PROVENANCE), plan.provenance.as_ref()) {
        copies = render_provenance(
            frame,
            area,
            info,
            highlighted_copy,
            provenance,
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

fn model_name_line(info: &TrustInfo) -> Line<'static> {
    Line::from(vec![
        Span::styled("Model  ", theme::muted()),
        Span::styled(info.telemetry.model.clone(), theme::accent_bold()),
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

fn context_free_text(info: &TrustInfo) -> Option<String> {
    info.telemetry
        .context_left_line()
        .map(|left| format!("{left} free"))
}

fn context_summary(info: &TrustInfo) -> String {
    info.telemetry.context_summary_line()
}

fn turns_left_text(info: &TrustInfo) -> String {
    format!("{} left", info.telemetry.turns_left())
}

fn model_left(info: &TrustInfo) -> Vec<Span<'static>> {
    vec![
        Span::styled("Model  ", theme::muted()),
        Span::styled(info.telemetry.model.clone(), theme::accent_bold()),
    ]
}

fn model_rail_line(info: &TrustInfo, width: u16) -> Line<'static> {
    edge_line(model_left(info), Vec::new(), width)
}

fn cache_chip(info: &TrustInfo) -> Option<Vec<Span<'static>>> {
    info.telemetry.cache_hit_percent().map(|percent| {
        vec![
            Span::styled("cache ", theme::muted()),
            Span::styled(format!("{percent:.0}%"), theme::accent()),
        ]
    })
}

fn cost_chip(info: &TrustInfo) -> Option<Vec<Span<'static>>> {
    (info.telemetry.model_cost > 0.0).then(|| {
        vec![
            Span::styled("cost ", theme::muted()),
            Span::styled(
                format!("${:.2}", info.telemetry.model_cost),
                theme::accent(),
            ),
        ]
    })
}

fn cache_line(info: &TrustInfo, width: u16) -> Line<'static> {
    edge_line(cache_chip(info).unwrap_or_default(), Vec::new(), width)
}

fn session_token_groups(info: &TrustInfo) -> Vec<Vec<Span<'static>>> {
    let mut groups = vec![
        vec![
            Span::styled("total in ", theme::muted()),
            Span::styled(info.telemetry.tokens_in_line(), theme::accent()),
        ],
        vec![
            Span::styled("out ", theme::muted()),
            Span::styled(info.telemetry.tokens_out_line(), theme::accent()),
        ],
    ];
    groups.extend(cache_chip(info));
    groups.extend(cost_chip(info));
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
    let context_fraction = info.telemetry.context_fraction();
    let turn_fraction = info.telemetry.turns_fraction();
    let context_color = context_color(context_fraction);
    let turns_color = turns_color(turn_fraction);
    let turns_summary = turns_left_text(info);
    let mut lines = vec![
        model_name_line(info),
        dual_text_line(
            "CONTEXT".to_string(),
            gauge_style(context_color),
            "TURNS".to_string(),
            gauge_style(turns_color),
            width,
        ),
        dual_text_line(
            info.telemetry.context_ratio_line(),
            theme::text(),
            info.telemetry.turns_ratio(),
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
    ];
    lines.push(packed_line(&session_token_groups(info), width));
    lines
}

/// Stacked gauges for tall-but-narrow rails.
fn layout_full(info: &TrustInfo, width: u16) -> Vec<Line<'static>> {
    let context_fraction = info.telemetry.context_fraction();
    let turn_fraction = info.telemetry.turns_fraction();
    let context_color = context_color(context_fraction);
    let turns_color = turns_color(turn_fraction);
    let turns_header = format!(
        "{} · {}",
        info.telemetry.turns_ratio(),
        turns_left_text(info)
    );
    let mut lines = vec![
        model_rail_line(info, width),
        gauge_header(
            "CONTEXT",
            &info.telemetry.context_percent_line(),
            width,
            context_color,
        ),
        edge_line(
            vec![Span::styled(
                info.telemetry.context_ratio_line(),
                theme::text(),
            )],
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
    ];
    if info.telemetry.cache_hit_percent().is_some() {
        lines.push(cache_line(info, width));
    }
    lines
}

fn layout_compact(info: &TrustInfo, width: u16) -> Vec<Line<'static>> {
    let context_fraction = info.telemetry.context_fraction();
    let turn_fraction = info.telemetry.turns_fraction();
    let context_color = context_color(context_fraction);
    let turns_color = turns_color(turn_fraction);
    let turns_header = format!(
        "{} · {}",
        info.telemetry.turns_ratio(),
        turns_left_text(info)
    );
    let mut lines = vec![
        model_rail_line(info, width),
        gauge_header(
            "CONTEXT",
            &info.telemetry.context_percent_line(),
            width,
            context_color,
        ),
        bar_line(context_fraction, width, context_color),
        edge_line(
            vec![Span::styled("TURNS", gauge_style(turns_color))],
            vec![Span::styled(turns_header, theme::muted())],
            width,
        ),
        bar_line(turn_fraction, width, turns_color),
    ];
    if info.telemetry.cache_hit_percent().is_some() {
        lines.push(cache_line(info, width));
    }
    lines
}

/// Inline meters for the shortest rails.
fn layout_tiny(info: &TrustInfo, width: u16) -> Vec<Line<'static>> {
    let context_fraction = info.telemetry.context_fraction();
    let turn_fraction = info.telemetry.turns_fraction();
    let context_color = context_color(context_fraction);
    let turns_color = turns_color(turn_fraction);
    let left = model_left(info);
    let right = cache_chip(info).unwrap_or_default();
    let mut lines = vec![edge_line(left, right, width)];
    let context_value = if info.telemetry.context_usage_percent().is_some() && width >= 34 {
        info.telemetry.context_summary_line()
    } else {
        info.telemetry.context_percent_line()
    };
    lines.push(compact_metric_line(
        "Ctx",
        &context_value,
        context_fraction,
        width,
        context_color,
    ));
    let turns_value = info.telemetry.compact_turns_line();
    lines.push(compact_metric_line(
        "Turns",
        &turns_value,
        turn_fraction,
        width,
        turns_color,
    ));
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

fn render_metrics(
    frame: &mut Frame<'_>,
    area: Rect,
    info: &TrustInfo,
    layout: TelemetryLayout,
    pixel_chrome: bool,
) {
    if area.height < 3 {
        return;
    }
    let title = if info.agent_name.trim().is_empty() {
        "TELEMETRY".to_string()
    } else {
        format!("TELEMETRY · {}", info.agent_name)
    };
    let inner = section_header(frame, area, &title, telemetry_accent(info), pixel_chrome);

    let width = inner.width;
    let lines = match layout {
        TelemetryLayout::Wide => layout_wide(info, width),
        TelemetryLayout::Full => layout_full(info, width),
        TelemetryLayout::Compact => layout_compact(info, width),
        TelemetryLayout::Tiny => layout_tiny(info, width),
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

fn render_provenance(
    frame: &mut Frame<'_>,
    area: Rect,
    info: &TrustInfo,
    focused: Option<CopyField>,
    layout: &ProvenanceLayout,
    pixel_chrome: bool,
) -> Vec<CopyHitbox> {
    if area.height < 3 {
        return Vec::new();
    }
    let color = provenance_accent(info.is_sandboxed());
    let inner = section_header(frame, area, "SESSION", color, pixel_chrome);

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
    for chunk in &layout.guid_lines {
        lines.push(Line::from(Span::styled(chunk.clone(), theme::text())));
        templates.push(None);
    }

    let (temp_label, temp_template) = copy_row("Temp Path", CopyField::SessionTemp, width, focused);
    lines.push(temp_label);
    templates.push(temp_template);
    for chunk in &layout.temp_lines {
        lines.push(Line::from(Span::styled(chunk.clone(), theme::text())));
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
    if info.telemetry.skills.is_empty() {
        lines.push(Line::from(Span::styled(
            "— none this session",
            theme::muted(),
        )));
    } else {
        for (name, source) in &info.telemetry.skills {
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
    use super::super::tab_session::{record_skill, source_marker};
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::Terminal;
    use std::time::Duration;

    fn info(posture: &str) -> TrustInfo {
        TrustInfo {
            agent_name: "main".to_string(),
            posture: posture.to_string(),
            ssh_forwarding: false,
            keyring_forwarding: false,
            workspace: PathBuf::from("/work"),
            git_branch: "main".to_string(),
            instructions: Vec::new(),
            writable_paths: vec![PathBuf::from("/work"), PathBuf::from("/tmp/brokk/018f0a2c")],
            telemetry: TabTelemetry {
                model: "gpt-5".to_string(),
                context_window: 200_000,
                context_used: 0,
                tokens_in: 0,
                tokens_out: 0,
                last_turn_input_tokens: None,
                last_turn_output_tokens: None,
                cached_tokens: None,
                turns_used: 0,
                turn_cap: 250,
                usage_reported: false,
                elapsed: None,
                model_cost: 0.0,
                session_id: "018f0a2c-1234-7abc-9def-0123456789ab".to_string(),
                session_dir: PathBuf::from("/tmp/brokk/018f0a2c"),
                skills: Vec::new(),
            },
        }
    }

    fn populated() -> TrustInfo {
        let mut info = info("bubblewrap");
        info.workspace = PathBuf::from("/home/user/project");
        info.git_branch = "feat/trust-panel".to_string();
        info.telemetry.session_id = "0192c1c4-407a-7d91-a3e8-7c10f29bd401".to_string();
        info.telemetry.session_dir = PathBuf::from(
            "/home/user/.local/state/brokk/sessions/0192c1c4-407a-7d91-a3e8-7c10f29bd401",
        );
        info.writable_paths = vec![
            PathBuf::from("/home/user/project"),
            info.telemetry.session_dir.clone(),
            PathBuf::from("/var/cache/project"),
        ];
        info.telemetry.context_used = 55_100;
        info.telemetry.tokens_in = 48_200;
        info.telemetry.tokens_out = 8_200;
        info.telemetry.last_turn_input_tokens = Some(1_200);
        info.telemetry.last_turn_output_tokens = Some(240);
        info.telemetry.cached_tokens = Some(40_600);
        info.telemetry.turns_used = 14;
        info.telemetry.turn_cap = 50;
        info.instructions = vec![("AGENTS.md".to_string(), InstructionSource::Workspace, false)];
        info.telemetry.skills = vec![("deploy".to_string(), 'W'), ("review".to_string(), 'U')];
        info.telemetry.usage_reported = true;
        info.telemetry.elapsed = Some(Duration::from_secs(10));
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
    fn cost_chip_appears_only_with_known_pricing() {
        let mut info = info("bubblewrap");
        assert!(cost_chip(&info).is_none());

        info.telemetry.model_cost = 0.42;
        let chip = cost_chip(&info).expect("chip with a known cost");
        let text: String = chip.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, "cost $0.42");

        // The chip rides the existing token/cache rows only.
        let groups = session_token_groups(&info);
        assert!(groups.iter().any(|group| {
            group
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
                == "cost $0.42"
        }));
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
        assert_eq!(populated().posture_line(), "🛡 BUBBLEWRAP (isolated)");
        assert_eq!(forwarded.posture_line(), "🛡 BUBBLEWRAP + SSH AGENT");
        // The unsafe posture never claims forwarding.
        let mut unsafe_posture = info("unsafe");
        unsafe_posture.ssh_forwarding = false;
        assert!(unsafe_posture.posture_line().contains("UNSAFE"));
    }

    #[test]
    fn posture_line_names_keyring_forwarding_accurately_and_unsafe_never_claims_it() {
        let base = "Filesystem: workspace + session temp writable. Network: shared / unfiltered.";
        let mut ssh_only = populated();
        ssh_only.ssh_forwarding = true;
        assert_eq!(ssh_only.posture_description(), base);
        assert!(!ssh_only.posture_description().contains("Secret Service"));

        let mut keyring = populated();
        keyring.keyring_forwarding = true;
        assert_eq!(keyring.posture_line(), "🛡 BUBBLEWRAP + KEYRING");
        assert!(
            keyring.posture_line().contains("KEYRING") && !keyring.posture_line().contains("SSH"),
            "keyring-only posture must not claim SSH: {}",
            keyring.posture_line()
        );
        assert!(
            keyring.posture_description().contains("Secret Service"),
            "description should name the proxied Secret Service: {}",
            keyring.posture_description()
        );
        assert!(
            !keyring.posture_description().contains("SSH"),
            "keyring-only description must not mention SSH: {}",
            keyring.posture_description()
        );

        let mut both = populated();
        both.ssh_forwarding = true;
        both.keyring_forwarding = true;
        assert_eq!(both.posture_line(), "🛡 BUBBLEWRAP + SSH/KEYRING");
        assert!(both.posture_description().contains("Secret Service"));

        let mut unsafe_posture = info("unsafe");
        unsafe_posture.ssh_forwarding = true;
        unsafe_posture.keyring_forwarding = true;
        assert!(unsafe_posture.posture_line().contains("UNSAFE"));
        assert!(!unsafe_posture.posture_line().contains("KEYRING"));
        assert!(!unsafe_posture.posture_line().contains("SSH"));
        assert!(!unsafe_posture
            .posture_description()
            .contains("Secret Service"));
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
        assert!(!info.telemetry.has_usage());
        assert_eq!(info.telemetry.cache_line(), "—");
        assert_eq!(info.telemetry.tokens_in_line(), "—");
        assert_eq!(info.telemetry.tokens_out_line(), "—");
        assert_eq!(info.telemetry.context_usage_percent(), None);
        assert_eq!(info.telemetry.context_line(), "Context Window   — / 200.0k");
    }

    #[test]
    fn cache_math_reports_percent() {
        let mut info = info("bubblewrap");
        info.telemetry.tokens_in = 48_200;
        info.telemetry.tokens_out = 8_200;
        info.telemetry.cached_tokens = Some(40_600);
        info.telemetry.usage_reported = true;

        assert_eq!(info.telemetry.cache_line(), "84.2%");
        assert!((info.telemetry.cache_hit_percent().unwrap() - 84.232).abs() < 0.01);
        assert!(info.telemetry.cache_fraction() > 0.84 && info.telemetry.cache_fraction() < 0.85);
    }

    #[test]
    fn context_math_clamps_the_bar_but_keeps_the_real_percentage() {
        let mut info = info("bubblewrap");
        info.telemetry.usage_reported = true;
        info.telemetry.context_used = 25_000;
        assert_eq!(info.telemetry.context_percent(), 12.5);
        assert_eq!(info.telemetry.context_usage_percent(), Some(12.5));
        assert_eq!(info.telemetry.context_fraction(), 0.125);

        info.telemetry.context_used = 300_000;
        assert_eq!(info.telemetry.context_percent(), 150.0);
        assert_eq!(info.telemetry.context_fraction(), 1.0);
    }

    #[test]
    fn rail_omits_last_turn_usage() {
        let mut info = populated();
        info.telemetry.last_turn_input_tokens = Some(1_200);
        info.telemetry.last_turn_output_tokens = Some(240);
        let text = draw(&info, 120, 40);
        assert!(
            !text.contains("last in"),
            "the flaky last-turn row stays off the rail: {text}"
        );
        assert!(
            !text.contains("tok/s"),
            "misleading speed is absent: {text}"
        );
    }

    #[test]
    fn turns_progress_is_clamped() {
        let mut info = info("bubblewrap");
        info.telemetry.turns_used = 3;
        assert_eq!(info.telemetry.turns_line(), "Turns / Session Cap   3 / 250");
        assert!((info.telemetry.turns_fraction() - 0.012).abs() < 0.001);

        info.telemetry.turns_used = 500;
        assert_eq!(info.telemetry.turns_fraction(), 1.0);
    }

    #[test]
    fn skill_sources_normalize_to_user_or_workspace_markers() {
        assert_eq!(source_marker("workspace"), 'W');
        assert_eq!(source_marker("user"), 'U');
        assert_eq!(source_marker("W"), 'W');
        assert_eq!(source_marker("U"), 'U');

        let mut info = info("bubblewrap");
        record_skill(&mut info.telemetry.skills, "deploy", "user");
        record_skill(&mut info.telemetry.skills, "review", "workspace");
        record_skill(&mut info.telemetry.skills, "deploy", "workspace");
        assert_eq!(
            info.telemetry.skills,
            vec![("deploy".to_string(), 'W'), ("review".to_string(), 'W')]
        );
    }

    #[test]
    fn short_session_id_is_bounded_but_copy_uses_the_full_value() {
        let info = info("bubblewrap");
        assert_eq!(info.telemetry.short_session_id(), "018f0a2c");
        assert_eq!(
            info.copy_value(CopyField::SessionGuid),
            info.telemetry.session_id
        );
        assert_eq!(
            info.copy_value(CopyField::SessionTemp),
            info.telemetry.session_dir.display().to_string()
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
        assert_eq!(guid.value, info.telemetry.session_id);
        assert_eq!(temp.value, info.telemetry.session_dir.display().to_string());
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
        assert_eq!(keys, vec![KEY_POSTURE, KEY_TELEMETRY, KEY_INSTRUCTIONS]);
        assert!(rail.face.is_some());
        for card in &rail.cards {
            assert!(area.contains(card.rect.as_position()));
            assert!(card.rect.right() <= area.right());
            assert!(card.rect.bottom() <= area.bottom());
        }
    }

    #[test]
    fn plan_keeps_full_provenance_inside_a_compact_rail() {
        let area = Rect::new(0, 0, 40, 34);
        let rail = plan(area, &populated());
        let provenance = rail
            .cards
            .iter()
            .find(|card| card.key == KEY_PROVENANCE)
            .expect("mid rail keeps provenance");
        // The freed telemetry row lets the full wrapped layout fit here.
        assert_eq!(provenance.rect.height, 10);
        let layout = rail.provenance.as_ref().expect("planned provenance");
        assert!(!layout.compact);

        let tall = plan(Rect::new(0, 0, 40, 50), &populated());
        let tall_provenance = tall
            .cards
            .iter()
            .find(|card| card.key == KEY_PROVENANCE)
            .expect("tall rail keeps provenance");
        assert!(tall_provenance.rect.height >= provenance.rect.height);
        let tall_layout = tall.provenance.as_ref().expect("planned provenance");
        assert!(!tall_layout.compact);
    }

    #[test]
    fn plan_selects_the_telemetry_layout_from_the_planned_card_geometry() {
        let wide = plan(Rect::new(0, 0, 60, 50), &populated());
        assert_eq!(wide.telemetry_layout, TelemetryLayout::Wide);

        let full = plan(Rect::new(0, 0, 39, 50), &populated());
        assert_eq!(full.telemetry_layout, TelemetryLayout::Full);

        // Inner card width is 36 (<38), so the wide rule misses even though
        // the card is six content rows tall; compact takes over.
        let compact = plan(Rect::new(0, 0, 40, 50), &populated());
        assert_eq!(compact.telemetry_layout, TelemetryLayout::Compact);

        let tiny = plan(Rect::new(0, 0, 80, 20), &populated());
        assert_eq!(tiny.telemetry_layout, TelemetryLayout::Tiny);
    }

    #[test]
    fn plan_full_provenance_reconstructs_the_values_and_matches_card_height() {
        let info = populated();
        let rail = plan(Rect::new(0, 0, 40, 50), &info);
        let layout = rail.provenance.as_ref().expect("planned provenance");
        assert!(!layout.compact);
        assert_eq!(layout.guid_lines.concat(), info.telemetry.session_id);
        assert_eq!(
            layout.temp_lines.concat(),
            info.telemetry.session_dir.display().to_string()
        );
        let card = rail
            .cards
            .iter()
            .find(|card| card.key == KEY_PROVENANCE)
            .expect("provenance card");
        assert_eq!(card.rect.height, layout.height());
    }

    #[test]
    fn plan_compact_provenance_ellipsizes_to_one_line_each() {
        let info = populated();
        let rail = plan(Rect::new(0, 0, 20, 30), &info);
        let layout = rail.provenance.as_ref().expect("planned provenance");
        assert!(layout.compact);
        assert_eq!(layout.guid_lines.len(), 1);
        assert_eq!(layout.temp_lines.len(), 1);
        assert_eq!(layout.height(), 8);
        let card = rail
            .cards
            .iter()
            .find(|card| card.key == KEY_PROVENANCE)
            .expect("provenance card");
        assert_eq!(card.rect.height, 8);
        assert_eq!(card.rect.height, layout.height());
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
        assert!(
            text.contains("cache 84%"),
            "cache chip stays visible: {text}"
        );
        assert!(text.contains("Ctx"), "context meter stays visible: {text}");
        assert!(text.contains("Turns"), "turn meter stays visible: {text}");
    }

    #[test]
    fn compact_telemetry_keeps_large_token_values_unclipped() {
        let mut info = populated();
        info.telemetry.context_used = 199_800;
        info.telemetry.tokens_in = 250_000;
        info.telemetry.tokens_out = 50_000;
        let text = draw(&info, 80, 24);
        assert!(
            !text.contains("250.0") && !text.contains("total in"),
            "narrow rails drop the totals row instead of truncating values: {text}"
        );
    }

    #[test]
    fn budget_helpers_expose_headroom_and_rates() {
        let mut sample = populated();
        sample.telemetry.context_used = 55_100;
        assert_eq!(
            sample.telemetry.context_left_line().as_deref(),
            Some("144.9k")
        );
        assert_eq!(sample.telemetry.turns_left(), 36);
        let empty = info("bubblewrap");
        assert_eq!(empty.telemetry.context_left_line(), None);
        assert_eq!(empty.telemetry.turns_left(), 250);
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
                && pixel.contains("SESSION")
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
    fn rail_plan_uses_tab_telemetry_scenarios_without_rendering() {
        let area = Rect::new(0, 0, 60, 40);
        let zero = info("bubblewrap");
        assert!(!zero.telemetry.has_usage());
        assert_eq!(zero.telemetry.tokens_in_line(), "—");
        assert_eq!(zero.telemetry.cache_line(), "—");
        assert_eq!(zero.telemetry.context_percent_line(), "—");
        assert_eq!(zero.telemetry.elapsed_line(), "—");
        let rail = plan(area, &zero);
        let zero_accent = rail
            .cards
            .iter()
            .find(|card| card.key == KEY_TELEMETRY)
            .expect("telemetry card")
            .accent;

        let mut info = info("bubblewrap");
        info.telemetry.usage_reported = true;
        info.telemetry.tokens_in = 1_000;
        info.telemetry.tokens_out = 200;
        info.telemetry.cached_tokens = Some(250);
        info.telemetry.context_used = 1_200;
        info.telemetry.turns_used = 4;
        info.telemetry.turn_cap = 50;
        info.telemetry.elapsed = Some(Duration::from_secs(2));
        assert_eq!(info.telemetry.cache_line(), "25.0%");
        assert_eq!(info.telemetry.context_percent_line(), "0.6%");
        assert_eq!(info.telemetry.elapsed_line(), "2.0s");
        let rail = plan(area, &info);
        let telemetry_card = rail
            .cards
            .iter()
            .find(|card| card.key == KEY_TELEMETRY)
            .expect("telemetry card");
        assert_ne!(
            telemetry_card.accent, zero_accent,
            "active turn telemetry drives the rail accent"
        );

        // Compaction spend changes totals but not the task context gauge.
        info.telemetry.tokens_in = 1_600;
        info.telemetry.tokens_out = 240;
        info.telemetry.cached_tokens = Some(150);
        assert_eq!(info.telemetry.context_percent_line(), "0.6%");
        assert_eq!(info.telemetry.cache_line(), "9.4%");
        let rail = plan(area, &info);
        assert!(rail.cards.iter().any(|card| card.key == KEY_TELEMETRY));

        info.telemetry.context_used = 180_000;
        let rail = plan(area, &info);
        let telemetry_card = rail
            .cards
            .iter()
            .find(|card| card.key == KEY_TELEMETRY)
            .expect("telemetry card");
        assert_ne!(
            telemetry_card.accent,
            Rgba::from_color(theme::CONTEXT).unwrap(),
            "near-limit context telemetry changes the rail accent"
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

    fn keyring_forwarding_populated() -> TrustInfo {
        let mut info = populated();
        info.keyring_forwarding = true;
        info
    }

    fn keyring_and_ssh_forwarding_populated() -> TrustInfo {
        let mut info = populated();
        info.ssh_forwarding = true;
        info.keyring_forwarding = true;
        info
    }

    #[test]
    fn rail_snapshot_80x24_populated_keyring_forwarding() {
        insta::assert_snapshot!(
            "rail_80x24_populated_keyring_forwarding",
            draw(&keyring_forwarding_populated(), 80, 24)
        );
    }

    #[test]
    fn rail_snapshot_120x40_populated_keyring_forwarding() {
        insta::assert_snapshot!(
            "rail_120x40_populated_keyring_forwarding",
            draw(&keyring_forwarding_populated(), 120, 40)
        );
    }

    #[test]
    fn rail_snapshot_80x24_populated_keyring_and_ssh_forwarding() {
        insta::assert_snapshot!(
            "rail_80x24_populated_keyring_and_ssh_forwarding",
            draw(&keyring_and_ssh_forwarding_populated(), 80, 24)
        );
    }

    #[test]
    fn rail_snapshot_120x40_populated_keyring_and_ssh_forwarding() {
        insta::assert_snapshot!(
            "rail_120x40_populated_keyring_and_ssh_forwarding",
            draw(&keyring_and_ssh_forwarding_populated(), 120, 40)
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
