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

pub mod approval;
pub mod attachments;
pub mod autocomplete;
pub mod composer;
pub mod effects;
pub mod event_application;
pub mod frame;
pub mod graphics;
pub mod inline_images;
pub mod input;
pub mod markdown;
pub mod mission;
pub mod palette;
pub mod pixel;
pub mod replay;
pub mod selection;
pub mod settings;
pub mod skill_picker;
pub mod tab_session;
pub mod tabs;
pub mod terminal;
pub mod theme;
pub mod transcript;
pub mod trust_panel;

mod layout;
mod render;

use layout::{autocomplete_anchor, inner_width, skill_picker_area};
pub use layout::{layout, layout_with_chrome, layout_with_desk, LayoutAreas, ShellMode};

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
use uuid::Uuid;

use render::{
    render_composer, render_main, render_skill_picker, render_tab_tooltip, render_top_rail,
    render_zoom,
};

use crate::agent::{AgentEvent, AgentParams, AgentRuntime, CompactionHandle, ProviderFactory};
use crate::attachment::{self, Attachment, AttachmentOrigin, KittyClipboardAssembler};
use crate::config::{AutoCloseMode, Config};
use crate::sandbox::{Posture, Sandbox};
use crate::skills::{Skill, SkillLoader, MAX_BODY_BYTES};
use crate::subagent::{SubagentTabInfo, SubagentUiEvent};
use crate::tui::attachments::AttachmentDraft;
use crate::tui::autocomplete::Autocomplete;
use crate::tui::composer::Composer;
use crate::tui::effects::{ChromeSnapshot, ChromeState, PointerShape, TerminalChrome};
use crate::tui::frame::FrameOutput;
use crate::tui::inline_images::InlineImageController;
use crate::tui::mission::ToastStack;
use crate::tui::pixel::PixelChrome;
use crate::tui::selection::{Position, Selection};
use crate::tui::skill_picker::SkillPicker;
use crate::tui::tab_session::{QueuedSummary, TabSession};
use crate::tui::tabs::{AutoCloseOutcome, CloseRequest, RemovedTab, TabRegistry};
use crate::tui::terminal::TerminalGuard;
use crate::tui::transcript::{
    Hitbox, HitboxAction, LinkTarget, TranscriptArtifact, TranscriptRow, PRIORITY_TRANSCRIPT,
};
use crate::tui::trust_panel::TrustInfo;

pub use crate::tui::tab_session::{
    BlockKind, QueuedMessage, SubmissionReceipt, TabStatus, TranscriptBlock,
};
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
    /// Shared skill loader, scanned once at startup and rescanned only by an
    /// explicit refresh action.
    pub skills: Arc<RwLock<SkillLoader>>,
    /// The session's `AGENTS.md` files, loaded once at startup.
    pub instructions: crate::instructions::InstructionSet,
    /// Rendered MCP catalog snapshot built at startup by probing enabled
    /// servers. Blank renders the explicit no-servers-enabled note.
    pub mcp_catalog: String,
    /// Shared MCP manager; when present, settings saves rebuild its server
    /// resolution and refresh `mcp_catalog` for future runtimes.
    pub mcp_manager: Option<Arc<crate::mcp::McpManager>>,
    /// Optional bridge from the host MCP manager's `tools/list_changed`
    /// listener. Each message is a freshly rendered MCP catalog section: the
    /// shell updates `mcp_catalog` and pushes it to every live runtime so the
    /// next turn emits a catalog-update note. `None` in tests.
    pub mcp_catalog_updates: Option<mpsc::UnboundedReceiver<String>>,
    /// Explicit config file written by the settings pane (the `--config`
    /// override). `None` means [`Config::save`], which honors `BROKK_CONFIG`.
    pub config_path: Option<PathBuf>,
    /// Set when startup opened an existing session (`brokk --resume`): the
    /// transcript of that session is replayed onto the main tab before the
    /// first draw.
    pub resume: bool,
    /// Shared recorder of accepted control-plane callers for the trust rail.
    pub control_plane: crate::ctl::ControlPlaneObserver,
    /// Optional bridge for confirmations of host-privileged control-plane
    /// calls made by sandbox-originated peers. `None` in tests and headless
    /// runs; such calls are then refused rather than auto-approved.
    pub control_plane_approvals:
        Option<mpsc::UnboundedReceiver<crate::ctl::ControlPlaneApprovalRequest>>,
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

    /// The tab's live session. Crate-visible, so sibling modules and their
    /// tests drive it directly; callers outside this file should prefer a
    /// named method here whenever one can say what the shell intends.
    pub(crate) fn session_mut(&mut self) -> &mut TabSession {
        &mut self.session
    }

    /// Adopts the session that backs this tab's telemetry, so the tab and the
    /// harness agree on where its transcript is written.
    pub fn adopt_session(&mut self, id: Uuid, dir: &std::path::Path) {
        self.session
            .set_session_identity(id.to_string(), dir.to_path_buf());
    }

    /// Drops the welcome landing block and appends the skill's transcript
    /// block, the pair every skill activation starts from.
    pub fn announce_skill(&mut self, body: &str) {
        self.session.clear_welcome();
        self.session.push_block(BlockKind::Skill, body.to_string());
    }

    /// Queues `text` behind the tab's running turn and reports what is now
    /// pending.
    pub fn queue_message(&mut self, text: String, attachments: Vec<Attachment>) -> QueuedSummary {
        self.session
            .queue_message(QueuedMessage { text, attachments })
    }

    pub fn set_dispatch_pending(&mut self, pending: bool) {
        self.session.set_dispatch_pending(pending);
    }

    /// Whether closing this tab cancelled a live turn.
    pub fn cancel_for_close(&mut self) -> bool {
        self.session.cancel_for_close()
    }

    /// Expands a tool call card by its stable key.
    pub fn expand_call(&mut self, key: impl Into<String>) -> bool {
        self.session.expand_call(key)
    }

    pub fn collapse_call(&mut self, key: &str) -> bool {
        self.session.collapse_call(key)
    }

    /// Whether a running turn was interrupted.
    pub fn interrupt_turn(&mut self) -> bool {
        self.session.interrupt_turn()
    }

    /// Replaces a welcome tab's opening text with a notice block.
    pub fn announce_on_welcome(&mut self, notice: &str) {
        let welcome = self.transcript_snapshot().is_welcome();
        if welcome {
            self.session.remove_first_block();
        }
        self.session
            .push_block(BlockKind::Notice, notice.to_string());
    }

    pub fn submit_message(
        &mut self,
        text: &str,
        attachments: Vec<Attachment>,
    ) -> crate::tui::tab_session::SubmissionReceipt {
        self.session.submit_message(text, attachments)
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

/// Transcript view facts that anchor a selection's row/column coordinates.
/// Stores the rendered rows up to the selection's end row so content appended
/// below (streaming tokens, new blocks) preserves the selection, while any
/// change at or above the selected rows invalidates it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SelectionViewSignature {
    tab: TabId,
    width: u16,
    end_row: usize,
    rows: Vec<String>,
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

/// What input handling asks the event loop to do.
///
/// Every input surface shares the one [`input::Command`] vocabulary.
pub use crate::tui::input::Command as AppAction;

pub(super) fn transcript_focus_targets(hitboxes: &[Hitbox]) -> Vec<Hitbox> {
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
pub(super) fn transcript_hover_range_for(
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
    selection_view: Option<SelectionViewSignature>,
    pending_copy_status: Option<String>,
    pub scroll: usize,
    /// Whether new streaming text should keep the view pinned to the bottom.
    /// Scrolling up clears this so reading history is never yanked away.
    pub follow_tail: bool,
    transcript_cache: TranscriptCache,
    pub status: Option<StatusLine>,
    pub toasts: ToastStack,
    /// Frame counter for the busy spinner.
    pub spinner: usize,
    /// Capabilities, resolved pixel mode, and the chrome/inline controllers,
    /// plus the per-frame planning and flush ordering that connect them.
    pixel: PixelChrome,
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
        let mut tab = AgentTab::main(&deps.workspace, &deps.sandbox_posture);
        tab.adopt_session(deps.session.id(), deps.session.dir());
        tab.session_mut()
            .update_limits(model, context_window, turn_cap);
        let replayed = if deps.resume {
            let session_id = tab.session.snapshot().telemetry().session_id.clone();
            Self::replay_session_transcript(&mut tab, &session_id)
        } else {
            false
        };
        let input = input::InputOwner::new(Autocomplete::new(deps.workspace.clone()));
        let mut app = Self {
            deps,
            tabs: TabRegistry::new(tab),
            composer: composer::for_app(),
            attachments: AttachmentDraft::new(),
            clipboard: KittyClipboardAssembler::new(),
            input,
            frame: FrameOutput::default(),
            hover_hitbox: None,
            hover_tab_index: None,
            hover_tab_rect: None,
            transcript_focus: None,
            pointer_shape: PointerShape::Default,
            pending_hitbox: None,
            trust_copy_focus: None,
            selection: Selection::default(),
            selection_view: None,
            pending_copy_status: None,
            scroll: 0,
            follow_tail: true,
            transcript_cache: TranscriptCache::default(),
            status: None,
            toasts: ToastStack::new(),
            spinner: 0,
            pixel: PixelChrome::new(effects::Capabilities::text_only()),
            terminal_chrome: TerminalChrome::new(notifications),
            chrome_interrupted: false,
            link_preview: None,
            quit: false,
        };
        if replayed {
            // Start at the tail of the replayed history, not at the notice.
            app.scroll_to_end();
        }
        app
    }

    /// Replays an opened session's transcript onto its main tab.
    ///
    /// A malformed transcript never blocks startup: the reader reports the
    /// unparseable lines, the rest of the history is replayed, and the warning
    /// goes to the log file the TUI owns.
    fn replay_session_transcript(tab: &mut AgentTab, session_id: &str) -> bool {
        let dir = tab.session.snapshot().telemetry().session_dir.clone();
        let (events, malformed) =
            match crate::transcript::read(&dir.join(crate::transcript::TRANSCRIPT_FILE)) {
                Ok(loaded) => loaded,
                Err(error) => {
                    tracing::warn!(%error, "failed to read the session transcript to replay");
                    return false;
                }
            };
        for line in &malformed {
            tracing::warn!(
                line = line.line,
                reason = %line.error,
                "skipping a malformed transcript line while replaying"
            );
        }
        let replayed = replay::replay_into(tab.session_mut(), &events, session_id) > 0;
        if replayed {
            // The resumed history is a completed record: the tab must not show
            // as a session with a turn still running.
            tab.session_mut().finish_turn();
        }
        replayed
    }

    pub fn set_capabilities(&mut self, capabilities: effects::Capabilities) {
        self.pixel.set_capabilities(capabilities);
    }

    pub fn capabilities(&self) -> effects::Capabilities {
        self.pixel.capabilities()
    }

    /// Surfaces the startup fallback warning when the probe did not find usable
    /// pixel graphics. Called on the real TUI startup path only.
    fn report_graphics_capabilities(&mut self, capabilities: &effects::Capabilities) {
        if capabilities.is_graphics_usable() {
            return;
        }
        let title = "Kitty graphics not detected";
        let body = "tmux/zellij or an unsupported terminal disables pixel graphics — running in text-only fallback; visuals will look degraded";
        tracing::warn!(
            kitty_graphics = capabilities.kitty_graphics,
            multiplexer = ?capabilities.multiplexer,
            "{title}: {body}"
        );
        self.toasts.push(title, body, self.tabs[0].id);
    }

    pub fn pixel_mode(&self) -> effects::PixelMode {
        self.pixel.pixel_mode()
    }

    pub fn chrome(&self) -> &graphics::ChromeController {
        self.pixel.chrome()
    }

    pub fn inline_controller(&self) -> &InlineImageController {
        self.pixel.inline_controller()
    }

    /// Drains the inline controller's recorded effects.
    pub fn take_inline_effects(&mut self) -> Vec<effects::Effect> {
        self.pixel.take_inline_effects()
    }

    /// Whether any modal or anchored overlay owns the frame right now.
    fn overlay_open(&self) -> bool {
        self.input.overlay_open()
    }

    /// The pixel cell size in effect: the probed size, or the graphics
    /// module's fallback when the terminal did not answer the probe.
    fn cell_size(&self) -> effects::CellSize {
        self.pixel.cell_size()
    }

    /// Snapshots the frame's view facts and re-plans the pixel chrome. Pure
    /// state update; the event loop drains the resulting effects after
    /// `terminal.draw` through [`App::flush_graphics`].
    fn plan_pixel_chrome(&mut self) {
        let zoom = self.input.zoom.as_ref().map(|zoom| {
            let rect = self.frame.zoom_rect.unwrap_or_else(|| {
                inline_images::zoom_rect(&zoom.attachment, self.frame.layout.main, self.cell_size())
            });
            (zoom.clone(), rect)
        });
        let facts = pixel::PlanFacts {
            layout: self.frame.layout,
            viewport: self.frame.layout.viewport,
            face_rect: self.frame.face_rect,
            overlay_open: self.overlay_open(),
            overlay_card: self.input.overlay_card(
                self.frame.layout.viewport,
                &self.frame.layout,
                self.tabs.len(),
            ),
            active_tab: self.active_tab_rect(),
            hovered_tab: self.hover_tab_rect,
            composer_focused: self.input.composer_focused(),
            composer_busy: self.active().is_busy(),
            rail_cards: self.frame.rail_cards.clone(),
            zoom,
            inline_images: self.frame.inline_images.clone(),
            scroll: self.scroll,
            main_inner: self.frame.layout.main_inner,
        };
        self.pixel.plan(facts);
    }

    pub fn revalidate_graphics_after_draw(&mut self) {
        self.pixel.revalidate_after_draw();
    }

    pub fn flush_graphics(&mut self, effects: &mut effects::Effects) {
        self.pixel.finish_frame(effects);
    }

    /// Handles a terminal resize event; ratatui autoresizes (and clears the
    /// whole viewport) inside the next `terminal.draw`, so a resize is one
    /// full-screen clear and shares the re-placement scheduling below.
    pub fn handle_resize(&mut self) {
        self.clear_selection_state();
        self.note_full_screen_clear();
    }

    /// Handles any full-screen clear — a resize, an explicit
    /// `terminal.clear()`, or ratatui's autoresize — scheduling the
    /// re-placement of the surviving graphics.
    pub fn note_full_screen_clear(&mut self) {
        self.clear_selection_state();
        self.pixel.note_full_screen_clear();
    }

    fn selection_view_signature(&self) -> SelectionViewSignature {
        let end_row = self.selection.bounds().map_or(0, |(_, end)| end.row);
        let rows = self
            .frame
            .rendered_rows
            .iter()
            .take(end_row.saturating_add(1))
            .cloned()
            .collect();
        SelectionViewSignature {
            tab: self.active().id,
            width: self.frame.layout.main_inner.width,
            end_row,
            rows,
        }
    }

    fn clear_selection_drag_status(&mut self) {
        if self
            .status
            .as_ref()
            .is_some_and(|status| status.text == input::SELECTION_DRAG_HINT)
        {
            self.status = None;
        }
    }

    fn clear_selection_state(&mut self) {
        self.selection.clear();
        self.selection_view = None;
        self.pending_hitbox = None;
        self.clear_selection_drag_status();
    }

    fn reconcile_selection_view(&mut self) {
        let Some(signature) = self.selection_view.take() else {
            return;
        };
        if self.selection == Selection::default() {
            return;
        }
        let stale = signature.tab != self.active().id
            || signature.width != self.frame.layout.main_inner.width
            || signature.end_row >= self.frame.rendered_rows.len()
            || self.frame.rendered_rows[..=signature.end_row] != signature.rows[..];
        if stale {
            self.clear_selection_state();
        } else {
            self.selection_view = Some(signature);
        }
    }

    pub(crate) fn finish_clipboard_write(&mut self, result: io::Result<()>) {
        match result {
            Ok(()) => {
                if let Some(status) = self.pending_copy_status.take() {
                    self.set_status(status, Duration::from_millis(1500));
                }
            }
            Err(error) => {
                self.pending_copy_status = None;
                self.set_status(
                    format!("clipboard write failed: {error}"),
                    Duration::from_secs(5),
                );
            }
        }
    }

    /// Drops every inline placement immediately (tab switch/overlay/explicit
    /// cleanup). Cached image bytes are released too.
    pub fn clear_inline_images(&mut self) {
        self.pixel.clear_inline();
        self.frame.inline_images.clear();
        self.frame.zoom_rect = None;
        self.close_zoom();
    }

    /// The trust-rail snapshot for the active tab, derived from the live deps
    /// and active tab so sandbox rebuilds and instruction loads cannot leave
    /// stale session facts in the rail.
    pub fn active_trust(&self) -> TrustInfo {
        let snapshot = self.active().transcript_snapshot();
        TrustInfo {
            agent_name: snapshot.name.to_string(),
            posture: self.deps.sandbox_posture.clone(),
            ssh_forwarding: self.deps.sandbox.forwards_ssh_agent(),
            keyring_forwarding: self.deps.sandbox.forwards_keyring(),
            ssh_key_warning: self.deps.sandbox.ssh_key_hiding_warning().cloned(),
            git_hook_warning: self.deps.sandbox.git_hook_warning(),
            git_branch: trust_panel::read_git_branch(&self.deps.workspace),
            instructions: self.deps.instructions.rail_lines(),
            mcp_servers: self
                .deps
                .mcp_manager
                .as_ref()
                .map(|manager| manager.trust_servers())
                .unwrap_or_default(),
            writable_paths: self
                .deps
                .sandbox
                .writable()
                .all()
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            telemetry: snapshot.telemetry().clone(),
            control_plane: self.deps.control_plane.snapshot(),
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
        self.input.approval.prune_closed();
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
        self.clear_selection_state();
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

    /// Queues a host-privileged control-plane request for user confirmation.
    ///
    /// The calling session is resolved to its tab name when one exists; the
    /// session id is always shown even if the tab has already closed.
    pub(crate) fn handle_control_plane_approval_request(
        &mut self,
        request: crate::ctl::ControlPlaneApprovalRequest,
    ) {
        if request.reply.is_closed() {
            return;
        }
        let session_label = self
            .tabs
            .tab_for_session(&request.session_id)
            .and_then(|id| self.tabs.tab(id))
            .map(|tab| tab.transcript_snapshot().name.to_string())
            .unwrap_or_else(|| "closed session".to_string());
        self.input.approval.push(request, session_label);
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

    /// Records the current MCP catalog on every live runtime (main and
    /// subagent tabs alike) so each independently delivers a compact MCP
    /// catalog-update note at its next turn boundary if it changed. Never
    /// rewrites the stable system prompt or the initial context message.
    fn broadcast_mcp_catalog(&mut self, catalog: String) {
        for tab in &self.tabs {
            if let Some(runtime) = tab.transcript_snapshot().runtime() {
                runtime.set_mcp_catalog(catalog.clone());
            }
        }
    }

    /// Applies a refreshed MCP catalog from the host listener: stores it for
    /// future runtimes and queues an independent update note on every live
    /// runtime. Safe to call between turns or while a turn is in flight.
    pub(crate) fn apply_mcp_catalog_update(&mut self, catalog: String) {
        self.deps.mcp_catalog = catalog.clone();
        self.broadcast_mcp_catalog(catalog);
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
            .deliver_activation_with_kind(session.skill_activations(), false, |text| {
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
            tab.announce_skill(&skill_block_body(&skill));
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
            if delivered.is_payload {
                runtime.inject_contract_message(delivered.text);
            } else {
                runtime.inject_user_message(delivered.text);
            }
        }
        self.start_turn(prompt, ui_tx)
    }

    /// Queues `message` on the active tab without starting a turn.
    fn enqueue_message(&mut self, text: String, attachments: Vec<Attachment>) {
        let Some(id) = self.tabs.active_id() else {
            return;
        };
        let Some(summary) = self
            .tabs
            .tab_mut(id)
            .map(|tab| tab.queue_message(text, attachments))
        else {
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
        let allowed_roots = vec![
            self.deps.workspace.clone(),
            self.deps.session.dir().to_path_buf(),
            attachment::attachments_dir(&self.deps.session),
        ];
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
            let Some(path) = attachment::resolve_local_image_path(
                &image.target,
                &self.deps.workspace,
                &allowed_roots,
            ) else {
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
                initial_context: crate::prompt::initial_context(
                    &self.deps.instructions,
                    &catalog,
                    &self.deps.mcp_catalog,
                ),
                skills_catalog: catalog,
                mcp_catalog: self.deps.mcp_catalog.clone(),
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
        runtime.set_mcp_catalog(self.deps.mcp_catalog.clone());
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
        // New-turn catalog check: record the current catalogs so the runtime
        // can emit independent harness update notes at this turn boundary when
        // either differs from what was last delivered. This never touches the
        // system prompt or initial context.
        runtime.set_skill_catalog(catalog);
        runtime.set_mcp_catalog(self.deps.mcp_catalog.clone());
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
            let _ = runtime
                .session()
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

    /// Undoes the exact user block for a turn that could not start and
    /// restores the composer text.
    pub fn restore_after_failed_submit(&mut self, receipt: &SubmissionReceipt) {
        self.tabs
            .active_mut()
            .session_mut()
            .rollback_submission(receipt);
        self.composer.insert_text(receipt.prompt());
        self.scroll_to_end();
    }

    /// Applies one agent event for the tab with stable identity `id` to the UI
    /// state. The ordering rules live in [`event_application`]; this only
    /// executes the effects it returns. Late events for a removed tab are
    /// ignored.
    pub fn apply_agent_event(&mut self, id: TabId, event: AgentEvent) {
        let Some(effects) = event_application::apply_event(
            id,
            event,
            &mut self.tabs,
            event_application::ViewFacts {
                follow_tail: self.follow_tail,
            },
            Instant::now(),
        ) else {
            return;
        };
        self.execute_event_effects(id, effects);
    }

    /// Executes the shell-side residue of one applied agent event or job
    /// state: footer status, markdown-image attachment, chrome interruption,
    /// tail scroll, removal bookkeeping, auto-close evaluation, and the
    /// finished-subagent toast/notification hand-off.
    fn execute_event_effects(&mut self, id: TabId, effects: event_application::EventEffects) {
        if let Some((text, duration)) = effects.status {
            self.set_status(text, duration);
        }
        if let Some((block_index, text)) = effects.attach_images {
            self.attach_markdown_images(id, block_index, &text);
        }
        if effects.interrupted {
            self.chrome_interrupted = true;
        }
        if effects.scroll {
            self.scroll_to_end();
        }
        if let Some(removed) = effects.removed {
            self.apply_tab_removal(removed);
        }
        if effects.close_policy == event_application::ClosePolicy::AutoClose {
            self.consider_auto_close(id);
        }
    }

    /// Persists and applies a settings config without resetting the session.
    ///
    /// The sandbox is rebuilt only when a field baked into it at
    /// construction changed (writable paths, env allowlist names, forwarding,
    /// agent socket), and the main runtime's stable system prompt and sandbox
    /// are pointed at the new environment for its next turn. Subagent tabs are
    /// spawn-frozen: they keep the sandbox and system prompt they were created
    /// with. Provider,
    /// model, and context settings are read from the shared config at each
    /// turn start, so only the shared `Arc<RwLock<Config>>` needs updating for
    /// them to take effect.
    pub(crate) fn save_settings(&mut self, config: Config) {
        let (sandbox_changed, mcp_changed) = {
            let current = self
                .deps
                .config
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Every field is baked into the sandbox at construction, so a
            // change to any of them requires a rebuild.
            let sandbox_changed = current.sandbox.extra_writable_paths
                != config.sandbox.extra_writable_paths
                || current.sandbox.env_allowlist != config.sandbox.env_allowlist
                || current.sandbox.forward_ssh_agent != config.sandbox.forward_ssh_agent
                || current.sandbox.ssh_agent_socket != config.sandbox.ssh_agent_socket
                || current.sandbox.forward_keyring != config.sandbox.forward_keyring
                || current.sandbox.keyring_bus_address != config.sandbox.keyring_bus_address
                || current.sandbox.shadow_ssh_config != config.sandbox.shadow_ssh_config
                || current.sandbox.hide_ssh_keys != config.sandbox.hide_ssh_keys;
            (sandbox_changed, current.mcp != config.mcp)
        };

        let new_sandbox = if sandbox_changed {
            let posture = if self.deps.sandbox_posture == Posture::Unsafe.label() {
                Posture::Unsafe
            } else {
                Posture::Bubblewrap
            };
            match Sandbox::with_posture(
                &config,
                &self.deps.workspace,
                self.deps.session.layout(),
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

        // Validate/resolve staged MCP settings before persisting so a failed
        // save (or malformed `.mcp.json`) leaves the live manager untouched.
        let prepared_mcp = if mcp_changed {
            match &self.deps.mcp_manager {
                Some(manager) => {
                    match manager.prepare_reconfigure_with_workspace(&config, &self.deps.workspace)
                    {
                        Ok(prepared) => Some((manager.clone(), prepared)),
                        Err(error) => {
                            let message = format!("cannot apply MCP settings: {error}");
                            if let Some(settings) = self.input.settings.as_mut() {
                                settings.set_error(message.clone());
                            }
                            self.set_status(message, Duration::from_secs(6));
                            return;
                        }
                    }
                }
                None => None,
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
        let mut mcp_refresh_error = None;
        if let Some((manager, prepared)) = prepared_mcp {
            manager.apply_prepared_reconfigure(prepared);
            match manager.rendered_catalog_blocking() {
                Ok(catalog) => {
                    self.deps.mcp_catalog = catalog.clone();
                    self.broadcast_mcp_catalog(catalog);
                }
                Err(error) => {
                    mcp_refresh_error = Some(format!("cannot refresh MCP catalog: {error}"));
                }
            }
        }
        if config.subagent_auto_close == AutoCloseMode::Off {
            self.tabs.clear_auto_close_deferrals();
        }
        if let Some(sandbox) = new_sandbox {
            if let Some(warning) = self.deps.sandbox.git_hook_warning() {
                sandbox.record_git_hook_warning(warning);
            }
            self.deps.sandbox = Arc::new(sandbox);
        }
        // Rebuild only from workspace/sandbox: the stable system
        // prompt never embeds project instructions or the skills catalog.
        self.deps.system_prompt =
            crate::prompt::system_prompt(&self.deps.workspace, &self.deps.sandbox);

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
        if let Some(message) = mcp_refresh_error {
            if let Some(settings) = self.input.settings.as_mut() {
                settings.set_error(message.clone());
            }
            self.set_status(message, Duration::from_secs(6));
        } else {
            self.input.settings = None;
            self.set_status(
                "✔ settings saved — provider/model apply to the next turn",
                Duration::from_secs(4),
            );
        }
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
    /// so `start_turn_in` and the per-tab queue work unchanged. Job events and
    /// the manager's terminal `Finished` state go through the same
    /// [`event_application`] rules as the main agent, so markdown/tool/error
    /// rendering and close/auto-close bookkeeping are identical.
    pub fn apply_subagent_event(
        &mut self,
        event: SubagentUiEvent,
    ) -> Option<event_application::FinishedJob> {
        match event {
            SubagentUiEvent::Spawned(info) => {
                self.add_subagent_tab(info);
                None
            }
            SubagentUiEvent::Event { id, event } => {
                let tab_id = self.tabs.job_tab(&id)?;
                if let Some(effects) = event_application::apply_event(
                    tab_id,
                    event,
                    &mut self.tabs,
                    event_application::ViewFacts {
                        follow_tail: self.follow_tail,
                    },
                    Instant::now(),
                ) {
                    self.execute_event_effects(tab_id, effects);
                }
                None
            }
            SubagentUiEvent::Finished { id, state } => {
                let tab_id = self.tabs.job_tab(&id)?;
                let effects = event_application::apply_job_state(&id, state, &mut self.tabs)?;
                let finished = effects.finished.clone();
                // The toast/notification paths run before auto-close so a
                // removal keeps its completion toast alive for the fallback.
                if let Some(job) = &finished {
                    self.raise_subagent_toast(tab_id, job.failed);
                }
                self.execute_event_effects(tab_id, effects);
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
        finished: &event_application::FinishedJob,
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

    let mut guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    // Probe once after entering the alternate screen. Results are advisory:
    // slow/malformed/missing replies leave the terminal text-only.
    let capabilities = effects::probe();
    guard.set_capabilities(capabilities.clone());

    let mut app = App::new(deps);
    app.set_capabilities(capabilities.clone());
    app.report_graphics_capabilities(&capabilities);
    // `Terminal::new`/`clear` above cleared the whole screen, which the
    // graphics protocol treats as removing every image. Nothing is applied
    // yet, but recording the clear here keeps the startup path on the same
    // revalidation rule as later resizes and explicit clears.
    app.note_full_screen_clear();
    let mut external = ExternalEvents {
        subagent_events: app.deps.subagent_events.take(),
        skill_invocations: app.deps.skill_invocations.take(),
        compact_requests: app.deps.compact_requests.take(),
        control_plane_approvals: app.deps.control_plane_approvals.take(),
        mcp_catalog_updates: app.deps.mcp_catalog_updates.take(),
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
type ControlPlaneApprovals = mpsc::UnboundedReceiver<crate::ctl::ControlPlaneApprovalRequest>;
type McpCatalogUpdates = mpsc::UnboundedReceiver<String>;

struct ExternalEvents {
    subagent_events: Option<SubagentEvents>,
    skill_invocations: Option<SkillInvocations>,
    compact_requests: Option<CompactRequests>,
    control_plane_approvals: Option<ControlPlaneApprovals>,
    mcp_catalog_updates: Option<McpCatalogUpdates>,
}

async fn next_compact_request(
    rx: &mut Option<CompactRequests>,
) -> Option<crate::ctl::CompactRequest> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_control_plane_approval(
    rx: &mut Option<ControlPlaneApprovals>,
) -> Option<crate::ctl::ControlPlaneApprovalRequest> {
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

async fn next_mcp_catalog_update(rx: &mut Option<McpCatalogUpdates>) -> Option<String> {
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
        // `draw_frame` owns synchronized framing and flushes graphics; see
        // docs/architecture.md ("terminal profile + effects seam").
        let draw_result = draw_frame(terminal, app, guard.effects_mut());
        draw_result?;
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
            maybe = next_control_plane_approval(&mut external.control_plane_approvals) => {
                if let Some(request) = maybe {
                    app.handle_control_plane_approval_request(request);
                }
            }
            maybe = next_mcp_catalog_update(&mut external.mcp_catalog_updates) => {
                match maybe {
                    Some(catalog) => app.apply_mcp_catalog_update(catalog),
                    None => external.mcp_catalog_updates = None,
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
        AppAction::Copy(text) => {
            let result = write_clipboard(&text);
            app.finish_clipboard_write(result);
        }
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
    stdout.write_all(terminal::clipboard_sequence(text).as_bytes())?;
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

/// Renders one frame and atomically replaces `app.frame` with its output.
pub fn render(frame: &mut Frame<'_>, app: &mut App) {
    let pixel_mode = app.pixel_mode();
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
    let rail_info = app.active_trust();
    render_top_rail(frame, &mut out, app, pixel_mode, &rail_info);
    render_main(frame, &mut out, app, pixel_mode, &rail_info);
    let trust_highlight = app.trust_copy_focus.or_else(|| app.hovered_copy_field());
    // The face is a pixel surface too, but it goes through the shared graphics
    // layer. When pixel graphics are unusable the rail keeps its text fallback
    // instead of drawing through a second image protocol.
    // One overlay selection style: filled accent bar with chrome off, foreground
    // emphasis with it on (see `theme::selection`).
    let overlay_selection = theme::selection(pixel_chrome);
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
    app.input.approval.render(frame, frame.area());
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
    app.plan_pixel_chrome();
    app.reconcile_selection_view();
}

/// Reserved main-tab slash command that runs manual context compaction.
pub const COMPACT_COMMAND: &str = "/compact";

/// [`COMPACT_COMMAND`] without its leading slash, so it can name the picker's
/// built-in row.
pub const COMPACT_PICKER_NAME: &str = "compact";

/// Whether composer text is exactly the reserved `/compact` command.
pub(crate) fn is_compact_command(text: &str) -> bool {
    text.trim() == COMPACT_COMMAND
}

/// Reserved main-tab slash command that rescans skill files and updates the
/// catalog.
pub const REFRESH_SKILLS_COMMAND: &str = "/refresh-skills";

/// [`REFRESH_SKILLS_COMMAND`] without its leading slash, so it can name the
/// picker's built-in row.
pub const REFRESH_SKILLS_PICKER_NAME: &str = "refresh-skills";

/// Whether composer text is exactly the reserved `/refresh-skills` command.
pub(crate) fn is_refresh_skills_command(text: &str) -> bool {
    text.trim() == REFRESH_SKILLS_COMMAND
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
