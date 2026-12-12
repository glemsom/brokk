//! Terminal ownership: alternate screen, OSC 10/11 colors, mouse, bracketed
//! paste, and the kitty keyboard protocol (ticket #4).
//!
//! Brokk owns the terminal for the duration of the session:
//!
//! - query the terminal's default foreground/background with OSC 10/11 (short
//!   timeout, before the main raw-mode session starts),
//! - set the brand default colors,
//! - restore the originals on clean exit and from a panic hook; when the query
//!   did not answer, reset with OSC 110/111 instead of guessing.
//!
//! [`TerminalGuard`] is a drop guard. The panic hook calls the same restore
//! primitives so a panic can never leave the user's terminal in raw mode.

use std::io::{self, IsTerminal, Read, Write};
use std::panic;
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::style::Color;

use super::theme;

/// Which of the terminal's default colors a sequence refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorSlot {
    /// Default foreground (OSC 10).
    Foreground,
    /// Default background (OSC 11).
    Background,
}

impl ColorSlot {
    /// The OSC number for this slot.
    pub fn number(self) -> u8 {
        match self {
            ColorSlot::Foreground => 10,
            ColorSlot::Background => 11,
        }
    }

    /// The reset-to-terminal-default OSC number for this slot.
    pub fn reset_number(self) -> u8 {
        match self {
            ColorSlot::Foreground => 110,
            ColorSlot::Background => 111,
        }
    }
}

/// A terminal color as eight-bit RGB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
}

impl Rgb {
    /// Creates a new RGB color.
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Converts to a ratatui color.
    pub const fn color(self) -> Color {
        Color::Rgb(self.r, self.g, self.b)
    }

    /// Converts a ratatui RGB color, returning `None` for indexed/named colors.
    pub fn from_color(color: Color) -> Option<Self> {
        match color {
            Color::Rgb(r, g, b) => Some(Self::new(r, g, b)),
            _ => None,
        }
    }
}

/// The originals captured before Brokk took over the terminal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SavedColors {
    /// Original default foreground, if the terminal reported it.
    pub foreground: Option<Rgb>,
    /// Original default background, if the terminal reported it.
    pub background: Option<Rgb>,
    /// Whether color management was enabled at all.
    pub managed: bool,
}

/// Builds an OSC 10/11 query for both default colors.
pub fn color_query_sequence() -> String {
    "\x1b]10;?\x1b\\\x1b]11;?\x1b\\".to_string()
}

/// Builds the sequence that sets a default color.
pub fn set_color_sequence(slot: ColorSlot, color: Rgb) -> String {
    format!(
        "\x1b]{};rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x1b\\",
        slot.number(),
        color.r,
        color.r,
        color.g,
        color.g,
        color.b,
        color.b
    )
}

/// Builds the sequence that restores a captured color, falling back to the
/// terminal's own default with OSC 110/111 when the query did not answer.
pub fn restore_color_sequence(slot: ColorSlot, saved: Option<Rgb>) -> String {
    match saved {
        Some(color) => set_color_sequence(slot, color),
        None => format!("\x1b]{}\x07", slot.reset_number()),
    }
}

/// Parses one `rgb:r/g/b` component into eight bits. Components may have
/// 1–4 hex digits (the X11 convention); the value is scaled to `0..=255`.
fn parse_component(component: &str) -> Option<u8> {
    let hex = component.trim();
    if hex.is_empty() || hex.len() > 4 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(hex, 16).ok()?;
    let max = (1u32 << (4 * hex.len() as u32)) - 1;
    Some(((value * 255 + max / 2) / max) as u8)
}

/// Parses the body of an OSC color response (`rgb:...`) into RGB.
pub fn parse_rgb_body(body: &str) -> Option<Rgb> {
    let rest = body.trim().strip_prefix("rgb:")?;
    let mut parts = rest.split('/');
    let r = parse_component(parts.next()?)?;
    let g = parse_component(parts.next()?)?;
    let b = parse_component(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(Rgb::new(r, g, b))
}

/// Scans a raw input buffer for OSC 10/11 color responses.
///
/// Terminals answer with either `BEL` or `ESC \` as the string terminator.
pub fn parse_color_responses(input: &str) -> Vec<(ColorSlot, Rgb)> {
    let mut found = Vec::new();
    for (number, slot) in [(10u8, ColorSlot::Foreground), (11, ColorSlot::Background)] {
        let needle = format!("\x1b]{number};");
        let mut search = input;
        while let Some(start) = search.find(&needle) {
            let after = &search[start + needle.len()..];
            let end = after
                .find('\x07')
                .map(|i| (i, 1))
                .into_iter()
                .chain(after.find("\x1b\\").map(|i| (i, 2)))
                .min_by_key(|(i, _)| *i);
            let Some((end, term_len)) = end else {
                break;
            };
            if let Some(rgb) = parse_rgb_body(&after[..end]) {
                found.push((slot, rgb));
                // Keep scanning after this response.
                search = &after[end + term_len..];
            } else {
                search = &after[end + term_len..];
            }
        }
    }
    found
}

/// Builds an OSC 52 clipboard sequence carrying plain text.
pub fn osc52_sequence(text: &str) -> String {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    format!("\x1b]52;c;{encoded}\x07")
}

/// Best-effort restore sequences, used by both the drop guard and panics.
fn teardown_sequences(colors: SavedColors) -> String {
    let mut out = String::new();
    out.push_str("\x1b[?25h"); // show cursor
    out.push_str("\x1b[?2004l"); // bracketed paste off
    out.push_str("\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l"); // mouse off
    out.push_str("\x1b[<u"); // pop kitty keyboard flags (if any)
    out.push_str("\x1b[?1049l"); // leave alternate screen
    if colors.managed {
        out.push_str(&restore_color_sequence(
            ColorSlot::Foreground,
            colors.foreground,
        ));
        out.push_str(&restore_color_sequence(
            ColorSlot::Background,
            colors.background,
        ));
    }
    out
}

/// The originals, shared with the panic hook.
static SAVED: Mutex<SavedColors> = Mutex::new(SavedColors {
    foreground: None,
    background: None,
    managed: false,
});

/// Installs the panic hook exactly once.
fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            let colors = SAVED.lock().map(|c| *c).unwrap_or_default();
            let mut stdout = io::stdout();
            let _ = stdout.write_all(teardown_sequences(colors).as_bytes());
            let _ = stdout.flush();
            let _ = terminal::disable_raw_mode();
            previous(info);
        }));
    });
}

/// Reads OSC 10/11 responses with a short timeout.
///
/// This momentarily enables raw mode (the response would otherwise wait for a
/// newline), reads whatever arrives, and restores the previous mode. It never
/// blocks longer than [`COLOR_QUERY_TIMEOUT`].
pub fn query_default_colors() -> SavedColors {
    let mut saved = SavedColors {
        foreground: None,
        background: None,
        managed: true,
    };
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return saved;
    }

    let wrote = {
        let mut stdout = io::stdout();
        stdout
            .write_all(color_query_sequence().as_bytes())
            .and_then(|_| stdout.flush())
            .is_ok()
    };
    if !wrote {
        return saved;
    }

    let _ = terminal::enable_raw_mode();
    let mut buffer = Vec::new();
    let deadline = Instant::now() + COLOR_QUERY_TIMEOUT;
    let mut raw = [0u8; 256];
    while Instant::now() < deadline && buffer.len() < 1024 {
        if !stdin_ready(deadline) {
            break;
        }
        match io::stdin().read(&mut raw) {
            Ok(0) => break,
            Ok(n) => buffer.extend_from_slice(&raw[..n]),
            Err(_) => break,
        }
    }
    let _ = terminal::disable_raw_mode();

    let text = String::from_utf8_lossy(&buffer);
    for (slot, rgb) in parse_color_responses(&text) {
        match slot {
            ColorSlot::Foreground => saved.foreground = Some(rgb),
            ColorSlot::Background => saved.background = Some(rgb),
        }
    }
    saved
}

/// Polls stdin for readability until `deadline` (bounded by 50 ms slices).
fn stdin_ready(deadline: Instant) -> bool {
    use std::os::fd::AsRawFd;
    let fd = io::stdin().as_raw_fd();
    loop {
        if Instant::now() >= deadline {
            return false;
        }
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // Safety: `pollfd` is valid for the duration of the call.
        let ready = unsafe { libc::poll(&mut pollfd, 1, 25) };
        if ready > 0 {
            return pollfd.revents & libc::POLLIN != 0;
        }
        if ready < 0 {
            return false;
        }
    }
}

/// How long to wait for the terminal to answer the color query.
pub const COLOR_QUERY_TIMEOUT: Duration = Duration::from_millis(150);

/// Owns the terminal while the TUI runs and restores it on drop.
pub struct TerminalGuard {
    saved: SavedColors,
    keyboard_enhanced: bool,
    restored: bool,
}

impl TerminalGuard {
    /// Takes ownership of the terminal.
    ///
    /// When `manage_colors` is false the OSC 10/11 takeover is skipped
    /// entirely (including the query).
    pub fn enter(manage_colors: bool) -> io::Result<Self> {
        install_panic_hook();

        let saved = if manage_colors {
            let captured = query_default_colors();
            if let Ok(mut shared) = SAVED.lock() {
                *shared = captured;
            }
            let mut stdout = io::stdout();
            if let Some(fg) = Rgb::from_color(theme::DEFAULT_FG) {
                stdout.write_all(set_color_sequence(ColorSlot::Foreground, fg).as_bytes())?;
            }
            if let Some(bg) = Rgb::from_color(theme::DEFAULT_BG) {
                stdout.write_all(set_color_sequence(ColorSlot::Background, bg).as_bytes())?;
            }
            stdout.flush()?;
            captured
        } else {
            SavedColors::default()
        };

        let setup = (|| -> io::Result<bool> {
            terminal::enable_raw_mode()?;
            let mut stdout = io::stdout();
            execute!(
                stdout,
                EnterAlternateScreen,
                EnableMouseCapture,
                EnableBracketedPaste,
                Hide
            )?;
            let enhanced = terminal::supports_keyboard_enhancement().unwrap_or(false);
            if enhanced {
                execute!(
                    stdout,
                    PushKeyboardEnhancementFlags(
                        KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                            | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                    )
                )?;
            }
            stdout.flush()?;
            Ok(enhanced)
        })();

        match setup {
            Ok(keyboard_enhanced) => Ok(Self {
                saved,
                keyboard_enhanced,
                restored: false,
            }),
            Err(error) => {
                let mut stdout = io::stdout();
                let _ = stdout.write_all(teardown_sequences(saved).as_bytes());
                let _ = stdout.flush();
                let _ = terminal::disable_raw_mode();
                Err(error)
            }
        }
    }

    /// Restores the terminal. Idempotent; also called from [`Drop`].
    pub fn restore(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        let mut stdout = io::stdout();
        if self.keyboard_enhanced {
            let _ = execute!(stdout, PopKeyboardEnhancementFlags);
        }
        let _ = execute!(
            stdout,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            Show
        );
        if self.saved.managed {
            if let Some(fg) = self.saved.foreground {
                let _ = stdout.write_all(set_color_sequence(ColorSlot::Foreground, fg).as_bytes());
            } else {
                let _ = stdout
                    .write_all(restore_color_sequence(ColorSlot::Foreground, None).as_bytes());
            }
            if let Some(bg) = self.saved.background {
                let _ = stdout.write_all(set_color_sequence(ColorSlot::Background, bg).as_bytes());
            } else {
                let _ = stdout
                    .write_all(restore_color_sequence(ColorSlot::Background, None).as_bytes());
            }
        }
        let _ = stdout.flush();
        let _ = terminal::disable_raw_mode();
        if let Ok(mut shared) = SAVED.lock() {
            *shared = SavedColors::default();
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rgb_with_bel_terminator() {
        let input = "\x1b]10;rgb:0a0a/0b0b/0c0c\x07";
        assert_eq!(
            parse_color_responses(input),
            vec![(ColorSlot::Foreground, Rgb::new(0x0a, 0x0b, 0x0c))]
        );
    }

    #[test]
    fn parses_rgb_with_st_terminator_and_short_components() {
        let input = "\x1b]11;rgb:ffff/0000/8080\x1b\\";
        assert_eq!(
            parse_color_responses(input),
            vec![(ColorSlot::Background, Rgb::new(255, 0, 128))]
        );

        assert_eq!(parse_rgb_body("rgb:f/0/8"), Some(Rgb::new(255, 0, 136)));
    }

    #[test]
    fn parses_both_slots_regardless_of_order() {
        let input = "\x1b]11;rgb:1111/2222/3333\x1b\\noise\x1b]10;rgb:aaaa/bbbb/cccc\x07";
        let parsed = parse_color_responses(input);
        assert!(parsed.contains(&(ColorSlot::Foreground, Rgb::new(0xaa, 0xbb, 0xcc))));
        assert!(parsed.contains(&(ColorSlot::Background, Rgb::new(0x11, 0x22, 0x33))));
    }

    #[test]
    fn malformed_responses_are_ignored() {
        assert!(parse_color_responses("\x1b]10;not-a-color\x07").is_empty());
        assert!(parse_color_responses("rgb:1/2/3").is_empty());
        assert_eq!(parse_rgb_body("rgb:1/2"), None);
        assert_eq!(parse_rgb_body("rgb:gg/00/00"), None);
    }

    #[test]
    fn restore_uses_captured_color_or_terminal_reset() {
        let seq = restore_color_sequence(ColorSlot::Foreground, Some(Rgb::new(1, 2, 3)));
        assert_eq!(seq, "\x1b]10;rgb:0101/0202/0303\x1b\\");

        assert_eq!(
            restore_color_sequence(ColorSlot::Background, None),
            "\x1b]111\x07"
        );
        assert_eq!(
            restore_color_sequence(ColorSlot::Foreground, None),
            "\x1b]110\x07"
        );
    }

    #[test]
    fn query_asks_for_both_slots() {
        let query = color_query_sequence();
        assert!(query.contains("\x1b]10;?"));
        assert!(query.contains("\x1b]11;?"));
    }

    #[test]
    fn osc52_encodes_plain_text() {
        assert_eq!(osc52_sequence("hello"), "\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(osc52_sequence(""), "\x1b]52;c;\x07");
        assert_eq!(
            osc52_sequence("line 1\nline 2"),
            "\x1b]52;c;bGluZSAxCmxpbmUgMg==\x07"
        );
    }

    #[test]
    fn teardown_leaves_alternate_screen_and_restores_colors() {
        let saved = SavedColors {
            foreground: Some(Rgb::new(0x12, 0x34, 0x56)),
            background: None,
            managed: true,
        };
        let seq = teardown_sequences(saved);
        assert!(seq.contains("\x1b[?1049l"));
        assert!(seq.contains("\x1b[?2004l"));
        assert!(seq.contains("\x1b]10;rgb:1212/3434/5656"));
        assert!(seq.contains("\x1b]111\x07"));
    }

    #[test]
    fn unmanaged_teardown_does_not_touch_colors() {
        let seq = teardown_sequences(SavedColors::default());
        assert!(!seq.contains("\x1b]10;"));
        assert!(!seq.contains("\x1b]11"));
        assert!(!seq.contains("\x1b]110"));
    }
}
