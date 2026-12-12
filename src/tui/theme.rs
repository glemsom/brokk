//! Fixed brand palette shared by every TUI surface (ticket #4).
//!
//! The palette is deliberately a plain set of constants: the brand look is
//! fixed for v1 and a `[theme]` config section may come later (ticket #14).
//! Brokk owns the terminal's default foreground/background through OSC 10/11
//! (see [`crate::tui::terminal`]); these constants are the single source of
//! truth for both that takeover and every widget.

use ratatui::style::{Color, Modifier, Style};

/// Near-black application background.
pub const BG: Color = Color::Rgb(0x0a, 0x0d, 0x14);
/// Slightly lifted panel background (main window, trust rail cards).
pub const PANEL: Color = Color::Rgb(0x0f, 0x13, 0x1b);
/// Elevated surface: top rail, composer, selected chips.
pub const ELEVATED: Color = Color::Rgb(0x15, 0x1a, 0x24);
/// Default border color.
pub const BORDER: Color = Color::Rgb(0x23, 0x2b, 0x39);
/// Brighter border for focused surfaces.
pub const BORDER_STRONG: Color = Color::Rgb(0x36, 0x42, 0x55);
/// Primary body text.
pub const TEXT: Color = Color::Rgb(0xc8, 0xd0, 0xdc);
/// Secondary text and hints.
pub const MUTED: Color = Color::Rgb(0x6f, 0x7a, 0x8c);
/// De-emphasized text that must still be readable (blockquote bodies,
/// disabled values).
pub const FAINT: Color = Color::Rgb(0x8c, 0x98, 0xab);
/// Cyan/blue brand accent.
pub const ACCENT: Color = Color::Rgb(0x2e, 0xe6, 0xf6);
/// Softer accent for secondary highlights.
pub const ACCENT_DIM: Color = Color::Rgb(0x22, 0x9d, 0xb5);
/// Violet used for context/window telemetry.
pub const CONTEXT: Color = Color::Rgb(0xb1, 0x8c, 0xff);
/// Healthy / sandboxed / success.
pub const HEALTHY: Color = Color::Rgb(0x45, 0xd4, 0x83);
/// Warning.
pub const WARN: Color = Color::Rgb(0xf5, 0xb8, 0x4c);
/// Error.
pub const ERROR: Color = Color::Rgb(0xff, 0x5c, 0x5c);

/// The default foreground/background pair applied through OSC 10/11.
pub const DEFAULT_FG: Color = TEXT;
/// The default background applied through OSC 11.
pub const DEFAULT_BG: Color = BG;

/// Base application style.
pub fn base() -> Style {
    Style::default().fg(TEXT).bg(BG)
}

/// Body text on a panel.
pub fn text() -> Style {
    Style::default().fg(TEXT).bg(PANEL)
}

/// Secondary/hint text.
pub fn muted() -> Style {
    Style::default().fg(MUTED)
}

/// Brand accent style.
pub fn accent() -> Style {
    Style::default().fg(ACCENT)
}

/// Bold brand accent style.
pub fn accent_bold() -> Style {
    accent().add_modifier(Modifier::BOLD)
}

/// Dimmer accent used for gutters and code-adjacent chrome.
pub fn accent_dim() -> Style {
    Style::default().fg(ACCENT_DIM)
}

/// Healthy/success style.
pub fn healthy() -> Style {
    Style::default().fg(HEALTHY)
}

/// Warning style.
pub fn warn() -> Style {
    Style::default().fg(WARN)
}

/// Error style.
pub fn error() -> Style {
    Style::default().fg(ERROR)
}

/// Violet context style.
pub fn context() -> Style {
    Style::default().fg(CONTEXT)
}

/// Softer secondary text (blockquotes, disabled values).
pub fn faint() -> Style {
    Style::default().fg(FAINT)
}

/// Filled brand chip: accent background with the app background as text.
pub fn chip() -> Style {
    Style::default()
        .fg(BG)
        .bg(ACCENT)
        .add_modifier(Modifier::BOLD)
}

/// Quiet chip used for secondary labels (the composer agent chip, queue chip).
pub fn chip_quiet() -> Style {
    Style::default()
        .fg(ACCENT)
        .bg(BORDER)
        .add_modifier(Modifier::BOLD)
}

/// Selected row in a list/picker.
pub fn selected() -> Style {
    Style::default()
        .fg(BG)
        .bg(ACCENT)
        .add_modifier(Modifier::BOLD)
}

/// A panel card surface.
pub fn panel() -> Style {
    Style::default().bg(PANEL)
}

/// The elevated chrome surface used by rails and popups.
pub fn elevated() -> Style {
    Style::default().bg(ELEVATED)
}

/// Border style for panels.
pub fn border() -> Style {
    Style::default().fg(BORDER)
}

/// Border style for a focused/active panel.
pub fn border_focused() -> Style {
    Style::default().fg(BORDER_STRONG)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(color: Color) -> (u8, u8, u8) {
        match color {
            Color::Rgb(r, g, b) => (r, g, b),
            other => panic!("expected RGB color, got {other:?}"),
        }
    }

    #[test]
    fn background_is_near_black_and_panels_are_lifted() {
        let (r, g, b) = rgb(BG);
        assert!(r.max(g).max(b) < 0x20, "background should be near-black");

        let bg_sum = r as u32 + g as u32 + b as u32;
        let panel_sum = {
            let (r, g, b) = rgb(PANEL);
            r as u32 + g as u32 + b as u32
        };
        let elevated_sum = {
            let (r, g, b) = rgb(ELEVATED);
            r as u32 + g as u32 + b as u32
        };
        assert!(panel_sum > bg_sum);
        assert!(elevated_sum > panel_sum);
    }

    #[test]
    fn accent_palette_is_distinct() {
        let colors = [
            BG, PANEL, ELEVATED, BORDER, TEXT, MUTED, FAINT, ACCENT, CONTEXT, HEALTHY, WARN, ERROR,
        ];
        for (i, left) in colors.iter().enumerate() {
            for right in colors.iter().skip(i + 1) {
                assert_ne!(left, right, "palette colors must be distinct");
            }
        }
    }

    #[test]
    fn semantic_colors_are_recognisable() {
        let (r, g, b) = rgb(ACCENT);
        assert!(b > r && g > r, "accent should read cyan/blue");

        let (r, g, b) = rgb(HEALTHY);
        assert!(g > r && g > b, "healthy should read green");

        let (r, g, b) = rgb(ERROR);
        assert!(r > g && r > b, "error should read red");

        let (r, g, b) = rgb(WARN);
        assert!(r > b && g > b, "warning should read amber");
    }

    #[test]
    fn base_style_uses_the_brand_surface() {
        let style = base();
        assert_eq!(style.fg, Some(TEXT));
        assert_eq!(style.bg, Some(BG));
        assert_eq!(DEFAULT_FG, TEXT);
        assert_eq!(DEFAULT_BG, BG);
    }
}
