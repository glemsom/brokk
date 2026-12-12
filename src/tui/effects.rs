//! Terminal effects seam: capability profile + the one place that turns
//! intent into non-cell escape sequences.
//!
//! Render code never writes escapes. It emits [`Effect`] values through
//! [`Effects`], which gates each effect on the probed [`Capabilities`] and on
//! `manage_colors`, then hands it to an [`EffectSink`]. Production uses
//! [`TerminalSink`]; tests use [`RecordingSink`] and assert behavior without a
//! real terminal.
//!
//! Capability probing is advisory and bounded: [`probe`] waits at most
//! [`PROBE_TIMEOUT`], and missing, malformed, or slow replies fall back to
//! [`Capabilities::text_only`]. Results are logged through `tracing` without
//! raw replies, so secrets can never leak.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IsTerminal, Read, Write};
use std::time::{Duration, Instant};

use super::terminal::{restore_color_sequence, set_color_sequence, ColorSlot, Rgb};

/// Pixel size of one terminal cell.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CellSize {
    /// Cell width in pixels.
    pub width: u16,
    /// Cell height in pixels.
    pub height: u16,
}

/// Terminal capabilities discovered by the one-shot probe.
///
/// Everything defaults to `false`/`None`: text-only is always safe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// Kitty graphics protocol (images).
    pub kitty_graphics: bool,
    /// Unicode placeholder cells for scrolling images.
    pub unicode_placeholders: bool,
    /// Animated image transmission.
    pub graphics_animation: bool,
    /// Shared-memory image transmission.
    pub shared_memory: bool,
    /// Kitty clipboard paste events.
    pub clipboard_paste: bool,
    /// `CSI ? 2026` synchronized output.
    pub synchronized_output: bool,
    /// `OSC 9;4` progress reporting.
    pub progress_osc: bool,
    /// `OSC 8` hyperlinks.
    pub hyperlinks: bool,
    /// Kitty pointer shapes (`OSC 22`).
    pub pointer_shapes: bool,
    /// Text sizing protocol.
    pub text_sizing: bool,
    /// Focus in/out reporting (`CSI ? 1004`).
    pub focus_reporting: bool,
    /// Cell size in pixels, when the terminal reported it.
    pub cell_size: Option<CellSize>,
    /// Active multiplexer, `"tmux"` or `"zellij"`.
    pub multiplexer: Option<String>,
}

impl Capabilities {
    /// The conservative profile: no optional escapes at all.
    pub fn text_only() -> Self {
        Self::default()
    }

    /// Whether pixel graphics can be shown. A multiplexer always disables them
    /// for this ticket; text remains the source of truth.
    pub fn is_graphics_usable(&self) -> bool {
        self.kitty_graphics && self.multiplexer.is_none()
    }

    /// Parses the raw probe reply buffer and environment into a profile.
    ///
    /// At least one recognized reply is required before anything beyond the
    /// detected multiplexer is enabled. That makes empty/timeout/malformed
    /// replies degrade to text-only even on a terminal whose `$TERM` looks
    /// modern.
    pub fn from_probe_replies(replies: &str, env: ProbeEnv) -> Self {
        let mut caps = Self::default();
        caps.multiplexer = env.multiplexer.clone().or_else(|| env.detect_multiplexer());

        let family = env.family();
        let sync = decrqm_supported(replies, 2026);
        let focus = decrqm_supported(replies, 1004);
        let graphics_query = replies.contains("\x1b_G");
        let graphics_ok = replies.contains("\x1b_Gi=31;OK");
        let cell_size = parse_cell_size(replies);
        let recognized = sync.is_some() || focus.is_some() || graphics_query || cell_size.is_some();

        if !recognized {
            return caps;
        }

        let modern = matches!(family, TerminalFamily::Kitty | TerminalFamily::Ghostty);
        caps.synchronized_output = sync.unwrap_or(modern);
        caps.focus_reporting = focus.unwrap_or(modern);
        caps.kitty_graphics = if graphics_query { graphics_ok } else { modern };
        caps.cell_size = cell_size;

        match family {
            TerminalFamily::Kitty => {
                caps.unicode_placeholders = modern;
                caps.graphics_animation = modern;
                caps.shared_memory = modern;
                caps.clipboard_paste = modern;
                caps.progress_osc = modern;
                caps.hyperlinks = modern;
                caps.pointer_shapes = modern;
                caps.text_sizing = modern;
            }
            TerminalFamily::Ghostty => {
                caps.unicode_placeholders = modern;
                caps.graphics_animation = modern;
                caps.shared_memory = modern;
                caps.clipboard_paste = modern;
                caps.progress_osc = modern;
                caps.hyperlinks = modern;
                caps.pointer_shapes = modern;
                caps.text_sizing = false;
            }
            TerminalFamily::Unknown => {}
        }
        caps
    }
}

/// Environment inputs that shape the probe profile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeEnv {
    /// `$TERM`.
    pub term: Option<String>,
    /// `$TERM_PROGRAM`.
    pub term_program: Option<String>,
    /// Explicit multiplexer override; otherwise inferred from `$TERM`.
    pub multiplexer: Option<String>,
}

impl ProbeEnv {
    /// Reads the current process environment.
    pub fn from_process() -> Self {
        let term = std::env::var("TERM").ok();
        let term_program = std::env::var("TERM_PROGRAM").ok();
        let multiplexer = if std::env::var_os("TMUX").is_some() {
            Some("tmux".to_string())
        } else if std::env::var_os("ZELLIJ").is_some() {
            Some("zellij".to_string())
        } else {
            None
        };
        Self {
            term,
            term_program,
            multiplexer,
        }
    }

    fn detect_multiplexer(&self) -> Option<String> {
        let term = self.term.as_deref().unwrap_or_default();
        if term.starts_with("tmux") || term.starts_with("screen") {
            Some("tmux".to_string())
        } else if term.starts_with("zellij") {
            Some("zellij".to_string())
        } else {
            None
        }
    }

    fn family(&self) -> TerminalFamily {
        let term = self
            .term
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let program = self
            .term_program
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if program == "ghostty" || term.contains("ghostty") {
            TerminalFamily::Ghostty
        } else if program == "kitty" || term.contains("kitty") {
            TerminalFamily::Kitty
        } else {
            TerminalFamily::Unknown
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalFamily {
    Kitty,
    Ghostty,
    Unknown,
}

/// Parses a DECRQM (`CSI ? Ps $ p`) answer such as `ESC [ ? 2026 ; 1 $ y`.
fn decrqm_supported(replies: &str, mode: u16) -> Option<bool> {
    let needle = format!("\x1b[?{mode};");
    let start = replies.find(&needle)?;
    let after = &replies[start + needle.len()..];
    let end = after.find('$')?;
    match &after[..end] {
        // 1 = set, 2 = reset (both mean implemented).
        "1" | "2" => Some(true),
        // 0 = not recognized, 3/4 = permanently/permanently reset.
        "0" | "3" | "4" => Some(false),
        _ => None,
    }
}

/// Parses a `CSI 6 ; height ; width t` cell-size report.
fn parse_cell_size(replies: &str) -> Option<CellSize> {
    let needle = "\x1b[6;";
    let start = replies.find(needle)?;
    let after = &replies[start + needle.len()..];
    let end = after.find('t')?;
    let mut parts = after[..end].split(';');
    let height = parts.next()?.parse::<u16>().ok()?;
    let width = parts.next()?.parse::<u16>().ok()?;
    Some(CellSize { width, height })
}

/// How long the one-shot capability probe may wait for replies.
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// Queries emitted by [`probe`]. Text terminals ignore the unknown ones.
fn probe_query_sequence() -> String {
    let mut out = String::new();
    // DECRQM for synchronized output and focus reporting.
    out.push_str("\x1b[?2026$p\x1b[?1004$p");
    // Cell size in pixels, primary device attributes, kitty graphics query.
    out.push_str("\x1b[16t\x1b[c");
    out.push_str("\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
    out
}

/// Runs the capability probe once, bounded by [`PROBE_TIMEOUT`].
///
/// Call this after entering the alternate screen. It never blocks longer than
/// the timeout, and any failure yields [`Capabilities::text_only`].
pub fn probe() -> Capabilities {
    let env = ProbeEnv::from_process();
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Capabilities::from_probe_replies("", env);
    }

    let wrote = {
        let mut stdout = io::stdout();
        stdout
            .write_all(probe_query_sequence().as_bytes())
            .and_then(|_| stdout.flush())
            .is_ok()
    };
    if !wrote {
        tracing::debug!("terminal capability probe: could not write query");
        return Capabilities::from_probe_replies("", env);
    }

    let replies = read_replies(PROBE_TIMEOUT, 4096);
    let text = String::from_utf8_lossy(&replies);
    let caps = Capabilities::from_probe_replies(&text, env);
    tracing::debug!(
        kitty_graphics = caps.kitty_graphics,
        synchronized_output = caps.synchronized_output,
        focus_reporting = caps.focus_reporting,
        multiplexer = ?caps.multiplexer,
        "terminal capability probe complete"
    );
    caps
}

/// Reads whatever replies arrive before `timeout`, capped at `max_bytes`.
fn read_replies(timeout: Duration, max_bytes: usize) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    let mut buffer = Vec::new();
    let mut raw = [0u8; 256];
    while Instant::now() < deadline && buffer.len() < max_bytes {
        if !stdin_ready(deadline) {
            break;
        }
        match io::stdin().read(&mut raw) {
            Ok(0) => break,
            Ok(n) => buffer.extend_from_slice(&raw[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    buffer
}

/// Polls stdin for readability until `deadline` (bounded by 25 ms slices).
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

/// Progress value for `OSC 9;4`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressState {
    /// No measurable percentage yet.
    Indeterminate,
    /// Percentage in `0..=100`.
    Normal(u8),
    /// The task failed.
    Error,
    /// Remove any progress indicator.
    Clear,
}

/// Mouse pointer shape (`OSC 22`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerShape {
    /// Terminal default.
    Default,
    /// Hand/pointer cursor.
    Pointer,
    /// Text/I-beam cursor.
    Text,
}

/// One unit of terminal intent. Every non-cell escape the TUI needs is here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Start a synchronized-output frame.
    BeginSynchronizedOutput,
    /// End a synchronized-output frame.
    EndSynchronizedOutput,
    /// Set a terminal default color.
    SetDefaultColor {
        /// Which default.
        slot: ColorSlot,
        /// The new color.
        color: Rgb,
    },
    /// Restore a terminal default color (reset when `saved` is `None`).
    RestoreDefaultColor {
        /// Which default.
        slot: ColorSlot,
        /// Previously captured color.
        saved: Option<Rgb>,
    },
    /// Set palette entry `index`.
    SetPaletteColor {
        /// Palette index.
        index: u8,
        /// The new color.
        color: Rgb,
    },
    /// Restore palette entry `index`.
    RestorePaletteColor {
        /// Palette index.
        index: u8,
        /// Previously captured color.
        color: Option<Rgb>,
    },
    /// Set the cursor color.
    SetCursorColor(Rgb),
    /// Restore the cursor color.
    RestoreCursorColor(Option<Rgb>),
    /// Set selection foreground/background.
    SetSelectionColors {
        /// Selection foreground.
        fg: Rgb,
        /// Selection background.
        bg: Rgb,
    },
    /// Restore selection colors.
    RestoreSelectionColors {
        /// Previously captured foreground.
        fg: Option<Rgb>,
        /// Previously captured background.
        bg: Option<Rgb>,
    },
    /// Set the window title.
    SetTitle(String),
    /// Report progress.
    SetProgress(ProgressState),
    /// A desktop notification.
    Notify {
        /// Notification title.
        title: String,
        /// Notification body.
        body: String,
    },
    /// Set the mouse pointer shape.
    SetPointerShape(PointerShape),
    /// Enable or disable focus reporting.
    SetFocusReporting(bool),
    /// An opaque kitty-graphics sequence built by the graphics layer.
    Graphics(String),
    /// Delete all graphics placements.
    CleanupGraphics,
}

/// Where effects are written. Tests supply a recording implementation.
pub trait EffectSink: Send {
    /// Writes one effect.
    fn emit(&mut self, effect: &Effect) -> io::Result<()>;

    /// Downcast hook used by test helpers; production sinks return `None`.
    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        None
    }
}

/// A sink that only records effects, used by tests.
#[derive(Debug, Default)]
pub struct RecordingSink {
    /// Every emitted effect, in order.
    pub effects: Vec<Effect>,
}

impl EffectSink for RecordingSink {
    fn emit(&mut self, effect: &Effect) -> io::Result<()> {
        self.effects.push(effect.clone());
        Ok(())
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}

/// The production sink: writes sequences to stdout.
#[derive(Debug, Default)]
pub struct TerminalSink;

impl EffectSink for TerminalSink {
    fn emit(&mut self, effect: &Effect) -> io::Result<()> {
        let Some(sequence) = sequence_unchecked(effect) else {
            return Ok(());
        };
        let mut stdout = io::stdout();
        stdout.write_all(sequence.as_bytes())?;
        stdout.flush()
    }
}

/// Builds the escape sequence for `effect` when `caps` allow it.
///
/// Pure: tests assert exact bytes without a terminal. `manage_colors` is an
/// [`Effects`] concern, so color builders always return a sequence here.
pub fn sequence_for(effect: &Effect, caps: &Capabilities) -> Option<String> {
    let supported = match effect {
        Effect::BeginSynchronizedOutput | Effect::EndSynchronizedOutput => caps.synchronized_output,
        Effect::SetProgress(_) => caps.progress_osc,
        Effect::SetPointerShape(_) => caps.pointer_shapes,
        Effect::SetFocusReporting(_) => caps.focus_reporting,
        Effect::Graphics(_) | Effect::CleanupGraphics => caps.is_graphics_usable(),
        _ => true,
    };
    if supported {
        sequence_unchecked(effect)
    } else {
        None
    }
}

/// Builds a sequence without consulting capabilities.
fn sequence_unchecked(effect: &Effect) -> Option<String> {
    Some(match effect {
        Effect::BeginSynchronizedOutput => "\x1b[?2026h".to_string(),
        Effect::EndSynchronizedOutput => "\x1b[?2026l".to_string(),
        Effect::SetDefaultColor { slot, color } => set_color_sequence(*slot, *color),
        Effect::RestoreDefaultColor { slot, saved } => restore_color_sequence(*slot, *saved),
        Effect::SetPaletteColor { index, color } => format!(
            "\x1b]4;{index};rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x07",
            color.r, color.r, color.g, color.g, color.b, color.b
        ),
        Effect::RestorePaletteColor { index, color } => match color {
            Some(color) => format!(
                "\x1b]4;{index};rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x07",
                color.r, color.r, color.g, color.g, color.b, color.b
            ),
            None => format!("\x1b]104;{index}\x07"),
        },
        Effect::SetCursorColor(color) => format!(
            "\x1b]12;rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x07",
            color.r, color.r, color.g, color.g, color.b, color.b
        ),
        Effect::RestoreCursorColor(color) => match color {
            Some(color) => format!(
                "\x1b]12;rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x07",
                color.r, color.r, color.g, color.g, color.b, color.b
            ),
            None => "\x1b]112\x07".to_string(),
        },
        Effect::SetSelectionColors { fg, bg } => format!(
            "\x1b]17;rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x07\
             \x1b]19;rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x07",
            fg.r, fg.r, fg.g, fg.g, fg.b, fg.b, bg.r, bg.r, bg.g, bg.g, bg.b, bg.b
        ),
        Effect::RestoreSelectionColors { fg, bg } => {
            let mut out = String::new();
            match fg {
                Some(color) => out.push_str(&format!(
                    "\x1b]17;rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x07",
                    color.r, color.r, color.g, color.g, color.b, color.b
                )),
                None => out.push_str("\x1b]117\x07"),
            }
            match bg {
                Some(color) => out.push_str(&format!(
                    "\x1b]19;rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}\x07",
                    color.r, color.r, color.g, color.g, color.b, color.b
                )),
                None => out.push_str("\x1b]119\x07"),
            }
            out
        }
        Effect::SetTitle(title) => format!("\x1b]0;{}\x07", sanitize_text(title)),
        Effect::SetProgress(state) => match state {
            ProgressState::Indeterminate => "\x1b]9;4;3\x07".to_string(),
            ProgressState::Normal(percent) => {
                format!("\x1b]9;4;1;{}\x07", (*percent).min(100))
            }
            ProgressState::Error => "\x1b]9;4;2;0\x07".to_string(),
            ProgressState::Clear => "\x1b]9;4;0\x07".to_string(),
        },
        Effect::Notify { title, body } => format!(
            "\x1b]9;{}: {}\x07",
            sanitize_text(title),
            sanitize_text(body)
        ),
        Effect::SetPointerShape(shape) => {
            let name = match shape {
                PointerShape::Default => "default",
                PointerShape::Pointer => "pointer",
                PointerShape::Text => "text",
            };
            format!("\x1b]22;{name}\x07")
        }
        Effect::SetFocusReporting(enabled) => {
            if *enabled {
                "\x1b[?1004h".to_string()
            } else {
                "\x1b[?1004l".to_string()
            }
        }
        Effect::Graphics(sequence) => sequence.clone(),
        Effect::CleanupGraphics => "\x1b_Ga=d,d=A\x1b\\".to_string(),
    })
}

/// Strips escape/control characters from user-visible chrome strings.
fn sanitize_text(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn effect_kind(effect: &Effect) -> &'static str {
    match effect {
        Effect::BeginSynchronizedOutput => "begin_synchronized_output",
        Effect::EndSynchronizedOutput => "end_synchronized_output",
        Effect::SetDefaultColor { .. } => "set_default_color",
        Effect::RestoreDefaultColor { .. } => "restore_default_color",
        Effect::SetPaletteColor { .. } => "set_palette_color",
        Effect::RestorePaletteColor { .. } => "restore_palette_color",
        Effect::SetCursorColor(_) => "set_cursor_color",
        Effect::RestoreCursorColor(_) => "restore_cursor_color",
        Effect::SetSelectionColors { .. } => "set_selection_colors",
        Effect::RestoreSelectionColors { .. } => "restore_selection_colors",
        Effect::SetTitle(_) => "set_title",
        Effect::SetProgress(_) => "set_progress",
        Effect::Notify { .. } => "notify",
        Effect::SetPointerShape(_) => "set_pointer_shape",
        Effect::SetFocusReporting(_) => "set_focus_reporting",
        Effect::Graphics(_) => "graphics",
        Effect::CleanupGraphics => "cleanup_graphics",
    }
}

/// Capability-gated effect emitter. Never panics; write failures are logged.
pub struct Effects {
    sink: Box<dyn EffectSink>,
    caps: Capabilities,
    manage_colors: bool,
    cleaned: bool,
    saved_defaults: [Option<Rgb>; 2],
    dirty_defaults: [bool; 2],
    saved_palette: BTreeMap<u8, Option<Rgb>>,
    dirty_palette: BTreeSet<u8>,
    saved_cursor: Option<Rgb>,
    cursor_dirty: bool,
    saved_selection_fg: Option<Rgb>,
    saved_selection_bg: Option<Rgb>,
    selection_dirty: bool,
}

impl Effects {
    /// Creates an emitter for `sink`.
    pub fn new(sink: Box<dyn EffectSink>, caps: Capabilities, manage_colors: bool) -> Self {
        Self {
            sink,
            caps,
            manage_colors,
            cleaned: false,
            saved_defaults: [None, None],
            dirty_defaults: [false, false],
            saved_palette: BTreeMap::new(),
            dirty_palette: BTreeSet::new(),
            saved_cursor: None,
            cursor_dirty: false,
            saved_selection_fg: None,
            saved_selection_bg: None,
            selection_dirty: false,
        }
    }

    /// The current capability profile.
    pub fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    /// Replaces the capability profile (after the probe runs).
    pub fn set_capabilities(&mut self, caps: Capabilities) {
        self.caps = caps;
    }

    /// Sets a default color and remembers the original for cleanup.
    pub fn set_default_color(&mut self, slot: ColorSlot, color: Rgb, saved: Option<Rgb>) {
        self.saved_defaults[slot_index(slot)] = saved;
        self.emit(Effect::SetDefaultColor { slot, color });
    }

    /// Sets one ANSI palette entry and remembers the original for cleanup.
    pub fn set_palette_color(&mut self, index: u8, color: Rgb, saved: Option<Rgb>) {
        if !self.manage_colors {
            return;
        }
        self.saved_palette.insert(index, saved);
        self.emit(Effect::SetPaletteColor { index, color });
    }

    /// Sets the cursor color and remembers the original for cleanup.
    pub fn set_cursor_color(&mut self, color: Rgb, saved: Option<Rgb>) {
        if !self.manage_colors {
            return;
        }
        self.saved_cursor = saved;
        self.emit(Effect::SetCursorColor(color));
    }

    /// Sets the selection foreground/background and remembers the originals.
    pub fn set_selection_colors(
        &mut self,
        fg: Rgb,
        bg: Rgb,
        saved_fg: Option<Rgb>,
        saved_bg: Option<Rgb>,
    ) {
        if !self.manage_colors {
            return;
        }
        self.saved_selection_fg = saved_fg;
        self.saved_selection_bg = saved_bg;
        self.emit(Effect::SetSelectionColors { fg, bg });
    }

    /// Emits `effect` when supported; unsupported effects are silently skipped.
    pub fn emit(&mut self, effect: Effect) {
        if !self.supports(&effect) {
            return;
        }
        self.track(&effect);
        if let Err(error) = self.sink.emit(&effect) {
            tracing::warn!(
                %error,
                kind = effect_kind(&effect),
                "terminal effect write failed"
            );
        }
    }

    /// Starts a synchronized-output frame when supported.
    pub fn begin_frame(&mut self) {
        self.emit(Effect::BeginSynchronizedOutput);
    }

    /// Ends a synchronized-output frame when supported.
    pub fn end_frame(&mut self) {
        self.emit(Effect::EndSynchronizedOutput);
    }

    /// Restores everything this emitter owns. Idempotent.
    pub fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;

        if self.manage_colors {
            for slot in [ColorSlot::Foreground, ColorSlot::Background] {
                let index = slot_index(slot);
                if self.dirty_defaults[index] {
                    self.emit(Effect::RestoreDefaultColor {
                        slot,
                        saved: self.saved_defaults[index],
                    });
                }
            }
            let palette: Vec<u8> = self.dirty_palette.iter().copied().collect();
            for index in palette {
                self.emit(Effect::RestorePaletteColor {
                    index,
                    color: self.saved_palette.get(&index).copied().flatten(),
                });
            }
            if self.cursor_dirty {
                self.emit(Effect::RestoreCursorColor(self.saved_cursor));
            }
            if self.selection_dirty {
                self.emit(Effect::RestoreSelectionColors {
                    fg: self.saved_selection_fg,
                    bg: self.saved_selection_bg,
                });
            }
        }

        self.emit(Effect::CleanupGraphics);
    }

    fn supports(&self, effect: &Effect) -> bool {
        match effect {
            Effect::BeginSynchronizedOutput | Effect::EndSynchronizedOutput => {
                self.caps.synchronized_output
            }
            Effect::SetDefaultColor { .. }
            | Effect::RestoreDefaultColor { .. }
            | Effect::SetPaletteColor { .. }
            | Effect::RestorePaletteColor { .. }
            | Effect::SetCursorColor(_)
            | Effect::RestoreCursorColor(_)
            | Effect::SetSelectionColors { .. }
            | Effect::RestoreSelectionColors { .. } => self.manage_colors,
            Effect::SetProgress(_) => self.caps.progress_osc,
            Effect::SetPointerShape(_) => self.caps.pointer_shapes,
            Effect::SetFocusReporting(_) => self.caps.focus_reporting,
            Effect::Graphics(_) => self.caps.is_graphics_usable(),
            Effect::CleanupGraphics => true,
            _ => true,
        }
    }

    fn track(&mut self, effect: &Effect) {
        match effect {
            Effect::SetDefaultColor { slot, .. } => {
                self.dirty_defaults[slot_index(*slot)] = true;
            }
            Effect::RestoreDefaultColor { slot, .. } => {
                self.dirty_defaults[slot_index(*slot)] = false;
            }
            Effect::SetPaletteColor { index, .. } => {
                self.dirty_palette.insert(*index);
            }
            Effect::RestorePaletteColor { index, .. } => {
                self.dirty_palette.remove(index);
            }
            Effect::SetCursorColor(_) => self.cursor_dirty = true,
            Effect::RestoreCursorColor(_) => self.cursor_dirty = false,
            Effect::SetSelectionColors { .. } => self.selection_dirty = true,
            Effect::RestoreSelectionColors { .. } => self.selection_dirty = false,
            _ => {}
        }
    }

    /// Effects recorded so far when the sink is a [`RecordingSink`].
    ///
    /// Test helper; returns `None` for production sinks.
    pub fn recording_effects(&mut self) -> Option<&[Effect]> {
        self.sink
            .as_any_mut()
            .and_then(|any| any.downcast_mut::<RecordingSink>())
            .map(|sink| sink.effects.as_slice())
    }
}

fn slot_index(slot: ColorSlot) -> usize {
    match slot {
        ColorSlot::Foreground => 0,
        ColorSlot::Background => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kitty_env() -> ProbeEnv {
        ProbeEnv {
            term: Some("xterm-kitty".to_string()),
            term_program: Some("kitty".to_string()),
            multiplexer: None,
        }
    }

    fn ghostty_env() -> ProbeEnv {
        ProbeEnv {
            term: Some("xterm-ghostty".to_string()),
            term_program: Some("ghostty".to_string()),
            multiplexer: None,
        }
    }

    fn recording(caps: Capabilities, manage_colors: bool) -> Effects {
        Effects::new(Box::new(RecordingSink::default()), caps, manage_colors)
    }

    fn effects(emitter: &mut Effects) -> &[Effect] {
        emitter
            .recording_effects()
            .expect("test sink must be a RecordingSink")
    }

    const KITTY_REPLIES: &str = "\x1b[?2026;1$y\x1b[?1004;1$y\x1b[6;20;10t\x1b_Gi=31;OK\x1b\\";

    #[test]
    fn kitty_profile_reads_every_capability() {
        let caps = Capabilities::from_probe_replies(KITTY_REPLIES, kitty_env());
        assert!(caps.kitty_graphics);
        assert!(caps.unicode_placeholders);
        assert!(caps.graphics_animation);
        assert!(caps.shared_memory);
        assert!(caps.clipboard_paste);
        assert!(caps.synchronized_output);
        assert!(caps.progress_osc);
        assert!(caps.hyperlinks);
        assert!(caps.pointer_shapes);
        assert!(caps.text_sizing);
        assert!(caps.focus_reporting);
        assert_eq!(
            caps.cell_size,
            Some(CellSize {
                width: 10,
                height: 20
            })
        );
        assert!(caps.is_graphics_usable());
    }

    #[test]
    fn ghostty_profile_enables_graphics_but_not_text_sizing() {
        let replies = "\x1b[?2026;1$y\x1b_Gi=31;OK\x1b\\\x1b[?1004;1$y";
        let caps = Capabilities::from_probe_replies(replies, ghostty_env());
        assert!(caps.kitty_graphics);
        assert!(caps.unicode_placeholders);
        assert!(caps.synchronized_output);
        assert!(!caps.text_sizing);
        assert!(caps.is_graphics_usable());
    }

    #[test]
    fn tmux_profile_records_the_multiplexer_and_disables_pixels() {
        let env = ProbeEnv {
            term: Some("tmux-256color".to_string()),
            term_program: None,
            multiplexer: Some("tmux".to_string()),
        };
        let caps = Capabilities::from_probe_replies("\x1b[?2026;1$y", env);
        assert_eq!(caps.multiplexer.as_deref(), Some("tmux"));
        assert!(caps.synchronized_output);
        assert!(!caps.kitty_graphics);
        assert!(!caps.is_graphics_usable());
    }

    #[test]
    fn unsupported_terminal_is_text_only() {
        let env = ProbeEnv {
            term: Some("xterm-256color".to_string()),
            term_program: None,
            multiplexer: None,
        };
        let caps = Capabilities::from_probe_replies("", env);
        assert_eq!(caps, Capabilities::text_only());
    }

    #[test]
    fn malformed_replies_degrade_to_text_only() {
        let caps = Capabilities::from_probe_replies("garbage\x1b[?2026;x$y", kitty_env());
        assert_eq!(caps, Capabilities::text_only());
    }

    #[test]
    fn timed_out_replies_degrade_to_text_only_even_on_kitty() {
        let caps = Capabilities::from_probe_replies("", kitty_env());
        assert_eq!(caps, Capabilities::text_only());
    }

    #[test]
    fn explicitly_unsupported_decrqm_disables_sync() {
        let caps = Capabilities::from_probe_replies("\x1b[?2026;0$y", kitty_env());
        assert!(!caps.synchronized_output);
        // The explicit "not implemented" answer wins over the family default,
        // while the rest of the kitty profile still applies.
        assert!(caps.kitty_graphics);
    }

    #[test]
    fn sequence_for_frames_synchronized_output_only_when_supported() {
        let caps = Capabilities {
            synchronized_output: true,
            ..Capabilities::default()
        };
        assert_eq!(
            sequence_for(&Effect::BeginSynchronizedOutput, &caps).as_deref(),
            Some("\x1b[?2026h")
        );
        assert_eq!(
            sequence_for(&Effect::EndSynchronizedOutput, &caps).as_deref(),
            Some("\x1b[?2026l")
        );
        assert_eq!(
            sequence_for(&Effect::BeginSynchronizedOutput, &Capabilities::text_only()),
            None
        );
    }

    #[test]
    fn sequence_for_default_colors_sets_and_restores() {
        let caps = Capabilities::text_only();
        assert_eq!(
            sequence_for(
                &Effect::SetDefaultColor {
                    slot: ColorSlot::Foreground,
                    color: Rgb::new(1, 2, 3),
                },
                &caps,
            )
            .as_deref(),
            Some("\x1b]10;rgb:0101/0202/0303\x1b\\")
        );
        assert_eq!(
            sequence_for(
                &Effect::RestoreDefaultColor {
                    slot: ColorSlot::Background,
                    saved: None,
                },
                &caps,
            )
            .as_deref(),
            Some("\x1b]111\x07")
        );
    }

    #[test]
    fn sequence_for_graphics_cleanup_requires_usable_graphics() {
        let text = Capabilities::text_only();
        assert_eq!(sequence_for(&Effect::CleanupGraphics, &text), None);
        let graphical = Capabilities {
            kitty_graphics: true,
            ..Capabilities::default()
        };
        assert_eq!(
            sequence_for(&Effect::CleanupGraphics, &graphical).as_deref(),
            Some("\x1b_Ga=d,d=A\x1b\\")
        );
    }

    #[test]
    fn recording_sink_asserts_synchronized_framing() {
        let caps = Capabilities {
            synchronized_output: true,
            ..Capabilities::default()
        };
        let mut emitter = recording(caps, true);
        emitter.begin_frame();
        emitter.end_frame();
        assert_eq!(
            effects(&mut emitter),
            &[
                Effect::BeginSynchronizedOutput,
                Effect::EndSynchronizedOutput
            ]
        );
    }

    #[test]
    fn synchronized_framing_is_skipped_when_unsupported() {
        let mut emitter = recording(Capabilities::text_only(), true);
        emitter.begin_frame();
        emitter.end_frame();
        assert!(effects(&mut emitter).is_empty());
    }

    #[test]
    fn default_color_set_and_restore_are_recorded() {
        let mut emitter = recording(Capabilities::text_only(), true);
        emitter.set_default_color(
            ColorSlot::Foreground,
            Rgb::new(1, 2, 3),
            Some(Rgb::new(9, 8, 7)),
        );
        emitter.cleanup();

        assert_eq!(
            effects(&mut emitter),
            &[
                Effect::SetDefaultColor {
                    slot: ColorSlot::Foreground,
                    color: Rgb::new(1, 2, 3),
                },
                Effect::RestoreDefaultColor {
                    slot: ColorSlot::Foreground,
                    saved: Some(Rgb::new(9, 8, 7)),
                },
                // `CleanupGraphics` is recorded even though the text-only
                // terminal sink turns it into a no-op.
                Effect::CleanupGraphics,
            ]
        );
    }

    #[test]
    fn cleanup_twice_is_safe_and_records_once() {
        let mut emitter = recording(Capabilities::text_only(), true);
        emitter.set_default_color(ColorSlot::Background, Rgb::new(4, 5, 6), None);
        emitter.cleanup();
        let after_first = effects(&mut emitter).len();
        emitter.cleanup();
        assert_eq!(effects(&mut emitter).len(), after_first);
    }

    #[test]
    fn color_ownership_is_suppressed_when_manage_colors_is_false() {
        let mut emitter = recording(Capabilities::text_only(), false);
        emitter.set_default_color(ColorSlot::Foreground, Rgb::new(1, 2, 3), None);
        emitter.emit(Effect::SetCursorColor(Rgb::new(7, 7, 7)));
        emitter.emit(Effect::SetSelectionColors {
            fg: Rgb::new(1, 1, 1),
            bg: Rgb::new(2, 2, 2),
        });
        emitter.cleanup();

        assert!(
            effects(&mut emitter).iter().all(|effect| !matches!(
                effect,
                Effect::SetDefaultColor { .. }
                    | Effect::RestoreDefaultColor { .. }
                    | Effect::SetPaletteColor { .. }
                    | Effect::RestorePaletteColor { .. }
                    | Effect::SetCursorColor(_)
                    | Effect::RestoreCursorColor(_)
                    | Effect::SetSelectionColors { .. }
                    | Effect::RestoreSelectionColors { .. }
            )),
            "{:?}",
            effects(&mut emitter)
        );
    }

    #[test]
    fn palette_set_and_restore_use_the_captured_original() {
        let mut emitter = recording(Capabilities::text_only(), true);
        emitter.set_palette_color(0, Rgb::new(1, 2, 3), Some(Rgb::new(9, 9, 9)));
        emitter.set_palette_color(15, Rgb::new(4, 5, 6), None);
        emitter.cleanup();

        assert_eq!(
            effects(&mut emitter),
            &[
                Effect::SetPaletteColor {
                    index: 0,
                    color: Rgb::new(1, 2, 3),
                },
                Effect::SetPaletteColor {
                    index: 15,
                    color: Rgb::new(4, 5, 6),
                },
                Effect::RestorePaletteColor {
                    index: 0,
                    color: Some(Rgb::new(9, 9, 9)),
                },
                // No captured original means reset with OSC 104.
                Effect::RestorePaletteColor {
                    index: 15,
                    color: None,
                },
                Effect::CleanupGraphics,
            ]
        );
    }

    #[test]
    fn cursor_and_selection_set_and_restore_exactly() {
        let mut emitter = recording(Capabilities::text_only(), true);
        emitter.set_cursor_color(Rgb::new(0x2e, 0xe6, 0xf6), Some(Rgb::new(1, 2, 3)));
        emitter.set_selection_colors(
            Rgb::new(0x0a, 0x0d, 0x14),
            Rgb::new(0x2e, 0xe6, 0xf6),
            Some(Rgb::new(4, 5, 6)),
            Some(Rgb::new(7, 8, 9)),
        );
        emitter.cleanup();

        assert_eq!(
            effects(&mut emitter),
            &[
                Effect::SetCursorColor(Rgb::new(0x2e, 0xe6, 0xf6)),
                Effect::SetSelectionColors {
                    fg: Rgb::new(0x0a, 0x0d, 0x14),
                    bg: Rgb::new(0x2e, 0xe6, 0xf6),
                },
                Effect::RestoreCursorColor(Some(Rgb::new(1, 2, 3))),
                Effect::RestoreSelectionColors {
                    fg: Some(Rgb::new(4, 5, 6)),
                    bg: Some(Rgb::new(7, 8, 9)),
                },
                Effect::CleanupGraphics,
            ]
        );
    }

    #[test]
    fn palette_cursor_and_selection_are_suppressed_when_manage_colors_is_false() {
        let mut emitter = recording(Capabilities::text_only(), false);
        emitter.set_palette_color(4, Rgb::new(1, 2, 3), None);
        emitter.set_cursor_color(Rgb::new(7, 7, 7), None);
        emitter.set_selection_colors(Rgb::new(1, 1, 1), Rgb::new(2, 2, 2), None, None);
        emitter.cleanup();
        assert!(
            effects(&mut emitter)
                .iter()
                .all(|effect| matches!(effect, Effect::CleanupGraphics)),
            "{:?}",
            effects(&mut emitter)
        );
    }

    #[test]
    fn unsupported_effects_are_not_emitted() {
        let mut emitter = recording(Capabilities::text_only(), true);
        emitter.emit(Effect::SetProgress(ProgressState::Indeterminate));
        emitter.emit(Effect::SetPointerShape(PointerShape::Pointer));
        emitter.emit(Effect::SetFocusReporting(true));
        emitter.emit(Effect::Graphics("\x1b_Gi=1;AAAA\x1b\\".to_string()));
        assert!(effects(&mut emitter).is_empty());
    }
}
