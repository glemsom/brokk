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

pub mod autocomplete;
pub mod composer;
pub mod controller;
pub mod effects;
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
pub mod terminal;
pub mod theme;
pub mod transcript;
pub mod trust_panel;

use std::collections::{HashMap, HashSet};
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
use tokio::sync::{mpsc, oneshot};
use unicode_width::UnicodeWidthStr;

use crate::agent::{AgentEvent, AgentParams, AgentRuntime, CompactionHandle, ProviderFactory};
use crate::attachment::{self, Attachment, AttachmentOrigin, KittyClipboardAssembler};
use crate::config::{AutoCloseMode, Config, GraphicsMode, MotionMode};
use crate::sandbox::{Posture, Sandbox};
use crate::skills::{Skill, SkillLoader, MAX_BODY_BYTES};
use crate::subagent::{SubagentTabInfo, SubagentUiEvent};
use crate::tui::autocomplete::Autocomplete;
use crate::tui::composer::Composer;
use crate::tui::effects::{ChromeSnapshot, ChromeState, PointerShape, TerminalChrome};
use crate::tui::inline_images::{InlineImage, InlineImageController};
use crate::tui::mission::ToastStack;
use crate::tui::selection::{Position, Selection};
use crate::tui::skill_picker::SkillPicker;
use crate::tui::tab_session::{TabEventStatus, TabSession, TabTelemetry};
use crate::tui::terminal::TerminalGuard;
use crate::tui::transcript::{
    Hitbox, HitboxAction, InteractionRegistry, LinkTarget, TranscriptArtifact, TranscriptRow,
    PRIORITY_CONTROL, PRIORITY_TRANSCRIPT,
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
    /// Session id of the main agent or subagent that invoked the skill.
    pub session_id: String,
    pub name: String,
    /// Skill source (`user` or `workspace`).
    pub source: String,
}

/// Everything the TUI needs from the rest of the program.
///
/// Additive by design: settings and skill state live here rather than in a
/// second constructor.
pub struct TuiDeps {
    /// Shared configuration edited by the settings pane.
    pub config: Arc<RwLock<Config>>,
    /// This run's session (id + temp directory).
    pub session: crate::session::Session,
    /// Workspace directory the session was launched from.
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

/// How a tab removal treats toasts that target the removed tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dismiss {
    /// Drop the tab's completion toasts (manual close).
    Toasts,
    /// Keep them alive; a click falls back to main (auto-close).
    Keep,
}

/// Rows the transcript moves per mouse-wheel notch.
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
    /// Tab-session state owned by the tab-session module.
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

    /// Mutable access to this tab's transcript session.
    pub fn session_mut(&mut self) -> &mut TabSession {
        &mut self.session
    }

    /// This tab's transcript session snapshot.
    pub fn transcript_snapshot(&self) -> crate::tui::tab_session::TabSessionSnapshot<'_> {
        self.session.snapshot()
    }

    /// Creates the main orchestrator tab with its welcome placeholder.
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

    /// Whether this is the permanent main orchestrator tab.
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
    /// Full terminal viewport, including the desk margin.
    pub viewport: Rect,
    /// Top rail (tabs and workspace name).
    pub top_rail: Rect,
    /// Main conversation window including its border.
    pub main: Rect,
    /// Inner area of the main window.
    pub main_inner: Rect,
    pub trust: Rect,
    /// Composer panel including its border.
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

/// Transcript hitboxes that keyboard traversal can reach, ordered visually.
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

struct PendingCompactReply {
    reply: oneshot::Sender<Result<String, String>>,
    notice: Option<String>,
    error: Option<String>,
}

/// The live TUI state.
pub struct App {
    /// Shared dependencies, retained for settings/model changes.
    pub deps: TuiDeps,
    /// Open agent tabs; the main agent is always index 0.
    pub tabs: Vec<AgentTab>,
    pub active_tab: usize,
    pub composer: Composer,
    /// Images attached to the next (not yet sent) composer message.
    pub attachments: Vec<Attachment>,
    /// Reassembles Kitty clipboard chunks across paste events.
    clipboard: KittyClipboardAssembler,
    pub input: input::InputOwner,
    /// Queued messages that became due when their tab's turn ended; the event
    /// loop drains these and calls [`App::start_turn_in`]. Subagent tabs use the
    /// same seam. Targets are stable tab identities, never rail positions.
    pending_dispatches: Vec<(TabId, QueuedMessage)>,
    pub trust: TrustInfo,
    /// Copy affordances placed by the trust rail on the last frame.
    pub trust_copy_hitboxes: Vec<trust_panel::CopyHitbox>,
    /// Pixel micro-cards reported by the trust rail on the last frame.
    pub rail_cards: Vec<graphics::RailCard>,
    /// Transcript hitboxes from the last frame, already mapped to screen space.
    pub transcript_hitboxes: Vec<crate::tui::transcript::Hitbox>,
    /// Frame-level interaction registry composed from transcript, tabs, and
    /// trust affordances; the single place mouse events are resolved.
    pub interaction: InteractionRegistry,
    /// The hitbox under the pointer (visual only; never starts a selection).
    pub hover_hitbox: Option<Hitbox>,
    /// Rail position under the pointer, for hover styling and the tooltip.
    /// This is a position, not a stable tab identity.
    pub hover_tab_index: Option<usize>,
    /// Last hovered tab rectangle, used to anchor the tooltip.
    pub hover_tab_rect: Option<Rect>,
    /// Keyboard focus index into the transcript's interactive hitboxes.
    pub transcript_focus: Option<usize>,
    /// Last pointer shape emitted to the terminal.
    pointer_shape: PointerShape,
    /// Transcript hitbox pressed on mouse-down, activated on release only if
    /// no drag happened (drag always wins).
    pending_hitbox: Option<Hitbox>,
    /// Which provenance value has keyboard copy focus (F6 cycles, Ctrl+Y
    /// copies).
    pub trust_copy_focus: Option<trust_panel::CopyField>,
    /// Rectangle reserved for the pixel face on the last frame.
    pub face_rect: Option<Rect>,
    pub selection: Selection,
    pub scroll: usize,
    /// Whether new streaming text should keep the view pinned to the bottom.
    /// Scrolling up clears this so reading history is never yanked away.
    pub follow_tail: bool,
    /// Maximum scroll offset from the last frame, so key scrolling can clamp.
    max_scroll: usize,
    /// Cached rendered transcript rows (see [`TranscriptCache`]).
    transcript_cache: TranscriptCache,
    /// Exact plain rows rendered last frame (the copy source).
    pub rendered_rows: Vec<String>,
    pub layout: LayoutAreas,
    /// Clickable tab rectangles with their stable tab identity.
    pub tab_hitboxes: Vec<(Rect, TabId)>,
    /// Subagent job id -> tab identity, so manager events can find their tab
    /// even after other tabs are removed.
    subagent_tabs: HashMap<String, TabId>,
    /// Tabs asked to close while their turn was still running. They are removed
    /// when that turn settles; main is never added here.
    closing_tabs: HashSet<TabId>,
    /// `brokk ctl compact` replies waiting for their compaction's `Done` event.
    compact_replies: HashMap<TabId, PendingCompactReply>,
    pub status: Option<StatusLine>,
    /// Capped subagent completion/failure toasts.
    pub toasts: ToastStack,
    /// Card rectangles drawn by mission control on the last frame, with the
    /// stable tab identity each card activates.
    pub mission_card_rects: Vec<(Rect, TabId)>,
    /// Close-affordance rectangles drawn by mission control, each targeting a
    /// stable tab identity.
    pub mission_close_rects: Vec<(Rect, TabId)>,
    /// Toast rectangles and ids drawn on the last frame.
    pub toast_hitboxes: Vec<(Rect, mission::ToastId)>,
    /// Last frame's full viewport (used to dim behind overlays).
    pub viewport: Rect,
    /// Frame counter for the busy spinner.
    pub spinner: usize,
    /// Probed terminal capabilities; pixel chrome stays off until this says
    /// graphics are usable.
    capabilities: effects::Capabilities,
    pixel_mode: effects::PixelMode,
    /// Pixel chrome state (debounce + graphics layer).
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
    /// Inline transcript images and their cached placements.
    inline: InlineImageController,
    /// Image blocks reserved by the last rendered transcript.
    pub inline_images: Vec<InlineImage>,
    /// Terminal chrome state machine (title, progress, notifications).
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
            tabs: vec![tab],
            active_tab: 0,
            composer: Composer::new(),
            attachments: Vec::new(),
            clipboard: KittyClipboardAssembler::new(),
            input,
            pending_dispatches: Vec::new(),
            trust,
            trust_copy_hitboxes: Vec::new(),
            rail_cards: Vec::new(),
            transcript_hitboxes: Vec::new(),
            interaction: InteractionRegistry::new(),
            hover_hitbox: None,
            hover_tab_index: None,
            hover_tab_rect: None,
            transcript_focus: None,
            pointer_shape: PointerShape::Default,
            pending_hitbox: None,
            trust_copy_focus: None,
            face_rect: None,
            selection: Selection::default(),
            scroll: 0,
            follow_tail: true,
            max_scroll: 0,
            transcript_cache: TranscriptCache::default(),
            rendered_rows: Vec::new(),
            layout: LayoutAreas::default(),
            tab_hitboxes: Vec::new(),
            subagent_tabs: HashMap::new(),
            closing_tabs: HashSet::new(),
            compact_replies: HashMap::new(),
            status: None,
            toasts: ToastStack::new(),
            mission_card_rects: Vec::new(),
            mission_close_rects: Vec::new(),
            toast_hitboxes: Vec::new(),
            viewport: Rect::default(),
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
            inline_images: Vec::new(),
            terminal_chrome: TerminalChrome::new(notifications),
            chrome_interrupted: false,
            link_preview: None,
            quit: false,
        }
    }

    pub fn set_capabilities(&mut self, capabilities: effects::Capabilities) {
        self.capabilities = capabilities;
    }

    /// Resolves the pixel-mode gate from the current policy and capabilities.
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

    /// Whether the user asked for reduced motion (`terminal.motion`).
    fn motion_reduced(&self) -> bool {
        self.deps
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .terminal
            .motion
            == MotionMode::Reduced
    }

    /// The pixel-chrome controller (diagnostics/tests).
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
        let viewport = self.viewport;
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
                self.viewport,
                self.input
                    .overlay_card(self.viewport, &self.layout, self.tabs.len())
                    .unwrap_or_default(),
                palette,
            ))
        } else {
            let hints = graphics::ShellChromeHints {
                active_tab: self.active_tab_rect(),
                hovered_tab: self.hover_tab_rect,
                composer_focused: self.input.composer_focused(),
                composer_busy: self.active().is_busy(),
                rail_cards: self.rail_cards.clone(),
            };
            Some(graphics::plan_shell_chrome_with(
                &self.layout,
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
            self.face_rect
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

    /// The inline-image controller (diagnostics/tests).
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
            let rect = self.input.zoom_rect.unwrap_or_else(|| {
                inline_images::zoom_rect(&zoom.attachment, self.layout.main, cell)
            });
            self.inline.update_zoom(zoom, rect, pixel_mode);
            return;
        }
        let images = self.inline_images.clone();
        self.inline
            .update_inline(&images, self.scroll, self.layout.main_inner, pixel_mode);
    }

    /// Drops every inline placement immediately (tab switch/overlay/explicit
    /// cleanup). Cached image bytes are released too.
    pub fn clear_inline_images(&mut self) {
        self.inline.clear();
        self.inline_images.clear();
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
        &self.tabs[self.active_tab.min(self.tabs.len() - 1)]
    }

    /// The screen rectangle of the active tab's rail label, if it was laid out
    /// this frame.
    fn active_tab_rect(&self) -> Option<Rect> {
        let id = self.tab_id_at(self.active_tab)?;
        self.tab_hitboxes
            .iter()
            .find(|(_, hit)| *hit == id)
            .map(|(rect, _)| *rect)
    }

    pub fn tab_index(&self, id: TabId) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.id == id)
    }

    pub fn tab_id_at(&self, index: usize) -> Option<TabId> {
        self.tabs.get(index).map(|tab| tab.id)
    }

    pub(crate) fn tab_mut(&mut self, id: TabId) -> Option<&mut AgentTab> {
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }

    /// Scrolls by `delta` rows (positive scrolls down).
    pub fn scroll_by(&mut self, delta: isize) {
        let limit = self.max_scroll as isize;
        let current = self.scroll.min(self.max_scroll) as isize;
        let next = (current + delta).clamp(0, limit.max(0));
        self.scroll = next as usize;
        self.follow_tail = self.scroll >= self.max_scroll && self.max_scroll > 0;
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

    /// Flushes rate-limited chrome updates (called from the event-loop tick).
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

    pub fn chrome_focus(&self) -> Option<bool> {
        self.terminal_chrome.focus()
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

    /// Switches to a tab by index.
    pub fn activate_tab(&mut self, index: usize) {
        if index < self.tabs.len() {
            let switched = index != self.active_tab;
            let id = self.tabs[index].id;
            self.active_tab = index;
            // Subagent tabs have no slash-command UI; leaving main closes any
            // picker that was already open.
            self.reset_tab_view(switched, index != 0);
            if switched {
                self.close_deferred_auto_closes(id);
            }
        }
    }

    /// Switches to a tab by stable identity. Missing ids are ignored so a late
    /// click for a removed tab never focuses a different one.
    pub fn activate_tab_id(&mut self, id: TabId) {
        if let Some(index) = self.tab_index(id) {
            self.activate_tab(index);
        }
    }

    /// Closes one tab by stable identity.
    ///
    /// Settled tabs are removed immediately. A running tab is marked closing,
    /// its turn is cancelled, and it is removed by [`Self::apply_agent_event`]
    /// when the turn settles. The main tab is never closable.
    pub fn close_tab(&mut self, id: TabId) {
        let Some(index) = self.tab_index(id) else {
            return;
        };
        if self.tabs[index].is_main() {
            self.set_status("main tab cannot be closed", Duration::from_secs(3));
            return;
        }
        if self.closing_tabs.contains(&id) {
            return;
        }

        let name = self.tabs[index].transcript_snapshot().name.to_string();
        if self.tabs[index].session_mut().cancel_for_close() {
            self.closing_tabs.insert(id);
            self.discard_tab_targets(id);
            if index == self.active_tab {
                self.reset_tab_view(true, true);
            }
            self.set_status(
                format!("closing {name} when its turn ends…"),
                Duration::from_secs(4),
            );
            return;
        }

        // Settled, including a tab in the post-`Done` window whose runtime is
        // still clearing its busy flag: there is no later `Done` to wait for,
        // so remove it now.
        self.remove_tab(id);
    }

    /// Closes every settled subagent tab, leaving main and running tabs alone.
    /// Returns how many tabs were removed.
    pub fn close_finished_tabs(&mut self) -> usize {
        let ids: Vec<TabId> = self
            .tabs
            .iter()
            .filter(|tab| {
                let snapshot = tab.transcript_snapshot();
                snapshot.is_subagent() && !snapshot.is_running()
            })
            .map(|tab| tab.id)
            .collect();
        let before = self.tabs.len();
        for id in ids {
            // Same close policy as Ctrl+W/mission control; a tab that becomes
            // running between the snapshot and this call is cancelled instead
            // of being removed underneath live work.
            self.close_tab(id);
        }
        let closed = before.saturating_sub(self.tabs.len());
        if closed > 0 {
            self.set_status(
                format!("closed {closed} finished subagent tab(s)"),
                Duration::from_secs(3),
            );
        }
        closed
    }

    /// Drops routing state owned by a tab that is closing or gone.
    fn discard_tab_targets(&mut self, id: TabId) {
        self.pending_dispatches.retain(|(target, _)| *target != id);
        self.toasts.dismiss_for_tab(id);
    }

    /// Removes a non-main agent tab by identity and keeps the active position on
    /// a surviving tab, preferring the left neighbour.
    ///
    /// Routing tables drop the removed identity, so later events or clicks for
    /// it are ignored. The main tab is never removed here.
    pub(crate) fn remove_tab(&mut self, id: TabId) -> Option<AgentTab> {
        self.remove_tab_with(id, Dismiss::Toasts)
    }

    /// Removes a tab, optionally keeping toasts that target it.
    ///
    /// Auto-close keeps the completion toast alive so the user can still see
    /// what finished; clicking it then falls back to the main tab. Manual
    /// closes discard the tab's toasts as before.
    pub(crate) fn remove_tab_with(&mut self, id: TabId, dismiss: Dismiss) -> Option<AgentTab> {
        let index = self.tab_index(id)?;
        if self.tabs[index].is_main() || self.tabs.len() <= 1 {
            return None;
        }
        if let Some(pending) = self.compact_replies.remove(&id) {
            let _ = pending.reply.send(Err(
                "agent tab closed before compaction finished".to_string()
            ));
        }
        let active_id = self.tabs.get(self.active_tab).map(|tab| tab.id);
        let removed = self.tabs.remove(index);
        self.subagent_tabs.retain(|_, tab_id| *tab_id != id);
        self.closing_tabs.remove(&id);
        match dismiss {
            Dismiss::Toasts => self.discard_tab_targets(id),
            Dismiss::Keep => self.pending_dispatches.retain(|(target, _)| *target != id),
        }
        self.mission_card_rects.retain(|(_, tab_id)| *tab_id != id);
        self.mission_close_rects.retain(|(_, tab_id)| *tab_id != id);

        match active_id {
            Some(active) if active != id => {
                if let Some(active_index) = self.tab_index(active) {
                    self.active_tab = active_index;
                }
            }
            _ => {
                // Prefer the tab that was immediately to the left. The main
                // tab is always index 0, so this always lands on a survivor.
                self.active_tab = index
                    .saturating_sub(1)
                    .min(self.tabs.len().saturating_sub(1));
                let close_picker = self.active_tab != 0;
                self.reset_tab_view(true, close_picker);
            }
        }
        if self.input.mission.open {
            self.input.mission.selected = self
                .input
                .mission
                .selected
                .min(self.tabs.len().saturating_sub(1));
        }
        Some(removed)
    }

    /// Records a main-agent skill invocation in its tab's rail data.
    ///
    /// Slash-command and main-session `brokk ctl skill` paths call this with
    /// `"user"` or `"workspace"`; the rail renders the U/W marker on main.
    pub fn note_skill_invoked(&mut self, name: impl Into<String>, source: &str) {
        if let Some(main) = self.tabs.first_mut() {
            main.session_mut().note_skill(name, source);
        }
    }

    /// Routes one `brokk ctl compact` request to the tab owning its session.
    pub(crate) fn handle_compact_request(
        &mut self,
        request: crate::ctl::CompactRequest,
        ui_tx: &mpsc::UnboundedSender<(TabId, AgentEvent)>,
    ) {
        let Some(index) = self.tabs.iter().position(|tab| {
            let snapshot = tab.transcript_snapshot();
            !snapshot.telemetry().session_id.is_empty()
                && snapshot.telemetry().session_id == request.session_id
        }) else {
            let _ = request.reply.send(Err(format!(
                "no live agent tab for session {}",
                request.session_id
            )));
            return;
        };
        let id = self.tabs[index].id;
        match self.start_compaction_in(id, ui_tx) {
            Ok(()) => {
                self.compact_replies.insert(
                    id,
                    PendingCompactReply {
                        reply: request.reply,
                        notice: None,
                        error: None,
                    },
                );
            }
            Err(error) => {
                let message = error.to_string();
                self.tabs[index]
                    .session_mut()
                    .push_block(BlockKind::Error, message.clone());
                if index == self.active_tab {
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
        if let Some(index) = self.tabs.iter().position(|tab| {
            let snapshot = tab.transcript_snapshot();
            !snapshot.telemetry().session_id.is_empty()
                && snapshot.telemetry().session_id == session_id
        }) {
            self.tabs[index].session_mut().note_skill(name, source);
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
        let index = self.active_tab;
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

        {
            let session = self.tabs[index].session_mut();
            session.clear_welcome();
            session.push_block(BlockKind::Skill, skill_block_body(&skill));
        }
        self.scroll_to_end();

        let prompt = if args.trim().is_empty() {
            format!("Use the `{}` skill.", skill.name)
        } else {
            args
        };
        self.tabs[index]
            .session_mut()
            .push_user_message(prompt.clone());

        self.ensure_runtime(index);
        if let Some(runtime) = self.tabs[index].transcript_snapshot().runtime() {
            runtime.inject_user_message(delivered);
        }
        self.start_turn(prompt, ui_tx)
    }

    /// Queues `message` on the active tab without starting a turn.
    fn enqueue_message(&mut self, text: String, attachments: Vec<Attachment>) {
        let index = self.active_tab;
        let summary = self.tabs[index]
            .session_mut()
            .queue_message(QueuedMessage { text, attachments });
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
        if self.attachments.len() >= attachment::MAX_ATTACHMENTS {
            let message = format!(
                "attachment limit reached ({} images) — remove one before adding another · {}",
                attachment::MAX_ATTACHMENTS,
                attachment::LIMITS_HINT
            );
            self.set_status(message.clone(), Duration::from_secs(5));
            return Err(message);
        }
        Ok(())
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

    pub fn remove_attachment(&mut self, index: usize) -> Option<Attachment> {
        if index >= self.attachments.len() {
            return None;
        }
        let removed = self.attachments.remove(index);
        self.set_status(
            format!("removed attachment {}", removed.chip_label()),
            Duration::from_secs(3),
        );
        Some(removed)
    }

    /// Resolves local markdown image references in a completed assistant
    /// message, stores them through the attachment pipeline, and records them
    /// against the block so the transcript renders inline images after it.
    ///
    /// Remote and unsafe targets are never fetched; their alt text remains the
    /// visible fallback.
    fn attach_markdown_images(&mut self, tab_index: usize, block_index: usize, text: &str) {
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
        self.tabs[tab_index]
            .session_mut()
            .attach_to_block(block_index, stored);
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
        self.trust_copy_hitboxes
            .iter()
            .find(|copy| copy.rect == hit.rect)
            .map(|copy| copy.field)
    }

    fn transcript_focus_targets(&self) -> Vec<Hitbox> {
        transcript_focus_targets(&self.transcript_hitboxes)
    }

    fn focused_transcript_hitbox(&self) -> Option<Hitbox> {
        let targets = self.transcript_focus_targets();
        self.transcript_focus
            .and_then(|index| targets.get(index).cloned())
    }

    /// Moves keyboard focus across transcript controls, wrapping at the ends.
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
        let footer = self.layout.footer;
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

    /// Rebuilds the frame-level registry from the transcript artifact and the
    /// active controls drawn this frame.
    fn compose_interaction(&mut self, frame_area: Rect) {
        self.interaction.begin_frame(frame_area);
        self.interaction.clear();

        let mut hitboxes = self.transcript_hitboxes.clone();
        hitboxes.extend(self.tab_hitboxes.iter().map(|(rect, id)| Hitbox {
            rect: *rect,
            action: HitboxAction::ActivateTab(*id),
            priority: PRIORITY_CONTROL,
            z: 1,
        }));
        hitboxes.extend(self.trust_copy_hitboxes.iter().map(|copy| Hitbox {
            rect: copy.rect,
            action: HitboxAction::Copy(copy.value.clone()),
            priority: PRIORITY_CONTROL,
            z: 2,
        }));
        hitboxes.extend(mission::overlay_hitboxes(
            &self.mission_card_rects,
            &self.mission_close_rects,
            &self.toast_hitboxes,
        ));
        self.interaction.extend(hitboxes);
    }

    fn position_at(&self, column: u16, row: u16) -> Position {
        let inner = self.layout.main_inner;
        Position::new(
            self.scroll + row.saturating_sub(inner.y) as usize,
            column.saturating_sub(inner.x) as usize,
        )
    }

    fn position_at_clamped(&self, column: u16, row: u16) -> Position {
        let inner = self.layout.main_inner;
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
        self.tabs[self.active_tab]
            .session_mut()
            .push_block(kind, body);
        self.scroll_to_end();
    }

    fn ensure_runtime(&mut self, index: usize) {
        if self.tabs[index].transcript_snapshot().runtime().is_some() {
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
        self.tabs[index].session_mut().set_runtime(runtime);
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
        let attachments = std::mem::take(&mut self.attachments);
        let result = self.start_turn_in_with_attachments(id, prompt, attachments.clone(), ui_tx);
        if result.is_err() {
            self.attachments = attachments;
        }
        result
    }

    /// Runs manual context compaction on the active tab.
    pub(crate) fn start_compaction(
        &mut self,
        ui_tx: &mpsc::UnboundedSender<(TabId, AgentEvent)>,
    ) -> anyhow::Result<()> {
        let id = self.active().id;
        self.start_compaction_in(id, ui_tx)
    }

    /// Starts manual compaction in one tab.
    pub(crate) fn start_compaction_in(
        &mut self,
        id: TabId,
        ui_tx: &mpsc::UnboundedSender<(TabId, AgentEvent)>,
    ) -> anyhow::Result<()> {
        let Some(index) = self.tab_index(id) else {
            anyhow::bail!("cannot compact: unknown tab {id:?}");
        };
        if self.tabs[index].is_busy() {
            anyhow::bail!("cannot compact: an agent turn or compaction is already running");
        }
        self.ensure_runtime(index);
        let catalog = self
            .deps
            .skills
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .catalog();
        let runtime = self.tabs[index]
            .transcript_snapshot()
            .runtime()
            .cloned()
            .expect("runtime was just ensured");
        runtime.set_skill_catalog(catalog);
        let handle = runtime
            .spawn_compaction()
            .map_err(|error| anyhow::anyhow!("cannot compact: {error}"))?;
        self.tabs[index]
            .session_mut()
            .admit_compaction(handle.cancel.clone());
        self.chrome_interrupted = false;
        if index == self.active_tab {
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
        let Some(index) = self.tab_index(id) else {
            anyhow::bail!("unknown tab {id:?}");
        };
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

        self.tabs[index].session_mut().clear_welcome();
        self.ensure_runtime(index);
        let catalog = self
            .deps
            .skills
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .catalog();
        let runtime = self.tabs[index]
            .transcript_snapshot()
            .runtime()
            .cloned()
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
        self.tabs[index].session_mut().clear_auto_close_deferral();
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

        self.tabs[index]
            .session_mut()
            .admit_turn(handle.cancel.clone(), Instant::now());
        self.chrome_interrupted = false;
        if index == self.active_tab {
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
        let index = self.active_tab;
        self.tabs[index]
            .session_mut()
            .restore_failed_submit(&prompt);
        self.composer.insert_text(&prompt);
        self.scroll_to_end();
    }

    /// Applies one agent event for the tab with stable identity `id` to the UI
    /// state. Late events for a removed tab are ignored.
    pub fn apply_agent_event(&mut self, id: TabId, event: AgentEvent) {
        let Some(index) = self.tab_index(id) else {
            return;
        };
        let is_active = index == self.active_tab;
        let runtime_turns = self.tabs[index]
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
        let outcome =
            self.tabs[index]
                .session_mut()
                .apply_event(event, Instant::now(), runtime_turns);
        if let Some(pending) = self.compact_replies.get_mut(&id) {
            if let Some(notice) = compact_notice {
                pending.notice = Some(notice);
            }
            if let Some(error) = compact_error {
                pending.error = Some(error);
            }
        }
        if is_done {
            if let Some(pending) = self.compact_replies.remove(&id) {
                let result = match pending.error {
                    Some(error) => Err(error),
                    None => Ok(pending
                        .notice
                        .unwrap_or_else(|| "context compacted".to_string())),
                };
                let _ = pending.reply.send(result);
            }
        }
        if (outcome.turn_finished || outcome.compaction_finished) && self.closing_tabs.contains(&id)
        {
            // The cancelled turn or compaction settled: remove the tab now and
            // skip the normal completion path so no queued follow-up can be
            // dispatched.
            self.remove_tab(id);
            return;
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
            self.attach_markdown_images(index, assistant.block_index, &assistant.text);
        }
        if outcome.interrupted {
            self.chrome_interrupted = true;
        }
        if let Some(message) = outcome.queued {
            self.tabs[index].session_mut().set_dispatch_pending(true);
            self.pending_dispatches.push((id, message));
        }
        if outcome.scroll && is_active && self.follow_tail {
            self.scroll_to_end();
        }
        // A follow-up turn on an already-finished job is settled by its own
        // `Done`; the manager's one-shot `Finished` event is long gone.
        if outcome.turn_finished && self.tabs[index].transcript_snapshot().job_finished() {
            self.consider_auto_close(id);
        }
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

/// Injectable link opener used by tests without spawning `xdg-open`.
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

/// Computes the responsive shell layout.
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

/// The minimum terminal size that can afford a one-cell desk margin.
pub const DESK_MARGIN_MIN_WIDTH: u16 = 80;
/// The minimum terminal height that can afford a one-cell desk margin.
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
    // Composer = pending chip + top border + text rows + bottom border + footer.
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

/// Renders one frame and records the layout and copyable rows on `app`.
pub fn render(frame: &mut Frame<'_>, app: &mut App) {
    app.viewport = frame.area();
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

    render_top_rail(frame, &mut areas, app, pixel_mode);
    render_main(frame, &mut areas, app, pixel_mode);
    let trust_highlight = app.trust_copy_focus.or_else(|| app.hovered_copy_field());
    // The face is a pixel surface too, but it now goes through the shared
    // graphics layer. With graphics off (or unusable) the rail keeps its text
    // fallback instead of drawing through a second image protocol.
    // One overlay selection style: filled accent bar with chrome off, foreground
    // emphasis with it on (see `theme::selection`).
    let overlay_selection = theme::selection(pixel_chrome);
    let rail_info = app.active_trust();
    let rail_plan = trust_panel::plan(areas.trust, &rail_info);
    app.face_rect = pixel_chrome.then_some(rail_plan.face).flatten();
    app.trust_copy_hitboxes =
        trust_panel::render(frame, &rail_plan, &rail_info, trust_highlight, pixel_chrome);
    app.rail_cards = rail_plan.cards;
    render_composer(frame, &areas, app, pixel_mode);
    render_tab_tooltip(frame, app);
    render_skill_picker(frame, &areas, app, overlay_selection);
    app.input
        .autocomplete
        .render(frame, autocomplete_anchor(&areas), overlay_selection);
    app.toast_hitboxes = mission::render_toasts(frame, areas.main, &app.toasts);
    if app.input.zoom.is_some() {
        render_zoom(frame, frame.area(), app, pixel_mode);
    } else {
        app.input.zoom_rect = None;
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
        app.mission_card_rects = rects.cards;
        app.mission_close_rects = rects.close_rects;
    } else {
        app.mission_card_rects.clear();
        app.mission_close_rects.clear();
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
    app.compose_interaction(frame.area());
    app.layout = areas;
    app.update_chrome(pixel_mode);
    app.update_inline_images(pixel_mode);
}

/// The right-aligned workspace/branch chip, if the rail can afford it.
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
    areas: &mut LayoutAreas,
    app: &mut App,
    pixel_mode: effects::PixelMode,
) {
    let area = areas.top_rail;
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
            let active = index == app.active_tab;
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
        let active = index == app.active_tab;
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

    app.tab_hitboxes = hitboxes;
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
    areas: &mut LayoutAreas,
    app: &mut App,
    pixel_mode: effects::PixelMode,
) {
    let area = areas.main;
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
    areas.main_inner = inner;
    app.layout.main_inner = inner;

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let width = inner.width as usize;
    let now = Instant::now();
    let cell = app
        .capabilities
        .cell_size
        .unwrap_or(graphics::DEFAULT_CELL_SIZE);
    let tab_index = app.active_tab.min(app.tabs.len() - 1);
    let tab_busy = app.tabs[tab_index].is_busy();
    let snapshot = app.tabs[tab_index].transcript_snapshot();
    let elapsed_secs = snapshot
        .tool_cards
        .values()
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
    app.max_scroll = max_scroll;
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

    let focus_targets = transcript_focus_targets(&app.transcript_hitboxes);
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
    app.rendered_rows = artifact.plain_rows();
    app.inline_images = artifact.images.clone();
    app.transcript_hitboxes = artifact.screen_hitboxes(inner, app.scroll);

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
fn render_zoom(frame: &mut Frame<'_>, area: Rect, app: &mut App, pixel_mode: effects::PixelMode) {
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
            app.input.zoom_rect = Some(inner);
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
            app.input.zoom_rect = None;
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
        // Reduced motion keeps a static working marker instead of animating
        // the spinner, while still telling the user the turn is live.
        let glyph = if app.motion_reduced() {
            "●"
        } else {
            FRAMES[app.spinner % FRAMES.len()]
        };
        Line::from(vec![
            Span::styled(format!(" {glyph} "), theme::accent_bold()),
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

/// The `/` skill picker card rectangle, shared by rendering and chrome.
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

/// Draws the `/` skill picker over the bottom of the conversation window.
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

/// Whether a `/` picker query names the reserved `/compact` command.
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

/// A self-describing transcript block for a skill invocation.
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
mod tests {
    use super::*;
    use crate::provider::{Provider, ProviderRequest, StreamEvent, ToolCall};
    use crate::tui::inline_images::ZoomImage;
    use crate::tui::tab_session::TelemetrySeed;
    use crate::tui::transcript::{RetryCall, ToolCard};
    use crossterm::event::{
        KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::style::Color;
    use std::sync::Mutex;
    use tempfile::TempDir;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    fn fixed_deps() -> TuiDeps {
        let root = std::env::temp_dir().join("brokk-tui-tests");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let session = crate::session::Session::create_in(&root.join("sessions")).unwrap();
        let config = Config::default();
        let sandbox = crate::sandbox::Sandbox::with_brokk_exe(
            &config,
            &workspace,
            session.dir(),
            crate::sandbox::Posture::Unsafe,
            &std::env::current_exe().unwrap(),
        )
        .unwrap();
        let provider_factory: ProviderFactory =
            Arc::new(|_, _| Err(anyhow::anyhow!("no provider in TUI tests")));
        let skills = Arc::new(RwLock::new(SkillLoader::with_roots(
            root.join("user-skills"),
            workspace.join(".agents/skills"),
        )));
        TuiDeps {
            config: Arc::new(RwLock::new(config)),
            session,
            workspace,
            sandbox_posture: "bubblewrap".to_string(),
            provider_factory,
            sandbox: Arc::new(sandbox),
            system_prompt: "You are Brokk.".to_string(),
            subagent_events: None,
            skill_invocations: None,
            compact_requests: None,
            skills,
            instructions: crate::instructions::InstructionSet::default(),
            config_path: None,
        }
    }

    fn sample_app() -> App {
        let mut app = App::new(fixed_deps());
        // Keep snapshots deterministic: a real session has a time-ordered id
        // and a temp path, so pin the displayed values.
        app.tabs[0]
            .session_mut()
            .set_session_id("018f0a2c-1234-7abc-9def-0123456789ab".to_string());
        app.tabs[0]
            .session_mut()
            .set_session_dir(PathBuf::from("/run/brokk/018f0a2c"));
        app.trust.git_branch = "main".to_string();
        // The splash prints the workspace path; pin it so snapshots survive
        // running under the sandbox, where the real temp path is session-scoped.
        app.deps.workspace = PathBuf::from("/tmp/brokk-tui-tests/workspace");
        app
    }

    fn app_with_fixture_skill() -> App {
        let root = tempfile::tempdir().unwrap().keep();
        let workspace = root.join("workspace");
        let deploy = workspace.join(".agents/skills/deploy");
        std::fs::create_dir_all(&deploy).unwrap();
        std::fs::write(
            deploy.join(crate::skills::SKILL_FILE),
            "---\nname: deploy\ndescription: Deploy the app to staging\n---\n\nRun scripts/deploy.sh\n",
        )
        .unwrap();
        let session = crate::session::Session::create_in(&root.join("sessions")).unwrap();
        let config = Config::default();
        let sandbox = crate::sandbox::Sandbox::with_brokk_exe(
            &config,
            &workspace,
            session.dir(),
            crate::sandbox::Posture::Unsafe,
            &std::env::current_exe().unwrap(),
        )
        .unwrap();
        let loader =
            SkillLoader::with_roots(root.join("user-skills"), workspace.join(".agents/skills"));
        let provider_factory: ProviderFactory =
            Arc::new(|_, _| Err(anyhow::anyhow!("no provider in TUI tests")));
        App::new(TuiDeps {
            config: Arc::new(RwLock::new(config)),
            session,
            workspace,
            sandbox_posture: "bubblewrap".to_string(),
            provider_factory,
            sandbox: Arc::new(sandbox),
            system_prompt: "You are Brokk.".to_string(),
            subagent_events: None,
            skill_invocations: None,
            compact_requests: None,
            skills: Arc::new(RwLock::new(loader)),
            instructions: crate::instructions::InstructionSet::default(),
            config_path: None,
        })
    }

    fn app_with_override_skill() -> App {
        let root = tempfile::tempdir().unwrap().keep();
        let workspace = root.join("workspace");
        let user_skills = root.join("user-skills");
        for (root, description) in [
            (&user_skills, "User deploy"),
            (&workspace.join(".agents/skills"), "Project deploy"),
        ] {
            let deploy = root.join("deploy");
            std::fs::create_dir_all(&deploy).unwrap();
            std::fs::write(
                deploy.join(crate::skills::SKILL_FILE),
                format!("---\nname: deploy\ndescription: {description}\n---\n\nbody\n"),
            )
            .unwrap();
        }
        let session = crate::session::Session::create_in(&root.join("sessions")).unwrap();
        let config = Config::default();
        let sandbox = crate::sandbox::Sandbox::with_brokk_exe(
            &config,
            &workspace,
            session.dir(),
            crate::sandbox::Posture::Unsafe,
            &std::env::current_exe().unwrap(),
        )
        .unwrap();
        let loader = SkillLoader::with_roots(user_skills, workspace.join(".agents/skills"));
        let provider_factory: ProviderFactory =
            Arc::new(|_, _| Err(anyhow::anyhow!("no provider in TUI tests")));
        App::new(TuiDeps {
            config: Arc::new(RwLock::new(config)),
            session,
            workspace,
            sandbox_posture: "bubblewrap".to_string(),
            provider_factory,
            sandbox: Arc::new(sandbox),
            system_prompt: "You are Brokk.".to_string(),
            subagent_events: None,
            skill_invocations: None,
            compact_requests: None,
            skills: Arc::new(RwLock::new(loader)),
            instructions: crate::instructions::InstructionSet::default(),
            config_path: None,
        })
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn type_text(app: &mut App, text: &str) {
        for ch in text.chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
    }

    fn autocomplete_app(dir: &std::path::Path) -> App {
        let mut app = sample_app();
        app.input.autocomplete = Autocomplete::new(dir);
        app
    }

    fn file_tree() -> TempDir {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("src/tui")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/tui/mod.rs"), "").unwrap();
        std::fs::write(dir.path().join("README.md"), "").unwrap();
        dir
    }

    fn buffer_text(buffer: &Buffer) -> String {
        let area = buffer.area;
        let mut out = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn luminance_channel(value: u8) -> f64 {
        let c = value as f64 / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn relative_luminance(color: Color) -> f64 {
        let Color::Rgb(r, g, b) = color else {
            panic!("expected an RGB color, got {color:?}");
        };
        0.2126 * luminance_channel(r)
            + 0.7152 * luminance_channel(g)
            + 0.0722 * luminance_channel(b)
    }

    fn contrast_ratio(fg: Color, bg: Color) -> f64 {
        let fg = relative_luminance(fg);
        let bg = relative_luminance(bg);
        (fg.max(bg) + 0.05) / (fg.min(bg) + 0.05)
    }

    fn draw(app: &mut App, width: u16, height: u16) -> String {
        buffer_text(&draw_buffer(app, width, height))
    }

    /// Renders the frame and returns only the top-rail cells.
    fn rail_text(app: &mut App, width: u16, height: u16) -> String {
        let buffer = draw_buffer(app, width, height);
        let rail = app.layout.top_rail;
        let mut out = String::new();
        for y in rail.y..rail.bottom() {
            for x in rail.x..rail.right() {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        use image::{ImageFormat, Rgba, RgbaImage};
        let image = RgbaImage::from_pixel(width, height, Rgba([1, 2, 3, 255]));
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut cursor, ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    fn test_attachment(app: &App, id: &str, width: u32, height: u32) -> Attachment {
        let dir = attachment::attachments_dir(&app.deps.session);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.png"));
        let data = png_bytes(width, height);
        std::fs::write(&path, &data).unwrap();
        Attachment {
            id: id.to_string(),
            mime: "image/png".to_string(),
            bytes: data.len(),
            width,
            height,
            path,
            origin: AttachmentOrigin::Paste,
            animated: false,
            note: None,
        }
    }

    fn push_user_image(app: &mut App, text: &str, attachment: Attachment) {
        let tab = &mut app.tabs[0];
        tab.session_mut().clear_transcript();
        tab.session_mut().submit_message(text, vec![attachment]);
        app.scroll_to_end();
    }

    fn click_point(app: &mut App, column: u16, row: u16) {
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
    }

    #[test]
    fn attaching_an_image_adds_a_chip_and_ctrl_x_removes_it() {
        let mut app = sample_app();
        assert!(app.attachments.is_empty());

        app.attach_image_bytes(&png_bytes(10, 8), Some("image/png"))
            .unwrap();
        assert_eq!(app.attachments.len(), 1);
        assert_eq!(app.attachments[0].mime, "image/png");
        assert!(app.status.as_ref().unwrap().text.contains("attached"));

        let text = draw(&mut app, 120, 30);
        assert!(text.contains("PNG"), "{text}");
        assert!(text.contains("Ctrl+X"), "{text}");

        app.handle_key(key(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(app.attachments.is_empty());
    }

    #[test]
    fn attachment_limit_is_enforced_with_a_clear_status() {
        let mut app = sample_app();
        for _ in 0..attachment::MAX_ATTACHMENTS {
            app.attach_image_bytes(&png_bytes(2, 2), Some("image/png"))
                .unwrap();
        }

        let error = app
            .attach_image_bytes(&png_bytes(2, 2), Some("image/png"))
            .unwrap_err();

        assert!(error.contains("limit reached"), "{error}");
        assert_eq!(app.attachments.len(), attachment::MAX_ATTACHMENTS);
    }

    #[test]
    fn unsupported_and_oversized_attachments_never_reach_the_composer() {
        let mut app = sample_app();

        let error = app
            .attach_image_bytes(b"not an image", Some("image/png"))
            .unwrap_err();
        assert!(error.contains("attachment failed"), "{error}");
        assert!(app.attachments.is_empty());

        let error = app
            .attach_image_bytes(b"plain text", Some("text/plain"))
            .unwrap_err();
        assert!(error.contains("unsupported"), "{error}");
        assert!(app.attachments.is_empty());
    }

    #[test]
    fn kitty_clipboard_paste_attaches_and_text_paste_still_works() {
        use base64::Engine as _;
        let mut app = sample_app();
        let data = png_bytes(5, 5);
        let encoded_mime = base64::engine::general_purpose::STANDARD.encode("image/png");
        let encoded_data = base64::engine::general_purpose::STANDARD.encode(&data);
        let chunk = format!("5522;type=read:status=DATA:mime={encoded_mime};{encoded_data}");

        app.handle_paste(&chunk);
        assert!(app.attachments.is_empty(), "waiting for DONE");
        app.handle_paste("5522;type=read:status=DONE");
        assert_eq!(app.attachments.len(), 1);
        assert!(app.composer.is_empty());

        app.handle_paste("hello from the clipboard");
        assert_eq!(app.composer.text(), "hello from the clipboard");
    }

    #[test]
    fn drag_and_drop_paths_attach_through_the_paste_validation_path() {
        let mut app = sample_app();
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.png");
        let second = dir.path().join("second.png");
        std::fs::write(&first, png_bytes(4, 2)).unwrap();
        std::fs::write(&second, png_bytes(6, 3)).unwrap();

        app.handle_paste(&first.display().to_string());

        assert_eq!(app.attachments.len(), 1);
        assert_eq!(app.attachments[0].origin, AttachmentOrigin::DragDrop);
        assert!(app.composer.is_empty(), "no raw path text");
        assert!(app.status.as_ref().unwrap().text.contains("attached"));

        app.handle_paste(&format!("file://{}", second.display()));
        assert_eq!(app.attachments.len(), 2);
        assert_eq!(app.attachments[1].origin, AttachmentOrigin::DragDrop);
        assert!(app.composer.is_empty());
    }

    #[test]
    fn unsupported_drop_payloads_never_leak_path_text_and_ordinary_paste_wins() {
        let mut app = sample_app();

        app.handle_paste("file:///tmp/notes.txt");
        assert!(app.attachments.is_empty());
        assert!(app.composer.is_empty(), "the raw file URL must not be text");
        assert!(app
            .status
            .as_ref()
            .is_some_and(|status| status.text.contains("not a supported image")));

        app.handle_paste("hello /tmp/picture.png");
        assert_eq!(app.composer.text(), "hello /tmp/picture.png");
    }

    #[test]
    fn multiple_images_keep_their_order_in_chips_and_in_the_sent_message() {
        let mut app = sample_app();
        let mut expected = Vec::new();
        for (width, height) in [(2, 2), (4, 3), (8, 5)] {
            let attachment = app
                .attach_image_bytes(&png_bytes(width, height), Some("image/png"))
                .unwrap();
            expected.push(attachment);
        }
        assert_eq!(app.attachments, expected);

        let text = draw(&mut app, 140, 30);
        let mut last = 0usize;
        for attachment in &expected {
            let label = attachment.chip_label();
            let position = text.find(&label).expect("chip label in composer row");
            assert!(position >= last, "chips keep arrival order: {label}");
            last = position;
        }

        app.composer.insert_text("order");
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, AppAction::Submit("order".to_string()));
        let body = app.tabs[0]
            .transcript_snapshot()
            .blocks
            .last()
            .unwrap()
            .body
            .clone();
        let mut last = 0usize;
        for attachment in &expected {
            let marker = format!("{}x{}", attachment.width, attachment.height);
            let position = body.find(&marker).expect("attachment in sent body");
            assert!(position >= last, "sent body keeps arrival order: {body}");
            last = position;
        }
    }

    #[test]
    fn animated_images_attach_with_a_first_frame_note() {
        let mut app = sample_app();
        let gif = {
            use image::codecs::gif::GifEncoder;
            use image::{Frame, Rgba, RgbaImage};
            let mut cursor = std::io::Cursor::new(Vec::new());
            {
                let mut encoder = GifEncoder::new(&mut cursor);
                for red in [255u8, 0] {
                    encoder
                        .encode_frame(Frame::new(RgbaImage::from_pixel(
                            8,
                            8,
                            Rgba([red, 0, 0, 255]),
                        )))
                        .unwrap();
                }
            }
            cursor.into_inner()
        };

        let attachment = app.attach_image_bytes(&gif, Some("image/gif")).unwrap();

        assert!(attachment.animated);
        assert_eq!(attachment.mime, "image/png");
        assert!(app
            .status
            .as_ref()
            .is_some_and(|status| status.text.contains("motion is not preserved")));
        let text = draw(&mut app, 140, 30);
        assert!(
            text.contains("first frame"),
            "composer chip names it: {text}"
        );
    }

    #[test]
    fn markdown_images_render_inline_only_for_safe_local_files() {
        let mut app = sample_app();
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("diagram.png");
        std::fs::write(&local, png_bytes(20, 10)).unwrap();
        let body = format!(
            "Here is a diagram:\n\n![diagram]({})\n\nAnd a remote one: ![remote](https://example.com/x.png)",
            local.display()
        );

        app.apply_agent_event(app.tabs[0].id, AgentEvent::AssistantComplete(body));

        let artifact = build_transcript_rows(&app.tabs[0], 80);
        assert_eq!(artifact.images.len(), 1, "only the local image renders");
        assert_eq!(
            artifact.images[0].attachment.origin,
            AttachmentOrigin::Markdown
        );
        let visible = artifact.plain_rows().join("\n");
        assert!(visible.contains("diagram"), "{visible}");
        assert!(visible.contains("remote"), "alt fallback: {visible}");
        assert!(
            !visible.contains("!["),
            "raw image syntax leaked: {visible}"
        );
        assert!(
            !visible.contains("example.com/x.png"),
            "remote target is never shown as a link/image: {visible}"
        );
    }

    #[test]
    fn attachment_open_and_copy_hitboxes_do_not_break_drag_selection() {
        let mut app = sample_app();
        let attachment = test_attachment(&app, "affordance", 80, 40);
        let path = attachment.path.clone();
        push_user_image(&mut app, "look", attachment);
        draw(&mut app, 120, 30);

        let copy = app
            .transcript_hitboxes
            .iter()
            .find(|hitbox| {
                matches!(&hitbox.action, HitboxAction::Copy(text) if *text == path.display().to_string())
            })
            .cloned()
            .expect("copy attachment hitbox");
        let open = app
            .transcript_hitboxes
            .iter()
            .find(|hitbox| matches!(&hitbox.action, HitboxAction::OpenLink(LinkTarget::File(_))))
            .cloned()
            .expect("open attachment hitbox");
        assert_eq!(
            click(&mut app, &copy),
            AppAction::Copy(path.display().to_string())
        );
        assert_eq!(
            click(&mut app, &open),
            AppAction::OpenLink(LinkTarget::File(path.clone()))
        );

        // A drag that starts on the copy affordance still selects text and
        // never copies the attachment path.
        let inner = app.layout.main_inner;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: copy.rect.x,
            row: copy.rect.y,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: inner.x + 8,
            row: copy.rect.y,
            modifiers: KeyModifiers::NONE,
        });
        let action = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: inner.x + 8,
            row: copy.rect.y,
            modifiers: KeyModifiers::NONE,
        });
        let AppAction::Copy(text) = action else {
            panic!("a drag must copy selected text, got {action:?}");
        };
        assert_ne!(text, path.display().to_string());
    }

    #[test]
    fn vision_disabled_rejects_a_turn_without_dropping_attachments() {
        let mut app = sample_app();
        app.deps.config.write().unwrap().provider.vision = false;
        app.attach_image_bytes(&png_bytes(4, 4), Some("image/png"))
            .unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();

        let error = app
            .start_turn("what is this?".to_string(), &tx)
            .unwrap_err();

        assert!(error.to_string().contains("vision is disabled"), "{error}");
        assert_eq!(app.attachments.len(), 1, "the image is not dropped");
        assert!(app
            .status
            .as_ref()
            .is_some_and(|status| status.text.contains("vision is disabled")));
        assert_eq!(
            app.tabs[0]
                .transcript_snapshot()
                .runtime()
                .map(AgentRuntime::history)
                .unwrap_or_default()
                .len(),
            0
        );
    }

    fn graphical_app() -> App {
        let mut app = sample_app();
        app.set_capabilities(effects::Capabilities {
            kitty_graphics: true,
            cell_size: Some(effects::CellSize {
                width: 8,
                height: 16,
            }),
            ..effects::Capabilities::default()
        });
        app
    }

    fn flush_graphics(app: &mut App) -> Vec<effects::Effect> {
        let caps = app.capabilities.clone();
        let mode = effects::PixelMode::resolve(GraphicsMode::Auto, &caps);
        let mut emitter = effects::Effects::new(
            Box::new(effects::RecordingSink::default()),
            caps,
            mode,
            false,
        );
        app.flush_graphics(&mut emitter);
        emitter.recording_effects().unwrap().to_vec()
    }

    fn graphics_text(effect: &effects::Effect) -> String {
        let caps = effects::Capabilities {
            kitty_graphics: true,
            ..effects::Capabilities::default()
        };
        let mode = effects::PixelMode::resolve(GraphicsMode::Auto, &caps);
        effects::sequence_for(effect, &caps, mode).unwrap_or_default()
    }

    fn chrome_surfaces(app: &App) -> Vec<(String, u32)> {
        let mut surfaces: Vec<_> = app
            .chrome()
            .layer()
            .placements()
            .map(|placement| (placement.key.0.clone(), placement.id.0))
            .collect();
        surfaces.sort();
        surfaces
    }

    fn chrome_ids(app: &App) -> std::collections::BTreeSet<u32> {
        app.chrome()
            .layer()
            .placements()
            .map(|placement| placement.id.0)
            .collect()
    }

    /// Backdrop, four cards, active pill, and face, plus one micro-card per
    /// trust section (and the hover pill while one is planned).
    fn expected_shell_surface_count(app: &App) -> usize {
        let hovered = app.hover_tab_index.is_some()
            && app.hover_tab_rect.is_some()
            && app.hover_tab_index != Some(app.active_tab);
        7 + app.rail_cards.len() + usize::from(hovered)
    }

    fn deletions_targeting(
        effects: &[effects::Effect],
        ids: &std::collections::BTreeSet<u32>,
    ) -> Vec<u32> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                effects::Effect::Graphics(effects::GraphicsEffect::Delete { id })
                | effects::Effect::Graphics(effects::GraphicsEffect::DeletePlacement { id }) => {
                    ids.contains(id).then_some(*id)
                }
                _ => None,
            })
            .collect()
    }

    fn settle_chrome(app: &mut App, width: u16, height: u16) {
        draw(app, width, height);
        draw(app, width, height);
        assert!(
            app.chrome().is_applied(),
            "two stable frames apply the shell chrome"
        );
        flush_graphics(app);
    }

    /// Draws one frame through the real event-loop path (draw, revalidate after
    /// any cleared screen, flush) and records what reached the terminal.
    fn draw_frame_recorded(
        terminal: &mut Terminal<TestBackend>,
        app: &mut App,
    ) -> Vec<effects::Effect> {
        let mut emitter = make_recorder(app);
        draw_frame(terminal, app, &mut emitter).unwrap();
        emitter.recording_effects().unwrap().to_vec()
    }

    fn make_recorder(app: &App) -> effects::Effects {
        let caps = app.capabilities.clone();
        let mode = effects::PixelMode::resolve(GraphicsMode::Auto, &caps);
        effects::Effects::new(
            Box::new(effects::RecordingSink::default()),
            caps,
            mode,
            false,
        )
    }

    fn has_transmit(effects: &[effects::Effect]) -> bool {
        effects.iter().any(|effect| match effect {
            effects::Effect::Graphics(_) => graphics_text(effect).contains("a=t,f=100"),
            _ => false,
        })
    }

    #[test]
    fn chrome_returns_after_a_full_screen_clear_with_fresh_transmissions() {
        let mut app = graphical_app();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut emitter = make_recorder(&app);
        for _ in 0..3 {
            draw_frame(&mut terminal, &mut app, &mut emitter).unwrap();
            if app.chrome().is_applied() {
                break;
            }
        }
        assert!(app.chrome().is_applied());
        let before: std::collections::BTreeSet<String> = chrome_surfaces(&app)
            .into_iter()
            .map(|(key, _)| key)
            .collect();

        // The autoresize clear frees the terminal's image data; the restore
        // frame must re-place every key under a fresh id and retransmit it.
        let restore_from = emitter.recording_effects().unwrap().len();
        app.handle_resize();
        for _ in 0..3 {
            draw_frame(&mut terminal, &mut app, &mut emitter).unwrap();
            if app.chrome().is_applied() {
                break;
            }
        }
        let after: std::collections::BTreeSet<String> = chrome_surfaces(&app)
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(before, after, "the same surfaces return after the clear");
        let effects = &emitter.recording_effects().unwrap()[restore_from..];
        let placed: std::collections::BTreeSet<String> = effects
            .iter()
            .filter_map(|effect| match effect {
                effects::Effect::Graphics(effects::GraphicsEffect::Place { id, .. }) => app
                    .chrome()
                    .layer()
                    .placements()
                    .find(|placement| placement.id.0 == *id)
                    .map(|placement| placement.key.0.clone()),
                _ => None,
            })
            .collect();
        let missing: Vec<String> = before.difference(&placed).cloned().collect();
        assert!(
            missing.is_empty(),
            "the clear removed {missing:?} and the restore frame did not re-place them"
        );
        let transmits: Vec<u32> = effects
            .iter()
            .filter_map(|effect| match effect {
                effects::Effect::Graphics(effects::GraphicsEffect::Transmit { id, .. }) => {
                    Some(*id)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            transmits.len(),
            placed.len(),
            "every restored surface retransmits its bytes"
        );
    }

    /// A simulated terminal for the resize-clear feedback loop: it tracks
    /// which image ids the terminal actually holds (transmit+place adds,
    /// delete removes, and ratatui's autoresize clears everything) and replays
    /// real frames through `draw_frame`.
    struct SimulatedTerminal {
        on_screen: std::collections::BTreeSet<u32>,
        /// Ids whose bytes the terminal holds. A full-screen clear frees them.
        transmitted: std::collections::BTreeSet<u32>,
        last_size: Option<(u16, u16)>,
    }

    impl SimulatedTerminal {
        fn new() -> Self {
            Self {
                on_screen: std::collections::BTreeSet::new(),
                transmitted: std::collections::BTreeSet::new(),
                last_size: None,
            }
        }

        /// One frame through the real draw/revalidate/flush path; the sink
        /// replays the emitted graphics into this terminal's image state.
        fn draw<B: Backend>(
            &mut self,
            terminal: &mut Terminal<B>,
            app: &mut App,
        ) -> Result<(), B::Error> {
            let mut emitter = make_recorder(app);
            let before = emitter.recording_effects().unwrap().len();
            draw_frame(terminal, app, &mut emitter)?;
            for effect in &emitter.recording_effects().unwrap()[before..] {
                match effect {
                    effects::Effect::Graphics(effects::GraphicsEffect::Transmit { id, .. }) => {
                        self.transmitted.insert(*id);
                        self.on_screen.insert(*id);
                    }
                    effects::Effect::Graphics(effects::GraphicsEffect::Place { id, .. }) => {
                        self.on_screen.insert(*id);
                    }
                    effects::Effect::Graphics(
                        effects::GraphicsEffect::Delete { id }
                        | effects::GraphicsEffect::DeletePlacement { id },
                    ) => {
                        self.on_screen.remove(id);
                        self.transmitted.remove(id);
                    }
                    _ => {}
                }
            }
            Ok(())
        }

        /// ratatui's autoresize clears the whole screen, and the graphics
        /// protocol treats that as freeing the image data behind every id.
        /// Only a size change triggers it; resizing to the same size does not.
        fn resize_clear<B: Backend>(&mut self, terminal: &Terminal<B>) {
            let size = terminal.backend().size().ok();
            let size = size.map(|size| (size.width, size.height));
            if self.last_size != size {
                self.last_size = size;
                self.on_screen.clear();
                self.transmitted.clear();
            }
        }

        /// The ids the terminal currently holds.
        fn visible(&self) -> std::collections::BTreeSet<u32> {
            self.on_screen.clone()
        }

        /// Ids the terminal still holds but the plan no longer places.
        fn ghost_ids(&self, app: &App) -> Vec<u32> {
            let mut planned = chrome_ids(app);
            planned.extend(
                app.inline_controller()
                    .layer()
                    .placements()
                    .map(|placement| placement.id.0),
            );
            self.on_screen.difference(&planned).copied().collect()
        }

        /// A frame whose backend size changed performs the autoresize clear
        /// inside `terminal.draw`, then replays this frame's graphics.
        fn draw_after_clear<B: Backend>(
            &mut self,
            terminal: &mut Terminal<B>,
            app: &mut App,
        ) -> Result<(), B::Error> {
            self.resize_clear(terminal);
            self.draw(terminal, app)
        }

        /// Every image the app still believes is placed, across both graphic
        /// controllers (chrome and inline transcript images).
        fn assert_every_image_visible(&self, app: &App, context: &str) {
            let mut placed: std::collections::BTreeSet<u32> = chrome_ids(app);
            placed.extend(
                app.inline_controller()
                    .layer()
                    .placements()
                    .map(|placement| placement.id.0),
            );
            let missing: Vec<u32> = placed.difference(&self.on_screen).copied().collect();
            assert!(
                missing.is_empty(),
                "{context}: the terminal lost image ids {missing:?} (on screen: {:?})",
                self.on_screen
            );
        }

        /// Every chrome image the app believes is placed must be visible on
        /// the terminal.
        fn assert_chrome_visible(&self, app: &App, context: &str) {
            let placed: std::collections::BTreeSet<u32> = chrome_ids(app);
            let missing: Vec<u32> = placed.difference(&self.on_screen).copied().collect();
            assert!(
                missing.is_empty(),
                "{context}: the terminal lost chrome image ids {missing:?} (on screen: {:?})",
                self.on_screen
            );
        }
    }

    /// Typing changes the composer's measured height every frame, so the
    /// composer card's geometry moves without a resize. A clear that lands
    /// while the composer is growing must still restore every image.
    #[test]
    fn simulated_composer_growth_then_resize_stays_in_sync() {
        let mut app = graphical_app();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut sim = SimulatedTerminal::new();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied());

        // Grow the composer: the layout re-measures and the composer card
        // moves. No clear happens here; the plan simply changes.
        let long = "x".repeat(400);
        app.composer.set_text(&long);
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        sim.assert_every_image_visible(&app, "after the composer grew");

        // Now resize: the clear lands while the composer is mid-size.
        terminal.backend_mut().resize(140, 42);
        sim.draw_after_clear(&mut terminal, &mut app).unwrap();
        app.handle_resize();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied());
        sim.assert_every_image_visible(&app, "after resizing with a grown composer");
    }

    /// Height-only resizes keep the rail's width, so the rail's size class
    /// and every micro-card's rectangle can survive a resize untouched while
    /// the terminal still loses every image in the clear. The restore must
    /// bring all of them back on the clear frame alone.
    #[test]
    fn simulated_height_resizes_restore_same_class_surfaces() {
        for height in [30u16, 34, 38, 42, 46, 50, 60] {
            let mut app = graphical_app();
            let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
            let mut sim = SimulatedTerminal::new();
            for _ in 0..4 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            assert!(app.chrome().is_applied());

            terminal.backend_mut().resize(120, height);
            sim.draw_after_clear(&mut terminal, &mut app).unwrap();
            // The clear frame alone must restore every surviving placement;
            // the debounced rebuild may only add fresh ids on top.
            sim.assert_every_image_visible(&app, &format!("clear frame at 120x{height}"));
            app.handle_resize();
            for _ in 0..4 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            assert!(
                app.chrome().is_applied(),
                "the shell returns at 120x{height}"
            );
            sim.assert_every_image_visible(&app, &format!("settled at 120x{height}"));
            // A height change can legitimately drop a rail micro-card when
            // the rail leaves its size class; what must never happen is a
            // surface the plan places being invisible on the terminal.
        }
    }

    /// The active pill follows the pointer, so a hover change on a settled
    /// shell is a geometry change in the controller's eyes only through the
    /// pill key. The rest of the shell must survive it, and a resize right
    /// after must restore everything the terminal lost in the clear.
    #[test]
    fn simulated_hover_then_resize_matrix_stays_in_sync() {
        for width in [100u16, 120, 140] {
            let mut app = graphical_app();
            let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
            let mut sim = SimulatedTerminal::new();
            for _ in 0..4 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            assert!(app.chrome().is_applied());

            // Hover the active tab's own pill (same rect the renderer uses).
            let hitbox = app.tab_hitboxes[0].0;
            app.hover_tab_index = Some(0);
            app.hover_tab_rect = Some(hitbox);
            sim.draw(&mut terminal, &mut app).unwrap();
            sim.draw(&mut terminal, &mut app).unwrap();
            sim.assert_every_image_visible(&app, &format!("hover at {width}"));

            terminal.backend_mut().resize(width, 40);
            sim.draw_after_clear(&mut terminal, &mut app).unwrap();
            app.handle_resize();
            for _ in 0..4 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            assert!(app.chrome().is_applied());
            sim.assert_every_image_visible(&app, &format!("resize while hovering at {width}"));
        }
    }

    /// Every width the rail can take, through the real frame path: settle,
    /// resize with the event-loop ordering (clear frame, then the event),
    /// settle again, and assert the terminal holds exactly what the plan
    /// places — no missing surface, no ghost.
    #[test]
    fn simulated_resize_matrix_stays_in_sync_at_every_width() {
        for width in [80u16, 100, 110, 120, 130, 140, 160, 200] {
            let mut app = graphical_app();
            let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
            let mut sim = SimulatedTerminal::new();
            for _ in 0..4 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            assert!(app.chrome().is_applied(), "the shell settles at 120x40");

            terminal.backend_mut().resize(width, 40);
            sim.draw_after_clear(&mut terminal, &mut app).unwrap();
            app.handle_resize();
            for _ in 0..4 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            assert!(app.chrome().is_applied(), "the shell returns at {width}x40");
            sim.assert_every_image_visible(&app, &format!("after resizing to {width}x40"));
            // The clear frame may re-place a stale rectangle while the
            // debounced rebuild is pending; once settled the terminal holds
            // exactly what the plan places.
            let ghosts = sim.ghost_ids(&app);
            assert!(
                ghosts.is_empty(),
                "{width}x40: the terminal keeps ghost ids {ghosts:?}"
            );
        }
    }

    /// A full-screen clear during a streaming turn (the composer rim is busy,
    /// progress chrome is live) must restore both controllers.
    #[test]
    fn simulated_clear_during_busy_turn_restores_everything() {
        let mut app = graphical_app();
        let attachment = test_attachment(&app, "busy-turn-image", 60, 30);
        push_user_image(&mut app, "look", attachment);
        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::TextDelta("thinking out loud".to_string()),
        );
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut sim = SimulatedTerminal::new();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied());

        terminal.backend_mut().resize(120, 44);
        sim.draw_after_clear(&mut terminal, &mut app).unwrap();
        app.handle_resize();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied());
        sim.assert_every_image_visible(&app, "after a clear during a busy turn");
    }

    /// Repeated overlay open/close cycles must not leave the terminal
    /// holding ids the plan no longer places, nor lose any it does.
    #[test]
    fn simulated_repeated_overlay_cycles_stay_in_sync() {
        let mut app = graphical_app();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut sim = SimulatedTerminal::new();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        for cycle in 0..3 {
            app.open_settings();
            for _ in 0..3 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            sim.assert_every_image_visible(&app, &format!("settings open, cycle {cycle}"));
            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            for _ in 0..4 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            sim.assert_every_image_visible(&app, &format!("settings closed, cycle {cycle}"));
            let ghosts = sim.ghost_ids(&app);
            let planned = chrome_surfaces(&app);
            assert!(
                ghosts.is_empty(),
                "cycle {cycle}: the terminal keeps ghost ids {ghosts:?} (on screen: {:?}, planned {planned:?})",
                sim.visible()
            );
        }
    }

    /// Extreme viewport sizes: the planner must degrade to text (or a tiny
    /// card) without losing track of what the terminal holds.
    #[test]
    fn simulated_extreme_resizes_keep_the_terminal_in_sync() {
        for (width, height) in [(20u16, 6u16), (200, 60), (60, 12), (240, 12)] {
            let mut app = graphical_app();
            let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
            let mut sim = SimulatedTerminal::new();
            for _ in 0..4 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            terminal.backend_mut().resize(width, height);
            sim.draw_after_clear(&mut terminal, &mut app).unwrap();
            app.handle_resize();
            for _ in 0..6 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            sim.assert_every_image_visible(&app, &format!("after resizing to {width}x{height}"));
            let ghosts = sim.ghost_ids(&app);
            assert!(
                ghosts.is_empty(),
                "{width}x{height}: the terminal keeps ghost ids {ghosts:?}"
            );
        }
    }

    /// A streaming transcript resizes its image blocks every frame (the
    /// placeholder rows grow with the text), so a resize can interleave with
    /// an inline placement change. Both controllers must stay consistent with
    /// what the terminal shows.
    #[test]
    fn simulated_resize_during_streaming_keeps_every_image_on_screen() {
        let mut app = graphical_app();
        let attachment = test_attachment(&app, "resize-stream-image", 80, 40);
        push_user_image(&mut app, "look", attachment);
        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::TextDelta("streaming words".to_string()),
        );
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut sim = SimulatedTerminal::new();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied());
        assert_eq!(app.inline_controller().placement_count(), 1);

        terminal.backend_mut().resize(100, 30);
        sim.draw_after_clear(&mut terminal, &mut app).unwrap();
        app.handle_resize();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied(), "the shell returns");
        sim.assert_every_image_visible(&app, "after resizing while streaming");
        assert_eq!(
            app.inline_controller().placement_count(),
            1,
            "the streaming image is still placed"
        );
    }

    /// The real event-loop ordering across several resizes: draw first, then
    /// the resize event is delivered, so the clearing frame always runs one
    /// frame ahead of the app's knowledge.
    #[test]
    fn simulated_event_loop_ordering_restores_every_image() {
        let mut app = graphical_app();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut sim = SimulatedTerminal::new();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied());

        for (width, height) in [(132u16, 42u16), (104, 34), (120, 40)] {
            terminal.backend_mut().resize(width, height);
            // The loop draws before it reads the resize event: this frame
            // performs the autoresize clear.
            sim.draw(&mut terminal, &mut app).unwrap();
            app.handle_resize();
            for _ in 0..3 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            sim.assert_every_image_visible(&app, &format!("after resizing to {width}x{height}"));
        }
        assert!(app.chrome().is_applied());
    }

    /// The pill surfaces follow the pointer: hovering a tab moves the pill
    /// without a resize, and a resize that keeps the geometry must not leave
    /// the terminal holding an image the plan no longer places (or missing one
    /// it does).
    #[test]
    fn simulated_hover_then_resize_keeps_the_terminal_in_sync() {
        let mut app = graphical_app();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut sim = SimulatedTerminal::new();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied());

        // Hover a tab: the pill surface moves, other cards keep their ids.
        app.hover_tab_index = Some(0);
        app.hover_tab_rect = Some(Rect::new(2, 1, 14, 1));
        sim.draw(&mut terminal, &mut app).unwrap();
        sim.draw(&mut terminal, &mut app).unwrap();
        sim.assert_every_image_visible(&app, "while hovering a tab");

        // Now resize. The hover survives, so the pill is planned again.
        terminal.backend_mut().resize(140, 42);
        sim.draw_after_clear(&mut terminal, &mut app).unwrap();
        app.handle_resize();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied());
        sim.assert_every_image_visible(&app, "after hovering and resizing");

        // Move the pointer away and settle: the terminal must not keep the
        // hover pill once the plan drops it.
        app.hover_tab_index = None;
        app.hover_tab_rect = None;
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        sim.assert_every_image_visible(&app, "after un-hovering");
        let ghosts = sim.ghost_ids(&app);
        assert!(ghosts.is_empty(), "the terminal keeps ghost ids {ghosts:?}");
    }

    /// A resize whose rendered viewport does not change (the width axis the
    /// user drags does not move the rail's size class) must still restore
    /// every image the terminal's autoresize clear removed.
    #[test]
    fn simulated_resize_with_unchanged_geometry_restores_every_image() {
        // 120x40 settles; resizing to 120x41 keeps every card's rectangle in
        // the same size class, so nothing is re-planned except the viewport.
        let mut app = graphical_app();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut sim = SimulatedTerminal::new();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied());
        let shell = chrome_surfaces(&app);
        assert!(!shell.is_empty());

        terminal.backend_mut().resize(120, 41);
        sim.draw_after_clear(&mut terminal, &mut app).unwrap();
        app.handle_resize();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied());
        // Surfaces whose geometry changed get fresh ids; the keys must all be
        // back and every id must be visible on the terminal.
        let keys: std::collections::BTreeSet<String> =
            shell.iter().map(|(key, _)| key.clone()).collect();
        let now: std::collections::BTreeSet<String> = chrome_surfaces(&app)
            .iter()
            .map(|(key, _)| key.clone())
            .collect();
        assert_eq!(now, keys, "the same plan keys are kept");
        sim.assert_every_image_visible(&app, "after a same-geometry resize");
    }

    /// A drag-resize where the terminal loses its images on every frame and
    /// the resize event never arrives: the controller must still end with
    /// every surface it plans placed on the terminal.
    #[test]
    fn simulated_drag_resize_without_events_keeps_every_image_on_screen() {
        let mut app = graphical_app();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut sim = SimulatedTerminal::new();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied());

        let steps: Vec<(u16, u16)> = vec![
            (130, 40),
            (130, 40),
            (145, 42),
            (145, 42),
            (110, 36),
            (110, 36),
            (120, 40),
            (120, 40),
            (120, 40),
            (120, 40),
        ];
        for (width, height) in steps {
            terminal.backend_mut().resize(width, height);
            sim.draw_after_clear(&mut terminal, &mut app).unwrap();
        }
        // Settle without any further clears.
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(
            app.chrome().is_applied(),
            "the shell returns after the drag"
        );
        sim.assert_every_image_visible(&app, "after an event-less drag-resize");
    }

    /// A controller-level replay of the resize: the terminal's clear removes
    /// every image id, and the controller must re-place every placement it
    /// still believes exists — with no spec update in between, the exact state
    /// a same-size-class resize leaves it in.
    #[test]
    fn chrome_controller_replaces_every_image_after_a_clear() {
        let mut controller = graphics::ChromeController::default();
        let palette = graphics::ChromePalette::brand();
        let layout = crate::tui::layout_with_desk(Rect::new(0, 0, 120, 40), 0, 0, true);
        let spec = graphics::plan_shell_chrome_with(
            &layout,
            palette,
            graphics::ShellChromeHints {
                active_tab: Some(Rect::new(2, 1, 12, 1)),
                ..Default::default()
            },
        );
        controller.update(Some(spec.clone()), effects::PixelMode::Active);
        controller.update(Some(spec), effects::PixelMode::Active);
        assert!(controller.is_applied());
        controller.update_face(Some(Rect::new(100, 4, 20, 8)), effects::PixelMode::Active);
        controller.take_effects();
        // The face's bytes live outside the rendered cache, so it is not
        // restored by revalidation; drop it to keep the test about the shell.
        let face_key = graphics::GraphicKey::new("chrome:face");
        controller.layer_mut().remove(&face_key);
        controller.take_effects();

        // The surface keys the controller believes are on screen.
        let believed: std::collections::BTreeSet<String> = controller
            .layer()
            .placements()
            .map(|placement| placement.key.0.clone())
            .collect();
        assert!(believed.len() >= 6, "the shell is placed: {believed:?}");

        // ratatui's autoresize clear removes every image from the terminal and
        // frees its data; revalidation must retransmit and re-place every key.
        controller.revalidate();
        let mut on_screen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut transmits = 0;
        for effect in controller.take_effects() {
            match effect {
                effects::Effect::Graphics(effects::GraphicsEffect::Transmit { .. }) => {
                    transmits += 1;
                }
                effects::Effect::Graphics(effects::GraphicsEffect::Place { id, .. }) => {
                    let key = controller
                        .layer()
                        .placements()
                        .find(|placement| placement.id.0 == id)
                        .map(|placement| placement.key.0.clone())
                        .unwrap_or_default();
                    on_screen.insert(key);
                }
                _ => {}
            }
        }
        let missing: Vec<String> = believed.difference(&on_screen).cloned().collect();
        assert!(
            missing.is_empty(),
            "the clear removed {missing:?} and revalidation did not restore them"
        );
        assert_eq!(
            transmits,
            believed.len(),
            "every restored surface retransmits its bytes"
        );
    }

    /// The settings overlay replaces the shell chrome with a dimmed backdrop
    /// and one card; closing it replans the shell. After each step every image
    /// the app believes is placed must be visible on the simulated terminal.
    #[test]
    fn simulated_terminal_survives_overlay_round_trips_and_resizes() {
        let mut app = graphical_app();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut sim = SimulatedTerminal::new();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied());
        sim.assert_every_image_visible(&app, "shell settled");

        // Open settings: the overlay's chrome replaces the shell's.
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.overlay_open(), "settings owns the frame");
        sim.assert_every_image_visible(&app, "settings open");

        // Resize while the overlay owns the frame.
        terminal.backend_mut().resize(140, 36);
        sim.draw_after_clear(&mut terminal, &mut app).unwrap();
        app.handle_resize();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        sim.assert_every_image_visible(&app, "settings open after resize");

        // Close it: the shell must come back complete.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.overlay_open(), "settings closed");
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied());
        sim.assert_every_image_visible(&app, "after closing settings");
        let placed = chrome_surfaces(&app);
        assert!(placed.len() >= 7, "the full shell returned: {placed:?}");

        // And a plain resize after the round trip still restores everything.
        terminal.backend_mut().resize(120, 40);
        sim.draw_after_clear(&mut terminal, &mut app).unwrap();
        app.handle_resize();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        sim.assert_every_image_visible(&app, "resize after the overlay round trip");
    }

    /// Replays a real drag-resize: the backend size steps every frame, the
    /// autoresize clear lands exactly inside the `terminal.draw` that sees the
    /// new size, and the resize event trails one frame behind — the ordering
    /// the event loop actually produces (draw first, then select).
    #[test]
    fn simulated_drag_resize_keeps_every_chrome_image_on_screen() {
        let mut app = graphical_app();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut sim = SimulatedTerminal::new();
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(app.chrome().is_applied());

        // Drag wider, hold two frames, drag back narrower: the size changes
        // every frame while the event arrives only after the clearing frame.
        let steps: Vec<(u16, u16)> = vec![
            (130, 40),
            (130, 40),
            (145, 42),
            (145, 42),
            (110, 36),
            (110, 36),
            (120, 40),
            (120, 40),
            (120, 40),
        ];
        for (width, height) in steps {
            terminal.backend_mut().resize(width, height);
            sim.draw_after_clear(&mut terminal, &mut app).unwrap();
            app.handle_resize();
        }
        for _ in 0..4 {
            sim.draw(&mut terminal, &mut app).unwrap();
        }
        assert!(
            app.chrome().is_applied(),
            "the shell returns after the drag"
        );
        sim.assert_every_image_visible(&app, "after a drag-resize");

        let placed = chrome_surfaces(&app);
        assert!(
            placed.len() >= 7,
            "the full shell is still placed after the drag: {placed:?}"
        );
        let face = placed
            .iter()
            .find(|(key, _)| key == graphics::CHROME_FACE_KEY)
            .map(|(_, id)| *id)
            .expect("the face placement survives the drag");
        assert!(
            sim.on_screen.contains(&face),
            "the face is visible on the terminal after the drag"
        );
    }

    #[test]
    fn simulated_terminal_keeps_every_chrome_image_on_screen_across_resizes() {
        for (from, to) in [
            (120u16, 140u16),
            (120, 100),
            (120, 130),
            (140, 120),
            (100, 120),
            (120, 121),
            (120, 119),
            (80, 120),
            (120, 80),
            (120, 150),
            (150, 120),
        ] {
            let mut app = graphical_app();
            let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
            let mut sim = SimulatedTerminal::new();
            for _ in 0..4 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            assert!(app.chrome().is_applied(), "the shell settles at 120x40");
            assert!(!sim.on_screen.is_empty());
            // A width-only change can keep the rail (and its micro-cards) in
            // the same size class, which is exactly the case where the
            // controller believes nothing moved.
            sim.assert_chrome_visible(&app, &format!("settled at 120x40 before {from}x{to}"));

            // The backend reports the new size; the next frame's `terminal.draw`
            // performs the autoresize clear. Deliver the resize event after
            // that frame, exactly as the event loop does.
            terminal.backend_mut().resize(from, 40);
            sim.draw_after_clear(&mut terminal, &mut app).unwrap();
            app.handle_resize();
            for _ in 0..4 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            assert!(app.chrome().is_applied(), "the shell returns at {from}x40");
            sim.assert_every_image_visible(&app, &format!("after resizing to {from}x40"));

            // Height changes move the rail's size class and every card's
            // rectangle, exercising the debounced rebuild after a clear.
            terminal.backend_mut().resize(from, 24);
            sim.draw_after_clear(&mut terminal, &mut app).unwrap();
            app.handle_resize();
            for _ in 0..4 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            sim.assert_every_image_visible(&app, &format!("after resizing to {from}x24"));

            // Same clear, but no resize event ever arrives: the clear must be
            // detected from the rendered viewport alone.
            terminal.backend_mut().resize(from, 45);
            sim.draw_after_clear(&mut terminal, &mut app).unwrap();
            for _ in 0..4 {
                sim.draw(&mut terminal, &mut app).unwrap();
            }
            sim.assert_every_image_visible(
                &app,
                &format!("after resizing to {from}x45 without a resize event"),
            );
        }
    }

    #[test]
    fn resizing_while_streaming_keeps_chrome_and_inline_images_correct() {
        let mut app = graphical_app();
        let attachment = test_attachment(&app, "resize-image", 80, 40);
        push_user_image(&mut app, "look", attachment);
        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::TextDelta("streaming words".to_string()),
        );
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        for _ in 0..2 {
            draw_frame_recorded(&mut terminal, &mut app);
        }
        let shell = chrome_surfaces(&app);
        assert!(app.chrome().is_applied());
        assert_eq!(app.inline_controller().placement_count(), 1);

        // A resize clears the screen and changes every derived rectangle; the
        // event loop must tell the app so the next frame re-places what it can.
        terminal.backend_mut().resize(100, 30);
        app.handle_resize();
        for _ in 0..2 {
            draw_frame_recorded(&mut terminal, &mut app);
        }

        assert!(app.chrome().is_applied(), "the shell returns after resize");
        // Trust-rail micro-cards depend on the rail's current size class, so a
        // resize may legitimately drop one (skills are the first to go). The
        // shell itself must still be planned in full.
        let shell_keys = |surfaces: Vec<(String, u32)>| -> Vec<String> {
            surfaces
                .into_iter()
                .map(|(key, _)| key)
                .filter(|key| !key.starts_with("rail:"))
                .collect()
        };
        assert_eq!(
            shell_keys(chrome_surfaces(&app)),
            shell_keys(shell),
            "every shell surface is planned again after the resize"
        );
        let viewport = Rect::new(0, 0, 100, 30);
        for placement in app.chrome().layer().placements() {
            let rows = placement.mode.row_range();
            assert!(
                rows.start < usize::from(viewport.bottom()),
                "{} stays inside the resized viewport: {:?}",
                placement.key.0,
                placement.mode
            );
        }
        assert_eq!(
            app.inline_controller().placement_count(),
            1,
            "the streaming image is still placed after resize"
        );
        let expected = inline_images::visible_placement(
            app.inline_images
                .first()
                .expect("the transcript still reserves a row block"),
            app.scroll,
            app.layout.main_inner,
        )
        .expect("the image is visible after resize");
        let inline = app
            .inline_controller()
            .layer()
            .placements()
            .next()
            .expect("inline placement");
        assert_eq!(
            inline.mode,
            graphics::PlacementMode::Sliced {
                x: expected.0.x,
                y: expected.0.y,
                w: expected.0.width,
                h: expected.0.height,
                source: expected.1,
            },
            "the inline image is re-sliced against the new transcript area"
        );
        let inline_ids: std::collections::BTreeSet<u32> = app
            .inline_controller()
            .layer()
            .placements()
            .map(|placement| placement.id.0)
            .collect();
        assert!(
            inline_ids.is_disjoint(&chrome_ids(&app)),
            "chrome and inline images keep disjoint ids across a resize"
        );

        // With the new layout settled, another resize notification restores
        // the plan: every surface is retransmitted and re-placed under a
        // fresh id, because the clear freed the terminal's image data.
        app.handle_resize();
        let restored = draw_frame_recorded(&mut terminal, &mut app);
        assert!(
            has_transmit(&restored),
            "resize revalidation retransmits the plan: {restored:?}"
        );
        let placed: Vec<u32> = restored
            .iter()
            .filter_map(|effect| match effect {
                effects::Effect::Graphics(effects::GraphicsEffect::Place { id, .. }) => Some(*id),
                _ => None,
            })
            .collect();
        assert!(
            chrome_ids(&app).iter().all(|id| placed.contains(id)),
            "the resize notification re-places every chrome surface: {placed:?}"
        );
    }

    /// The event loop can draw the first frame at the new size before it ever
    /// processes `Event::Resize` (the clear happens inside `terminal.draw`,
    /// the event arrives through SIGWINCH afterwards). That frame must still
    /// re-place every surviving graphic: the debounced re-apply emits no
    /// `Place` for geometry the resize left unchanged, so only revalidation
    /// can bring the rail's cards and the face back.
    #[test]
    fn an_autoresize_clear_before_the_resize_event_still_restores_graphics() {
        let mut app = graphical_app();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut emitter = make_recorder(&app);
        for _ in 0..3 {
            draw_frame(&mut terminal, &mut app, &mut emitter).unwrap();
            if app.chrome().is_applied() {
                break;
            }
        }
        assert!(app.chrome().is_applied(), "the shell settles at 120x40");
        assert!(!chrome_ids(&app).is_empty());

        // Grow the height only: the rail stays in the same size class, so the
        // face and the unchanged rail cards keep their rectangles and no
        // place/delete is emitted for them by the debounce. The backend now
        // reports the new size, so this frame's `terminal.draw` performs the
        // autoresize clear. `handle_resize` is deliberately never called: the
        // clear must be detected from the rendered viewport alone.
        terminal.backend_mut().resize(120, 45);
        let cleared_from = emitter.recording_effects().unwrap().len();
        draw_frame(&mut terminal, &mut app, &mut emitter).unwrap();
        for _ in 0..3 {
            draw_frame(&mut terminal, &mut app, &mut emitter).unwrap();
            if app.chrome().is_applied() {
                break;
            }
        }

        let restored = on_screen(&mut emitter, cleared_from);
        let missing: Vec<String> = chrome_surfaces(&app)
            .iter()
            .filter(|(_, id)| !restored.contains(id))
            .map(|(key, _)| key.clone())
            .collect();
        assert!(
            missing.is_empty(),
            "the autoresize clear is restored without the resize event; missing {missing:?}, on screen {restored:?}"
        );
    }

    /// A full-screen clear removes every image, so every placement must come
    /// back on the restore frame: the surfaces whose geometry changed are
    /// rebuilt by the debounce, but the ones it keeps (the face, unchanged
    /// cards) are emitted by nothing else.
    #[test]
    fn every_placement_is_on_screen_on_the_resize_restore_frame() {
        for (width, height) in [(120u16, 45u16), (120, 36), (110, 32), (140, 42), (100, 30)] {
            let mut app = graphical_app();
            let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
            let mut emitter = make_recorder(&app);
            for _ in 0..3 {
                draw_frame(&mut terminal, &mut app, &mut emitter).unwrap();
                if app.chrome().is_applied() {
                    break;
                }
            }
            assert!(app.chrome().is_applied(), "the shell settles at 120x40");

            // The event loop sees the resize after the frame that cleared.
            terminal.backend_mut().resize(width, height);
            draw_frame(&mut terminal, &mut app, &mut emitter).unwrap();
            // Everything emitted from here on is what the terminal shows.
            let restored_from = emitter.recording_effects().unwrap().len();
            app.handle_resize();
            for _ in 0..3 {
                draw_frame(&mut terminal, &mut app, &mut emitter).unwrap();
                if app.chrome().is_applied() {
                    break;
                }
            }

            let placed = on_screen(&mut emitter, restored_from);
            let planned = chrome_surfaces(&app);
            let missing: Vec<String> = planned
                .iter()
                .filter(|(_, id)| !placed.contains(id))
                .map(|(key, _)| key.clone())
                .collect();
            assert!(
                missing.is_empty(),
                "{width}x{height}: the terminal is missing {missing:?} after the resize; planned {planned:?}, placed {placed:?}"
            );
        }
    }

    /// Ids left on screen by the effects recorded from `from` onwards.
    fn on_screen(emitter: &mut effects::Effects, from: usize) -> std::collections::BTreeSet<u32> {
        let mut on_screen = std::collections::BTreeSet::new();
        for effect in emitter.recording_effects().unwrap()[from..].iter() {
            match effect {
                effects::Effect::Graphics(effects::GraphicsEffect::Place { id, .. }) => {
                    on_screen.insert(*id);
                }
                effects::Effect::Graphics(
                    effects::GraphicsEffect::Delete { id }
                    | effects::GraphicsEffect::DeletePlacement { id },
                ) => {
                    on_screen.remove(id);
                }
                _ => {}
            }
        }
        on_screen
    }

    #[test]
    fn a_resize_never_replaces_the_stale_pre_resize_plan() {
        let mut app = graphical_app();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        for _ in 0..2 {
            draw_frame_recorded(&mut terminal, &mut app);
        }
        assert!(app.chrome().is_applied());
        let stale: Vec<effects::GraphicsPlacement> = app
            .chrome()
            .layer()
            .placements()
            .map(|placement| placement.mode.to_graphics())
            .collect();
        assert!(!stale.is_empty());

        terminal.backend_mut().resize(60, 15);
        app.handle_resize();
        let first = draw_frame_recorded(&mut terminal, &mut app);
        let places: Vec<effects::GraphicsPlacement> = first
            .iter()
            .filter_map(|effect| match effect {
                effects::Effect::Graphics(effects::GraphicsEffect::Place { mode, .. }) => {
                    Some(*mode)
                }
                _ => None,
            })
            .collect();
        for mode in &places {
            let (y, height) = match mode {
                effects::GraphicsPlacement::Absolute { y, h, .. }
                | effects::GraphicsPlacement::Sliced { y, h, .. } => {
                    (usize::from(*y), usize::from(*h))
                }
                effects::GraphicsPlacement::Placeholder { y, .. } => (usize::from(*y), 1),
            };
            assert!(
                y + height <= 15,
                "the resize frame never re-places pre-resize geometry: {mode:?}"
            );
        }
        assert!(
            places.iter().all(|mode| !stale.contains(mode)),
            "no placement from the stale plan survives the resize: {places:?}"
        );
    }

    #[test]
    fn submitting_a_text_prompt_keeps_every_shell_surface_placed() {
        let mut app = graphical_app();
        // Settle the landing-page chrome first so the only change under test is
        // the prompt leaving the welcome block.
        settle_chrome(&mut app, 120, 40);
        app.composer.insert_text("first");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            AppAction::Submit("first".to_string())
        );
        settle_chrome(&mut app, 120, 40);
        let before = chrome_surfaces(&app);
        let ids = chrome_ids(&app);
        assert!(ids.len() >= 7, "the shell has its own ids: {before:?}");

        app.composer.insert_text("hello there");
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, AppAction::Submit("hello there".to_string()));

        let mut effects = Vec::new();
        for _ in 0..2 {
            draw(&mut app, 120, 40);
            effects.extend(flush_graphics(&mut app));
        }

        assert_eq!(
            chrome_surfaces(&app),
            before,
            "a text prompt leaves every shell surface placed and unchanged"
        );
        assert!(
            deletions_targeting(&effects, &ids).is_empty(),
            "a text prompt deletes no chrome image: {effects:?}"
        );
    }

    #[test]
    fn submitting_a_prompt_with_an_image_keeps_chrome_and_zoom_on_disjoint_ids() {
        let mut app = graphical_app();
        // Settle the landing-page chrome first so the only change under test is
        // the inline attachment.
        settle_chrome(&mut app, 120, 40);
        app.composer.insert_text("first");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            AppAction::Submit("first".to_string())
        );
        settle_chrome(&mut app, 120, 40);
        let shell = chrome_surfaces(&app);
        let chrome_ids = chrome_ids(&app);

        let attachment = app
            .attach_image_bytes(&png_bytes(80, 40), Some("image/png"))
            .unwrap();
        app.composer.insert_text("what is this?");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            AppAction::Submit("what is this?".to_string())
        );
        // The event loop's `start_turn` consumes the pending chips.
        app.attachments.clear();

        let mut effects = Vec::new();
        for _ in 0..2 {
            draw(&mut app, 120, 40);
            effects.extend(flush_graphics(&mut app));
        }
        assert_eq!(
            app.inline_controller().placement_count(),
            1,
            "the submitted attachment renders inline"
        );
        let inline_ids: std::collections::BTreeSet<u32> = app
            .inline_controller()
            .layer()
            .placements()
            .map(|placement| placement.id.0)
            .collect();
        assert!(
            inline_ids.is_disjoint(&chrome_ids),
            "inline ids {inline_ids:?} collide with chrome ids {chrome_ids:?}"
        );
        assert_eq!(chrome_surfaces(&app), shell, "the shell is untouched");
        assert!(
            deletions_targeting(&effects, &chrome_ids).is_empty(),
            "rendering the attachment deletes no chrome image: {effects:?}"
        );

        // Zoom swaps the inline placement for a full-size one and back. Neither
        // transition may delete or replace a chrome image.
        assert!(app.open_zoom(&attachment.id));
        draw(&mut app, 120, 40);
        let zoom_effects = flush_graphics(&mut app);
        assert!(
            deletions_targeting(&zoom_effects, &chrome_ids).is_empty(),
            "opening zoom never targets chrome ids: {zoom_effects:?}"
        );
        assert_eq!(chrome_surfaces(&app), shell, "zoom leaves the shell placed");

        app.close_zoom();
        draw(&mut app, 120, 40);
        let close_effects = flush_graphics(&mut app);
        assert!(
            deletions_targeting(&close_effects, &chrome_ids).is_empty(),
            "closing zoom never targets chrome ids: {close_effects:?}"
        );
        assert_eq!(
            chrome_surfaces(&app),
            shell,
            "closing zoom restores the shell exactly"
        );
        assert_eq!(
            app.inline_controller().placement_count(),
            1,
            "the inline image returns after zoom closes"
        );
    }

    #[test]
    fn pixel_chrome_appears_on_kitty_after_the_debounce_and_overlays_replace_it() {
        let mut app = graphical_app();
        // The first frame changes the target and waits for the size to settle.
        draw(&mut app, 120, 40);
        // The face is placed immediately through the shared layer; the shell
        // chrome still waits for the size to settle.
        assert_eq!(app.chrome().layer().placement_count(), 1);
        assert!(!flush_graphics(&mut app).is_empty());

        // The second stable frame generates the full shell: backdrop + four
        // cards + the active-tab pill + the face + one micro-card per rail
        // section.
        draw(&mut app, 120, 40);
        assert_eq!(
            app.chrome().layer().placement_count(),
            expected_shell_surface_count(&app)
        );
        let rail_keys: Vec<&str> = app.rail_cards.iter().map(|card| card.key).collect();
        for key in &rail_keys {
            assert!(
                app.chrome()
                    .layer()
                    .placements()
                    .any(|placement| placement.key.0 == *key),
                "the trust rail micro-card {key} is placed"
            );
        }
        let effects = flush_graphics(&mut app);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                effects::Effect::Graphics(g) if graphics_text(&effects::Effect::Graphics(g.clone())).contains("a=t,f=100")
            )),
            "PNG is transmitted: {effects:?}"
        );
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                effects::Effect::Graphics(g)
                    if graphics_text(&effects::Effect::Graphics(g.clone())).contains("a=p") && graphics_text(&effects::Effect::Graphics(g.clone())).contains("z=-10")
            )),
            "the backdrop sits behind everything: {effects:?}"
        );
        let trust = app
            .chrome()
            .layer()
            .placements()
            .find(|placement| placement.key.0 == graphics::CHROME_TRUST_KEY)
            .expect("trust card");
        // The trust card hugs the desk's right edge, so its two-column bleed
        // is clamped to the single desk cell there, while the left side gets
        // the full bleed into the main/rail gutter.
        let viewport = app.layout.viewport;
        let card = app.layout.trust;
        let left = 2.min(card.x.saturating_sub(viewport.x));
        let right = 2.min(viewport.right().saturating_sub(card.right()));
        let top = 1.min(card.y.saturating_sub(viewport.y));
        let bottom = 1.min(viewport.bottom().saturating_sub(card.bottom()));
        assert_eq!(
            trust.mode,
            graphics::PlacementMode::Absolute {
                x: card.x.saturating_sub(left),
                y: card.y.saturating_sub(top),
                w: card.width.saturating_add(left).saturating_add(right),
                h: card.height.saturating_add(top).saturating_add(bottom),
            }
        );

        // Opening an overlay removes the shell immediately, then replaces it
        // with a dimmed backdrop plus an elevated card.
        app.input.palette.open = true;
        draw(&mut app, 120, 40);
        assert_eq!(app.chrome().layer().placement_count(), 0);
        let effects = flush_graphics(&mut app);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                effects::Effect::Graphics(g) if graphics_text(&effects::Effect::Graphics(g.clone())).contains("a=d")
            )),
            "shell chrome is deleted: {effects:?}"
        );
        draw(&mut app, 120, 40);
        assert_eq!(app.chrome().layer().placement_count(), 2);
        let placements: Vec<&graphics::Placement> = app.chrome().layer().placements().collect();
        assert!(placements
            .iter()
            .any(|placement| placement.key.0 == graphics::CHROME_OVERLAY_DIM_KEY));
        assert!(placements
            .iter()
            .any(|placement| placement.key.0 == graphics::CHROME_OVERLAY_CARD_KEY));

        // Closing the overlay restores the shell after the debounce.
        app.input.palette.close();
        draw(&mut app, 120, 40);
        assert_eq!(app.chrome().layer().placement_count(), 1);
        draw(&mut app, 120, 40);
        assert_eq!(
            app.chrome().layer().placement_count(),
            expected_shell_surface_count(&app)
        );
    }

    #[test]
    fn switching_tabs_keeps_shell_chrome_and_reuses_its_images() {
        let mut app = graphical_app();
        draw(&mut app, 120, 40);
        draw(&mut app, 120, 40);
        assert_eq!(
            app.chrome().layer().placement_count(),
            expected_shell_surface_count(&app)
        );
        let before: Vec<_> = app
            .chrome()
            .layer()
            .placements()
            .filter(|placement| {
                placement.key.0 != graphics::CHROME_ACTIVE_TAB_KEY
                    && placement.key.0 != graphics::CHROME_MAIN_KEY
            })
            .map(|placement| (placement.key.clone(), placement.id))
            .collect();
        flush_graphics(&mut app);

        app.tabs.push(AgentTab::new("sub", "subagent"));
        app.active_tab = 1;
        draw(&mut app, 120, 40);
        draw(&mut app, 120, 40);
        assert_eq!(
            app.chrome().layer().placement_count(),
            expected_shell_surface_count(&app)
        );
        let after: Vec<_> = app
            .chrome()
            .layer()
            .placements()
            .filter(|placement| {
                placement.key.0 != graphics::CHROME_ACTIVE_TAB_KEY
                    && placement.key.0 != graphics::CHROME_MAIN_KEY
            })
            .map(|placement| (placement.key.clone(), placement.id))
            .collect();
        // The provenance card may legitimately reflow between tabs (its
        // content differs per agent), so it is exempt from image reuse;
        // everything else on the rail must keep its id.
        for (key, id) in &before {
            if key.0 == trust_panel::KEY_PROVENANCE {
                continue;
            }
            assert_eq!(
                after.iter().find(|(k, _)| k == key).map(|(_, id)| id),
                Some(id),
                "{} is reused across tabs",
                key.0
            );
        }
        assert!(
            app.chrome()
                .layer()
                .placements()
                .any(|placement| placement.key.0 == graphics::CHROME_ACTIVE_TAB_KEY),
            "the lit pill follows the active tab"
        );
        assert!(
            app.chrome()
                .layer()
                .placements()
                .any(|placement| placement.key.0 == graphics::CHROME_MAIN_KEY),
            "the main card is replanned for the new tab's landing state"
        );
        let pill_effects = flush_graphics(&mut app);
        assert!(
            !pill_effects.is_empty(),
            "the pill and main card are redrawn on a tab switch"
        );
    }

    #[test]
    fn composer_newlines_only_replan_the_cards_whose_geometry_changes() {
        let mut app = graphical_app();
        settle_chrome(&mut app, 120, 40);
        let before = chrome_surfaces(&app);
        let fixed: std::collections::BTreeMap<String, u32> = before
            .iter()
            .filter(|(key, _)| {
                !matches!(
                    key.as_str(),
                    graphics::CHROME_MAIN_KEY
                        | graphics::CHROME_TRUST_KEY
                        | graphics::CHROME_COMPOSER_KEY
                )
            })
            .cloned()
            .collect();
        let fixed_ids: std::collections::BTreeSet<u32> = fixed.values().copied().collect();

        app.composer.insert_text("first");
        for line in ["second", "third"] {
            let _ = app
                .composer
                .handle_key(key(KeyCode::Enter, KeyModifiers::SHIFT));
            app.composer.insert_text(line);
        }

        let mut effects = Vec::new();
        for _ in 0..2 {
            draw(&mut app, 120, 40);
            effects.extend(flush_graphics(&mut app));
        }
        assert_eq!(app.layout.composer_rows, 3);
        let after: std::collections::BTreeMap<String, u32> =
            chrome_surfaces(&app).into_iter().collect();
        for (key, id) in &fixed {
            assert_eq!(
                after.get(key),
                Some(id),
                "{key} keeps its image id across a composer height change"
            );
        }
        assert!(
            deletions_targeting(&effects, &fixed_ids).is_empty(),
            "unchanged surfaces (backdrop, rail, pills, face, micro-cards) are never deleted: {effects:?}"
        );
        let transmits = effects
            .iter()
            .filter(|effect| {
                matches!(
                    effect,
                    effects::Effect::Graphics(effects::GraphicsEffect::Transmit { .. })
                )
            })
            .count();
        assert_eq!(
            transmits, 3,
            "only main, trust, and composer retransmit on a newline: {effects:?}"
        );
    }

    #[test]
    fn pane_clicks_do_not_change_chrome_or_release_images() {
        let mut app = graphical_app();
        draw(&mut app, 120, 40);
        draw(&mut app, 120, 40);
        let before: Vec<_> = app
            .chrome()
            .layer()
            .placements()
            .map(|placement| (placement.key.clone(), placement.id))
            .collect();
        flush_graphics(&mut app);

        for (column, row) in [
            (app.layout.trust.x + 1, app.layout.trust.y + 1),
            (app.layout.main.x + 1, app.layout.main.y + 1),
            (
                app.layout.composer_input.x + 1,
                app.layout.composer_input.y + 1,
            ),
        ] {
            app.handle_mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            });
            draw(&mut app, 120, 40);
            draw(&mut app, 120, 40);
            let after: Vec<_> = app
                .chrome()
                .layer()
                .placements()
                .map(|placement| (placement.key.clone(), placement.id))
                .collect();
            assert_eq!(before, after, "clicking a pane keeps the same chrome");
            assert!(
                flush_graphics(&mut app).is_empty(),
                "clicking a pane retransmits nothing"
            );
        }
    }

    fn assert_overlay_chrome(app: &App, name: &str, expected: Rect) {
        let placements: Vec<&graphics::Placement> = app.chrome().layer().placements().collect();
        let dim = placements
            .iter()
            .find(|placement| placement.key.0 == graphics::CHROME_OVERLAY_DIM_KEY)
            .unwrap_or_else(|| panic!("{name}: dim backdrop in {placements:?}"));
        let card = placements
            .iter()
            .find(|placement| placement.key.0 == graphics::CHROME_OVERLAY_CARD_KEY)
            .unwrap_or_else(|| panic!("{name}: elevated card in {placements:?}"));
        assert_eq!(
            dim.mode,
            graphics::PlacementMode::Absolute {
                x: app.viewport.x,
                y: app.viewport.y,
                w: app.viewport.width,
                h: app.viewport.height,
            },
            "{name}: the dim layer covers the frame"
        );
        let bleed = 2;
        let left = bleed.min(expected.x.saturating_sub(app.viewport.x));
        let top = bleed.min(expected.y.saturating_sub(app.viewport.y));
        let right = bleed.min(app.viewport.right().saturating_sub(expected.right()));
        let bottom = bleed.min(app.viewport.bottom().saturating_sub(expected.bottom()));
        assert_eq!(
            card.mode,
            graphics::PlacementMode::Absolute {
                x: expected.x.saturating_sub(left),
                y: expected.y.saturating_sub(top),
                w: expected.width.saturating_add(left).saturating_add(right),
                h: expected.height.saturating_add(top).saturating_add(bottom),
            },
            "{name}: the card matches the renderer with shadow bleed"
        );
        assert_eq!(placements.len(), 2, "{name}: only dim + card");
    }

    #[test]
    fn every_overlay_gets_a_dimmed_backdrop_and_an_elevated_card() {
        let mut palette_app = graphical_app();
        palette_app.input.palette.open = true;
        draw(&mut palette_app, 120, 40);
        draw(&mut palette_app, 120, 40);
        let card = palette::overlay_area(palette_app.viewport, &palette_app.input.palette).unwrap();
        assert_overlay_chrome(&palette_app, "palette", card);

        let mut settings_app = graphical_app();
        settings_app.open_settings();
        draw(&mut settings_app, 120, 40);
        draw(&mut settings_app, 120, 40);
        let card = settings_app
            .input
            .settings
            .as_ref()
            .unwrap()
            .popup_area(settings_app.viewport)
            .unwrap();
        assert_overlay_chrome(&settings_app, "settings", card);

        let mut picker_app = graphical_app();
        picker_app.input.picker.open = true;
        draw(&mut picker_app, 120, 40);
        draw(&mut picker_app, 120, 40);
        let card = skill_picker_area(&picker_app.layout, &picker_app.input.picker).unwrap();
        assert_overlay_chrome(&picker_app, "picker", card);

        let files = file_tree();
        let mut autocomplete_app = graphical_app();
        autocomplete_app.input.autocomplete = Autocomplete::new(files.path());
        type_text(&mut autocomplete_app, "@s");
        assert!(autocomplete_app.input.autocomplete.is_open());
        draw(&mut autocomplete_app, 120, 40);
        draw(&mut autocomplete_app, 120, 40);
        let card = autocomplete_app
            .input
            .autocomplete
            .popup_area(autocomplete_anchor(&autocomplete_app.layout));
        assert_overlay_chrome(&autocomplete_app, "autocomplete", card);
    }

    #[test]
    fn pixel_chrome_owns_the_outline_for_card_panels() {
        let mut app = graphical_app();
        let text = draw(&mut app, 120, 40);
        let glyph = |rect: Rect| {
            text.lines()
                .nth(rect.y as usize)
                .and_then(|line| line.chars().nth(rect.x as usize))
                .unwrap_or('?')
        };
        for (name, rect) in [
            ("main", app.layout.main),
            ("trust", app.layout.trust),
            ("composer", app.layout.composer_input),
        ] {
            assert_ne!(
                glyph(rect),
                '╭',
                "{name} keeps its cell border on top of the pixel card"
            );
        }

        // The text-only path still draws the rounded border as its outline.
        let mut plain = sample_app();
        let text = draw(&mut plain, 120, 40);
        let top_left = |rect: Rect| {
            text.lines()
                .nth(rect.y as usize)
                .and_then(|line| line.chars().nth(rect.x as usize))
                .unwrap_or('?')
        };
        assert_eq!(top_left(plain.layout.main), '╭');
        assert_eq!(top_left(plain.layout.composer_input), '╭');
    }

    #[test]
    fn text_only_terminals_never_plan_pixel_chrome() {
        let mut app = sample_app();
        draw(&mut app, 120, 40);
        draw(&mut app, 120, 40);
        assert_eq!(app.chrome().layer().placement_count(), 0);
        assert!(flush_graphics(&mut app).is_empty());
    }

    #[test]
    fn app_resolves_one_pixel_mode_per_frame_from_policy_and_capabilities() {
        let mut app = graphical_app();
        draw(&mut app, 120, 40);
        assert_eq!(app.pixel_mode(), effects::PixelMode::Active);

        app.deps.config.write().unwrap().terminal.graphics = GraphicsMode::Off;
        draw(&mut app, 120, 40);
        assert_eq!(
            app.pixel_mode(),
            effects::PixelMode::TextOnly,
            "policy off resolves text-only even on a capable terminal"
        );

        app.deps.config.write().unwrap().terminal.graphics = GraphicsMode::Auto;
        draw(&mut app, 120, 40);
        assert_eq!(
            app.pixel_mode(),
            effects::PixelMode::Active,
            "policy auto re-enables pixels without a restart"
        );

        let mut text_only = sample_app();
        draw(&mut text_only, 120, 40);
        assert_eq!(
            text_only.pixel_mode(),
            effects::PixelMode::TextOnly,
            "unusable capabilities resolve text-only even with policy auto"
        );
    }

    #[test]
    fn pixel_mode_toggle_off_deletes_placements_then_suppresses_escapes() {
        let mut app = graphical_app();
        let attachment = test_attachment(&app, "toggle-off", 80, 40);
        push_user_image(&mut app, "look", attachment);
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let caps = app.capabilities.clone();
        let mode = effects::PixelMode::resolve(GraphicsMode::Auto, &caps);
        let mut emitter = effects::Effects::new(
            Box::new(effects::RecordingSink::default()),
            caps,
            mode,
            false,
        );
        draw_frame(&mut terminal, &mut app, &mut emitter).unwrap();
        draw_frame(&mut terminal, &mut app, &mut emitter).unwrap();
        assert!(
            app.chrome().layer().placement_count() > 0,
            "chrome is placed before toggling off"
        );

        app.deps.config.write().unwrap().terminal.graphics = GraphicsMode::Off;
        let before = emitter.recording_effects().unwrap().len();
        draw_frame(&mut terminal, &mut app, &mut emitter).unwrap();
        let toggled = &emitter.recording_effects().unwrap()[before..];
        assert!(
            toggled.iter().any(|effect| matches!(
                effect,
                effects::Effect::Graphics(
                    effects::GraphicsEffect::Delete { .. }
                        | effects::GraphicsEffect::DeletePlacement { .. }
                )
            )),
            "the turn-off frame deletes existing placements: {toggled:?}"
        );
        assert_eq!(emitter.pixel_mode(), effects::PixelMode::TextOnly);

        let before = emitter.recording_effects().unwrap().len();
        draw_frame(&mut terminal, &mut app, &mut emitter).unwrap();
        let steady = &emitter.recording_effects().unwrap()[before..];
        assert!(
            steady.iter().all(|effect| !matches!(
                effect,
                effects::Effect::Graphics(_) | effects::Effect::CleanupGraphics
            )),
            "subsequent frames stay free of graphics escapes: {steady:?}"
        );
        emitter.cleanup();
        let after_cleanup = &emitter.recording_effects().unwrap()[before..];
        assert!(
            after_cleanup.iter().all(|effect| !matches!(
                effect,
                effects::Effect::Graphics(_) | effects::Effect::CleanupGraphics
            )),
            "cleanup suppresses graphics once the resolved mode is text-only: {after_cleanup:?}"
        );
    }

    #[test]
    fn graphics_off_suppresses_chrome_and_inline_pixels_on_a_capable_terminal() {
        let mut app = graphical_app();
        app.deps.config.write().unwrap().terminal.graphics = GraphicsMode::Off;
        let attachment = test_attachment(&app, "off-image", 80, 40);
        push_user_image(&mut app, "look", attachment);

        let text = draw(&mut app, 120, 40);
        draw(&mut app, 120, 40);
        assert_eq!(app.chrome().layer().placement_count(), 0);
        assert_eq!(app.inline_controller().placement_count(), 0);
        assert!(flush_graphics(&mut app).is_empty());
        assert!(text.contains("off-image.png"), "{text}");
        assert!(text.contains("80×40"), "{text}");

        // Turning graphics back on reuses the already-probed capabilities and
        // restores pixel chrome after the normal debounce, without a restart.
        app.deps.config.write().unwrap().terminal.graphics = GraphicsMode::Auto;
        draw(&mut app, 120, 40);
        draw(&mut app, 120, 40);
        assert!(
            app.chrome().layer().placement_count() > 0,
            "graphics can be re-enabled at runtime"
        );
    }

    #[test]
    fn reduced_motion_freezes_the_busy_spinner() {
        let mut app = sample_app();
        app.deps.config.write().unwrap().terminal.motion = MotionMode::Reduced;
        app.tabs[0]
            .session_mut()
            .set_cancel_for_test(Some(CancellationToken::new()));

        let first = draw(&mut app, 120, 40);
        assert!(first.contains("● working"), "{first}");
        app.spinner = 7;
        let second = draw(&mut app, 120, 40);
        assert_eq!(first, second, "reduced motion never animates the spinner");
    }

    #[test]
    fn saving_graphics_off_from_settings_takes_effect_immediately_and_persists() {
        let mut app = graphical_app();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        app.deps.config_path = Some(path.clone());

        app.handle_key(key(KeyCode::F(2), KeyModifiers::NONE));
        settings_navigate_to(&mut app, crate::tui::settings::Target::Graphics);
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));

        assert!(app.input.settings.is_none(), "{:?}", app.input.settings);
        assert_eq!(
            app.deps.config.read().unwrap().terminal.graphics,
            GraphicsMode::Off
        );
        assert_eq!(
            Config::load_from(&path).unwrap().terminal.graphics,
            GraphicsMode::Off
        );
        draw(&mut app, 120, 40);
        draw(&mut app, 120, 40);
        assert_eq!(app.chrome().layer().placement_count(), 0);
        assert!(flush_graphics(&mut app).is_empty());
    }

    #[test]
    fn inline_image_placeholder_snapshots_cover_wide_and_narrow_transcripts() {
        let mut app = sample_app();
        let attachment = Attachment {
            id: "diagram".to_string(),
            mime: "image/png".to_string(),
            bytes: 2048,
            width: 800,
            height: 400,
            path: PathBuf::from("/tmp/attachments/diagram.png"),
            origin: AttachmentOrigin::Paste,
            animated: false,
            note: None,
        };
        push_user_image(&mut app, "what is this?", attachment);

        insta::assert_snapshot!("inline_image_placeholder_120x30", draw(&mut app, 120, 30));
        insta::assert_snapshot!("inline_image_placeholder_60x24", draw(&mut app, 60, 24));
    }

    #[test]
    fn inline_image_click_opens_zoom_and_esc_restores_transcript_state() {
        let mut app = sample_app();
        let attachment = test_attachment(&app, "zoom-demo", 80, 40);
        push_user_image(&mut app, "look", attachment);
        draw(&mut app, 120, 30);
        let hitbox = app
            .transcript_hitboxes
            .iter()
            .find(|hitbox| matches!(hitbox.action, HitboxAction::ZoomImage { .. }))
            .cloned()
            .expect("inline image hitbox");
        let scroll = app.scroll;
        let selection_empty = app.selection.is_empty();
        let tab = app.active_tab;

        click_point(&mut app, hitbox.rect.x + 1, hitbox.rect.y + 1);

        assert!(app.zoom_open());
        assert_eq!(app.scroll, scroll, "zoom must not move the transcript");
        assert_eq!(app.selection.is_empty(), selection_empty);
        assert_eq!(app.active_tab, tab);

        let text = draw(&mut app, 120, 30);
        assert!(text.contains("Esc or click to close"), "{text}");

        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.zoom_open(), "Esc closes the zoom");
        assert_eq!(app.scroll, scroll);
        assert_eq!(app.active_tab, tab);
    }

    #[test]
    fn keyboard_focus_reaches_inline_images_and_enter_opens_zoom() {
        let mut app = sample_app();
        let attachment = test_attachment(&app, "zoom-keyboard", 80, 40);
        push_user_image(&mut app, "look", attachment);
        draw(&mut app, 120, 30);
        let targets = transcript_focus_targets(&app.transcript_hitboxes);
        let index = targets
            .iter()
            .position(|hitbox| matches!(hitbox.action, HitboxAction::ZoomImage { .. }))
            .expect("inline image is keyboard reachable");
        app.transcript_focus = Some(index);

        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(action, AppAction::None);
        assert!(app.zoom_open(), "Enter on the focused image opens zoom");
    }

    #[test]
    fn clicking_the_zoom_overlay_closes_it_without_selecting() {
        let mut app = sample_app();
        let attachment = test_attachment(&app, "zoom-click", 80, 40);
        push_user_image(&mut app, "look", attachment);
        draw(&mut app, 120, 30);
        app.open_zoom("zoom-click");
        draw(&mut app, 120, 30);
        assert!(app.zoom_open());

        click_point(&mut app, 60, 15);

        assert!(!app.zoom_open());
        assert!(app.selection.is_empty());
    }

    #[test]
    fn graphical_inline_images_place_once_and_clear_on_overlay_and_tab_switch() {
        let mut app = graphical_app();
        let attachment = test_attachment(&app, "inline-graphics", 80, 40);
        push_user_image(&mut app, "look", attachment);

        draw(&mut app, 120, 40);
        assert_eq!(app.inline_controller().placement_count(), 1);
        let effects = flush_graphics(&mut app);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                effects::Effect::Graphics(g) if graphics_text(&effects::Effect::Graphics(g.clone())).contains("a=t,f=100")
            )),
            "the visible image is transmitted: {effects:?}"
        );
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                effects::Effect::Graphics(g)
                    if graphics_text(&effects::Effect::Graphics(g.clone())).contains("a=p") && graphics_text(&effects::Effect::Graphics(g.clone())).contains("x=0,y=0")
            )),
            "a sliced placement is emitted: {effects:?}"
        );

        // An unchanged frame emits nothing for inline images: no retransmission.
        draw(&mut app, 120, 40);
        assert!(
            app.inline.take_effects().is_empty(),
            "cached image is reused"
        );

        // Opening an overlay removes inline placements immediately.
        app.input.palette.open = true;
        draw(&mut app, 120, 40);
        assert_eq!(app.inline_controller().placement_count(), 0);
        let effects = flush_graphics(&mut app);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                effects::Effect::Graphics(g) if graphics_text(&effects::Effect::Graphics(g.clone())).contains("a=d,d=p")
            )),
            "the placement is deleted: {effects:?}"
        );

        // A tab switch clears the controller and its cache.
        app.input.palette.open = false;
        draw(&mut app, 120, 40);
        assert_eq!(app.inline_controller().placement_count(), 1);
        app.tabs.push(AgentTab::new("sub", "subagent"));
        app.activate_tab(1);
        let effects = flush_graphics(&mut app);
        assert_eq!(app.inline_controller().placement_count(), 0);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                effects::Effect::Graphics(g) if graphics_text(&effects::Effect::Graphics(g.clone())).contains("a=d,d=i")
            )),
            "tab switch deletes the image: {effects:?}"
        );
    }

    #[test]
    fn mission_control_hides_inline_pixels_and_restores_them_when_closed() {
        let mut app = graphical_app();
        let attachment = test_attachment(&app, "mission-image", 80, 40);
        push_user_image(&mut app, "look", attachment);
        draw(&mut app, 120, 40);
        assert_eq!(app.inline_controller().placement_count(), 1);
        flush_graphics(&mut app);

        app.open_mission_control();
        draw(&mut app, 120, 40);
        assert_eq!(app.inline_controller().placement_count(), 0);
        let effects = flush_graphics(&mut app);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                effects::Effect::Graphics(g) if graphics_text(&effects::Effect::Graphics(g.clone())).contains("a=d")
            )),
            "mission control culls the inline placement: {effects:?}"
        );

        app.close_mission_control();
        draw(&mut app, 120, 40);
        assert_eq!(app.inline_controller().placement_count(), 1);
    }

    #[test]
    fn graphical_zoom_removes_inline_placements_and_restores_them_on_close() {
        let mut app = graphical_app();
        let attachment = test_attachment(&app, "zoom-graphics", 80, 40);
        push_user_image(&mut app, "look", attachment);
        draw(&mut app, 120, 40);
        assert_eq!(app.inline_controller().placement_count(), 1);
        flush_graphics(&mut app);

        app.open_zoom("zoom-graphics");
        draw(&mut app, 120, 40);
        let effects = flush_graphics(&mut app);
        assert_eq!(app.inline_controller().placement_count(), 1);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                effects::Effect::Graphics(g)
                    if graphics_text(&effects::Effect::Graphics(g.clone())).contains("a=p") && graphics_text(&effects::Effect::Graphics(g.clone())).contains("z=10")
            )),
            "zoom is drawn above text: {effects:?}"
        );

        app.close_zoom();
        draw(&mut app, 120, 40);
        let effects = flush_graphics(&mut app);
        assert_eq!(app.inline_controller().placement_count(), 1);
        assert!(
            !effects.iter().any(|effect| matches!(
                effect,
                effects::Effect::Graphics(g) if graphics_text(&effects::Effect::Graphics(g.clone())).contains("z=10")
            )),
            "zoom placement is gone: {effects:?}"
        );
    }

    #[test]
    fn text_only_terminals_show_the_placeholder_and_plan_no_inline_pixels() {
        let mut app = sample_app();
        let attachment = test_attachment(&app, "text-only-image", 80, 40);
        push_user_image(&mut app, "look", attachment);

        let text = draw(&mut app, 120, 40);
        assert!(text.contains("text-only-image.png"), "{text}");
        assert!(text.contains("PNG"), "{text}");
        assert!(text.contains("80×40"), "{text}");
        assert_eq!(app.inline_controller().placement_count(), 0);
        assert!(flush_graphics(&mut app).is_empty());
    }

    #[test]
    fn effects_cleanup_removes_every_inline_placement_on_exit_or_panic() {
        let mut app = graphical_app();
        let attachment = test_attachment(&app, "cleanup-image", 80, 40);
        push_user_image(&mut app, "look", attachment);
        draw(&mut app, 120, 40);
        assert_eq!(app.inline_controller().placement_count(), 1);

        let caps = app.capabilities.clone();
        let mode = effects::PixelMode::resolve(GraphicsMode::Auto, &caps);
        let mut emitter = effects::Effects::new(
            Box::new(effects::RecordingSink::default()),
            caps,
            mode,
            false,
        );
        app.flush_graphics(&mut emitter);
        emitter.cleanup();
        let recorded = emitter.recording_effects().unwrap();
        assert!(
            recorded
                .iter()
                .any(|effect| matches!(effect, effects::Effect::CleanupGraphics)),
            "terminal cleanup is emitted: {recorded:?}"
        );
    }

    #[test]
    fn wide_layouts_float_the_shell_on_a_horizontal_desk() {
        let full = Rect::new(0, 0, 120, 40);
        let areas = layout_with_desk(full, 2, 0, true);
        assert_eq!(areas.viewport, full, "the viewport covers the whole frame");
        let desk = Rect::new(1, 0, 118, 40);
        for (name, rect) in [
            ("top rail", areas.top_rail),
            ("main", areas.main),
            ("trust", areas.trust),
            ("composer", areas.composer_input),
            ("footer", areas.footer),
        ] {
            assert!(
                rect.x >= desk.x
                    && rect.y >= desk.y
                    && rect.right() <= desk.right()
                    && rect.bottom() <= desk.bottom(),
                "{name} {rect:?} must sit inside the desk {desk:?}"
            );
        }
        assert_eq!(areas.top_rail.x, 1);
        assert_eq!(areas.top_rail.y, 0, "the rail hugs the top edge");
        assert_eq!(areas.top_rail.width, 118);
        assert_eq!(areas.composer_input.x, 1);
        assert_eq!(areas.composer_input.width, 118);
        assert_eq!(areas.footer.bottom(), 40, "the footer hugs the bottom edge");
        assert_eq!(areas.main.x, 1, "one desk column left of the main card");
        assert_eq!(
            areas.trust.right(),
            119,
            "one desk column right of the trust card"
        );
    }

    #[test]
    fn short_narrow_and_text_only_layouts_stay_flush() {
        for (width, height, desk) in [
            (79, 24, true),
            (80, 23, true),
            (60, 20, true),
            (120, 40, false),
        ] {
            let full = Rect::new(0, 0, width, height);
            let areas = layout_with_desk(full, 2, 0, desk);
            assert_eq!(areas.viewport, full);
            assert_eq!(
                areas.top_rail,
                Rect::new(0, 0, width, 1),
                "{width}x{height} desk={desk} must stay flush"
            );
            let rail_gap = if desk { 1 } else { 0 };
            assert_eq!(areas.main.y, areas.top_rail.bottom() + rail_gap);
            assert_eq!(areas.main.x, 0);
            assert_eq!(areas.footer.width, width);
            assert_eq!(areas.footer.bottom(), height);
            if areas.trust.width > 0 {
                assert_eq!(areas.trust.right(), width);
            } else {
                assert_eq!(areas.main.width, width);
            }
        }
    }

    #[test]
    fn desk_and_flush_layouts_share_the_same_information_density() {
        let flush = layout_with_desk(Rect::new(0, 0, 120, 40), 2, 0, false);
        let desk = layout_with_desk(Rect::new(0, 0, 120, 40), 2, 0, true);
        assert_eq!(flush.top_rail.height, 1, "both modes use a one-row rail");
        assert_eq!(desk.top_rail.height, 1, "pixel chrome also uses one row");
        assert_eq!(
            desk.main.y,
            desk.top_rail.bottom() + 1,
            "pixel chrome keeps a one-row gap below the tab bar"
        );
        assert_eq!(
            flush.main.y,
            flush.top_rail.bottom(),
            "text mode keeps the body flush under the bar"
        );
        assert_eq!(
            desk.main.height,
            flush.main.height - 1,
            "only the rail gap costs a body row; the desk margin is horizontal"
        );
        assert_eq!(
            desk.trust.width, flush.trust.width,
            "the margin must not steal transcript columns at this width"
        );
        assert_eq!(desk.main.x, flush.main.x + 1, "only the origin moves");
        assert_eq!(desk.main.width, flush.main.width - 2);
    }

    #[test]
    fn layout_keeps_the_trust_rail_on_wide_terminals() {
        let areas = layout(Rect::new(0, 0, 120, 40), 2);
        assert!(areas.trust.width >= 24);
        assert!(areas.main.width >= 40);
        assert_eq!(
            areas.main.x + areas.main.width + 2,
            areas.trust.x,
            "a two-column gutter separates the main card from the rail"
        );
        assert!(
            areas.composer_input.y > areas.main.bottom(),
            "the main card ends above the composer with a gutter between"
        );
        assert_eq!(
            areas.trust.bottom(),
            areas.main.bottom(),
            "the rail and main cards share the same bottom edge over the gutter"
        );
        assert_eq!(areas.trust.height, areas.main.height);
    }

    #[test]
    fn text_mode_composer_border_lights_on_focus_and_neutralizes_in_overlays() {
        let mut app = sample_app();
        let buffer = draw_buffer(&mut app, 80, 24);
        let area = app.layout.composer_input;
        let corner = &buffer[(area.x, area.y)];
        assert_eq!(corner.symbol(), "╭");
        assert_eq!(
            corner.fg,
            theme::ACCENT_DIM,
            "the focused composer border carries the brand accent"
        );

        // Render just the composer so the overlay's own cells cannot mask the
        // border style under test.
        app.input.palette.open = true;
        let layout = app.layout;
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let mode = app.pixel_mode();
                render_composer(frame, &layout, &mut app, mode)
            })
            .unwrap();
        let corner = &terminal.backend().buffer()[(area.x, area.y)];
        assert_eq!(
            corner.fg,
            theme::BORDER,
            "an overlay owns focus, so the composer returns to neutral steel"
        );
    }

    #[test]
    fn composer_has_no_main_chip_and_input_starts_at_the_left_edge() {
        let mut app = sample_app();
        app.composer.insert_text("hello");
        let text = draw(&mut app, 80, 24);
        let input = app.layout.composer_input;
        let line = text
            .lines()
            .nth(input.y as usize + 1)
            .expect("composer first row");

        assert!(!line.contains("▸ main"), "no main chip: {line}");
        assert_eq!(
            line.chars().nth(input.x as usize + 1),
            Some('h'),
            "typed input starts at the composer's left edge: {line}"
        );
    }

    #[test]
    fn active_tab_reads_as_a_pill_with_and_without_pixel_chrome() {
        let mut text_app = sample_app();
        let buffer = draw_buffer(&mut text_app, 120, 40);
        let rail = text_app.layout.top_rail;
        for y in rail.y..rail.bottom() {
            let railed = &buffer[(rail.x + 1, y)];
            assert_eq!(
                railed.bg,
                theme::TAB_ACTIVE,
                "text mode tints the full pill (row {y})"
            );
        }
        let active_name = (rail.x..rail.right())
            .find(|x| !buffer[(*x, rail.y)].symbol().trim().is_empty())
            .expect("active tab name");
        assert_eq!(buffer[(active_name, rail.y)].fg, theme::ACCENT);

        let mut pixel_app = graphical_app();
        draw(&mut pixel_app, 120, 40);
        draw(&mut pixel_app, 120, 40);
        let buffer = draw_buffer(&mut pixel_app, 120, 40);
        let rail = pixel_app.layout.top_rail;
        for y in rail.y..rail.bottom() {
            let railed = &buffer[(rail.x + 1, y)];
            assert_ne!(
                railed.bg,
                theme::TAB_ACTIVE,
                "the Kitty pill supplies the surface, so cells stay fill-free (row {y})"
            );
        }
        let active_name = (rail.x..rail.right())
            .find(|x| !buffer[(*x, rail.y)].symbol().trim().is_empty())
            .expect("active tab name");
        assert_eq!(buffer[(active_name, rail.y)].fg, theme::ACCENT);
    }

    #[test]
    fn top_rail_is_a_single_row_of_tabs() {
        let mut app = graphical_app();
        let rail = rail_text(&mut app, 120, 40);
        let mut lines = rail.lines();
        let row = lines.next().expect("tab row");

        assert!(
            row.contains("▸ main"),
            "the active tab name owns the row: {row}"
        );
        assert!(
            !row.contains("main orchestrator"),
            "the role is not repeated on the rail: {row}"
        );
        assert!(
            row.contains("⌂ workspace"),
            "the workspace/branch chip shares the tab row: {row}"
        );
        assert!(
            row.contains("main"),
            "the chip carries the git branch: {row}"
        );
        assert!(!row.contains("gpt-5"), "no model chip: {row}");
        assert!(!row.contains("kitty-gfx"), "no renderer chip: {row}");
        assert_eq!(lines.next(), None, "there is no second rail row: {rail}");
        assert_eq!(app.layout.top_rail.height, 1);
        assert_eq!(
            app.layout.main.y,
            app.layout.top_rail.bottom() + 1,
            "a one-row gap separates the tabs from the body cards"
        );
    }

    #[test]
    fn short_terminals_keep_the_single_row_rail() {
        let areas = layout_with_chrome(Rect::new(0, 0, 120, 19), 2, 0, ShellMode::Chrome);
        assert_eq!(areas.top_rail.height, 1);
        assert_eq!(areas.main.y, areas.top_rail.bottom() + 1);

        let mut app = graphical_app();
        let rail = rail_text(&mut app, 120, 19);
        let rail_row = rail.lines().next().expect("one-row rail");
        assert!(rail_row.contains("▸ main"), "{rail_row}");
        assert!(!rail_row.contains("main orchestrator"), "{rail_row}");
        assert_eq!(app.layout.top_rail.height, 1);
    }

    /// Every top-rail glyph must be legible against the rail's own surface.
    ///
    /// The rail has a Kitty card behind it, and images at `INT32_MIN/2 < z < 0`
    /// draw above cell backgrounds but below glyphs. A foreground that only
    /// works because of a filled chip therefore collapses to dark-on-dark on a
    /// real terminal, even though `TestBackend` reports the fill. Asserting the
    /// background is the rail and the foreground contrasts with it catches that
    /// compositing blind spot.
    #[test]
    fn top_rail_text_is_readable_over_pixel_chrome() {
        let mut app = graphical_app();
        app.tabs.push(AgentTab::new("researcher", "subagent"));

        // Active tab, idle tab, and hovered idle tab all share the rail.
        for (active, hovered) in [(0, None), (1, Some(0)), (1, None)] {
            app.active_tab = active;
            app.hover_tab_index = hovered;
            app.hover_tab_rect = hovered.map(|index| {
                draw_buffer(&mut app, 120, 40);
                app.tab_hitboxes[index].0
            });
            let buffer = draw_buffer(&mut app, 120, 40);

            let rail = app.layout.top_rail;
            let mut checked = 0usize;
            for row in rail.y..rail.bottom() {
                for x in rail.x..rail.right() {
                    let cell = &buffer[(x, row)];
                    if cell.symbol().trim().is_empty() {
                        continue;
                    }
                    checked += 1;
                    assert_eq!(
                        cell.style().bg,
                        Some(theme::ELEVATED),
                        "top-rail glyph {:?} at x={x}, y={row} relies on a cell fill that pixel chrome hides",
                        cell.symbol()
                    );
                    let fg = cell.style().fg.expect("top-rail glyph has a foreground");
                    let ratio = contrast_ratio(fg, theme::ELEVATED);
                    assert!(
                        ratio >= 4.5,
                        "top-rail glyph {:?} at x={x}, y={row} has only {ratio:.2}:1 contrast against the rail",
                        cell.symbol()
                    );
                }
            }
            assert!(checked >= 20, "checked only {checked} top-rail glyphs");
        }
    }

    #[test]
    fn tabs_reclaim_the_width_the_model_chip_used_to_reserve() {
        let mut app = sample_app();
        app.tabs.push(AgentTab::new("researcher", "subagent"));
        let text = draw(&mut app, 60, 20);
        let tabs_row = text.lines().next().expect("tab row");

        // At 60 columns the second tab only fits in the space the old
        // right-side model chip reserved.
        assert!(
            tabs_row.contains("researcher"),
            "second tab uses the freed width: {tabs_row}"
        );
        let hitboxes = &app.tab_hitboxes;
        assert_eq!(hitboxes.len(), 2, "both tabs have hitboxes");
        assert!(
            hitboxes[0].0.right() <= hitboxes[1].0.x,
            "tabs must not overlap: {hitboxes:?}"
        );
        assert!(hitboxes[1].0.right() <= app.layout.top_rail.right());
    }

    #[test]
    fn the_first_frame_measures_at_the_real_width_not_a_placeholder() {
        let mut app = sample_app();
        // A single draw: the composer has never been laid out, so a stale width
        // would measure everything as one column and grab the full eight rows.
        let text = draw(&mut app, 80, 24);
        // Three wrapped rows plus the footer hint line inside the panel.
        assert_eq!(app.layout.composer_input.height, 4, "{text}");
    }

    #[test]
    fn a_line_longer_than_the_composer_wraps_instead_of_scrolling_sideways() {
        let mut app = sample_app();
        app.composer.insert_text(&"x".repeat(200));
        let text = draw(&mut app, 80, 24);

        let input = app.layout.composer_input;
        let rows: Vec<&str> = text
            .lines()
            .skip(input.y as usize + 1)
            .take(input.height as usize - 2)
            .collect();
        // Three rows of 77/77/46 characters: the panel grew to hold the wraps,
        // so nothing is cut off and nothing pans sideways.
        assert_eq!(rows.len(), 3, "wrapped rows: {rows:?}");
        assert_eq!(rows[0].chars().filter(|c| *c == 'x').count(), 77);
        assert_eq!(rows[2].chars().filter(|c| *c == 'x').count(), 46);

        // The wrapped tail is on a later row, not off the right edge.
        let cursor = app
            .composer
            .textarea()
            .rendered_cursor_position()
            .expect("cursor is visible");
        assert_eq!(cursor.y, input.y + 3, "cursor on the third row");

        // Wrapping is presentational: the submitted text has no newline.
        assert_eq!(app.composer.text(), "x".repeat(200));
        assert_eq!(app.composer.textarea().lines().len(), 1);
    }

    #[test]
    fn layout_collapses_the_trust_rail_on_narrow_terminals() {
        let areas = layout(Rect::new(0, 0, 50, 20), 2);
        assert_eq!(areas.trust.width, 0);
        assert_eq!(areas.main.width, 50);
    }

    #[test]
    fn narrow_terminals_hide_the_trust_rail_without_panicking() {
        let mut app = sample_app();
        let text = draw(&mut app, 60, 20);
        assert_eq!(app.layout.trust.width, 0);
        assert_eq!(text.lines().count(), 20);
    }

    #[test]
    fn overflowing_tabs_stop_at_the_rail_edge_with_matching_hitboxes() {
        let mut app = graphical_app();
        for index in 0..8 {
            app.tabs
                .push(AgentTab::new(format!("worker-{index}"), "subagent"));
        }
        let _ = draw(&mut app, 40, 20);
        let rail = app.layout.top_rail;

        assert_eq!(rail.height, 1, "the rail is a single row at every height");
        assert!(!app.tab_hitboxes.is_empty(), "tabs still render");
        for (rect, _) in &app.tab_hitboxes {
            assert_eq!(rect.y, rail.y);
            assert_eq!(rect.height, rail.height, "hitbox covers the full pill");
            assert!(rect.x >= rail.x);
            assert!(
                rect.right() <= rail.right(),
                "hitbox {rect:?} must not spill past the rail {rail:?}"
            );
        }
        for pair in app.tab_hitboxes.windows(2) {
            assert!(
                pair[0].0.right() <= pair[1].0.x,
                "tabs and their hitboxes must not overlap: {:?}",
                app.tab_hitboxes
            );
        }
    }

    #[test]
    fn workspace_chip_is_omitted_rather_than_truncating_many_tabs() {
        let mut app = graphical_app();
        for index in 0..6 {
            app.tabs
                .push(AgentTab::new(format!("worker-{index}"), "subagent"));
        }
        let rail = rail_text(&mut app, 60, 20);
        assert!(
            !rail.contains('⌂'),
            "the chip is omitted when the tabs need the width: {rail}"
        );
        assert!(
            rail.contains("worker-0"),
            "the tab list is not shortened to make room for a chip: {rail}"
        );
    }

    #[test]
    fn tiny_terminals_do_not_panic_and_render_something() {
        for (w, h) in [(1, 1), (10, 3), (20, 5), (40, 8)] {
            let mut app = sample_app();
            let text = draw(&mut app, w, h);
            assert_eq!(text.lines().count(), h as usize);
        }
    }

    #[test]
    fn enter_appends_a_user_message_and_clears_the_composer() {
        let mut app = sample_app();
        let _ = draw(&mut app, 100, 30);
        for ch in "list the files".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(action, AppAction::Submit("list the files".to_string()));
        assert!(app.composer.is_empty());
        let last = app.tabs[0].transcript_snapshot().blocks.last().unwrap();
        assert_eq!(last.kind, BlockKind::User);
        assert_eq!(last.body, "list the files");
    }

    #[test]
    fn slash_opens_the_picker_and_enter_completes_the_skill_name() {
        let mut app = app_with_fixture_skill();

        assert_eq!(
            app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE)),
            AppAction::None
        );
        assert!(app.input.picker.open);
        assert_eq!(app.input.picker.matches.len(), 1);

        app.handle_key(key(KeyCode::Char('d'), KeyModifiers::NONE));
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert!(!app.input.picker.open);
        assert_eq!(app.composer.text(), "/deploy ");
    }

    #[test]
    fn typing_slash_compact_through_the_picker_dispatches_manual_compaction() {
        let mut app = app_with_fixture_skill();
        app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
        assert!(app.input.picker.open);
        for ch in "compact".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(action, AppAction::Compact);
        assert!(!app.input.picker.open);
        assert!(app.composer.is_empty());
        assert!(app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .all(|block| block.kind != BlockKind::User));

        app.handle_paste("/compact");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            AppAction::Compact
        );
        assert!(app.composer.is_empty());
    }

    #[tokio::test]
    async fn compact_while_busy_surfaces_error_without_queueing_or_prompting() {
        let mut app = sample_app();
        app.tabs[0]
            .session_mut()
            .set_cancel_for_test(Some(CancellationToken::new()));
        app.handle_paste("/compact");

        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(action, AppAction::Compact);
        let (tx, _rx) = mpsc::unbounded_channel();
        assert_eq!(app.finish_command(action, &tx), AppAction::None);
        assert_eq!(app.tabs[0].transcript_snapshot().queued_count(), 0);
        assert!(app.composer.is_empty());
        assert!(app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .any(|block| block.kind == BlockKind::Error && block.body.contains("already running")));
        assert!(app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .all(|block| block.kind != BlockKind::User));
    }

    #[test]
    fn workspace_overrides_are_marked_in_the_picker() {
        let mut app = app_with_override_skill();
        app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
        let text = draw(&mut app, 120, 40);
        assert!(text.contains("override (W over U)"), "{text}");
    }

    #[test]
    fn slash_on_a_subagent_tab_is_ordinary_text() {
        let mut app = app_with_fixture_skill();
        let info = subagent_info(&app, "job-slash", "follow up");
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        app.activate_tab(1);
        // Let the follow-up land as a fresh turn rather than the busy queue.
        app.tabs[1].session_mut().set_cancel_for_test(None);

        for ch in "/deploy fix".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert!(!app.input.picker.open, "subagent tabs have no skill picker");
        assert_eq!(app.composer.text(), "/deploy fix");

        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, AppAction::Submit("/deploy fix".to_string()));
    }

    #[test]
    fn compact_on_a_subagent_tab_is_ordinary_text_even_while_busy() {
        let mut app = app_with_fixture_skill();
        let info = subagent_info(&app, "job-compact-slash", "follow up");
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        app.activate_tab(1);
        app.tabs[1].session_mut().set_cancel_for_test(None);

        for ch in "/compact".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert!(!app.input.picker.open, "subagent tabs have no skill picker");
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, AppAction::Submit("/compact".to_string()));
        assert!(app.tabs[1]
            .transcript_snapshot()
            .blocks
            .iter()
            .any(|block| block.kind == BlockKind::User && block.body == "/compact"));

        let info = subagent_info(&app, "job-compact-busy", "busy follow up");
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        app.activate_tab(2);
        app.handle_paste("/compact");
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, AppAction::None);
        assert_eq!(app.tabs[2].transcript_snapshot().queued_count(), 1);
        assert_eq!(
            app.tabs[2]
                .transcript_snapshot()
                .queued_front()
                .unwrap()
                .text,
            "/compact"
        );
    }

    #[test]
    fn picker_tab_does_not_override_compact_navigation_but_enter_does() {
        let mut app = app_with_fixture_skill();
        app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
        for ch in "compact".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let tab = app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_ne!(tab, AppAction::Compact);
        assert_ne!(app.composer.text(), "");

        let mut app = app_with_fixture_skill();
        app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
        for ch in "compact".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let enter = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(enter, AppAction::Compact);
        assert!(!app.input.picker.open);
    }

    #[test]
    fn switching_away_from_main_closes_an_open_picker() {
        let mut app = app_with_fixture_skill();
        app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
        assert!(app.input.picker.open);

        let info = subagent_info(&app, "job-switch", "other");
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        app.activate_tab(1);
        assert!(!app.input.picker.open);
    }

    #[tokio::test]
    async fn ctl_skill_invocations_update_the_trust_rail() {
        let mut deps = fixed_deps();
        let (tx, rx) = mpsc::unbounded_channel();
        deps.skill_invocations = Some(rx);
        let mut app = App::new(deps);
        let mut rx = app.deps.skill_invocations.take();

        let session_id = app.tabs[0]
            .transcript_snapshot()
            .telemetry()
            .session_id
            .to_string();
        tx.send(SkillInvocation {
            session_id,
            name: "deploy".to_string(),
            source: "workspace".to_string(),
        })
        .unwrap();
        let invocation = next_skill_invocation(&mut rx).await.expect("event");
        app.note_skill_for_session(&invocation.session_id, invocation.name, &invocation.source);

        assert_eq!(
            app.active_trust().telemetry.skills,
            vec![("deploy".to_string(), 'W')]
        );
    }

    struct SummaryOnlyProvider {
        requests: Mutex<Vec<ProviderRequest>>,
    }

    #[async_trait::async_trait]
    impl Provider for SummaryOnlyProvider {
        fn name(&self) -> &str {
            "summary-only"
        }

        fn context_window(&self) -> usize {
            200_000
        }

        async fn stream(
            &self,
            request: ProviderRequest,
            tx: mpsc::Sender<anyhow::Result<StreamEvent>>,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request);
            let _ = tx
                .send(Ok(StreamEvent::TextDelta(
                    "## Task state\nContinue the long task.".to_string(),
                )))
                .await;
            let _ = tx
                .send(Ok(StreamEvent::Usage(crate::provider::Usage {
                    input_tokens: 12,
                    output_tokens: 3,
                    cached_tokens: None,
                })))
                .await;
            let _ = tx.send(Ok(StreamEvent::Done)).await;
            Ok(())
        }
    }

    fn large_context_block(lines: usize) -> String {
        "alpha beta gamma delta epsilon zeta eta theta iota kappa\n".repeat(lines)
    }

    #[tokio::test]
    async fn slash_compact_command_renders_notice_and_trust_usage() {
        let provider = Arc::new(SummaryOnlyProvider {
            requests: Mutex::new(Vec::new()),
        });
        let mut deps = fixed_deps();
        let factory_provider = provider.clone();
        deps.provider_factory =
            Arc::new(move |_, _| Ok(factory_provider.clone() as Arc<dyn Provider>));
        let mut app = App::new(deps);
        app.ensure_runtime(0);
        let runtime = app.tabs[0]
            .transcript_snapshot()
            .runtime()
            .cloned()
            .unwrap();
        runtime.inject_user_message(format!("old {}", large_context_block(1200)));
        runtime.inject_user_message(format!("recent {}", large_context_block(600)));

        app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
        for ch in "compact".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, AppAction::Compact);
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert_eq!(app.finish_command(action, &tx), AppAction::None);

        let mut saw_done = false;
        while !saw_done {
            let (id, event) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("compaction event timed out")
                .expect("event stream closed");
            saw_done = matches!(event, AgentEvent::Done);
            app.apply_agent_event(id, event);
        }

        let blocks = &app.tabs[0].transcript_snapshot().blocks;
        assert!(blocks.iter().any(|block| block.kind == BlockKind::Notice
            && block.body.starts_with("last-resort compaction: ")));
        assert!(blocks.iter().all(|block| block.kind != BlockKind::User));
        let telemetry = app.active_trust().telemetry;
        assert_eq!(telemetry.tokens_in, 12);
        assert_eq!(telemetry.tokens_out, 3);
        assert_eq!(telemetry.context_used, 0);
        assert_eq!(telemetry.turns_used, 0);
        assert_eq!(app.tabs[0].transcript_snapshot().queued_count(), 0);
    }

    #[tokio::test]
    async fn ctl_compact_request_runs_guarded_path_and_replies_after_done() {
        let provider = Arc::new(SummaryOnlyProvider {
            requests: Mutex::new(Vec::new()),
        });
        let mut deps = fixed_deps();
        let factory_provider = provider.clone();
        deps.provider_factory =
            Arc::new(move |_, _| Ok(factory_provider.clone() as Arc<dyn Provider>));
        let mut app = App::new(deps);
        app.ensure_runtime(0);
        let runtime = app.tabs[0]
            .transcript_snapshot()
            .runtime()
            .cloned()
            .unwrap();
        runtime.inject_user_message(format!("old {}", large_context_block(1200)));
        runtime.inject_user_message(format!("recent {}", large_context_block(600)));
        let session_id = app.tabs[0]
            .transcript_snapshot()
            .telemetry()
            .session_id
            .clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (reply_tx, mut reply_rx) = oneshot::channel();

        app.handle_compact_request(
            crate::ctl::CompactRequest {
                session_id,
                reply: reply_tx,
            },
            &tx,
        );

        let mut saw_done = false;
        while !saw_done {
            let (id, event) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("compaction event timed out")
                .expect("event stream closed");
            saw_done = matches!(event, AgentEvent::Done);
            app.apply_agent_event(id, event);
        }
        let notice = tokio::time::timeout(Duration::from_secs(5), &mut reply_rx)
            .await
            .expect("ctl reply timed out")
            .unwrap()
            .unwrap();
        assert!(notice.starts_with("last-resort compaction: "), "{notice}");
        let history = runtime.history();
        assert!(history[0]
            .content
            .starts_with(crate::compaction::SUMMARY_PREFIX.as_str()));
        assert!(history
            .iter()
            .any(|message| message.content.starts_with("recent ")));
        assert!(!history
            .iter()
            .any(|message| message.content.starts_with("old ")));
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
        assert!(provider.requests.lock().unwrap()[0].tools.is_empty());
        let blocks = &app.tabs[0].transcript_snapshot().blocks;
        assert!(blocks.iter().any(|block| block.kind == BlockKind::Notice
            && block.body.starts_with("last-resort compaction: ")));
        let telemetry = app.tabs[0].transcript_snapshot().telemetry();
        assert_eq!(telemetry.tokens_in, 12);
        assert_eq!(telemetry.tokens_out, 3);
        assert_eq!(telemetry.turns_used, 0);
        assert_eq!(app.tabs[0].transcript_snapshot().queued_count(), 0);
        let transcript = std::fs::read_to_string(app.deps.session.transcript_path()).unwrap();
        assert!(
            transcript.contains("\"type\":\"context_compacted\""),
            "{transcript}"
        );
    }

    #[tokio::test]
    async fn ctl_compact_request_failure_and_busy_reply_method_errors() {
        let provider = Arc::new(SummaryOnlyProvider {
            requests: Mutex::new(Vec::new()),
        });
        let mut deps = fixed_deps();
        let factory_provider = provider.clone();
        deps.provider_factory =
            Arc::new(move |_, _| Ok(factory_provider.clone() as Arc<dyn Provider>));
        let mut app = App::new(deps);
        app.ensure_runtime(0);
        let runtime = app.tabs[0]
            .transcript_snapshot()
            .runtime()
            .cloned()
            .unwrap();
        runtime.inject_user_message("too short to compact".to_string());
        let before = runtime.history();
        let session_id = app.tabs[0]
            .transcript_snapshot()
            .telemetry()
            .session_id
            .clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (reply_tx, mut reply_rx) = oneshot::channel();
        app.handle_compact_request(
            crate::ctl::CompactRequest {
                session_id: session_id.clone(),
                reply: reply_tx,
            },
            &tx,
        );
        let mut saw_done = false;
        while !saw_done {
            let (id, event) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("compaction event timed out")
                .expect("event stream closed");
            saw_done = matches!(event, AgentEvent::Done);
            app.apply_agent_event(id, event);
        }
        let error = tokio::time::timeout(Duration::from_secs(5), &mut reply_rx)
            .await
            .expect("ctl reply timed out")
            .unwrap()
            .unwrap_err();
        assert!(error.contains("no safe compaction cut point"), "{error}");
        assert_eq!(runtime.history(), before);
        assert!(provider.requests.lock().unwrap().is_empty());
        let errors: Vec<String> = app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .filter(|block| block.kind == BlockKind::Error)
            .map(|block| block.body.clone())
            .collect();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0], error, "single clean failure diagnostic");

        app.tabs[0]
            .session_mut()
            .set_cancel_for_test(Some(CancellationToken::new()));
        let (reply_tx, mut reply_rx) = oneshot::channel();
        app.handle_compact_request(
            crate::ctl::CompactRequest {
                session_id,
                reply: reply_tx,
            },
            &tx,
        );
        let busy = tokio::time::timeout(Duration::from_secs(5), &mut reply_rx)
            .await
            .expect("busy ctl reply timed out")
            .unwrap()
            .unwrap_err();
        assert!(busy.contains("already running"), "{busy}");
        assert!(!busy.contains("compaction failed:"), "{busy}");
        assert!(busy.starts_with("cannot compact:"), "{busy}");
        assert_eq!(runtime.history(), before);
        let errors: Vec<String> = app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .filter(|block| block.kind == BlockKind::Error)
            .map(|block| block.body.clone())
            .collect();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert_eq!(
            errors[1], busy,
            "busy render and ctl reply stay one message"
        );
        assert_eq!(app.status.as_ref().unwrap().text, busy);
    }

    #[tokio::test]
    async fn compaction_done_does_not_drain_a_queued_message_or_count_as_a_turn() {
        let provider = Arc::new(SummaryOnlyProvider {
            requests: Mutex::new(Vec::new()),
        });
        let mut deps = fixed_deps();
        let factory_provider = provider.clone();
        deps.provider_factory =
            Arc::new(move |_, _| Ok(factory_provider.clone() as Arc<dyn Provider>));
        let mut app = App::new(deps);
        app.ensure_runtime(0);
        let runtime = app.tabs[0]
            .transcript_snapshot()
            .runtime()
            .cloned()
            .unwrap();
        runtime.inject_user_message(format!("old {}", large_context_block(1200)));
        runtime.inject_user_message(format!("recent {}", large_context_block(600)));
        app.tabs[0]
            .session_mut()
            .queue_message(QueuedMessage::text("queued follow-up"));

        app.handle_paste("/compact");
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, AppAction::Compact);
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert_eq!(app.finish_command(action, &tx), AppAction::None);
        assert!(app.tabs[0].is_busy());
        assert_eq!(app.tabs[0].transcript_snapshot().status, TabStatus::Running);

        let mut saw_done = false;
        while !saw_done {
            let (id, event) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("compaction event timed out")
                .expect("event stream closed");
            saw_done = matches!(event, AgentEvent::Done);
            app.apply_agent_event(id, event);
        }

        assert!(!app.tabs[0].is_busy());
        assert_eq!(app.tabs[0].transcript_snapshot().status, TabStatus::Idle);
        assert_eq!(app.tabs[0].transcript_snapshot().queued_count(), 1);
        assert!(app.pending_dispatches.is_empty());
        assert!(
            app.tabs[0]
                .transcript_snapshot()
                .blocks
                .iter()
                .all(|block| block.kind != BlockKind::User
                    || !block.body.contains("queued follow-up"))
        );
        let telemetry = app.tabs[0].transcript_snapshot().telemetry();
        assert_eq!(telemetry.tokens_in, 12);
        assert_eq!(telemetry.tokens_out, 3);
        assert_eq!(telemetry.turns_used, 0);
        assert_eq!(telemetry.elapsed, None);
        assert_eq!(telemetry.context_used, 0);
    }

    #[tokio::test]
    async fn compact_request_routes_to_subagent_tab_and_done_does_not_auto_close() {
        let provider = Arc::new(SummaryOnlyProvider {
            requests: Mutex::new(Vec::new()),
        });
        let mut deps = fixed_deps();
        let factory_provider = provider.clone();
        deps.provider_factory =
            Arc::new(move |_, _| Ok(factory_provider.clone() as Arc<dyn Provider>));
        let mut app = App::new(deps);
        let info = subagent_info(&app, "job-compact-subagent", "compact worker");
        let session_id = info.session_id.clone();
        let runtime = info.runtime.clone();
        runtime.inject_user_message(format!("old {}", large_context_block(1200)));
        runtime.inject_user_message(format!("recent {}", large_context_block(600)));
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        let tab_id = app.tabs[1].id;
        app.apply_agent_event(tab_id, AgentEvent::Done);
        app.apply_subagent_event(SubagentUiEvent::Finished {
            id: "job-compact-subagent".to_string(),
            state: crate::subagent::JobState::Done,
        });
        assert!(app.tabs[1].transcript_snapshot().job_finished());
        set_auto_close(&mut app, AutoCloseMode::Successful);
        app.activate_tab(0);

        let (tx, mut rx) = mpsc::unbounded_channel();
        let (reply_tx, mut reply_rx) = oneshot::channel();
        app.handle_compact_request(
            crate::ctl::CompactRequest {
                session_id,
                reply: reply_tx,
            },
            &tx,
        );
        assert!(app.tabs[1].is_busy());

        let mut saw_done = false;
        while !saw_done {
            let (id, event) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("compaction event timed out")
                .expect("event stream closed");
            assert_eq!(id, tab_id, "subagent compaction events stay on its tab");
            saw_done = matches!(event, AgentEvent::Done);
            app.apply_agent_event(id, event);
        }
        let notice = tokio::time::timeout(Duration::from_secs(5), &mut reply_rx)
            .await
            .expect("ctl compact reply timed out")
            .unwrap()
            .unwrap();
        assert!(
            notice.starts_with(crate::working_context::COMPACTION_NOTICE_PREFIX),
            "{notice}"
        );
        assert_eq!(
            app.tab_index(tab_id),
            Some(1),
            "compaction Done must not trigger auto-close"
        );
        assert!(!app.tabs[1].is_busy());
        assert_eq!(app.tabs[1].transcript_snapshot().status, TabStatus::Done);
        assert!(app.tabs[1]
            .transcript_snapshot()
            .blocks
            .iter()
            .any(|block| block.kind == BlockKind::Notice && block.body == notice));
        assert!(app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .all(|block| block.kind != BlockKind::Notice));
        assert!(runtime
            .history()
            .iter()
            .any(|message| message.content.starts_with("recent ")));
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
    }

    struct CancelWaitProvider;

    #[async_trait::async_trait]
    impl Provider for CancelWaitProvider {
        fn name(&self) -> &str {
            "cancel-wait"
        }

        fn context_window(&self) -> usize {
            200_000
        }

        async fn stream(
            &self,
            _request: ProviderRequest,
            _tx: mpsc::Sender<anyhow::Result<StreamEvent>>,
            cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            cancel.cancelled().await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn closing_a_tab_with_pending_ctl_compact_reply_fails_the_reply_once() {
        let provider = Arc::new(CancelWaitProvider);
        let mut deps = fixed_deps();
        let factory_provider = provider.clone();
        deps.provider_factory =
            Arc::new(move |_, _| Ok(factory_provider.clone() as Arc<dyn Provider>));
        let mut app = App::new(deps);
        let info = subagent_info(&app, "job-compact-close", "close worker");
        let session_id = info.session_id.clone();
        let runtime = info.runtime.clone();
        runtime.inject_user_message(format!("old {}", large_context_block(1200)));
        runtime.inject_user_message(format!("recent {}", large_context_block(600)));
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        let tab_id = app.tabs[1].id;
        app.apply_agent_event(tab_id, AgentEvent::Done);
        app.apply_subagent_event(SubagentUiEvent::Finished {
            id: "job-compact-close".to_string(),
            state: crate::subagent::JobState::Done,
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let (reply_tx, mut reply_rx) = oneshot::channel();
        app.handle_compact_request(
            crate::ctl::CompactRequest {
                session_id,
                reply: reply_tx,
            },
            &tx,
        );
        assert!(app.tabs[1].is_busy());
        app.close_tab(tab_id);
        assert!(app.closing_tabs.contains(&tab_id));

        let mut saw_done = false;
        while !saw_done {
            let (id, event) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("compaction event timed out")
                .expect("event stream closed");
            saw_done = matches!(event, AgentEvent::Done);
            app.apply_agent_event(id, event);
        }
        let error = tokio::time::timeout(Duration::from_secs(5), &mut reply_rx)
            .await
            .expect("ctl compact reply timed out")
            .unwrap()
            .unwrap_err();
        assert!(error.contains("compaction interrupted"), "{error}");
        assert_eq!(app.tab_index(tab_id), None);
        assert!(app.closing_tabs.is_empty());
        assert_eq!(app.tabs.len(), 1);
    }

    #[test]
    fn remove_tab_fails_a_pending_ctl_compact_reply() {
        let mut app = sample_app();
        let info = subagent_info(&app, "job-compact-remove", "remove worker");
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        let tab_id = app.tabs[1].id;
        let (reply_tx, mut reply_rx) = oneshot::channel();
        app.compact_replies.insert(
            tab_id,
            PendingCompactReply {
                reply: reply_tx,
                notice: None,
                error: None,
            },
        );

        app.remove_tab(tab_id).unwrap();

        let error = reply_rx
            .try_recv()
            .expect("reply sent on removal")
            .unwrap_err();
        assert_eq!(error, "agent tab closed before compaction finished");
    }

    #[test]
    fn unknown_slash_error_keeps_the_typed_text_and_sends_nothing() {
        let mut app = app_with_fixture_skill();

        app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
        for ch in "zzz".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(action, AppAction::None);
        assert!(!app.input.picker.open);
        assert_eq!(app.composer.text(), "/zzz");
        assert!(app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .any(|block| block.kind == BlockKind::Error
                && block.body.contains("unknown skill: /zzz")));
        assert!(app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .all(|block| block.kind != BlockKind::User));
    }

    #[test]
    fn slash_with_trailing_text_builds_an_invocation() {
        let mut app = app_with_fixture_skill();
        app.handle_paste("/deploy fix staging");

        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        let AppAction::InvokeSkill { skill, args } = action else {
            panic!("expected an invocation, got {action:?}");
        };
        assert_eq!(skill.name, "deploy");
        assert_eq!(args, "fix staging");
        assert!(app.composer.is_empty());
    }

    #[tokio::test]
    async fn invocation_records_the_event_injects_the_body_and_starts_a_turn() {
        let mut app = app_with_fixture_skill();
        let (tx, _rx) = mpsc::unbounded_channel();
        app.handle_paste("/deploy fix staging");
        let AppAction::InvokeSkill { skill, args } =
            app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE))
        else {
            panic!("expected an invocation");
        };

        app.invoke_skill(skill, args, &tx).unwrap();

        let transcript = std::fs::read_to_string(app.deps.session.transcript_path()).unwrap();
        assert!(
            transcript.contains("\"type\":\"skill_invoked\""),
            "{transcript}"
        );
        assert!(transcript.contains("\"name\":\"deploy\""), "{transcript}");
        assert!(
            transcript.contains("\"source\":\"workspace\""),
            "{transcript}"
        );
        assert_eq!(
            app.active_trust().telemetry.skills,
            vec![("deploy".to_string(), 'W')]
        );

        let blocks = &app.tabs[0].transcript_snapshot().blocks;
        assert!(blocks.iter().any(|block| block.kind == BlockKind::Skill
            && block.body.contains("Deploy the app to staging")
            && block.body.contains("workspace")));
        assert!(blocks
            .iter()
            .any(|block| block.kind == BlockKind::User && block.body == "fix staging"));

        let history = app.tabs[0]
            .transcript_snapshot()
            .runtime()
            .as_ref()
            .unwrap()
            .history();
        assert_eq!(history[0].role, crate::provider::Role::User);
        assert!(history[0].content.contains("initial context message"));
        assert!(history[0]
            .content
            .contains("deploy — Deploy the app to staging"));
        assert_eq!(history[1].role, crate::provider::Role::User);
        assert_eq!(
            history[1].content,
            app.resolve_skill("deploy").unwrap().activation_payload()
        );
        assert!(history[1]
            .content
            .starts_with("<brokk-skill>\nname: deploy\n"));
        assert!(history[1].content.contains("Run scripts/deploy.sh"));

        let event: serde_json::Value =
            serde_json::from_str(transcript.lines().next().unwrap()).unwrap();
        assert_eq!(event["bytes"], history[1].content.len() as u64);
    }

    #[tokio::test]
    async fn a_repeated_slash_activation_injects_the_short_note_and_still_records_it() {
        let mut app = app_with_fixture_skill();
        let skill = app.resolve_skill("deploy").unwrap();
        let payload = skill.activation_payload();
        let note = skill.already_active_note();
        let (tx, mut rx) = mpsc::unbounded_channel();

        app.invoke_skill(skill.clone(), String::new(), &tx).unwrap();
        while let Some((_, event)) = rx.recv().await {
            if matches!(event, AgentEvent::Done) {
                break;
            }
        }
        app.invoke_skill(skill, String::new(), &tx).unwrap();
        while let Some((_, event)) = rx.recv().await {
            if matches!(event, AgentEvent::Done) {
                break;
            }
        }

        let history = app.tabs[0]
            .transcript_snapshot()
            .runtime()
            .as_ref()
            .unwrap()
            .history();
        assert_eq!(
            history
                .iter()
                .filter(|message| message.content == payload)
                .count(),
            1,
            "the full body is injected only once"
        );
        assert!(
            history.iter().any(|message| message.content == note),
            "the repeated activation injects the short note: {history:?}"
        );

        let transcript = std::fs::read_to_string(app.deps.session.transcript_path()).unwrap();
        let events: Vec<serde_json::Value> = transcript
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .filter(|event: &serde_json::Value| event["type"] == "skill_invoked")
            .collect();
        assert_eq!(
            events.len(),
            2,
            "both activations are recorded: {transcript}"
        );
        assert_eq!(events[0]["bytes"], payload.len() as u64);
        assert_eq!(events[1]["bytes"], note.len() as u64);
    }

    #[test]
    fn parse_skill_command_splits_name_and_trailing_arguments() {
        assert_eq!(
            parse_skill_command("/deploy fix staging"),
            Some(("deploy", "fix staging"))
        );
        assert_eq!(parse_skill_command("/deploy"), Some(("deploy", "")));
        assert_eq!(parse_skill_command("deploy"), None);
        assert_eq!(parse_skill_command("/"), None);
        assert_eq!(parse_skill_command("/ deploy"), None);
    }

    #[test]
    fn ctrl_c_quits() {
        let mut app = sample_app();
        let action = app.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(action, AppAction::Quit);
        assert!(app.quit);
    }

    #[test]
    fn ctrl_k_opens_the_palette_and_esc_dismisses_it() {
        let mut app = sample_app();

        let action = app.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(action, AppAction::None);
        assert!(app.input.palette.open);
        assert_eq!(app.input.palette.matches.len(), 14);
        assert!(app.composer.is_empty());

        let action = app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(action, AppAction::None);
        assert!(!app.input.palette.open);
    }

    #[test]
    fn palette_keeps_every_key_away_from_the_composer_and_pickers() {
        let mut app = sample_app();
        app.composer.insert_text("draft stays put");

        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        type_text(&mut app, "/next tab settings zzz");
        app.handle_paste("pasted text");
        assert_eq!(app.composer.text(), "draft stays put");
        assert!(!app.input.picker.open, "the `/` picker must not open");
        assert!(!app.input.autocomplete.is_open());
        assert!(app.input.palette.open);

        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.composer.text(), "draft stays put");
    }

    #[test]
    fn paste_is_consumed_by_every_modal_surface() {
        // Settings: paste never leaks into the composer behind the pane.
        let mut app = sample_app();
        app.handle_key(key(KeyCode::F(2), KeyModifiers::NONE));
        assert!(app.input.settings.is_some());
        app.handle_paste("pasted behind settings");
        assert!(app.composer.is_empty(), "settings owns paste");

        // Mission control: same modal ownership.
        let mut app = sample_app();
        app.handle_key(key(KeyCode::F(3), KeyModifiers::NONE));
        assert!(app.input.mission.open);
        app.handle_paste("pasted behind mission control");
        assert!(app.composer.is_empty(), "mission control owns paste");

        // The `/` skill picker: filter text must not receive pasted text either.
        let mut app = app_with_fixture_skill();
        app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
        assert!(app.input.picker.open);
        app.handle_paste("pasted behind picker");
        assert!(app.composer.is_empty(), "skill picker owns paste");
        assert_eq!(
            app.input.picker.query, "",
            "picker filter text is untouched"
        );
    }

    fn assert_modal_surface_owns_input(app: &mut App, surface: &str) {
        app.composer.insert_text("draft");
        app.handle_key(key(KeyCode::Char('z'), KeyModifiers::NONE));
        app.handle_paste("pasted text");
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: 10,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            app.composer.text(),
            "draft",
            "{surface} must keep keys and paste away from the composer"
        );
        assert!(
            app.selection.is_empty(),
            "{surface} must consume pointer presses"
        );
    }

    #[test]
    fn every_modal_surface_owns_key_mouse_and_paste_input() {
        let mut app = sample_app();
        app.open_settings();
        assert_modal_surface_owns_input(&mut app, "settings");

        let mut app = sample_app();
        app.open_mission_control();
        assert_modal_surface_owns_input(&mut app, "mission control");

        let mut app = sample_app();
        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert!(app.input.palette.open);
        assert_modal_surface_owns_input(&mut app, "palette");

        let mut app = app_with_fixture_skill();
        app.open_skill_picker();
        assert!(app.input.picker.open);
        assert_modal_surface_owns_input(&mut app, "skill picker");
    }

    #[test]
    fn input_owner_interface_owns_modal_dispatch_without_a_shell() {
        use crate::tui::input::{Command, InputContext, InputOwner};

        let mut input = InputOwner::new(Autocomplete::new(PathBuf::from(".")));
        let ctx = InputContext::default();

        // Modal transitions and dispatch decisions live on the owner and
        // return commands; the shell's dispatcher applies them.
        input.open_palette();
        assert!(input.palette.open);
        assert_eq!(input.handle_paste("ignored"), Command::None);
        assert_eq!(
            input.handle_mouse(mouse_down(1, 1), &InputContext::pointer(None)),
            Some(Command::None)
        );
        assert_eq!(
            input.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &ctx),
            Some(Command::ClosePalette)
        );
        input.palette.close();

        input.open_settings(&Config::default());
        assert!(input.settings.is_some());
        assert_eq!(
            input.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &ctx),
            Some(Command::CloseSettings)
        );

        input.settings = None;
        input.open_mission_control(2, 0);
        assert!(input.mission.open);
        let first = AgentTab::new("first", "role").id;
        let second = AgentTab::new("second", "role").id;
        let tabs = [first, second];
        let ctx = InputContext::keys(&tabs);
        assert_eq!(
            input.handle_key(key(KeyCode::Down, KeyModifiers::NONE), &ctx),
            Some(Command::MissionMove(1))
        );
        assert_eq!(
            input.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &ctx),
            Some(Command::MissionCard(first))
        );
        input.mission.selected = 1;
        assert_eq!(
            input.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &ctx),
            Some(Command::MissionCard(second))
        );

        input.picker.open = true;
        assert_eq!(input.handle_paste("ignored"), Command::None);

        let mut idle = InputOwner::new(Autocomplete::new(PathBuf::from(".")));
        assert_eq!(
            idle.handle_paste("hello"),
            Command::PasteText("hello".to_string())
        );
    }

    #[test]
    fn modal_owner_decision_covers_autocomplete_and_zoom() {
        use crate::tui::input::{InputKind, InputSurface};

        let dir = file_tree();
        let mut app = autocomplete_app(dir.path());
        type_text(&mut app, "@s");
        assert!(app.input.autocomplete.is_open());
        assert_eq!(
            app.input.modal_owner(InputKind::Key),
            Some(InputSurface::Autocomplete)
        );
        assert_eq!(app.input.modal_owner(InputKind::Mouse), None);
        assert_eq!(app.input.modal_owner(InputKind::Paste), None);

        let mut app = sample_app();
        let attachment = test_attachment(&app, "zoom-owner", 80, 40);
        app.input.zoom = Some(ZoomImage::new(attachment));
        assert_eq!(
            app.input.modal_owner(InputKind::Key),
            Some(InputSurface::Zoom)
        );
        assert_eq!(
            app.input.modal_owner(InputKind::Mouse),
            Some(InputSurface::Zoom)
        );
        assert_eq!(app.input.modal_owner(InputKind::Paste), None);
    }

    #[test]
    fn skill_picker_does_not_own_mouse_so_mission_and_zoom_keep_baseline_priority() {
        use crate::tui::input::{InputKind, InputSurface};

        // Skill picker + zoom: zoom still owns the pointer click, and the
        // picker stays open because it is not modal for the mouse.
        let mut app = sample_app();
        let attachment = test_attachment(&app, "picker-zoom-overlap", 80, 40);
        app.input.picker.open = true;
        app.input.zoom = Some(ZoomImage::new(attachment));
        assert_eq!(
            app.input.modal_owner(InputKind::Key),
            Some(InputSurface::SkillPicker)
        );
        assert_eq!(
            app.input.modal_owner(InputKind::Mouse),
            Some(InputSurface::Zoom)
        );
        assert_eq!(
            app.input.modal_owner(InputKind::Paste),
            Some(InputSurface::SkillPicker)
        );
        assert_eq!(app.handle_mouse(mouse_down(40, 10)), AppAction::None);
        assert!(!app.zoom_open(), "zoom click still closes the zoom overlay");
        assert!(app.input.picker.open, "the picker never owns mouse input");

        // Skill picker + mission control: mission still owns card clicks.
        let mut app = sample_app();
        let mut worker = AgentTab::new("worker", "subagent");
        worker.session_mut().set_status(TabStatus::Done);
        app.tabs.push(worker);
        app.input.picker.open = true;
        app.open_mission_control();
        assert!(app.input.mission.open);
        assert!(app.input.picker.open);
        assert_eq!(
            app.input.modal_owner(InputKind::Mouse),
            Some(InputSurface::MissionControl)
        );
        let _ = draw(&mut app, 120, 40);
        let rect = app.mission_card_rects[1].0;
        app.handle_mouse(mouse_down(rect.x + 1, rect.y + 1));
        assert_eq!(app.active_tab, 1, "mission card click still activates");
        assert!(!app.input.mission.open);
    }

    #[test]
    fn input_owner_owns_zoom_key_dispatch() {
        use crate::tui::input::{Command, InputContext, InputKind, InputOwner, InputSurface};

        let app = sample_app();
        let attachment = test_attachment(&app, "zoom-key-owner", 80, 40);
        let mut input = InputOwner::new(Autocomplete::new(PathBuf::from(".")));
        input.zoom = Some(ZoomImage::new(attachment));
        assert_eq!(input.modal_owner(InputKind::Key), Some(InputSurface::Zoom));

        let ctx = InputContext::default();
        assert_eq!(
            input.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &ctx),
            Some(Command::CloseZoom)
        );
        assert_eq!(
            input.handle_key(key(KeyCode::Char('a'), KeyModifiers::NONE), &ctx),
            None,
            "non-Esc keys pass through the zoom input owner"
        );

        let hover_ctx = InputContext {
            hover_pending: true,
            ..InputContext::default()
        };
        assert_eq!(
            input.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &hover_ctx),
            Some(Command::DismissHoverTab)
        );
        let focus_ctx = InputContext {
            transcript_focus: true,
            ..InputContext::default()
        };
        assert_eq!(
            input.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &focus_ctx),
            Some(Command::ClearTranscriptFocus)
        );
    }

    #[test]
    fn zoom_key_routing_preserves_composer_input_and_escape_precedence() {
        let mut app = sample_app();
        let attachment = test_attachment(&app, "zoom-key-behavior", 80, 40);
        app.input.zoom = Some(ZoomImage::new(attachment));

        assert_eq!(
            app.handle_key(key(KeyCode::Char('a'), KeyModifiers::NONE)),
            AppAction::None
        );
        assert_eq!(app.composer.text(), "a");
        assert!(app.zoom_open(), "typing does not dismiss zoom");

        app.hover_tab_index = Some(0);
        app.hover_tab_rect = Some(Rect::new(0, 0, 2, 1));
        assert_eq!(
            app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE)),
            AppAction::None
        );
        assert!(app.hover_tab_index.is_none());
        assert!(
            app.zoom_open(),
            "Esc dismisses hover before the zoom overlay"
        );

        assert_eq!(
            app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE)),
            AppAction::None
        );
        assert!(!app.zoom_open(), "Esc closes zoom through the input owner");
    }

    #[test]
    fn inline_input_mutations_are_commands_applied_without_terminal_effects() {
        use crate::tui::input::Command;

        let mut app = sample_app();
        app.hover_tab_index = Some(0);
        app.hover_tab_rect = Some(Rect::new(0, 0, 2, 1));
        assert_eq!(
            app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE)),
            Command::None
        );
        assert_eq!(app.hover_tab_index, None);
        assert_eq!(app.hover_tab_rect, None);

        let _ = draw(&mut app, 120, 40);
        app.transcript_focus = Some(0);
        assert_eq!(
            app.apply_command(Command::ClearTranscriptFocus),
            Command::None
        );
        assert_eq!(app.transcript_focus, None);

        let rect = app.tab_hitboxes[0].0;
        assert_eq!(
            app.handle_mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: rect.x,
                row: rect.y,
                modifiers: KeyModifiers::NONE,
            }),
            Command::None
        );
        assert!(app.hover_hitbox.is_some());
        assert_eq!(app.hover_tab_index, Some(0));

        assert_eq!(app.apply_command(Command::DismissHoverTab), Command::None);
        assert_eq!(app.hover_tab_index, None);
        app.tabs[0]
            .session_mut()
            .push_block(BlockKind::Assistant, "```rust\nlet x = 1;\n```".to_string());
        let _ = draw(&mut app, 120, 40);
        assert_eq!(
            app.apply_command(Command::MoveTranscriptFocus(1)),
            Command::None
        );
        assert!(app.transcript_focus.is_some());
        assert_eq!(
            app.apply_command(Command::ClearTranscriptFocus),
            Command::None
        );
        assert_eq!(app.transcript_focus, None);
        assert_eq!(
            app.apply_command(Command::CycleTrustCopyFocus),
            Command::None
        );
        assert!(app.trust_copy_focus.is_some());

        // Selection and pending hitbox state also dispatch through commands.
        app.selection.clear();
        app.pending_hitbox = None;
        let position = crate::tui::selection::Position::new(2, 3);
        assert_eq!(
            app.apply_command(Command::SelectionStart {
                position: Some(position),
                pending: None,
            }),
            Command::None
        );
        assert!(app.selection.dragging);
        assert_eq!(app.apply_command(Command::SelectionFinish), Command::None);
        assert!(!app.selection.dragging);
        assert_eq!(
            app.apply_command(Command::ClearPendingHitbox),
            Command::None
        );
        assert!(app.pending_hitbox.is_none());

        // Composer typing goes through the composer command and syncs the
        // autocomplete without any terminal side effect.
        let dir = file_tree();
        let mut app = autocomplete_app(dir.path());
        type_text(&mut app, "@s");
        assert!(app.input.autocomplete.is_open());
        let before = app.input.autocomplete.selected_index();
        assert_eq!(
            app.handle_key(key(KeyCode::Down, KeyModifiers::NONE)),
            Command::None
        );
        assert_ne!(app.input.autocomplete.selected_index(), before);
    }

    #[test]
    fn input_owner_exposes_frame_overlay_and_composer_predicates() {
        use crate::tui::input::InputOwner;

        let mut input = InputOwner::new(Autocomplete::new(PathBuf::from(".")));
        assert!(!input.overlay_open());
        assert!(input.composer_focused());
        input.palette.open();
        assert!(input.overlay_open());
        assert!(!input.composer_focused());
        input.palette.close();

        // Zoom is an input overlay rendered on the shell, not a frame overlay.
        input.zoom = Some(ZoomImage::new(test_attachment_for_owner()));
        assert!(input
            .modal_owner(crate::tui::input::InputKind::Mouse)
            .is_some());
        assert!(!input.overlay_open());
        assert!(input.composer_focused());
    }

    fn test_attachment_for_owner() -> Attachment {
        let app = sample_app();
        test_attachment(&app, "owner-predicate", 10, 10)
    }

    fn mouse_down(column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn modal_priority_for_keys_and_mouse_is_unchanged_when_surfaces_overlap() {
        use crate::tui::input::{InputKind, InputSurface};
        let mut app = sample_app();
        app.input.palette.open();
        app.open_settings();
        assert_eq!(
            app.input.modal_owner(InputKind::Key),
            Some(InputSurface::Settings)
        );
        assert_eq!(
            app.input.modal_owner(InputKind::Mouse),
            Some(InputSurface::CommandPalette)
        );
        assert_eq!(
            app.input.modal_owner(InputKind::Paste),
            Some(InputSurface::Settings)
        );
    }

    #[test]
    fn ctrl_k_does_not_open_over_settings_or_the_skill_picker() {
        let mut app = sample_app();
        app.handle_key(key(KeyCode::F(2), KeyModifiers::NONE));
        assert!(app.input.settings.is_some());
        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert!(!app.input.palette.open, "settings keeps input ownership");
        assert!(app.input.settings.is_some());
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

        let mut app = app_with_fixture_skill();
        app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
        assert!(app.input.picker.open);
        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert!(!app.input.palette.open, "the picker keeps input ownership");
        assert!(app.input.picker.open);
    }

    #[test]
    fn palette_enter_switches_tabs_like_the_shortcut() {
        let mut app = sample_app();
        app.tabs.push(AgentTab::new("researcher", "subagent"));
        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        type_text(&mut app, "next tab");

        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(action, AppAction::None);
        assert!(!app.input.palette.open);
        assert_eq!(app.active_tab, 1);
        assert_eq!(app.active().transcript_snapshot().name, "researcher");
    }

    #[test]
    fn palette_copy_session_id_runs_the_same_copy_as_the_shortcut() {
        let mut app = sample_app();
        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        type_text(&mut app, "copy session id");

        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(
            action,
            AppAction::Copy(
                app.tabs[0]
                    .transcript_snapshot()
                    .telemetry()
                    .session_id
                    .to_string()
            )
        );
        assert_eq!(
            app.trust_copy_focus,
            Some(crate::tui::trust_panel::CopyField::SessionGuid)
        );
    }

    #[test]
    fn palette_copy_transcript_returns_the_visible_plain_rows() {
        let mut app = sample_app();
        let _ = draw(&mut app, 120, 40);
        let expected = app.rendered_rows.join("\n");
        assert!(!expected.is_empty());

        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        type_text(&mut app, "copy transcript");
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(action, AppAction::Copy(expected));
        assert!(!app.input.palette.open);
    }

    #[test]
    fn palette_quit_and_settings_dispatch() {
        let mut app = sample_app();
        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        type_text(&mut app, "quit");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            AppAction::Quit
        );
        assert!(app.quit);

        let mut app = sample_app();
        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        type_text(&mut app, "settings");
        assert_eq!(
            app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            AppAction::None
        );
        assert!(app.input.settings.is_some());
        assert!(!app.input.palette.open);
    }

    #[test]
    fn palette_scroll_actions_match_the_page_keys() {
        let mut app = sample_app();
        let _ = draw(&mut app, 100, 24);
        app.tabs[0].session_mut().push_block(
            BlockKind::Tool,
            (0..60)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let _ = draw(&mut app, 100, 24);

        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        type_text(&mut app, "scroll to top");
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.scroll, 0);
        assert!(!app.is_following_tail());

        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        type_text(&mut app, "scroll to bottom");
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.is_following_tail());
    }

    #[test]
    fn direct_shortcuts_and_palette_actions_share_one_dispatch_path() {
        // Tab navigation.
        let mut direct = sample_app();
        direct.tabs.push(AgentTab::new("sub", "subagent"));
        direct.handle_key(key(KeyCode::Tab, KeyModifiers::CONTROL));
        let mut via_palette = sample_app();
        via_palette.tabs.push(AgentTab::new("sub", "subagent"));
        via_palette.apply_command(AppAction::NextTab);
        assert_eq!(direct.active_tab, via_palette.active_tab);
        assert_eq!(direct.active_tab, 1);

        // Scroll top.
        let mut direct = sample_app();
        direct.scroll = 5;
        direct.follow_tail = false;
        direct.handle_key(key(KeyCode::Home, KeyModifiers::NONE));
        let mut via_palette = sample_app();
        via_palette.scroll = 5;
        via_palette.follow_tail = false;
        via_palette.apply_command(AppAction::ScrollTop);
        assert_eq!(direct.scroll, via_palette.scroll);
        assert_eq!(direct.is_following_tail(), via_palette.is_following_tail());

        // Quit.
        let mut direct = sample_app();
        let direct_action = direct.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let mut via_palette = sample_app();
        let palette_action = via_palette.apply_command(AppAction::Quit);
        assert_eq!(direct_action, AppAction::Quit);
        assert_eq!(direct_action, palette_action);
        assert!(direct.quit && via_palette.quit);

        // Trust copy (Ctrl+Y vs the palette's session GUID entry).
        let mut direct = sample_app();
        direct.trust_copy_focus = Some(trust_panel::CopyField::SessionGuid);
        let direct_action = direct.handle_key(key(KeyCode::Char('y'), KeyModifiers::CONTROL));
        let mut via_palette = sample_app();
        let palette_action = via_palette.apply_command(AppAction::CopySessionId);
        assert_eq!(direct_action, palette_action);
        assert_eq!(direct.trust_copy_focus, via_palette.trust_copy_focus);
    }

    #[test]
    fn one_command_seam_applies_keyboard_palette_and_hitbox_intents() {
        use crate::tui::input::Command;

        // Navigation intent, whether built by a key, a palette entry, or a
        // hitbox, applies through the same command dispatcher.
        let mut app = sample_app();
        app.tabs.push(AgentTab::new("researcher", "subagent"));
        assert_eq!(app.apply_command(Command::NextTab), Command::None);
        assert_eq!(app.active_tab, 1);

        let mut via_key = sample_app();
        via_key.tabs.push(AgentTab::new("researcher", "subagent"));
        assert_eq!(
            via_key.handle_key(key(KeyCode::Tab, KeyModifiers::CONTROL)),
            Command::None
        );
        assert_eq!(via_key.active_tab, 1);

        // A transcript hitbox activation produces the same command outcome
        // as the keyboard shortcut for the same intent.
        let mut via_hitbox = sample_app();
        let target = AgentTab::new("worker", "subagent");
        let id = target.id;
        via_hitbox.tabs.push(target);
        let hit = Hitbox {
            rect: ratatui::layout::Rect::new(0, 0, 2, 1),
            action: HitboxAction::ActivateTab(id),
            priority: PRIORITY_CONTROL,
            z: 1,
        };
        assert_eq!(via_hitbox.activate_hitbox(&hit), Command::None);
        assert_eq!(via_hitbox.active_tab, 1);

        // Quit is an app-state mutation plus a terminal side-effect outcome.
        let mut quitting = sample_app();
        assert_eq!(quitting.apply_command(Command::Quit), Command::Quit);
        assert!(quitting.quit);
    }

    #[test]
    fn ctrl_v_requests_a_kitty_clipboard_read_without_breaking_text_paste() {
        let mut app = sample_app();
        let action = app.handle_key(key(KeyCode::Char('v'), KeyModifiers::CONTROL));
        let AppAction::ReadClipboard { mime_types } = action else {
            panic!("Ctrl+V must request clipboard data, got {action:?}");
        };
        assert!(
            mime_types.iter().any(|mime| mime == "image/png"),
            "{mime_types:?}"
        );

        // Ordinary bracketed text paste still inserts text.
        app.handle_paste("hello from the clipboard");
        assert_eq!(app.composer.text(), "hello from the clipboard");
    }

    #[test]
    fn footer_advertises_the_command_palette_at_every_width_band() {
        for (width, height, hint) in [
            (180, 50, "Ctrl+K commands"),
            (120, 40, "^K commands"),
            (80, 24, "^K"),
            (60, 20, "^K"),
        ] {
            let mut app = sample_app();
            let text = draw(&mut app, width, height);
            let footer = app.layout.footer;
            let row = text
                .lines()
                .nth(footer.y as usize)
                .unwrap_or_else(|| panic!("footer row at {width}x{height}"));
            assert!(row.contains(hint), "{width}x{height}: {row}");
        }
    }

    #[test]
    fn footer_shows_close_tab_hint_only_for_subagent_tabs() {
        let mut main = sample_app();
        let main_text = draw(&mut main, 120, 40);
        assert!(!main_text.contains("Ctrl+W close"), "{main_text}");

        let mut worker = sample_app();
        let worker_id = spawn_finished_worker(&mut worker, "footer-worker", "worker");
        worker.activate_tab_id(worker_id);
        worker.status = None;
        for (width, hint) in [
            (180, "Ctrl+W close tab"),
            (120, "Ctrl+W close tab"),
            (80, "^W close"),
        ] {
            let text = draw(&mut worker, width, 40);
            assert!(text.contains(hint), "{width} columns: {text}");
        }
    }

    #[test]
    fn palette_overlay_renders_with_chrome_disabled() {
        let mut app = sample_app();
        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        type_text(&mut app, "copy");

        let text = draw(&mut app, 80, 24);

        assert!(text.contains("commands"), "{text}");
        assert!(text.contains("Copy transcript"), "{text}");
        assert!(text.contains("Session"), "{text}");
        assert!(!text.contains("Next tab"), "filtered: {text}");
    }

    #[test]
    fn tab_click_hitboxes_switch_the_active_tab() {
        let mut app = sample_app();
        let mut tab = AgentTab::new("researcher", "subagent");
        tab.session_mut()
            .push_block(BlockKind::Notice, "looking around".to_string());
        app.tabs.push(tab);
        let _ = draw(&mut app, 120, 40);

        let target = app.tab_hitboxes[1].0;
        let mouse = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: target.x + 1,
            row: target.y,
            modifiers: KeyModifiers::NONE,
        };
        let action = app.handle_mouse(mouse);

        assert_eq!(action, AppAction::None);
        assert_eq!(app.active_tab, 1);
        assert_eq!(app.active().transcript_snapshot().name, "researcher");
    }

    #[test]
    fn clicking_a_tab_pill_selects_it() {
        let mut app = graphical_app();
        app.tabs.push(AgentTab::new("researcher", "subagent"));
        let _ = draw(&mut app, 120, 40);

        let target = app.tab_hitboxes[1].0;
        assert_eq!(target.height, 1, "the hitbox covers the pill row");
        let mouse = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: target.x + 1,
            row: target.y,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(mouse);

        assert_eq!(app.active_tab, 1);
        assert_eq!(app.active().transcript_snapshot().name, "researcher");
    }

    #[test]
    fn tab_status_markers_stay_visible_on_the_rail() {
        let mut app = graphical_app();
        let mut tab = AgentTab::new("researcher", "subagent");
        tab.session_mut().set_status(TabStatus::Running);
        app.tabs.push(tab);
        let buffer = draw_buffer(&mut app, 120, 40);

        let rail = app.layout.top_rail;
        let marker = (rail.x..rail.right())
            .find(|x| buffer[(*x, rail.y)].symbol() == "●")
            .expect("running marker is rendered on the rail row");
        assert_eq!(
            buffer[(marker, rail.y)].fg,
            theme::ACCENT,
            "the status marker keeps its semantic colour"
        );
    }

    #[test]
    fn drag_select_copies_the_rendered_rows() {
        let mut app = sample_app();
        let _ = draw(&mut app, 120, 40);
        let inner = app.layout.main_inner;
        let target_row = inner.y + 1;
        let start = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: inner.x,
            row: target_row,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(start);
        let drag = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: inner.x + 8,
            row: target_row,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(drag);
        let up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: inner.x + 8,
            row: target_row,
            modifiers: KeyModifiers::NONE,
        };

        let action = app.handle_mouse(up);

        let AppAction::Copy(text) = action else {
            panic!("expected a copy action, got {action:?}");
        };
        let expected: String = app.rendered_rows[1].chars().take(8).collect();
        assert_eq!(text, expected);
        assert!(app.status.as_ref().unwrap().text.contains("copied"));
    }

    /// The drag-selection highlight must survive pixel chrome.
    ///
    /// Kitty draws the shell's negative-z backdrop above cell backgrounds but
    /// below glyphs, so a background-only selection is invisible on a
    /// graphical terminal. With chrome on, the selected glyphs must carry the
    /// accent in the foreground and paint no accent fill of their own.
    #[test]
    fn drag_selection_is_legible_over_pixel_chrome() {
        let mut app = graphical_app();
        let _ = draw(&mut app, 120, 40);
        let inner = app.layout.main_inner;
        let target_index = app
            .rendered_rows
            .iter()
            .position(|row| !row.trim().is_empty())
            .expect("a non-empty transcript row");
        let target_row = inner.y + (target_index - app.scroll) as u16;

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: inner.x,
            row: target_row,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: inner.right().saturating_sub(1),
            row: target_row,
            modifiers: KeyModifiers::NONE,
        });
        let buffer = draw_buffer(&mut app, 120, 40);

        let mut checked = 0usize;
        for x in inner.x..inner.right() {
            let cell = &buffer[(x, target_row)];
            if cell.symbol().trim().is_empty() {
                continue;
            }
            checked += 1;
            assert_eq!(
                cell.style().fg,
                Some(theme::ACCENT),
                "selected glyph {:?} at x={x} lost its visible highlight",
                cell.symbol()
            );
            assert_ne!(
                cell.style().bg,
                Some(theme::ACCENT),
                "selected glyph {:?} at x={x} relies on a fill that pixel chrome hides",
                cell.symbol()
            );
        }
        assert!(checked > 0, "the drag selected no glyphs to inspect");
    }

    #[test]
    fn drag_select_beats_transcript_hitbox_activation() {
        let mut app = sample_app();
        app.tabs.push(AgentTab::new("researcher", "subagent"));
        let _ = draw(&mut app, 120, 40);
        let inner = app.layout.main_inner;
        let target_row = inner.y + 1;
        let second = app.tabs[1].id;
        app.interaction.push(Hitbox {
            rect: Rect::new(inner.x, target_row, 20, 1),
            action: HitboxAction::ActivateTab(second),
            priority: PRIORITY_TRANSCRIPT,
            z: 0,
        });

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: inner.x,
            row: target_row,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: inner.x + 8,
            row: target_row,
            modifiers: KeyModifiers::NONE,
        });
        let action = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: inner.x + 8,
            row: target_row,
            modifiers: KeyModifiers::NONE,
        });

        let AppAction::Copy(text) = action else {
            panic!("a drag must copy, got {action:?}");
        };
        let expected: String = app.rendered_rows[1].chars().take(8).collect();
        assert_eq!(text, expected);
        assert_eq!(app.active_tab, 0, "the hitbox must not activate on a drag");
    }

    #[test]
    fn hover_never_starts_a_selection() {
        let mut app = sample_app();
        let _ = draw(&mut app, 120, 40);
        let inner = app.layout.main_inner;

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: inner.x + 3,
            row: inner.y + 1,
            modifiers: KeyModifiers::NONE,
        });
        let action = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: inner.x + 3,
            row: inner.y + 1,
            modifiers: KeyModifiers::NONE,
        });

        assert_eq!(action, AppAction::None);
        assert_eq!(app.selection, Selection::default());
    }

    #[test]
    fn hovering_a_tab_shows_role_and_state_tooltip_and_never_mutates_the_transcript() {
        let mut app = sample_app();
        let mut tab = AgentTab::new("researcher", "subagent");
        tab.session_mut().set_status(TabStatus::Running);
        tab.session_mut()
            .push_block(BlockKind::Notice, "looking around".to_string());
        app.tabs.push(tab);
        let _ = draw(&mut app, 120, 40);
        let revision = app.tabs[0].transcript_snapshot().revision;
        let target = app.tab_hitboxes[1].0;

        let action = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: target.x + 1,
            row: target.y,
            modifiers: KeyModifiers::NONE,
        });

        assert_eq!(action, AppAction::None);
        assert_eq!(app.hover_tab_index, Some(1));
        assert_eq!(app.selection, Selection::default());
        assert_eq!(
            app.tabs[0].transcript_snapshot().revision,
            revision,
            "hover must not mutate rows"
        );

        let text = draw(&mut app, 120, 40);
        assert!(text.contains("researcher · subagent · running"), "{text}");
        let tooltip_row = text
            .lines()
            .position(|line| line.contains("researcher · subagent · running"))
            .expect("tooltip line");
        assert!(
            tooltip_row as u16 >= app.layout.top_rail.bottom(),
            "the tooltip anchors below the pill, not on top of it"
        );

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.hover_tab_index, None);
        let text = draw(&mut app, 120, 40);
        assert!(!text.contains("researcher · subagent · running"), "{text}");

        // Hover again, then Esc dismisses the tooltip without starting a turn.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: target.x + 1,
            row: target.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE)),
            AppAction::None
        );
        assert_eq!(app.hover_tab_index, None);
    }

    fn link_app(markdown: &str) -> App {
        component_app(markdown)
    }

    fn link_hitbox(app: &App) -> Hitbox {
        app.transcript_hitboxes
            .iter()
            .find(|hitbox| matches!(hitbox.action, HitboxAction::OpenLink(_)))
            .cloned()
            .expect("open-link hitbox")
    }

    fn move_to(app: &mut App, hit: &Hitbox) {
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: hit.rect.x,
            row: hit.rect.y,
            modifiers: KeyModifiers::NONE,
        });
    }

    #[test]
    fn hovering_a_link_tracks_it_without_selection_and_shapes_the_pointer_when_supported() {
        let mut app = link_app("Read [the docs](https://example.com) now.");
        let _ = draw(&mut app, 100, 30);
        let hit = link_hitbox(&app);

        move_to(&mut app, &hit);
        assert_eq!(
            app.hover_hitbox.as_ref().map(|h| &h.action),
            Some(&hit.action)
        );
        assert_eq!(app.selection, Selection::default());

        let caps = effects::Capabilities {
            pointer_shapes: true,
            ..effects::Capabilities::default()
        };
        let mut supported = effects::Effects::new(
            Box::new(effects::RecordingSink::default()),
            caps,
            effects::PixelMode::TextOnly,
            true,
        );
        app.sync_pointer(&mut supported);
        let recorded = supported.recording_effects().unwrap().to_vec();
        assert!(
            recorded.contains(&effects::Effect::SetPointerShape(PointerShape::Pointer)),
            "{recorded:?}"
        );

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        app.sync_pointer(&mut supported);
        let recorded = supported.recording_effects().unwrap().to_vec();
        assert_eq!(
            recorded.last(),
            Some(&effects::Effect::SetPointerShape(PointerShape::Default)),
            "{recorded:?}"
        );
    }

    #[test]
    fn pointer_shapes_are_never_emitted_when_the_terminal_lacks_support() {
        let mut app = link_app("Read [the docs](https://example.com) now.");
        let _ = draw(&mut app, 100, 30);
        let hit = link_hitbox(&app);
        move_to(&mut app, &hit);

        let mut unsupported = effects::Effects::new(
            Box::new(effects::RecordingSink::default()),
            effects::Capabilities::text_only(),
            effects::PixelMode::TextOnly,
            true,
        );
        app.sync_pointer(&mut unsupported);
        assert!(
            unsupported
                .recording_effects()
                .unwrap()
                .iter()
                .all(|effect| !matches!(effect, effects::Effect::SetPointerShape(_))),
            "text-only terminal must not receive pointer shapes"
        );
    }

    #[test]
    fn clicking_a_safe_url_or_local_file_returns_an_open_link_action() {
        let mut app = link_app("Read [the docs](https://example.com/docs) now.");
        let _ = draw(&mut app, 100, 30);
        let hit = link_hitbox(&app);
        assert_eq!(
            click(&mut app, &hit),
            AppAction::OpenLink(LinkTarget::Url("https://example.com/docs".into()))
        );

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.md");
        std::fs::write(&file, b"notes").unwrap();
        let path = file.to_string_lossy().into_owned();
        let mut app = link_app(&format!("Read [notes]({path}) now."));
        let _ = draw(&mut app, 100, 30);
        let hit = link_hitbox(&app);
        assert_eq!(
            click(&mut app, &hit),
            AppAction::OpenLink(LinkTarget::File(file))
        );
    }

    #[test]
    fn unsafe_links_never_become_clickable_or_openable() {
        let mut app = link_app("[bad](javascript:alert(1)) [worse](data:text/html,x)");
        let _ = draw(&mut app, 100, 30);
        assert!(
            app.transcript_hitboxes
                .iter()
                .all(|hitbox| !matches!(hitbox.action, HitboxAction::OpenLink(_))),
            "unsafe schemes must be ignored: {:?}",
            app.transcript_hitboxes
        );
    }

    #[test]
    fn keyboard_focus_traverses_transcript_controls_and_enter_matches_a_click() {
        let mut app = link_app("Read [the docs](https://example.com) now.");
        let _ = draw(&mut app, 100, 30);

        assert_eq!(
            app.handle_key(key(KeyCode::Right, KeyModifiers::ALT)),
            AppAction::None
        );
        let focused = app.focused_transcript_hitbox().expect("focused link");
        assert_eq!(focused.action, link_hitbox(&app).action);
        assert_eq!(
            app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            AppAction::OpenLink(LinkTarget::Url("https://example.com".into()))
        );

        // Ordinary typing still reaches the composer while focus is active.
        type_text(&mut app, "hello");
        assert_eq!(app.composer.text(), "hello");

        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.transcript_focus, None);
    }

    #[test]
    fn drag_selection_still_wins_over_a_hovered_link() {
        let mut app = link_app("Read [the docs](https://example.com) now.");
        let _ = draw(&mut app, 100, 30);
        let hit = link_hitbox(&app);
        move_to(&mut app, &hit);
        assert!(matches!(
            app.hover_hitbox.as_ref().map(|h| &h.action),
            Some(HitboxAction::OpenLink(_))
        ));

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.rect.x,
            row: hit.rect.y,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: hit.rect.x + 4,
            row: hit.rect.y,
            modifiers: KeyModifiers::NONE,
        });
        let action = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: hit.rect.x + 4,
            row: hit.rect.y,
            modifiers: KeyModifiers::NONE,
        });

        let AppAction::Copy(text) = action else {
            panic!("a drag over a link must copy, got {action:?}");
        };
        assert!(!text.is_empty());
    }

    struct RecordingOpener {
        targets: std::sync::Mutex<Vec<String>>,
    }

    impl RecordingOpener {
        fn new() -> Self {
            Self {
                targets: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn targets(&self) -> Vec<String> {
            self.targets.lock().unwrap().clone()
        }
    }

    impl crate::ctl::methods::Opener for RecordingOpener {
        fn open(&self, target: &str) -> io::Result<()> {
            self.targets.lock().unwrap().push(target.to_string());
            Ok(())
        }
    }

    #[test]
    fn link_opening_validates_without_spawning_a_real_opener() {
        let opener = RecordingOpener::new();
        let opened =
            open_link_target_with(&opener, &LinkTarget::Url("https://example.com/docs".into()))
                .unwrap();
        assert_eq!(opened, "https://example.com/docs");
        assert_eq!(opener.targets(), vec!["https://example.com/docs"]);

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.md");
        std::fs::write(&file, b"notes").unwrap();
        open_link_target_with(&opener, &LinkTarget::File(file.clone())).unwrap();
        assert_eq!(
            opener.targets().last(),
            Some(&file.to_string_lossy().into_owned())
        );

        let targets_before = opener.targets().len();
        assert!(
            open_link_target_with(&opener, &LinkTarget::Url("javascript:alert(1)".into())).is_err()
        );
        assert!(open_link_target_with(
            &opener,
            &LinkTarget::File(PathBuf::from("/definitely/not/here"))
        )
        .is_err());
        assert_eq!(opener.targets().len(), targets_before);
    }

    #[test]
    fn copying_every_visible_row_matches_the_rendered_plain_rows() {
        let mut app = sample_app();
        let _ = draw(&mut app, 120, 40);
        let inner = app.layout.main_inner;
        let last_row = inner.y + inner.height.saturating_sub(1);

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: inner.x,
            row: inner.y,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: inner.right().saturating_sub(1),
            row: last_row,
            modifiers: KeyModifiers::NONE,
        });
        let action = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: inner.right().saturating_sub(1),
            row: last_row,
            modifiers: KeyModifiers::NONE,
        });

        let AppAction::Copy(text) = action else {
            panic!("expected a copy action, got {action:?}");
        };
        assert_eq!(text, app.rendered_rows.join("\n"));
    }

    /// One mouse-wheel event at a screen position.
    fn wheel(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// The wheel moves the transcript [`WHEEL_SCROLL_ROWS`] rows per notch
    /// wherever the pointer lands, reaches past an open overlay, and touches
    /// neither selection nor the pointer state the drag-copy path owns.
    #[test]
    fn a_wheel_scrolls_the_transcript_wherever_the_pointer_lands() {
        let mut app = sample_app();
        let _ = draw(&mut app, 100, 24);
        for block in 0..10 {
            app.tabs[0].session_mut().push_block(
                BlockKind::Tool,
                (0..60)
                    .map(|i| format!("line {block}-{i}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        let _ = draw(&mut app, 100, 24);
        let inner = app.layout.main_inner;
        let centre = (inner.x + inner.width / 2, inner.y + inner.height / 2);

        // New content pins the view to the tail, like the page-key test.
        assert!(
            app.is_following_tail(),
            "new content keeps the view at the tail"
        );

        let before = app.scroll;
        app.handle_mouse(wheel(MouseEventKind::ScrollUp, centre.0, centre.1));
        let scrolled = app.scroll;
        assert_eq!(
            scrolled,
            before - WHEEL_SCROLL_ROWS as usize,
            "one notch moves exactly one wheel step"
        );
        assert!(
            !app.is_following_tail(),
            "a wheel away from the tail detaches the view"
        );

        // Back to the tail, which re-attaches following.
        app.handle_mouse(wheel(MouseEventKind::ScrollDown, centre.0, centre.1));
        assert!(
            app.is_following_tail(),
            "a wheel to the tail re-follows the newest rows"
        );

        // The wheel stays clamped at the first and last rows like the page
        // keys do.
        app.handle_key(key(KeyCode::Home, KeyModifiers::NONE));
        app.handle_mouse(wheel(MouseEventKind::ScrollUp, centre.0, centre.1));
        assert_eq!(
            app.scroll, 0,
            "the wheel stays clamped at the first row, like PgUp"
        );
        app.handle_mouse(wheel(MouseEventKind::ScrollDown, centre.0, centre.1));
        assert!(
            app.scroll > 0,
            "a notch from the top leaves the first row: {}",
            app.scroll
        );
        let end = app.max_scroll;
        app.handle_key(key(KeyCode::End, KeyModifiers::NONE));
        app.handle_mouse(wheel(MouseEventKind::ScrollDown, centre.0, centre.1));
        assert_eq!(
            app.scroll, end,
            "the wheel stays clamped at the last row, like PgDn"
        );

        // With an overlay open, the wheel still scrolls instead of being swallowed
        // by the modal card, and it still selects nothing behind it.
        app.input.palette.open = true;
        for (column, row) in [
            (centre.0, centre.1),
            (inner.x, inner.y),
            (
                inner.right().saturating_sub(1),
                inner.bottom().saturating_sub(1),
            ),
            (app.layout.top_rail.x + 1, app.layout.top_rail.y),
            (app.viewport.width.saturating_sub(1), 0),
        ] {
            let before = app.scroll;
            app.handle_mouse(wheel(MouseEventKind::ScrollUp, column, row));
            let scrolled = app.scroll;
            assert!(
                scrolled < before || before == 0,
                "a notch at {column},{row} scrolls up: {before} -> {scrolled}"
            );
            assert_eq!(
                app.selection.clone(),
                Selection::default(),
                "the wheel never selects text at {column},{row}"
            );
        }

        app.input.palette.open = false;
        // Scrolling is never selection, and a notch never changes the pointer
        // state the drag-copy path owns.
        assert!(
            !app.selection.dragging,
            "the wheel never starts a drag selection"
        );
        assert!(
            app.pending_hitbox.is_none(),
            "the wheel never arms a transcript control"
        );
    }

    #[test]
    fn page_keys_scroll_the_transcript() {
        let mut app = sample_app();
        let _ = draw(&mut app, 100, 24);
        app.tabs[0].session_mut().push_block(
            BlockKind::Tool,
            (0..60)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let _ = draw(&mut app, 100, 24);
        assert!(
            app.is_following_tail(),
            "new content keeps the view at the tail"
        );
        assert!(app.scroll > 0);

        app.handle_key(key(KeyCode::PageDown, KeyModifiers::NONE));
        assert!(app.scroll > 0);
        let scrolled = app.scroll;
        app.handle_key(key(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(app.scroll, 0);
        app.handle_key(key(KeyCode::End, KeyModifiers::NONE));
        let _ = draw(&mut app, 100, 24);
        assert!(app.scroll >= scrolled);
    }

    #[test]
    fn wrap_text_splits_at_words_and_overlong_words() {
        assert_eq!(wrap_text("hello world", 7), vec!["hello", "world"]);
        assert_eq!(wrap_text("abcdef", 3), vec!["abc", "def"]);
        assert_eq!(wrap_text("", 10), vec![""]);
    }

    fn tool_outcome() -> crate::bash::BashOutcome {
        crate::bash::BashOutcome {
            exit_code: Some(0),
            signal: None,
            output: "exit code: 0\n\nhello\n".to_string(),
            inline: true,
            path: Some(PathBuf::from("/tmp/session/output/0.log")),
            bytes: 6,
            lines: 1,
            truncated: false,
            timed_out: false,
            interrupted: false,
            elapsed: Duration::ZERO,
        }
    }

    fn tool_outcome_with_lines(count: usize, exit_code: i32) -> crate::bash::BashOutcome {
        let lines: Vec<String> = (0..count).map(|i| format!("output line {i}")).collect();
        crate::bash::BashOutcome {
            exit_code: Some(exit_code),
            signal: None,
            output: format!("exit code: {exit_code}\n\n{}\n", lines.join("\n")),
            inline: true,
            path: Some(PathBuf::from("/tmp/session/output/0.log")),
            bytes: lines.join("\n").len() as u64,
            lines: count as u64,
            truncated: false,
            timed_out: false,
            interrupted: false,
            elapsed: Duration::ZERO,
        }
    }

    fn tool_card_app(card: ToolCard) -> App {
        let mut app = sample_app();
        let tab = &mut app.tabs[0];
        tab.session_mut().clear_transcript();
        tab.session_mut().push_tool_card(card, String::new());
        app
    }

    /// A completed card with pinned timing and `count` output lines.
    fn completed_tool_card(call_id: &str, command: &str, count: usize, exit_code: i32) -> ToolCard {
        let mut card =
            ToolCard::new(call_id, command, 120).with_fixed_elapsed(Duration::from_millis(2500));
        card.finish(tool_outcome_with_lines(count, exit_code));
        card
    }

    fn click(app: &mut App, hit: &Hitbox) -> AppAction {
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.rect.x,
            row: hit.rect.y,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: hit.rect.x,
            row: hit.rect.y,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn tool_card_expansion_survives_streaming_tab_switch_and_resize() {
        let mut card =
            ToolCard::new("call-1", "seq 30", 120).with_fixed_elapsed(Duration::from_millis(1200));
        card.finish(tool_outcome_with_lines(30, 0));
        let mut app = tool_card_app(card);
        let _ = draw(&mut app, 120, 40);

        let expand = app
            .transcript_hitboxes
            .iter()
            .find(|hitbox| matches!(hitbox.action, HitboxAction::Expand { .. }))
            .cloned()
            .expect("expand hitbox");
        assert_eq!(click(&mut app, &expand), AppAction::None);
        assert!(app.tabs[0].transcript_snapshot().is_expanded("call-1"));

        let text = draw(&mut app, 120, 40);
        assert!(text.contains("output line 15"), "{text}");

        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::TextDelta("more text".to_string()),
        );
        let text = draw(&mut app, 120, 40);
        assert!(text.contains("output line 15"), "streaming reset expansion");

        let _ = draw(&mut app, 80, 24);
        assert!(
            app.tabs[0].transcript_snapshot().is_expanded("call-1"),
            "resize reset expansion"
        );

        let mut other = AgentTab::new("other", "role");
        other
            .session_mut()
            .push_block(BlockKind::Notice, "other tab".to_string());
        app.tabs.push(other);
        app.activate_tab(1);
        let _ = draw(&mut app, 100, 30);
        app.activate_tab(0);
        let text = draw(&mut app, 100, 30);
        assert!(
            text.contains("output line 15"),
            "tab switch reset expansion"
        );
    }

    #[test]
    fn clicking_quiet_tool_row_expands_it_and_collapse_returns_to_the_row() {
        let mut card = ToolCard::new("call-quiet", "rg --files src", 120)
            .with_fixed_elapsed(Duration::from_millis(300));
        card.finish(tool_outcome_with_lines(3, 0));
        let mut app = tool_card_app(card);

        let text = draw(&mut app, 120, 30);
        assert!(
            text.contains("⌘ rg --files src · ✓ 0.3s · 3 lines"),
            "{text}"
        );
        assert!(!text.contains("$ rg --files src"), "{text}");

        let expand = app
            .transcript_hitboxes
            .iter()
            .find(|hitbox| {
                hitbox.action
                    == HitboxAction::Expand {
                        key: "call-quiet".into(),
                    }
            })
            .cloned()
            .expect("quiet row expand hitbox");
        let inner = app.layout.main_inner;
        assert_eq!(expand.rect.x, inner.x, "the hitbox starts at the left edge");
        assert_eq!(
            expand.rect.width, inner.width,
            "the hitbox covers the whole row"
        );
        assert_eq!(expand.rect.height, 1);

        // A click at the far right of the row still expands it.
        let right = expand.rect.right().saturating_sub(1);
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: right,
            row: expand.rect.y,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: right,
            row: expand.rect.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.tabs[0].transcript_snapshot().is_expanded("call-quiet"));

        let text = draw(&mut app, 120, 30);
        assert!(text.contains("$ rg --files src"), "{text}");
        assert!(text.contains("⌘ bash"), "{text}");

        let collapse = app
            .transcript_hitboxes
            .iter()
            .find(|hitbox| {
                hitbox.action
                    == HitboxAction::Collapse {
                        key: "call-quiet".into(),
                    }
            })
            .cloned()
            .expect("expanded quiet card collapse hitbox");
        assert_eq!(click(&mut app, &collapse), AppAction::None);
        assert!(!app.tabs[0].transcript_snapshot().is_expanded("call-quiet"));

        let text = draw(&mut app, 120, 30);
        assert!(
            text.contains("⌘ rg --files src · ✓ 0.3s · 3 lines"),
            "{text}"
        );
        assert!(!text.contains("$ rg --files src"), "{text}");
    }

    #[test]
    fn dragging_across_a_quiet_tool_row_copies_instead_of_expanding() {
        let mut card = ToolCard::new("call-quiet-drag", "rg --files src", 120)
            .with_fixed_elapsed(Duration::from_millis(300));
        card.finish(tool_outcome_with_lines(3, 0));
        let mut app = tool_card_app(card);
        let _ = draw(&mut app, 120, 30);

        let expand = app
            .transcript_hitboxes
            .iter()
            .find(|hitbox| {
                hitbox.action
                    == HitboxAction::Expand {
                        key: "call-quiet-drag".into(),
                    }
            })
            .cloned()
            .expect("quiet row expand hitbox");
        let row = expand.rect.y;
        let start = expand.rect.x;
        let end = expand.rect.right().saturating_sub(1);

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: start,
            row,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: end,
            row,
            modifiers: KeyModifiers::NONE,
        });
        let action = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: end,
            row,
            modifiers: KeyModifiers::NONE,
        });

        assert!(
            matches!(action, AppAction::Copy(_)),
            "a drag must copy, got {action:?}"
        );
        assert!(
            !app.tabs[0]
                .transcript_snapshot()
                .is_expanded("call-quiet-drag"),
            "drag-selection must win over the row's expand hitbox"
        );
    }

    #[test]
    fn tool_card_command_copy_through_registry_is_exact() {
        let command = "git status --short";
        let card =
            ToolCard::new("call-copy", command, 120).with_fixed_elapsed(Duration::from_millis(500));
        let mut app = tool_card_app(card);
        app.tabs[0]
            .session_mut()
            .expand_call("call-copy".to_string());
        let _ = draw(&mut app, 100, 30);

        let hit = app
            .transcript_hitboxes
            .iter()
            .find(|hitbox| hitbox.action == HitboxAction::Copy(command.to_string()))
            .cloned()
            .expect("command copy hitbox");
        assert_eq!(
            app.interaction
                .hit(hit.rect.x, hit.rect.y)
                .map(|hit| &hit.action),
            Some(&HitboxAction::Copy(command.to_string()))
        );
        assert_eq!(click(&mut app, &hit), AppAction::Copy(command.to_string()));

        let rendered = app.rendered_rows.join("\n");
        assert!(!rendered.contains('\u{1b}'), "escape sequence in rows");
        assert!(rendered.contains("$ git status --short"), "{rendered}");
    }

    fn apply_failed_tool_call(app: &mut App, call_id: &str, command: &str) {
        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::ToolCallStarted {
                call_id: call_id.to_string(),
                command: command.to_string(),
                description: String::new(),
                timeout_secs: 120,
            },
        );
        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::ToolCallFinished {
                call_id: call_id.to_string(),
                outcome: tool_outcome_with_lines(2, 101),
            },
        );
    }

    fn retry_hitbox(app: &App) -> Option<Hitbox> {
        app.transcript_hitboxes
            .iter()
            .find(|hitbox| matches!(hitbox.action, HitboxAction::Retry { .. }))
            .cloned()
    }

    async fn drain_turn(
        app: &mut App,
        rx: &mut mpsc::UnboundedReceiver<(TabId, AgentEvent)>,
    ) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        loop {
            let (index, event) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("turn timed out")
                .expect("ui channel closed");
            let done = matches!(event, AgentEvent::Done);
            events.push(event.clone());
            app.apply_agent_event(index, event);
            if done {
                break;
            }
        }
        events
    }

    #[tokio::test]
    async fn retry_is_offered_only_after_the_failed_turn_ends() {
        let provider = ScriptedProvider::new();
        let mut deps = fixed_deps();
        deps.provider_factory = {
            let provider = provider.clone();
            Arc::new(move |_, _| Ok(provider.clone() as Arc<dyn Provider>))
        };
        let mut app = App::new(deps);
        let (tx, mut rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();

        // A running call has no retry; a finished failed call does while idle.
        app.tabs[0].session_mut().clear_transcript();
        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::ToolCallStarted {
                call_id: "call-1".to_string(),
                command: "cargo test".to_string(),
                description: String::new(),
                timeout_secs: 120,
            },
        );
        let _ = draw(&mut app, 120, 30);
        assert!(retry_hitbox(&app).is_none(), "running call offered retry");

        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::ToolCallFinished {
                call_id: "call-1".to_string(),
                outcome: tool_outcome_with_lines(2, 101),
            },
        );
        app.tabs[0].session_mut().expand_call("call-1".to_string());
        let _ = draw(&mut app, 120, 30);
        assert!(
            retry_hitbox(&app).is_some(),
            "idle failed call has no retry"
        );

        // Start the next turn: the failed card is now historical, and retry
        // must disappear while the tab is busy.
        app.start_turn_in(app.tabs[0].id, "keep going".to_string(), &tx)
            .unwrap();
        let _ = draw(&mut app, 120, 30);
        assert!(app.tabs[0].is_busy());
        assert!(
            retry_hitbox(&app).is_none(),
            "retry offered while the turn is running"
        );

        provider.release.notify_one();
        let _ = drain_turn(&mut app, &mut rx).await;
        let _ = draw(&mut app, 120, 30);
        assert!(!app.tabs[0].is_busy());
        assert!(
            retry_hitbox(&app).is_some(),
            "retry missing after turn ended"
        );
    }

    #[tokio::test]
    async fn retry_click_starts_the_normal_loop_with_command_and_failure_summary() {
        let provider = ScriptedProvider::new();
        let mut deps = fixed_deps();
        deps.provider_factory = {
            let provider = provider.clone();
            Arc::new(move |_, _| Ok(provider.clone() as Arc<dyn Provider>))
        };
        let mut app = App::new(deps);
        let (tx, mut rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();
        apply_failed_tool_call(&mut app, "call-7", "cargo test --quiet");
        app.tabs[0].session_mut().expand_call("call-7".to_string());
        let _ = draw(&mut app, 120, 30);

        let hit = retry_hitbox(&app).expect("retry hitbox");
        assert_eq!(
            app.interaction
                .hit(hit.rect.x, hit.rect.y)
                .map(|hit| &hit.action),
            Some(&HitboxAction::Retry {
                call_id: "call-7".into(),
            })
        );
        let action = click(&mut app, &hit);
        let AppAction::Submit(prompt) = action else {
            panic!("retry did not submit a turn: {action:?}");
        };
        assert!(prompt.contains("cargo test --quiet"), "{prompt}");
        assert!(prompt.contains("Failure: exit 101"), "{prompt}");
        assert!(prompt.contains("output line 0"), "{prompt}");
        assert_eq!(
            app.tabs[0]
                .transcript_snapshot()
                .blocks
                .last()
                .map(|block| block.kind),
            Some(BlockKind::User)
        );
        assert_eq!(
            app.tabs[0]
                .transcript_snapshot()
                .blocks
                .last()
                .map(|block| &block.body),
            Some(&prompt)
        );

        // The retry prompt is a normal turn: the provider sees it and no bash
        // runs until the model asks for one.
        provider.release.notify_one();
        app.start_turn(prompt.clone(), &tx).unwrap();
        let events = drain_turn(&mut app, &mut rx).await;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::ToolCallStarted { .. })),
            "UI executed bash directly: {events:?}"
        );
        let messages = provider.user_messages();
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("cargo test --quiet"), "{messages:?}");
        assert!(messages[0].contains("Failure: exit 101"), "{messages:?}");

        let transcript = std::fs::read_to_string(app.deps.session.transcript_path()).unwrap();
        assert!(transcript.contains("retry requested"), "{transcript}");
        assert!(transcript.contains("cargo test --quiet"), "{transcript}");
    }

    #[tokio::test]
    async fn retry_while_busy_queues_one_message_and_never_starts_a_duplicate_turn() {
        let provider = ScriptedProvider::new();
        let mut deps = fixed_deps();
        deps.provider_factory = {
            let provider = provider.clone();
            Arc::new(move |_, _| Ok(provider.clone() as Arc<dyn Provider>))
        };
        let mut app = App::new(deps);
        let (tx, mut rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();

        app.start_turn_in(app.tabs[0].id, "first".to_string(), &tx)
            .unwrap();
        for _ in 0..100 {
            if provider.count() >= 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        apply_failed_tool_call(&mut app, "call-9", "false");
        let _ = draw(&mut app, 120, 30);
        assert!(retry_hitbox(&app).is_none(), "busy tab rendered retry");

        // A stale hitbox (drawn before the turn started) must queue rather than
        // launch a second concurrent turn.
        let stale = Hitbox {
            rect: Rect::new(0, 0, 10, 1),
            action: HitboxAction::Retry {
                call_id: "call-9".into(),
            },
            priority: PRIORITY_TRANSCRIPT,
            z: 1,
        };
        assert_eq!(app.activate_hitbox(&stale), AppAction::None);
        assert_eq!(app.tabs[0].transcript_snapshot().queued_count(), 1);
        assert_eq!(provider.count(), 1, "duplicate concurrent turn");

        provider.release.notify_one();
        let _ = drain_turn(&mut app, &mut rx).await;
        assert!(!app.tabs[0].transcript_snapshot().has_queued_messages());
        let dispatches = app.drain_pending_dispatches();
        assert_eq!(dispatches.len(), 1);
        assert!(dispatches[0].1.text.contains("false"), "{dispatches:?}");
        for (index, message) in dispatches {
            app.start_turn_in(index, message.text, &tx).unwrap();
        }
        let _ = drain_turn(&mut app, &mut rx).await;
        assert_eq!(provider.count(), 2);
        let messages = provider.user_messages();
        assert_eq!(messages[0], "first");
        assert!(messages[1].contains("Command:\nfalse"), "{messages:?}");
        assert!(messages[1].contains("Failure: exit 101"), "{messages:?}");
    }

    #[tokio::test]
    async fn failed_turn_start_recovers_through_the_single_command_seam() {
        use crate::tui::input::Command;
        let provider = ScriptedProvider::new();
        let mut deps = fixed_deps();
        deps.provider_factory = {
            let provider = provider.clone();
            Arc::new(move |_, _| Ok(provider.clone() as Arc<dyn Provider>))
        };
        let mut app = App::new(deps);
        let (tx, mut rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();

        app.composer.insert_text("first");
        let first = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(first, Command::Submit("first".to_string()));
        assert_eq!(app.finish_command(first, &tx), Command::None);
        for _ in 0..100 {
            if provider.count() >= 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(app.tabs[0].is_busy());

        // A submit command whose turn cannot start (the tab is already busy)
        // fails at the shared finish seam, not in the key or mouse handler.
        let command = app.apply_command(Command::Submit("second".to_string()));
        assert_eq!(command, Command::Submit("second".to_string()));
        assert_eq!(app.finish_command(command, &tx), Command::None);

        assert_eq!(app.composer.text(), "second", "composer text is restored");
        let blocks = app.tabs[0].transcript_snapshot().blocks;
        assert!(
            !blocks
                .iter()
                .any(|block| block.kind == BlockKind::User && block.body == "second"),
            "failed submit user block is undone: {blocks:?}"
        );
        assert!(
            blocks
                .iter()
                .any(|block| block.kind == BlockKind::Error
                    && block.body.contains("already running")),
            "the failure is surfaced: {blocks:?}"
        );
        assert_eq!(
            app.status.as_ref().map(|line| line.text.as_str()),
            Some("could not start turn")
        );

        provider.release.notify_one();
        let _ = drain_turn(&mut app, &mut rx).await;
    }

    #[tokio::test]
    async fn esc_cancels_a_retried_turn_like_any_other_turn() {
        let provider = ScriptedProvider::new();
        let mut deps = fixed_deps();
        deps.provider_factory = {
            let provider = provider.clone();
            Arc::new(move |_, _| Ok(provider.clone() as Arc<dyn Provider>))
        };
        let mut app = App::new(deps);
        let (tx, mut rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();
        apply_failed_tool_call(&mut app, "call-5", "sleep 1");
        app.tabs[0].session_mut().expand_call("call-5".to_string());
        let _ = draw(&mut app, 120, 30);
        let hit = retry_hitbox(&app).expect("retry hitbox");
        let AppAction::Submit(prompt) = click(&mut app, &hit) else {
            panic!("retry did not submit");
        };

        app.start_turn(prompt, &tx).unwrap();
        for _ in 0..100 {
            if provider.count() >= 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(app.tabs[0].is_busy());

        assert_eq!(
            app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE)),
            AppAction::None
        );
        assert!(
            app.tabs[0].transcript_snapshot().is_cancelled(),
            "Esc did not cancel the retried turn"
        );

        // Let the provider stream finish now that cancellation is visible.
        provider.release.notify_one();
        let events = drain_turn(&mut app, &mut rx).await;
        assert!(
            events.iter().any(
                |event| matches!(event, AgentEvent::Notice(message) if message == crate::agent::INTERRUPTED_NOTICE)
            ),
            "{events:?}"
        );
    }

    #[test]
    fn agent_events_update_blocks_and_live_trust_metrics() {
        let mut app = sample_app();
        let _ = draw(&mut app, 120, 40);

        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::Usage(crate::provider::Usage {
                input_tokens: 1_000,
                output_tokens: 200,
                cached_tokens: Some(250),
            }),
        );
        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::TextDelta("# Heading\n\nbody".to_string()),
        );
        assert_eq!(
            app.tabs[0].transcript_snapshot().streaming,
            Some("# Heading\n\nbody")
        );

        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::AssistantComplete("# Heading\n\nbody".to_string()),
        );
        assert!(app.tabs[0].transcript_snapshot().streaming.is_none());
        assert_eq!(
            app.tabs[0]
                .transcript_snapshot()
                .blocks
                .last()
                .unwrap()
                .kind,
            BlockKind::Assistant
        );

        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::ToolCallStarted {
                call_id: "c1".to_string(),
                command: "echo hello".to_string(),
                description: String::new(),
                timeout_secs: 120,
            },
        );
        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::ToolCallFinished {
                call_id: "c1".to_string(),
                outcome: tool_outcome(),
            },
        );
        let tool = app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .find(|block| block.kind == BlockKind::Tool)
            .unwrap();
        assert!(tool.body.contains("echo hello"), "{}", tool.body);
        assert!(tool.body.contains('✓'), "{}", tool.body);
        assert!(tool.body.contains("hello"), "{}", tool.body);

        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::Error("network down".to_string()),
        );
        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::Notice(crate::agent::INTERRUPTED_NOTICE.to_string()),
        );
        app.apply_agent_event(app.tabs[0].id, AgentEvent::Done);

        let rail = app.active_trust();
        assert_eq!(rail.telemetry.tokens_in, 1_000);
        assert_eq!(rail.telemetry.tokens_out, 200);
        assert_eq!(rail.telemetry.cached_tokens, Some(250));
        assert_eq!(rail.telemetry.context_used, 1_200);
        assert_eq!(rail.telemetry.cache_line(), "25.0%");
        assert!(app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .any(|block| block.kind == BlockKind::Error && block.body.contains("network down")));
        assert!(app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .any(|block| block.kind == BlockKind::Notice
                && block.body == crate::agent::INTERRUPTED_NOTICE));
        assert!(!app.tabs[0].transcript_snapshot().is_running());
    }

    #[test]
    fn working_context_notices_render_in_active_transcript_for_main_and_subagent_tabs() {
        let mut app = sample_app();
        let main_id = app.tabs[0].id;
        let messages = [
            "working context rewritten: 12 -> 8 messages",
            "working context rewrite refused: user messages must be preserved",
            "last-resort compaction: 12 -> 8 messages",
        ];
        for message in messages {
            app.apply_agent_event(main_id, AgentEvent::Notice(message.to_string()));
        }
        let bodies: Vec<String> = app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .filter(|block| block.kind == BlockKind::Notice)
            .map(|block| block.body.clone())
            .collect();
        assert_eq!(bodies, messages);

        let text = draw(&mut app, 180, 50);
        for message in messages {
            assert!(text.contains(message), "missing {message:?} in:\n{text}");
        }

        let info = subagent_info(&app, "job-notice", "inspect the context notices");
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        app.apply_subagent_event(SubagentUiEvent::Event {
            id: "job-notice".to_string(),
            event: AgentEvent::Notice("last-resort compaction: 9 -> 4 messages".to_string()),
        });
        app.activate_tab(1);
        let text = draw(&mut app, 180, 50);
        assert!(
            text.contains("last-resort compaction: 9 -> 4 messages"),
            "subagent notice must render in its active transcript:\n{text}"
        );
        assert!(
            !app.tabs[0]
                .transcript_snapshot()
                .blocks
                .iter()
                .any(|block| block.kind == BlockKind::Notice
                    && block.body == "last-resort compaction: 9 -> 4 messages"),
            "subagent notice must not render on the main tab"
        );
    }

    #[test]
    fn compaction_usage_adds_trust_spend_without_overwriting_the_context_gauge() {
        let mut app = sample_app();
        let id = app.tabs[0].id;
        app.apply_agent_event(
            id,
            AgentEvent::Usage(crate::provider::Usage {
                input_tokens: 1_000,
                output_tokens: 200,
                cached_tokens: Some(100),
            }),
        );
        app.apply_agent_event(
            id,
            AgentEvent::UsageWithPurpose {
                usage: crate::provider::Usage {
                    input_tokens: 600,
                    output_tokens: 40,
                    cached_tokens: Some(50),
                },
                purpose: crate::provider::UsagePurpose::Compaction,
            },
        );

        let rail = app.active_trust();
        assert_eq!(rail.telemetry.tokens_in, 1_600);
        assert_eq!(rail.telemetry.tokens_out, 240);
        assert_eq!(rail.telemetry.cached_tokens, Some(150));
        assert_eq!(
            rail.telemetry.context_used, 1_200,
            "compaction request size must not overwrite the task context gauge"
        );
    }

    #[test]
    fn rail_telemetry_follows_the_active_tab_without_cross_tab_clobber() {
        let mut app = sample_app();
        let main_id = app.tabs[0].id;
        app.tabs[0]
            .session_mut()
            .set_model("main-model".to_string());
        app.tabs[0].session_mut().set_context_window(100_000);
        app.tabs[0].session_mut().set_turn_cap(50);
        app.tabs[0]
            .session_mut()
            .set_session_id("main-session".to_string());

        let info = subagent_info(&app, "job-turns", "do background work");
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        let sub_id = app.tabs[1].id;
        app.tabs[1]
            .session_mut()
            .set_model("worker-model".to_string());
        app.tabs[1].session_mut().set_context_window(40_000);
        app.tabs[1].session_mut().set_turn_cap(20);
        app.tabs[1]
            .session_mut()
            .set_session_id("sub-session".to_string());
        app.tabs[1]
            .session_mut()
            .set_session_dir(PathBuf::from("/run/brokk/sub-session"));

        app.apply_agent_event(main_id, AgentEvent::TurnStarted(3));
        app.apply_agent_event(
            main_id,
            AgentEvent::Usage(crate::provider::Usage {
                input_tokens: 1_000,
                output_tokens: 200,
                cached_tokens: Some(250),
            }),
        );
        app.apply_agent_event(sub_id, AgentEvent::TurnStarted(1));
        app.apply_agent_event(
            sub_id,
            AgentEvent::Usage(crate::provider::Usage {
                input_tokens: 5_000,
                output_tokens: 700,
                cached_tokens: Some(1_000),
            }),
        );

        // Main is active: the rail shows main's own metrics, untouched by the
        // subagent's usage/context/turns.
        let main = app.active_trust();
        assert_eq!(main.agent_name, "main");
        assert_eq!(main.telemetry.model, "main-model");
        assert_eq!(main.telemetry.session_id, "main-session");
        assert_eq!(main.telemetry.tokens_in, 1_000);
        assert_eq!(main.telemetry.tokens_out, 200);
        assert_eq!(main.telemetry.cached_tokens, Some(250));
        assert_eq!(main.telemetry.context_used, 1_200);
        assert_eq!(main.telemetry.turns_used, 3);
        assert_eq!(main.telemetry.turn_cap, 50);

        // Watching the subagent switches the rail to that agent's snapshot.
        app.activate_tab(1);
        let sub = app.active_trust();
        assert_eq!(sub.agent_name, app.tabs[1].transcript_snapshot().name);
        assert_eq!(sub.telemetry.model, "worker-model");
        assert_eq!(sub.telemetry.session_id, "sub-session");
        assert_eq!(
            sub.telemetry.session_dir,
            PathBuf::from("/run/brokk/sub-session")
        );
        assert_eq!(sub.telemetry.tokens_in, 5_000);
        assert_eq!(sub.telemetry.tokens_out, 700);
        assert_eq!(sub.telemetry.cached_tokens, Some(1_000));
        assert_eq!(sub.telemetry.context_used, 5_700);
        assert_eq!(sub.telemetry.turns_used, 1);
        assert_eq!(sub.telemetry.turn_cap, 20);
        assert_eq!(sub.telemetry.context_window, 40_000);

        app.apply_agent_event(main_id, AgentEvent::TurnStarted(4));
        assert_eq!(app.active_trust().telemetry.turns_used, 1);
        app.activate_tab(0);
        assert_eq!(app.active_trust().telemetry.turns_used, 4);
        assert_eq!(app.active_trust().telemetry.tokens_in, 1_000);
    }

    #[test]
    fn rail_renders_the_active_subagents_identity_and_model() {
        let mut app = sample_app();
        let info = subagent_info(&app, "job-rail", "worker");
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        app.tabs[1]
            .session_mut()
            .set_model("worker-model".to_string());
        app.activate_tab(1);

        let text = draw(&mut app, 120, 40);

        assert!(text.contains("TELEMETRY · worker"), "{text}");
        assert!(text.contains("worker-model"), "{text}");
        assert!(!text.contains("gpt-5"), "{text}");
    }

    #[test]
    fn subagent_skill_invocations_update_only_the_owning_tab() {
        let mut app = sample_app();
        let main_session = app.tabs[0]
            .transcript_snapshot()
            .telemetry()
            .session_id
            .to_string();
        let info = subagent_info(&app, "job-skill", "use a skill");
        let sub_session = info.session_id.clone();
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));

        app.note_skill_for_session(&sub_session, "deploy", "workspace");
        app.note_skill_for_session(&main_session, "review", "user");

        assert_eq!(
            app.tabs[0]
                .transcript_snapshot()
                .telemetry()
                .skills
                .to_vec(),
            vec![("review".to_string(), 'U')]
        );
        assert_eq!(
            app.tabs[1]
                .transcript_snapshot()
                .telemetry()
                .skills
                .to_vec(),
            vec![("deploy".to_string(), 'W')]
        );
        assert_eq!(
            app.active_trust().telemetry.skills,
            vec![("review".to_string(), 'U')]
        );
        app.activate_tab(1);
        assert_eq!(
            app.active_trust().telemetry.skills,
            vec![("deploy".to_string(), 'W')]
        );
    }

    #[test]
    fn streaming_assistant_text_renders_as_markdown_with_code() {
        let mut app = sample_app();
        let _ = draw(&mut app, 120, 40);
        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::TextDelta("```rust\nfn main() {}\n```\n".to_string()),
        );

        let text = draw(&mut app, 120, 40);

        assert!(text.contains("fn main"), "{text}");
    }

    #[test]
    fn errors_render_as_a_distinct_red_block_and_status() {
        let mut app = sample_app();
        let _ = draw(&mut app, 120, 40);
        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::Error("provider exploded".to_string()),
        );

        let text = draw(&mut app, 120, 40);

        assert!(text.contains("provider exploded"), "{text}");
        assert!(text.contains("error"), "{text}");
        assert!(app
            .status
            .as_ref()
            .unwrap()
            .text
            .contains("provider exploded"));
    }

    #[test]
    fn esc_cancels_the_running_turn_and_is_a_noop_when_idle() {
        let mut app = sample_app();
        assert_eq!(
            app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE)),
            AppAction::None
        );

        let cancel = CancellationToken::new();
        app.tabs[0]
            .session_mut()
            .set_cancel_for_test(Some(cancel.clone()));
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

        assert!(cancel.is_cancelled());
        assert!(app.status.as_ref().unwrap().text.contains("interrupt"));
    }

    #[test]
    fn chrome_state_derives_from_the_active_tab() {
        let mut app = sample_app();
        assert_eq!(app.chrome_state(), ChromeState::Idle);

        app.tabs[0]
            .session_mut()
            .set_cancel_for_test(Some(CancellationToken::new()));
        assert_eq!(app.chrome_state(), ChromeState::Thinking);

        app.tabs[0]
            .session_mut()
            .start_tool_call("call-1", "true", 120);
        assert_eq!(app.chrome_state(), ChromeState::BashRunning);

        app.tabs[0]
            .session_mut()
            .finish_tool_call("call-1", tool_outcome());
        app.tabs[0].session_mut().set_cancel_for_test(None);
        app.tabs[0].session_mut().set_status(TabStatus::Failed);
        assert_eq!(app.chrome_state(), ChromeState::Error);

        // `Done` after a failure keeps the failure state, so a failed turn
        // cannot look like a successful completion.
        app.apply_agent_event(app.tabs[0].id, AgentEvent::Done);
        assert_eq!(app.chrome_state(), ChromeState::Error);

        app.tabs[0].session_mut().set_status(TabStatus::Done);
        assert_eq!(app.chrome_state(), ChromeState::Done);
    }

    #[test]
    fn chrome_state_tracks_interruption_and_reset() {
        let mut app = sample_app();
        let cancel = CancellationToken::new();
        app.tabs[0].session_mut().set_cancel_for_test(Some(cancel));
        app.tabs[0].session_mut().set_status(TabStatus::Running);

        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.chrome_state(), ChromeState::Interrupted);

        // The interruption notice and Done keep the interrupted state visible
        // until the next turn starts.
        app.tabs[0].session_mut().set_cancel_for_test(None);
        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::Notice(crate::agent::INTERRUPTED_NOTICE.to_string()),
        );
        app.apply_agent_event(app.tabs[0].id, AgentEvent::Done);
        assert_eq!(app.chrome_state(), ChromeState::Interrupted);

        app.chrome_interrupted = false;
        assert_eq!(app.chrome_state(), ChromeState::Done);
    }

    #[test]
    fn chrome_snapshot_uses_the_active_tab_and_config_notifications() {
        let mut app = sample_app();
        app.tabs.push(AgentTab::new("deploy", "release agent"));
        app.active_tab = 1;
        assert!(app.chrome_snapshot().notifications_enabled);

        {
            let mut config = app
                .deps
                .config
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            config.terminal.notifications = false;
        }

        let snapshot = app.chrome_snapshot();
        assert_eq!(snapshot.tab, "deploy");
        assert!(!snapshot.notifications_enabled);
    }

    #[test]
    fn chrome_sync_emits_only_on_state_changes_and_respects_focus() {
        let mut emitter = effects::Effects::new(
            Box::new(effects::RecordingSink::default()),
            effects::Capabilities {
                progress_osc: true,
                focus_reporting: true,
                ..effects::Capabilities::default()
            },
            effects::PixelMode::TextOnly,
            true,
        );
        let mut app = sample_app();
        let t0 = Instant::now();
        app.start_chrome(&mut emitter, t0);
        let after_start = emitter.recording_effects().unwrap().len();

        // Same idle state on a later frame emits nothing.
        app.sync_chrome(&mut emitter, t0 + Duration::from_secs(1));
        assert_eq!(emitter.recording_effects().unwrap().len(), after_start);

        // Unfocused completion notifies exactly once.
        app.note_focus(false);
        app.tabs[0]
            .session_mut()
            .set_cancel_for_test(Some(CancellationToken::new()));
        app.sync_chrome(&mut emitter, t0 + Duration::from_secs(2));
        app.tabs[0].session_mut().set_cancel_for_test(None);
        app.tabs[0].session_mut().set_status(TabStatus::Done);
        app.sync_chrome(&mut emitter, t0 + Duration::from_secs(3));

        let events = emitter.recording_effects().unwrap();
        assert!(events.contains(&effects::Effect::Notify {
            title: "brokk · main".to_string(),
            body: "turn complete".to_string(),
        }));
    }

    #[test]
    fn submitting_while_busy_queues_and_clears_the_composer() {
        let mut app = sample_app();
        app.tabs[0]
            .session_mut()
            .set_cancel_for_test(Some(CancellationToken::new()));
        for ch in "do not lose me".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }

        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(action, AppAction::None);
        assert!(app.composer.is_empty());
        assert_eq!(app.tabs[0].transcript_snapshot().queued_count(), 1);
        assert_eq!(
            app.tabs[0]
                .transcript_snapshot()
                .queued_front()
                .unwrap()
                .text,
            "do not lose me"
        );
        assert!(!app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .any(|block| block.kind == BlockKind::User));
        assert!(app.status.as_ref().unwrap().text.contains("queued"));
    }

    #[test]
    fn done_dispatches_the_next_queued_message_and_clears_the_chip() {
        let mut app = sample_app();
        app.tabs[0]
            .session_mut()
            .queue_message(QueuedMessage::text("second"));
        app.tabs[0]
            .session_mut()
            .queue_message(QueuedMessage::text("third"));
        let _ = draw(&mut app, 100, 30);
        let busy_text = draw(&mut app, 100, 30);
        assert!(busy_text.contains("2 queued"), "{busy_text}");

        app.apply_agent_event(app.tabs[0].id, AgentEvent::Done);

        assert_eq!(app.tabs[0].transcript_snapshot().queued_count(), 1);
        assert_eq!(
            app.tabs[0]
                .transcript_snapshot()
                .queued_front()
                .unwrap()
                .text,
            "third"
        );
        let dispatches = app.drain_pending_dispatches();
        assert_eq!(
            dispatches,
            vec![(app.tabs[0].id, QueuedMessage::text("second"))]
        );
        assert!(app.drain_pending_dispatches().is_empty());
        let user: Vec<&str> = app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .filter(|block| block.kind == BlockKind::User)
            .map(|block| block.body.as_str())
            .collect();
        assert_eq!(user, vec!["second"]);
        let text = draw(&mut app, 100, 30);
        assert!(text.contains("1 queued"), "{text}");
        assert!(!text.contains("2 queued"), "{text}");
    }

    #[test]
    fn queues_and_chips_are_isolated_per_tab() {
        let mut app = sample_app();
        let mut second = AgentTab::new("researcher", "subagent");
        second
            .session_mut()
            .set_cancel_for_test(Some(CancellationToken::new()));
        app.tabs.push(second);

        app.tabs[0]
            .session_mut()
            .set_cancel_for_test(Some(CancellationToken::new()));
        for ch in "for main".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        app.activate_tab(1);
        for ch in "for sub".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(
            app.tabs[0]
                .transcript_snapshot()
                .queued_front()
                .unwrap()
                .text,
            "for main"
        );
        assert_eq!(
            app.tabs[1]
                .transcript_snapshot()
                .queued_front()
                .unwrap()
                .text,
            "for sub"
        );

        app.apply_agent_event(app.tabs[0].id, AgentEvent::Done);
        assert!(!app.tabs[0].transcript_snapshot().has_queued_messages());
        assert_eq!(app.tabs[1].transcript_snapshot().queued_count(), 1);
        assert_eq!(
            app.drain_pending_dispatches(),
            vec![(app.tabs[0].id, QueuedMessage::text("for main"))]
        );

        app.apply_agent_event(app.tabs[1].id, AgentEvent::Done);
        assert_eq!(
            app.drain_pending_dispatches(),
            vec![(app.tabs[1].id, QueuedMessage::text("for sub"))]
        );
    }

    #[test]
    fn shift_enter_inserts_a_newline_even_while_busy() {
        let mut app = sample_app();
        app.tabs[0]
            .session_mut()
            .set_cancel_for_test(Some(CancellationToken::new()));
        for ch in "line one".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(action, AppAction::None);
        for ch in "line two".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }

        assert_eq!(app.composer.text(), "line one\nline two");
        assert!(!app.tabs[0].transcript_snapshot().has_queued_messages());
    }

    #[test]
    fn at_autocomplete_opens_filters_and_accepts_with_tab() {
        let dir = file_tree();
        let mut app = autocomplete_app(dir.path());
        let _ = draw(&mut app, 120, 40);

        type_text(&mut app, "look at @src/ma");
        assert!(app.input.autocomplete.is_open(), "popup should be open");
        assert_eq!(app.input.autocomplete.query(), "src/ma");
        assert!(app
            .input
            .autocomplete
            .matches_slice()
            .iter()
            .any(|m| m.path == "src/main.rs"));

        let action = app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));

        assert_eq!(action, AppAction::None);
        assert!(!app.input.autocomplete.is_open());
        assert_eq!(app.composer.text(), "look at @src/main.rs ");
        assert!(app.composer.text().ends_with(' '));
    }

    #[test]
    fn enter_accepts_an_autocomplete_match_instead_of_submitting() {
        let dir = file_tree();
        let mut app = autocomplete_app(dir.path());
        let _ = draw(&mut app, 120, 40);
        type_text(&mut app, "@src/ma");

        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(action, AppAction::None);
        assert!(!app.input.autocomplete.is_open());
        assert_eq!(app.composer.text(), "@src/main.rs ");
        assert!(app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .all(|block| block.kind != BlockKind::User));
    }

    #[test]
    fn autocomplete_navigation_updates_the_highlight_without_touching_text() {
        let dir = file_tree();
        let mut app = autocomplete_app(dir.path());
        let _ = draw(&mut app, 120, 40);
        type_text(&mut app, "@src");
        let before = app.composer.text();
        let first = app.input.autocomplete.selected_index();

        app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(key(KeyCode::Char('n'), KeyModifiers::CONTROL));

        assert_ne!(app.input.autocomplete.selected_index(), first);
        assert_eq!(app.composer.text(), before);

        app.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.input.autocomplete.selected_index(), 1);
        app.handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.input.autocomplete.selected_index(), 0);
    }

    #[test]
    fn escape_and_whitespace_dismiss_the_autocomplete_popup() {
        let dir = file_tree();
        let mut app = autocomplete_app(dir.path());
        let _ = draw(&mut app, 120, 40);

        type_text(&mut app, "@src");
        assert!(app.input.autocomplete.is_open());
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.input.autocomplete.is_open());
        assert_eq!(app.composer.text(), "@src");

        type_text(&mut app, " ");
        assert!(!app.input.autocomplete.is_open());
        assert_eq!(app.composer.text(), "@src ");
    }

    #[test]
    fn mid_word_at_does_not_open_autocomplete() {
        let dir = file_tree();
        let mut app = autocomplete_app(dir.path());
        let _ = draw(&mut app, 120, 40);

        type_text(&mut app, "mail me@src");

        assert!(!app.input.autocomplete.is_open());
    }

    #[test]
    fn composer_popup_snapshot() {
        let dir = file_tree();
        let mut app = autocomplete_app(dir.path());
        app.composer = Composer::with_text("see @src/");
        let line = app.composer.line_before_cursor();
        app.input.autocomplete.refresh(&line);

        let text = draw(&mut app, 100, 30);
        insta::assert_snapshot!("composer_autocomplete_popup", text);
    }

    /// Renders the popup buffer so a style regression can be asserted on cells
    /// rather than glyphs.
    fn draw_buffer(app: &mut App, width: u16, height: u16) -> Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn popup_app(dir: &std::path::Path, text: &str) -> App {
        let mut app = autocomplete_app(dir);
        app.composer = Composer::with_text(text);
        let line = app.composer.line_before_cursor();
        app.input.autocomplete.refresh(&line);
        app
    }

    /// Every cell the `@` popup paints must carry a surface from the popup's own
    /// palette — never a surface dragged in from the window behind it.
    ///
    /// Regression: file names were styled with `theme::text()`, which carries
    /// `PANEL` (the main window's surface). Because a span background overrides
    /// the row base style, the unselected rows showed `PANEL` inside an
    /// `ELEVATED` card and the selected row's trailing pad rendered
    /// `theme::selected()`'s dark foreground on `PANEL` — near-black on
    /// near-black, i.e. the selected row looked like a hole.
    #[test]
    fn autocomplete_popup_paints_only_its_own_surfaces() {
        let dir = file_tree();
        let mut app = popup_app(dir.path(), "see @src/");
        let buffer = draw_buffer(&mut app, 100, 30);

        let anchor = autocomplete_anchor(&app.layout);
        let popup = app.input.autocomplete.popup_area(anchor);
        let legal = [theme::ELEVATED, theme::ACCENT];

        let mut foreign = Vec::new();
        let mut unpainted = Vec::new();
        for y in (popup.y + 1)..(popup.y + popup.height - 1) {
            for x in (popup.x + 1)..(popup.x + popup.width - 1) {
                let cell = &buffer[(x, y)];
                let Some(bg) = cell.style().bg else { continue };
                // A cell holding a glyph must carry a surface. Cells the widget
                // never painted are the hidden half of a wide emoji: ratatui
                // `reset()`s the cells a multi-width grapheme covers, so they
                // legitimately fall back to the terminal default.
                if bg == Color::Reset {
                    if !cell.symbol().trim().is_empty() {
                        unpainted.push((x, y, cell.symbol().to_string()));
                    }
                } else if !legal.contains(&bg) {
                    foreign.push((x, y, cell.symbol().to_string(), bg));
                }
            }
        }
        assert!(
            unpainted.is_empty(),
            "popup left glyphs without a surface, e.g. {unpainted:?}"
        );
        assert!(
            foreign.is_empty(),
            "popup painted {} cells with a foreign surface, e.g. {:?}",
            foreign.len(),
            &foreign[..foreign.len().min(5)]
        );

        // The selected row is a solid accent bar with the app background as text.
        let selected = &buffer[(popup.x + 3, popup.y + 1)];
        assert_eq!(selected.style().bg, Some(theme::ACCENT));
        assert_eq!(selected.style().fg, Some(theme::BG));
    }

    /// The selected `@` row must stay legible when pixel chrome hides its fill.
    ///
    /// Kitty draws a negative-z card above cell backgrounds but below glyphs, so
    /// on a real graphical terminal the selected row's accent fill vanishes and
    /// only the foreground survives. `TestBackend` still reports the fill, which
    /// is why the plain test above cannot catch this. Assert the selected row
    /// carries its highlight in the foreground and contrasts with the card.
    #[test]
    fn autocomplete_selection_is_legible_over_pixel_chrome() {
        let dir = file_tree();
        let mut app = graphical_app();
        app.input.autocomplete = Autocomplete::new(dir.path());
        app.composer = Composer::with_text("see @src/");
        let line = app.composer.line_before_cursor();
        app.input.autocomplete.refresh(&line);
        let buffer = draw_buffer(&mut app, 100, 30);

        let anchor = autocomplete_anchor(&app.layout);
        let popup = app.input.autocomplete.popup_area(anchor);
        let row = popup.y + 1;

        let mut checked = 0usize;
        for x in (popup.x + 1)..(popup.x + popup.width - 1) {
            let cell = &buffer[(x, row)];
            if cell.symbol().trim().is_empty() {
                continue;
            }
            checked += 1;
            assert_eq!(
                cell.style().bg,
                Some(theme::ELEVATED),
                "selected glyph {:?} at x={x} relies on a fill that pixel chrome hides",
                cell.symbol()
            );
            let fg = cell.style().fg.expect("selected glyph has a foreground");
            let ratio = contrast_ratio(fg, theme::ELEVATED);
            assert!(
                ratio >= MIN_SELECTION_CONTRAST,
                "selected glyph {:?} at x={x} has only {ratio:.2}:1 contrast against the card",
                cell.symbol()
            );
        }
        assert!(
            checked >= MIN_SELECTION_GLYPHS,
            "checked only {checked} selected-row glyphs"
        );
    }

    /// The same guarantee for the `⌘` command palette, whose rows are painted
    /// through `Paragraph` and so carry whatever surface their spans name.
    #[test]
    fn command_palette_paints_only_its_own_surfaces() {
        let mut app = sample_app();
        app.input.palette.open();
        let buffer = draw_buffer(&mut app, 100, 30);

        let overlay = palette::overlay_area(buffer.area, &app.input.palette).expect("overlay open");
        let legal = [theme::ELEVATED, theme::ACCENT];

        let mut foreign = 0usize;
        let mut sample = Vec::new();
        let mut unpainted = 0usize;
        for y in (overlay.y + 1)..(overlay.y + overlay.height - 1) {
            for x in (overlay.x + 1)..(overlay.x + overlay.width - 1) {
                let cell = &buffer[(x, y)];
                let Some(bg) = cell.style().bg else { continue };
                if bg == Color::Reset {
                    if !cell.symbol().trim().is_empty() {
                        unpainted += 1;
                    }
                } else if !legal.contains(&bg) {
                    foreign += 1;
                    if sample.len() < 5 {
                        sample.push((x, y, cell.symbol().to_string(), bg));
                    }
                }
            }
        }
        assert_eq!(unpainted, 0, "palette left glyphs without a surface");
        assert_eq!(
            foreign, 0,
            "palette painted {foreign} cells with a foreign surface, e.g. {sample:?}"
        );
    }

    /// Minimum WCAG contrast for selected overlay text against its surface.
    const MIN_SELECTION_CONTRAST: f64 = 4.5;
    /// Guards against a test passing after rendering only a stray glyph.
    const MIN_SELECTION_GLYPHS: usize = 8;

    /// Asserts one selected overlay row carries its emphasis in the foreground.
    ///
    /// Kitty draws a negative-z card above cell backgrounds but below glyphs, so
    /// any selection fill is invisible on a graphical terminal. Every glyph must
    /// therefore sit on the card `surface` and contrast with it.
    fn assert_foreground_selection(
        buffer: &Buffer,
        columns: std::ops::Range<u16>,
        row: u16,
        surface: Color,
        what: &str,
    ) {
        let mut checked = 0usize;
        for x in columns {
            let cell = &buffer[(x, row)];
            if cell.symbol().trim().is_empty() {
                continue;
            }
            checked += 1;
            assert_eq!(
                cell.style().bg,
                Some(surface),
                "{what}: glyph {:?} at x={x} paints a fill that pixel chrome hides",
                cell.symbol()
            );
            let fg = cell.style().fg.unwrap_or_else(|| {
                panic!(
                    "{what}: glyph {:?} at x={x} has no foreground",
                    cell.symbol()
                )
            });
            let ratio = contrast_ratio(fg, surface);
            assert!(
                ratio >= MIN_SELECTION_CONTRAST,
                "{what}: glyph {:?} at x={x} has only {ratio:.2}:1 contrast against {surface:?}",
                cell.symbol()
            );
        }
        assert!(
            checked >= MIN_SELECTION_GLYPHS,
            "{what}: checked only {checked} selected glyphs"
        );
    }

    /// Regression: the `Ctrl+K` selected row used `theme::selected()`, so the
    /// pixel card hid its accent fill and left the near-black foreground on a
    /// dark card. The row must paint the card surface instead and carry the
    /// highlight in the foreground.
    #[test]
    fn command_palette_selection_is_legible_over_pixel_chrome() {
        let mut app = graphical_app();
        app.input.palette.open();
        type_text(&mut app, "copy");
        let buffer = draw_buffer(&mut app, 100, 30);

        let overlay = palette::overlay_area(buffer.area, &app.input.palette).expect("overlay open");
        // The first inner row is the group heading; the selected match follows.
        let row = overlay.y + 2;
        assert_foreground_selection(
            &buffer,
            (overlay.x + 1)..(overlay.x + overlay.width - 1),
            row,
            theme::ELEVATED,
            "command palette",
        );
    }

    /// Fuzzy matches are underlined on the selected row in both modes; only the
    /// row's emphasis moves from a fill to the foreground under pixel chrome.
    #[test]
    fn palette_fuzzy_match_fragments_stay_visible_in_both_modes() {
        for pixel_chrome in [false, true] {
            let mut app = if pixel_chrome {
                graphical_app()
            } else {
                sample_app()
            };
            app.input.palette.open();
            type_text(&mut app, "copy");
            let buffer = draw_buffer(&mut app, 100, 30);

            let overlay =
                palette::overlay_area(buffer.area, &app.input.palette).expect("overlay open");
            let row = overlay.y + 2;
            let selected = app.input.palette.selected_match().expect("selected match");
            let label_start = overlay.x + 1 + 2;

            for (index, ch) in selected.entry.label.chars().enumerate() {
                let cell = &buffer[(label_start + index as u16, row)];
                let matched = selected.label_indices.contains(&index);
                assert_eq!(
                    cell.modifier.contains(Modifier::UNDERLINED),
                    matched,
                    "pixel_chrome={pixel_chrome}: {ch:?} at {index} has the wrong match emphasis"
                );
            }
        }
    }

    #[test]
    fn mission_selection_is_legible_over_pixel_chrome() {
        let mut app = graphical_app();
        let mut worker = AgentTab::new("worker", "subagent");
        worker.session_mut().set_status(TabStatus::Done);
        worker
            .session_mut()
            .push_block(BlockKind::Assistant, "worker result".to_string());
        app.tabs.push(worker);
        app.handle_key(key(KeyCode::F(3), KeyModifiers::NONE));
        let buffer = draw_buffer(&mut app, 120, 40);

        let rect = app.mission_card_rects[0].0;
        assert_foreground_selection(
            &buffer,
            rect.x..rect.right(),
            rect.y,
            theme::PANEL,
            "mission control",
        );
    }

    #[test]
    fn skill_picker_selection_is_legible_over_pixel_chrome() {
        let mut app = app_with_fixture_skill();
        app.set_capabilities(effects::Capabilities {
            kitty_graphics: true,
            cell_size: Some(effects::CellSize {
                width: 8,
                height: 16,
            }),
            ..effects::Capabilities::default()
        });
        app.open_skill_picker();
        let buffer = draw_buffer(&mut app, 120, 40);

        let area = skill_picker_area(&app.layout, &app.input.picker).expect("picker open");
        let row = area.y + 1;
        assert_foreground_selection(
            &buffer,
            (area.x + 1)..(area.x + area.width - 1),
            row,
            theme::ELEVATED,
            "skill picker",
        );
    }

    #[test]
    fn settings_selection_carries_foreground_emphasis_over_pixel_chrome() {
        let mut app = graphical_app();
        app.open_settings();
        let buffer = draw_buffer(&mut app, 120, 40);

        let popup = app
            .input
            .settings
            .as_ref()
            .expect("settings open")
            .popup_area(buffer.area)
            .expect("popup");
        // The first inner row is the "Provider" heading; the selected
        // `provider.name` field follows.
        let row = popup.y + 2;
        // The selected row inherits the popup's PANEL surface: no accent fill of
        // its own, with all emphasis carried by the foreground.
        assert_foreground_selection(
            &buffer,
            (popup.x + 1)..(popup.x + popup.width - 1),
            row,
            theme::PANEL,
            "settings",
        );
        for x in (popup.x + 1)..(popup.x + popup.width - 1) {
            let cell = &buffer[(x, row)];
            if cell.symbol().trim().is_empty() {
                continue;
            }
            assert_eq!(
                cell.style().fg,
                Some(theme::ACCENT),
                "settings: selected glyph {:?} at x={x} keeps its fill-only emphasis",
                cell.symbol()
            );
        }
    }

    /// With pixel chrome off the filled accent bar is still the selection style.
    #[test]
    fn overlays_keep_the_accent_bar_without_pixel_chrome() {
        let mut palette_app = sample_app();
        palette_app.input.palette.open();
        let palette_buffer = draw_buffer(&mut palette_app, 100, 30);
        let overlay = palette::overlay_area(palette_buffer.area, &palette_app.input.palette)
            .expect("palette");
        let label = &palette_buffer[(overlay.x + 1 + 2, overlay.y + 2)];
        assert_eq!(label.style().bg, Some(theme::ACCENT), "palette label");
        assert_eq!(label.style().fg, Some(theme::BG), "palette label");

        let mut settings_app = sample_app();
        settings_app.open_settings();
        let settings_buffer = draw_buffer(&mut settings_app, 120, 40);
        let popup = settings_app
            .input
            .settings
            .as_ref()
            .expect("settings open")
            .popup_area(settings_buffer.area)
            .expect("popup");
        let marker = &settings_buffer[(popup.x + 1, popup.y + 2)];
        assert_eq!(marker.style().bg, Some(theme::ACCENT), "settings marker");
        assert_eq!(marker.style().fg, Some(theme::BG), "settings marker");

        let mut mission_app = sample_app();
        mission_app.handle_key(key(KeyCode::F(3), KeyModifiers::NONE));
        let mission_buffer = draw_buffer(&mut mission_app, 120, 40);
        let card = mission_app.mission_card_rects[0].0;
        let marker = &mission_buffer[(card.x, card.y)];
        assert_eq!(marker.style().bg, Some(theme::ACCENT), "mission marker");
        assert_eq!(marker.style().fg, Some(theme::BG), "mission marker");

        let mut picker_app = app_with_fixture_skill();
        picker_app.open_skill_picker();
        let picker_buffer = draw_buffer(&mut picker_app, 120, 40);
        let picker =
            skill_picker_area(&picker_app.layout, &picker_app.input.picker).expect("picker open");
        let marker = &picker_buffer[(picker.x + 1, picker.y + 1)];
        assert_eq!(marker.style().bg, Some(theme::ACCENT), "picker marker");
        assert_eq!(marker.style().fg, Some(theme::BG), "picker marker");
    }

    #[test]
    fn pending_chip_snapshot() {
        let mut app = sample_app();
        app.tabs[0]
            .session_mut()
            .queue_message(QueuedMessage::text("run the tests"));
        app.tabs[0]
            .session_mut()
            .queue_message(QueuedMessage::text("then commit"));

        let text = draw(&mut app, 100, 30);
        insta::assert_snapshot!("composer_pending_chip", text);
    }

    #[test]
    fn skill_picker_surface_snapshot() {
        let mut app = app_with_fixture_skill();
        app.deps.workspace = PathBuf::from("/work/project");
        app.tabs[0]
            .session_mut()
            .set_session_id("018f0a2c-1234-7abc-9def-0123456789ab".to_string());
        app.tabs[0]
            .session_mut()
            .set_session_dir(PathBuf::from("/run/brokk/018f0a2c"));
        app.trust.git_branch = "main".to_string();
        app.open_skill_picker();
        let text = draw(&mut app, 120, 40);
        insta::assert_snapshot!("surface_skill_picker_120x40", text);
    }

    #[test]
    fn markdown_line_wrapping_preserves_span_text() {
        let line = Line::from(vec![
            Span::styled("hello ", Style::default()),
            Span::styled("world", Style::default()),
        ]);
        let rows = wrap_line_spans(&line, 6);
        let joined: Vec<String> = rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert_eq!(joined, vec!["hello ", "world"]);
    }

    #[test]
    fn frame_80x24_snapshot() {
        let mut app = sample_app();
        let text = draw(&mut app, 80, 24);
        insta::assert_snapshot!("frame_80x24", text);
    }

    #[test]
    fn frame_120x40_snapshot() {
        let mut app = sample_app();
        let text = draw(&mut app, 120, 40);
        insta::assert_snapshot!("frame_120x40", text);
    }

    #[test]
    fn frame_180x50_snapshot() {
        let mut app = sample_app();
        let text = draw(&mut app, 180, 50);
        insta::assert_snapshot!("frame_180x50", text);
    }

    #[test]
    fn frame_60x20_snapshot() {
        let mut app = sample_app();
        let text = draw(&mut app, 60, 20);
        insta::assert_snapshot!("frame_60x20", text);
    }

    #[test]
    fn frame_120x20_snapshot() {
        let mut app = sample_app();
        let text = draw(&mut app, 120, 20);
        insta::assert_snapshot!("frame_120x20", text);
    }

    // The graphical frames prove the desk margin and floating composition at
    // wide (180x50), normal (120x40), narrow (60x20), and short (120x20)
    // sizes. Text-only frames above stay flush and unchanged.
    #[test]
    fn graphical_frame_180x50_snapshot() {
        let mut app = graphical_app();
        let text = draw(&mut app, 180, 50);
        insta::assert_snapshot!("graphical_frame_180x50", text);
    }

    #[test]
    fn graphical_frame_120x40_snapshot() {
        let mut app = graphical_app();
        let text = draw(&mut app, 120, 40);
        insta::assert_snapshot!("graphical_frame_120x40", text);
    }

    #[test]
    fn graphical_frame_80x24_snapshot() {
        let mut app = graphical_app();
        let text = draw(&mut app, 80, 24);
        insta::assert_snapshot!("graphical_frame_80x24", text);
    }

    #[test]
    fn graphical_frame_120x20_snapshot() {
        let mut app = graphical_app();
        let text = draw(&mut app, 120, 20);
        insta::assert_snapshot!("graphical_frame_120x20", text);
    }

    #[test]
    fn graphical_frame_60x20_snapshot() {
        let mut app = graphical_app();
        let text = draw(&mut app, 60, 20);
        insta::assert_snapshot!("graphical_frame_60x20", text);
    }

    #[test]
    fn top_rail_idle_snapshot() {
        let mut app = graphical_app();
        let rail = rail_text(&mut app, 120, 40);
        assert_eq!(app.layout.top_rail.height, 1);
        insta::assert_snapshot!("top_rail_idle_120x40", rail);
    }

    #[test]
    fn top_rail_hover_snapshot() {
        let mut app = graphical_app();
        app.tabs.push(AgentTab::new("researcher", "subagent"));
        let _ = draw(&mut app, 120, 40);
        let _ = draw(&mut app, 120, 40);
        let hover = app.tab_hitboxes[1].0;
        app.hover_tab_index = Some(1);
        app.hover_tab_rect = Some(hover);
        // One frame plans the hover pill, the next applies it after debounce.
        let _ = rail_text(&mut app, 120, 40);
        let rail = rail_text(&mut app, 120, 40);
        assert!(
            app.chrome()
                .layer()
                .placements()
                .any(|placement| placement.key.0 == graphics::CHROME_HOVER_TAB_KEY),
            "the hover pill is planned on the shared chrome layer"
        );
        insta::assert_snapshot!("top_rail_hover_120x40", rail);
    }

    #[test]
    fn top_rail_active_subagent_snapshot() {
        let mut app = graphical_app();
        app.tabs.push(AgentTab::new("researcher", "subagent"));
        app.active_tab = 1;
        let rail = rail_text(&mut app, 120, 40);
        assert_eq!(app.layout.top_rail.height, 1);
        insta::assert_snapshot!("top_rail_active_120x40", rail);
    }

    #[test]
    fn top_rail_long_names_snapshot() {
        let mut app = graphical_app();
        app.tabs.push(AgentTab::new(
            "long-running-researcher",
            "parallel researcher with a long role",
        ));
        let rail = rail_text(&mut app, 120, 40);
        insta::assert_snapshot!("top_rail_long_names_120x40", rail);
    }

    #[test]
    fn top_rail_many_tabs_snapshot() {
        let mut app = graphical_app();
        for index in 0..8 {
            app.tabs
                .push(AgentTab::new(format!("worker-{index}"), "subagent"));
        }
        let rail = rail_text(&mut app, 100, 24);
        insta::assert_snapshot!("top_rail_many_tabs_100x24", rail);
    }

    #[test]
    fn top_rail_narrow_snapshot() {
        let mut app = graphical_app();
        app.tabs.push(AgentTab::new("researcher", "subagent"));
        let rail = rail_text(&mut app, 48, 20);
        insta::assert_snapshot!("top_rail_narrow_48x20", rail);
    }

    fn conversation_app() -> App {
        let mut app = sample_app();
        app.tabs[0].session_mut().clear_transcript();
        app.tabs[0].session_mut().push_block(
            BlockKind::User,
            "Summarise the repo and show a table".to_string(),
        );
        app.tabs[0].session_mut().push_block(BlockKind::Assistant, "# Ship report 🚀\n\nBrokk **streams** answers and renders `inline code`.\n\n- fast sandboxed bash\n- [docs](https://example.com)\n\n| Surface | State |\n| --- | --- |\n| trust | ✅ live |\n| composer | ✅ ready |\n\n```rust\nfn main() {\n    println!(\"hello\");\n}\n```\n\n> Everything stays calm under pressure.\n"
                .to_string());
        app.tabs[0].session_mut().push_block(
            BlockKind::Tool,
            "$ rg --files\n  ✓ exit 0 · 812 bytes · 24 lines\n  src/main.rs\n  src/tui/mod.rs"
                .to_string(),
        );
        app.tabs[0].session_mut().seed_telemetry(TelemetrySeed {
            tokens_in: 46_900,
            tokens_out: 8_200,
            cached_tokens: Some(40_600),
            context_used: 55_100,
            turns_used: 14,
            elapsed: Duration::from_secs(10),
        });
        app.tabs[0].session_mut().set_turn_cap(50);
        app
    }

    #[test]
    fn conversation_surface_snapshot() {
        let mut app = conversation_app();
        let text = draw(&mut app, 120, 40);
        insta::assert_snapshot!("surface_conversation_120x40", text);
    }

    fn component_app(body: &str) -> App {
        let mut app = sample_app();
        app.tabs[0].session_mut().clear_transcript();
        app.tabs[0]
            .session_mut()
            .push_block(BlockKind::Assistant, body.to_string());
        app
    }

    fn code_card_body() -> &'static str {
        "Here is the entry point:\n\n```rust title=src/main.rs\nfn main() {\n    let greeting = \"hello\";\n    println!(\"{greeting}\");\n}\n```\n"
    }

    fn diff_card_body() -> &'static str {
        "Change summary:\n\n```diff\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,3 +1,3 @@\n fn main() {\n-    old_call();\n+    new_call();\n }\n```\n"
    }

    fn table_body() -> &'static str {
        "| Component | State | Notes |\n| :--- | :---: | ---: |\n| code cards | ready | long cells wrap inside the available width |\n| diffs | ready | added and removed rows keep a quiet gutter |\n| tables | ready | alignment and row separation stay readable |\n"
    }

    #[test]
    fn code_card_snapshots_at_narrow_and_wide_widths() {
        let mut narrow = component_app(code_card_body());
        insta::assert_snapshot!("code_card_60x24", draw(&mut narrow, 60, 24));
        let mut wide = component_app(code_card_body());
        insta::assert_snapshot!("code_card_120x30", draw(&mut wide, 120, 30));
    }

    #[test]
    fn diff_card_snapshots_at_narrow_and_wide_widths() {
        let mut narrow = component_app(diff_card_body());
        insta::assert_snapshot!("diff_card_60x24", draw(&mut narrow, 60, 24));
        let mut wide = component_app(diff_card_body());
        insta::assert_snapshot!("diff_card_120x30", draw(&mut wide, 120, 30));
    }

    #[test]
    fn table_snapshots_at_narrow_and_wide_widths() {
        let mut narrow = component_app(table_body());
        insta::assert_snapshot!("table_60x24", draw(&mut narrow, 60, 24));
        let mut wide = component_app(table_body());
        insta::assert_snapshot!("table_120x30", draw(&mut wide, 120, 30));
    }

    fn tool_run_app(cards: Vec<ToolCard>) -> App {
        let mut app = sample_app();
        let tab = &mut app.tabs[0];
        tab.session_mut().clear_transcript();
        for card in cards {
            tab.session_mut().push_tool_card(card, String::new());
        }
        app
    }

    fn tool_row_hitbox(app: &App, key: &str) -> Hitbox {
        app.transcript_hitboxes
            .iter()
            .find(|hitbox| {
                matches!(&hitbox.action, HitboxAction::Expand { key: k } if k == key)
                    || matches!(&hitbox.action, HitboxAction::Collapse { key: k } if k == key)
            })
            .cloned()
            .expect("tool row hitbox")
    }

    #[test]
    fn clicking_a_tool_row_expands_only_that_call() {
        let mut app = tool_run_app(vec![
            completed_tool_card("call-a", "cargo test", 2, 0),
            completed_tool_card("call-b", "rg --files", 24, 0),
        ]);
        draw(&mut app, 120, 40);

        let text = app.rendered_rows.join("\n");
        assert!(!text.contains("$ cargo test"), "{text}");
        assert!(!text.contains("$ rg --files"), "{text}");

        let row = tool_row_hitbox(&app, "call-b");
        assert_eq!(click(&mut app, &row), AppAction::None);
        assert!(app.tabs[0].transcript_snapshot().is_expanded("call-b"));
        assert!(!app.tabs[0].transcript_snapshot().is_expanded("call-a"));

        let text = draw(&mut app, 120, 40);
        assert!(text.contains("$ rg --files"), "{text}");
        assert!(!text.contains("$ cargo test"), "{text}");
    }

    #[test]
    fn toggling_a_tool_row_leaves_neighbouring_narration_untouched() {
        let mut app = sample_app();
        app.tabs[0].session_mut().clear_transcript();
        app.tabs[0]
            .session_mut()
            .push_block(BlockKind::Assistant, "before narration");
        for card in [
            completed_tool_card("call-a", "cargo test", 2, 0),
            completed_tool_card("call-b", "rg --files", 24, 0),
        ] {
            app.tabs[0]
                .session_mut()
                .push_tool_card(card, String::new());
        }
        app.tabs[0]
            .session_mut()
            .push_block(BlockKind::Notice, "after narration");

        draw(&mut app, 120, 40);
        let row = tool_row_hitbox(&app, "call-a");
        let _ = click(&mut app, &row);
        let artifact = build_transcript_rows(&app.tabs[0], 120);
        let text = artifact.plain_rows().join("\n");

        assert!(text.contains("before narration"), "{text}");
        assert!(text.contains("after narration"), "{text}");
        assert!(text.contains("$ cargo test"), "{text}");
    }

    #[test]
    fn dragging_across_a_tool_row_copies_instead_of_expanding() {
        let mut app = tool_run_app(vec![
            completed_tool_card("call-a", "cargo test", 2, 0),
            completed_tool_card("call-b", "rg --files", 24, 0),
        ]);
        draw(&mut app, 120, 40);
        let row = tool_row_hitbox(&app, "call-a");

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row.rect.x,
            row: row.rect.y,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: row.rect.right().saturating_sub(1),
            row: row.rect.y,
            modifiers: KeyModifiers::NONE,
        });
        let action = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: row.rect.right().saturating_sub(1),
            row: row.rect.y,
            modifiers: KeyModifiers::NONE,
        });

        assert!(
            matches!(action, AppAction::Copy(_)),
            "a drag must copy, got {action:?}"
        );
        assert!(
            app.tabs[0].transcript_snapshot().expanded_calls.is_empty(),
            "drag-selection must win over the row's expand hitbox"
        );
    }

    #[test]
    fn keyboard_traversal_reaches_tool_row_toggles() {
        let mut app = tool_run_app(vec![
            completed_tool_card("call-a", "cargo test", 2, 0),
            completed_tool_card("call-b", "rg --files", 24, 0),
        ]);
        draw(&mut app, 120, 40);

        let targets = app.transcript_focus_targets();
        assert!(
            targets
                .iter()
                .any(|hitbox| matches!(hitbox.action, HitboxAction::Expand { .. })),
            "tool rows must be keyboard reachable: {targets:#?}"
        );
    }

    #[test]
    fn tool_card_snapshots_cover_running_success_failure_collapsed_and_expanded() {
        let mut running = tool_card_app(
            ToolCard::new("call-running", "cargo test --quiet", 120)
                .with_fixed_elapsed(Duration::from_millis(1200)),
        );
        insta::assert_snapshot!("tool_card_running_120x30", draw(&mut running, 120, 30));

        let mut success_card = ToolCard::new("call-success", "rg --files src", 120)
            .with_fixed_elapsed(Duration::from_millis(400));
        success_card.finish(tool_outcome_with_lines(3, 0));
        let mut success = tool_card_app(success_card);
        insta::assert_snapshot!(
            "tool_card_quiet_success_120x30",
            draw(&mut success, 120, 30)
        );

        let mut failure = tool_card_app(completed_tool_card("call-failure", "cargo test", 2, 101));
        insta::assert_snapshot!("tool_card_failure_120x30", draw(&mut failure, 120, 30));

        let mut failure_tail =
            tool_card_app(completed_tool_card("call-failure-tail", "seq 10", 10, 101));
        insta::assert_snapshot!(
            "tool_card_failure_tail_120x30",
            draw(&mut failure_tail, 120, 30)
        );

        let mut failure_huge =
            tool_card_app(completed_tool_card("call-failure-huge", "seq 30", 30, 101));
        insta::assert_snapshot!(
            "tool_card_failure_huge_120x30",
            draw(&mut failure_huge, 120, 30)
        );

        let mut pointer_card = ToolCard::new("call-pointer", "cargo test", 120)
            .with_fixed_elapsed(Duration::from_millis(2500));
        let mut pointer_outcome = tool_outcome_with_lines(20, 101);
        pointer_outcome.inline = false;
        pointer_outcome.path = Some(PathBuf::from("/tmp/session/output/42.log"));
        pointer_card.finish(pointer_outcome);
        let mut pointer = tool_card_app(pointer_card);
        insta::assert_snapshot!("tool_card_pointer_120x30", draw(&mut pointer, 120, 30));

        let mut empty = tool_card_app(completed_tool_card("call-empty", "false", 0, 101));
        insta::assert_snapshot!("tool_card_empty_120x30", draw(&mut empty, 120, 30));

        let retry_card = completed_tool_card("call-retry", "cargo test", 2, 101);
        let retry_call =
            RetryCall::new("call-retry", "cargo test", tool_outcome_with_lines(2, 101));
        let mut retry = tool_card_app(retry_card);
        retry.tabs[0].session_mut().record_retry(retry_call);
        insta::assert_snapshot!("tool_card_retry_120x30", draw(&mut retry, 120, 30));

        let mut expanded_card = ToolCard::new("call-expanded", "rg --files src", 120)
            .with_fixed_elapsed(Duration::from_millis(400));
        expanded_card.finish(tool_outcome_with_lines(3, 0));
        let mut expanded = tool_card_app(expanded_card);
        expanded.tabs[0].session_mut().expand_call("call-expanded");
        insta::assert_snapshot!(
            "tool_card_row_expanded_120x40",
            draw(&mut expanded, 120, 40)
        );

        let mut full_card = ToolCard::new("call-full", "seq 30", 120)
            .with_fixed_elapsed(Duration::from_millis(400));
        full_card.finish(tool_outcome_with_lines(30, 0));
        let mut full = tool_card_app(full_card);
        full.tabs[0]
            .session_mut()
            .expand_call("call-full".to_string());
        insta::assert_snapshot!("tool_card_expanded_full_120x40", draw(&mut full, 120, 40));

        let mut narrow_card = ToolCard::new(
            "call-narrow",
            "rg --files --hidden --glob '!target' --glob '!node_modules' src tests",
            120,
        )
        .with_fixed_elapsed(Duration::from_millis(300));
        narrow_card.finish(tool_outcome_with_lines(24, 0));
        let mut narrow = tool_card_app(narrow_card);
        insta::assert_snapshot!(
            "tool_card_quiet_success_narrow_60x24",
            draw(&mut narrow, 60, 24)
        );
    }

    #[test]
    fn described_tool_card_snapshots_cover_wide_narrow_and_expanded() {
        let described_card = || {
            let mut card = ToolCard::new("call-described", "git reset --hard origin/main", 120)
                .with_description("Discard all local changes and match remote main")
                .with_fixed_elapsed(Duration::from_millis(400));
            card.finish(tool_outcome_with_lines(3, 0));
            card
        };

        let mut wide = tool_card_app(described_card());
        insta::assert_snapshot!("tool_card_described_120x30", draw(&mut wide, 120, 30));

        let mut narrow = tool_card_app(described_card());
        insta::assert_snapshot!(
            "tool_card_described_narrow_60x24",
            draw(&mut narrow, 60, 24)
        );

        let mut expanded = tool_card_app(described_card());
        expanded.tabs[0]
            .session_mut()
            .expand_call("call-described".to_string());
        insta::assert_snapshot!(
            "tool_card_described_expanded_120x40",
            draw(&mut expanded, 120, 40)
        );

        let mut expanded_narrow = tool_card_app(described_card());
        expanded_narrow.tabs[0]
            .session_mut()
            .expand_call("call-described".to_string());
        insta::assert_snapshot!(
            "tool_card_described_expanded_narrow_60x24",
            draw(&mut expanded_narrow, 60, 24)
        );
    }

    #[test]
    fn tool_run_snapshots_cover_collapsed_expanded_mixed_failure_single_and_narrow() {
        let run_app = |count: usize| {
            let cards = (0..count)
                .map(|index| {
                    completed_tool_card(
                        &format!("call-{index}"),
                        &format!("command {index} --flag"),
                        2,
                        0,
                    )
                })
                .collect();
            tool_run_app(cards)
        };

        let mut collapsed = run_app(3);
        insta::assert_snapshot!("tool_run_collapsed_120x40", draw(&mut collapsed, 120, 40));

        let mut expanded = run_app(3);
        expanded.tabs[0]
            .session_mut()
            .expand_call("call-1".to_string());
        insta::assert_snapshot!("tool_run_expanded_120x40", draw(&mut expanded, 120, 40));

        let mut mixed = sample_app();
        mixed.tabs[0].session_mut().clear_transcript();
        for card in [
            completed_tool_card("first-a", "cargo check", 2, 0),
            completed_tool_card("first-b", "cargo clippy", 2, 0),
        ] {
            mixed.tabs[0]
                .session_mut()
                .push_tool_card(card, String::new());
        }
        mixed.tabs[0].session_mut().push_block(
            BlockKind::Assistant,
            "Narration between the runs.".to_string(),
        );
        for card in [
            completed_tool_card("second-a", "rg --files", 24, 0),
            completed_tool_card("second-b", "git status", 2, 0),
        ] {
            mixed.tabs[0]
                .session_mut()
                .push_tool_card(card, String::new());
        }
        insta::assert_snapshot!("tool_run_mixed_narration_120x40", draw(&mut mixed, 120, 40));

        let mut failure = sample_app();
        failure.tabs[0].session_mut().clear_transcript();
        for card in [
            completed_tool_card("call-0", "command 0 --flag", 2, 0),
            completed_tool_card("call-1", "cargo test", 2, 101),
            completed_tool_card("call-2", "command 2 --flag", 2, 0),
        ] {
            failure.tabs[0]
                .session_mut()
                .push_tool_card(card, String::new());
        }
        insta::assert_snapshot!("tool_run_failure_120x40", draw(&mut failure, 120, 40));

        let mut single = run_app(1);
        insta::assert_snapshot!("tool_run_single_120x30", draw(&mut single, 120, 30));

        let narrow_cards = (0..3)
            .map(|index| {
                completed_tool_card(
                    &format!("narrow-{index}"),
                    "rg --files --hidden --glob '!target' --glob '!node_modules' src tests",
                    24,
                    0,
                )
            })
            .collect();
        let mut narrow = tool_run_app(narrow_cards);
        insta::assert_snapshot!("tool_run_narrow_60x24", draw(&mut narrow, 60, 24));
    }

    #[test]
    fn code_card_copy_hitbox_copies_exact_code_through_the_registry() {
        let code = "fn main() {\n    let greeting = \"hello\";\n    println!(\"{greeting}\");\n}";
        let mut app = component_app(&format!("```rust title=src/main.rs\n{code}\n```\n"));
        let _ = draw(&mut app, 100, 30);

        let hit = app
            .transcript_hitboxes
            .iter()
            .find(|hitbox| matches!(hitbox.action, HitboxAction::Copy(_)))
            .cloned()
            .expect("code card copy hitbox");
        assert_eq!(hit.action, HitboxAction::Copy(code.to_string()));
        assert_eq!(
            app.interaction
                .hit(hit.rect.x, hit.rect.y)
                .map(|hit| &hit.action),
            Some(&HitboxAction::Copy(code.to_string()))
        );

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.rect.x,
            row: hit.rect.y,
            modifiers: KeyModifiers::NONE,
        });
        let action = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: hit.rect.x,
            row: hit.rect.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(action, AppAction::Copy(code.to_string()));

        let rendered = app.rendered_rows.join("\n");
        assert!(!rendered.contains('\u{1b}'), "escape sequence in rows");
        assert!(
            !rendered.contains("```"),
            "fence leaked into visible transcript"
        );
    }

    #[test]
    fn error_and_status_surface_snapshot() {
        let mut app = sample_app();
        app.tabs[0].session_mut().clear_transcript();
        app.tabs[0].session_mut().push_block(
            BlockKind::Error,
            "provider returned HTTP 500: upstream overloaded".to_string(),
        );
        app.tabs[0].session_mut().push_block(
            BlockKind::Error,
            "network connection timed out while contacting the API".to_string(),
        );
        app.set_status("error: provider returned HTTP 500", Duration::from_secs(30));
        let text = draw(&mut app, 120, 24);
        insta::assert_snapshot!("surface_error_status_120x24", text);
    }

    #[test]
    fn unchanged_frames_reuse_the_transcript_cache() {
        let mut app = conversation_app();
        let _ = draw(&mut app, 120, 40);
        let parses = app.transcript_render_count();
        assert!(parses > 0);
        for _ in 0..5 {
            let _ = draw(&mut app, 120, 40);
        }
        assert_eq!(
            app.transcript_render_count(),
            parses,
            "an unchanged transcript must not be re-parsed"
        );
    }

    #[test]
    fn tab_switch_and_resize_never_show_stale_rows() {
        let mut app = conversation_app();
        let _ = draw(&mut app, 120, 40);
        let before = app.transcript_render_count();

        let mut other = AgentTab::new("researcher", "subagent");
        other.session_mut().push_block(
            BlockKind::Notice,
            "subagent transcript must render immediately".to_string(),
        );
        app.tabs.push(other);
        app.activate_tab(1);
        let text = draw(&mut app, 120, 40);
        assert!(text.contains("subagent transcript"), "{text}");
        let after_tab = app.transcript_render_count();
        assert!(after_tab > before);

        let _ = draw(&mut app, 90, 30);
        assert!(
            app.transcript_render_count() > after_tab,
            "a resize must invalidate the cached width"
        );
    }

    #[test]
    fn errors_are_classified_for_calm_distinct_headers() {
        assert_eq!(
            error_kind("network connection timed out"),
            ("⇅", "NETWORK ERROR")
        );
        assert_eq!(
            error_kind("provider returned HTTP 500"),
            ("◆", "PROVIDER ERROR")
        );
        assert_eq!(
            error_kind("sandbox failed to start"),
            ("⚙", "HARNESS ERROR")
        );
        assert_eq!(error_kind("something odd"), ("✖", "ERROR"));
    }

    #[test]
    fn streaming_reparse_is_throttled_to_a_bounded_rate() {
        let mut cache = TranscriptCache::default();
        let start = Instant::now();
        let key = TranscriptCacheKey {
            tab: 0,
            width: 40,
            revision: 1,
            blocks: 1,
            streaming: 4,
            elapsed_secs: 0,
            cell_width: 8,
            cell_height: 16,
            busy: false,
        };
        let _ = cache.artifact(key, start, || {
            TranscriptArtifact::from_rows(vec![plain_row("a", theme::text())])
        });
        assert_eq!(cache.parses, 1);

        // Same state: no work at all.
        let _ = cache.artifact(
            key,
            start + Duration::from_millis(1),
            TranscriptArtifact::default,
        );
        assert_eq!(cache.parses, 1);

        // Rapid deltas inside the window reuse the previous rows.
        let next = TranscriptCacheKey {
            revision: 2,
            streaming: 5,
            ..key
        };
        let _ = cache.artifact(
            next,
            start + Duration::from_millis(10),
            TranscriptArtifact::default,
        );
        assert_eq!(cache.parses, 1, "rapid deltas must not reparse");
        let _ = cache.artifact(
            next,
            start + Duration::from_millis(20),
            TranscriptArtifact::default,
        );
        assert_eq!(cache.parses, 1);

        // Once the window has elapsed, the freshest text is parsed.
        let _ = cache.artifact(next, start + Duration::from_millis(50), || {
            TranscriptArtifact::from_rows(vec![plain_row("b", theme::text())])
        });
        assert_eq!(cache.parses, 2);
        assert_eq!(cache.artifact.rows.len(), 1);
    }

    #[test]
    fn scroll_position_is_preserved_while_streaming() {
        let mut app = sample_app();
        app.tabs[0].session_mut().clear_transcript();
        app.tabs[0].session_mut().push_block(
            BlockKind::User,
            (0..80)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let _ = draw(&mut app, 100, 24);
        assert!(app.scroll > 10);
        app.scroll_by(-5);
        let reading_at = app.scroll;
        assert!(!app.is_following_tail());

        app.apply_agent_event(
            app.tabs[0].id,
            AgentEvent::TextDelta("new token ".to_string()),
        );
        let _ = draw(&mut app, 100, 24);

        assert_eq!(
            app.scroll, reading_at,
            "reading history must not be yanked to the tail"
        );
    }

    #[test]
    fn trust_copy_hitbox_click_copies_the_full_value() {
        let mut app = sample_app();
        let _ = draw(&mut app, 180, 50);

        let hit = app
            .trust_copy_hitboxes
            .iter()
            .find(|hit| hit.field == crate::tui::trust_panel::CopyField::SessionGuid)
            .cloned()
            .expect("session GUID copy affordance");

        let action = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.rect.x + 1,
            row: hit.rect.y,
            modifiers: KeyModifiers::NONE,
        });

        assert_eq!(
            action,
            AppAction::Copy(
                app.tabs[0]
                    .transcript_snapshot()
                    .telemetry()
                    .session_id
                    .to_string()
            )
        );
        assert_eq!(
            app.trust_copy_focus,
            Some(crate::tui::trust_panel::CopyField::SessionGuid)
        );
        assert!(app.status.as_ref().unwrap().text.contains("copied"));
    }

    #[test]
    fn trust_copy_keyboard_focus_cycles_and_copies() {
        let mut app = sample_app();
        let _ = draw(&mut app, 180, 50);

        assert_eq!(
            app.handle_key(key(KeyCode::F(6), KeyModifiers::NONE)),
            AppAction::None
        );
        assert_eq!(
            app.trust_copy_focus,
            Some(crate::tui::trust_panel::CopyField::SessionGuid)
        );
        assert_eq!(
            app.handle_key(key(KeyCode::Char('y'), KeyModifiers::CONTROL)),
            AppAction::Copy(
                app.tabs[0]
                    .transcript_snapshot()
                    .telemetry()
                    .session_id
                    .to_string()
            )
        );

        app.handle_key(key(KeyCode::F(6), KeyModifiers::NONE));
        assert_eq!(
            app.trust_copy_focus,
            Some(crate::tui::trust_panel::CopyField::SessionTemp)
        );
        assert_eq!(
            app.handle_key(key(KeyCode::Char('y'), KeyModifiers::CONTROL)),
            AppAction::Copy(
                app.tabs[0]
                    .transcript_snapshot()
                    .telemetry()
                    .session_dir
                    .display()
                    .to_string()
            )
        );

        app.handle_key(key(KeyCode::F(6), KeyModifiers::NONE));
        assert_eq!(app.trust_copy_focus, None);
    }

    #[test]
    fn skill_invocations_are_recorded_for_the_trust_rail() {
        let mut app = sample_app();
        app.note_skill_invoked("deploy", "user");
        app.note_skill_invoked("review", "workspace");
        app.note_skill_invoked("deploy", "workspace");

        assert_eq!(
            app.active_trust().telemetry.skills,
            vec![("deploy".to_string(), 'W'), ("review".to_string(), 'W')]
        );
    }

    #[test]
    fn key_event_release_is_ignored() {
        let mut app = sample_app();
        let event = KeyEvent {
            code: KeyCode::Char('x'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: crossterm::event::KeyEventState::NONE,
        };
        assert_eq!(app.handle_key(event), AppAction::None);
        assert_eq!(app.composer.text(), "");
    }

    /// Provider that blocks its first turn until the test releases it, then
    /// answers every turn with a streamed line.
    struct ScriptedProvider {
        requests: Mutex<Vec<ProviderRequest>>,
        release: Notify,
    }

    impl ScriptedProvider {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                release: Notify::new(),
            })
        }

        fn count(&self) -> usize {
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len()
        }

        fn user_messages(&self) -> Vec<String> {
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .map(|request| {
                    request
                        .messages
                        .iter()
                        .rev()
                        .find(|message| message.role == crate::provider::Role::User)
                        .map(|message| message.content.clone())
                        .unwrap_or_default()
                })
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl Provider for ScriptedProvider {
        fn name(&self) -> &str {
            "scripted"
        }

        fn context_window(&self) -> usize {
            200_000
        }

        async fn stream(
            &self,
            request: ProviderRequest,
            tx: mpsc::Sender<anyhow::Result<StreamEvent>>,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            let turn = {
                let mut requests = self
                    .requests
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                requests.push(request);
                requests.len()
            };
            if turn == 1 {
                let _ = tx
                    .send(Ok(StreamEvent::TextDelta("first answer".to_string())))
                    .await;
                self.release.notified().await;
            } else {
                let _ = tx
                    .send(Ok(StreamEvent::TextDelta(format!("answer {turn}"))))
                    .await;
            }
            let _ = tx.send(Ok(StreamEvent::Done)).await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn queued_message_runs_after_done_with_a_scripted_provider() {
        let provider = ScriptedProvider::new();
        let mut deps = fixed_deps();
        deps.provider_factory = {
            let provider = provider.clone();
            Arc::new(move |_, _| Ok(provider.clone() as Arc<dyn Provider>))
        };
        let mut app = App::new(deps);
        let (tx, mut rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();

        app.start_turn_in(app.tabs[0].id, "first".to_string(), &tx)
            .unwrap();
        for _ in 0..100 {
            if provider.count() >= 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(provider.count(), 1);
        assert!(app.tabs[0].is_busy());

        let attached = app
            .attach_image_bytes(&png_bytes(6, 4), Some("image/png"))
            .unwrap();
        type_text(&mut app, "second");
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(action, AppAction::None);
        assert_eq!(app.tabs[0].transcript_snapshot().queued_count(), 1);
        assert_eq!(
            app.tabs[0]
                .transcript_snapshot()
                .queued_front()
                .unwrap()
                .attachments
                .len(),
            1
        );
        assert_eq!(provider.count(), 1, "no second concurrent turn");
        assert!(app.composer.is_empty());

        provider.release.notify_one();
        let mut done = false;
        while !done {
            let (index, event) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("first turn timed out")
                .expect("ui channel closed");
            done = matches!(event, AgentEvent::Done);
            app.apply_agent_event(index, event);
        }
        assert!(!app.tabs[0].transcript_snapshot().has_queued_messages());

        let dispatches = app.drain_pending_dispatches();
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0].0, app.tabs[0].id);
        assert_eq!(dispatches[0].1.text, "second");
        assert_eq!(dispatches[0].1.attachments, vec![attached]);
        for (index, message) in dispatches {
            app.start_turn_in_with_attachments(index, message.text, message.attachments, &tx)
                .unwrap();
        }
        let mut done = false;
        while !done {
            let (index, event) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("queued turn timed out")
                .expect("ui channel closed");
            done = matches!(event, AgentEvent::Done);
            app.apply_agent_event(index, event);
        }

        assert_eq!(provider.count(), 2);
        assert_eq!(
            provider.user_messages(),
            vec!["first".to_string(), "second".to_string()]
        );
        let requests = provider
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sent = requests[1]
            .messages
            .iter()
            .find(|message| {
                message.role == crate::provider::Role::User && message.content == "second"
            })
            .unwrap();
        assert_eq!(sent.attachments.len(), 1);
        assert_eq!(sent.attachments[0].mime, "image/png");
        let transcript = std::fs::read_to_string(app.deps.session.transcript_path()).unwrap();
        assert!(
            transcript.contains("\"type\":\"attachment\""),
            "{transcript}"
        );
        assert!(
            !transcript.contains(&sent.attachments[0].data_base64),
            "no image bytes in transcript"
        );
        assert!(app.drain_pending_dispatches().is_empty());
    }
    fn subagent_info(app: &App, id: &str, prompt: &str) -> SubagentTabInfo {
        let root = app.deps.session.dir().join("subagent-tui-tests");
        let session = crate::session::Session::create_in(&root).unwrap();
        let session_id = session.id().to_string();
        let session_dir = session.dir().to_path_buf();
        let (model, context_window, turn_cap) = {
            let config = app
                .deps
                .config
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                config.provider.model.clone(),
                config.provider.context_window,
                config.session_turn_cap,
            )
        };
        let runtime = AgentRuntime::new(
            AgentParams {
                provider_factory: app.deps.provider_factory.clone(),
                sandbox: app.deps.sandbox.clone(),
                session,
                config: app.deps.config.clone(),
                initial_context: crate::prompt::initial_context(
                    &app.deps.instructions,
                    &crate::prompt::empty_catalog(),
                ),
                skills_catalog: crate::prompt::empty_catalog(),
            },
            "You are Brokk.",
        );
        SubagentTabInfo {
            id: id.to_string(),
            name: crate::subagent::derive_name(prompt),
            role: "subagent".to_string(),
            prompt: prompt.to_string(),
            runtime,
            cancel: CancellationToken::new(),
            session_id,
            session_dir,
            model,
            context_window,
            turn_cap,
        }
    }

    #[test]
    fn spawning_a_subagent_adds_a_tab_and_streams_its_events_there() {
        let mut app = sample_app();
        let info = subagent_info(&app, "job-1", "summarize the repository layout");
        let name = info.name.clone();
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));

        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.tabs[0].transcript_snapshot().name, "main");
        assert_eq!(app.tabs[1].transcript_snapshot().name, name);
        assert_eq!(app.tabs[1].transcript_snapshot().role, "subagent");
        assert_eq!(app.tabs[1].transcript_snapshot().status, TabStatus::Running);
        assert!(app.tabs[1].transcript_snapshot().runtime().is_some());
        assert!(app.tabs[1].transcript_snapshot().is_running());
        assert_eq!(
            app.tabs[1].transcript_snapshot().blocks[0].kind,
            BlockKind::User
        );

        app.apply_subagent_event(SubagentUiEvent::Event {
            id: "job-1".to_string(),
            event: AgentEvent::TextDelta("streamed from job".to_string()),
        });
        assert_eq!(
            app.tabs[1].transcript_snapshot().streaming,
            Some("streamed from job")
        );
        assert!(app.tabs[0].transcript_snapshot().streaming.is_none());
        app.activate_tab(1);
        let text = draw(&mut app, 120, 40);
        assert!(text.contains("streamed from job"), "{text}");

        app.apply_subagent_event(SubagentUiEvent::Event {
            id: "job-1".to_string(),
            event: AgentEvent::AssistantComplete("streamed from job".to_string()),
        });
        app.apply_subagent_event(SubagentUiEvent::Event {
            id: "job-1".to_string(),
            event: AgentEvent::Done,
        });
        assert_eq!(app.tabs[1].transcript_snapshot().status, TabStatus::Done);
        assert!(!app.tabs[1].transcript_snapshot().is_running());
    }

    #[test]
    fn subagent_tabs_switch_by_click_and_show_a_status_marker() {
        let mut app = sample_app();
        let info = subagent_info(&app, "job-2", "review the failing tests");
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        let text = draw(&mut app, 140, 40);
        assert!(text.contains('●'), "{text}");

        let target = app.tab_hitboxes[1].0;
        let mouse = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: target.x + 1,
            row: target.y,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(mouse);
        assert_eq!(app.active_tab, 1);

        app.apply_subagent_event(SubagentUiEvent::Event {
            id: "job-2".to_string(),
            event: AgentEvent::Error("provider failed".to_string()),
        });
        let text = draw(&mut app, 140, 40);
        assert!(text.contains('✖'), "{text}");
    }

    #[test]
    fn queued_messages_dispatch_per_subagent_tab() {
        let mut app = sample_app();
        let info = subagent_info(&app, "job-3", "follow up later");
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        app.activate_tab(1);
        app.tabs[1]
            .session_mut()
            .set_cancel_for_test(Some(CancellationToken::new()));

        for ch in "follow up".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let action = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, AppAction::None);
        assert_eq!(app.tabs[1].transcript_snapshot().queued_count(), 1);
        assert!(!app.tabs[0].transcript_snapshot().has_queued_messages());

        app.apply_subagent_event(SubagentUiEvent::Event {
            id: "job-3".to_string(),
            event: AgentEvent::Done,
        });
        let dispatches = app.drain_pending_dispatches();
        assert_eq!(
            dispatches,
            vec![(app.tabs[1].id, QueuedMessage::text("follow up"))]
        );
        assert!(app.drain_pending_dispatches().is_empty());
    }

    #[test]
    fn tab_identity_survives_removing_an_earlier_tab() {
        let mut app = sample_app();
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-a",
            "first worker",
        )));
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-b",
            "second worker",
        )));
        let first = app.tabs[1].id;
        let second = app.tabs[2].id;
        assert_ne!(first, second);

        app.remove_tab(first).unwrap();

        assert_eq!(app.tab_index(first), None);
        assert_eq!(app.tab_index(second), Some(1));
        app.activate_tab_id(second);
        assert_eq!(app.active_tab, 1);

        app.apply_subagent_event(SubagentUiEvent::Event {
            id: "job-b".to_string(),
            event: AgentEvent::TextDelta("still routed".to_string()),
        });
        assert_eq!(
            app.tabs[1].transcript_snapshot().streaming,
            Some("still routed")
        );
    }

    #[test]
    fn late_rail_click_for_a_removed_tab_is_ignored() {
        let mut app = sample_app();
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-a",
            "first worker",
        )));
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-b",
            "second worker",
        )));
        let removed = app.tabs[1].id;
        let survivor = app.tabs[2].id;

        app.activate_tab_id(survivor);
        assert_eq!(app.active_tab, 2);
        app.remove_tab(removed).unwrap();
        assert_eq!(app.tab_index(survivor), Some(1));
        assert_eq!(app.active_tab, 1);

        let stale = Hitbox {
            rect: Rect::new(0, 0, 10, 1),
            action: HitboxAction::ActivateTab(removed),
            priority: PRIORITY_CONTROL,
            z: 1,
        };
        assert_eq!(app.activate_hitbox(&stale), AppAction::None);
        assert_eq!(app.active_tab, 1);
        assert_eq!(app.tabs[app.active_tab].id, survivor);
        assert_eq!(app.tab_index(removed), None);
    }

    #[test]
    fn subagent_events_and_finish_for_a_removed_tab_are_ignored() {
        let mut app = sample_app();
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-a",
            "first worker",
        )));
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-b",
            "second worker",
        )));
        let removed = app.tabs[1].id;
        let survivor = app.tabs[2].id;
        app.remove_tab(removed).unwrap();

        app.apply_subagent_event(SubagentUiEvent::Event {
            id: "job-a".to_string(),
            event: AgentEvent::TextDelta("ghost event".to_string()),
        });
        let finished = app.apply_subagent_event(SubagentUiEvent::Finished {
            id: "job-a".to_string(),
            state: crate::subagent::JobState::Done,
        });

        assert!(finished.is_none());
        assert!(app.tabs.iter().all(|tab| tab.id != removed));
        assert!(app.toasts.is_empty());
        assert_eq!(app.tab_index(survivor), Some(1));

        app.apply_subagent_event(SubagentUiEvent::Event {
            id: "job-b".to_string(),
            event: AgentEvent::TextDelta("still alive".to_string()),
        });
        assert_eq!(
            app.tabs[1].transcript_snapshot().streaming,
            Some("still alive")
        );
    }

    #[tokio::test]
    async fn queued_dispatch_uses_stable_identity_after_an_earlier_tab_is_removed() {
        let mut app = sample_app();
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-a",
            "first worker",
        )));
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-b",
            "second worker",
        )));
        let first = app.tabs[1].id;
        let second = app.tabs[2].id;

        app.activate_tab_id(second);
        app.tabs[2]
            .session_mut()
            .set_cancel_for_test(Some(CancellationToken::new()));
        for ch in "follow b".chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.tabs[2].transcript_snapshot().queued_count(), 1);

        app.apply_agent_event(second, AgentEvent::Done);
        app.remove_tab(first).unwrap();
        assert_eq!(app.tab_index(second), Some(1));

        let (tx, _rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();
        app.dispatch_pending(&tx);

        let tab = app
            .tabs
            .iter()
            .find(|tab| tab.id == second)
            .expect("surviving tab");
        assert!(!tab.transcript_snapshot().has_queued_messages());
        assert!(tab
            .transcript_snapshot()
            .blocks
            .iter()
            .any(|block| block.kind == BlockKind::User && block.body.contains("follow b")));
    }

    #[tokio::test]
    async fn pending_dispatch_for_a_removed_tab_is_dropped() {
        let mut app = sample_app();
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-removed",
            "doomed worker",
        )));
        let removed = app.tabs[1].id;
        app.remove_tab(removed).unwrap();
        app.pending_dispatches
            .push((removed, QueuedMessage::text("ghost dispatch")));

        let (tx, _rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();
        app.dispatch_pending(&tx);

        assert!(app.pending_dispatches.is_empty());
        assert_eq!(app.tabs.len(), 1);
        assert!(app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .all(|block| block.body != "ghost dispatch"));
    }

    #[test]
    fn toast_target_uses_tab_identity_after_reindex_and_falls_back_for_removed_tabs() {
        let mut app = sample_app();
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-a",
            "first worker",
        )));
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-b",
            "second worker",
        )));
        let first = app.tabs[1].id;
        let second = app.tabs[2].id;
        app.remove_tab(first).unwrap();

        app.raise_subagent_toast(second, false);
        let toast = app.toasts.iter().next().unwrap();
        assert_eq!(toast.target_tab, second);

        let _ = draw(&mut app, 120, 40);
        let rect = app.toast_hitboxes[0].0;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 2,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.active_tab, 1);
        assert!(app.toasts.is_empty());

        let removed = app.tabs[1].id;
        app.remove_tab(removed).unwrap();
        app.toasts.push("stale toast", "click me", removed);
        let _ = draw(&mut app, 120, 40);
        let rect = app.toast_hitboxes[0].0;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 2,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.tabs[app.active_tab].transcript_snapshot().name, "main");
        assert!(app.toasts.is_empty());
        assert!(
            app.status
                .as_ref()
                .is_some_and(|status| status.text.contains("main agent")),
            "{:?}",
            app.status
        );
    }

    #[test]
    fn mission_card_target_uses_tab_identity_after_reindex() {
        let mut app = sample_app();
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-a",
            "first worker",
        )));
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-b",
            "second worker",
        )));
        let first = app.tabs[1].id;
        let second = app.tabs[2].id;
        app.remove_tab(first).unwrap();
        assert_eq!(app.tab_index(second), Some(1));

        app.handle_key(key(KeyCode::F(3), KeyModifiers::NONE));
        let _ = draw(&mut app, 120, 40);
        let rect = app.mission_card_rects[1].0;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 2,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        });

        assert_eq!(app.active_tab, 1);
        assert_eq!(app.tabs[app.active_tab].id, second);
    }

    fn spawn_finished_worker(app: &mut App, job: &str, prompt: &str) -> TabId {
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(app, job, prompt)));
        let id = app.tabs.last().unwrap().id;
        app.apply_agent_event(id, AgentEvent::Done);
        id
    }

    fn set_auto_close(app: &mut App, mode: AutoCloseMode) {
        app.deps
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .subagent_auto_close = mode;
    }

    fn tab_deferred(app: &App, id: TabId) -> bool {
        app.tab_index(id)
            .is_some_and(|index| app.tabs[index].transcript_snapshot().auto_close_deferred())
    }

    /// Spawns a subagent and delivers the manager's terminal `Finished` event.
    fn spawn_reported_worker(
        app: &mut App,
        job: &str,
        prompt: &str,
        state: crate::subagent::JobState,
    ) -> TabId {
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(app, job, prompt)));
        let id = app.tabs.last().unwrap().id;
        if state == crate::subagent::JobState::Failed {
            app.apply_agent_event(id, AgentEvent::Error("boom".to_string()));
        }
        app.apply_agent_event(id, AgentEvent::Done);
        app.apply_subagent_event(SubagentUiEvent::Finished {
            id: job.to_string(),
            state,
        });
        id
    }

    /// Spawns, cancels via Esc, and reports a settled (successful-state) job.
    fn spawn_cancelled_worker(app: &mut App, job: &str, prompt: &str) -> TabId {
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(app, job, prompt)));
        let id = app.tabs.last().unwrap().id;
        app.activate_tab(1);
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
        app.activate_tab(0);
        app.apply_agent_event(
            id,
            AgentEvent::Notice(crate::agent::INTERRUPTED_NOTICE.to_string()),
        );
        app.apply_agent_event(id, AgentEvent::Done);
        app.apply_subagent_event(SubagentUiEvent::Finished {
            id: job.to_string(),
            state: crate::subagent::JobState::Done,
        });
        id
    }

    #[test]
    fn auto_close_off_keeps_finished_subagent_tabs() {
        let mut app = sample_app();
        let id = spawn_reported_worker(
            &mut app,
            "job-off",
            "keep me",
            crate::subagent::JobState::Done,
        );

        assert!(app.tab_index(id).is_some());
        assert_eq!(app.tabs.len(), 2);
    }

    #[test]
    fn successful_auto_close_removes_inactive_success_and_keeps_failures() {
        let mut app = sample_app();
        set_auto_close(&mut app, AutoCloseMode::Successful);

        let done = spawn_reported_worker(
            &mut app,
            "job-done",
            "successful worker",
            crate::subagent::JobState::Done,
        );
        assert_eq!(app.tab_index(done), None);

        let failed = spawn_reported_worker(
            &mut app,
            "job-failed",
            "failed worker",
            crate::subagent::JobState::Failed,
        );
        assert!(app.tab_index(failed).is_some());
        assert_eq!(app.tabs.len(), 2);
    }

    #[test]
    fn all_auto_close_removes_both_successful_and_failed_inactive_tabs() {
        let mut app = sample_app();
        set_auto_close(&mut app, AutoCloseMode::All);

        let done = spawn_reported_worker(
            &mut app,
            "job-done",
            "successful worker",
            crate::subagent::JobState::Done,
        );
        let failed = spawn_reported_worker(
            &mut app,
            "job-failed",
            "failed worker",
            crate::subagent::JobState::Failed,
        );

        assert_eq!(app.tab_index(done), None);
        assert_eq!(app.tab_index(failed), None);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tabs[0].transcript_snapshot().name, "main");
    }

    #[test]
    fn main_tab_is_never_auto_closed() {
        let mut app = sample_app();
        set_auto_close(&mut app, AutoCloseMode::All);
        app.tabs[0]
            .session_mut()
            .note_job_state(crate::subagent::JobState::Done);
        app.tabs[0].session_mut().set_status(TabStatus::Done);

        app.apply_agent_event(app.tabs[0].id, AgentEvent::Done);

        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tabs[0].transcript_snapshot().name, "main");
    }

    #[test]
    fn active_finished_tab_is_deferred_until_the_user_switches_away() {
        let mut app = sample_app();
        set_auto_close(&mut app, AutoCloseMode::Successful);
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-active",
            "active worker",
        )));
        let id = app.tabs[1].id;
        app.activate_tab(1);

        app.apply_agent_event(id, AgentEvent::Done);
        app.apply_subagent_event(SubagentUiEvent::Finished {
            id: "job-active".to_string(),
            state: crate::subagent::JobState::Done,
        });

        assert!(app.tab_index(id).is_some(), "active tab is not yanked");
        assert!(tab_deferred(&app, id));

        app.activate_tab(0);

        assert_eq!(app.tab_index(id), None);
        assert_eq!(app.tabs[app.active_tab].transcript_snapshot().name, "main");
    }

    #[tokio::test]
    async fn follow_up_cancels_a_deferred_auto_close() {
        let mut app = sample_app();
        set_auto_close(&mut app, AutoCloseMode::Successful);
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-followup",
            "follow-up worker",
        )));
        let id = app.tabs[1].id;
        app.activate_tab(1);
        app.apply_agent_event(id, AgentEvent::Done);
        app.apply_subagent_event(SubagentUiEvent::Finished {
            id: "job-followup".to_string(),
            state: crate::subagent::JobState::Done,
        });
        assert!(tab_deferred(&app, id));

        let (tx, _rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();
        // The fixture provider fails, but the intent to run a follow-up is what
        // cancels the deferred close.
        let _ = app.start_turn_in(id, "one more thing".to_string(), &tx);

        assert!(!tab_deferred(&app, id));
        assert!(app.tab_index(id).is_some());
    }

    #[tokio::test]
    async fn queued_follow_up_prevents_auto_close_and_starts_its_turn() {
        let provider = ScriptedProvider::new();
        let mut deps = fixed_deps();
        deps.provider_factory = {
            let provider = provider.clone();
            Arc::new(move |_, _| Ok(provider.clone() as Arc<dyn Provider>))
        };
        let mut app = App::new(deps);
        set_auto_close(&mut app, AutoCloseMode::Successful);
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-queue",
            "queued worker",
        )));
        let id = app.tabs[1].id;
        app.tabs[1]
            .session_mut()
            .queue_message(QueuedMessage::text("queued follow-up"));

        app.apply_agent_event(id, AgentEvent::Done);
        app.apply_subagent_event(SubagentUiEvent::Finished {
            id: "job-queue".to_string(),
            state: crate::subagent::JobState::Done,
        });

        assert!(app.tab_index(id).is_some(), "queued work keeps the tab");
        assert_eq!(app.pending_dispatches.len(), 1);
        assert_eq!(app.pending_dispatches[0].0, id);
        assert_eq!(app.pending_dispatches[0].1.text, "queued follow-up");
        assert!(
            app.tabs[1].transcript_snapshot().has_pending_dispatch(),
            "drained queued work is marked pending in the tab session"
        );

        let (tx, _rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();
        app.dispatch_pending(&tx);
        for _ in 0..100 {
            if provider.count() >= 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(provider.count(), 1, "the queued turn actually started");
        assert!(app.tabs[1].is_running());
        assert!(app.pending_dispatches.is_empty());
        assert!(
            !app.tabs[1].transcript_snapshot().has_pending_dispatch(),
            "accepted dispatch clears the pending marker"
        );
        provider.release.notify_one();
    }

    #[test]
    fn cancelled_turns_stay_under_successful_and_close_under_all() {
        let mut successful = sample_app();
        set_auto_close(&mut successful, AutoCloseMode::Successful);
        let id = spawn_cancelled_worker(&mut successful, "job-cancelled", "cancelled worker");
        assert!(
            successful.tab_index(id).is_some(),
            "cancelled is not successful"
        );

        let mut all = sample_app();
        set_auto_close(&mut all, AutoCloseMode::All);
        let id = spawn_cancelled_worker(&mut all, "job-cancelled", "cancelled worker");
        assert_eq!(all.tab_index(id), None);
    }

    #[test]
    fn rejected_follow_up_keeps_the_deferral_and_cancelled_marker() {
        let mut app = sample_app();
        set_auto_close(&mut app, AutoCloseMode::All);
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-rejected",
            "cancelled worker",
        )));
        let id = app.tabs[1].id;
        app.activate_tab(1);
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
        app.apply_agent_event(
            id,
            AgentEvent::Notice(crate::agent::INTERRUPTED_NOTICE.to_string()),
        );
        app.apply_agent_event(id, AgentEvent::Done);
        app.apply_subagent_event(SubagentUiEvent::Finished {
            id: "job-rejected".to_string(),
            state: crate::subagent::JobState::Done,
        });
        assert!(tab_deferred(&app, id));
        assert!(app.tabs[1].transcript_snapshot().interrupted);

        {
            let mut config = app
                .deps
                .config
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            config.provider.vision = false;
        }
        let attachment = test_attachment(&app, "rejected-follow-up", 4, 4);
        let (tx, _rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();
        let error = app
            .start_turn_in_with_attachments(id, "rejected".to_string(), vec![attachment], &tx)
            .unwrap_err();

        assert!(error.to_string().contains("vision"));
        assert!(
            tab_deferred(&app, id),
            "a rejected follow-up must not cancel the deferred close"
        );
        assert!(
            app.tabs[1].transcript_snapshot().interrupted,
            "a rejected follow-up must not clear the cancelled marker"
        );
        assert!(!app.tabs[1].transcript_snapshot().is_running());
    }

    #[test]
    fn auto_close_still_emits_the_subagent_desktop_notification() {
        let mut app = sample_app();
        set_auto_close(&mut app, AutoCloseMode::Successful);
        app.note_focus(false);
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-notify",
            "notify worker",
        )));
        let id = app.tabs[1].id;
        app.apply_agent_event(id, AgentEvent::Done);
        let finished = app
            .apply_subagent_event(SubagentUiEvent::Finished {
                id: "job-notify".to_string(),
                state: crate::subagent::JobState::Done,
            })
            .expect("completion still surfaces after auto-close");
        assert_eq!(app.tab_index(id), None);

        let mut emitter = effects::Effects::new(
            Box::new(effects::RecordingSink::default()),
            effects::Capabilities {
                progress_osc: true,
                focus_reporting: true,
                ..effects::Capabilities::default()
            },
            effects::PixelMode::TextOnly,
            true,
        );
        assert!(app.notify_subagent_finished(&finished, &mut emitter, Instant::now()));

        let notifications: Vec<_> = emitter
            .recording_effects()
            .unwrap()
            .iter()
            .filter_map(|effect| match effect {
                effects::Effect::Notify { title, body } => Some((title.as_str(), body.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            notifications,
            vec![("brokk · notify worker", "subagent done")]
        );
    }

    #[test]
    fn follow_up_completion_auto_closes_even_after_the_job_finished_event() {
        let mut app = sample_app();
        let id = spawn_reported_worker(
            &mut app,
            "job-followup-done",
            "follow-up worker",
            crate::subagent::JobState::Done,
        );
        assert!(app.tab_index(id).is_some());

        set_auto_close(&mut app, AutoCloseMode::Successful);
        app.tabs[1].session_mut().set_status(TabStatus::Running);
        app.apply_agent_event(id, AgentEvent::Done);

        assert_eq!(app.tab_index(id), None);
    }

    #[test]
    fn clicking_a_toast_for_an_auto_closed_tab_focuses_main_with_a_note() {
        let mut app = sample_app();
        set_auto_close(&mut app, AutoCloseMode::Successful);
        let id = spawn_reported_worker(
            &mut app,
            "job-toast",
            "toast worker",
            crate::subagent::JobState::Done,
        );
        assert_eq!(app.tab_index(id), None);
        let toast = app
            .toasts
            .iter()
            .find(|toast| toast.target_tab == id)
            .cloned()
            .expect("completion toast still fires for the auto-closed tab");

        let _ = draw(&mut app, 120, 40);
        let rect = app
            .toast_hitboxes
            .iter()
            .find(|(_, toast_id)| *toast_id == toast.id)
            .expect("toast hitbox")
            .0;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 2,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        });

        assert_eq!(app.tabs[app.active_tab].transcript_snapshot().name, "main");
        assert!(app.toasts.is_empty());
        assert!(
            app.status
                .as_ref()
                .is_some_and(|status| status.text.contains("main agent")),
            "{:?}",
            app.status
        );
    }

    #[test]
    fn ctrl_w_closes_active_finished_subagent_and_prefers_the_left_neighbour() {
        let mut app = sample_app();
        let left = spawn_finished_worker(&mut app, "job-a", "first worker");
        let removed = spawn_finished_worker(&mut app, "job-b", "second worker");
        assert_eq!(app.tabs.len(), 3);

        app.activate_tab(2);
        app.selection.start(Position::new(0, 0));
        app.transcript_focus = Some(0);
        assert_eq!(
            app.handle_key(key(KeyCode::Char('w'), KeyModifiers::CONTROL)),
            AppAction::None
        );

        assert_eq!(app.tab_index(removed), None);
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.tabs[app.active_tab].id, left);
        assert!(app.selection.is_empty());
        assert_eq!(app.transcript_focus, None);
    }

    #[test]
    fn ctrl_w_never_closes_main() {
        let mut app = sample_app();
        let main = app.tabs[0].id;

        app.handle_key(key(KeyCode::Char('w'), KeyModifiers::CONTROL));

        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tabs[0].id, main);
        assert!(
            app.status.as_ref().unwrap().text.contains("main"),
            "{:?}",
            app.status
        );
    }

    #[test]
    fn palette_close_tab_action_closes_the_active_subagent() {
        let mut app = sample_app();
        let removed = spawn_finished_worker(&mut app, "job-palette", "palette worker");
        app.activate_tab(1);

        app.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        type_text(&mut app, "close tab");
        assert_eq!(
            app.input
                .palette
                .selected_match()
                .map(|hit| hit.entry.label),
            Some("Close tab")
        );
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.tab_index(removed), None);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active_tab, 0);
    }

    #[test]
    fn closing_a_running_subagent_waits_for_done_and_discards_its_state() {
        let mut app = sample_app();
        let info = subagent_info(&app, "job-running", "long worker");
        let cancel = info.cancel.clone();
        let id = info.id.clone();
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        let tab_id = app.tabs[1].id;
        app.activate_tab(1);
        app.tabs[1]
            .session_mut()
            .queue_message(QueuedMessage::text("discard me"));
        app.pending_dispatches
            .push((tab_id, QueuedMessage::text("discard pending")));
        app.toasts.push("stale toast", "body", tab_id);
        let attachment = app
            .attach_image_bytes(&png_bytes(6, 4), Some("image/png"))
            .unwrap();
        app.inline_images
            .push(crate::tui::inline_images::InlineImage {
                attachment: attachment.clone(),
                top_row: 0,
                rows: 1,
                reserved_rows: 1,
                display_width: 1,
            });
        app.input.zoom = Some(crate::tui::inline_images::ZoomImage::new(attachment));

        app.handle_key(key(KeyCode::Char('w'), KeyModifiers::CONTROL));

        assert!(cancel.is_cancelled(), "the running job must be cancelled");
        assert_eq!(app.tab_index(tab_id), Some(1), "tab stays until settle");
        assert!(
            !app.tabs[1].transcript_snapshot().has_queued_messages(),
            "queued follow-ups are discarded"
        );
        assert!(app.pending_dispatches.is_empty());
        assert!(app.toasts.is_empty());
        assert!(
            app.inline_images.is_empty(),
            "inline image state is cleared"
        );
        assert!(app.input.zoom.is_none(), "zoom overlay is cleared");

        app.apply_agent_event(tab_id, AgentEvent::Done);

        assert_eq!(app.tab_index(tab_id), None);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active_tab, 0);

        // Late events for the settled tab are ignored safely.
        app.apply_agent_event(tab_id, AgentEvent::TextDelta("late".to_string()));
        assert_eq!(app.tabs.len(), 1);
        assert!(app.tabs[0].transcript_snapshot().streaming.is_none());
        assert_eq!(
            app.apply_subagent_event(SubagentUiEvent::Finished {
                id,
                state: crate::subagent::JobState::Done,
            }),
            None
        );
        assert!(app.toasts.is_empty());
    }

    #[test]
    fn closing_tab_done_uses_tab_session_outcome_and_discards_queued_followup() {
        let mut app = sample_app();
        let info = subagent_info(&app, "job-closing-outcome", "worker");
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        let tab_id = app.tabs[1].id;
        app.tabs[1]
            .session_mut()
            .queue_message(QueuedMessage::text("must not dispatch"));
        app.tabs[1]
            .session_mut()
            .note_job_state(crate::subagent::JobState::Done);
        app.closing_tabs.insert(tab_id);

        app.apply_agent_event(tab_id, AgentEvent::Done);

        assert_eq!(app.tab_index(tab_id), None);
        assert!(
            app.pending_dispatches.is_empty(),
            "closing Done is applied through the tab-session outcome and skips dispatch"
        );
        assert_eq!(app.tabs.len(), 1);
    }

    #[test]
    fn mission_x_and_delete_close_selected_finished_subagents_and_protect_main() {
        let mut app = sample_app();
        let first = spawn_finished_worker(&mut app, "job-a", "first worker");
        let second = spawn_finished_worker(&mut app, "job-b", "second worker");

        app.handle_key(key(KeyCode::F(3), KeyModifiers::NONE));
        app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.input.mission.selected, 1);
        app.handle_key(key(KeyCode::Char('x'), KeyModifiers::NONE));
        assert_eq!(app.tab_index(first), None);
        assert!(app.tab_index(second).is_some());
        assert!(app.input.mission.open);

        app.handle_key(key(KeyCode::Home, KeyModifiers::NONE));
        app.handle_key(key(KeyCode::Delete, KeyModifiers::NONE));
        assert!(app.tab_index(second).is_some(), "main cannot be closed");

        app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(key(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(app.tab_index(second), None);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tabs[0].transcript_snapshot().name, "main");
    }

    #[test]
    fn mission_close_all_finished_leaves_main_and_running_tabs_alone() {
        let mut app = sample_app();
        let finished_a = spawn_finished_worker(&mut app, "job-a", "first finished");
        app.apply_subagent_event(SubagentUiEvent::Spawned(subagent_info(
            &app,
            "job-running",
            "still running",
        )));
        let running = app.tabs.last().unwrap().id;
        let finished_b = spawn_finished_worker(&mut app, "job-b", "second finished");

        app.handle_key(key(KeyCode::F(3), KeyModifiers::NONE));
        app.handle_key(key(KeyCode::Char('X'), KeyModifiers::SHIFT));

        assert_eq!(app.tab_index(finished_a), None);
        assert_eq!(app.tab_index(finished_b), None);
        assert!(app.tab_index(running).is_some());
        assert_eq!(app.tabs[0].transcript_snapshot().name, "main");
        assert_eq!(app.tabs.len(), 2);
        assert!(app.status.as_ref().unwrap().text.contains("closed 2"));
    }

    #[test]
    fn clicking_a_mission_close_affordance_closes_without_focusing_the_card() {
        let mut app = sample_app();
        let removed = spawn_finished_worker(&mut app, "job-click", "click worker");
        let survivor = spawn_finished_worker(&mut app, "job-survivor", "survivor worker");
        app.activate_tab_id(survivor);
        assert_eq!(app.tabs[app.active_tab].id, survivor);

        app.handle_key(key(KeyCode::F(3), KeyModifiers::NONE));
        let _ = draw(&mut app, 120, 40);
        let rect = app
            .mission_close_rects
            .iter()
            .find(|(_, id)| *id == removed)
            .expect("close affordance for the doomed card")
            .0;

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        });

        assert_eq!(app.tab_index(removed), None);
        assert_eq!(app.tabs[app.active_tab].id, survivor);
        assert!(
            app.input.mission.open,
            "closing a card must not activate it"
        );
    }

    #[test]
    fn mission_close_affordance_wins_over_the_card_it_overlaps() {
        let mut app = sample_app();
        let survivor = spawn_finished_worker(&mut app, "job-survivor", "survivor worker");
        app.handle_key(key(KeyCode::F(3), KeyModifiers::NONE));
        let _ = draw(&mut app, 120, 40);
        let rect = app
            .mission_close_rects
            .iter()
            .find(|(_, id)| *id == survivor)
            .expect("close affordance for the surviving card")
            .0;

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        });

        assert_eq!(app.tab_index(survivor), None);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active_tab, 0);
    }

    /// Builds a subagent tab whose follow-up turn has delivered `Done` but whose
    /// runtime is still busy (the window between `run_turn` sending `Done` and
    /// clearing its busy flag). The one-shot manager `Finished` event for a
    /// follow-up is already gone, so the TUI must remove rather than wait.
    async fn app_in_the_followup_done_window() -> (App, TabId, Arc<ScriptedProvider>) {
        let provider = ScriptedProvider::new();
        let mut deps = fixed_deps();
        deps.provider_factory = {
            let provider = provider.clone();
            Arc::new(move |_, _| Ok(provider.clone() as Arc<dyn Provider>))
        };
        let mut app = App::new(deps);
        let info = subagent_info(&app, "job-window", "window worker");
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        app.activate_tab(1);
        let tab_id = app.tabs[1].id;
        let (tx, _rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();
        app.start_turn_in(tab_id, "follow up".to_string(), &tx)
            .unwrap();

        for _ in 0..100 {
            if provider.count() >= 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(provider.count(), 1);
        assert!(app.tabs[1]
            .transcript_snapshot()
            .runtime()
            .as_ref()
            .unwrap()
            .is_busy());

        app.apply_agent_event(tab_id, AgentEvent::Done);
        assert!(!app.tabs[1].transcript_snapshot().is_running());
        assert!(
            app.tabs[1]
                .transcript_snapshot()
                .runtime()
                .as_ref()
                .unwrap()
                .is_busy(),
            "the runtime is still in its post-Done busy window"
        );
        (app, tab_id, provider)
    }

    #[tokio::test]
    async fn ctrl_w_removes_instead_of_ghosting_a_tab_closed_in_the_done_window() {
        let (mut app, tab_id, provider) = app_in_the_followup_done_window().await;

        app.handle_key(key(KeyCode::Char('w'), KeyModifiers::CONTROL));

        assert_eq!(app.tab_index(tab_id), None);
        assert!(app.closing_tabs.is_empty());
        provider.release.notify_one();
    }

    #[tokio::test]
    async fn close_finished_removes_a_tab_in_the_done_window() {
        let (mut app, tab_id, provider) = app_in_the_followup_done_window().await;

        assert_eq!(app.close_finished_tabs(), 1);

        assert_eq!(app.tab_index(tab_id), None);
        assert!(app.closing_tabs.is_empty());
        provider.release.notify_one();
    }

    #[tokio::test]
    async fn closing_a_settled_subagent_tab_keeps_the_manager_result_retrievable() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let provider = ScriptedProvider::new();
        let provider_factory: ProviderFactory = {
            let provider = provider.clone();
            Arc::new(move |_, _| Ok(provider.clone() as Arc<dyn Provider>))
        };
        let handler_factory: crate::subagent::CtlHandlerFactory =
            Arc::new(|_| Arc::new(crate::ctl::HostCtl::new()));
        let (event_tx, mut events) = mpsc::unbounded_channel();
        let skills = Arc::new(RwLock::new(SkillLoader::with_roots(
            root.path().join("user-skills"),
            workspace.join(".agents/skills"),
        )));
        let manager = Arc::new(crate::subagent::SubagentManager::new(
            crate::subagent::SubagentManagerParams {
                provider_factory,
                config: Arc::new(RwLock::new(Config::default())),
                workspace,
                posture: crate::sandbox::Posture::Unsafe,
                instructions: crate::instructions::InstructionSet::default(),
                skills,
                handler_factory,
                event_tx: Some(event_tx),
                session_root: Some(root.path().join("sessions")),
            },
        ));

        let spawned = manager.spawn("keep this result".to_string()).unwrap();
        let info = loop {
            match events.recv().await.unwrap() {
                SubagentUiEvent::Spawned(info) => break info,
                _ => continue,
            }
        };
        let mut app = sample_app();
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        let tab_id = app.tabs[1].id;

        provider.release.notify_one();
        let answer = manager.wait(&spawned.id).await.unwrap();
        assert_eq!(answer, "first answer");

        app.apply_agent_event(tab_id, AgentEvent::Done);
        app.activate_tab(1);
        app.handle_key(key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.tab_index(tab_id), None);

        assert_eq!(
            manager.wait(&spawned.id).await.unwrap(),
            answer,
            "closing the UI tab must not discard the manager's result"
        );
    }

    #[test]
    fn esc_cancels_only_the_active_subagent_tab() {
        let mut app = sample_app();
        let info = subagent_info(&app, "job-4", "cancel just me");
        let subagent_cancel = info.cancel.clone();
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        let main_cancel = CancellationToken::new();
        app.tabs[0]
            .session_mut()
            .set_cancel_for_test(Some(main_cancel.clone()));

        app.activate_tab(1);
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

        assert!(subagent_cancel.is_cancelled());
        assert!(!main_cancel.is_cancelled());
    }

    fn type_into_settings(app: &mut App, text: &str) {
        for ch in text.chars() {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
    }

    fn settings_clear_field(app: &mut App) {
        app.handle_key(key(KeyCode::Home, KeyModifiers::NONE));
        for _ in 0..200 {
            app.handle_key(key(KeyCode::Delete, KeyModifiers::NONE));
        }
    }

    fn settings_navigate_to(app: &mut App, target: crate::tui::settings::Target) {
        for _ in 0..64 {
            if app
                .input
                .settings
                .as_ref()
                .is_some_and(|pane| pane.selected_target() == target)
            {
                return;
            }
            app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
        }
        panic!("settings target {target:?} not reachable");
    }

    #[test]
    fn ctrl_s_and_f2_open_settings_and_esc_closes_without_saving() {
        let mut app = sample_app();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        app.deps.config_path = Some(path.clone());

        app.handle_key(key(KeyCode::F(2), KeyModifiers::NONE));
        assert!(app.input.settings.is_some());
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.input.settings.is_none());

        app.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(app.input.settings.is_some());

        // Edit the model, then Esc: the working copy is discarded.
        settings_navigate_to(&mut app, crate::tui::settings::Target::Model);
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        settings_clear_field(&mut app);
        type_into_settings(&mut app, "discarded-model");
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));

        assert!(app.input.settings.is_none());
        assert_eq!(app.deps.config.read().unwrap().provider.model, "gpt-5");
        assert!(!path.exists());
    }

    #[test]
    fn settings_footer_documents_the_shortcut() {
        let mut app = sample_app();
        let text = draw(&mut app, 120, 40);
        assert!(text.contains("Ctrl+S"), "{text}");
    }

    #[test]
    fn saving_auto_close_applies_to_the_next_completion_without_restart() {
        let mut app = sample_app();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        app.deps.config_path = Some(path.clone());

        app.handle_key(key(KeyCode::F(2), KeyModifiers::NONE));
        settings_navigate_to(&mut app, crate::tui::settings::Target::AutoClose);
        app.handle_key(key(KeyCode::Right, KeyModifiers::NONE));
        app.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));

        assert!(app.input.settings.is_none());
        assert_eq!(
            app.deps.config.read().unwrap().subagent_auto_close,
            AutoCloseMode::Successful
        );
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("subagent_auto_close = \"successful\""));

        let id = spawn_reported_worker(
            &mut app,
            "job-live",
            "live settings worker",
            crate::subagent::JobState::Done,
        );
        assert_eq!(app.tab_index(id), None);
    }

    #[test]
    fn a_catalog_rescan_leaves_the_stable_system_prompt_untouched() {
        let mut app = sample_app();
        app.deps.instructions = crate::instructions::InstructionSet::from_files(vec![
            crate::instructions::Instructions {
                path: PathBuf::from("/work/AGENTS.md"),
                source: crate::instructions::InstructionSource::Workspace,
                body: "Run tests with devbox.\n".to_string(),
            },
        ]);
        app.trust.set_instructions(&app.deps.instructions);
        let before = app.deps.system_prompt.clone();

        app.open_skill_picker();

        assert_eq!(
            app.deps.system_prompt, before,
            "a catalog rescan must not rewrite the stable system prompt"
        );
        assert!(
            !app.deps
                .system_prompt
                .contains("### Source: /work/AGENTS.md"),
            "the system prompt never embeds instruction provenance"
        );
        assert!(
            app.trust
                .instructions
                .iter()
                .any(|(name, _, _)| name == "AGENTS.md"),
            "the rail keeps reporting the loaded file"
        );
    }

    #[test]
    fn saving_settings_keeps_the_stable_system_prompt_free_of_instructions_and_catalog() {
        let mut app = sample_app();
        app.deps.instructions = crate::instructions::InstructionSet::from_files(vec![
            crate::instructions::Instructions {
                path: PathBuf::from("/work/AGENTS.md"),
                source: crate::instructions::InstructionSource::Workspace,
                body: "Run tests with devbox.\n".to_string(),
            },
        ]);
        let dir = tempfile::tempdir().unwrap();
        app.deps.config_path = Some(dir.path().join("config.toml"));

        app.handle_key(key(KeyCode::F(2), KeyModifiers::NONE));
        app.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));

        assert!(
            !app.deps.system_prompt.contains("Run tests with devbox."),
            "the instruction body is not embedded in the system prompt"
        );
        assert!(
            !app.deps.system_prompt.contains("No skills are loaded"),
            "the skills catalog is not embedded in the system prompt: {}",
            app.deps.system_prompt
        );
    }

    #[test]
    fn saved_extras_rebuild_the_sandbox_and_system_prompt() {
        let mut app = sample_app();
        app.deps.sandbox_posture = "unsafe".to_string();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let extra = dir.path().join("extra-writable");
        app.deps.config_path = Some(path.clone());

        app.handle_key(key(KeyCode::F(2), KeyModifiers::NONE));
        settings_navigate_to(&mut app, crate::tui::settings::Target::AddExtra);
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        type_into_settings(&mut app, &extra.display().to_string());
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));

        assert!(app.input.settings.is_none(), "{:?}", app.input.settings);
        assert_eq!(
            app.deps.sandbox.writable().extras,
            vec![extra.clone()],
            "sandbox should be rebuilt with the new extras"
        );
        assert!(
            app.deps
                .system_prompt
                .contains(&extra.display().to_string()),
            "system prompt should describe the new writable path"
        );
        let loaded = Config::load_from(&path).unwrap();
        assert_eq!(loaded.sandbox.extra_writable_paths, vec![extra]);
        assert_eq!(
            app.deps
                .config
                .read()
                .unwrap()
                .sandbox
                .extra_writable_paths
                .len(),
            1
        );
    }

    #[test]
    fn saving_settings_updates_only_the_main_runtime_and_leaves_subagents_spawn_frozen() {
        let mut app = sample_app();
        let info = subagent_info(&app, "job-frozen", "stay frozen");
        app.apply_subagent_event(SubagentUiEvent::Spawned(info));
        app.ensure_runtime(0);
        let dir = tempfile::tempdir().unwrap();
        let extra = dir.path().join("extra-writable");
        app.deps.config_path = Some(dir.path().join("config.toml"));

        let mut config = app
            .deps
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        config.sandbox.extra_writable_paths.push(extra.clone());
        app.save_settings(config);

        let main_prompt = app.tabs[0]
            .transcript_snapshot()
            .runtime()
            .expect("main runtime")
            .system_prompt();
        assert!(
            main_prompt.contains(&extra.display().to_string()),
            "main prompt follows saved sandbox: {main_prompt}"
        );
        let subagent_prompt = app.tabs[1]
            .transcript_snapshot()
            .runtime()
            .expect("subagent runtime")
            .system_prompt();
        assert_eq!(
            subagent_prompt, "You are Brokk.",
            "subagent tabs keep their spawn-frozen system prompt and sandbox"
        );
    }

    #[tokio::test]
    async fn rescan_updates_existing_subagent_runtimes_and_new_spawns_use_current_catalog() {
        let mut app = app_with_fixture_skill();
        app.deps.system_prompt = crate::prompt::system_prompt(
            &app.deps.workspace,
            &app.deps.sandbox,
            &app.deps.session.context_path(),
        );
        let provider = RequestRecordingProvider::new();
        let factory_provider = provider.clone();
        let provider_factory: ProviderFactory =
            Arc::new(move |_, _| Ok(factory_provider.clone() as Arc<dyn Provider>));
        app.deps.provider_factory = provider_factory.clone();
        let (event_tx, mut events) = mpsc::unbounded_channel();
        let handler_factory: crate::subagent::CtlHandlerFactory =
            Arc::new(|_| Arc::new(crate::ctl::HostCtl::new()));
        let session_root = app
            .deps
            .workspace
            .parent()
            .expect("fixture workspace has a parent")
            .join("subagent-sessions");
        let manager = Arc::new(crate::subagent::SubagentManager::new(
            crate::subagent::SubagentManagerParams {
                provider_factory,
                config: app.deps.config.clone(),
                workspace: app.deps.workspace.clone(),
                posture: crate::sandbox::Posture::Unsafe,
                instructions: app.deps.instructions.clone(),
                skills: app.deps.skills.clone(),
                handler_factory,
                event_tx: Some(event_tx),
                session_root: Some(session_root),
            },
        ));

        let first = manager.spawn("first job".to_string()).unwrap();
        let first_info = loop {
            match events.recv().await.unwrap() {
                SubagentUiEvent::Spawned(info) => break info,
                _ => continue,
            }
        };
        app.apply_subagent_event(SubagentUiEvent::Spawned(first_info));
        let subagent_tab_id = app.tabs[1].id;
        manager.wait(&first.id).await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].messages[0]
            .content
            .contains("deploy — Deploy the app to staging"));
        assert!(!requests[0].messages[0]
            .content
            .contains("review — Review a change"));

        let review = app.deps.workspace.join(".agents/skills/review");
        std::fs::create_dir_all(&review).unwrap();
        std::fs::write(
            review.join(crate::skills::SKILL_FILE),
            "---\nname: review\ndescription: Review a change\n---\n\nReview the diff.\n",
        )
        .unwrap();
        app.open_skill_picker();

        // The existing subagent runtime receives the new catalog as a note at
        // its next turn boundary, without a system-prompt rewrite.
        let (tx, mut rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();
        app.start_turn_in(subagent_tab_id, "follow up".to_string(), &tx)
            .unwrap();
        while let Some((index, event)) = rx.recv().await {
            let done = matches!(event, AgentEvent::Done);
            app.apply_agent_event(index, event);
            if done {
                break;
            }
        }
        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].system, requests[0].system);
        let notes: Vec<_> = requests[1]
            .messages
            .iter()
            .filter(|message| {
                message.role == crate::provider::Role::System
                    && message.content.contains("skills catalog updated")
            })
            .collect();
        assert_eq!(notes.len(), 1, "{:?}", requests[1].messages);
        assert!(notes[0].content.contains("review — Review a change"));

        // A subagent spawned after the rescan starts with the updated catalog
        // in its own initial context, not a stale startup snapshot.
        let second = manager.spawn("second job".to_string()).unwrap();
        let second_info = loop {
            match events.recv().await.unwrap() {
                SubagentUiEvent::Spawned(info) => break info,
                _ => continue,
            }
        };
        app.apply_subagent_event(SubagentUiEvent::Spawned(second_info));
        manager.wait(&second.id).await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        assert!(requests[2].system.contains("## Security and trust"));
        assert!(!requests[2]
            .system
            .contains("deploy — Deploy the app to staging"));
        let initial = &requests[2].messages[0];
        assert!(initial
            .content
            .contains("deploy — Deploy the app to staging"));
        assert!(
            initial.content.contains("review — Review a change"),
            "new subagent must start from the current catalog: {}",
            initial.content
        );
        assert!(
            !requests[2]
                .messages
                .iter()
                .any(|message| message.content.contains("skills catalog updated")),
            "the new subagent already delivered the current catalog in its initial context"
        );
    }

    struct ModelRecordingFactory {
        seen: std::sync::Mutex<Vec<crate::config::ProviderConfig>>,
    }

    struct DoneProvider;

    #[async_trait::async_trait]
    impl crate::provider::Provider for DoneProvider {
        fn name(&self) -> &str {
            "done"
        }

        fn context_window(&self) -> usize {
            200_000
        }

        async fn stream(
            &self,
            _request: crate::provider::ProviderRequest,
            tx: tokio::sync::mpsc::Sender<anyhow::Result<crate::provider::StreamEvent>>,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            let _ = tx.send(Ok(crate::provider::StreamEvent::Done)).await;
            Ok(())
        }
    }

    struct RequestRecordingProvider {
        requests: Mutex<Vec<ProviderRequest>>,
    }

    impl RequestRecordingProvider {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
            })
        }

        fn requests(&self) -> Vec<ProviderRequest> {
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    #[async_trait::async_trait]
    impl Provider for RequestRecordingProvider {
        fn name(&self) -> &str {
            "request-recording"
        }

        fn context_window(&self) -> usize {
            200_000
        }

        async fn stream(
            &self,
            request: ProviderRequest,
            tx: tokio::sync::mpsc::Sender<anyhow::Result<StreamEvent>>,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request);
            let _ = tx
                .send(Ok(StreamEvent::TextDelta("answer".to_string())))
                .await;
            let _ = tx.send(Ok(StreamEvent::Done)).await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn first_tui_request_has_one_initial_context_message_and_rescan_keeps_system_stable() {
        let mut app = app_with_fixture_skill();
        app.deps.instructions = crate::instructions::InstructionSet::from_files(vec![
            crate::instructions::Instructions {
                path: app.deps.workspace.join("AGENTS.md"),
                source: crate::instructions::InstructionSource::Workspace,
                body: "Run tests with devbox.\n".to_string(),
            },
        ]);
        app.trust.set_instructions(&app.deps.instructions);
        app.deps.system_prompt = crate::prompt::system_prompt(
            &app.deps.workspace,
            &app.deps.sandbox,
            &app.deps.session.context_path(),
        );
        let provider = RequestRecordingProvider::new();
        let factory_provider = provider.clone();
        app.deps.provider_factory =
            Arc::new(move |_, _| Ok(factory_provider.clone() as Arc<dyn Provider>));
        let (tx, mut rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();

        app.start_turn("first prompt".to_string(), &tx).unwrap();
        while let Some((index, event)) = rx.recv().await {
            let done = matches!(event, AgentEvent::Done);
            app.apply_agent_event(index, event);
            if done {
                break;
            }
        }
        let first_system = provider.requests()[0].system.clone();

        // A catalog rescan between turns must not rewrite the system prompt.
        app.open_skill_picker();
        app.start_turn("second prompt".to_string(), &tx).unwrap();
        while let Some((index, event)) = rx.recv().await {
            let done = matches!(event, AgentEvent::Done);
            app.apply_agent_event(index, event);
            if done {
                break;
            }
        }

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.system, first_system);
            assert!(request.system.contains("## Security and trust"));
            assert!(!request.system.contains("Run tests with devbox."));
            assert!(!request
                .system
                .contains("deploy — Deploy the app to staging"));
            let initial = &request.messages[0];
            assert_eq!(initial.role, crate::provider::Role::User);
            assert!(
                initial.content.contains("### Source:"),
                "{}",
                initial.content
            );
            assert!(initial.content.contains("Run tests with devbox."));
            assert!(initial
                .content
                .contains("deploy — Deploy the app to staging"));
            assert_eq!(
                request
                    .messages
                    .iter()
                    .filter(|message| message.content == initial.content)
                    .count(),
                1,
                "exactly one initial context message per request"
            );
        }
        assert_eq!(requests[0].messages[1].content, "first prompt");
        assert_eq!(
            requests[1]
                .messages
                .iter()
                .filter(|message| message.role == crate::provider::Role::User)
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>()
                .iter()
                .filter(|content| **content == "second prompt")
                .count(),
            1
        );

        let tab = &app.tabs[0];
        assert!(
            !tab.transcript_snapshot().blocks.iter().any(|block| {
                block.body.contains(crate::prompt::INITIAL_CONTEXT_HEADER)
                    || block.body.contains("### Source:")
                    || block.body.contains("Run tests with devbox.")
            }),
            "initial context must not be a visible transcript block"
        );
        let transcript = std::fs::read_to_string(app.deps.session.transcript_path()).unwrap();
        assert!(!transcript.contains("### Source:"), "{transcript}");
        assert!(
            !transcript.contains("Run tests with devbox."),
            "{transcript}"
        );
        assert!(
            !transcript.contains(crate::prompt::INITIAL_CONTEXT_HEADER),
            "{transcript}"
        );
    }

    #[tokio::test]
    async fn mid_session_catalog_update_note_is_delivered_at_the_next_turn_without_system_prompt_churn(
    ) {
        let mut app = app_with_fixture_skill();
        app.deps.system_prompt = crate::prompt::system_prompt(
            &app.deps.workspace,
            &app.deps.sandbox,
            &app.deps.session.context_path(),
        );
        let provider = RequestRecordingProvider::new();
        let factory_provider = provider.clone();
        app.deps.provider_factory =
            Arc::new(move |_, _| Ok(factory_provider.clone() as Arc<dyn Provider>));
        let (tx, mut rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();

        let mut run_turn = async |app: &mut App, prompt: &str| {
            app.start_turn(prompt.to_string(), &tx).unwrap();
            while let Some((index, event)) = rx.recv().await {
                let done = matches!(event, AgentEvent::Done);
                app.apply_agent_event(index, event);
                if done {
                    break;
                }
            }
        };

        // Turn 1 delivers the initial context with the deploy catalog.
        run_turn(&mut app, "first prompt").await;

        // An unchanged rescan adds no note on turn 2.
        app.open_skill_picker();
        run_turn(&mut app, "second prompt").await;

        // Add a new skill, rescan via the picker, then start turn 3.
        let review = app.deps.workspace.join(".agents/skills/review");
        std::fs::create_dir_all(&review).unwrap();
        std::fs::write(
            review.join(crate::skills::SKILL_FILE),
            "---\nname: review\ndescription: Review a change\n---\n\nReview the diff.\n",
        )
        .unwrap();
        app.open_skill_picker();
        run_turn(&mut app, "third prompt").await;

        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        let stable_system = requests[0].system.clone();
        for request in &requests {
            assert_eq!(
                request.system, stable_system,
                "the system prompt must stay byte-stable across catalog changes"
            );
            let initial = &request.messages[0];
            assert_eq!(initial.role, crate::provider::Role::User);
            assert!(
                initial
                    .content
                    .contains("deploy — Deploy the app to staging"),
                "{}",
                initial.content
            );
            assert_eq!(
                request
                    .messages
                    .iter()
                    .filter(|message| message.content == initial.content)
                    .count(),
                1,
                "exactly one initial context message per request"
            );
        }

        let catalog_notes = |request: &ProviderRequest| -> Vec<String> {
            request
                .messages
                .iter()
                .filter(|message| {
                    message.content.starts_with(crate::meter::HARNESS_PREFIX)
                        && message.content.contains("skills catalog updated")
                })
                .map(|message| message.content.clone())
                .collect()
        };
        assert!(catalog_notes(&requests[0]).is_empty());
        assert!(
            catalog_notes(&requests[1]).is_empty(),
            "an unchanged catalog must not add an update note"
        );
        let notes = catalog_notes(&requests[2]);
        assert_eq!(notes.len(), 1, "{:?}", requests[2].messages);
        let note_message = requests[2]
            .messages
            .iter()
            .find(|message| message.content == notes[0])
            .unwrap();
        assert_eq!(note_message.role, crate::provider::Role::System);
        assert!(
            notes[0].contains("review — Review a change"),
            "{}",
            notes[0]
        );
        let update_index = requests[2]
            .messages
            .iter()
            .position(|message| message.content == notes[0])
            .unwrap();
        let third_prompt_index = requests[2]
            .messages
            .iter()
            .position(|message| message.content == "third prompt")
            .unwrap();
        assert!(update_index < third_prompt_index);
        assert!(
            !requests[0].messages[0]
                .content
                .contains("review — Review a change"),
            "the initial context keeps the catalog delivered at runtime creation"
        );

        let tab = &app.tabs[0];
        assert!(
            !tab.transcript_snapshot().blocks.iter().any(|block| {
                block.body.contains("skills catalog updated")
                    || block.body.contains("Review a change")
            }),
            "catalog update notes must not be visible transcript blocks"
        );
        let transcript = std::fs::read_to_string(app.deps.session.transcript_path()).unwrap();
        assert!(
            !transcript.contains("skills catalog updated"),
            "{transcript}"
        );
        assert!(!transcript.contains("Review a change"), "{transcript}");
    }

    #[tokio::test]
    async fn saved_provider_and_model_apply_to_the_next_turn() {
        let mut app = sample_app();
        app.deps.sandbox_posture = "unsafe".to_string();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        app.deps.config_path = Some(path);

        let factory = Arc::new(ModelRecordingFactory {
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let recorded = factory.clone();
        app.deps.provider_factory = Arc::new(move |config, _session| {
            recorded
                .seen
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(config.clone());
            Ok(Arc::new(DoneProvider))
        });

        app.handle_key(key(KeyCode::F(2), KeyModifiers::NONE));
        settings_navigate_to(&mut app, crate::tui::settings::Target::Model);
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        settings_clear_field(&mut app);
        type_into_settings(&mut app, "next-model");
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL));

        assert!(app.input.settings.is_none());
        assert_eq!(app.deps.config.read().unwrap().provider.model, "next-model");

        let (tx, mut rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();
        app.start_turn("hi".to_string(), &tx).unwrap();
        while let Some((index, event)) = rx.recv().await {
            let done = matches!(event, AgentEvent::Done);
            app.apply_agent_event(index, event);
            if done {
                break;
            }
        }

        let seen = factory
            .seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].model, "next-model");
    }

    /// Provider for a multi-call turn: narrate, ask for two tool calls, then
    /// narrate again once the results are back.
    ///
    /// The second response is what makes prose-after-tool-rows observable, and
    /// it happens inside the same agent turn because the loop continues until a
    /// response carries no tool calls.
    struct NarratingToolProvider;

    #[async_trait::async_trait]
    impl Provider for NarratingToolProvider {
        fn name(&self) -> &str {
            "narrating-tool"
        }

        fn context_window(&self) -> usize {
            200_000
        }

        async fn stream(
            &self,
            request: ProviderRequest,
            tx: mpsc::Sender<anyhow::Result<StreamEvent>>,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            let has_tool_result = request
                .messages
                .iter()
                .any(|message| message.role == crate::provider::Role::Tool);

            if !has_tool_result {
                for delta in ["checking ", "the tree"] {
                    let _ = tx.send(Ok(StreamEvent::TextDelta(delta.to_string()))).await;
                }
                for id in ["call-1", "call-2"] {
                    let _ = tx
                        .send(Ok(StreamEvent::ToolCall(ToolCall {
                            id: id.to_string(),
                            name: "bash".to_string(),
                            arguments: serde_json::json!({ "command": format!("echo {id}") })
                                .to_string(),
                        })))
                        .await;
                }
            } else {
                for delta in ["done ", "looking"] {
                    let _ = tx.send(Ok(StreamEvent::TextDelta(delta.to_string()))).await;
                }
            }
            let _ = tx.send(Ok(StreamEvent::Done)).await;
            Ok(())
        }
    }

    /// A turn's narration stays where it happened.
    ///
    /// Today the whole turn's prose accumulates in one buffer committed only at
    /// end of turn, so every tool row is painted above all of the turn's prose.
    /// Committed blocks plus the pending buffer must reproduce the real order:
    /// prose, tool rows, then any prose after them.
    ///
    /// This drives a real turn through the App rather than hand-fed events: the
    /// ordering claim is about what the agent emits, and only the real path
    /// proves it. Expected bodies are literals from the scripted provider.
    /// The prose the transcript shows, in reading order.
    fn prose_bodies(app: &App) -> Vec<String> {
        app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .filter(|block| block.kind == BlockKind::Assistant)
            .map(|block| block.body.clone())
            .collect()
    }

    /// One slot per transcript row: prose text for an assistant block, `None`
    /// for any other row. Position is the assertion, so nothing is recomputed.
    fn block_order(app: &App) -> Vec<Option<String>> {
        app.tabs[0]
            .transcript_snapshot()
            .blocks
            .iter()
            .map(|block| match block.kind {
                BlockKind::Assistant => Some(block.body.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn narration_before_tool_calls_stays_above_the_tool_rows() {
        let provider = Arc::new(NarratingToolProvider);
        let mut deps = fixed_deps();
        deps.provider_factory = {
            let provider = provider.clone();
            Arc::new(move |_, _| Ok(provider.clone() as Arc<dyn Provider>))
        };
        let mut app = App::new(deps);
        let (tx, mut rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();

        app.start_turn("look around".to_string(), &tx).unwrap();

        // At the first tool row, the narration that preceded it must already be
        // committed: nothing may still be waiting in the pending buffer.
        let stalled = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (index, event) = rx.recv().await.expect("ui channel closed");
                let is_tool_start = matches!(event, AgentEvent::ToolCallStarted { .. });
                app.apply_agent_event(index, event);
                if is_tool_start {
                    return;
                }
            }
        })
        .await
        .is_err();
        assert!(!stalled, "turn stalled before the first tool call");

        assert_eq!(
            app.tabs[0].transcript_snapshot().streaming,
            None,
            "narration is still pending once its tool calls began"
        );
        assert_eq!(
            prose_bodies(&app),
            vec!["checking the tree".to_string()],
            "narration was not committed above the first tool row"
        );

        let mut done = false;
        while !done {
            let (index, event) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("turn timed out")
                .expect("ui channel closed");
            done = matches!(event, AgentEvent::Done);
            app.apply_agent_event(index, event);
        }

        // Committed blocks alone must read as prose, tool rows, then prose.
        assert_eq!(
            block_order(&app),
            vec![
                Some("checking the tree".to_string()),
                None,
                None,
                Some("done looking".to_string()),
            ],
            "the transcript does not reproduce the turn's real order"
        );
        assert_eq!(
            app.tabs[0].transcript_snapshot().streaming,
            None,
            "the pending buffer is not empty at end of turn"
        );
        assert_eq!(
            prose_bodies(&app),
            vec!["checking the tree".to_string(), "done looking".to_string()],
            "a narration segment appeared a different number of times than once"
        );
    }

    /// A turn interrupted mid-stream still shows its partial text, once.
    ///
    /// The narration commit moved out of end-of-turn, so the interrupt path has
    /// to commit the segment itself: partial text above the tool rows, the
    /// marker as its own notice, and nothing left pending.
    #[tokio::test]
    async fn an_interrupted_turn_shows_its_partial_text_once() {
        let provider = Arc::new(StreamingProvider);
        let mut deps = fixed_deps();
        deps.provider_factory = {
            let provider = provider.clone();
            Arc::new(move |_, _| Ok(provider.clone() as Arc<dyn Provider>))
        };
        let mut app = App::new(deps);
        let (tx, mut rx) = mpsc::unbounded_channel::<(TabId, AgentEvent)>();

        app.start_turn("answer".to_string(), &tx).unwrap();
        let cancel = app.tabs[0]
            .transcript_snapshot()
            .cancel_token()
            .cloned()
            .expect("a started turn has a cancellation token");

        // Stream one delta, then interrupt: the turn must commit the partial
        // text it already received.
        let stalled = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (index, event) = rx.recv().await.expect("ui channel closed");
                app.apply_agent_event(index, event);
                if app.tabs[0].transcript_snapshot().streaming.is_some() {
                    cancel.cancel();
                    return;
                }
            }
        })
        .await
        .is_err();
        assert!(!stalled, "turn never streamed its partial text");

        let mut done = false;
        while !done {
            let (index, event) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("interrupted turn timed out")
                .expect("ui channel closed");
            done = matches!(event, AgentEvent::Done);
            app.apply_agent_event(index, event);
        }

        assert_eq!(
            prose_bodies(&app),
            vec!["partial answer".to_string()],
            "the partial text is not shown exactly once"
        );
        assert_eq!(
            app.tabs[0]
                .transcript_snapshot()
                .blocks
                .iter()
                .filter(|block| block.kind == BlockKind::Notice)
                .count(),
            1,
            "the interruption marker is not shown exactly once"
        );
        assert_eq!(
            app.tabs[0].transcript_snapshot().streaming,
            None,
            "the interrupted turn left text pending"
        );
    }

    /// Streams one delta, then waits for cancellation (Esc mid-stream).
    struct StreamingProvider;

    #[async_trait::async_trait]
    impl Provider for StreamingProvider {
        fn name(&self) -> &str {
            "streaming"
        }

        fn context_window(&self) -> usize {
            200_000
        }

        async fn stream(
            &self,
            _request: ProviderRequest,
            tx: mpsc::Sender<anyhow::Result<StreamEvent>>,
            cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            let _ = tx
                .send(Ok(StreamEvent::TextDelta("partial answer".to_string())))
                .await;
            cancel.cancelled().await;
            Ok(())
        }
    }
}
