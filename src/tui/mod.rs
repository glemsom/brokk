//! Terminal UI shell: top rail, main window, trust rail, composer,
//! and terminal ownership.
//!
//! The agent loop is wired in here: each tab lazily owns an
//! [`AgentRuntime`], composer submissions spawn turns, and one UI channel
//! carries every tab's events into the event loop. Streaming assistant text is
//! re-rendered as markdown each frame; tool calls, errors, notices, and live
//! trust metrics all have distinct surfaces.
//!
//! The shell keeps its extension seams deliberately small:
//!
//! - [`TuiDeps`] is the only constructor input; add fields additively.
//! - [`App::handle_key`], [`App::handle_mouse`], and [`App::handle_paste`]
//!   turn terminal input into state changes and return copy requests.
//! - [`App::apply_agent_event`] is the single place agent events mutate the UI.
//! - [`render`] is a pure function of `&mut App` and a [`ratatui::Frame`], so
//!   frame snapshots use `TestBackend` without a real terminal.

pub mod attachments;
pub mod autocomplete;
pub mod composer;
pub mod effects;
pub mod frame;
pub mod graphics;
pub mod inline_images;
pub mod input;
pub mod markdown;
pub mod mission;
pub mod palette;
pub mod selection;
pub mod settings;
pub mod skill_picker;
pub mod tab_session;
pub mod tabs;
pub mod terminal;
pub mod theme;
pub mod transcript;
pub mod trust_panel;

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use crossterm::event::{Event, EventStream, MouseEventKind};
use futures::StreamExt;
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, ListState, Paragraph};
use ratatui::{Frame, Terminal};
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

use crate::agent::{AgentEvent, AgentParams, AgentRuntime, CompactionHandle, ProviderFactory};
use crate::attachment::{self, Attachment, AttachmentOrigin, KittyClipboardAssembler};
use crate::config::{AutoCloseMode, Config, GraphicsMode};
use crate::sandbox::{Posture, Sandbox};
use crate::skills::{Skill, SkillLoader, MAX_BODY_BYTES};
use crate::subagent::{JobState, SubagentTabInfo, SubagentUiEvent};
use crate::tui::attachments::AttachmentDraft;
use crate::tui::autocomplete::Autocomplete;
use crate::tui::composer::Composer;
use crate::tui::effects::{ChromeSnapshot, ChromeState, PointerShape, TerminalChrome};
use crate::tui::frame::FrameOutput;
use crate::tui::inline_images::InlineImageController;
use crate::tui::mission::ToastStack;
use crate::tui::selection::{Position, Selection};
use crate::tui::skill_picker::SkillPicker;
use crate::tui::tab_session::{TabEventStatus, TabSession, TabTelemetry};
use crate::tui::tabs::{AutoCloseOutcome, CloseRequest, RemovedTab, TabRegistry};
use crate::tui::terminal::TerminalGuard;
use crate::tui::transcript::{
    Hitbox, HitboxAction, LinkTarget, TranscriptArtifact, TranscriptRow, PRIORITY_TRANSCRIPT,
};
use crate::tui::trust_panel::TrustInfo;

pub use crate::tui::tab_session::{BlockKind, QueuedMessage, TabStatus, TranscriptBlock};
pub use crate::tui::transcript::{build_transcript_rows, tool_block_body, wrap_text};
#[cfg(test)]
pub(crate) use crate::tui::transcript::{error_kind, plain_row, wrap_line_spans};

/// A model-initiated `brokk ctl skill` activation, tagged with the session
/// that invoked it so the rail updates the owning agent tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInvocation {
    pub session_id: String,
    pub name: String,
    pub source: String,
}

/// A subagent that reached a terminal state, for out-of-band notifications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedSubagent {
    pub name: String,
    pub failed: bool,
}

/// Everything the TUI needs from the rest of the program.
///
/// Additive by design: settings and skill state live here rather than in a
/// second constructor.
pub struct TuiDeps {
    /// Shared configuration edited by the settings pane.
    pub config: Arc<RwLock<Config>>,
    pub session: crate::session::Session,
    pub workspace: PathBuf,
    /// Sandbox posture string: `bubblewrap` or `unsafe`.
    pub sandbox_posture: String,
    /// Builds a provider from the current config at the start of every turn.
    pub provider_factory: ProviderFactory,
    /// Sandbox used for every `bash` call.
    pub sandbox: Arc<Sandbox>,
    pub system_prompt: String,
    /// Optional bridge from the subagent manager into this UI. `None` in tests
    /// and when subagents are not wired.
    pub subagent_events: Option<mpsc::UnboundedReceiver<SubagentUiEvent>>,
    /// Optional bridge for model-initiated `brokk ctl skill` calls from the
    /// main session and subagents, so the rail can record each invocation on
    /// its owning tab. `None` in tests.
    pub skill_invocations: Option<mpsc::UnboundedReceiver<SkillInvocation>>,
    /// Optional bridge for `brokk ctl compact` requests from the main session
    /// and subagents, routed by session id to the owning tab. `None` in tests.
    pub compact_requests: Option<mpsc::UnboundedReceiver<crate::ctl::CompactRequest>>,
    /// Shared skill loader; the composer picker rescans it on open.
    pub skills: Arc<RwLock<SkillLoader>>,
    /// The session's `AGENTS.md` files, loaded once at startup.
    pub instructions: crate::instructions::InstructionSet,
    /// Explicit config file written by the settings pane (the `--config`
    /// override). `None` means [`Config::save`], which honors `BROKK_CONFIG`.
    pub config_path: Option<PathBuf>,
}

/// Stable identity for one agent tab.
///
/// The id is independent of the tab's position in the rail. All event,
/// dispatch, toast, and click routing uses the id; only rendering and ordinal
/// navigation look up the current index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TabId(u64);

impl TabId {
    /// Allocates a fresh process-wide identity.
    ///
    /// Identity only needs to be unique within one live TUI; a global counter
    /// keeps every tab constructor (including test fixtures) from ever
    /// reusing an id.
    fn next() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

const WHEEL_SCROLL_ROWS: isize = 3;

/// The main card's bottom-row scroll hint: one source for both the pixel card and
/// the bordered frame so their hints cannot diverge. It names the wheel because
/// the wheel scrolls the active tab's transcript wherever the pointer lands.
const SCROLL_HINT: &str = " drag to copy · wheel/PgDn scroll ";

/// One agent tab in the top rail.
#[derive(Clone)]
pub struct AgentTab {
    /// Stable identity, independent of the rail position.
    pub id: TabId,
    session: TabSession,
}

impl std::fmt::Debug for AgentTab {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let snapshot = self.session.snapshot();
        f.debug_struct("AgentTab")
            .field("id", &self.id)
            .field("name", &snapshot.name)
            .field("role", &snapshot.role)
            .field("blocks", &snapshot.blocks.len())
            .field("streaming", &snapshot.streaming.is_some())
            .field("busy", &self.is_busy())
            .finish()
    }
}

impl AgentTab {
    pub fn new(name: impl Into<String>, role: impl Into<String>) -> Self {
        Self {
            id: TabId::next(),
            session: TabSession::with_identity(name, role),
        }
    }

    pub fn from_subagent(info: SubagentTabInfo) -> Self {
        Self {
            id: TabId::next(),
            session: TabSession::from_subagent(info),
        }
    }

    pub fn session_mut(&mut self) -> &mut TabSession {
        &mut self.session
    }

    /// This tab's transcript session snapshot.
    pub fn transcript_snapshot(&self) -> crate::tui::tab_session::TabSessionSnapshot<'_> {
        self.session.snapshot()
    }

    pub fn main(workspace: &std::path::Path, posture: &str) -> Self {
        let body = format!(
            "Brokk is ready.\n\
             \n\
             Type a message and press Enter to start a turn. Brokk streams the answer,\n\
             runs bash calls in the workspace, and keeps going until it has a final answer.\n\
             Esc interrupts a running turn; Ctrl+C quits; Ctrl+S or F2 opens settings.\n\
             \n\
             workspace   {}\n\
             posture     {}\n\
             \n\
             Shift+Enter adds a newline. Drag across these rows to copy them with OSC 52.",
            workspace.display(),
            posture
        );
        let mut tab = Self {
            id: TabId::next(),
            session: TabSession::main_tab(),
        };
        tab.session.push_block(BlockKind::Welcome, body);
        tab
    }

    pub fn is_main(&self) -> bool {
        self.transcript_snapshot().is_main()
    }

    /// Whether a turn is live and cancellable.
    ///
    /// The cancel token is authoritative, not the sticky status or the
    /// runtime's transient busy flag: `run_turn` emits `Done` before clearing
    /// `busy`, so a close in that window must be treated as already settled.
    pub fn is_running(&self) -> bool {
        self.transcript_snapshot().is_running()
    }

    /// Whether a turn is running in this tab.
    pub fn is_busy(&self) -> bool {
        let snapshot = self.transcript_snapshot();
        snapshot.is_running() || snapshot.runtime().is_some_and(AgentRuntime::is_busy)
    }
}

/// How often a changed transcript may re-parse its markdown while streaming.
/// Deltas arrive far faster than a terminal can usefully repaint; ~30 fps is
/// smooth to the eye and keeps syntect/highlight parsing bounded.
pub const REPARSE_INTERVAL: Duration = Duration::from_millis(33);

/// Identifies one renderable transcript state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TranscriptCacheKey {
    tab: usize,
    width: usize,
    revision: u64,
    blocks: usize,
    streaming: usize,
    /// Whole elapsed seconds for running tool cards, so timers update in place.
    elapsed_secs: u64,
    /// Cell size used for inline image aspect-ratio layout.
    cell_width: u16,
    cell_height: u16,
    /// Busy tabs hide the retry affordance, so it invalidates cached artifacts.
    busy: bool,
}

/// Cached rendered transcript artifact, invalidated by tab/width/revision and
/// throttled to [`REPARSE_INTERVAL`] while the revision changes rapidly.
#[derive(Debug, Default)]
struct TranscriptCache {
    key: Option<TranscriptCacheKey>,
    artifact: TranscriptArtifact,
    parsed_at: Option<Instant>,
    parses: usize,
}

impl TranscriptCache {
    fn artifact(
        &mut self,
        key: TranscriptCacheKey,
        now: Instant,
        build: impl FnOnce() -> TranscriptArtifact,
    ) -> &TranscriptArtifact {
        if self.key == Some(key) {
            return &self.artifact;
        }
        // A tab/width change is a real layout change: rebuild immediately so a
        // resize or tab switch never shows the previous transcript. Only a
        // rapidly changing stream — same tab, same block count, both frames
        // streaming — is throttled; the next frame after the window rebuilds
        // with the freshest text.
        let rapid_stream = self.key.is_some_and(|old| {
            old.tab == key.tab
                && old.width == key.width
                && old.blocks == key.blocks
                && old.revision != key.revision
                && old.streaming > 0
                && key.streaming > 0
        });
        let throttled = rapid_stream
            && self
                .parsed_at
                .is_some_and(|at| now.saturating_duration_since(at) < REPARSE_INTERVAL);
        if !throttled {
            self.artifact = build();
            self.key = Some(key);
            self.parsed_at = Some(now);
            self.parses += 1;
        }
        &self.artifact
    }
}

/// A transient status hint in the footer.
#[derive(Debug, Clone)]
pub struct StatusLine {
    pub text: String,
    pub until: Instant,
}

/// The layout computed for one frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayoutAreas {
    pub viewport: Rect,
    pub top_rail: Rect,
    pub main: Rect,
    pub main_inner: Rect,
    pub trust: Rect,
    pub composer_input: Rect,
    /// Composer body rows the layout was built for. `render` re-measures the
    /// composer at this layout's width and re-runs when the two disagree.
    pub composer_rows: u16,
    /// One-row pending-message chip above the composer (zero height when the
    /// queue is empty).
    pub queue_chip: Rect,
    /// Footer hint line below the composer.
    pub footer: Rect,
}

/// What input handling asks the event loop to do.
///
/// Every input surface shares the one [`input::Command`] vocabulary.
pub use crate::tui::input::Command as AppAction;

fn transcript_focus_targets(hitboxes: &[Hitbox]) -> Vec<Hitbox> {
    let mut hitboxes: Vec<Hitbox> = hitboxes
        .iter()
        .filter(|hitbox| {
            matches!(
                hitbox.action,
                HitboxAction::OpenLink(_)
                    | HitboxAction::Copy(_)
                    | HitboxAction::Expand { .. }
                    | HitboxAction::Collapse { .. }
                    | HitboxAction::Retry { .. }
                    | HitboxAction::ZoomImage { .. }
            )
        })
        .cloned()
        .collect();
    hitboxes.sort_by_key(|hitbox| (hitbox.rect.y, hitbox.rect.x, hitbox.rect.width));
    hitboxes.dedup_by(|a, b| a.action == b.action && a.rect == b.rect);
    hitboxes
}

/// Maps a hovered/focused screen hitbox to `(row, start, end)` in the
/// transcript's rendered row/column space.
fn transcript_hover_range_for(
    hover: Option<&Hitbox>,
    focused: Option<&Hitbox>,
    inner: Rect,
    scroll: usize,
) -> Option<(usize, usize, usize)> {
    let hit = hover
        .filter(|hit| hit.priority <= PRIORITY_TRANSCRIPT)
        .or(focused)?;
    if hit.priority > PRIORITY_TRANSCRIPT
        || hit.rect.x < inner.x
        || hit.rect.x >= inner.right()
        || hit.rect.y < inner.y
    {
        return None;
    }
    let row = (hit.rect.y - inner.y) as usize + scroll;
    let start = (hit.rect.x - inner.x) as usize;
    let end = start
        .saturating_add(hit.rect.width as usize)
        .min(inner.width as usize);
    (start < end).then_some((row, start, end))
}

/// The live TUI state.
pub struct App {
    /// Shared dependencies, retained for settings/model changes.
    pub deps: TuiDeps,
    /// Open agent tabs; the main agent is always index 0.
    pub tabs: TabRegistry,
    pub composer: Composer,
    /// Images attached to the next (not yet sent) composer message.
    pub attachments: AttachmentDraft,
    /// Reassembles Kitty clipboard chunks across paste events.
    clipboard: KittyClipboardAssembler,
    pub input: input::InputOwner,
    pub trust: TrustInfo,
    /// Output of the most recent rendered frame. Replaced atomically by
    /// [`render`]; input, interaction, and graphics planning read only this.
    pub frame: FrameOutput,
    /// The hitbox under the pointer (visual only; never starts a selection).
    pub hover_hitbox: Option<Hitbox>,
    /// Rail position under the pointer, for hover styling and the tooltip.
    /// This is a position, not a stable tab identity.
    pub hover_tab_index: Option<usize>,
    pub hover_tab_rect: Option<Rect>,
    pub transcript_focus: Option<usize>,
    pointer_shape: PointerShape,
    /// Transcript hitbox pressed on mouse-down, activated on release only if
    /// no drag happened (drag always wins).
    pending_hitbox: Option<Hitbox>,
    /// Which provenance value has keyboard copy focus (F6 cycles, Ctrl+Y
    /// copies).
    pub trust_copy_focus: Option<trust_panel::CopyField>,
    pub selection: Selection,
    pub scroll: usize,
    /// Whether new streaming text should keep the view pinned to the bottom.
    /// Scrolling up clears this so reading history is never yanked away.
    pub follow_tail: bool,
    transcript_cache: TranscriptCache,
    pub status: Option<StatusLine>,
    pub toasts: ToastStack,
    /// Frame counter for the busy spinner.
    pub spinner: usize,
    /// Probed terminal capabilities; pixel chrome stays off until this says
    /// graphics are usable.
    capabilities: effects::Capabilities,
    pixel_mode: effects::PixelMode,
    chrome: graphics::ChromeController,
    /// Set when the terminal cleared the screen (resize or an explicit clear);
    /// the next frame re-places the surviving graphics, retransmitting their
    /// PNGs because the clear freed the terminal's image data.
    pending_graphics_revalidation: bool,
    /// The viewport the last drawn chrome plan was built for. A frame whose
    /// rendered viewport differs from this was cleared by ratatui's autoresize
    /// (or another full-screen clear) even when no `Event::Resize` has been
    /// processed yet, so the frame must re-place the surviving graphics.
    chrome_plan_viewport: Option<ratatui::layout::Rect>,
    inline: InlineImageController,
    pub terminal_chrome: TerminalChrome,
    /// Set when Esc interrupted the active turn; cleared by the next turn.
    chrome_interrupted: bool,
    /// Last native hyperlink preview emitted (url, x, y), to avoid rewriting
    /// the same cell every frame.
    link_preview: Option<(String, u16, u16)>,
    /// Set by Ctrl+C.
    pub quit: bool,
}

impl App {
    pub fn new(deps: TuiDeps) -> Self {
        let (model, context_window, turn_cap, notifications) = {
            let config = deps
                .config
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                config.provider.model.clone(),
                config.provider.context_window,
                config.session_turn_cap,
                config.terminal.notifications,
            )
        };
        let mut trust = TrustInfo {
            agent_name: "main".to_string(),
            posture: deps.sandbox_posture.clone(),
            ssh_forwarding: deps.sandbox.forwards_ssh_agent(),
            keyring_forwarding: deps.sandbox.forwards_keyring(),
            workspace: deps.workspace.clone(),
            git_branch: crate::tui::trust_panel::read_git_branch(&deps.workspace),
            instructions: Vec::new(),
            writable_paths: deps
                .sandbox
                .writable()
                .all()
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            telemetry: TabTelemetry::default(),
        };
        trust.set_instructions(&deps.instructions);
        let mut tab = AgentTab::main(&deps.workspace, &deps.sandbox_posture);
        tab.session_mut().set_session_identity(
            deps.session.id().to_string(),
            deps.session.dir().to_path_buf(),
        );
        tab.session_mut()
            .update_limits(model, context_window, turn_cap);
        let input = input::InputOwner::new(Autocomplete::new(deps.workspace.clone()));
        // Chrome, the trust face, inline images, and zoom share one terminal
        // image-id namespace so their placements can never collide.
        let image_ids = graphics::ImageIdAllocator::new();
        Self {
            deps,
            tabs: TabRegistry::new(tab),
            composer: Composer::new(),
            attachments: AttachmentDraft::new(),
            clipboard: KittyClipboardAssembler::new(),
            input,
            trust,
            frame: FrameOutput::default(),
            hover_hitbox: None,
            hover_tab_index: None,
            hover_tab_rect: None,
            transcript_focus: None,
            pointer_shape: PointerShape::Default,
            pending_hitbox: None,
            trust_copy_focus: None,
            selection: Selection::default(),
            scroll: 0,
            follow_tail: true,
            transcript_cache: TranscriptCache::default(),
            status: None,
            toasts: ToastStack::new(),
            spinner: 0,
            capabilities: effects::Capabilities::text_only(),
            pixel_mode: effects::PixelMode::TextOnly,
            chrome: graphics::ChromeController::with_allocator(
                graphics::DEFAULT_BUDGET_BYTES,
                image_ids.clone(),
            ),
            pending_graphics_revalidation: false,
            chrome_plan_viewport: None,
            inline: InlineImageController::with_allocator(
                graphics::DEFAULT_BUDGET_BYTES,
                image_ids,
            ),
            terminal_chrome: TerminalChrome::new(notifications),
            chrome_interrupted: false,
            link_preview: None,
            quit: false,
        }
    }

    pub fn set_capabilities(&mut self, capabilities: effects::Capabilities) {
        self.capabilities = capabilities;
    }

    fn resolve_pixel_mode(&self) -> effects::PixelMode {
        let policy = self
            .deps
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .terminal
            .graphics;
        effects::PixelMode::resolve(policy, &self.capabilities)
    }

    pub fn pixel_mode(&self) -> effects::PixelMode {
        self.pixel_mode
    }

    pub fn chrome(&self) -> &graphics::ChromeController {
        &self.chrome
    }

    /// Whether any modal or anchored overlay owns the frame right now.
    fn overlay_open(&self) -> bool {
        self.input.overlay_open()
    }

    /// Re-plans pixel chrome after the layout is known. Pure state update; the
    /// event loop drains the resulting effects after `terminal.draw`.
    ///
    /// The shell plan covers every tab; an open overlay replaces it with a
    /// dimmed backdrop plus an elevated card. Either way the controller
    /// debounces changes and reuses unchanged image ids.
    fn update_chrome(&mut self, pixel_mode: effects::PixelMode) {
        // ratatui's autoresize clears the whole screen (and with it every
        // placed image) inside `terminal.draw` whenever the backend size
        // changed, which can happen a frame before `Event::Resize` is even
        // processed. A frame whose rendered viewport differs from the one the
        // last chrome plan was built for has been cleared, so schedule the
        // re-placement immediately instead of waiting for the event.
        let viewport = self.frame.layout.viewport;
        let planned_for_pixel_chrome = self.chrome_plan_viewport;
        if pixel_mode.is_active() && planned_for_pixel_chrome != Some(viewport) {
            self.pending_graphics_revalidation = true;
        }
        let palette = graphics::ChromePalette::brand();
        let spec = if !pixel_mode.is_active() {
            // `graphics = "off"` is a policy, not just a capability fallback:
            // no new pixel chrome is planned even on a capable terminal.
            None
        } else if self.overlay_open() {
            Some(graphics::plan_overlay_chrome(
                viewport,
                self.input
                    .overlay_card(viewport, &self.frame.layout, self.tabs.len())
                    .unwrap_or_default(),
                palette,
            ))
        } else {
            let hints = graphics::ShellChromeHints {
                active_tab: self.active_tab_rect(),
                hovered_tab: self.hover_tab_rect,
                composer_focused: self.input.composer_focused(),
                composer_busy: self.active().is_busy(),
                rail_cards: self.frame.rail_cards.clone(),
            };
            Some(graphics::plan_shell_chrome_with(
                &self.frame.layout,
                palette,
                hints,
            ))
        };
        let cell = self
            .capabilities
            .cell_size
            .unwrap_or(graphics::DEFAULT_CELL_SIZE);
        self.chrome.set_cell_size(cell);
        let plans_chrome = pixel_mode.is_active() && spec.is_some();
        self.chrome.update(spec, pixel_mode);
        self.chrome_plan_viewport = plans_chrome.then_some(viewport);
        let face_rect = if pixel_mode.is_active() && !self.overlay_open() {
            self.frame.face_rect
        } else {
            None
        };
        self.chrome.update_face(face_rect, pixel_mode);
    }

    pub fn flush_graphics(&mut self, effects: &mut effects::Effects) {
        // Canonical turn-off ordering lives in docs/architecture.md
        // ("terminal profile + effects seam"): enable before placing, emit
        // this frame's teardown deletes, then pin the seam to the decision.
        if self.pixel_mode.is_active() {
            effects.set_pixel_mode(self.pixel_mode);
        }
        for effect in self.chrome.take_effects() {
            effects.emit(effect);
        }
        for effect in self.inline.take_effects() {
            effects.emit(effect);
        }
        effects.set_pixel_mode(self.pixel_mode);
    }

    /// Handles a terminal resize event.
    ///
    /// ratatui autoresizes (and clears the whole viewport) inside the next
    /// `terminal.draw`. The clear frees the terminal's image data, so the
    /// shell schedules a re-placement (with retransmission) for the frame
    /// that performs the clear.
    pub fn handle_resize(&mut self) {
        self.pending_graphics_revalidation = true;
    }

    /// Handles any other full-screen clear (for example an explicit
    /// `terminal.clear()`), scheduling the same re-placement as a resize.
    pub fn note_full_screen_clear(&mut self) {
        self.pending_graphics_revalidation = true;
    }

    /// Re-places the chrome and inline graphics that survived a full-screen
    /// clear, then clears the pending flag.
    ///
    /// A full-screen clear frees the terminal's image data, so the surviving
    /// placements are restored with fresh ids and retransmitted PNGs. Only
    /// the applied plan is re-emitted; a plan still debouncing is left to its
    /// normal apply.
    fn revalidate_graphics_after_draw(&mut self) {
        if !self.pending_graphics_revalidation {
            return;
        }
        self.pending_graphics_revalidation = false;
        self.chrome.revalidate();
        self.inline.revalidate();
    }

    pub fn inline_controller(&self) -> &InlineImageController {
        &self.inline
    }

    /// Whether inline images may be drawn for the current UI state.
    fn inline_visible(&self, pixel_mode: effects::PixelMode) -> bool {
        pixel_mode.is_active() && self.input.composer_focused()
    }

    /// Re-plans inline images after the transcript layout is known.
    fn update_inline_images(&mut self, pixel_mode: effects::PixelMode) {
        let cell = self
            .capabilities
            .cell_size
            .unwrap_or(graphics::DEFAULT_CELL_SIZE);
        self.inline.set_cell_size(cell);
        if !self.inline_visible(pixel_mode) {
            self.inline.hide();
            return;
        }
        if let Some(zoom) = &self.input.zoom {
            let rect = self.frame.zoom_rect.unwrap_or_else(|| {
                inline_images::zoom_rect(&zoom.attachment, self.frame.layout.main, cell)
            });
            self.inline.update_zoom(zoom, rect, pixel_mode);
            return;
        }
        let images = self.frame.inline_images.clone();
        self.inline.update_inline(
            &images,
            self.scroll,
            self.frame.layout.main_inner,
            pixel_mode,
        );
    }

    /// Drops every inline placement immediately (tab switch/overlay/explicit
    /// cleanup). Cached image bytes are released too.
    pub fn clear_inline_images(&mut self) {
        self.inline.clear();
        self.frame.inline_images.clear();
        self.frame.zoom_rect = None;
        self.close_zoom();
    }

    /// The trust-rail snapshot for the active tab: shared trust sections come
    /// from the session-level base, while telemetry, session provenance, and
    /// skills come from the active agent tab.
    pub fn active_trust(&self) -> TrustInfo {
        let shared = &self.trust;
        let snapshot = self.active().transcript_snapshot();
        TrustInfo {
            agent_name: snapshot.name.to_string(),
            posture: shared.posture.clone(),
            ssh_forwarding: shared.ssh_forwarding,
            keyring_forwarding: shared.keyring_forwarding,
            workspace: shared.workspace.clone(),
            git_branch: shared.git_branch.clone(),
            instructions: shared.instructions.clone(),
            writable_paths: shared.writable_paths.clone(),
            telemetry: snapshot.telemetry().clone(),
        }
    }

    pub fn active(&self) -> &AgentTab {
        self.tabs.active()
    }

    /// Index of the active tab in rail order.
    pub fn active_tab(&self) -> usize {
        self.tabs.active_index()
    }

    /// The screen rectangle of the active tab's rail label, if it was laid out
    /// this frame.
    fn active_tab_rect(&self) -> Option<Rect> {
        let id = self.tab_id_at(self.active_tab())?;
        self.frame
            .tab_hitboxes
            .iter()
            .find(|(_, hit)| *hit == id)
            .map(|(rect, _)| *rect)
    }

    pub fn tab_index(&self, id: TabId) -> Option<usize> {
        self.tabs.index_of(id)
    }

    pub fn tab_id_at(&self, index: usize) -> Option<TabId> {
        self.tabs.id_at(index)
    }

    pub(crate) fn tab_mut(&mut self, id: TabId) -> Option<&mut AgentTab> {
        self.tabs.tab_mut(id)
    }

    pub fn scroll_by(&mut self, delta: isize) {
        let limit = self.frame.max_scroll as isize;
        let current = self.scroll.min(self.frame.max_scroll) as isize;
        let next = (current + delta).clamp(0, limit.max(0));
        self.scroll = next as usize;
        self.follow_tail = self.scroll >= self.frame.max_scroll && self.frame.max_scroll > 0;
    }

    /// Scrolls to the end; rendering clamps to the real maximum.
    pub fn scroll_to_end(&mut self) {
        self.scroll = usize::MAX;
        self.follow_tail = true;
    }

    /// How many times the transcript has been re-rendered (markdown parsed).
    /// Tests use this to prove the streaming cache/throttle is effective.
    pub fn transcript_render_count(&self) -> usize {
        self.transcript_cache.parses
    }

    pub fn is_following_tail(&self) -> bool {
        self.follow_tail
    }

    /// Removes expired status hints and advances the busy spinner.
    pub fn tick(&mut self) {
        self.spinner = self.spinner.wrapping_add(1);
        if let Some(status) = &self.status {
            if Instant::now() >= status.until {
                self.status = None;
            }
        }
        self.tick_toasts(Instant::now());
    }

    /// Derives the terminal chrome state from the active tab.
    ///
    /// Busy wins over the tab's sticky done/failed marker so a new turn always
    /// shows progress; an interrupt flag wins over busy so Esc clears progress
    /// immediately while the runtime winds down.
    pub fn chrome_state(&self) -> ChromeState {
        if self.chrome_interrupted {
            return ChromeState::Interrupted;
        }
        let tab = self.active();
        let snapshot = tab.transcript_snapshot();
        if tab.is_busy() {
            if snapshot.has_active_tool_calls() {
                ChromeState::BashRunning
            } else {
                ChromeState::Thinking
            }
        } else if snapshot.status == TabStatus::Failed {
            ChromeState::Error
        } else if snapshot.status == TabStatus::Done {
            ChromeState::Done
        } else {
            ChromeState::Idle
        }
    }

    pub fn chrome_snapshot(&self) -> ChromeSnapshot {
        let notifications_enabled = self
            .deps
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .terminal
            .notifications;
        ChromeSnapshot {
            tab: self.active().transcript_snapshot().name.to_string(),
            state: self.chrome_state(),
            notifications_enabled,
        }
    }

    /// Applies derived chrome state, emitting only changed effects.
    pub fn sync_chrome(&mut self, effects: &mut effects::Effects, now: Instant) {
        let snapshot = self.chrome_snapshot();
        self.terminal_chrome.apply(&snapshot, effects, now);
    }

    pub fn tick_chrome(&mut self, effects: &mut effects::Effects, now: Instant) {
        self.terminal_chrome.tick(effects, now);
    }

    /// Enables focus reporting and publishes the initial title/progress.
    pub fn start_chrome(&mut self, effects: &mut effects::Effects, now: Instant) {
        self.terminal_chrome.enable_focus_reporting(effects);
        self.sync_chrome(effects, now);
    }

    pub fn note_focus(&mut self, focused: bool) {
        self.terminal_chrome.note_focus(focused);
    }

    fn set_status(&mut self, text: impl Into<String>, duration: Duration) {
        self.status = Some(StatusLine {
            text: text.into(),
            until: Instant::now() + duration,
        });
    }

    /// Resets the per-view state after the active tab or its position changes.
    /// Shared by tab activation and removal so the two paths cannot diverge.
    fn reset_tab_view(&mut self, clear_images: bool, close_picker: bool) {
        if clear_images {
            self.clear_inline_images();
        }
        self.scroll = 0;
        self.follow_tail = true;
        self.selection.clear();
        self.transcript_focus = None;
        self.hover_hitbox = None;
        self.hover_tab_index = None;
        self.hover_tab_rect = None;
        if close_picker {
            self.input.picker.close();
        }
    }

    pub fn activate_tab(&mut self, index: usize) {
        if let Some(activated) = self.tabs.activate_index(index) {
            // Subagent tabs have no slash-command UI; leaving main closes any
            // picker that was already open.
            self.reset_tab_view(activated.switched, index != 0);
            if activated.switched {
                self.close_deferred_auto_closes(activated.id);
            }
        }
    }

    /// Switches to a tab by stable identity. Missing ids are ignored so a late
    /// click for a removed tab never focuses a different one.
    pub fn activate_tab_id(&mut self, id: TabId) {
        if let Some(activated) = self.tabs.activate_id(id) {
            self.reset_tab_view(activated.switched, activated.index != 0);
            if activated.switched {
                self.close_deferred_auto_closes(activated.id);
            }
        }
    }

    /// Closes one tab by stable identity.
    ///
    /// Settled tabs are removed immediately. A running tab is marked closing,
    /// its turn is cancelled, and it is removed by [`Self::apply_agent_event`]
    /// when the turn settles. The main tab is never closable.
    pub fn close_tab(&mut self, id: TabId) {
        let request = self.tabs.request_close(id);
        self.apply_close_request(id, request);
    }

    fn apply_close_request(&mut self, id: TabId, request: CloseRequest) -> bool {
        match request {
            CloseRequest::Unknown | CloseRequest::AlreadyClosing => false,
            CloseRequest::MainProtected => {
                self.set_status("main tab cannot be closed", Duration::from_secs(3));
                false
            }
            CloseRequest::Cancelled { name, active } => {
                self.dismiss_tab_toasts(id);
                if active {
                    self.reset_tab_view(true, true);
                }
                self.set_status(
                    format!("closing {name} when its turn ends…"),
                    Duration::from_secs(4),
                );
                false
            }
            CloseRequest::Removed(removed) => {
                self.apply_tab_removal(*removed);
                true
            }
        }
    }

    /// Closes every settled subagent tab, leaving main and running tabs alone.
    /// Returns how many tabs were removed.
    pub fn close_finished_tabs(&mut self) -> usize {
        let requests = self.tabs.close_finished_subagent_tabs();
        let mut closed = 0;
        for (id, request) in requests {
            if self.apply_close_request(id, request) {
                closed += 1;
            }
        }
        if closed > 0 {
            self.set_status(
                format!("closed {closed} finished subagent tab(s)"),
                Duration::from_secs(3),
            );
        }
        closed
    }

    /// Dismisses view-local toasts targeting a tab that is closing or gone.
    fn dismiss_tab_toasts(&mut self, id: TabId) {
        self.toasts.dismiss_for_tab(id);
    }

    /// Removes a non-main agent tab by identity and keeps the active position on
    /// a surviving tab, preferring the left neighbour.
    ///
    /// Routing tables drop the removed identity, so later events or clicks for
    /// it are ignored. The main tab is never removed here.
    #[cfg(test)]
    pub(crate) fn remove_tab(&mut self, id: TabId) -> Option<AgentTab> {
        let removed = self.tabs.remove(id)?;
        Some(self.apply_tab_removal(removed))
    }

    /// Applies the view-local side effects of a tab the registry removed.
    fn apply_tab_removal(&mut self, removed: RemovedTab) -> AgentTab {
        let id = removed.tab.id;
        if !removed.keep_toasts {
            self.dismiss_tab_toasts(id);
        }
        self.frame
            .mission_card_rects
            .retain(|(_, tab_id)| *tab_id != id);
        self.frame
            .mission_close_rects
            .retain(|(_, tab_id)| *tab_id != id);

        if removed.active_changed {
            let close_picker = self.active_tab() != 0;
            self.reset_tab_view(true, close_picker);
        }
        if self.input.mission.open {
            self.input.mission.selected = self
                .input
                .mission
                .selected
                .min(self.tabs.len().saturating_sub(1));
        }
        removed.tab
    }

    /// Records a main-agent skill invocation in its tab's rail data.
    ///
    /// Slash-command and main-session `brokk ctl skill` paths call this with
    /// `"user"` or `"workspace"`; the rail renders the U/W marker on main.
    pub fn note_skill_invoked(&mut self, name: impl Into<String>, source: &str) {
        if let Some(main) = self.tabs.main_mut() {
            main.session_mut().note_skill(name, source);
        }
    }

    pub(crate) fn handle_compact_request(
        &mut self,
        request: crate::ctl::CompactRequest,
        ui_tx: &mpsc::UnboundedSender<(TabId, AgentEvent)>,
    ) {
        let Some(id) = self.tabs.tab_for_session(&request.session_id) else {
            let _ = request.reply.send(Err(format!(
                "no live agent tab for session {}",
                request.session_id
            )));
            return;
        };
        match self.start_compaction_in(id, ui_tx) {
            Ok(()) => {
                self.tabs.register_compact_reply(id, request.reply);
            }
            Err(error) => {
                let message = error.to_string();
                if let Some(tab) = self.tabs.tab_mut(id) {
                    tab.session_mut()
                        .push_block(BlockKind::Error, message.clone());
                }
                if self.tabs.is_active(id) {
                    self.scroll_to_end();
                    self.set_status(message.clone(), Duration::from_secs(5));
                }
                let _ = request.reply.send(Err(message));
            }
        }
    }

    /// Records a skill invocation on the tab that owns `session_id`.
    ///
    /// Events for a tab that has already been removed are ignored.
    pub fn note_skill_for_session(
        &mut self,
        session_id: &str,
        name: impl Into<String>,
        source: &str,
    ) {
        if let Some(tab) = self.tabs.tab_for_session_mut(session_id) {
            tab.session_mut().note_skill(name, source);
        }
    }

    /// Cycles keyboard copy focus through the provenance values (F6).
    fn cycle_trust_copy_focus(&mut self) {
        use trust_panel::CopyField;
        self.trust_copy_focus = match self.trust_copy_focus {
            None => Some(CopyField::SessionGuid),
            Some(CopyField::SessionGuid) => Some(CopyField::SessionTemp),
            Some(CopyField::SessionTemp) => None,
        };
        let text = match self.trust_copy_focus {
            Some(field) => format!("trust copy focus: {} — Ctrl+Y copies", field.label()),
            None => "trust copy focus cleared".to_string(),
        };
        self.set_status(text, Duration::from_secs(3));
    }

    /// Records the current skills catalog on every live runtime (main and
    /// subagent tabs alike) so each independently delivers a compact harness
    /// catalog-update note at its next turn boundary if it changed. Never
    /// rewrites the stable system prompt.
    fn broadcast_skill_catalog(&mut self, catalog: String) {
        for tab in &self.tabs {
            if let Some(runtime) = tab.transcript_snapshot().runtime() {
                runtime.set_skill_catalog(catalog.clone());
            }
        }
    }

    pub fn resolve_skill(&self, name: &str) -> Option<Skill> {
        self.deps
            .skills
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(name)
            .cloned()
    }

    /// Invokes `skill`: records the event, shows a self-describing block,
    /// injects the payload or already-active note as its own message, and
    /// starts a turn with `args`.
    pub fn invoke_skill(
        &mut self,
        skill: Skill,
        args: String,
        ui_tx: &mpsc::UnboundedSender<(TabId, AgentEvent)>,
    ) -> anyhow::Result<()> {
        let id = self.active().id;
        let session = self.deps.session.clone();
        let delivered = skill
            .deliver_activation(session.skill_activations(), false, |text| {
                if let Err(error) = crate::skills::record_activation(&session, &skill, text) {
                    tracing::warn!(
                        skill = %skill.name,
                        %error,
                        "failed to record skill invocation in the transcript"
                    );
                }
                Ok::<(), ()>(())
            })
            .expect("the best-effort skill audit never fails");
        self.note_skill_invoked(&skill.name, skill.source.as_str());

        if let Some(tab) = self.tabs.tab_mut(id) {
            let session = tab.session_mut();
            session.clear_welcome();
            session.push_block(BlockKind::Skill, skill_block_body(&skill));
        }
        self.scroll_to_end();

        let prompt = if args.trim().is_empty() {
            format!("Use the `{}` skill.", skill.name)
        } else {
            args
        };
        if let Some(tab) = self.tabs.tab_mut(id) {
            tab.session_mut().push_user_message(prompt.clone());
        }

        self.ensure_runtime(id);
        if let Some(runtime) = self
            .tabs
            .tab(id)
            .and_then(|tab| tab.transcript_snapshot().runtime())
        {
            runtime.inject_user_message(delivered);
        }
        self.start_turn(prompt, ui_tx)
    }

    /// Queues `message` on the active tab without starting a turn.
    fn enqueue_message(&mut self, text: String, attachments: Vec<Attachment>) {
        let Some(id) = self.tabs.active_id() else {
            return;
        };
        let Some(summary) = self.tabs.tab_mut(id).map(|tab| {
            tab.session_mut()
                .queue_message(QueuedMessage { text, attachments })
        }) else {
            return;
        };
        self.scroll_to_end();
        let suffix = if summary.images > 0 {
            format!(" · {} image(s)", summary.images)
        } else {
            String::new()
        };
        self.set_status(
            format!("queued · {} pending{suffix}", summary.pending),
            Duration::from_secs(2),
        );
    }

    /// Refreshes the `@` picker from the composer's current line/cursor.
    fn sync_autocomplete(&mut self) {
        let line = self.composer.line_before_cursor();
        self.input.autocomplete.refresh(&line);
    }

    /// Replaces the active `@query` with the highlighted path plus a space.
    fn accept_autocomplete(&mut self) {
        if let Some((start_col, path)) = self.input.autocomplete.accept() {
            let (_, column) = self.composer.cursor();
            if column >= start_col {
                self.composer
                    .replace_before_cursor(column - start_col, &format!("@{path} "));
            }
        }
    }

    /// Validates and stores `bytes`, then adds them to the pending composer
    /// attachments.
    ///
    /// Tests and the clipboard path both use this seam, so image handling is
    /// exercised without a real terminal clipboard.
    pub fn attach_image_bytes(
        &mut self,
        bytes: &[u8],
        mime: Option<&str>,
    ) -> Result<Attachment, String> {
        self.attach_image_bytes_from(bytes, mime, AttachmentOrigin::Paste)
    }

    /// Validates and stores `bytes` with an explicit origin, then adds it to the
    /// pending composer attachments.
    pub fn attach_image_bytes_from(
        &mut self,
        bytes: &[u8],
        mime: Option<&str>,
        origin: AttachmentOrigin,
    ) -> Result<Attachment, String> {
        self.check_attachment_capacity()?;
        let stored = attachment::store(&self.deps.session, bytes, mime, origin);
        self.finish_attachment(stored)
    }

    /// Reads and stores a local image path through the same validation and
    /// storage path as a paste.
    pub fn attach_image_path(
        &mut self,
        path: &std::path::Path,
        origin: AttachmentOrigin,
    ) -> Result<Attachment, String> {
        self.check_attachment_capacity()?;
        let stored = attachment::store_path(&self.deps.session, path, origin);
        self.finish_attachment(stored)
    }

    /// Shared insert/status/error step for every attachment source.
    fn finish_attachment(
        &mut self,
        stored: Result<Attachment, String>,
    ) -> Result<Attachment, String> {
        match stored {
            Ok(attachment) => {
                self.insert_pending_attachment(attachment.clone());
                Ok(attachment)
            }
            Err(error) => {
                let message = format!("attachment failed: {error}");
                self.set_status(message.clone(), Duration::from_secs(6));
                Err(message)
            }
        }
    }

    /// Attaches image paths from a drag/drop or path paste payload in arrival
    /// order. Returns one result per path.
    pub fn attach_image_paths(
        &mut self,
        paths: &[std::path::PathBuf],
        origin: AttachmentOrigin,
    ) -> Vec<Result<Attachment, String>> {
        paths
            .iter()
            .map(|path| self.attach_image_path(path, origin))
            .collect()
    }

    fn check_attachment_capacity(&mut self) -> Result<(), String> {
        match self.attachments.ensure_capacity() {
            Ok(()) => Ok(()),
            Err(message) => {
                self.set_status(message.clone(), Duration::from_secs(5));
                Err(message)
            }
        }
    }

    fn insert_pending_attachment(&mut self, attachment: Attachment) {
        let mut message = format!(
            "attached {} ({}/{}) · Ctrl+X removes the last image",
            attachment.chip_label(),
            self.attachments.len() + 1,
            attachment::MAX_ATTACHMENTS
        );
        if let Some(note) = &attachment.note {
            message.push_str(" · ");
            message.push_str(note);
        }
        self.attachments.push(attachment);
        self.set_status(message, Duration::from_secs(5));
    }

    /// Resolves local markdown image references in a completed assistant
    /// message, stores them through the attachment pipeline, and records them
    /// against the block so the transcript renders inline images after it.
    ///
    /// Remote and unsafe targets are never fetched; their alt text remains the
    /// visible fallback.
    fn attach_markdown_images(&mut self, id: TabId, block_index: usize, text: &str) {
        let images = crate::tui::markdown::extract_markdown_images(text);
        if images.is_empty() {
            return;
        }
        let mut stored = Vec::new();
        for image in images {
            if stored.len() >= attachment::MAX_ATTACHMENTS {
                self.set_status(
                    format!(
                        "markdown images capped at {} per message · {}",
                        attachment::MAX_ATTACHMENTS,
                        attachment::LIMITS_HINT
                    ),
                    Duration::from_secs(5),
                );
                break;
            }
            let Some(path) =
                attachment::resolve_local_image_path(&image.target, &self.deps.workspace)
            else {
                continue;
            };
            match attachment::store_path(&self.deps.session, &path, AttachmentOrigin::Markdown) {
                Ok(attachment) => stored.push(attachment),
                Err(error) => {
                    self.set_status(
                        format!("markdown image skipped: {error}"),
                        Duration::from_secs(5),
                    );
                }
            }
        }
        if stored.is_empty() {
            return;
        }
        if let Some(tab) = self.tabs.tab_mut(id) {
            tab.session_mut().attach_to_block(block_index, stored);
        }
    }

    /// Removes the most recently attached image (Ctrl+X).
    pub fn remove_last_attachment(&mut self) -> Option<Attachment> {
        self.attachments.pop().inspect(|removed| {
            self.set_status(
                format!("removed attachment {}", removed.chip_label()),
                Duration::from_secs(3),
            );
        })
    }

    fn hovered_copy_field(&self) -> Option<trust_panel::CopyField> {
        let hit = self.hover_hitbox.as_ref()?;
        self.frame
            .trust_copy_hitboxes
            .iter()
            .find(|copy| copy.rect == hit.rect)
            .map(|copy| copy.field)
    }

    fn transcript_focus_targets(&self) -> Vec<Hitbox> {
        transcript_focus_targets(&self.frame.transcript_hitboxes)
    }

    fn focused_transcript_hitbox(&self) -> Option<Hitbox> {
        let targets = self.transcript_focus_targets();
        self.transcript_focus
            .and_then(|index| targets.get(index).cloned())
    }

    fn move_transcript_focus(&mut self, delta: isize) {
        let count = self.transcript_focus_targets().len();
        if count == 0 {
            self.transcript_focus = None;
            self.set_status("no interactive transcript controls", Duration::from_secs(2));
            return;
        }
        let next = match self.transcript_focus {
            Some(current) => (current as isize + delta).rem_euclid(count as isize) as usize,
            None if delta >= 0 => 0,
            None => count - 1,
        };
        self.transcript_focus = Some(next);
    }

    /// Writes a native OSC 8 preview for the hovered/focused link into the
    /// footer. Ratatui cells carry no hyperlink attribute, so this is the
    /// feasible native-link surface; transcript links remain clickable through
    /// their hitboxes regardless of terminal support.
    pub fn sync_link_preview(&mut self, effects: &mut effects::Effects) {
        let focused = self.focused_transcript_hitbox();
        let target = self
            .hover_hitbox
            .as_ref()
            .or(focused.as_ref())
            .and_then(|hit| match &hit.action {
                HitboxAction::OpenLink(target) => Some(target.clone()),
                _ => None,
            });
        let Some(target) = target else {
            self.link_preview = None;
            return;
        };
        let footer = self.frame.layout.footer;
        if footer.width == 0 || footer.height == 0 {
            self.link_preview = None;
            return;
        }
        let url = match &target {
            LinkTarget::Url(url) => url.clone(),
            LinkTarget::File(path) => path.display().to_string(),
        };
        let mut label = format!("↗ {url}");
        let width = footer.width as usize;
        if label.chars().count() > width {
            label = label
                .chars()
                .take(width.saturating_sub(1))
                .collect::<String>()
                + "…";
        }
        let x = footer
            .right()
            .saturating_sub(label.chars().count().min(width) as u16);
        let key = (url.clone(), x, footer.y);
        if self.link_preview.as_ref() == Some(&key) {
            return;
        }
        self.link_preview = Some(key);
        effects.emit(effects::Effect::HyperlinkPreview {
            url,
            label,
            x,
            y: footer.y,
        });
    }

    /// Emits a pointer-shape change when the pointer enters or leaves a
    /// clickable surface. Capability gating happens inside `Effects`.
    pub fn sync_pointer(&mut self, effects: &mut effects::Effects) {
        let desired = if self.hover_hitbox.is_some() {
            PointerShape::Pointer
        } else {
            PointerShape::Default
        };
        if self.pointer_shape != desired {
            self.pointer_shape = desired;
            effects.emit(effects::Effect::SetPointerShape(desired));
        }
    }

    fn position_at(&self, column: u16, row: u16) -> Position {
        let inner = self.frame.layout.main_inner;
        Position::new(
            self.scroll + row.saturating_sub(inner.y) as usize,
            column.saturating_sub(inner.x) as usize,
        )
    }

    fn position_at_clamped(&self, column: u16, row: u16) -> Position {
        let inner = self.frame.layout.main_inner;
        let x = column.clamp(
            inner.x,
            inner.x.saturating_add(inner.width.saturating_sub(1)),
        );
        let y = row.clamp(
            inner.y,
            inner.y.saturating_add(inner.height.saturating_sub(1)),
        );
        self.position_at(x, y)
    }

    /// Appends a notice/error block without going through the composer.
    pub fn push_block(&mut self, kind: BlockKind, body: impl Into<String>) {
        self.tabs.active_mut().session_mut().push_block(kind, body);
        self.scroll_to_end();
    }

    fn ensure_runtime(&mut self, id: TabId) {
        let Some(tab) = self.tabs.tab(id) else {
            return;
        };
        if tab.transcript_snapshot().runtime().is_some() {
            return;
        }
        let catalog = self
            .deps
            .skills
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .catalog();
        let runtime = AgentRuntime::new(
            AgentParams {
                provider_factory: self.deps.provider_factory.clone(),
                sandbox: self.deps.sandbox.clone(),
                session: self.deps.session.clone(),
                config: self.deps.config.clone(),
                initial_context: crate::prompt::initial_context(&self.deps.instructions, &catalog),
                skills_catalog: catalog,
            },
            self.deps.system_prompt.clone(),
        );
        if let Some(tab) = self.tabs.tab_mut(id) {
            tab.session_mut().set_runtime(runtime);
        }
    }

    /// Starts a turn in the active tab and forwards its events into `ui_tx`.
    ///
    /// The caller has already appended the user block. Pending composer
    /// attachments are consumed; if the turn cannot start they are restored so
    /// nothing is silently dropped.
    pub fn start_turn(
        &mut self,
        prompt: String,
        ui_tx: &mpsc::UnboundedSender<(TabId, AgentEvent)>,
    ) -> anyhow::Result<()> {
        let id = self.active().id;
        let attachments = self.attachments.take_all();
        let result = self.start_turn_in_with_attachments(id, prompt, attachments.clone(), ui_tx);
        if result.is_err() {
            self.attachments.restore(attachments);
        }
        result
    }

    pub(crate) fn start_compaction(
        &mut self,
        ui_tx: &mpsc::UnboundedSender<(TabId, AgentEvent)>,
    ) -> anyhow::Result<()> {
        let id = self.active().id;
        self.start_compaction_in(id, ui_tx)
    }

    pub(crate) fn start_compaction_in(
        &mut self,
        id: TabId,
        ui_tx: &mpsc::UnboundedSender<(TabId, AgentEvent)>,
    ) -> anyhow::Result<()> {
        if self.tabs.tab(id).is_none() {
            anyhow::bail!("cannot compact: unknown tab {id:?}");
        }
        if self.tabs.tab(id).is_some_and(|tab| tab.is_busy()) {
            anyhow::bail!("cannot compact: an agent turn or compaction is already running");
        }
        self.ensure_runtime(id);
        let catalog = self
            .deps
            .skills
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .catalog();
        let runtime = self
            .tabs
            .tab(id)
            .and_then(|tab| tab.transcript_snapshot().runtime().cloned())
            .expect("runtime was just ensured");
        runtime.set_skill_catalog(catalog);
        let handle = runtime
            .spawn_compaction()
            .map_err(|error| anyhow::anyhow!("cannot compact: {error}"))?;
        if let Some(tab) = self.tabs.tab_mut(id) {
            tab.session_mut().admit_compaction(handle.cancel.clone());
        }
        self.chrome_interrupted = false;
        if self.tabs.is_active(id) {
            self.set_status("compacting…", Duration::from_secs(2));
        }

        let tx = ui_tx.clone();
        let CompactionHandle {
            mut events, join, ..
        } = handle;
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if tx.send((id, event)).is_err() {
                    break;
                }
            }
            let _ = join.await;
        });
        Ok(())
    }

    /// Starts a turn in a specific tab identified by stable identity (queued
    /// dispatches, subagent tabs).
    pub fn start_turn_in(
        &mut self,
        id: TabId,
        prompt: String,
        ui_tx: &mpsc::UnboundedSender<(TabId, AgentEvent)>,
    ) -> anyhow::Result<()> {
        self.start_turn_in_with_attachments(id, prompt, Vec::new(), ui_tx)
    }

    /// Starts a turn with image attachments in a specific tab.
    ///
    /// This is the single gate that rejects attachments when vision is
    /// disabled; no turn starts and no image is dropped.
    pub fn start_turn_in_with_attachments(
        &mut self,
        id: TabId,
        prompt: String,
        attachments: Vec<Attachment>,
        ui_tx: &mpsc::UnboundedSender<(TabId, AgentEvent)>,
    ) -> anyhow::Result<()> {
        if self.tabs.tab(id).is_none() {
            anyhow::bail!("unknown tab {id:?}");
        }
        let tab_id = id;

        if !attachments.is_empty() {
            let vision = self
                .deps
                .config
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .provider
                .vision;
            if !vision {
                let message =
                    "vision is disabled in settings — enable it or remove the attached image(s)"
                        .to_string();
                self.set_status(message.clone(), Duration::from_secs(6));
                anyhow::bail!(message);
            }
        }

        let mut parts = Vec::with_capacity(attachments.len());
        for attachment in &attachments {
            parts.push(attachment.image_part().map_err(anyhow::Error::msg)?);
        }

        if let Some(tab) = self.tabs.tab_mut(id) {
            tab.session_mut().clear_welcome();
        }
        self.ensure_runtime(id);
        let catalog = self
            .deps
            .skills
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .catalog();
        let runtime = self
            .tabs
            .tab(id)
            .and_then(|tab| tab.transcript_snapshot().runtime().cloned())
            .expect("runtime was just ensured");
        // New-turn catalog check: record the current catalog so the runtime can
        // emit a single harness update note at this turn boundary if it differs
        // from what was last delivered. This never touches the system prompt.
        runtime.set_skill_catalog(catalog);
        let handle = if parts.is_empty() {
            runtime.spawn_turn(prompt)?
        } else {
            runtime.spawn_turn_with_attachments(prompt, parts)?
        };

        // Only an accepted turn means the tab is not finished. A rejected
        // follow-up (bad image/vision off) leaves any deferred auto-close and
        // cancelled marker intact.
        self.tabs.clear_auto_close_deferral(id);
        for attachment in &attachments {
            let _ = self
                .deps
                .session
                .record(&crate::session::TranscriptEvent::attachment(
                    &attachment.id,
                    &attachment.mime,
                    attachment.bytes as u64,
                    attachment.width,
                    attachment.height,
                    attachment.path.display().to_string(),
                    attachment.origin.as_str(),
                ));
        }

        if let Some(tab) = self.tabs.tab_mut(id) {
            tab.session_mut()
                .admit_turn(handle.cancel.clone(), Instant::now());
        }
        self.chrome_interrupted = false;
        if self.tabs.is_active(id) {
            self.set_status("thinking…", Duration::from_secs(2));
        }

        let tx = ui_tx.clone();
        let crate::agent::AgentHandle {
            mut events, join, ..
        } = handle;
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if tx.send((tab_id, event)).is_err() {
                    break;
                }
            }
            let _ = join.await;
        });
        Ok(())
    }

    /// Undoes a user block for a turn that could not start and restores the
    /// composer text.
    pub fn restore_after_failed_submit(&mut self, prompt: String) {
        self.tabs
            .active_mut()
            .session_mut()
            .restore_failed_submit(&prompt);
        self.composer.insert_text(&prompt);
        self.scroll_to_end();
    }

    /// Applies one agent event for the tab with stable identity `id` to the UI
    /// state. Late events for a removed tab are ignored.
    pub fn apply_agent_event(&mut self, id: TabId, event: AgentEvent) {
        let Some(tab) = self.tabs.tab(id) else {
            return;
        };
        let is_active = self.tabs.is_active(id);
        let runtime_turns = tab
            .transcript_snapshot()
            .runtime()
            .map(AgentRuntime::turns_used);
        let compact_notice = match &event {
            AgentEvent::Notice(message)
                if message.starts_with(crate::working_context::COMPACTION_NOTICE_PREFIX) =>
            {
                Some(message.clone())
            }
            _ => None,
        };
        let compact_error = match &event {
            AgentEvent::Error(message) => Some(message.clone()),
            _ => None,
        };
        let is_done = matches!(event, AgentEvent::Done);
        let outcome = self
            .tabs
            .tab_mut(id)
            .expect("tab existence was just checked")
            .session_mut()
            .apply_event(event, Instant::now(), runtime_turns);
        self.tabs
            .note_compact_event(id, compact_notice, compact_error);
        if is_done {
            self.tabs.settle_compact_reply(id);
        }
        if outcome.turn_finished || outcome.compaction_finished {
            if let Some(removed) = self.tabs.remove_if_closing(id) {
                // The cancelled turn or compaction settled: remove the tab now
                // and skip the normal completion path so no queued follow-up
                // can be dispatched.
                self.apply_tab_removal(removed);
                return;
            }
        }
        if is_active {
            if let Some(status) = outcome.status {
                match status {
                    TabEventStatus::Info(text) => {
                        self.set_status(text, Duration::from_secs(2));
                    }
                    TabEventStatus::Error(message) => {
                        let first = message.lines().next().unwrap_or(&message);
                        self.set_status(format!("error: {first}"), Duration::from_secs(5));
                    }
                    TabEventStatus::Notice(message) => {
                        self.set_status(message, Duration::from_secs(4));
                    }
                }
            }
        }
        if let Some(assistant) = outcome.assistant {
            self.attach_markdown_images(id, assistant.block_index, &assistant.text);
        }
        if outcome.interrupted {
            self.chrome_interrupted = true;
        }
        if let Some(message) = outcome.queued {
            self.tabs.queue_dispatch(id, message);
        }
        if outcome.scroll && is_active && self.follow_tail {
            self.scroll_to_end();
        }
        // A follow-up turn on an already-finished job is settled by its own
        // `Done`; the manager's one-shot `Finished` event is long gone.
        if outcome.turn_finished
            && self
                .tabs
                .tab(id)
                .is_some_and(|tab| tab.transcript_snapshot().job_finished())
        {
            self.consider_auto_close(id);
        }
    }

    /// Persists and applies a settings config without resetting the session.
    ///
    /// The sandbox is rebuilt only when a field baked into it at
    /// construction changed (writable paths, forwarding, agent socket), and
    /// the main runtime's stable system prompt and sandbox are pointed at the
    /// new environment for its next turn. Subagent tabs are spawn-frozen: they
    /// keep the sandbox and system prompt they were created with. Provider,
    /// model, and context settings are read from the shared config at each
    /// turn start, so only the shared `Arc<RwLock<Config>>` needs updating for
    /// them to take effect.
    pub(crate) fn save_settings(&mut self, config: Config) {
        let extras_changed = {
            let current = self
                .deps
                .config
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Every field is baked into the sandbox at construction, so a
            // change to any of them requires a rebuild.
            current.sandbox.extra_writable_paths != config.sandbox.extra_writable_paths
                || current.sandbox.forward_ssh_agent != config.sandbox.forward_ssh_agent
                || current.sandbox.ssh_agent_socket != config.sandbox.ssh_agent_socket
                || current.sandbox.forward_keyring != config.sandbox.forward_keyring
                || current.sandbox.keyring_bus_address != config.sandbox.keyring_bus_address
                || current.sandbox.shadow_ssh_config != config.sandbox.shadow_ssh_config
        };

        let new_sandbox = if extras_changed {
            let posture = if self.deps.sandbox_posture == Posture::Unsafe.label() {
                Posture::Unsafe
            } else {
                Posture::Bubblewrap
            };
            match Sandbox::with_posture(
                &config,
                &self.deps.workspace,
                self.deps.session.dir(),
                posture,
            ) {
                Ok(sandbox) => Some(sandbox),
                Err(error) => {
                    let message = format!("cannot apply sandbox settings: {error:#}");
                    if let Some(settings) = self.input.settings.as_mut() {
                        settings.set_error(message.clone());
                    }
                    self.set_status(message, Duration::from_secs(6));
                    return;
                }
            }
        } else {
            None
        };

        if let Err(error) = persist_config(&config, self.deps.config_path.as_ref()) {
            let message = format!("could not save config: {error:#}");
            if let Some(settings) = self.input.settings.as_mut() {
                settings.set_error(message.clone());
            }
            self.set_status(message, Duration::from_secs(6));
            return;
        }

        *self
            .deps
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = config.clone();
        if config.subagent_auto_close == AutoCloseMode::Off {
            self.tabs.clear_auto_close_deferrals();
        }
        if let Some(sandbox) = new_sandbox {
            self.deps.sandbox = Arc::new(sandbox);
        }
        // Re-derive the rail's forwarding indicators from the sandbox that now
        // governs execution: the same rebuilt sandbox the agent runs bash
        // through, so the rail can never disagree with the mount and
        // environment passed to bwrap.
        self.trust.ssh_forwarding = self.deps.sandbox.forwards_ssh_agent();
        self.trust.keyring_forwarding = self.deps.sandbox.forwards_keyring();
        // Rebuild only from workspace/sandbox: the stable system
        // prompt never embeds project instructions or the skills catalog.
        self.deps.system_prompt = crate::prompt::system_prompt(
            &self.deps.workspace,
            &self.deps.sandbox,
            &self.deps.session.context_path(),
        );

        if let Some(main) = self.tabs.main_mut() {
            if let Some(runtime) = main.session_mut().runtime_mut() {
                runtime.update_session(self.deps.sandbox.clone(), self.deps.system_prompt.clone());
            }
        }

        // Main's rail telemetry follows the saved config immediately (the next
        // turn picks it up). Subagent tabs keep their spawn-frozen values.
        if let Some(main) = self.tabs.main_mut() {
            main.session_mut().update_limits(
                config.provider.model.clone(),
                config.provider.context_window,
                config.session_turn_cap,
            );
        }
        self.input.settings = None;
        self.set_status(
            "✔ settings saved — provider/model apply to the next turn",
            Duration::from_secs(4),
        );
    }

    /// Takes the prompts whose turns became due, for the event loop to start.
    pub fn drain_pending_dispatches(&mut self) -> Vec<(TabId, QueuedMessage)> {
        self.tabs.take_pending_dispatches()
    }

    /// Starts every due queued turn, restoring the queue entry on failure.
    ///
    /// Targets are resolved by stable identity at dispatch time. A queued
    /// message for a tab removed in the meantime is dropped safely.
    pub(crate) fn dispatch_pending(&mut self, ui_tx: &mpsc::UnboundedSender<(TabId, AgentEvent)>) {
        for (id, message) in self.drain_pending_dispatches() {
            if let Err(error) = self.start_turn_in_with_attachments(
                id,
                message.text.clone(),
                message.attachments.clone(),
                ui_tx,
            ) {
                if let Some(tab) = self.tab_mut(id) {
                    tab.session_mut().requeue_front(message);
                }
                self.apply_agent_event(id, AgentEvent::Error(error.to_string()));
            }
        }
    }

    /// Applies one bridge event from the subagent manager.
    ///
    /// A spawned job becomes a tab after `main`; its runtime is the job's own,
    /// so `start_turn_in` and the per-tab queue work unchanged. Job events are
    /// routed through the same [`Self::apply_agent_event`] path as the main
    /// agent, so markdown/tool/error rendering is identical.
    pub fn apply_subagent_event(&mut self, event: SubagentUiEvent) -> Option<FinishedSubagent> {
        match event {
            SubagentUiEvent::Spawned(info) => {
                self.add_subagent_tab(info);
                None
            }
            SubagentUiEvent::Event { id, event } => {
                if let Some(tab_id) = self.tabs.job_tab(&id) {
                    self.apply_agent_event(tab_id, event);
                }
                None
            }
            SubagentUiEvent::Finished { id, state } => {
                let tab_id = self.tabs.job_tab(&id)?;
                if let Some(removed) = self.tabs.remove_if_closing(tab_id) {
                    // A close requested while this job was running wins over
                    // its finish marker and toast.
                    self.apply_tab_removal(removed);
                    return None;
                }
                let terminal = self
                    .tabs
                    .tab_mut(tab_id)?
                    .session_mut()
                    .note_job_state(state);
                let name = self
                    .tabs
                    .tab(tab_id)?
                    .transcript_snapshot()
                    .name
                    .to_string();
                if self.tabs.is_active(tab_id) {
                    self.set_status(
                        format!("subagent {name} {}", state.as_str()),
                        Duration::from_secs(3),
                    );
                }
                // Completion and failure raise a capped, clickable toast.
                // Running finishes are not a terminal transition.
                let finished = match state {
                    JobState::Done => {
                        self.raise_subagent_toast(tab_id, false);
                        Some(FinishedSubagent {
                            name,
                            failed: false,
                        })
                    }
                    JobState::Failed => {
                        self.raise_subagent_toast(tab_id, true);
                        Some(FinishedSubagent { name, failed: true })
                    }
                    JobState::Running => None,
                };
                // Toast/notification paths have already run; closing the tab
                // now keeps its completion toast alive for the fallback.
                if terminal {
                    self.consider_auto_close(tab_id);
                }
                finished
            }
        }
    }

    /// Emits the optional desktop notification for a finished subagent.
    ///
    /// The in-app toast is always raised; this only adds the out-of-band
    /// notification path, gated by focus, settings, and the shared rate limit.
    pub fn notify_subagent_finished(
        &mut self,
        finished: &FinishedSubagent,
        effects: &mut effects::Effects,
        now: Instant,
    ) -> bool {
        self.terminal_chrome.notify_subagent_finished(
            finished.name.clone(),
            finished.failed,
            effects,
            now,
        )
    }

    fn add_subagent_tab(&mut self, info: SubagentTabInfo) {
        let (_, job_id) = self.tabs.push_subagent(info);
        self.set_status(
            format!("subagent {} spawned", job_id),
            Duration::from_secs(3),
        );
    }

    fn subagent_auto_close_mode(&self) -> AutoCloseMode {
        self.deps
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .subagent_auto_close
    }

    /// Applies the live auto-close policy to one settled tab.
    pub(crate) fn consider_auto_close(&mut self, id: TabId) {
        let mode = self.subagent_auto_close_mode();
        let outcome = self.tabs.consider_auto_close(id, mode);
        self.apply_auto_close_outcome(outcome);
    }

    /// Closes deferred tabs once the user has activated another tab.
    pub(crate) fn close_deferred_auto_closes(&mut self, newly_active: TabId) {
        let mode = self.subagent_auto_close_mode();
        for outcome in self.tabs.close_deferred_auto_closes(newly_active, mode) {
            self.apply_auto_close_outcome(outcome);
        }
    }

    fn apply_auto_close_outcome(&mut self, outcome: AutoCloseOutcome) {
        match outcome {
            AutoCloseOutcome::None => {}
            AutoCloseOutcome::Deferred { name } => {
                self.set_status(
                    format!("{name} finished · closes when you switch tabs"),
                    Duration::from_secs(4),
                );
            }
            AutoCloseOutcome::Removed(removed) => {
                let tab = self.apply_tab_removal(*removed);
                let name = tab.transcript_snapshot().name.to_string();
                self.set_status(
                    format!("auto-closed {name} · result stays available to main"),
                    Duration::from_secs(3),
                );
            }
        }
    }
}

/// Persists config without stalling the async TUI event loop.
///
/// The write is tiny, but `block_in_place` keeps it off the reactor thread on
/// the multi-thread runtime. Tests and sync callers (no runtime, or a
/// current-thread runtime where `block_in_place` panics) write directly.
fn persist_config(config: &Config, path: Option<&PathBuf>) -> crate::error::Result<()> {
    let save = || match path {
        Some(path) => config.save_to(path),
        None => config.save(),
    };

    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(save)
        }
        _ => save(),
    }
}

/// Runs the TUI until the user quits.
pub async fn run(deps: TuiDeps) -> anyhow::Result<()> {
    if !io::stdout().is_terminal() {
        return Ok(());
    }

    let (manage_colors, graphics_policy) = {
        let config = deps
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (config.terminal.manage_colors, config.terminal.graphics)
    };
    let graphics_allowed = graphics_policy == GraphicsMode::Auto;

    let mut guard = TerminalGuard::enter(manage_colors, graphics_policy)?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    // Probe once after entering the alternate screen. Results are advisory:
    // slow/malformed/missing replies leave the terminal text-only. With
    // graphics off the probe omits the Kitty graphics query entirely.
    let capabilities = effects::probe_with_graphics(graphics_allowed);
    guard.set_capabilities(capabilities.clone());

    let mut app = App::new(deps);
    app.set_capabilities(capabilities);
    // `Terminal::new`/`clear` above cleared the whole screen, which the
    // graphics protocol treats as removing every image. Nothing is applied
    // yet, but recording the clear here keeps the startup path on the same
    // revalidation rule as later resizes and explicit clears.
    app.note_full_screen_clear();
    let mut external = ExternalEvents {
        subagent_events: app.deps.subagent_events.take(),
        skill_invocations: app.deps.skill_invocations.take(),
        compact_requests: app.deps.compact_requests.take(),
    };
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();
    let result = event_loop(
        &mut terminal,
        &mut app,
        &ui_tx,
        &mut ui_rx,
        &mut external,
        &mut guard,
    )
    .await;
    guard.restore();
    result
}

type UiEvents = mpsc::UnboundedReceiver<(TabId, AgentEvent)>;
type SubagentEvents = mpsc::UnboundedReceiver<SubagentUiEvent>;
type SkillInvocations = mpsc::UnboundedReceiver<SkillInvocation>;
type CompactRequests = mpsc::UnboundedReceiver<crate::ctl::CompactRequest>;

struct ExternalEvents {
    subagent_events: Option<SubagentEvents>,
    skill_invocations: Option<SkillInvocations>,
    compact_requests: Option<CompactRequests>,
}

async fn next_compact_request(
    rx: &mut Option<CompactRequests>,
) -> Option<crate::ctl::CompactRequest> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_subagent_event(rx: &mut Option<SubagentEvents>) -> Option<SubagentUiEvent> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_skill_invocation(rx: &mut Option<SkillInvocations>) -> Option<SkillInvocation> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// The signed rows one mouse wheel reports: `ScrollUp` above, `ScrollDown`
/// below. Touchpad axes (`ScrollLeft`/`ScrollRight`) and every other kind report
/// no rows and are ignored.
fn wheel_delta(kind: MouseEventKind) -> Option<isize> {
    match kind {
        MouseEventKind::ScrollUp => Some(-1),
        MouseEventKind::ScrollDown => Some(1),
        _ => None,
    }
}

/// Draws one frame and flushes the graphics it planned.
///
/// ratatui performs its autoresize (and the resulting full-screen clear) inside
/// `terminal.draw`, so graphics revalidation must happen after the draw and
/// before the flush; placing images earlier would emit them into a screen that
/// is about to be cleared.
fn draw_frame<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    effects: &mut effects::Effects,
) -> Result<(), B::Error> {
    effects.begin_frame();
    let draw_result = terminal.draw(|frame| {
        render(frame, app);
    });
    if draw_result.is_ok() {
        app.revalidate_graphics_after_draw();
        app.flush_graphics(effects);
    }
    effects.end_frame();
    draw_result?;
    Ok(())
}

async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    ui_tx: &mpsc::UnboundedSender<(TabId, AgentEvent)>,
    ui_rx: &mut UiEvents,
    external: &mut ExternalEvents,
    guard: &mut TerminalGuard,
) -> anyhow::Result<()> {
    let mut terminal_events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    app.start_chrome(guard.effects_mut(), Instant::now());

    loop {
        // Settings can toggle color ownership mid-session; apply the latest
        // policy before drawing so the next frame never writes a stale escape.
        let manage_colors = app
            .deps
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .terminal
            .manage_colors;
        guard.effects_mut().set_manage_colors(manage_colors);

        // `draw_frame` owns synchronized framing and resolves/flushes graphics;
        // see docs/architecture.md ("terminal profile + effects seam").
        let draw_result = draw_frame(terminal, app, guard.effects_mut());
        draw_result?;
        guard.set_pixel_mode(app.pixel_mode());
        if app.quit {
            break;
        }

        tokio::select! {
            maybe = terminal_events.next() => {
                match maybe {
                    Some(Ok(Event::Key(key))) => {
                        let command = app.handle_key(key);
                        dispatch_terminal_command(app, command, ui_tx, guard.effects_mut())?;
                    }
                    Some(Ok(Event::Mouse(mouse))) => {
                        let command = app.handle_mouse(mouse);
                        dispatch_terminal_command(app, command, ui_tx, guard.effects_mut())?;
                    }
                    Some(Ok(Event::Paste(text))) => app.handle_paste(&text),
                    Some(Ok(Event::Resize(_, _))) => app.handle_resize(),
                    Some(Ok(Event::FocusGained)) => app.note_focus(true),
                    Some(Ok(Event::FocusLost)) => app.note_focus(false),
                    Some(Err(error)) => return Err(error.into()),
                    None => break,
                }
            }
            maybe = ui_rx.recv() => {
                if let Some((index, event)) = maybe {
                    app.apply_agent_event(index, event);
                    app.dispatch_pending(ui_tx);
                }
            }
            maybe = next_subagent_event(&mut external.subagent_events) => {
                if let Some(event) = maybe {
                    if let Some(finished) = app.apply_subagent_event(event) {
                        let now = Instant::now();
                        app.notify_subagent_finished(&finished, guard.effects_mut(), now);
                    }
                    app.dispatch_pending(ui_tx);
                }
            }
            maybe = next_skill_invocation(&mut external.skill_invocations) => {
                if let Some(invocation) = maybe {
                    // Model-initiated `brokk ctl skill`; route to the tab whose
                    // session invoked it (main or a subagent).
                    app.note_skill_for_session(
                        &invocation.session_id,
                        invocation.name,
                        &invocation.source,
                    );
                }
            }
            maybe = next_compact_request(&mut external.compact_requests) => {
                if let Some(request) = maybe {
                    app.handle_compact_request(request, ui_tx);
                }
            }
            _ = tick.tick() => {}
        }
        app.tick();
        app.sync_pointer(guard.effects_mut());
        let now = Instant::now();
        app.sync_chrome(guard.effects_mut(), now);
        app.sync_link_preview(guard.effects_mut());
        app.tick_chrome(guard.effects_mut(), now);
    }
    Ok(())
}

/// Applies the one command seam's async and terminal side effects. Shared by
/// keyboard and mouse event arms so submit recovery has one implementation.
fn dispatch_terminal_command(
    app: &mut App,
    command: AppAction,
    ui_tx: &mpsc::UnboundedSender<(TabId, AgentEvent)>,
    effects: &mut effects::Effects,
) -> anyhow::Result<()> {
    let outcome = app.finish_command(command, ui_tx);
    match outcome {
        AppAction::Copy(text) => write_clipboard(&text)?,
        AppAction::OpenLink(target) => open_link(app, &target),
        AppAction::ReadClipboard { mime_types } => {
            effects.emit(effects::Effect::ReadClipboard { mime_types });
        }
        AppAction::Quit | AppAction::None => {}
        _ => {}
    }
    Ok(())
}

fn write_clipboard(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout();
    stdout.write_all(terminal::osc52_sequence(text).as_bytes())?;
    stdout.flush()
}

/// Validates and opens one transcript link, reporting success or failure as a
/// non-fatal footer status. The opener is spawned without a shell.
fn open_link(app: &mut App, target: &LinkTarget) {
    match open_link_target(target) {
        Ok(opened) => app.set_status(format!("↗ opened {opened}"), Duration::from_secs(3)),
        Err(error) => app.set_status(
            format!("could not open link: {error}"),
            Duration::from_secs(5),
        ),
    }
}

/// Opens a link through the default host opener after re-validating its target.
fn open_link_target(target: &LinkTarget) -> io::Result<String> {
    use crate::ctl::methods::XdgOpen;
    open_link_target_with(&XdgOpen, target)
}

fn open_link_target_with(
    opener: &dyn crate::ctl::methods::Opener,
    target: &LinkTarget,
) -> io::Result<String> {
    let raw = match target {
        LinkTarget::Url(url) => url.clone(),
        LinkTarget::File(path) => path.display().to_string(),
    };
    let safe = crate::ctl::methods::safe_target(&raw).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsafe or missing target: {raw}"),
        )
    })?;
    opener.open(&safe)?;
    Ok(safe)
}

/// Which chrome language the shell is composing for.
///
/// The desk margin and the rail gap below the tab bar are both parts of the
/// pixel-chrome shell, so they travel together as one value instead of two
/// adjacent bools that could be transposed. Text-only layouts use
/// [`ShellMode::Flush`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellMode {
    /// Text-only composition: flush to the terminal edge, no rail gap.
    Flush,
    /// Pixel chrome: a desk margin at comfortable sizes and a quiet gap
    /// between the tab bar and the body cards.
    Chrome,
}

pub fn layout(area: Rect, composer_rows: u16) -> LayoutAreas {
    layout_with_chip(area, composer_rows, 0)
}

/// Computes the layout with an optional one-row pending chip above the
/// composer.
///
/// This is the text-only (flush) composition. Pixel chrome uses
/// [`layout_with_desk`] so a one-cell desk margin can surround the cards.
pub fn layout_with_chip(area: Rect, composer_rows: u16, chip_rows: u16) -> LayoutAreas {
    layout_with_desk(area, composer_rows, chip_rows, false)
}

pub const DESK_MARGIN_MIN_WIDTH: u16 = 80;
pub const DESK_MARGIN_MIN_HEIGHT: u16 = 24;

/// Computes the layout, optionally inset by one cell on the left and right.
///
/// `desk` asks for the pixel-chrome composition ([`ShellMode::Chrome`]);
/// `false` keeps the text-only flush composition. Pixel chrome also leaves a
/// one-row gap below the tab bar so the floating cards do not crowd it. The
/// desk margin is horizontal only: the rail hugs the top edge and the footer
/// hugs the bottom edge, so no rows are spent on empty space.
pub fn layout_with_desk(area: Rect, composer_rows: u16, chip_rows: u16, desk: bool) -> LayoutAreas {
    let mode = if desk {
        ShellMode::Chrome
    } else {
        ShellMode::Flush
    };
    layout_with_chrome(area, composer_rows, chip_rows, mode)
}

/// Computes the layout for one [`ShellMode`].
///
/// In [`ShellMode::Chrome`] the shell is inset by one cell on the left and
/// right when the viewport is at least [`DESK_MARGIN_MIN_WIDTH`] by
/// [`DESK_MARGIN_MIN_HEIGHT`], and a one-row gap separates the tab bar from the
/// body cards. The rails stay flush with the top and bottom edges.
/// [`ShellMode::Flush`] keeps the text-only flush composition with the body
/// directly below the bar.
pub fn layout_with_chrome(
    area: Rect,
    composer_rows: u16,
    chip_rows: u16,
    mode: ShellMode,
) -> LayoutAreas {
    if area.width == 0 || area.height == 0 {
        return LayoutAreas::default();
    }
    let viewport = area;
    let chrome = mode == ShellMode::Chrome;
    let desk =
        chrome && area.width >= DESK_MARGIN_MIN_WIDTH && area.height >= DESK_MARGIN_MIN_HEIGHT;
    let area = if desk {
        Rect::new(
            area.x.saturating_add(1),
            area.y,
            area.width.saturating_sub(2),
            area.height,
        )
    } else {
        area
    };
    if area.width == 0 || area.height == 0 {
        return LayoutAreas {
            viewport,
            ..LayoutAreas::default()
        };
    }

    let composer_rows = composer_rows.clamp(2, 8);
    let chip_rows = chip_rows.min(1);
    let composer_height = composer_rows + 3 + chip_rows;
    // One row of tab pills; pixel chrome hangs a quiet gap below it so the
    // floating cards do not crowd the bar.
    let top_height = 1.min(area.height);
    let composer_height = composer_height.min(area.height.saturating_sub(top_height));
    let available_body = area.height.saturating_sub(top_height + composer_height);
    let rail_gap = if chrome {
        1.min(available_body.saturating_sub(2))
    } else {
        0
    };
    let available_body = available_body.saturating_sub(rail_gap);
    // Leave a quiet gutter between the floating cards and the composer so
    // their shadows have room to read. Tiny terminals keep at least one body
    // row instead of spending it on the gutter.
    let body_gap = 1.min(available_body.saturating_sub(1));
    let body_height = available_body.saturating_sub(body_gap);

    let top_rail = Rect::new(area.x, area.y, area.width, top_height);
    let body = Rect::new(
        area.x,
        area.y.saturating_add(top_height + rail_gap),
        area.width,
        body_height,
    );
    let composer = Rect::new(
        area.x,
        area.y
            .saturating_add(top_height + rail_gap + body_height + body_gap),
        area.width,
        composer_height,
    );
    let queue_chip = Rect::new(composer.x, composer.y, composer.width, chip_rows);
    let footer_height = composer_height.saturating_sub(chip_rows).min(1);
    let composer_input = Rect::new(
        composer.x,
        composer.y.saturating_add(chip_rows),
        composer.width,
        composer_height
            .saturating_sub(footer_height)
            .saturating_sub(chip_rows),
    );
    let footer = Rect::new(
        composer.x,
        composer.y.saturating_add(chip_rows + composer_input.height),
        composer.width,
        footer_height,
    );

    // The trust rail mirrors the mockup at roughly a quarter of the width and
    // needs room to be useful; below 72 columns the main window takes the full
    // width instead of squeezing into an unreadable strip.
    // The main window and the trust rail share the full body height so their
    // bottom edges line up over the composer. A two-column gutter keeps the
    // cards visually separate and gives their side shadows somewhere to fade.
    let card_height = body.height;
    let (main, trust) = if body.width >= 72 {
        let trust_width = (body.width / 4).clamp(30, 48).min(body.width / 2);
        let gap = 2u16;
        let main_width = body.width.saturating_sub(trust_width + gap);
        (
            Rect::new(body.x, body.y, main_width, card_height),
            Rect::new(
                body.x.saturating_add(main_width + gap),
                body.y,
                trust_width,
                card_height,
            ),
        )
    } else {
        (
            Rect::new(body.x, body.y, body.width, card_height),
            Rect::new(body.x, body.y, 0, 0),
        )
    };

    LayoutAreas {
        viewport,
        top_rail,
        main,
        main_inner: Rect::default(),
        trust,
        composer_input,
        queue_chip,
        footer,
        composer_rows,
    }
}

/// Text columns the composer gets at this layout: the panel between its
/// borders, or 1 when it is too narrow to render, so measurement stays finite.
fn inner_width(areas: &LayoutAreas) -> u16 {
    Block::bordered().inner(areas.composer_input).width.max(1)
}

/// Renders one frame and atomically replaces `app.frame` with its output.
pub fn render(frame: &mut Frame<'_>, app: &mut App) {
    let pixel_mode = app.resolve_pixel_mode();
    app.pixel_mode = pixel_mode;
    let attachment_rows = u16::from(!app.attachments.is_empty());
    let queue_rows = u16::from(app.active().transcript_snapshot().has_queued_messages());
    let chip_rows = attachment_rows + queue_rows;
    // Pixel chrome floats the shell on a desk: one cell of margin on each
    // side at comfortable sizes, so the cards' shadows can fade sideways.
    // No rows are spent above or below the shell. Text-only terminals keep
    // the flush composition.
    let pixel_chrome = pixel_mode.is_active();
    let shell_mode = if pixel_chrome {
        ShellMode::Chrome
    } else {
        ShellMode::Flush
    };
    // The composer's height comes from a measurement that needs its width, and
    // that width comes from a layout its own height feeds. Re-running the layout
    // until the row count settles resolves both; the composer soft-wraps, so one
    // long line can change how many rows the panel wants.
    let mut areas = layout_with_chrome(frame.area(), 0, chip_rows, shell_mode);
    for _ in 0..3 {
        let rows_wanted = app.composer.rows(inner_width(&areas));
        if areas.composer_rows == rows_wanted {
            break;
        }
        areas = layout_with_chrome(frame.area(), rows_wanted, chip_rows, shell_mode);
    }
    frame.render_widget(
        Block::default().style(Style::default().bg(theme::BG)),
        frame.area(),
    );

    let mut out = FrameOutput {
        layout: areas,
        ..FrameOutput::default()
    };
    render_top_rail(frame, &mut out, app, pixel_mode);
    render_main(frame, &mut out, app, pixel_mode);
    let trust_highlight = app.trust_copy_focus.or_else(|| app.hovered_copy_field());
    // The face is a pixel surface too, but it now goes through the shared
    // graphics layer. With graphics off (or unusable) the rail keeps its text
    // fallback instead of drawing through a second image protocol.
    // One overlay selection style: filled accent bar with chrome off, foreground
    // emphasis with it on (see `theme::selection`).
    let overlay_selection = theme::selection(pixel_chrome);
    let rail_info = app.active_trust();
    let rail_plan = trust_panel::plan(out.layout.trust, &rail_info);
    out.face_rect = pixel_chrome.then_some(rail_plan.face).flatten();
    out.trust_copy_hitboxes =
        trust_panel::render(frame, &rail_plan, &rail_info, trust_highlight, pixel_chrome);
    out.rail_cards = rail_plan.cards;
    render_composer(frame, &out.layout, app, pixel_mode);
    render_tab_tooltip(frame, app);
    render_skill_picker(frame, &out.layout, app, overlay_selection);
    app.input
        .autocomplete
        .render(frame, autocomplete_anchor(&out.layout), overlay_selection);
    out.toast_hitboxes = mission::render_toasts(frame, out.layout.main, &app.toasts);
    if app.input.zoom.is_some() {
        render_zoom(frame, frame.area(), app, &mut out, pixel_mode);
    }
    let overlay_area = frame.area();
    palette::render(frame, overlay_area, &app.input.palette, overlay_selection);
    if app.input.settings.is_some() {
        let area = frame.area();
        if let Some(settings) = app.input.settings.as_mut() {
            settings.render(frame, area, overlay_selection);
        }
    }
    if app.input.mission.open {
        let cards = app.mission_cards();
        let rects = mission::render(
            frame,
            overlay_area,
            &app.input.mission,
            &cards,
            overlay_selection,
        );
        out.mission_card_rects = rects.cards;
        out.mission_close_rects = rects.close_rects;
    }
    // The composer owns the terminal cursor while it is the active input.
    // Overlays that consume keystrokes suppress it; the autocomplete popup does
    // not, because typing continues in the composer underneath it.
    let composer_focused = app.input.composer_focused();
    if composer_focused {
        if let Some(position) = app.composer.textarea().rendered_cursor_position() {
            frame.set_cursor_position(position);
        }
    }
    // Compose after every overlay has drawn its hitboxes so overlay-priority
    // controls (mission cards, toasts) are registered this frame.
    out.compose_interaction(frame.area());
    app.frame = out;
    app.update_chrome(pixel_mode);
    app.update_inline_images(pixel_mode);
}

fn workspace_chip(app: &App) -> Option<String> {
    let workspace = app.deps.workspace.file_name()?.to_string_lossy();
    if workspace.is_empty() {
        return None;
    }
    let branch = app.trust.git_branch.trim();
    Some(if branch.is_empty() {
        format!("⌂ {workspace}")
    } else {
        format!("⌂ {workspace} · {branch}")
    })
}

fn render_top_rail(
    frame: &mut Frame<'_>,
    out: &mut FrameOutput,
    app: &mut App,
    pixel_mode: effects::PixelMode,
) {
    let area = out.layout.top_rail;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let pixel_chrome = pixel_mode.is_active();
    let rail = Block::default().style(theme::elevated());
    frame.render_widget(rail, area);

    let inner_left = area.x.saturating_add(1);
    let inner_right = area.right().saturating_sub(1);

    // Pixel chrome supplies the pill surface, so text-only mode keeps its own
    // one-row tinted pill. Both modes show the tab name plus its status marker;
    // the role lives in the hover tooltip instead of a second rail row.
    struct TabPill {
        id: TabId,
        label: Line<'static>,
        width: u16,
    }
    let pills: Vec<TabPill> = app
        .tabs
        .iter()
        .enumerate()
        .map(|(index, tab)| {
            let active = index == app.active_tab();
            let hovered = app.hover_tab_index == Some(index);
            let snapshot = tab.transcript_snapshot();
            let name = if active {
                format!("▸ {}", snapshot.name)
            } else {
                snapshot.name.to_string()
            };
            let label_style = if active && pixel_chrome {
                theme::accent_bold()
            } else if active {
                theme::tab_active()
            } else if hovered {
                theme::body()
            } else {
                theme::faint()
            };
            let status = tab.transcript_snapshot().status;
            let mut spans = vec![Span::styled(name, label_style)];
            if let Some(glyph) = status.marker() {
                let style = if status != TabStatus::Idle {
                    status.style()
                } else {
                    label_style
                };
                spans.push(Span::styled(format!(" {glyph}"), style));
            }
            let label = Line::from(spans);
            TabPill {
                id: tab.id,
                width: (label.width() + 2) as u16,
                label,
            }
        })
        .collect();

    // Decide the chip before laying out the tabs: the chip is only drawn when
    // every tab still fits beside it. Otherwise it is omitted rather than
    // truncating the tab list. The chip is part of the pixel-chrome rail
    // model; text-only terminals keep their unchanged flush layout.
    let mut tabs_right = inner_right;
    let mut chip = None;
    if pixel_chrome {
        if let Some(text) = workspace_chip(app) {
            let chip_width = text.width() as u16;
            let tabs_width = pills
                .iter()
                .map(|pill| u32::from(pill.width) + 1)
                .sum::<u32>()
                .saturating_sub(1);
            if chip_width > 0
                && u32::from(inner_left) + tabs_width + 2 + u32::from(chip_width)
                    <= u32::from(inner_right)
            {
                tabs_right = inner_right.saturating_sub(chip_width.saturating_add(2));
                chip = Some((text, chip_width));
            }
        }
    }

    let mut x = inner_left;
    let mut hitboxes = Vec::new();
    for (index, pill) in pills.iter().enumerate() {
        let remaining = tabs_right.saturating_sub(x);
        if remaining < 3 {
            break;
        }
        // A tab that runs past the rail is clipped to the edge, and its
        // hitbox uses the same clipped width.
        let width = pill.width.min(remaining);
        let active = index == app.active_tab();
        let hovered = app.hover_tab_index == Some(index);
        let hitbox = Rect::new(x, area.y, width, area.height);
        // Text mode supplies its own pill surface; pixel chrome draws the
        // rounded fill behind the cells and the text stays foreground-only.
        if !pixel_chrome && (active || hovered) {
            let style = if active {
                theme::tab_active()
            } else {
                theme::tab_hover()
            };
            frame.render_widget(Block::default().style(style), hitbox);
        }

        let text_width = width.saturating_sub(2);
        if text_width > 0 {
            frame.render_widget(
                Paragraph::new(pill.label.clone()),
                Rect::new(x.saturating_add(1), area.y, text_width, 1),
            );
        }
        hitboxes.push((hitbox, pill.id));
        x = x.saturating_add(width + 1);
    }

    if let Some((text, chip_width)) = chip {
        let row = area.y.saturating_add(area.height.saturating_sub(1));
        let x = inner_right.saturating_sub(chip_width);
        frame.render_widget(
            Paragraph::new(Span::styled(text, theme::faint())),
            Rect::new(x, row, chip_width, 1),
        );
    }

    out.tab_hitboxes = hitboxes;
}

fn render_tab_tooltip(frame: &mut Frame<'_>, app: &App) {
    if app.input.settings.is_some()
        || app.input.palette.open
        || app.input.picker.open
        || app.input.autocomplete.is_open()
    {
        return;
    }
    let Some(index) = app.hover_tab_index else {
        return;
    };
    let Some(tab) = app.tabs.get(index) else {
        return;
    };
    let Some(anchor) = app.hover_tab_rect else {
        return;
    };
    let snapshot = tab.transcript_snapshot();
    let text = format!(
        "{} · {} · {}",
        snapshot.name,
        snapshot.role,
        snapshot.status.label()
    );
    let frame_area = frame.area();
    if frame_area.width < 8 || frame_area.height < 5 {
        return;
    }
    let width = (text.width() as u16 + 4).min(frame_area.width);
    if width == 0 {
        return;
    }
    let x = anchor.x.min(frame_area.right().saturating_sub(width));
    // The anchor is the full pill hitbox, so the tooltip starts below it
    // instead of covering the tab name.
    let below = anchor.y.saturating_add(anchor.height);
    let y = if below.saturating_add(3) <= frame_area.bottom() {
        below
    } else {
        anchor.y.saturating_sub(3)
    };
    let area = Rect::new(x, y, width, 3);
    frame.render_widget(Clear, area);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::accent_dim())
        .style(theme::elevated());
    frame.render_widget(
        Paragraph::new(Span::styled(text, theme::text())).block(block),
        area,
    );
}

fn render_main(
    frame: &mut Frame<'_>,
    out: &mut FrameOutput,
    app: &mut App,
    pixel_mode: effects::PixelMode,
) {
    let area = out.layout.main;
    if area.width < 4 || area.height < 3 {
        return;
    }
    let pixel_chrome = pixel_mode.is_active();
    let inner = Block::bordered().inner(area);
    if pixel_chrome {
        // The pixel card owns the outline; keep the border cells blank so the
        // Kitty hairline and shadow are not drawn over by box glyphs.
        frame.render_widget(Block::default().style(theme::panel()), area);
        if area.height >= 20 {
            frame.render_widget(
                Paragraph::new(Span::styled(SCROLL_HINT, theme::muted())),
                Rect::new(
                    area.x.saturating_add(1),
                    area.y.saturating_add(area.height.saturating_sub(1)),
                    area.width.saturating_sub(2),
                    1,
                ),
            );
        }
    } else {
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::border())
            .style(theme::panel());
        if area.height >= 20 {
            block = block.title_bottom(Line::from(Span::styled(SCROLL_HINT, theme::muted())));
        }
        frame.render_widget(block, area);
    }
    out.layout.main_inner = inner;

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let width = inner.width as usize;
    let now = Instant::now();
    let cell = app
        .capabilities
        .cell_size
        .unwrap_or(graphics::DEFAULT_CELL_SIZE);
    let tab_index = app.active_tab().min(app.tabs.len() - 1);
    let tab_busy = app.tabs[tab_index].is_busy();
    let snapshot = app.tabs[tab_index].transcript_snapshot();
    let elapsed_secs = snapshot
        .blocks
        .iter()
        .filter_map(|block| block.card())
        .filter(|card| card.is_running() && card.fixed_elapsed.is_none())
        .map(|card| now.saturating_duration_since(card.started).as_secs())
        .max()
        .unwrap_or(0);
    let key = TranscriptCacheKey {
        tab: tab_index,
        width,
        revision: snapshot.revision,
        blocks: snapshot.blocks.len(),
        streaming: snapshot.streaming.map_or(0, str::len),
        elapsed_secs,
        cell_width: cell.width,
        cell_height: cell.height,
        busy: tab_busy,
    };
    let welcome = snapshot.is_welcome();
    let artifact: &TranscriptArtifact = if welcome {
        // The empty state is a designed landing page, not a bare paragraph.
        let workspace = app.deps.workspace.display().to_string();
        let posture = app.trust.posture.clone();
        app.transcript_cache.artifact(key, now, || {
            transcript::welcome_rows(width, inner.height as usize, &workspace, &posture)
        })
    } else {
        app.transcript_cache.artifact(key, now, || {
            transcript::build_transcript_rows_from_snapshot_with_cell(
                &snapshot, tab_busy, width, now, cell,
            )
        })
    };
    let rows: &[TranscriptRow] = &artifact.rows;

    let max_scroll = rows.len().saturating_sub(inner.height as usize);
    out.max_scroll = max_scroll;
    if app.follow_tail {
        app.scroll = max_scroll;
    } else {
        if app.scroll > max_scroll {
            app.scroll = max_scroll;
        }
        if app.scroll >= max_scroll {
            app.follow_tail = true;
        }
    }

    let focus_targets = transcript_focus_targets(&app.frame.transcript_hitboxes);
    let focused = app
        .transcript_focus
        .and_then(|index| focus_targets.get(index).cloned());
    let hover_range = transcript_hover_range_for(
        app.hover_hitbox.as_ref(),
        focused.as_ref(),
        inner,
        app.scroll,
    );
    let mut lines: Vec<Line<'static>> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let hover = hover_range
                .and_then(|(hover_row, start, end)| (index == hover_row).then_some((start, end)));
            transcript::styled_transcript_row_with_hover(
                row,
                index,
                &app.selection,
                hover,
                pixel_chrome,
            )
        })
        .collect();
    if pixel_chrome {
        // The pixel image covers the reserved block; blank the text placeholder
        // so it never bleeds through transparent parts of the image.
        for image in &artifact.images {
            let start = image.top_row.min(lines.len());
            let end = image
                .top_row
                .saturating_add(image.reserved_rows as usize)
                .min(lines.len());
            for line in &mut lines[start..end] {
                *line = Line::from("");
            }
        }
    }
    out.rendered_rows = artifact.plain_rows();
    out.inline_images = artifact.images.clone();
    out.transcript_hitboxes = artifact.screen_hitboxes(inner, app.scroll);

    frame.render_widget(
        Paragraph::new(lines)
            .style(theme::panel())
            .scroll((app.scroll.min(u16::MAX as usize) as u16, 0)),
        inner,
    );
}

/// Draws the centered zoom overlay and records the inner rect for pixel
/// placement. The overlay owns only this frame; scroll, selection, and tab
/// state are untouched.
fn render_zoom(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut App,
    out: &mut FrameOutput,
    pixel_mode: effects::PixelMode,
) {
    let Some(zoom) = app.input.zoom.as_ref() else {
        return;
    };
    if area.width < 8 || area.height < 5 {
        return;
    }
    let cell = app
        .capabilities
        .cell_size
        .unwrap_or(graphics::DEFAULT_CELL_SIZE);
    let outer = inline_images::zoom_rect(&zoom.attachment, area, cell);
    if outer.width < 4 || outer.height < 3 {
        return;
    }
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::accent_dim())
        .style(Style::default().bg(theme::PANEL))
        .title(Span::styled(" image ", theme::accent_bold()))
        .title_bottom(Line::from(Span::styled(
            " Esc or click to close ",
            theme::muted(),
        )));
    let inner = block.inner(outer);
    frame.render_widget(Clear, outer);
    frame.render_widget(block, outer);
    if inner.width > 0 && inner.height > 0 {
        if pixel_mode.is_active() {
            out.zoom_rect = Some(inner);
        } else {
            let lines = vec![
                Line::from(Span::styled(
                    inline_images::display_name(&zoom.attachment),
                    theme::text(),
                )),
                Line::from(Span::styled(
                    inline_images::metadata_label(&zoom.attachment),
                    theme::muted(),
                )),
            ];
            frame.render_widget(
                Paragraph::new(lines)
                    .alignment(Alignment::Center)
                    .style(Style::default().bg(theme::PANEL)),
                inner,
            );
            out.zoom_rect = None;
        }
    }
}

fn status_style(text: &str) -> Style {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("error") || lower.contains("failed") || lower.contains("could not") {
        theme::error().add_modifier(Modifier::BOLD)
    } else if lower.contains("thinking")
        || lower.contains("working")
        || lower.contains("interrupt")
        || lower.contains("running")
    {
        theme::accent_bold()
    } else {
        theme::healthy().add_modifier(Modifier::BOLD)
    }
}

/// The user-visible body for a text message plus attachment chips.
///
/// The transcript never embeds image bytes; the visible block names each
/// attachment and its stored origin.
fn render_composer(
    frame: &mut Frame<'_>,
    areas: &LayoutAreas,
    app: &mut App,
    pixel_mode: effects::PixelMode,
) {
    let area = areas.composer_input;
    if area.width < 8 || area.height < 2 {
        return;
    }
    let attachment_rows = if app.attachments.is_empty() { 0 } else { 1 };
    if attachment_rows > 0 {
        render_attachment_chip(
            frame,
            Rect::new(
                areas.queue_chip.x,
                areas.queue_chip.y,
                areas.queue_chip.width,
                attachment_rows,
            ),
            app,
        );
    }
    render_queue_chip(
        frame,
        Rect::new(
            areas.queue_chip.x,
            areas.queue_chip.y.saturating_add(attachment_rows),
            areas.queue_chip.width,
            areas.queue_chip.height.saturating_sub(attachment_rows),
        ),
        app,
    );

    let pixel_chrome = pixel_mode.is_active();
    let inner = Block::bordered().inner(area);
    if pixel_chrome {
        // The pixel card is the composer's only border; the cell border would
        // otherwise sit on top of its accent rim and shadow.
        frame.render_widget(Block::default().style(theme::panel()), area);
    } else {
        // Text mode mirrors the pixel rim: an idle composer keeps the neutral
        // steel border, focus moves it to the accent, and a running turn makes
        // it brighter still.
        let focused = app.input.composer_focused();
        let border_style = if focused && app.active().is_busy() {
            theme::accent_bold()
        } else if focused {
            theme::accent_dim()
        } else {
            theme::border()
        };
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .style(theme::panel());
        frame.render_widget(block, area);
    }

    if inner.width > 0 && inner.height > 0 {
        frame.render_widget(app.composer.textarea(), inner);
    }

    let footer = areas.footer;
    if footer.width == 0 || footer.height == 0 {
        return;
    }
    let busy = app.active().is_busy();
    if let Some(status) = &app.status {
        let line = Line::from(vec![
            Span::styled(" ● ", status_style(&status.text)),
            Span::styled(status.text.clone(), status_style(&status.text)),
        ]);
        frame.render_widget(Paragraph::new(line).alignment(Alignment::Right), footer);
        return;
    }

    let mut left = if busy {
        const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        Line::from(vec![
            Span::styled(
                format!(" {} ", FRAMES[app.spinner % FRAMES.len()]),
                theme::accent_bold(),
            ),
            Span::styled("working", theme::accent()),
            Span::styled("  ·  Esc interrupts", theme::muted()),
        ])
    } else if footer.width >= 140 {
        Line::from(vec![
            Span::styled("Enter", theme::accent()),
            Span::styled(" send   ", theme::muted()),
            Span::styled("Shift+Enter", theme::accent()),
            Span::styled(" newline   ", theme::muted()),
            Span::styled("@", theme::accent()),
            Span::styled(" files   ", theme::muted()),
            Span::styled("/", theme::accent()),
            Span::styled(" skills   ", theme::muted()),
            Span::styled("·", theme::border()),
            Span::styled("  busy → queued", theme::muted()),
        ])
    } else if footer.width >= 96 {
        Line::from(vec![
            Span::styled("Enter", theme::accent()),
            Span::styled(" send   ", theme::muted()),
            Span::styled("Shift+Enter", theme::accent()),
            Span::styled(" newline   ", theme::muted()),
            Span::styled("@", theme::accent()),
            Span::styled(" files   ", theme::muted()),
            Span::styled("/", theme::accent()),
            Span::styled(" skills", theme::muted()),
        ])
    } else {
        Line::from(vec![
            Span::styled("Enter", theme::accent()),
            Span::styled(" send  ", theme::muted()),
            Span::styled("⇧Enter", theme::accent()),
            Span::styled(" newline  ", theme::muted()),
            Span::styled("@", theme::accent()),
            Span::styled(" files", theme::muted()),
        ])
    };

    if !app.active().is_main() {
        left.spans.push(Span::styled(
            if footer.width >= 90 {
                "  ·  Ctrl+W close tab"
            } else {
                "  ·  ^W close"
            },
            theme::muted(),
        ));
    }

    let right = if footer.width >= 140 {
        "Esc interrupt · Ctrl+C quit · Ctrl+K commands · Ctrl+S settings · F6 copy "
    } else if footer.width >= 90 {
        "Esc · ^C · ^K commands · Ctrl+S · F6 "
    } else {
        "Esc · ^C · ^K "
    };
    let right_width = right.width() as u16;
    if footer.width > right_width + 8 {
        let left_area = Rect::new(
            footer.x.saturating_add(1),
            footer.y,
            footer.width.saturating_sub(right_width + 3),
            1,
        );
        frame.render_widget(Paragraph::new(left), left_area);
        frame.render_widget(
            Paragraph::new(Span::styled(right, theme::muted())).alignment(Alignment::Right),
            Rect::new(footer.x, footer.y, footer.width.saturating_sub(1), 1),
        );
    } else {
        frame.render_widget(
            Paragraph::new(left),
            Rect::new(
                footer.x.saturating_add(1),
                footer.y,
                footer.width.saturating_sub(1),
                1,
            ),
        );
    }
}

/// Anchor row for the `@` popup, just above the composer border.
fn autocomplete_anchor(areas: &LayoutAreas) -> Rect {
    Rect::new(
        areas.main.x.saturating_add(1),
        areas
            .main
            .y
            .saturating_add(areas.main.height.saturating_sub(1)),
        areas.main.width.saturating_sub(2),
        1,
    )
}

fn skill_picker_area(areas: &LayoutAreas, picker: &SkillPicker) -> Option<Rect> {
    if !picker.open || areas.main.width < 8 || areas.main.height < 4 {
        return None;
    }
    let visible = picker.matches.len().min(8) as u16;
    let height = (visible + 2).max(3).min(areas.main.height);
    let width = areas.main.width.min(96);
    Some(Rect::new(
        areas.main.x,
        areas.main.y + areas.main.height.saturating_sub(height),
        width,
        height,
    ))
}

fn render_skill_picker(frame: &mut Frame<'_>, areas: &LayoutAreas, app: &App, highlight: Style) {
    let Some(area) = skill_picker_area(areas, &app.input.picker) else {
        return;
    };
    frame.render_widget(Clear, area);

    let items: Vec<ListItem> = if app.input.picker.matches.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "  no matching skills — Esc closes ",
            theme::muted(),
        )))]
    } else {
        app.input
            .picker
            .matches
            .iter()
            .map(|skill| {
                let mut spans = vec![
                    Span::styled(format!("{:<20}", skill.name), theme::accent_bold()),
                    Span::styled(skill.description.clone(), theme::muted()),
                ];
                if app.input.picker.is_shadowed(&skill.name) {
                    spans.push(Span::styled("  override (W over U)", theme::warn()));
                }
                ListItem::new(Line::from(spans))
            })
            .collect()
    };
    let matches = app.input.picker.matches.len();
    let meta = if app.input.picker.query.is_empty() {
        format!(
            "{matches} {} ",
            if matches == 1 { "match" } else { "matches" }
        )
    } else {
        format!(
            "{} · {matches} {} ",
            app.input.picker.query,
            if matches == 1 { "match" } else { "matches" }
        )
    };
    let list = List::new(items)
        .block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(theme::border())
                .style(theme::elevated())
                .title(Line::from(vec![
                    Span::styled(" / skills ", theme::accent_bold()),
                    Span::styled(meta, theme::muted()),
                ]))
                .title_bottom(Line::from(Span::styled(
                    " ↑↓ move · Tab/Enter select · Esc close ",
                    theme::muted(),
                ))),
        )
        .style(theme::elevated())
        .highlight_style(highlight)
        .highlight_symbol("▸ ");
    let mut state = ListState::default();
    if !app.input.picker.matches.is_empty() {
        state.select(Some(
            app.input
                .picker
                .selected
                .min(app.input.picker.matches.len().saturating_sub(1)),
        ));
    }
    frame.render_stateful_widget(list, area, &mut state);
}

/// Draws one chip per attached image above the composer.
fn render_attachment_chip(frame: &mut Frame<'_>, area: Rect, app: &App) {
    if area.width == 0 || area.height == 0 || app.attachments.is_empty() {
        return;
    }
    let mut spans = vec![Span::styled("  📎 ", theme::accent_bold())];
    for (index, attachment) in app.attachments.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled("  ", theme::muted()));
        }
        let label = if attachment.animated {
            format!(" {} · first frame × ", attachment.chip_label())
        } else {
            format!(" {} × ", attachment.chip_label())
        };
        spans.push(Span::styled(label, theme::accent()));
    }
    spans.push(Span::styled(
        format!(
            "  ({}/{}) · Ctrl+X remove",
            app.attachments.len(),
            attachment::MAX_ATTACHMENTS
        ),
        theme::muted(),
    ));
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Draws the per-tab pending-message chip on the row above the composer.
fn render_queue_chip(frame: &mut Frame<'_>, area: Rect, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let snapshot = app.active().transcript_snapshot();
    let Some(preview) = snapshot.queued_front() else {
        return;
    };
    let count = snapshot.queued_count();
    let images = preview.attachments.len();
    let suffix = if images > 0 {
        format!("  ·  {images} image(s)")
    } else {
        String::new()
    };
    let text = format!("  ⏳ {count} queued  ·  {}{suffix} ", preview.preview());
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("▌", theme::accent()),
            Span::styled(text, theme::muted().add_modifier(Modifier::BOLD)),
        ]))
        .style(theme::elevated()),
        area,
    );
}

/// Reserved main-tab slash command that runs manual context compaction.
pub const COMPACT_COMMAND: &str = "/compact";

/// Whether composer text is exactly the reserved `/compact` command.
pub(crate) fn is_compact_command(text: &str) -> bool {
    text.trim() == COMPACT_COMMAND
}

pub(crate) fn is_compact_picker_query(query: &str) -> bool {
    COMPACT_COMMAND.strip_prefix('/') == Some(query.trim())
}

/// Parses `/<name> trailing text` into the name and trailing arguments.
///
/// Returns `None` for anything that does not start with a non-empty skill name
/// at the first character; such text is sent as a normal message.
pub fn parse_skill_command(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix('/')?;
    let (name, args) = match rest.find(char::is_whitespace) {
        Some(index) => (&rest[..index], rest[index..].trim_start()),
        None => (rest, ""),
    };
    if name.is_empty() {
        return None;
    }
    Some((name, args))
}

fn skill_block_body(skill: &Skill) -> String {
    let mut body = format!(
        "{}  [{}]\n{}\n{}\n{} bytes",
        skill.name,
        skill.source.as_str(),
        skill.description,
        skill.dir.display(),
        skill.bytes
    );
    if skill.bytes > MAX_BODY_BYTES as u64 {
        body.push_str("\nbody truncated to 32 KiB in context");
    }
    body
}

#[cfg(test)]
mod controller_tests;
#[cfg(test)]
mod tests;
