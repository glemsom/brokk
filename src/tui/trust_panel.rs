//! Right-rail trust panel: telemetry, posture, provenance, instructions, MCP servers, skills, face.
//! Contract: `docs/architecture/tui.md` — tui/trust panel; `docs/architecture/visual-contract.md` (visual contract).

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
use crate::ctl::{ControlPlanePosture, Method, PeerOrigin};
use crate::git_hooks::GitHookWarning;
use crate::instructions::{InstructionSet, InstructionSource};
use crate::mcp::catalog::{one_line, truncate_chars, MAX_REASON_CHARS};
use crate::mcp::{McpAvailability, McpProvenance, McpTrustEntry};
use crate::sandbox::SshKeyHidingWarning;

/// Stable chrome keys for the trust-rail sections, in reading order.
pub const KEY_POSTURE: &str = "rail:posture";
pub const KEY_SSH_WARNING: &str = "rail:ssh_warning";
pub const KEY_GIT_HOOK_WARNING: &str = "rail:git_hook_warning";
pub const KEY_CONTROL: &str = "rail:control";
pub const KEY_TELEMETRY: &str = "rail:telemetry";
pub const KEY_PROVENANCE: &str = "rail:provenance";
pub const KEY_INSTRUCTIONS: &str = "rail:instructions";
pub const KEY_MCP: &str = "rail:mcp";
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
        let content = 1 + self.guid_lines.len() + 1 + self.temp_lines.len();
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

/// Control-plane card accent: neutral for host callers, warning for
/// sandbox-originated or unclassified peers.
fn control_plane_accent(info: &TrustInfo) -> Option<Color> {
    let last = info.control_plane.last.as_ref()?;
    Some(match last.identity.origin {
        PeerOrigin::Host => theme::ACCENT_DIM,
        PeerOrigin::Sandbox | PeerOrigin::Unknown => theme::WARN,
    })
}

/// MCP card accent: amber when any server is untrusted or unavailable, a
/// muted accent while a newly resolved server has not been probed, and green
/// when every configured server is a trusted available user server.
fn mcp_accent(info: &TrustInfo) -> Color {
    let untrusted_or_unavailable = info.mcp_servers.iter().any(|server| {
        server.provenance == McpProvenance::Workspace
            || matches!(server.availability, McpAvailability::Unavailable(_))
    });
    if untrusted_or_unavailable {
        theme::WARN
    } else if info
        .mcp_servers
        .iter()
        .any(|server| matches!(server.availability, McpAvailability::Unknown))
    {
        theme::ACCENT_DIM
    } else {
        theme::HEALTHY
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
    /// running [`crate::sandbox::Sandbox`] on each read, so the rail cannot
    /// disagree with bwrap's argv.
    pub ssh_forwarding: bool,
    /// Whether the live sandbox exposes the scoped host keyring proxy.
    pub keyring_forwarding: bool,
    /// Whether the live sandbox keeps the host network namespace. Derived from
    /// the running [`crate::sandbox::Sandbox`] on each read, so the rail cannot
    /// claim unfiltered egress once the network setting is off.
    pub network_shared: bool,
    /// Why requested SSH key hiding was bypassed for the live sandbox.
    pub ssh_key_warning: Option<SshKeyHidingWarning>,
    /// Hook-machinery change observed during a sandboxed command.
    pub git_hook_warning: Option<GitHookWarning>,
    /// Git branch, or `—` when unavailable. Only the top bar's workspace chip
    /// shows it; the SESSION card carries session facts alone.
    pub git_branch: String,
    /// `AGENTS.md` files loaded for this session:
    /// `(file name, source, truncated)`.
    pub instructions: Vec<(String, InstructionSource, bool)>,
    /// Configured/active MCP servers with provenance, last-probed
    /// availability, and shadowed-workspace markers. Empty hides the card.
    pub mcp_servers: Vec<McpTrustEntry>,
    /// Writable paths in effect for the sandbox (workspace, scratch, extras).
    pub writable_paths: Vec<PathBuf>,
    /// Active-tab telemetry, provenance, and invoked skills.
    pub telemetry: TabTelemetry,
    /// Latest accepted control-plane caller; empty hides the card.
    pub control_plane: ControlPlanePosture,
}

impl TrustInfo {
    pub fn copy_value(&self, field: CopyField) -> String {
        match field {
            CopyField::SessionGuid => self.telemetry.session_id.clone(),
            CopyField::SessionTemp => self.telemetry.session_dir.display().to_string(),
        }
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
    pub fn posture_description(&self) -> String {
        let network = self.network_line();
        if !self.is_sandboxed() {
            return format!(
                "bash runs with your privileges and full filesystem access. {network}."
            );
        }
        let keyring = if self.keyring_forwarding {
            " Keyring: Secret Service proxied."
        } else {
            ""
        };
        format!("Filesystem: workspace + /tmp scratch writable. {network}.{keyring}")
    }

    /// The rail's network sentence. `shared / unfiltered` is the claim the
    /// sandbox makes only while `--share-net` is passed; with the network
    /// setting off the namespace has no route and saying otherwise would be a
    /// false assurance to a user reading the rail.
    pub fn network_line(&self) -> String {
        if self.network_shared {
            "Network: shared / unfiltered".to_string()
        } else {
            "Network: off / no route".to_string()
        }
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
        RailSize::Compact => 5,
        RailSize::Mid => 7,
        RailSize::Tall => 13,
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

    // SSH key-hiding bypass warning: surfaced above telemetry because it is a
    // security regression, but sized to its wrapped text and dropped only when
    // the rail has no room left.
    if info.ssh_key_warning.is_some() {
        let inner_width = remaining.width.saturating_sub(2).max(1);
        let content_lines = ssh_warning_lines(info, inner_width).len().max(1) as u16;
        let desired_height = content_lines.saturating_add(2);
        let gap_after = u16::from(!compact);
        let available = remaining.height.saturating_sub(gap_after);
        if available >= 3 {
            let height = desired_height.min(available);
            let area = take(&mut remaining, height);
            plan.cards.push(RailCard {
                key: KEY_SSH_WARNING,
                rect: area,
                accent: accent(theme::WARN),
            });
            if !compact {
                gap(&mut remaining);
            }
        }
    }

    // Git hook-machinery change warning: same priority and sizing as the SSH
    // warning above telemetry.
    if info.git_hook_warning.is_some() {
        let inner_width = remaining.width.saturating_sub(2).max(1);
        let content_lines = git_hook_warning_lines(info, inner_width).len().max(1) as u16;
        let desired_height = content_lines.saturating_add(2);
        let gap_after = u16::from(!compact);
        let available = remaining.height.saturating_sub(gap_after);
        if available >= 3 {
            let height = desired_height.min(available);
            let area = take(&mut remaining, height);
            plan.cards.push(RailCard {
                key: KEY_GIT_HOOK_WARNING,
                rect: area,
                accent: accent(theme::WARN),
            });
            if !compact {
                gap(&mut remaining);
            }
        }
    }

    // Control-plane caller posture: shown once any caller has been recorded so
    // empty/observed fixtures do not churn the rail until there is something to
    // report. Sized to its content and dropped only when no room remains.
    if info.control_plane.last.is_some() {
        let inner_width = remaining.width.saturating_sub(2).max(1);
        let content_lines = control_plane_lines(info, inner_width).len().max(1) as u16;
        let desired_height = content_lines.saturating_add(2);
        let gap_after = u16::from(!compact);
        let available = remaining.height.saturating_sub(gap_after);
        if available >= 3 {
            let height = desired_height.min(available);
            let area = take(&mut remaining, height);
            plan.cards.push(RailCard {
                key: KEY_CONTROL,
                rect: area,
                accent: accent(control_plane_accent(info).unwrap_or(theme::ACCENT_DIM)),
            });
            if !compact {
                gap(&mut remaining);
            }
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
    const COMPACT_PROVENANCE_HEIGHT: u16 = 6;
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
    // Sized to the rows it renders — one per loaded file, capped at three —
    // plus the card's own chrome, so a rail holding a single AGENTS.md keeps
    // one content row instead of two empty ones. A rail too short for that
    // still shows the three-row minimum, dropping the card only as a last
    // resort.
    const MIN_INSTRUCTIONS_HEIGHT: u16 = 3;
    const MAX_INSTRUCTION_ROWS: u16 = 3;
    let gap_rows = u16::from(remaining.height > 0);
    let rows = (info.instructions.len().max(1) as u16).min(MAX_INSTRUCTION_ROWS);
    let wanted = rows + 2;
    let instructions_height = if remaining.height >= wanted + gap_rows {
        wanted
    } else {
        MIN_INSTRUCTIONS_HEIGHT
    };
    let needed = instructions_height + gap_rows;
    if remaining.height >= needed {
        gap(&mut remaining);
        let area = take(&mut remaining, instructions_height);
        plan.cards.push(RailCard {
            key: KEY_INSTRUCTIONS,
            rect: area,
            accent: accent(theme::WARN),
        });
    }

    // MCP servers: host capabilities visible beside posture. The card only
    // exists when servers are configured, sizes to its wrapped rows, and
    // gives way to skills last so a short rail still shows grants above
    // invocation history.
    if !info.mcp_servers.is_empty() {
        let inner_width = remaining.width.saturating_sub(2).max(1);
        let content_lines = mcp_lines(info, inner_width).len().max(1) as u16;
        let desired_height = content_lines.saturating_add(2);
        let available_after_gap = remaining
            .height
            .saturating_sub(u16::from(remaining.height > 0));
        if available_after_gap >= 3 {
            let height = desired_height.min(available_after_gap);
            gap(&mut remaining);
            let area = take(&mut remaining, height);
            plan.cards.push(RailCard {
                key: KEY_MCP,
                rect: area,
                accent: accent(mcp_accent(info)),
            });
        }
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
    if let Some(area) = plan.card(KEY_SSH_WARNING) {
        render_ssh_warning(frame, area, info, pixel_chrome);
    }
    if let Some(area) = plan.card(KEY_GIT_HOOK_WARNING) {
        render_git_hook_warning(frame, area, info, pixel_chrome);
    }
    if let Some(area) = plan.card(KEY_CONTROL) {
        render_control_plane(frame, area, info, pixel_chrome);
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
    if let Some(area) = plan.card(KEY_MCP) {
        render_mcp(frame, area, info, pixel_chrome);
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

fn warning_lines(text: &str, width: u16) -> Vec<Line<'static>> {
    let words = text
        .split_whitespace()
        .enumerate()
        .map(|(index, word)| StyledWord {
            text: if index == 0 {
                format!("⚠ {word}")
            } else {
                word.to_string()
            },
            style: if index == 0 {
                theme::warn().add_modifier(Modifier::BOLD)
            } else {
                theme::warn()
            },
        })
        .collect::<Vec<_>>();
    wrap_styled_words(&words, width, 2)
}

fn ssh_warning_lines(info: &TrustInfo, width: u16) -> Vec<Line<'static>> {
    let Some(warning) = &info.ssh_key_warning else {
        return Vec::new();
    };
    warning_lines(&warning.to_string(), width)
}

fn git_hook_warning_lines(info: &TrustInfo, width: u16) -> Vec<Line<'static>> {
    let Some(warning) = &info.git_hook_warning else {
        return Vec::new();
    };
    warning_lines(&warning.to_string(), width)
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

fn render_ssh_warning(frame: &mut Frame<'_>, area: Rect, info: &TrustInfo, pixel_chrome: bool) {
    if area.height < 3 {
        return;
    }
    let inner = section_header(frame, area, "SSH KEY WARNING", theme::WARN, pixel_chrome);
    let lines = ssh_warning_lines(info, inner.width);
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::PANEL)),
        inner,
    );
}

fn render_git_hook_warning(
    frame: &mut Frame<'_>,
    area: Rect,
    info: &TrustInfo,
    pixel_chrome: bool,
) {
    if area.height < 3 {
        return;
    }
    let inner = section_header(frame, area, "GIT HOOK WARNING", theme::WARN, pixel_chrome);
    let lines = git_hook_warning_lines(info, inner.width);
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::PANEL)),
        inner,
    );
}

fn control_plane_lines(info: &TrustInfo, width: u16) -> Vec<Line<'static>> {
    let Some(last) = &info.control_plane.last else {
        return Vec::new();
    };
    let color = control_plane_accent(info).unwrap_or(theme::ACCENT_DIM);
    let origin_style = Style::default().fg(color).add_modifier(Modifier::BOLD);
    let method = last.method.map(Method::name).unwrap_or("—");
    let mut parts = Vec::new();
    if info.control_plane.sandbox_calls > 0 {
        parts.push(format!("sandbox {}", info.control_plane.sandbox_calls));
    }
    if info.control_plane.unknown_calls > 0 {
        parts.push(format!("unknown {}", info.control_plane.unknown_calls));
    }
    if info.control_plane.host_calls > 0 {
        parts.push(format!("host {}", info.control_plane.host_calls));
    }
    let counts = if parts.is_empty() {
        "—".to_string()
    } else {
        parts.join(" · ")
    };
    vec![
        Line::from(vec![
            Span::styled("Caller  ", theme::muted()),
            Span::styled(last.identity.origin.label().to_string(), origin_style),
        ]),
        Line::from(vec![
            Span::styled("Method  ", theme::muted()),
            Span::styled(
                ellipsize(method, width.saturating_sub(8).max(1)),
                theme::text(),
            ),
        ]),
        Line::from(vec![
            Span::styled("Calls   ", theme::muted()),
            Span::styled(
                ellipsize(&counts, width.saturating_sub(8).max(1)),
                theme::text(),
            ),
        ]),
    ]
}

fn render_control_plane(frame: &mut Frame<'_>, area: Rect, info: &TrustInfo, pixel_chrome: bool) {
    if area.height < 3 {
        return;
    }
    let color = control_plane_accent(info).unwrap_or(theme::ACCENT_DIM);
    let inner = section_header(frame, area, "CONTROL PLANE", color, pixel_chrome);
    let lines = control_plane_lines(info, inner.width);
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::PANEL)),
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
                Span::styled(format!("[{}]", source.provenance().marker()), style),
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

#[derive(Clone)]
struct StyledWord {
    text: String,
    style: Style,
}

/// Wraps styled words at spaces, preserving each word's style. Continuation
/// rows are indented so wrapped provenance/status/reason text stays readable at
/// the narrow rail width.
fn wrap_styled_words(
    words: &[StyledWord],
    width: u16,
    continuation_indent: usize,
) -> Vec<Line<'static>> {
    let width = width.max(1) as usize;
    let indent = continuation_indent.min(width.saturating_sub(1));
    let mut lines = Vec::new();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    let mut has_word = false;
    for word in words {
        let word_width = word.text.width();
        if has_word && used + 1 + word_width > width {
            lines.push(Line::from(spans));
            spans = Vec::new();
            if indent > 0 {
                spans.push(Span::raw(" ".repeat(indent)));
            }
            used = indent;
            has_word = false;
        }
        if has_word {
            spans.push(Span::raw(" "));
            used += 1;
        }
        spans.push(Span::styled(word.text.clone(), word.style));
        used += word_width;
        has_word = true;
    }
    if !spans.is_empty() || lines.is_empty() {
        lines.push(Line::from(spans));
    }
    lines
}

/// Builds the MCP card's styled rows at a given inner width. The planner and
/// renderer share this so wrapping height and rendered content cannot drift.
fn mcp_lines(info: &TrustInfo, width: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for server in &info.mcp_servers {
        let workspace = server.provenance == McpProvenance::Workspace;
        let provenance_style = if workspace {
            theme::warn()
        } else {
            theme::healthy()
        };
        let mut words = vec![
            StyledWord {
                text: server.name.clone(),
                style: theme::text(),
            },
            StyledWord {
                text: format!("[{}]", server.provenance.provenance().marker()),
                style: provenance_style,
            },
        ];
        match &server.availability {
            McpAvailability::Available => words.push(StyledWord {
                text: "available".to_string(),
                style: if workspace {
                    theme::warn()
                } else {
                    theme::healthy()
                },
            }),
            McpAvailability::Unavailable(reason) => {
                words.push(StyledWord {
                    text: "unavailable".to_string(),
                    style: theme::warn(),
                });
                let normalized = one_line(reason);
                if !normalized.is_empty() {
                    let reason_text = truncate_chars(&normalized, MAX_REASON_CHARS);
                    words.push(StyledWord {
                        text: "—".to_string(),
                        style: theme::warn(),
                    });
                    for word in reason_text.split_whitespace() {
                        words.push(StyledWord {
                            text: word.to_string(),
                            style: theme::muted(),
                        });
                    }
                }
            }
            McpAvailability::Unknown => words.push(StyledWord {
                text: "unknown".to_string(),
                style: theme::muted(),
            }),
        }
        lines.extend(wrap_styled_words(&words, width, 2));
        if server.shadowed_workspace {
            let shadow_words = "↳ shadows workspace, untrusted entry"
                .split_whitespace()
                .map(|word| StyledWord {
                    text: word.to_string(),
                    style: if word == "↳" {
                        theme::warn()
                    } else {
                        theme::muted()
                    },
                })
                .collect::<Vec<_>>();
            lines.extend(wrap_styled_words(&shadow_words, width, 4));
        }
    }
    lines
}

fn render_mcp(frame: &mut Frame<'_>, area: Rect, info: &TrustInfo, pixel_chrome: bool) {
    if area.height < 3 {
        return;
    }
    let inner = section_header(frame, area, "MCP SERVERS", mcp_accent(info), pixel_chrome);
    let lines = mcp_lines(info, inner.width);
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
mod tests;
