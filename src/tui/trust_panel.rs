//! Right-rail trust panel: posture, telemetry, session provenance, and the
//! face image (ticket #4 shell; live values arrive with the agent loop and
//! settings tickets).

use std::path::{Path, PathBuf};

use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph, Wrap};
use ratatui::Frame;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::StatefulProtocol;
use ratatui_image::{Resize, StatefulImage};

use super::theme;
use crate::assets;

/// The values the trust panel can display without the agent/telemetry tickets.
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
}

impl TrustInfo {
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

    /// `used / window` for the context row.
    pub fn context_line(&self) -> String {
        format!(
            "Context Window   {} / {}",
            format_tokens(self.context_used),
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

    /// Cache hit percentage (`cached / input`), when reported.
    pub fn cache_hit_percent(&self) -> Option<f64> {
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

    /// `turns / cap`.
    pub fn turns_line(&self) -> String {
        format!(
            "Turns / Session Cap   {} / {}",
            self.turns_used, self.turn_cap
        )
    }

    /// A short session id for narrow rails.
    pub fn short_session_id(&self) -> &str {
        self.session_id.get(..8).unwrap_or(&self.session_id)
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

fn card(title: &'static str, color: ratatui::style::Color, focused: bool) -> Block<'static> {
    let border = if focused {
        theme::border_focused()
    } else {
        Style::default().fg(color)
    };
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border)
        .style(Style::default().bg(theme::PANEL))
        .title(Span::styled(
            format!(" {title} "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ))
}

fn take(area: &mut Rect, height: u16) -> Rect {
    let height = height.min(area.height);
    let out = Rect { height, ..*area };
    area.y = area.y.saturating_add(height + 1);
    area.height = area.height.saturating_sub(height + 1);
    out
}

/// Renders the trust rail into `area`.
pub fn render(frame: &mut Frame<'_>, area: Rect, info: &TrustInfo, face: &mut Option<Face>) {
    if area.width < 12 || area.height < 3 {
        return;
    }

    let outer = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border())
        .style(Style::default().bg(theme::BG))
        .title(Span::styled(" ⌐ TRUST & TELEMETRY ", theme::accent_bold()))
        .title_alignment(Alignment::Left);
    let inner = outer.inner(area);
    frame.render_widget(outer, area);

    let mut remaining = inner;
    let face_height = if remaining.height < 30 { 7 } else { 11 };
    let face_area = take(&mut remaining, face_height);
    render_face(frame, face_area, face);

    let posture_area = take(&mut remaining, 7);
    render_posture(frame, posture_area, info);

    let metrics_area = take(&mut remaining, 10);
    render_metrics(frame, metrics_area, info);

    let session_area = take(&mut remaining, 10);
    render_session(frame, session_area, info);

    if remaining.height >= 3 {
        render_skills(frame, take(&mut remaining, 5), info);
    }
}

fn render_face(frame: &mut Frame<'_>, area: Rect, face: &mut Option<Face>) {
    if area.height < 3 || area.width < 8 {
        return;
    }
    let block = card("FACE", theme::ACCENT_DIM, false);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let image_area = Rect {
        x: inner.x.saturating_add(1),
        y: inner.y.saturating_add(1),
        width: inner.width.saturating_sub(2),
        height: inner.height.saturating_sub(2),
    };
    match face {
        Some(face) if image_area.width > 2 && image_area.height > 2 => {
            frame.render_stateful_widget(
                StatefulImage::new().resize(Resize::Fit(None)),
                image_area,
                &mut face.protocol,
            );
        }
        _ => {
            let placeholder = Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled(
                    "◈  B R O K K  ◈",
                    Style::default()
                        .fg(theme::ACCENT)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled("graphics unavailable", theme::muted())),
            ])
            .alignment(Alignment::Center)
            .style(Style::default().bg(theme::PANEL));
            frame.render_widget(placeholder, inner);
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
    let block = card("SANDBOX POSTURE", color, false);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let line_style = Style::default().fg(color).add_modifier(Modifier::BOLD);
    let text = vec![
        Line::from(Span::styled(info.posture_line(), line_style)),
        Line::from(""),
        Line::from(Span::styled(info.posture_description(), theme::muted())),
    ];
    frame.render_widget(
        Paragraph::new(text)
            .style(Style::default().bg(theme::PANEL))
            .wrap(Wrap { trim: true }),
        inner,
    );
}

fn render_metrics(frame: &mut Frame<'_>, area: Rect, info: &TrustInfo) {
    if area.height < 3 {
        return;
    }
    let block = card("TELEMETRY", theme::ACCENT_DIM, false);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let bar_width = inner.width.saturating_sub(2) as usize;
    let turn_fraction = if info.turn_cap == 0 {
        0.0
    } else {
        (info.turns_used as f64 / info.turn_cap as f64).clamp(0.0, 1.0)
    };
    let turn_filled = ((bar_width.min(28) as f64) * turn_fraction).round() as usize;
    let context_filled =
        ((bar_width.min(28) as f64) * (info.context_percent() / 100.0)).round() as usize;
    let text = vec![
        Line::from(vec![
            Span::styled("Prompt Cache Hit   ", theme::muted()),
            Span::styled(info.cache_line(), theme::text()),
        ]),
        Line::from(Span::styled("▱".repeat(bar_width.min(28)), theme::BORDER)),
        Line::from(Span::styled(info.turns_line(), theme::muted())),
        Line::from(Span::styled("▰".repeat(turn_filled), theme::ACCENT)),
        Line::from(""),
        Line::from(vec![
            Span::styled("TOKENS IN  ", theme::muted()),
            Span::styled("TOKENS OUT", theme::muted()),
        ]),
        Line::from(vec![
            Span::styled(
                format!("{:<11}", format_token_count(info.tokens_in)),
                theme::text(),
            ),
            Span::styled(format_token_count(info.tokens_out), theme::text()),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(info.context_line(), theme::muted()),
            Span::styled(
                format!("  · {:.1}%", info.context_percent()),
                theme::context(),
            ),
        ]),
        Line::from(Span::styled(
            format!(
                "{}{}",
                "▰".repeat(context_filled),
                "▱".repeat(bar_width.min(28).saturating_sub(context_filled))
            ),
            theme::CONTEXT,
        )),
    ];
    frame.render_widget(
        Paragraph::new(text)
            .style(Style::default().bg(theme::PANEL))
            .wrap(Wrap { trim: true }),
        inner,
    );
}

fn render_session(frame: &mut Frame<'_>, area: Rect, info: &TrustInfo) {
    if area.height < 3 {
        return;
    }
    let block = card("SESSION & VCS PROVENANCE", theme::ACCENT_DIM, false);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let text = vec![
        Line::from(vec![
            Span::styled("Git Branch     ", theme::muted()),
            Span::styled(info.git_branch.clone(), theme::accent()),
        ]),
        Line::from(vec![
            Span::styled("Session GUID   ", theme::muted()),
            Span::styled(info.short_session_id().to_string(), theme::text()),
            Span::styled("   [copy]", theme::muted()),
        ]),
        Line::from(vec![
            Span::styled("Temp Path      ", theme::muted()),
            Span::styled(
                info.session_dir.display().to_string(),
                Style::default().fg(theme::TEXT),
            ),
            Span::styled("   [copy]", theme::muted()),
        ]),
        Line::from(vec![
            Span::styled("Workspace      ", theme::muted()),
            Span::styled(
                info.workspace.display().to_string(),
                Style::default().fg(theme::TEXT),
            ),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(text)
            .style(Style::default().bg(theme::PANEL))
            .wrap(Wrap { trim: true }),
        inner,
    );
}

fn render_skills(frame: &mut Frame<'_>, area: Rect, info: &TrustInfo) {
    if area.height < 3 {
        return;
    }
    let block = card("SKILLS INVOKED", theme::CONTEXT, false);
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
            lines.push(Line::from(vec![
                Span::styled(format!("{name} "), theme::text()),
                Span::styled(
                    format!("[{source}]"),
                    if *source == 'W' {
                        theme::warn()
                    } else {
                        theme::healthy()
                    },
                ),
            ]));
        }
    }
    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().bg(theme::PANEL))
            .wrap(Wrap { trim: true }),
        inner,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(posture: &str) -> TrustInfo {
        TrustInfo {
            model: "gpt-5".to_string(),
            posture: posture.to_string(),
            workspace: PathBuf::from("/work"),
            git_branch: "main".to_string(),
            session_id: "018f0a2c-1234-7abc-9def-0123456789ab".to_string(),
            session_dir: PathBuf::from("/tmp/brokk/018f"),
            context_window: 200_000,
            context_used: 0,
            tokens_in: 0,
            tokens_out: 0,
            cached_tokens: None,
            turns_used: 0,
            turn_cap: 250,
            skills: Vec::new(),
        }
    }

    #[test]
    fn posture_wording_never_claims_network_filtering() {
        for posture in ["bubblewrap", "unsafe"] {
            let text = info(posture).posture_description().to_lowercase();
            assert!(text.contains("shared / unfiltered"));
            assert!(!text.contains("network: filtered"));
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
    fn context_and_turns_lines_are_readable() {
        let info = info("bubblewrap");
        assert_eq!(info.context_line(), "Context Window   0 / 200.0k");
        assert_eq!(info.turns_line(), "Turns / Session Cap   0 / 250");
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(1_500_000), "1.5m");
    }

    #[test]
    fn live_telemetry_drives_cache_context_and_token_rows() {
        let mut info = info("bubblewrap");
        info.context_used = 25_000;
        info.tokens_in = 1_000;
        info.tokens_out = 400;
        info.cached_tokens = Some(250);
        info.turns_used = 3;

        assert_eq!(info.cache_line(), "25.0%");
        assert_eq!(info.context_percent(), 12.5);
        assert!(info.context_line().contains("25.0k / 200.0k"));
        assert_eq!(info.turns_line(), "Turns / Session Cap   3 / 250");
        assert_eq!(format_token_count(1_500), "1.5k");
    }

    #[test]
    fn missing_usage_renders_dashes_not_zeroes() {
        let info = info("bubblewrap");
        assert_eq!(info.cache_line(), "—");
        assert_eq!(info.cache_hit_percent(), None);
    }

    #[test]
    fn short_session_id_is_bounded() {
        assert_eq!(info("bubblewrap").short_session_id(), "018f0a2c");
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
}
