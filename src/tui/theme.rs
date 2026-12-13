//! Fixed brand palette shared by every TUI surface.
//!
//! The palette is deliberately a plain set of constants: the brand look is
//! fixed, and a `[theme]` config section may come later.
//! Brokk owns the terminal's default foreground/background through OSC 10/11
//! (see [`crate::tui::terminal`]); these constants are the single source of
//! truth for both that takeover and every widget.

use ratatui::style::{Color, Modifier, Style};

/// Near-black application background.
pub const BG: Color = Color::Rgb(0x05, 0x06, 0x0a);
/// Slightly lifted panel background (main window, trust rail cards).
pub const PANEL: Color = Color::Rgb(0x07, 0x09, 0x0d);
/// Elevated surface: top rail, composer, selected chips.
pub const ELEVATED: Color = Color::Rgb(0x0a, 0x0d, 0x12);
/// Cursor-line tint: barely lifted from [`ELEVATED`], so the line being edited
/// reads as focused without drawing a border or underline.
pub const CURSOR_LINE: Color = Color::Rgb(0x0e, 0x13, 0x1a);
/// Default border color: a cool steel blue that reads as intentional chrome
/// rather than a hairline.
pub const BORDER: Color = Color::Rgb(0x3d, 0x4d, 0x66);
/// Bright top edge of the pixel border gradient.
pub const BORDER_TOP: Color = Color::Rgb(0x34, 0x44, 0x5c);
/// Deep bottom edge of the pixel border gradient.
pub const BORDER_BOTTOM: Color = Color::Rgb(0x1f, 0x29, 0x37);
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

/// Fixed brand ANSI palette (OSC 4 indexes 0–15).
///
/// These are deliberately explicit RGB values rather than derived from the
/// widget palette: child processes (`git`, `rg`, `ls`), syntax highlighting,
/// and the cursor must all share one designed look. Indexes follow the
/// conventional ANSI order: black, red, green, yellow, blue, magenta, cyan,
/// white, then the bright variants.
pub const ANSI_PALETTE: [Color; 16] = [
    BG,
    ERROR,
    HEALTHY,
    WARN,
    Color::Rgb(0x5b, 0x9c, 0xff), // blue
    CONTEXT,
    ACCENT,
    TEXT,
    MUTED,
    Color::Rgb(0xff, 0x8a, 0x8a), // bright red
    Color::Rgb(0x74, 0xf0, 0xa8), // bright green
    Color::Rgb(0xff, 0xd6, 0x7a), // bright amber
    Color::Rgb(0x82, 0xb4, 0xff), // bright blue
    Color::Rgb(0xd0, 0xb8, 0xff), // bright violet
    Color::Rgb(0x7a, 0xf5, 0xff), // bright cyan
    Color::Rgb(0xf2, 0xf6, 0xfc), // bright white
];

/// Selection foreground (OSC 17): the app background on the accent fill.
pub const SELECTION_FG: Color = BG;

/// Selection background (OSC 19): the brand accent.
pub const SELECTION_BG: Color = ACCENT;

/// Base application style.
pub fn base() -> Style {
    Style::default().fg(TEXT).bg(BG)
}

/// Body text on a panel.
///
/// Carries the panel surface, so it belongs to widgets that paint their own
/// panel background. Inside a list row or an elevated card the row already
/// supplies the surface — use [`body`](Self::body) there, because a background
/// carried by a span's style overrides the row's base style.
pub fn text() -> Style {
    Style::default().fg(TEXT).bg(PANEL)
}

/// Body text with no surface of its own.
///
/// Foreground only, so it composes over whatever surface the row, list, or
/// card already painted. Use this for styled spans inside popups and lists;
/// [`text`](Self::text) would drag [`PANEL`] in with it.
pub fn body() -> Style {
    Style::default().fg(TEXT)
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

/// Selected row in a list/picker.
pub fn selected() -> Style {
    Style::default()
        .fg(BG)
        .bg(ACCENT)
        .add_modifier(Modifier::BOLD)
}

/// Selected row in an overlay.
///
/// With pixel chrome off this is the filled accent bar. Kitty draws a negative-z
/// card above cell backgrounds but below glyphs, so on a graphical terminal the
/// fill disappears and only [`selected`]'s near-black foreground survives.
/// When `pixel_chrome` is true the selection moves entirely into the foreground
/// and the row paints no fill of its own.
pub fn selection(pixel_chrome: bool) -> Style {
    if pixel_chrome {
        accent_bold()
    } else {
        selected()
    }
}

/// Hover highlight for clickable transcript controls. Reads as interactive
/// without competing with the bright selection colour.
pub fn hover() -> Style {
    Style::default()
        .fg(BG)
        .bg(ACCENT_DIM)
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

/// Border style for every panel and popup.
pub fn border() -> Style {
    Style::default().fg(BORDER)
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
            BG,
            PANEL,
            ELEVATED,
            CURSOR_LINE,
            BORDER,
            BORDER_TOP,
            BORDER_BOTTOM,
            TEXT,
            MUTED,
            FAINT,
            ACCENT,
            CONTEXT,
            HEALTHY,
            WARN,
            ERROR,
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
    fn ansi_palette_is_sixteen_brand_colors() {
        assert_eq!(ANSI_PALETTE.len(), 16);
        // Conventional ANSI roles: black background, semantic accents, then
        // brighter variants of the same hues.
        assert_eq!(ANSI_PALETTE[0], BG);
        assert_eq!(ANSI_PALETTE[1], ERROR);
        assert_eq!(ANSI_PALETTE[2], HEALTHY);
        assert_eq!(ANSI_PALETTE[3], WARN);
        assert_eq!(ANSI_PALETTE[5], CONTEXT);
        assert_eq!(ANSI_PALETTE[6], ACCENT);
        assert_eq!(ANSI_PALETTE[7], TEXT);
        assert_eq!(ANSI_PALETTE[8], MUTED);
        for (i, color) in ANSI_PALETTE.iter().enumerate() {
            assert!(
                matches!(color, Color::Rgb(..)),
                "ANSI index {i} must be a fixed RGB color"
            );
        }
        // Bright variants stay recognisably related but distinct.
        let (r, g, b) = rgb(ANSI_PALETTE[9]);
        assert!(r > g && r > b, "bright red should read red");
        let (r, g, b) = rgb(ANSI_PALETTE[10]);
        assert!(g > r && g > b, "bright green should read green");
        let (r, g, b) = rgb(ANSI_PALETTE[14]);
        assert!(b > r && g > r, "bright cyan should read cyan");
    }

    #[test]
    fn cursor_and_selection_use_readable_brand_pairs() {
        assert_eq!(SELECTION_BG, ACCENT);
        assert_eq!(SELECTION_FG, BG);
        assert_ne!(SELECTION_FG, SELECTION_BG);
    }

    #[test]
    fn overlay_selection_moves_from_fill_to_foreground_under_pixel_chrome() {
        let bar = selection(false);
        assert_eq!(bar.fg, Some(BG));
        assert_eq!(bar.bg, Some(ACCENT));

        let foreground = selection(true);
        assert_eq!(foreground.fg, Some(ACCENT));
        assert_eq!(foreground.bg, None, "pixel chrome hides a row's own fill");
        assert!(foreground.add_modifier.contains(Modifier::BOLD));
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
