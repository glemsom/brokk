//! Fixed brand palette shared by every TUI surface.
//!
//! The palette is deliberately a plain fixed set of constants.
//! Brokk owns the terminal's default foreground/background through OSC 10/11
//! (see [`crate::tui::terminal`]); these constants are the single source of
//! truth for both that takeover and every widget.

use ratatui::style::{Color, Modifier, Style};

/// Near-black desk the shell floats on.
pub const BG: Color = Color::Rgb(0x05, 0x07, 0x0b);
/// Lifted panel background (main window, trust rail cards).
pub const PANEL: Color = Color::Rgb(0x0c, 0x10, 0x18);
/// Elevated surface: top rail, composer, selected chips.
pub const ELEVATED: Color = Color::Rgb(0x12, 0x18, 0x23);
/// Cursor-line tint: barely lifted from [`ELEVATED`], so the line being edited
/// reads as focused without drawing a border or underline.
pub const CURSOR_LINE: Color = Color::Rgb(0x16, 0x1e, 0x2a);
/// Text-mode active-tab pill: a deep cyan-tinted surface that keeps the accent
/// foreground readable and reads as a rounded-ish selection on terminals
/// without pixel chrome.
pub const TAB_ACTIVE: Color = Color::Rgb(0x10, 0x24, 0x2c);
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
/// Cooler, deeper accent for the human's voice in the transcript.
///
/// The two speakers must never share a hue: `ACCENT` belongs to Brokk's own
/// turns, so the user gets a distinct blue-cyan that still sits inside the
/// brand family instead of reading as a warning colour.
pub const USER: Color = Color::Rgb(0x6d, 0xa8, 0xdc);

/// Violet used for context/window telemetry.
pub const CONTEXT: Color = Color::Rgb(0xb1, 0x8c, 0xff);
/// Healthy / sandboxed / success.
pub const HEALTHY: Color = Color::Rgb(0x45, 0xd4, 0x83);
pub const WARN: Color = Color::Rgb(0xf5, 0xb8, 0x4c);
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

/// Converts a color to its RGB channels.
fn rgb_channels(color: Color) -> Option<(u8, u8, u8)> {
    match color {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        _ => None,
    }
}

/// Linearly interpolates two brand colors.
///
/// The brand palette is fixed RGB, so this is the single primitive every
/// gradient surface (wordmark, gauges, chrome) uses. Non-RGB inputs fall back
/// to `start` rather than inventing a terminal-index color.
pub fn lerp_color(start: Color, end: Color, t: f64) -> Color {
    let t = t.clamp(0.0, 1.0);
    match (rgb_channels(start), rgb_channels(end)) {
        (Some((sr, sg, sb)), Some((er, eg, eb))) => {
            let mix = |a: u8, b: u8| -> u8 {
                (f64::from(a) + (f64::from(b) - f64::from(a)) * t)
                    .round()
                    .clamp(0.0, 255.0) as u8
            };
            Color::Rgb(mix(sr, er), mix(sg, eg), mix(sb, eb))
        }
        _ => start,
    }
}

/// Builds a `steps`-long color ramp from `start` to `end`, endpoints included.
///
/// A single step returns `start`; an empty request returns an empty vector.
pub fn ramp(start: Color, end: Color, steps: usize) -> Vec<Color> {
    match steps {
        0 => Vec::new(),
        1 => vec![start],
        steps => (0..steps)
            .map(|index| lerp_color(start, end, index as f64 / (steps - 1) as f64))
            .collect(),
    }
}

/// Brightens a brand color toward white by `amount` (`0.0..=1.0`).
///
/// Used for gradient highlights on gauges; it never leaves the fixed RGB
/// palette because both endpoints are RGB.
pub fn lighten(color: Color, amount: f64) -> Color {
    lerp_color(color, Color::Rgb(0xff, 0xff, 0xff), amount)
}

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

pub fn accent() -> Style {
    Style::default().fg(ACCENT)
}

pub fn accent_bold() -> Style {
    accent().add_modifier(Modifier::BOLD)
}

/// Dimmer accent used for gutters and code-adjacent chrome.
pub fn accent_dim() -> Style {
    Style::default().fg(ACCENT_DIM)
}

/// Brokk's voice in the transcript: the brand accent, always bold so the
/// marker and name stay legible against the body text they introduce.
pub fn assistant() -> Style {
    accent_bold()
}

/// The human's voice in the transcript: the cooler [`USER`] hue.
pub fn user() -> Style {
    Style::default().fg(USER).add_modifier(Modifier::BOLD)
}

/// The gutter that follows a user turn's body.
pub fn user_gutter() -> Style {
    Style::default().fg(USER)
}

pub fn healthy() -> Style {
    Style::default().fg(HEALTHY)
}

pub fn warn() -> Style {
    Style::default().fg(WARN)
}

pub fn error() -> Style {
    Style::default().fg(ERROR)
}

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

/// Active tab in text mode: an accent foreground on a cyan-tinted pill.
///
/// With pixel chrome on, the translucent rail pill is drawn behind the text and
/// the label stays foreground-only (see [`selection`]); this style is the
/// cell-only equivalent for terminals without graphics.
pub fn tab_active() -> Style {
    Style::default()
        .fg(ACCENT)
        .bg(TAB_ACTIVE)
        .add_modifier(Modifier::BOLD)
}

/// Hovered tab in text mode: one surface step above the elevated rail, with
/// body text so the name stays readable without the accent selection.
pub fn tab_hover() -> Style {
    Style::default().fg(TEXT).bg(CURSOR_LINE)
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
/// without competing with the bright selection colour. Pixel chrome hides cell
/// backgrounds, so graphical hover retains the text style and uses an accent
/// underline instead.
pub fn hover(base: Style, pixel_chrome: bool) -> Style {
    if pixel_chrome {
        base.underline_color(ACCENT)
            .add_modifier(Modifier::UNDERLINED)
    } else {
        Style::default()
            .fg(BG)
            .bg(ACCENT_DIM)
            .add_modifier(Modifier::BOLD)
    }
}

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
        assert!(r.max(g).max(b) < 0x10, "background should be near-black");

        // The elevation ladder is a design contract, not just an ordering: the
        // desk, panel, and elevated fills must be far enough apart to read as
        // separate surfaces on a real terminal.
        assert_eq!(rgb(BG), (0x05, 0x07, 0x0b));
        assert_eq!(rgb(PANEL), (0x0c, 0x10, 0x18));
        assert_eq!(rgb(ELEVATED), (0x12, 0x18, 0x23));

        let sum = |color: Color| {
            let (r, g, b) = rgb(color);
            u32::from(r) + u32::from(g) + u32::from(b)
        };
        assert!(
            sum(PANEL) - sum(BG) >= 20,
            "the panel must step clearly off the desk"
        );
        assert!(
            sum(ELEVATED) - sum(PANEL) >= 20,
            "the elevated surface must step clearly off the panel"
        );
        for (lower, upper) in [(BG, PANEL), (PANEL, ELEVATED)] {
            let (lr, lg, lb) = rgb(lower);
            let (ur, ug, ub) = rgb(upper);
            assert!(
                ur > lr + 3 && ug > lg + 3 && ub > lb + 4,
                "every channel of {upper:?} must clear {lower:?} by a visible step"
            );
        }
    }

    #[test]
    fn cursor_line_stays_above_the_elevated_surface() {
        let sum = |color: Color| {
            let (r, g, b) = rgb(color);
            u32::from(r) + u32::from(g) + u32::from(b)
        };
        assert!(sum(CURSOR_LINE) > sum(ELEVATED));
        assert_ne!(CURSOR_LINE, TAB_ACTIVE);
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
    fn hover_retains_text_foreground_under_pixel_chrome() {
        let base = Style::default().fg(MUTED);
        let style = hover(base, true);

        assert_eq!(style.fg, Some(MUTED));
        assert_eq!(style.bg, None);
        assert_eq!(style.underline_color, Some(ACCENT));
        assert!(style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn text_mode_hover_uses_a_filled_accent_surface() {
        let style = hover(Style::default().fg(TEXT), false);

        assert_eq!(style.fg, Some(BG));
        assert_eq!(style.bg, Some(ACCENT_DIM));
        assert!(style.add_modifier.contains(Modifier::BOLD));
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

    #[test]
    fn text_mode_tab_pill_keeps_accent_text_on_a_tinted_surface() {
        let style = tab_active();
        assert_eq!(style.fg, Some(ACCENT));
        assert_eq!(style.bg, Some(TAB_ACTIVE));
        assert!(style.add_modifier.contains(Modifier::BOLD));
        // The pill is lifted from the rail surface rather than black.
        let (r, g, b) = rgb(TAB_ACTIVE);
        let rail = rgb(ELEVATED);
        assert!(r as u32 + g as u32 + b as u32 > rail.0 as u32 + rail.1 as u32 + rail.2 as u32);
        assert!(b > r, "the tint stays in the brand's cool range");
    }

    #[test]
    fn color_ramp_is_inclusive_and_hits_its_endpoints() {
        let steps = ramp(ACCENT, CONTEXT, 5);
        assert_eq!(steps.len(), 5);
        assert_eq!(steps.first(), Some(&ACCENT));
        assert_eq!(steps.last(), Some(&CONTEXT));
        assert_eq!(lerp_color(ACCENT, CONTEXT, 0.0), ACCENT);
        assert_eq!(lerp_color(ACCENT, CONTEXT, 1.0), CONTEXT);
        assert!(ramp(ACCENT, CONTEXT, 0).is_empty());
        assert_eq!(ramp(ACCENT, CONTEXT, 1), vec![ACCENT]);
    }

    #[test]
    fn color_ramp_is_monotonic_between_its_endpoints() {
        let (_, _, ab) = rgb(ACCENT);
        let (_, _, bb) = rgb(CONTEXT);
        // Accent is cyan (low red, high blue); context is violet (higher red,
        // still high blue). The red channel should climb and blue stay bright.
        let ramp = ramp(ACCENT, CONTEXT, 7);
        let reds: Vec<u8> = ramp.iter().map(|color| rgb(*color).0).collect();
        assert!(reds.windows(2).all(|pair| pair[0] <= pair[1]));
        assert!(reds.first().copied().unwrap() < reds.last().copied().unwrap());
        for color in &ramp {
            let (_, _, blue) = rgb(*color);
            assert!(blue >= ab.min(bb), "blue stays saturated");
        }
    }

    #[test]
    fn lighten_moves_toward_white_without_leaving_rgb() {
        let lit = lighten(ACCENT, 0.25);
        let (r, g, b) = rgb(lit);
        let (ar, ag, ab) = rgb(ACCENT);
        assert!(r >= ar && g >= ag && b >= ab);
        assert_eq!(lighten(ACCENT, 0.0), ACCENT);
        assert_eq!(lighten(ACCENT, 1.0), Color::Rgb(255, 255, 255));
    }
}
