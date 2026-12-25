//! Terminal effects seam: capability profile + the one place that turns
//! intent into non-cell escape sequences.
//!
//! Render code never writes escapes. It emits [`Effect`] values through
//! [`Effects`], which gates each effect on the probed [`Capabilities`], the
//! frame's resolved [`PixelMode`], and `manage_colors`, then hands it to an
//! [`EffectSink`]. Production uses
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
use crate::config::GraphicsMode;

/// Pixel size of one terminal cell.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CellSize {
    pub width: u16,
    pub height: u16,
}

/// Terminal capabilities discovered by the one-shot probe.
///
/// Everything defaults to `false`/`None`: text-only is always safe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// Kitty graphics protocol (images).
    pub kitty_graphics: bool,
    pub unicode_placeholders: bool,
    pub graphics_animation: bool,
    pub shared_memory: bool,
    pub clipboard_paste: bool,
    /// `CSI ? 2026` synchronized output.
    pub synchronized_output: bool,
    /// `OSC 9;4` progress reporting.
    pub progress_osc: bool,
    /// `OSC 8` hyperlinks.
    pub hyperlinks: bool,
    /// Kitty pointer shapes (`OSC 22`).
    pub pointer_shapes: bool,
    pub text_sizing: bool,
    /// Focus in/out reporting (`CSI ? 1004`).
    pub focus_reporting: bool,
    /// Cell size in pixels, when the terminal reported it.
    pub cell_size: Option<CellSize>,
    pub multiplexer: Option<String>,
}

impl Capabilities {
    /// The conservative profile: no optional escapes at all.
    pub fn text_only() -> Self {
        Self::default()
    }

    /// Whether pixel graphics can be shown. A multiplexer always disables them;
    /// text remains the source of truth.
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
        let multiplexer = env.multiplexer.clone().or_else(|| env.detect_multiplexer());
        let mut caps = Self {
            multiplexer,
            ..Self::default()
        };

        let family = env.family();
        let sync = decrqm_supported(replies, 2026);
        let focus = decrqm_supported(replies, 1004);
        // The graphics query is answered by the terminal; a query echo alone
        // (or an error reply) is not enough to enable pixel graphics.
        let graphics_reply = parse_kitty_graphics_reply(replies);
        let graphics_ok = graphics_reply == Some(true);
        let cell_size = parse_cell_size(replies);
        let recognized =
            sync.is_some() || focus.is_some() || graphics_reply.is_some() || cell_size.is_some();

        if !recognized {
            return caps;
        }

        let modern = matches!(family, TerminalFamily::Kitty | TerminalFamily::Ghostty);
        caps.synchronized_output = sync.unwrap_or(modern);
        caps.focus_reporting = focus.unwrap_or(modern);
        caps.kitty_graphics = if graphics_reply.is_some() {
            graphics_ok
        } else {
            modern
        };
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

/// Resolved pixel-mode decision for one frame: the `terminal.graphics` policy
/// combined with whether the probed terminal can show pixel graphics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelMode {
    /// Pixel graphics may be planned and emitted.
    Active,
    /// Pixel graphics are suppressed; renderers use their text path.
    TextOnly,
}

impl PixelMode {
    pub fn resolve(policy: GraphicsMode, caps: &Capabilities) -> Self {
        if policy == GraphicsMode::Auto && caps.is_graphics_usable() {
            Self::Active
        } else {
            Self::TextOnly
        }
    }

    pub fn is_active(self) -> bool {
        self == Self::Active
    }
}

#[cfg(test)]
pub(crate) fn active_test_pixel_mode() -> PixelMode {
    PixelMode::Active
}

#[cfg(test)]
pub(crate) fn text_test_pixel_mode() -> PixelMode {
    PixelMode::TextOnly
}

/// Environment inputs that shape the probe profile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeEnv {
    pub term: Option<String>,
    pub term_program: Option<String>,
    /// Explicit multiplexer override; otherwise inferred from `$TERM`.
    pub multiplexer: Option<String>,
}

impl ProbeEnv {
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

/// Parses the answer to the Kitty graphics query.
///
/// Kitty replies with `ESC _ G i=31 ; OK ESC \`; an error reply carries an
/// error code instead (`EINVAL`, `ENOTSUP`, ...). The query id `31` is ours.
fn parse_kitty_graphics_reply(replies: &str) -> Option<bool> {
    let needle = "\x1b_Gi=31;";
    let start = replies.find(needle)?;
    let after = &replies[start + needle.len()..];
    let end = after
        .find("\x1b\\")
        .or_else(|| after.find('\x07'))
        .unwrap_or(after.len());
    let status = after[..end].split(';').next().unwrap_or("").trim();
    Some(status == "OK")
}

/// Parses a `CSI 6 ; height ; width t` cell-size report (`CSI 16 t`).
fn parse_csi_6_cell_size(replies: &str) -> Option<CellSize> {
    parse_csi_pair(replies, 6).map(|(height, width)| CellSize { width, height })
}

/// Parses a `CSI <prefix> ; height ; width t` report into `(height, width)`.
fn parse_csi_pair(replies: &str, prefix: u16) -> Option<(u16, u16)> {
    let needle = format!("\x1b[{prefix};");
    let start = replies.find(&needle)?;
    let after = &replies[start + needle.len()..];
    let end = after.find('t')?;
    let mut parts = after[..end].split(';');
    let height = parts.next()?.parse::<u16>().ok()?;
    let width = parts.next()?.parse::<u16>().ok()?;
    Some((height, width))
}

/// Derives the cell pixel size from the terminal's text-area reports.
///
/// `CSI 14 t` answers `CSI 4 ; height ; width t` (pixels) and `CSI 18 t`
/// answers `CSI 8 ; height ; width t` (cells); dividing gives pixels per cell.
/// `CSI 16 t` (`CSI 6 ; height ; width t`) is used as a direct fallback.
fn parse_cell_size(replies: &str) -> Option<CellSize> {
    if let (Some((pixel_h, pixel_w)), Some((cell_h, cell_w))) =
        (parse_csi_pair(replies, 4), parse_csi_pair(replies, 8))
    {
        if cell_h > 0 && cell_w > 0 {
            let width = pixel_w / cell_w;
            let height = pixel_h / cell_h;
            if width > 0 && height > 0 {
                return Some(CellSize { width, height });
            }
        }
    }
    parse_csi_6_cell_size(replies)
}

/// How long the one-shot capability probe may wait for replies.
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// Queries emitted by [`probe_with_graphics`]. Text terminals ignore the
/// unknown ones. The Kitty graphics query is omitted entirely when pixel
/// graphics are disabled, so `graphics = "off"` never writes a graphics escape.
fn probe_query_sequence(graphics: bool) -> String {
    let mut out = String::new();
    // DECRQM for synchronized output and focus reporting.
    out.push_str("\x1b[?2026$p\x1b[?1004$p");
    // Text area in pixels (CSI 14t) and in cells (CSI 18t), plus the direct
    // cell-size report (CSI 16t) and primary device attributes.
    out.push_str("\x1b[14t\x1b[18t\x1b[16t\x1b[c");
    if graphics {
        out.push_str("\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
    }
    out
}

/// Runs the capability probe once, bounded by [`PROBE_TIMEOUT`].
///
/// Call this after entering the alternate screen. It never blocks longer than
/// the timeout, and any failure yields [`Capabilities::text_only`].
pub fn probe() -> Capabilities {
    probe_with_graphics(true)
}

/// Runs the capability probe with pixel graphics optionally disabled.
///
/// When `graphics` is `false`, the graphics query is not written. The profile
/// still records the environment's family so a later settings change can enable
/// pixel graphics without restarting; [`Effects::set_pixel_mode`] and the
/// per-frame resolved mode keep every graphics sequence suppressed until then.
/// This is how `terminal.graphics = "off"` keeps even the startup probe
/// text-only.
pub fn probe_with_graphics(graphics: bool) -> Capabilities {
    let env = ProbeEnv::from_process();
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Capabilities::from_probe_replies("", env);
    }

    let wrote = {
        let mut stdout = io::stdout();
        stdout
            .write_all(probe_query_sequence(graphics).as_bytes())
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

/// A source rectangle in image pixels for a sliced kitty placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSourceRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Where a kitty placement lives, expressed as intent rather than escapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphicsPlacement {
    Absolute {
        x: u16,
        y: u16,
        w: u16,
        h: u16,
    },
    /// A visible slice cropped from the source image.
    Sliced {
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        source: ImageSourceRect,
    },
    Placeholder {
        x: u16,
        y: u16,
    },
}

/// A structured graphics operation. The effects seam, not the graphics
/// planner, is the only place that turns these into `\x1b_G` escapes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphicsEffect {
    Transmit {
        id: u32,
        png: Vec<u8>,
    },
    Place {
        id: u32,
        /// Stacking order; negative draws behind text.
        z: i32,
        mode: GraphicsPlacement,
    },
    /// Delete an image and all of its placements.
    Delete {
        id: u32,
    },
    /// Delete one placement but keep the image data cached in the terminal.
    DeletePlacement {
        id: u32,
    },
}

/// Maximum base64 payload per kitty graphics escape code.
pub const GRAPHICS_CHUNK_BYTES: usize = 4096;

/// Progress value for `OSC 9;4`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressState {
    /// No measurable percentage yet.
    Indeterminate,
    /// Percentage in `0..=100`.
    Normal(u8),
    Error,
    Clear,
}

/// The terminal-facing state derived from the active agent tab.
///
/// Chrome is never rendered ad hoc: this small state machine maps the live app
/// state to a title suffix and a progress indicator, and only emits effects
/// when the derived state actually changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeState {
    /// No turn has run, or the last result was acknowledged.
    Idle,
    Thinking,
    /// A turn is running and a bash tool call is in flight.
    BashRunning,
    Interrupted,
    /// The last turn failed.
    Error,
    /// The last turn completed successfully.
    Done,
}

impl ChromeState {
    /// Whether this state means work is actively in progress.
    pub fn is_working(self) -> bool {
        matches!(self, Self::Thinking | Self::BashRunning)
    }

    fn title_suffix(self) -> Option<&'static str> {
        match self {
            Self::Idle => None,
            Self::Thinking => Some("thinking"),
            Self::BashRunning => Some("running"),
            Self::Interrupted => Some("interrupted"),
            Self::Error => Some("error"),
            Self::Done => Some("done"),
        }
    }

    fn progress(self) -> ProgressState {
        match self {
            Self::Idle | Self::Interrupted | Self::Done => ProgressState::Clear,
            Self::Thinking | Self::BashRunning => ProgressState::Indeterminate,
            Self::Error => ProgressState::Error,
        }
    }
}

/// Everything the chrome state machine needs to know about the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromeSnapshot {
    /// Active tab name (never empty).
    pub tab: String,
    pub state: ChromeState,
    pub notifications_enabled: bool,
}

pub const CHROME_PROGRESS_INTERVAL: Duration = Duration::from_millis(120);

/// Minimum spacing between desktop notifications.
pub const CHROME_NOTIFICATION_INTERVAL: Duration = Duration::from_secs(3);

/// Derives window-title/progress/notification intent from app state.
///
/// The machine is deliberately stateful: it remembers the last emitted title,
/// progress, and notification so streamed tokens never touch the terminal
/// chrome, and so rapid turn transitions cannot spam the terminal.
pub struct TerminalChrome {
    last_tab: Option<String>,
    last_state: Option<ChromeState>,
    last_title: Option<String>,
    progress: Option<ProgressState>,
    progress_at: Option<Instant>,
    pending_progress: Option<ProgressState>,
    reported_focus: Option<bool>,
    focus_reporting: bool,
    notifications_enabled: bool,
    last_notification: Option<(ChromeState, String)>,
    last_notification_at: Option<Instant>,
}

impl TerminalChrome {
    pub fn new(notifications_enabled: bool) -> Self {
        Self {
            last_tab: None,
            last_state: None,
            last_title: None,
            progress: None,
            progress_at: None,
            pending_progress: None,
            reported_focus: None,
            focus_reporting: false,
            notifications_enabled,
            last_notification: None,
            last_notification_at: None,
        }
    }

    /// The last focus value reported by the terminal, if any.
    ///
    /// `None` means focus reporting is unsupported or has not reported yet;
    /// notifications are gated on an explicit unfocused (`Some(false)`) signal.
    pub fn focus(&self) -> Option<bool> {
        self.reported_focus
    }

    pub fn note_focus(&mut self, focused: bool) {
        self.reported_focus = Some(focused);
    }

    /// Enables terminal focus reporting when the profile supports it.
    ///
    /// [`Effects`] silently drops the effect on unsupported terminals.
    pub fn enable_focus_reporting(&mut self, effects: &mut Effects) {
        if self.focus_reporting {
            return;
        }
        self.focus_reporting = true;
        effects.emit(Effect::SetFocusReporting(true));
    }

    /// Applies one derived snapshot, emitting only changed effects.
    pub fn apply(&mut self, snapshot: &ChromeSnapshot, effects: &mut Effects, now: Instant) {
        self.notifications_enabled = snapshot.notifications_enabled;
        let previous = self.last_state;
        let state_changed = previous != Some(snapshot.state);
        let tab_changed = self.last_tab.as_deref() != Some(snapshot.tab.as_str());

        self.last_state = Some(snapshot.state);
        self.last_tab = Some(snapshot.tab.clone());

        if state_changed || tab_changed {
            self.update_title(snapshot, effects);
        }
        if state_changed {
            self.request_progress(snapshot.state.progress(), effects, now);
            if !tab_changed {
                self.maybe_notify(previous, snapshot, effects, now);
            }
        } else {
            self.flush_progress(effects, now);
        }
    }

    /// Flushes any progress update that was held back by rate limiting.
    pub fn tick(&mut self, effects: &mut Effects, now: Instant) {
        self.flush_progress(effects, now);
    }

    fn update_title(&mut self, snapshot: &ChromeSnapshot, effects: &mut Effects) {
        let title = match snapshot.state.title_suffix() {
            Some(suffix) => format!("brokk · {} · {suffix}", snapshot.tab),
            None => format!("brokk · {}", snapshot.tab),
        };
        if self.last_title.as_deref() == Some(title.as_str()) {
            return;
        }
        self.last_title = Some(title.clone());
        effects.emit(Effect::SetTitle(title));
    }

    fn request_progress(&mut self, desired: ProgressState, effects: &mut Effects, now: Instant) {
        // An idle terminal has nothing to clear.
        if desired == ProgressState::Clear && self.progress.is_none() {
            self.pending_progress = None;
            return;
        }
        if self.progress == Some(desired) {
            self.pending_progress = None;
            return;
        }
        if self
            .progress_at
            .is_some_and(|at| now.saturating_duration_since(at) < CHROME_PROGRESS_INTERVAL)
        {
            self.pending_progress = Some(desired);
            return;
        }
        self.emit_progress(desired, effects, now);
    }

    fn flush_progress(&mut self, effects: &mut Effects, now: Instant) {
        let Some(desired) = self.pending_progress else {
            return;
        };
        let due = self
            .progress_at
            .is_none_or(|at| now.saturating_duration_since(at) >= CHROME_PROGRESS_INTERVAL);
        if !due {
            return;
        }
        self.pending_progress = None;
        self.emit_progress(desired, effects, now);
    }

    fn emit_progress(&mut self, state: ProgressState, effects: &mut Effects, now: Instant) {
        self.progress = Some(state);
        self.progress_at = Some(now);
        effects.emit(Effect::SetProgress(state));
    }

    /// Emits a desktop notification for a finished subagent when the terminal
    /// is explicitly unfocused, notifications are enabled, and the shared rate
    /// limit allows it. This uses the same focus/settings/rate-limit gates as
    /// active-tab completion notifications.
    pub fn notify_subagent_finished(
        &mut self,
        tab: impl Into<String>,
        failed: bool,
        effects: &mut Effects,
        now: Instant,
    ) -> bool {
        if !self.notifications_enabled || self.reported_focus != Some(false) {
            return false;
        }
        if self
            .last_notification_at
            .is_some_and(|at| now.saturating_duration_since(at) < CHROME_NOTIFICATION_INTERVAL)
        {
            return false;
        }
        let tab = tab.into();
        let state = if failed {
            ChromeState::Error
        } else {
            ChromeState::Done
        };
        let body = if failed {
            "subagent failed"
        } else {
            "subagent done"
        };
        effects.emit(Effect::Notify {
            title: format!("brokk · {tab}"),
            body: body.to_string(),
        });
        self.last_notification = Some((state, tab));
        self.last_notification_at = Some(now);
        true
    }

    fn maybe_notify(
        &mut self,
        previous: Option<ChromeState>,
        snapshot: &ChromeSnapshot,
        effects: &mut Effects,
        now: Instant,
    ) {
        if !self.notifications_enabled {
            return;
        }
        // Notifications are only sent when the terminal explicitly told us it
        // is unfocused. Unknown/unsupported focus reporting stays silent.
        if self.reported_focus != Some(false) {
            return;
        }
        if !previous.is_some_and(ChromeState::is_working) {
            return;
        }
        let body = match snapshot.state {
            ChromeState::Done => "turn complete",
            ChromeState::Error => "turn failed",
            _ => return,
        };
        if self
            .last_notification_at
            .is_some_and(|at| now.saturating_duration_since(at) < CHROME_NOTIFICATION_INTERVAL)
        {
            return;
        }
        let key = (snapshot.state, snapshot.tab.clone());
        if self.last_notification.as_ref() == Some(&key) {
            // Identical notification repeated inside the rate-limit window.
            if self
                .last_notification_at
                .is_some_and(|at| now.saturating_duration_since(at) < CHROME_NOTIFICATION_INTERVAL)
            {
                return;
            }
        }
        effects.emit(Effect::Notify {
            title: format!("brokk · {}", snapshot.tab),
            body: body.to_string(),
        });
        self.last_notification = Some(key);
        self.last_notification_at = Some(now);
    }
}

/// Mouse pointer shape (`OSC 22`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerShape {
    Default,
    Pointer,
    Text,
}

/// One unit of terminal intent. Every non-cell escape the TUI needs is here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    BeginSynchronizedOutput,
    EndSynchronizedOutput,
    SetDefaultColor {
        slot: ColorSlot,
        color: Rgb,
    },
    /// Restore a terminal default color (reset when `saved` is `None`).
    RestoreDefaultColor {
        slot: ColorSlot,
        saved: Option<Rgb>,
    },
    SetPaletteColor {
        index: u8,
        color: Rgb,
    },
    RestorePaletteColor {
        index: u8,
        color: Option<Rgb>,
    },
    SetCursorColor(Rgb),
    RestoreCursorColor(Option<Rgb>),
    SetSelectionColors {
        fg: Rgb,
        bg: Rgb,
    },
    RestoreSelectionColors {
        fg: Option<Rgb>,
        bg: Option<Rgb>,
    },
    SetTitle(String),
    SetProgress(ProgressState),
    Notify {
        title: String,
        body: String,
    },
    SetPointerShape(PointerShape),
    SetFocusReporting(bool),
    Graphics(GraphicsEffect),
    CleanupGraphics,
    /// Request clipboard data from the terminal through `OSC 5522`.
    ReadClipboard {
        /// MIME types to request, in preference order.
        mime_types: Vec<String>,
    },
    /// Open an `OSC 8` hyperlink for the text written next.
    Hyperlink {
        url: String,
    },
    /// Close any open `OSC 8` hyperlink.
    ResetHyperlink,
    /// Write a native hyperlink label at one screen cell, restoring the cursor
    /// afterwards. Ratatui's cell grid has no per-cell hyperlink attribute, so
    /// this is the feasible native-link surface (hovered/focused link preview).
    HyperlinkPreview {
        url: String,
        label: String,
        x: u16,
        y: u16,
    },
}

/// Where effects are written. Tests supply a recording implementation.
pub trait EffectSink: Send {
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

/// Whether `effect` is supported by the terminal profile and resolved pixel
/// gate. This is the one capability/graphics decision shared by
/// [`sequence_for`] and [`Effects::emit`].
fn effect_supported_by(effect: &Effect, caps: &Capabilities, pixel_mode: PixelMode) -> bool {
    match effect {
        Effect::BeginSynchronizedOutput | Effect::EndSynchronizedOutput => caps.synchronized_output,
        Effect::SetProgress(_) => caps.progress_osc,
        Effect::SetPointerShape(_) => caps.pointer_shapes,
        Effect::SetFocusReporting(_) => caps.focus_reporting,
        Effect::Graphics(_) | Effect::CleanupGraphics => pixel_mode.is_active(),
        Effect::ReadClipboard { .. } => caps.clipboard_paste,
        Effect::Hyperlink { .. } | Effect::ResetHyperlink | Effect::HyperlinkPreview { .. } => {
            caps.hyperlinks
        }
        _ => true,
    }
}

/// Builds the escape sequence for `effect` when `caps` and `pixel_mode` allow
/// it.
///
/// Pure: tests assert exact bytes without a terminal. `manage_colors` is an
/// [`Effects`] concern, so color builders always return a sequence here.
pub fn sequence_for(effect: &Effect, caps: &Capabilities, pixel_mode: PixelMode) -> Option<String> {
    if effect_supported_by(effect, caps, pixel_mode) {
        sequence_unchecked(effect)
    } else {
        None
    }
}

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
        Effect::Graphics(effect) => graphics_sequence(effect),
        Effect::CleanupGraphics => "\x1b_Ga=d,d=A\x1b\\".to_string(),
        Effect::ReadClipboard { mime_types } => {
            use base64::Engine as _;
            let payload = if mime_types.is_empty() {
                ".".to_string()
            } else {
                mime_types.join(" ")
            };
            let encoded = base64::engine::general_purpose::STANDARD.encode(payload.as_bytes());
            format!("\x1b]5522;type=read;{encoded}\x1b\\")
        }
        Effect::Hyperlink { url } => format!("\x1b]8;;{}\x1b\\", sanitize_text(url)),
        Effect::ResetHyperlink => "\x1b]8;;\x1b\\".to_string(),
        Effect::HyperlinkPreview { url, label, x, y } => format!(
            "\x1b7\x1b[{};{}H\x1b]8;;{}\x1b\\{}\x1b]8;;\x1b\\\x1b8",
            y.saturating_add(1),
            x.saturating_add(1),
            sanitize_text(url),
            sanitize_text(label)
        ),
    })
}

fn graphics_sequence(effect: &GraphicsEffect) -> String {
    match effect {
        GraphicsEffect::Transmit { id, png } => transmit_sequences(*id, png).concat(),
        GraphicsEffect::Place { id, z, mode } => placement_sequence(*id, *z, *mode),
        GraphicsEffect::Delete { id } => format!("\x1b_Ga=d,d=i,i={id},q=2\x1b\\"),
        GraphicsEffect::DeletePlacement { id } => {
            format!("\x1b_Ga=d,d=p,i={id},p=1,q=2\x1b\\")
        }
    }
}

pub fn transmit_sequences(id: u32, png: &[u8]) -> Vec<String> {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(png);
    let chunks: Vec<&str> = if encoded.is_empty() {
        vec![""]
    } else {
        encoded
            .as_bytes()
            .chunks(GRAPHICS_CHUNK_BYTES)
            .map(|chunk| std::str::from_utf8(chunk).expect("base64 is ASCII"))
            .collect()
    };
    let last = chunks.len().saturating_sub(1);
    chunks
        .into_iter()
        .enumerate()
        .map(|(index, chunk)| {
            let more = if index == last { 0 } else { 1 };
            if index == 0 {
                format!("\x1b_Ga=t,f=100,i={id},q=2,m={more};{chunk}\x1b\\")
            } else {
                format!("\x1b_Gm={more};{chunk}\x1b\\")
            }
        })
        .collect()
}

/// Builds a kitty placement escape from structured geometry.
pub fn placement_sequence(id: u32, z: i32, mode: GraphicsPlacement) -> String {
    match mode {
        GraphicsPlacement::Absolute { x, y, w, h } => format!(
            "\x1b7\x1b[{};{}H\x1b_Ga=p,i={id},p=1,z={z},q=2,C=1,c={w},r={h}\x1b\\\x1b8",
            y.saturating_add(1),
            x.saturating_add(1),
        ),
        GraphicsPlacement::Sliced {
            x,
            y,
            w,
            h,
            source,
        } => format!(
            "\x1b7\x1b[{};{}H\x1b_Ga=p,i={id},p=1,z={z},q=2,C=1,x={},y={},w={},h={},c={w},r={h}\x1b\\\x1b8",
            y.saturating_add(1),
            x.saturating_add(1),
            source.x,
            source.y,
            source.w,
            source.h,
        ),
        GraphicsPlacement::Placeholder { x, y } => format!(
            "\x1b_Ga=p,i={id},p=1,z={z},q=2,U=1,c=1,r=1,x={x},y={y}\x1b\\"
        ),
    }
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
        Effect::ReadClipboard { .. } => "read_clipboard",
        Effect::Hyperlink { .. } => "hyperlink",
        Effect::ResetHyperlink => "reset_hyperlink",
        Effect::HyperlinkPreview { .. } => "hyperlink_preview",
    }
}

/// Capability-gated effect emitter. Never panics; write failures are logged.
pub struct Effects {
    sink: Box<dyn EffectSink>,
    caps: Capabilities,
    pixel_mode: PixelMode,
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
    desired_defaults: [Option<Rgb>; 2],
    desired_palette: BTreeMap<u8, Rgb>,
    desired_cursor: Option<Rgb>,
    desired_selection: Option<(Rgb, Rgb)>,
    focus_reporting: bool,
    progress_active: bool,
}

impl Effects {
    /// Creates an emitter with an explicit resolved pixel mode. Callers derive
    /// the mode from the configured graphics policy and probed capabilities
    /// (`PixelMode::resolve`) and update it per frame/flush.
    pub fn new(
        sink: Box<dyn EffectSink>,
        caps: Capabilities,
        pixel_mode: PixelMode,
        manage_colors: bool,
    ) -> Self {
        Self {
            sink,
            caps,
            pixel_mode,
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
            desired_defaults: [None; 2],
            desired_palette: BTreeMap::new(),
            desired_cursor: None,
            desired_selection: None,
            focus_reporting: false,
            progress_active: false,
        }
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    /// Replaces the capability profile (after the probe runs).
    pub fn set_capabilities(&mut self, caps: Capabilities) {
        self.caps = caps;
    }

    /// Applies the frame's resolved pixel-mode decision.
    ///
    /// Capability support and policy are resolved together by
    /// [`PixelMode::resolve`]; this seam consumes that decision without keeping
    /// an independent graphics flag. Callers let the frame that turns pixels
    /// off delete existing placements before this suppresses future ones.
    pub fn set_pixel_mode(&mut self, pixel_mode: PixelMode) {
        self.pixel_mode = pixel_mode;
    }

    pub fn pixel_mode(&self) -> PixelMode {
        self.pixel_mode
    }

    /// Applies a live `terminal.manage_colors` change.
    ///
    /// Turning ownership off restores every color this emitter changed before
    /// suppressing future sequences, so saving the settings toggle takes effect
    /// without waiting for exit. Turning it back on simply permits new
    /// ownership sequences; the caller re-applies the brand palette.
    pub fn set_manage_colors(&mut self, enabled: bool) {
        if self.manage_colors == enabled {
            return;
        }
        if enabled {
            self.manage_colors = true;
            self.reapply_colors();
        } else {
            self.restore_colors();
            self.manage_colors = false;
        }
    }

    pub fn set_default_color(&mut self, slot: ColorSlot, color: Rgb, saved: Option<Rgb>) {
        self.desired_defaults[slot_index(slot)] = Some(color);
        if !self.manage_colors {
            return;
        }
        self.saved_defaults[slot_index(slot)] = saved;
        self.emit(Effect::SetDefaultColor { slot, color });
    }

    /// Sets one ANSI palette entry and remembers the original for cleanup.
    pub fn set_palette_color(&mut self, index: u8, color: Rgb, saved: Option<Rgb>) {
        self.desired_palette.insert(index, color);
        if !self.manage_colors {
            return;
        }
        self.saved_palette.insert(index, saved);
        self.emit(Effect::SetPaletteColor { index, color });
    }

    pub fn set_cursor_color(&mut self, color: Rgb, saved: Option<Rgb>) {
        self.desired_cursor = Some(color);
        if !self.manage_colors {
            return;
        }
        self.saved_cursor = saved;
        self.emit(Effect::SetCursorColor(color));
    }

    pub fn set_selection_colors(
        &mut self,
        fg: Rgb,
        bg: Rgb,
        saved_fg: Option<Rgb>,
        saved_bg: Option<Rgb>,
    ) {
        self.desired_selection = Some((fg, bg));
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

    pub fn begin_frame(&mut self) {
        self.emit(Effect::BeginSynchronizedOutput);
    }

    pub fn end_frame(&mut self) {
        self.emit(Effect::EndSynchronizedOutput);
    }

    /// Restores everything this emitter owns. Idempotent.
    pub fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        self.restore_colors();

        // Terminal chrome is always cleaned up, even when color management is
        // off: clearing progress and switching focus reporting back off is
        // harmless when neither was active, and it keeps the clean-exit and
        // panic paths emitting exactly the same cleanup set.
        self.emit(Effect::SetProgress(ProgressState::Clear));
        self.emit(Effect::SetFocusReporting(false));
        self.emit(Effect::ResetHyperlink);
        self.emit(Effect::CleanupGraphics);
    }

    /// Re-applies the last requested brand colors after ownership is enabled.
    fn reapply_colors(&mut self) {
        for slot in [ColorSlot::Foreground, ColorSlot::Background] {
            if let Some(color) = self.desired_defaults[slot_index(slot)] {
                self.emit(Effect::SetDefaultColor { slot, color });
            }
        }
        for (index, color) in self.desired_palette.clone() {
            self.emit(Effect::SetPaletteColor { index, color });
        }
        if let Some(color) = self.desired_cursor {
            self.emit(Effect::SetCursorColor(color));
        }
        if let Some((fg, bg)) = self.desired_selection {
            self.emit(Effect::SetSelectionColors { fg, bg });
        }
    }

    /// Restores every owned color once. Safe to call when nothing is dirty.
    fn restore_colors(&mut self) {
        if !self.manage_colors {
            return;
        }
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

    fn supports(&self, effect: &Effect) -> bool {
        match effect {
            Effect::SetDefaultColor { .. }
            | Effect::RestoreDefaultColor { .. }
            | Effect::SetPaletteColor { .. }
            | Effect::RestorePaletteColor { .. }
            | Effect::SetCursorColor(_)
            | Effect::RestoreCursorColor(_)
            | Effect::SetSelectionColors { .. }
            | Effect::RestoreSelectionColors { .. } => self.manage_colors,
            _ => effect_supported_by(effect, &self.caps, self.pixel_mode),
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
            Effect::SetFocusReporting(enabled) => self.focus_reporting = *enabled,
            Effect::SetProgress(state) => {
                self.progress_active = !matches!(state, ProgressState::Clear);
            }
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
mod tests;
