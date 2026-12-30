//! Terminal ownership: alternate screen, OSC 10/11 colors, mouse, bracketed
//! paste, and the kitty keyboard protocol.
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

use super::effects::{self, Capabilities, Effect, Effects, PixelMode, ProgressState, TerminalSink};
use super::theme;
use crate::config::GraphicsMode;

/// Which of the terminal's default colors a sequence refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorSlot {
    /// Default foreground (OSC 10).
    Foreground,
    /// Default background (OSC 11).
    Background,
}

impl ColorSlot {
    pub fn number(self) -> u8 {
        match self {
            ColorSlot::Foreground => 10,
            ColorSlot::Background => 11,
        }
    }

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
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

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
    pub foreground: Option<Rgb>,
    pub background: Option<Rgb>,
    /// Original ANSI palette entries 0–15, if the terminal reported them.
    pub palette: [Option<Rgb>; 16],
    pub cursor: Option<Rgb>,
    pub selection_fg: Option<Rgb>,
    pub selection_bg: Option<Rgb>,
    /// Whether color management was enabled at all.
    pub managed: bool,
}

impl SavedColors {
    /// A managed capture with no reported values; every restore then falls back
    /// to the terminal's own reset sequence.
    pub fn managed_empty() -> Self {
        Self {
            managed: true,
            ..Self::default()
        }
    }
}

/// Builds an OSC 10/11 query for both default colors.
pub fn color_query_sequence() -> String {
    "\x1b]10;?\x1b\\\x1b]11;?\x1b\\".to_string()
}

/// Builds the full ownership query: default fg/bg, ANSI 0–15, cursor, and
/// selection foreground/background. Every query has a short read timeout; a
/// silent terminal simply leaves that slot `None` and it is reset on exit.
pub fn ownership_query_sequence() -> String {
    let mut out = color_query_sequence();
    for index in 0..16u8 {
        out.push_str(&format!("\x1b]4;{index};?\x1b\\"));
    }
    out.push_str("\x1b]12;?\x1b\\\x1b]17;?\x1b\\\x1b]19;?\x1b\\");
    out
}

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

/// Parses every ownership response (defaults, palette, cursor, selection)
/// from a raw input buffer.
///
/// Terminals answer with either `BEL` or `ESC \` as the string terminator;
/// unknown or malformed replies are ignored so a chatty terminal cannot break
/// startup.
pub fn parse_saved_colors(input: &str) -> SavedColors {
    let mut saved = SavedColors::managed_empty();
    let mut rest = input;
    while let Some(start) = rest.find("\x1b]") {
        let after = &rest[start + 2..];
        let Some((body, consumed)) = osc_body(after) else {
            break;
        };
        apply_osc_color(body, &mut saved);
        rest = &after[consumed..];
    }
    saved
}

/// Splits one OSC body from `after` (the text following `ESC ]`).
fn osc_body(after: &str) -> Option<(&str, usize)> {
    let bel = after.find('\x07').map(|index| (index, 1));
    let st = after.find("\x1b\\").map(|index| (index, 2));
    let (end, terminator_len) = match (bel, st) {
        (Some(left), Some(right)) => left.min(right),
        (Some(found), None) | (None, Some(found)) => found,
        (None, None) => return None,
    };
    Some((&after[..end], end + terminator_len))
}

/// Applies one parsed OSC body to `saved`, if it is an ownership response.
fn apply_osc_color(body: &str, saved: &mut SavedColors) {
    let Some((number, rest)) = body.split_once(';') else {
        return;
    };
    match number {
        "10" => {
            if let Some(rgb) = parse_rgb_body(rest) {
                saved.foreground = Some(rgb);
            }
        }
        "11" => {
            if let Some(rgb) = parse_rgb_body(rest) {
                saved.background = Some(rgb);
            }
        }
        "4" => {
            let Some((index, value)) = rest.split_once(';') else {
                return;
            };
            let Ok(index) = index.parse::<u8>() else {
                return;
            };
            if let (Some(slot), Some(rgb)) =
                (saved.palette.get_mut(index as usize), parse_rgb_body(value))
            {
                *slot = Some(rgb);
            }
        }
        "12" => {
            if let Some(rgb) = parse_rgb_body(rest) {
                saved.cursor = Some(rgb);
            }
        }
        "17" => {
            if let Some(rgb) = parse_rgb_body(rest) {
                saved.selection_fg = Some(rgb);
            }
        }
        "19" => {
            if let Some(rgb) = parse_rgb_body(rest) {
                saved.selection_bg = Some(rgb);
            }
        }
        _ => {}
    }
}

/// Builds an OSC 52 clipboard sequence carrying plain text.
pub fn osc52_sequence(text: &str) -> String {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    format!("\x1b]52;c;{encoded}\x07")
}

/// Wraps an escape sequence in tmux DCS passthrough, doubling every inner ESC.
fn tmux_passthrough(sequence: &str) -> String {
    let escaped = sequence.replace('\x1b', "\x1b\x1b");
    format!("\x1bPtmux;{escaped}\x1b\\")
}

/// Builds the clipboard sequence for an explicit tmux environment.
pub fn clipboard_sequence_for(text: &str, tmux: bool) -> String {
    let sequence = osc52_sequence(text);
    if tmux {
        tmux_passthrough(&sequence)
    } else {
        sequence
    }
}

/// Builds the clipboard sequence for the current terminal environment.
pub fn clipboard_sequence(text: &str) -> String {
    clipboard_sequence_for(text, std::env::var_os("TMUX").is_some())
}

fn structural_teardown_sequences() -> String {
    let mut out = String::new();
    out.push_str("\x1b[?25h"); // show cursor
    out.push_str("\x1b[?2004l"); // bracketed paste off
    out.push_str("\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l"); // mouse off
    out.push_str("\x1b[<u"); // pop kitty keyboard flags (if any)
    out.push_str("\x1b[?1049l"); // leave alternate screen
    out
}

fn color_restore_sequences(colors: SavedColors, caps: &Capabilities) -> String {
    if !colors.managed {
        return String::new();
    }
    let mut out = String::new();
    for (slot, saved) in [
        (ColorSlot::Foreground, colors.foreground),
        (ColorSlot::Background, colors.background),
    ] {
        if let Some(sequence) = effects::sequence_for(
            &Effect::RestoreDefaultColor { slot, saved },
            caps,
            effects::PixelMode::TextOnly,
        ) {
            out.push_str(&sequence);
        }
    }
    for (index, saved) in colors.palette.iter().copied().enumerate() {
        if let Some(sequence) = effects::sequence_for(
            &Effect::RestorePaletteColor {
                index: index as u8,
                color: saved,
            },
            caps,
            effects::PixelMode::TextOnly,
        ) {
            out.push_str(&sequence);
        }
    }
    if let Some(sequence) = effects::sequence_for(
        &Effect::RestoreCursorColor(colors.cursor),
        caps,
        effects::PixelMode::TextOnly,
    ) {
        out.push_str(&sequence);
    }
    if let Some(sequence) = effects::sequence_for(
        &Effect::RestoreSelectionColors {
            fg: colors.selection_fg,
            bg: colors.selection_bg,
        },
        caps,
        effects::PixelMode::TextOnly,
    ) {
        out.push_str(&sequence);
    }
    out
}

/// Applies the brand ownership colors through `effects`, saving the captured
/// originals so cleanup can restore them exactly.
fn apply_brand_colors(effects: &mut Effects, saved: &SavedColors) {
    if let Some(fg) = Rgb::from_color(theme::DEFAULT_FG) {
        effects.set_default_color(ColorSlot::Foreground, fg, saved.foreground);
    }
    if let Some(bg) = Rgb::from_color(theme::DEFAULT_BG) {
        effects.set_default_color(ColorSlot::Background, bg, saved.background);
    }
    for (index, color) in theme::ANSI_PALETTE.iter().copied().enumerate() {
        if let Some(rgb) = Rgb::from_color(color) {
            effects.set_palette_color(index as u8, rgb, saved.palette[index]);
        }
    }
    if let (Some(fg), Some(bg)) = (
        Rgb::from_color(theme::SELECTION_FG),
        Rgb::from_color(theme::SELECTION_BG),
    ) {
        effects.set_selection_colors(fg, bg, saved.selection_fg, saved.selection_bg);
    }
}

/// Best-effort restore sequences, used by both the drop guard and panics.
fn teardown_sequences(colors: SavedColors) -> String {
    let caps = Capabilities::text_only();
    format!(
        "{}{}",
        structural_teardown_sequences(),
        color_restore_sequences(colors, &caps)
    )
}

/// State the panic hook needs to clean up without borrowing the guard.
#[derive(Debug, Clone)]
struct PanicState {
    colors: SavedColors,
    caps: Capabilities,
    pixel_mode: PixelMode,
}

/// The live terminal state, shared with the panic hook.
static PANIC_STATE: Mutex<Option<PanicState>> = Mutex::new(None);

/// The one cleanup effect set shared by clean exit and the panic hook.
///
/// Colors restore only when they were managed; progress, focus reporting, an
/// open hyperlink, and graphics cleanup are requested and filtered through the
/// resolved `PixelMode`, so graphics-off policy and unusable capabilities emit
/// no graphics cleanup escapes. Clean exit and panic use the same set.
pub(crate) fn cleanup_effects(
    colors: SavedColors,
    caps: &Capabilities,
    pixel_mode: PixelMode,
) -> Vec<Effect> {
    let mut cleanup = Vec::new();
    if colors.managed {
        for (slot, saved) in [
            (ColorSlot::Foreground, colors.foreground),
            (ColorSlot::Background, colors.background),
        ] {
            cleanup.push(Effect::RestoreDefaultColor { slot, saved });
        }
        for (index, saved) in colors.palette.iter().copied().enumerate() {
            cleanup.push(Effect::RestorePaletteColor {
                index: index as u8,
                color: saved,
            });
        }
        cleanup.push(Effect::RestoreCursorColor(colors.cursor));
        cleanup.push(Effect::RestoreSelectionColors {
            fg: colors.selection_fg,
            bg: colors.selection_bg,
        });
    }
    cleanup.push(Effect::SetProgress(ProgressState::Clear));
    cleanup.push(Effect::SetFocusReporting(false));
    cleanup.push(Effect::ResetHyperlink);
    cleanup.push(Effect::CleanupGraphics);
    cleanup.retain(|effect| effects::sequence_for(effect, caps, pixel_mode).is_some());
    cleanup
}

/// Sequences the panic hook writes: structural teardown plus the shared
/// cleanup effect set.
fn panic_teardown_sequences(state: Option<PanicState>) -> String {
    let Some(state) = state else {
        return structural_teardown_sequences();
    };
    let mut out = structural_teardown_sequences();
    for effect in cleanup_effects(state.colors, &state.caps, state.pixel_mode) {
        if let Some(sequence) = effects::sequence_for(&effect, &state.caps, state.pixel_mode) {
            out.push_str(&sequence);
        }
    }
    out
}

/// Installs the panic hook exactly once.
fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            let state = PANIC_STATE.lock().ok().and_then(|state| state.clone());
            let mut stdout = io::stdout();
            let _ = stdout.write_all(panic_teardown_sequences(state).as_bytes());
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
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return SavedColors::managed_empty();
    }

    let wrote = {
        let mut stdout = io::stdout();
        stdout
            .write_all(ownership_query_sequence().as_bytes())
            .and_then(|_| stdout.flush())
            .is_ok()
    };
    if !wrote {
        return SavedColors::managed_empty();
    }

    let _ = terminal::enable_raw_mode();
    let mut buffer = Vec::new();
    let deadline = Instant::now() + COLOR_QUERY_TIMEOUT;
    let mut raw = [0u8; 1024];
    while Instant::now() < deadline && buffer.len() < 8192 {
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

    parse_saved_colors(&String::from_utf8_lossy(&buffer))
}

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

pub const COLOR_QUERY_TIMEOUT: Duration = Duration::from_millis(150);

/// Owns the terminal while the TUI runs and restores it on drop.
pub struct TerminalGuard {
    keyboard_enhanced: bool,
    restored: bool,
    effects: Effects,
    graphics_policy: GraphicsMode,
    /// Whether this guard emitted `EnableMouseCapture` and must undo it.
    mouse_captured: bool,
}

/// Emits mouse capture setup only when configured.
fn write_mouse_capture_setup(stdout: &mut impl Write, enabled: bool) -> io::Result<()> {
    if enabled {
        execute!(stdout, EnableMouseCapture)?;
    }
    Ok(())
}

/// Emits mouse capture teardown only when this guard enabled it, so a terminal
/// whose own mouse mode was never captured keeps it after exit.
fn write_mouse_capture_restore(stdout: &mut impl Write, enabled: bool) -> io::Result<()> {
    if enabled {
        execute!(stdout, DisableMouseCapture)?;
    }
    Ok(())
}

impl TerminalGuard {
    /// Takes ownership of the terminal.
    ///
    /// When `manage_colors` is false the OSC 10/11 takeover is skipped
    /// entirely (including the query). When `mouse_capture` is false the
    /// terminal keeps its native drag selection and wheel scrolling, so
    /// in-app mouse interactions do not fire. Non-cell escapes flow through
    /// [`Effects`]; the emitter starts with the resolved pixel mode for the
    /// configured `graphics_policy` and text-only capabilities, and
    /// [`Self::set_capabilities`] re-resolves it when the probe finishes.
    pub fn enter(
        manage_colors: bool,
        graphics_policy: GraphicsMode,
        mouse_capture: bool,
    ) -> io::Result<Self> {
        install_panic_hook();

        let caps = Capabilities::text_only();
        let pixel_mode = PixelMode::resolve(graphics_policy, &caps);
        let mut effects = Effects::new(Box::new(TerminalSink), caps, pixel_mode, manage_colors);

        let saved = if manage_colors {
            let captured = query_default_colors();
            apply_brand_colors(&mut effects, &captured);
            captured
        } else {
            SavedColors::default()
        };

        if let Ok(mut shared) = PANIC_STATE.lock() {
            *shared = Some(PanicState {
                colors: saved,
                caps: effects.capabilities().clone(),
                pixel_mode: effects.pixel_mode(),
            });
        }

        let setup = (|| -> io::Result<bool> {
            terminal::enable_raw_mode()?;
            let mut stdout = io::stdout();
            execute!(stdout, EnterAlternateScreen)?;
            write_mouse_capture_setup(&mut stdout, mouse_capture)?;
            execute!(stdout, EnableBracketedPaste, Hide)?;
            let enhanced = terminal::supports_keyboard_enhancement().unwrap_or(false);
            if enhanced {
                execute!(
                    stdout,
                    PushKeyboardEnhancementFlags(
                        KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                            | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                    )
                )?;
            }
            stdout.flush()?;
            Ok(enhanced)
        })();

        match setup {
            Ok(keyboard_enhanced) => Ok(Self {
                keyboard_enhanced,
                restored: false,
                effects,
                graphics_policy,
                mouse_captured: mouse_capture,
            }),
            Err(error) => {
                let mut stdout = io::stdout();
                let _ = stdout.write_all(teardown_sequences(saved).as_bytes());
                let _ = stdout.flush();
                let _ = terminal::disable_raw_mode();
                if let Ok(mut shared) = PANIC_STATE.lock() {
                    *shared = None;
                }
                Err(error)
            }
        }
    }

    pub fn set_capabilities(&mut self, caps: Capabilities) {
        let pixel_mode = PixelMode::resolve(self.graphics_policy, &caps);
        self.effects.set_capabilities(caps.clone());
        self.effects.set_pixel_mode(pixel_mode);
        if let Ok(mut shared) = PANIC_STATE.lock() {
            if let Some(state) = shared.as_mut() {
                state.caps = caps;
                state.pixel_mode = pixel_mode;
            }
        }
    }

    /// Applies the frame's resolved pixel-mode decision to both the emitter
    /// and the panic teardown state.
    pub fn set_pixel_mode(&mut self, pixel_mode: PixelMode) {
        self.effects.set_pixel_mode(pixel_mode);
        if let Ok(mut shared) = PANIC_STATE.lock() {
            if let Some(state) = shared.as_mut() {
                state.pixel_mode = pixel_mode;
            }
        }
    }

    pub fn effects_mut(&mut self) -> &mut Effects {
        &mut self.effects
    }

    pub fn effects(&self) -> &Effects {
        &self.effects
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
        let _ = execute!(stdout, DisableBracketedPaste);
        let _ = write_mouse_capture_restore(&mut stdout, self.mouse_captured);
        let _ = execute!(stdout, LeaveAlternateScreen, Show);
        // Default colors and graphics are owned by the effects seam; cleanup is
        // idempotent and safe to run after a panic or a second call.
        self.effects.cleanup();
        let _ = stdout.flush();
        let _ = terminal::disable_raw_mode();
        if let Ok(mut shared) = PANIC_STATE.lock() {
            *shared = None;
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

    static PANIC_STATE_TEST_LOCK: Mutex<()> = Mutex::new(());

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
    fn osc52_wraps_in_tmux_passthrough_when_requested() {
        assert_eq!(
            clipboard_sequence_for("hello", false),
            "\x1b]52;c;aGVsbG8=\x07"
        );
        assert_eq!(
            clipboard_sequence_for("hello", true),
            "\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\"
        );
    }

    #[test]
    fn ownership_query_asks_for_palette_cursor_and_selection() {
        let query = ownership_query_sequence();
        for index in 0..16 {
            assert!(
                query.contains(&format!("\x1b]4;{index};?")),
                "missing palette query for index {index}"
            );
        }
        assert!(query.contains("\x1b]10;?"));
        assert!(query.contains("\x1b]11;?"));
        assert!(query.contains("\x1b]12;?"));
        assert!(query.contains("\x1b]17;?"));
        assert!(query.contains("\x1b]19;?"));
    }

    #[test]
    fn parses_palette_cursor_and_selection_responses() {
        let input = concat!(
            "\x1b]10;rgb:1111/2222/3333\x1b\\",
            "\x1b]11;rgb:4444/5555/6666\x07",
            "\x1b]4;0;rgb:0a0a/0d0d/1414\x07",
            "\x1b]4;15;rgb:f2f2/f6f6/fcfc\x1b\\",
            "\x1b]12;rgb:aaaa/bbbb/cccc\x07",
            "\x1b]17;rgb:0101/0202/0303\x07",
            "\x1b]19;rgb:0404/0505/0606\x07",
        );
        let saved = parse_saved_colors(input);
        assert_eq!(saved.foreground, Some(Rgb::new(0x11, 0x22, 0x33)));
        assert_eq!(saved.background, Some(Rgb::new(0x44, 0x55, 0x66)));
        assert_eq!(saved.palette[0], Some(Rgb::new(0x0a, 0x0d, 0x14)));
        assert_eq!(saved.palette[15], Some(Rgb::new(0xf2, 0xf6, 0xfc)));
        assert_eq!(saved.palette[1], None);
        assert_eq!(saved.cursor, Some(Rgb::new(0xaa, 0xbb, 0xcc)));
        assert_eq!(saved.selection_fg, Some(Rgb::new(1, 2, 3)));
        assert_eq!(saved.selection_bg, Some(Rgb::new(4, 5, 6)));
        assert!(saved.managed);
    }

    #[test]
    fn malformed_ownership_responses_are_ignored() {
        let saved = parse_saved_colors("\x1b]4;99;rgb:ffff/0000/0000\x07\x1b]4;1;nope\x07");
        assert_eq!(saved, SavedColors::managed_empty());
    }

    #[test]
    fn apply_brand_colors_owns_palette_and_selection_and_restores_originals() {
        let mut emitter = Effects::new(
            Box::new(effects::RecordingSink::default()),
            Capabilities::text_only(),
            PixelMode::TextOnly,
            true,
        );
        let saved = SavedColors {
            foreground: Some(Rgb::new(1, 2, 3)),
            background: Some(Rgb::new(4, 5, 6)),
            palette: std::array::from_fn(|index| {
                (index % 2 == 0).then(|| Rgb::new(index as u8, 0, 0))
            }),
            cursor: Some(Rgb::new(7, 8, 9)),
            selection_fg: Some(Rgb::new(10, 11, 12)),
            selection_bg: Some(Rgb::new(13, 14, 15)),
            managed: true,
        };

        apply_brand_colors(&mut emitter, &saved);
        let sets = emitter
            .recording_effects()
            .expect("recording sink")
            .to_vec();
        assert_eq!(
            sets.iter()
                .filter(|effect| matches!(effect, Effect::SetPaletteColor { .. }))
                .count(),
            16
        );
        assert!(
            !sets
                .iter()
                .any(|effect| matches!(effect, Effect::SetCursorColor(_))),
            "the terminal cursor color stays the user's own"
        );
        assert!(sets.contains(&Effect::SetSelectionColors {
            fg: Rgb::from_color(theme::SELECTION_FG).unwrap(),
            bg: Rgb::from_color(theme::SELECTION_BG).unwrap(),
        }));

        emitter.cleanup();
        let all = emitter.recording_effects().expect("recording sink");
        assert!(
            !all.iter()
                .any(|effect| matches!(effect, Effect::RestoreCursorColor(_))),
            "an untouched cursor color needs no restore"
        );
        assert!(all.contains(&Effect::RestoreSelectionColors {
            fg: Some(Rgb::new(10, 11, 12)),
            bg: Some(Rgb::new(13, 14, 15)),
        }));
        assert_eq!(
            all.iter()
                .filter(|effect| matches!(effect, Effect::RestorePaletteColor { .. }))
                .count(),
            16
        );
        assert!(all.contains(&Effect::RestorePaletteColor {
            index: 0,
            color: Some(Rgb::new(0, 0, 0)),
        }));
    }

    #[test]
    fn teardown_restores_palette_cursor_and_selection() {
        let mut saved = SavedColors::managed_empty();
        saved.foreground = Some(Rgb::new(0x12, 0x34, 0x56));
        saved.palette[1] = Some(Rgb::new(1, 2, 3));
        saved.cursor = Some(Rgb::new(4, 5, 6));
        saved.selection_fg = Some(Rgb::new(7, 8, 9));
        saved.selection_bg = Some(Rgb::new(10, 11, 12));

        let seq = teardown_sequences(saved);
        assert!(seq.contains("\x1b]4;1;rgb:0101/0202/0303"));
        assert!(seq.contains("\x1b]12;rgb:0404/0505/0606"));
        assert!(seq.contains("\x1b]17;rgb:0707/0808/0909"));
        assert!(seq.contains("\x1b]19;rgb:0a0a/0b0b/0c0c"));
        // Unreported entries reset to the terminal default instead.
        assert!(seq.contains("\x1b]104;0\x07"));
    }

    #[test]
    fn panic_teardown_restores_ownership_after_structural_teardown() {
        let mut colors = SavedColors::managed_empty();
        colors.palette[2] = Some(Rgb::new(0xaa, 0xbb, 0xcc));
        colors.cursor = Some(Rgb::new(0x11, 0x22, 0x33));
        let state = PanicState {
            colors,
            caps: Capabilities::text_only(),
            pixel_mode: PixelMode::TextOnly,
        };
        let seq = panic_teardown_sequences(Some(state));
        assert!(seq.contains("\x1b[?1049l"));
        assert!(seq.contains("\x1b]4;2;rgb:aaaa/bbbb/cccc"));
        assert!(seq.contains("\x1b]12;rgb:1111/2222/3333"));
    }

    #[test]
    fn panic_teardown_clears_progress_and_focus_reporting() {
        let state = PanicState {
            colors: SavedColors::default(),
            caps: Capabilities {
                progress_osc: true,
                focus_reporting: true,
                ..Capabilities::default()
            },
            pixel_mode: PixelMode::TextOnly,
        };
        let seq = panic_teardown_sequences(Some(state));
        assert!(seq.contains("\x1b]9;4;0\x07"));
        assert!(seq.contains("\x1b[?1004l"));
    }

    #[test]
    fn graphics_policy_off_suppresses_cleanup_and_panic_graphics_on_capable_caps() {
        let caps = Capabilities {
            kitty_graphics: true,
            progress_osc: true,
            ..Capabilities::default()
        };
        let policy_off = PixelMode::resolve(GraphicsMode::Off, &caps);
        let cleanup = cleanup_effects(SavedColors::default(), &caps, policy_off);
        assert!(
            cleanup
                .iter()
                .all(|effect| !matches!(effect, Effect::Graphics(_) | Effect::CleanupGraphics)),
            "graphics-off cleanup emits no graphics escapes: {cleanup:?}"
        );

        let state = PanicState {
            colors: SavedColors::default(),
            caps,
            pixel_mode: policy_off,
        };
        let seq = panic_teardown_sequences(Some(state));
        assert!(
            !seq.contains("\x1b_G"),
            "graphics-off panic teardown emits no graphics escape: {seq:?}"
        );
    }

    #[test]
    fn effects_constructed_with_off_policy_suppress_cleanup_before_first_draw() {
        let caps = Capabilities {
            kitty_graphics: true,
            progress_osc: true,
            ..Capabilities::default()
        };
        let pixel_mode = PixelMode::resolve(GraphicsMode::Off, &caps);
        let mut emitter = Effects::new(
            Box::new(effects::RecordingSink::default()),
            caps,
            pixel_mode,
            false,
        );
        emitter.cleanup();
        let recorded = emitter.recording_effects().unwrap();
        assert!(
            recorded
                .iter()
                .all(|effect| !matches!(effect, Effect::Graphics(_) | Effect::CleanupGraphics)),
            "cleanup before any draw follows the configured policy: {recorded:?}"
        );
    }

    #[test]
    fn guard_resolves_probed_caps_with_configured_policy_before_first_draw() {
        let _panic_guard = PANIC_STATE_TEST_LOCK.lock().unwrap();
        let caps = Capabilities {
            kitty_graphics: true,
            progress_osc: true,
            ..Capabilities::default()
        };
        {
            let mut shared = PANIC_STATE.lock().unwrap();
            *shared = Some(PanicState {
                colors: SavedColors::default(),
                caps: Capabilities::text_only(),
                pixel_mode: PixelMode::TextOnly,
            });
        }
        let mut guard = TerminalGuard {
            keyboard_enhanced: false,
            restored: true,
            effects: Effects::new(
                Box::new(effects::RecordingSink::default()),
                Capabilities::text_only(),
                PixelMode::TextOnly,
                false,
            ),
            graphics_policy: GraphicsMode::Off,
            mouse_captured: false,
        };
        guard.set_capabilities(caps);
        assert_eq!(guard.effects().pixel_mode(), PixelMode::TextOnly);
        guard.effects_mut().cleanup();
        let recorded = guard.effects_mut().recording_effects().unwrap().to_vec();
        let panic_mode = PANIC_STATE.lock().unwrap().as_ref().unwrap().pixel_mode;
        *PANIC_STATE.lock().unwrap() = None;
        assert!(
            recorded
                .iter()
                .all(|effect| !matches!(effect, Effect::Graphics(_) | Effect::CleanupGraphics)),
            "cleanup before the first draw follows graphics=off on capable caps: {recorded:?}"
        );
        assert_eq!(panic_mode, PixelMode::TextOnly);
    }

    #[test]
    fn live_pixel_mode_toggle_updates_panic_teardown() {
        let _panic_guard = PANIC_STATE_TEST_LOCK.lock().unwrap();
        let caps = Capabilities {
            kitty_graphics: true,
            progress_osc: true,
            ..Capabilities::default()
        };
        let active = PixelMode::resolve(GraphicsMode::Auto, &caps);
        let off = PixelMode::resolve(GraphicsMode::Off, &caps);
        {
            let mut shared = PANIC_STATE.lock().unwrap();
            *shared = Some(PanicState {
                colors: SavedColors::default(),
                caps: caps.clone(),
                pixel_mode: active,
            });
        }
        let mut guard = TerminalGuard {
            keyboard_enhanced: false,
            restored: true,
            effects: Effects::new(
                Box::new(effects::RecordingSink::default()),
                caps,
                active,
                false,
            ),
            graphics_policy: GraphicsMode::Auto,
            mouse_captured: false,
        };
        guard.set_pixel_mode(off);
        let state = PANIC_STATE.lock().unwrap().clone();
        *PANIC_STATE.lock().unwrap() = None;
        let seq = panic_teardown_sequences(state);
        assert!(
            !seq.contains("\x1b_G"),
            "panic teardown after live toggle-off emits no graphics escape: {seq:?}"
        );
    }

    #[test]
    fn teardown_ctrl_and_quit_do_not_touch_chrome_on_text_only() {
        // Text-only terminals simply get no chrome sequences.
        let state = PanicState {
            colors: SavedColors::default(),
            caps: Capabilities::text_only(),
            pixel_mode: PixelMode::TextOnly,
        };
        let seq = panic_teardown_sequences(Some(state));
        assert!(!seq.contains("\x1b]9;4;"));
        assert!(!seq.contains("\x1b[?1004l"));
    }

    #[test]
    fn teardown_leaves_alternate_screen_and_restores_colors() {
        let saved = SavedColors {
            foreground: Some(Rgb::new(0x12, 0x34, 0x56)),
            ..SavedColors::managed_empty()
        };
        let seq = teardown_sequences(saved);
        assert!(seq.contains("\x1b[?1049l"));
        assert!(seq.contains("\x1b[?2004l"));
        assert!(seq.contains("\x1b]10;rgb:1212/3434/5656"));
        assert!(seq.contains("\x1b]111\x07"));
    }

    #[test]
    fn clean_exit_and_panic_emit_the_same_cleanup_set() {
        let caps = Capabilities {
            kitty_graphics: true,
            progress_osc: true,
            focus_reporting: true,
            hyperlinks: true,
            ..Capabilities::default()
        };
        let saved = SavedColors {
            foreground: Some(Rgb::new(1, 2, 3)),
            background: Some(Rgb::new(4, 5, 6)),
            palette: std::array::from_fn(|index| Some(Rgb::new(index as u8, 1, 2))),
            cursor: Some(Rgb::new(7, 8, 9)),
            selection_fg: Some(Rgb::new(10, 11, 12)),
            selection_bg: Some(Rgb::new(13, 14, 15)),
            managed: true,
        };
        let active = PixelMode::resolve(GraphicsMode::Auto, &caps);
        let mut emitter = Effects::new(
            Box::new(effects::RecordingSink::default()),
            caps.clone(),
            active,
            true,
        );
        emitter.set_default_color(
            ColorSlot::Foreground,
            Rgb::new(20, 20, 20),
            saved.foreground,
        );
        emitter.set_default_color(
            ColorSlot::Background,
            Rgb::new(21, 21, 21),
            saved.background,
        );
        for (index, color) in saved.palette.iter().copied().enumerate() {
            emitter.set_palette_color(index as u8, Rgb::new(30, 30, 30), color);
        }
        emitter.set_cursor_color(Rgb::new(31, 31, 31), saved.cursor);
        emitter.set_selection_colors(
            Rgb::new(32, 32, 32),
            Rgb::new(33, 33, 33),
            saved.selection_fg,
            saved.selection_bg,
        );
        let before = emitter.recording_effects().unwrap().len();
        emitter.cleanup();
        let clean_exit = emitter.recording_effects().unwrap()[before..].to_vec();

        assert_eq!(clean_exit, cleanup_effects(saved, &caps, active));
    }

    #[test]
    fn mouse_capture_helpers_emit_setup_and_restore_only_when_enabled() {
        let mut setup = Vec::new();
        write_mouse_capture_setup(&mut setup, true).unwrap();
        assert!(!setup.is_empty());
        assert!(String::from_utf8_lossy(&setup).contains("\x1b[?1000h"));

        let mut no_setup = Vec::new();
        write_mouse_capture_setup(&mut no_setup, false).unwrap();
        assert!(no_setup.is_empty());

        let mut restore = Vec::new();
        write_mouse_capture_restore(&mut restore, true).unwrap();
        assert!(!restore.is_empty());
        assert!(String::from_utf8_lossy(&restore).contains("\x1b[?1000l"));

        let mut no_restore = Vec::new();
        write_mouse_capture_restore(&mut no_restore, false).unwrap();
        assert!(no_restore.is_empty());
    }

    #[test]
    fn unmanaged_teardown_does_not_touch_colors() {
        let seq = teardown_sequences(SavedColors::default());
        assert!(!seq.contains("\x1b]10;"));
        assert!(!seq.contains("\x1b]11"));
        assert!(!seq.contains("\x1b]110"));
    }
}
