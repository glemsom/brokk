# TUI

TUI shell, terminal effects seam, graphics/chrome, and interaction surfaces.

## tui

`TuiDeps` is the complete dependency set for the shell:

```rust
pub struct TuiDeps {
    pub config: Arc<RwLock<Config>>,
    pub session: Session,
    pub workspace: PathBuf,
    pub sandbox_posture: String,           // "bubblewrap" | "unsafe"
    pub provider_factory: ProviderFactory, // builds a provider at turn start
    pub sandbox: Arc<Sandbox>,             // used for every bash call
    pub system_prompt: String,             // rendered prompt for the main agent
    pub subagent_events: Option<mpsc::UnboundedReceiver<SubagentUiEvent>>,
    pub skill_invocations: Option<mpsc::UnboundedReceiver<SkillInvocation>>,
    pub compact_requests: Option<mpsc::UnboundedReceiver<CompactRequest>>,
    pub skills: Arc<RwLock<SkillLoader>>,  // frozen at startup; explicit refresh rescans; subagent manager shares it
    pub instructions: InstructionSet,      // AGENTS.md files, loaded once at startup
    pub mcp_catalog: String,               // rendered MCP catalog snapshot; blank = explicit none-enabled note
    pub mcp_manager: Option<Arc<McpManager>>, // shared manager; settings save re-resolves it
    pub mcp_catalog_updates: Option<mpsc::UnboundedReceiver<String>>, // host list_changed refresh snapshots; None in tests
    pub config_path: Option<PathBuf>,      // --config override; None = Config::save
    pub control_plane: ctl::ControlPlaneObserver, // shared accepted-caller recorder for the trust rail
    pub control_plane_approvals: Option<mpsc::UnboundedReceiver<ctl::ControlPlaneApprovalRequest>>,
}
pub async fn run(deps: TuiDeps) -> anyhow::Result<()>;
```

`skill_invocations` carries `SkillInvocation { session_id, name, source }`
events for main-session and subagent `brokk ctl skill` calls. The shell routes
each event to the tab whose `session_id` matches, so the rail records skills per
agent and ignores events for removed tabs. `compact_requests` carries
`CompactRequest { session_id, reply }` from each handler's `CompactCtl`; the
shell routes it by `session_id` to the owning tab (main or subagent), runs the
guarded path idle-only, and replies once after applying that compaction's
`Done`: `Ok(notice)` on success or a clean `Err(message)` for busy, failure,
edit-won, or a tab closed/removed before completion. The main and each subagent
socket share this request channel but tag their own session id, so a subagent's
`brokk ctl compact` compacts only that subagent's tab. The same session-wide
observer (`ctl::ControlPlaneObserver`, passed to the main server and each
subagent server) records accepted callers from every control socket; the rail
reads a snapshot each frame. `control_plane_approvals` carries
`ControlPlaneApprovalRequest { session_id, origin, method, detail, reply }`
from the gate on each control socket to the shell's modal host-action
confirmation. Enter/`y` approves, Esc/`n` denies; the modal shows the calling
tab name, session id, origin, method, and the affected server/tool, target, or
subagent name/prompt preview. Multiple requests queue; a request whose caller
disconnected is pruned on tick and its closed reply is ignored. With no
receiver (tests or headless), the gate still auto-approves methods enabled in
the shared `ApprovalConfig` and refuses the rest with a clear method error
instead of approving them.

`App::active_trust() -> TrustInfo` builds the rail snapshot for the active tab
from live sources: shared session facts come from `deps` (posture from
`sandbox_posture`, SSH/keyring forwarding, SSH key-hiding bypass warning, and
writable paths from the current sandbox, workspace and branch read from
`deps.workspace`, instructions from `deps.instructions.rail_lines()`, and the
latest control-plane caller posture from `deps.control_plane.snapshot()`),
while the telemetry header's agent name and
one cloned `TabTelemetry` value come from the active tab's
`TabSessionSnapshot::telemetry()`. There is no mutable session-level `TrustInfo`
cache to refresh; each frame derives one snapshot and reuses it for the rail,
top-rail chip, and welcome posture. That telemetry owns model, context
window/used, token/cache totals, turns/cap, usage-reported flag, elapsed time,
session GUID/temp, and invoked skills. Each tab owns its own counters; `Usage`
events update only that tab, so one agent can never overwrite another's context
gauge. Subagent tabs capture their spawn-frozen model, context window, turn cap,
and session provenance in `TabSession::from_subagent`.

Saving settings updates the main runtime's sandbox/system prompt; subagent
tabs are spawn-frozen and keep their original system prompt and sandbox.
The settings pane edits provider name, base URL, model, wire format, reasoning
effort, context window, session turn cap, the vision toggle, extra writable
paths, sandbox env allowlist names (names only, never values; absent host
variables are skipped, and the trust rail keeps showing writable paths only),
SSH agent forwarding, keyring forwarding, the skills toggle, the `AGENTS.md`
toggle, notifications, auto-approve toggles for sandbox `open_in_browser`,
`mcp_list`/`mcp_describe`, `mcp_call`, and `subagent_spawn`, the MCP master
toggle, `.mcp.json` workspace servers (inert while the MCP master toggle is
off; the row says so), and subagent tab
auto-close (`off`/`successful`/`all`). Enabling `.mcp.json` workspace servers
from off requires explicit confirmation before saving: the pane replaces its
rows with an `MCP WORKSPACE WARNING` saying repository-controlled
configuration can run host commands outside the sandbox, and save is
acknowledged by `Enter`/`y` or cancelled by `Esc`/`n` (which restores the
toggle to its initial off value); saving an already-enabled setting does not
prompt again. `api_key_env` is shown read-only because it is the *name* of a
secret variable, never the secret itself. Env allowlist
entries are validated with the same name rules as MCP env names (no empty,
whitespace, `=`, or NUL, and no duplicates), both inline and again on save so a
hand-edited bad config cannot save through the pane. `Ctrl+S` is the only save
path (committing any in-progress edit first); the pane has no Save/Cancel
action rows. Disabling vision rejects an attachment-bearing turn before it
starts, with a composer/status message; it never silently drops images. Saving
applies notifications live through the chrome snapshot, updates the shared
approval policy for all control-plane gates without a restart, makes the
auto-close policy apply to the next completion without a restart, reconfigures MCP
catalog/resolution immediately for master or workspace toggle changes, and
persists everything in `config.toml`, so the next launch starts with the same
policy.

The TUI owns:

- top rail: a floating one-row bar of tab pills. The main agent tab comes first
  and subagent tabs follow. Each pill carries the tab name and its lifecycle
  status marker; the role lives in the hover tooltip. Clicking a pill switches
  tabs. Pixel chrome fills the active pill (elevated surface, faint accent tint,
  accent border gradient, rim, quiet glow) and lifts a hovered inactive pill by
  one surface step. A right-aligned workspace/branch chip appears when the
  remaining width allows; otherwise it is omitted rather than shortening the
  tab list. Text-only terminals use the same one-row rail with a tinted active
  pill. Every tab carries a process-unique `TabId`
  (`src/tui/mod.rs`) that is independent of its rail position: subagent
  spawn/event/finish routing, queued dispatches, completion-toast targets, tab
  hitboxes, and mission-control cards all target that identity in production,
  and only rendering/ordinal navigation resolves it back to a position.
  `TabRegistry` owns the whole close and auto-close lifecycle and returns
  complete removal outcomes (`RemovedTab` carries the tab, whether the active
  tab changed, and whether completion toasts survive; `AutoCloseOutcome`
  distinguishes deferral from removal). `App` is only an adapter that applies
  view-local side effects and footer status. Closing a settled subagent
  removes it immediately; closing a live one marks it closing, cancels its
  current turn, and removes the tab (and its routing entry) when that turn
  settles. The cancel token, not the runtime's transient busy flag, decides
  whether a turn is live, so a close in the post-`Done` window cannot ghost the
  tab. The main tab is never closable. Because routing is identity-based, late
  events, clicks, toasts, or queued dispatches for a removed tab are discarded
  safely and can never focus or update a different tab. When the active tab
  closes, the nearest surviving tab is activated, preferring the left
  neighbour. Opt-in auto-close (`off`/`successful`/`all`) applies the same
  registry-owned removal lifecycle to settled subagent tabs: only inactive
  tabs close immediately; an active finished tab is deferred until the user
  switches away, and a follow-up turn cancels that deferral. A queued
  follow-up means the job is not finished, so its turn starts instead of
  closing. Interrupted turns are settled but never count as successful.
  Auto-close never touches main, keeps the completion toast alive, and leaves
  the manager's job and answer intact.
- main window: markdown transcript per tab, streaming; distinct error blocks.
- right rail: trust panel scoped to the active agent tab. Telemetry shows that
  tab's model (in a `TELEMETRY · <agent>` header), context and turn budgets as
  gauges with headroom, session token in/out, cache hit percentage, an optional
  estimated cost chip when the model has known pricing, and elapsed measured
  time when available (the flaky last-turn row is not
  rendered); provenance shows the tab's own
  session GUID/temp with copy affordances alongside the shared workspace and git
  branch; the MCP servers card lists every configured/active server with its
  `[U]`/`[W]` provenance tag (the CLI and JSON renderings keep the full
  `[user]` / `[workspace, untrusted]` labels), availability status or short
  unavailable reason, a shadowed-workspace marker on the winning user server,
  and an explicit unavailable workspace row when a user server wins a name
  collision; the skills card lists that tab's invocations with `[U]`/`[W]`
  provenance tags in the same healthy/warning accents.
  When SSH key hiding is requested but bypassed, a warning-accent
  `SSH KEY WARNING` card appears between posture and telemetry with the
  warning text and drops only when the rail has no room. A warning-accent
  `GIT HOOK WARNING` card appears in the same place when a sandboxed command
  changed workspace hook machinery or `core.hooksPath`. Posture, writable
  paths, project instructions, and MCP servers stay session-wide. Wide rails
  place the two gauges side by side; short rails fall back to inline meters.
- composer: 2–8 rows, shift+enter newline, `@` autocomplete, `/` skill picker,
  busy queue chip; Enter sends. A row of image chips (type, size, remove with
  Ctrl+X) appears above the composer while attachments are pending; the busy
  queue preserves both text and attachments. Chips and the sent multimodal
  message keep the arrival order stable, and the count/byte/dimension limits are
  enforced with actionable statuses.
- clipboard input: `Ctrl+V` emits a real Kitty `OSC 5522` read request through
  the effects seam (`Effect::ReadClipboard`, base64 MIME preference list); the
  reply is parsed/reassembled and attached. Ordinary bracketed text paste still
  inserts text, and terminals without clipboard-paste events simply ignore the
  request. A bracketed paste that is a `file://` URL or an existing local image
  path is treated as drag-and-drop and goes through the same
  validation/storage path, with no raw path text leaked into the composer.
- markdown images: `![alt](path)` in assistant messages with a safe local path
  or in-root `file://` URL whose canonical target stays within the workspace,
  session, or attachment roots are stored as `AttachmentOrigin::Markdown` and
  rendered by the same inline image pipeline; remote URLs, outside-root or
  remote-host `file://` targets, other schemes, parent traversal, symlink
  escapes, outside-root host paths, missing files, and unsupported targets
  keep the alt text and are never fetched or opened.
- settings overlay (`Ctrl+S` or `F2`), Esc interrupt, Ctrl+C quit, F6/Ctrl+Y
  copy focus, drag-select copy via OSC 52.
- `Ctrl+K` command palette (`tui/palette.rs`): fuzzy grouped actions for tab
  navigation, closing a tab, copy, scrolling, settings, and quit. Copy is
  split into **Copy conversation** (conversation rows only, outer blank rows
  trimmed, soft wraps joined and refused as nothing-to-copy on the welcome
  screen) and **Copy all rows** (raw rendered rows joined with hard newlines).
  It owns every key while open (filter text never reaches the composer, picker,
  or transcript), closes on Esc, and dispatches the same actions as the direct
  shortcuts. The "Close tab" entry mirrors `Ctrl+W`.
- `Ctrl+W` closes the active subagent tab. The composer footer hints this
  shortcut only while a subagent tab is active. The main orchestrator tab is
  never closable from any surface.
- `F3` mission control (`tui/mission.rs`): a centered overlay listing every
  agent tab as a card, plus capped completion/failure toasts for subagents.
  Selecting a card (click or Up/Down + Enter) focuses that tab and closes the
  overlay; Esc closes it. Every non-main card carries a clickable `×` close
  affordance, `x`/`Delete` closes the selected subagent, and `X` closes every
  finished subagent tab at once while leaving main and running tabs alone. The
  palette's "Mission control" entry opens the same overlay.
- terminal ownership: alt screen, brand colors with panic hook, mouse capture
  (always enabled and disabled on exit/panic), and kitty keyboard enhancements
  where supported. At startup Brokk queries and
  saves the default fg/bg (OSC 10/11), all 16 ANSI palette entries (OSC 4),
  cursor color (OSC 12), and selection fg/bg (OSC 17/19), then sets the fixed
  brand values; child processes and syntax highlighting inherit the palette.
  Every original is restored on clean exit and from the panic hook. Every
  non-cell escape (default colors, palette, cursor, selection, graphics,
  clipboard reads, hyperlinks, synchronized output, title, progress,
  notifications, pointer/focus) goes through `tui/effects.rs`. The clean-exit
  guard and panic hook share one cleanup effect list
  (`terminal::cleanup_effects`), so both restore the same colors, clear
  progress, disable focus reporting, reset an open hyperlink, and delete
  graphics; cleanup twice is safe.
- slash commands are main-tab only: on a subagent tab `/` is ordinary text and
  never opens the picker or invokes a skill or compaction; follow-up text
  messages still work. `/compact` is a reserved built-in main-tab slash command
  that runs manual working-context compaction: Enter on the `/` picker's
  built-in row, direct Enter on `/compact`, and busy Enter on `/compact` all
  route to the same idle-only guarded path. It shadows a skill named `compact`.
  The picker keeps Tab for completion and only Enter activates the built-in, so
  Tab on the built-in row still completes `/<name> ` rather than dispatching.
  Built-in rows live in `tui::skill_picker::BUILTIN_ROWS`, lead the list, and
  match on their name only — matching a command's description would let it claim
  unrelated queries and make `Enter` act on a list that shows no match. The
  command palette lists the same action as a `Compact context` entry, which is
  how a session-bound `ctl compact` reaches a tab whose composer gate would
  otherwise reject the slash command.
- `tui/input.rs` owns the modal and anchored-overlay state (`InputOwner`:
  settings, palette, mission control, skill picker, `@` autocomplete, zoom) and
  the dispatch interface for key, mouse, and paste input. The shell renders
  from `App::input` and no longer keeps independent modal flags for dispatch.
  Adding a modal surface changes only this owner (state, ownership table, key /
  pointer handling) plus its renderer.

```rust
pub struct InputOwner {
    pub settings: Option<SettingsPane>,
    pub palette: CommandPalette,
    pub mission: MissionControl,
    pub picker: SkillPicker,
    pub autocomplete: Autocomplete,
    pub zoom: Option<ZoomImage>,
    pub zoom_rect: Option<Rect>,
}
impl InputOwner {
    pub fn modal_owner(&self, kind: InputKind) -> Option<InputSurface>;
    pub fn overlay_open(&self) -> bool;       // frame-dimming overlays; not zoom
    pub fn composer_focused(&self) -> bool;   // same unobscured-shell predicate
    pub fn overlay_card(&self, viewport: Rect, layout: &LayoutAreas, tab_count: usize) -> Option<Rect>;
    pub fn open_settings(&mut self, config: &Config);
    pub fn open_palette(&mut self);
    pub fn open_mission_control(&mut self, tab_count: usize, active_tab: usize);
    pub fn open_skill_picker(&mut self, loader: &SkillLoader);
    pub fn open_zoom(&mut self, attachment: Attachment);
    pub fn handle_key(&mut self, key: KeyEvent, ctx: &InputContext<'_>) -> Option<Command>;
    pub fn handle_mouse(&mut self, mouse: MouseEvent, ctx: &InputContext<'_>) -> Option<Command>;
    pub fn handle_paste(&mut self, text: &str) -> Command; // Settings edits; other modal owners consume; else PasteText
}
```

  `InputContext` carries the shell-owned `tab_ids`, resolved pointer `hitbox`,
  and Esc focus/hover flags so dispatch decisions stay in `tui/input.rs`. The priority order lives in that
  one owner: settings, skill picker, command palette, mission control,
  autocomplete, zoom for keys (autocomplete and zoom claim only their own
  keys); palette, settings, mission control, zoom for mouse presses (the skill
  picker is not mouse-modal); settings, skill picker, palette, mission control
  for paste. Every modality consults it instead of re-encoding the ladder.
  Mouse wheel scrolling is the deliberate exception and still moves the active
  transcript while an overlay is open. Paste is consumed whenever settings,
  mission control, the skill picker, or the palette owns input, so pasted text
  never leaks into the composer. Zoom is an input overlay rendered on the
  shell, not a frame-dimming overlay, so `overlay_open` excludes it; the shell
  renders composer focus and inline visibility from `composer_focused`.
  Modal transitions (`open_settings`, `open_mission_control`, `open_palette`,
  `open_skill_picker`, `open_zoom`) live on `InputOwner`; shell methods are thin
  wrappers for graphics/loader side effects. `InputOwner::handle_key` and
  `handle_mouse` return command outcomes for modal open/close and shell-visible
  transitions, leaving component-local editing state (palette query, settings
  edit/selection, picker filter) in those component handlers. Zoom keys also
  dispatch through `InputOwner::handle_key`; Esc passes through its
  hover/transcript-focus precedence via `InputContext`. Modal behavior is
  testable directly through `InputOwner` without constructing a shell.
- `tui/input.rs` also owns the single `Command` type. Direct shortcuts, palette
  entries (`PaletteAction` is an alias), hitbox actions (`HitboxAction` is an
  alias), and input-state transitions (hover, selection, pending hitbox,
  autocomplete movement, trust-copy focus, transcript focus, composer key
  input, paste) normalize to it. `App::apply_command` performs every shell and
  input state transition routed through commands in one place (components keep
  their own local editing state), returning only the residual terminal/async outcome
  (`Copy`, `OpenLink`, `ReadClipboard`, `Quit`, `Submit`, `InvokeSkill`).
  `Command::Submit` is produced after the user block is appended (by composer
  submission and retry) and carries the `SubmissionReceipt` for that exact
  block. `App::finish_command` is the one place a failed turn start recovers:
  it rolls back the receipt's block, restores the composer text, appends the
  error block, and sets the status for both keyboard and mouse paths. Tests
  assert the returned command/outcome and state at the `App` seam without
  terminal side effects.
- `tui/mod.rs` also owns shell-local state transitions folded back from the
  former controller seam: settings application/persistence, subagent bridge
  routing, and queued-message dispatch, with tests beside it in
  `src/tui/controller_tests.rs`. Known debt: transcript rendering and layout
  still live in `tui/mod.rs`; splitting them further is intentionally deferred.

## terminal profile + effects seam

`tui/effects.rs` is the only place that turns intent into non-cell escape
sequences. Render code and modules emit `Effect` values; they never write raw
escapes. `Effects::new` takes an explicit resolved `PixelMode`; `Effects` gates
each effect on the probed `Capabilities` and that `PixelMode`, then hands it to
an `EffectSink`. Production uses `TerminalSink` (stdout); tests use
`RecordingSink` and assert exact sequences through the pure
`sequence_for(&Effect, &Capabilities, PixelMode)` builder. One shared support
predicate feeds both `sequence_for` and `Effects::emit`. Color ownership is
unconditional: the emitter always records and restores default, palette,
cursor, and selection colors. `TerminalGuard::enter` resolves the pixel mode
when probed capabilities arrive, and every frame's flush hands the seam the
resolved `PixelMode`, so capability and emission cannot drift between planning
and emission.

Graphics intent is structured (`Effect::Graphics(GraphicsEffect::{Transmit,
Place, Delete, DeletePlacement})` with `GraphicsPlacement::{Absolute, Sliced,
Placeholder}`). `tui/graphics.rs` plans identities/geometry only; the effects
seam builds every `\x1b_G...` escape, including chunked PNG transmission.
Clipboard reads (`Effect::ReadClipboard`) and hyperlinks
(`Effect::Hyperlink`/`ResetHyperlink`/`HyperlinkPreview`) use the same seam and
capability gates.

```rust
pub struct FrameOutput { /* layout: LayoutAreas, max_scroll, inline_images,
                             rendered_rows, transcript_hitboxes,
                             trust_copy_hitboxes, rail_cards, tab_hitboxes,
                             mission_card_rects, mission_close_rects,
                             toast_hitboxes, interaction, face_rect, zoom_rect */ }
```

`src/tui/frame.rs` owns one frame's derived output as a single value:
`App::frame` is replaced atomically at the end of `render`, and input dispatch,
interaction hit testing, chrome planning, and inline image planning read only
that current artifact. Early returns while drawing a tiny or hidden area
therefore clear the previous frame's hitboxes, copy rows, and zoom geometry
instead of leaving them live.

The capability profile is advisory and session-scoped:

```rust
pub struct Capabilities {
    pub kitty_graphics: bool,
    pub unicode_placeholders: bool,
    pub graphics_animation: bool,
    pub shared_memory: bool,
    pub clipboard_paste: bool,
    pub synchronized_output: bool,
    pub progress_osc: bool,
    pub hyperlinks: bool,
    pub pointer_shapes: bool,
    pub text_sizing: bool,
    pub focus_reporting: bool,
    pub cell_size: Option<CellSize>,
    pub multiplexer: Option<String>,   // "tmux" | "zellij"
}
```

`probe()` runs once after entering the alternate screen, writes its queries,
and reads replies with a bounded timeout (250 ms, `PROBE_TIMEOUT`); it never
blocks startup. `Capabilities::from_probe_replies(replies, env)` is the pure
parser used by tests. `kitty_graphics` is queried directly with the Kitty
graphics protocol (`a=q`, query id 31) and requires an `OK` reply; an error
reply disables pixels. Cell pixel size is derived from `CSI 14 t` (text area in
pixels) divided by `CSI 18 t` (text area in cells), with `CSI 16 t` as a direct
fallback. DECRQM supplies synchronized-output/focus support. Other capabilities
(unicode placeholders, animation, shared memory, progress, hyperlinks, pointer
shapes, text sizing, clipboard paste) are advertised by the detected terminal
family (Kitty/Ghostty) because the protocol has no independent query; they are
recorded as advisory, not inferred from unrelated replies. Empty, malformed, or
timed-out replies degrade to `Capabilities::text_only()` (the detected
multiplexer is still recorded) and are logged through `tracing` without the raw
replies, so no secrets leak. `is_graphics_usable()` is `kitty_graphics && multiplexer.is_none()`.

```rust
pub enum PixelMode { Active, TextOnly }
impl PixelMode {
    pub fn resolve(caps: &Capabilities) -> Self;
    pub fn is_active(self) -> bool;
}
```

`PixelMode` is the one resolved pixel gate: usable `kitty_graphics` capability
without a multiplexer. `PixelChrome::new` and `PixelChrome::set_capabilities`
resolve it once when capabilities are known (`tui/pixel.rs` owns the resolved
mode between frames); `App::render` reads that stored mode instead of resolving
per frame and passes it to every render helper (shell, top rail, main
transcript, zoom, composer, chrome planning, and inline images), so no render
site re-derives the conjunction. `ChromeController::update`/`update_face` and
`InlineImageController::update_inline`/`update_zoom` take that `PixelMode`
instead of re-checking capabilities, and `PixelChrome::finish_frame` hands the
resolved decision to the effects seam each frame/flush.

The frame loop wraps each `terminal.draw` in `BeginSynchronizedOutput` /
`EndSynchronizedOutput` when the profile supports it. The clean-exit guard and
panic hook both run the same idempotent cleanup: default fg/bg restore, ANSI
palette / cursor / selection restore to the exact captured originals (or a
terminal reset sequence when the query did not answer), and `CleanupGraphics`;
graphics cleanup is gated by the resolved `PixelMode`, so unusable capabilities
emit no graphics cleanup escape. `TerminalGuard::set_capabilities` resolves that
mode from the probed capabilities and updates the panic state alongside it.
Running cleanup twice is safe.

Terminal chrome is a small state machine in `tui/effects.rs` rather than render
code. `App::chrome_state()` derives one of `Idle`, `Thinking`, `BashRunning`,
`Interrupted`, `Error`, or `Done` from the active tab (busy + running tool calls,
the sticky failed/done marker, and an interrupt flag set by Esc), and
`TerminalChrome::apply` turns that snapshot into effects:

- title: `brokk · <tab>` when idle, `brokk · <tab> · thinking|running|done|error|
  interrupted` otherwise, emitted only when the state or active tab changes, so
  streamed tokens never flicker the title;
- progress (`OSC 9;4`): indeterminate while thinking or a bash call runs, error
  on failure, cleared on completion, interruption, error dismissal, and quit;
  updates are de-duplicated and rate-limited (`CHROME_PROGRESS_INTERVAL`);
- notifications: only for completion/failure, only when focus reporting has
  explicitly reported the terminal unfocused, only when
  `terminal.notifications` is enabled, and no more than once per
  `CHROME_NOTIFICATION_INTERVAL`, so duplicates from a failed turn's trailing
  `Done` event are suppressed. A finished subagent (`Done`/`Failed`) uses the
  same focus/settings/rate-limit gates for its desktop notification while still
  raising the in-app toast;
- focus reporting: enabled after the probe when the profile supports it,
  `FocusGained`/`FocusLost` update the state, and both clean exit and the panic
  hook switch it back off (along with clearing any active progress).

Unsupported terminals degrade silently: `Effects` gates progress and focus
effects on `Capabilities`, while title/notification sequences are best-effort
informational escapes that text-only terminals ignore.

There is no graphics policy in configuration: the startup probe always includes
the Kitty graphics query, and the probed capability profile alone decides
whether pixels are usable. A terminal in tmux/zellij or an unsupported terminal
keeps `is_graphics_usable()` false, so `PixelMode::TextOnly` suppresses
`Effect::Graphics`/`Effect::CleanupGraphics` and `App` plans no shell chrome,
inline image, zoom, or face placement. After the startup probe, Brokk surfaces
a user-visible in-app toast warning that Kitty graphics were not detected
(tmux/zellij or an unsupported terminal disables pixel graphics) and that it
will run in text-only fallback with degraded visuals; it also logs the warning
through `tracing` and never aborts startup or writes it on non-TTY paths.
`terminal.notifications` is read from the shared config on each chrome
snapshot, so disabling it stops completion/failure notifications immediately.

Brand ownership covers more than the default fg/bg. `src/tui/theme.rs` defines
`ANSI_PALETTE` (16 fixed RGB entries: near-black, red, green, amber, blue,
violet, cyan, text, then brighter variants), `CURSOR_LINE`, and
`SELECTION_FG`/`SELECTION_BG` (= background on accent). `ANSI_PALETTE` relies
on conventional ANSI slot order, so its literal RGB entries stay unnamed.
Startup captures the originals with a short-timeout query and applies these
values through `SetPaletteColor`, `SetCursorColor`, and `SetSelectionColors`. Because ANSI
0–15 are terminal-owned, child-process output and syntax highlighting read as
part of the same interface. Color ownership is always enabled; there is no
setting to suppress the query or these sequences.

## Graphics layer and layered chrome

`tui/graphics.rs` owns pixel identities, placements, z-order, and the bounded
PNG cache. It never renders text: all text, selection, and copy behavior stays
in ordinary ratatui cells. Chrome is planned declaratively from the layout,
theme, and any open overlay as a list of surfaces: an ambient brand backdrop
covering the full viewport, elevated cards behind the top rail, main window,
trust rail, and composer, and a dimmed backdrop plus elevated card while an
overlay owns the frame. Card borders carry a static vertical brand gradient so
every surface reads as finished without any focus-dependent styling. Every card
also carries a one-pixel steel top rim (`ChromePalette::rim`: `BORDER_TOP` at
reduced alpha) so the light source reads consistently; the composer keeps that
accent rim on top of it. Each card reserves
shadow bleed outside its layout rectangle and renders an ambient shadow plus a
tight contact shadow into it. The main window, trust rail, and composer share
one ambient/contact pair so their edges read as a single lit surface.

When pixel chrome is active the renderers keep the cell border rectangle for
layout but leave its border cells blank, so the Kitty hairline is the only
outline. The text-only path keeps `Block::bordered(Rounded)` as its fallback.
This is why the same inner rectangles drive transcript, composer, and rail
geometry in both modes.

The trust rail uses the same rule one level down. `tui/trust_panel.rs` owns the
rail's fit policy and content plan in a pure `plan(area, info) -> RailPlan`:
the reserved face rectangle, one `graphics::RailCard` per surviving section in
reading order, the telemetry card's selected layout, and the wrapped or
ellipsized provenance lines. The shell calls `plan` once per frame, uses
`plan.face` for the pixel face placement and passes `plan.cards` to the chrome
plan through `ShellChromeHints`; `trust_panel::render` is the text adapter over
the same plan and returns only the provenance copy hitboxes. Renderers consume
the planned telemetry layout and provenance lines instead of re-measuring the
card or re-wrapping values.
The card type lives in `graphics.rs` beside
`ChromeSurface`, so the graphics layer stays independent of the trust renderer. Each card
becomes a rounded `ChromeSurface` at `z = -4` (above the trust card, below the
face and text) with the elevated fill one step above the trust card, a
`fill` gradient, a low-alpha border gradient in the section's semantic accent, a
small contact shadow, one-cell bleed, one-cell inset, and `clip = Some(trust)` so
the micro-card light never leaves the rail. Keys are stable
(`rail:posture`, `rail:ssh_warning`, `rail:git_hook_warning`, `rail:control`,
`rail:telemetry`, `rail:provenance`, `rail:instructions`, `rail:mcp`,
`rail:skills`). The `rail:ssh_warning` and `rail:git_hook_warning` cards are
planned between posture and telemetry only when the live sandbox reports an
SSH key-hiding bypass or hook-machinery change respectively, sized to their
wrapped warning text and dropped only when no room remains. The `rail:control`
card is planned after those warning cards and before telemetry only once a
control-plane caller has been recorded; it shows the latest caller's
`HOST`/`SANDBOX`/`UNKNOWN` origin, method, and recorded counts, with a neutral
accent for host callers and the warning accent for sandbox or unclassified
callers. The `rail:mcp` card is planned only when MCP
servers are configured/active (after instructions, before skills), so an
unconfigured session adds no empty card and existing empty-rail snapshots stay
unchanged. The
bordered block still computes the section's inner rectangle, so in pixel mode
only the top border row is replaced by a typographic header (accent dot +
muted label); every value and gauge keeps the exact text-mode row and column.
Text-only terminals keep the boxed cards and their snapshots unchanged.

```rust
pub struct RailCard {
    pub key: &'static str,   // stable chrome key, e.g. "rail:posture"
    pub rect: Rect,          // the section block that was drawn
    pub accent: Rgba,        // semantic hairline/header accent
}
pub enum TelemetryLayout { Wide, Full, Compact, Tiny }
pub struct ProvenanceLayout {
    pub compact: bool,
    pub guid_lines: Vec<String>, // wrapped full values, or one ellipsized line
    pub temp_lines: Vec<String>,
}
pub struct RailPlan {
    pub area: Rect,           // the rail rectangle the plan was computed for
    pub face: Option<Rect>,   // reserved face rectangle, when it fits
    pub cards: Vec<RailCard>, // surviving sections in reading order
    pub telemetry_layout: TelemetryLayout, // chosen from the planned card inner size
    pub provenance: Option<ProvenanceLayout>, // planned content when the card survives
}
pub fn plan(area: Rect, info: &TrustInfo) -> RailPlan;
pub fn render(frame, plan: &RailPlan, info, highlighted_copy, pixel_chrome)
    -> Vec<CopyHitbox>;
```

```rust
pub struct ImageId(pub u32);
pub struct ImageIdAllocator { /* Arc<AtomicU32>, starts at 1 */ }
impl ImageIdAllocator {
    pub fn new() -> Self;
    pub fn allocate(&self) -> ImageId;  // non-zero, never reused after deletion
}
pub struct GraphicKey(pub String);
pub enum PlacementMode {
    Absolute { x: u16, y: u16, w: u16, h: u16 },
    Sliced { x: u16, y: u16, w: u16, h: u16, source: SourceRect },
    Placeholder { x: u16, y: u16 },
}
pub struct Placement {
    pub key: GraphicKey,
    pub id: ImageId,
    pub z: i32,                 // negative draws behind text
    pub mode: PlacementMode,
    pub bytes_hash: u64,
}
pub struct SourceRect { pub x: u32, pub y: u32, pub w: u32, pub h: u32 }
pub struct GraphicsLayer { /* shared allocator, placements, bounded cache, commands */ }
impl GraphicsLayer {
    pub fn new(budget_bytes: usize) -> Self;
    pub fn with_allocator(budget_bytes: usize, ids: ImageIdAllocator) -> Self;
    pub fn place(&mut self, key: GraphicKey, z: i32, mode: PlacementMode, bytes: &[u8]) -> &Placement;
    pub fn remove(&mut self, key: &GraphicKey);
    pub fn clear(&mut self);
    pub fn forget_caches(&mut self);
    pub fn retain_visible(&mut self, visible_rows: std::ops::Range<usize>);
    pub fn retain_keys(&mut self, keys: &BTreeSet<GraphicKey>);
    pub fn retain_cached(&mut self, keys: &BTreeSet<GraphicKey>);
    pub fn placements(&self) -> impl Iterator<Item = &Placement>;
    pub fn ordered_placements(&self) -> Vec<&Placement>;
    pub fn revalidate_with(&mut self, bytes_for: impl Fn(&GraphicKey) -> Option<Vec<u8>>);
    pub fn take_effects(&mut self) -> Vec<Effect>;
}
pub struct ChromeSurface { /* key, rect, z, radius_px, inset_px, bleed_x, bleed_y,
                             fill, gradient, border, border_gradient,
                             shadow, ambient_shadow, glow, clip, glow_clip, rim */ }
pub struct ChromeSpec { pub viewport: Rect, pub surfaces: Vec<ChromeSurface> }
pub struct ShellChromeHints { pub active_tab: Option<Rect>, pub hovered_tab: Option<Rect>,
                              pub composer_focused: bool, pub composer_busy: bool,
                              pub rail_cards: Vec<RailCard> }
pub fn plan_shell_chrome(layout: &LayoutAreas, palette: ChromePalette) -> ChromeSpec;
pub fn plan_shell_chrome_with(layout: &LayoutAreas, palette: ChromePalette,
                              hints: ShellChromeHints) -> ChromeSpec;
pub fn plan_overlay_chrome(frame_area: Rect, card: Rect, palette: ChromePalette) -> ChromeSpec;
pub fn render_chrome_png(surface: &ChromeSurface, cell: CellSize) -> Vec<u8>;
pub fn render_chrome_png_in(surface: &ChromeSurface, canvas: Rect, cell: CellSize) -> Vec<u8>;
```

The shell plan uses z=-10 for the ambient backdrop, z=-6/-5 for the cards, and
z=-4 for trust micro-cards and the active tab pill, so every decoration stays
behind ordinary text cells. The backdrop rectangle is
`LayoutAreas::viewport`, not the union of the cards: it includes the one-cell
desk margin, so the desk is visible around the shell and the backdrop never
shrinks to a strip. `ChromeSpec::viewport` is the same rectangle and is what
clamps every card's shadow bleed. There is no focus glow outside the declared
hints: pointer presses never re-plan chrome. Overlay chrome uses z=-30 for the
full-frame dim layer and z=-20 for the card. Renderers expose their popup
rectangle (`SettingsPane::popup_area`, `palette::overlay_area`, the autocomplete
`popup_area`, and the skill-picker area) so the pixel card and the text card
always match.

Overlay selections follow the visible-surface rule. `theme::selection(pixel_chrome)`
is the single source of the selected-row style: with pixel chrome off it is the
filled accent bar; with pixel chrome on it is a foreground-only bold accent, so
the command palette, mission control, the skill picker, the `@` autocomplete,
and settings keep their selection visible when the card image hides cell
backgrounds. Fuzzy-match fragments stay underlined on the selected palette row
in both modes.

Identifier and cache rules:

- Chrome, the trust-rail face, inline transcript images, and zoom are distinct
  graphics layers but draw their ids from one terminal-global
  `ImageIdAllocator` owned by `App`. Ids are non-zero and never reused after a
  layer deletes them, so one layer's placement or delete can never target
  another layer's image. Each layer keeps its own key namespace, cache, and
  placement map.
- `place` reuses the existing `ImageId` when the content hash is unchanged, so
  an idle frame emits no transmission and no new placement. Changed bytes
  allocate a new id: the old image is deleted, the new PNG is retransmitted, and
  a fresh placement is emitted.
- Transmissions are `a=t,f=100` PNG chunks of at most 4096 base64 characters,
  each with `q=2` so the terminal never sends replies. Re-placement uses
  `a=p,i=<id>,p=1,z=<z>,q=2,C=1` after saving/moving/restoring the cursor, so
  the frame's own cursor state is untouched. Deletes use `a=d` and are quiet.
- The cache is bounded (`DEFAULT_BUDGET_BYTES`, 8 MiB) and evicts the
  least-recently-used asset. Culling an off-screen placement deletes only the
  placement (`d=p`) so the image data stays cached for scrollback.
- `ChromeController` debounces regeneration: a changed layout/theme immediately
  removes only the surfaces whose placement moved (never stretched or stale),
  leaving unchanged cards on screen, then regenerates after `DEBOUNCE_FRAMES`
  stable frames. Rendered PNGs are cached per surface key and declarative
  inputs, so a composer height change (newline added/removed) re-renders and
  retransmits only the cards that actually changed — the full-viewport
  backdrop, top rail, pills, face, and micro-cards keep their ids and cached
  bytes. Cell-size changes invalidate both the placement and render caches.

Integration rules:

- `App` holds the controllers, the probed `Capabilities`, and the resolved
  `PixelMode`. `render` reads that mode, re-plans chrome after layout, and
  passes the same decision to both controllers; the event loop drains
  `take_effects()` and emits each as `Effect::Graphics` *after*
  `terminal.draw` and before ending synchronized output. Render code never
  writes escapes.
- With `PixelMode::TextOnly` (unusable capability/multiplexer) the controller
  holds no placements and emits nothing; every surface keeps its existing text
  layout and border. Capabilities resolve the mode once when they are set, so
  no render site re-checks them.
- The trust-rail face is placed through this same layer
  (`ChromeController::update_face`, key `chrome:face`, z=-3) using the embedded
  `assets/face.png` bytes. `tui/trust_panel.rs`'s `plan` exposes the reserved
  `face` rectangle and `render` draws only the text placeholder when pixel graphics are unavailable,
  unusable, or an overlay hides the shell; there is no second
  `ratatui-image` placement path.
- Shell chrome belongs to the shell, not one tab, so switching tabs reuses the
  same image ids with no retransmission. While settings, the command palette,
  the skill picker, or `@` autocomplete is open, the shell plan is replaced by
  the overlay dim/card plan; closing the overlay restores the shell after the
  same debounce. Clean exit and panic are covered by the existing effects
  `CleanupGraphics` path, so no stale placements survive.
- Resize, cell-size, and theme/palette changes invalidate the plan.
  Unchanged surfaces also keep their image id, placement, and rendered PNG
  entry, so an idle frame, a tab switch, or a layout change to another card
  neither regenerates nor re-transmits unchanged PNGs.
- A full-screen clear is treated as deleting every image. ratatui performs its
  autoresize (and the resulting full-screen clear) inside `terminal.draw`, and
  the graphics protocol treats a clear as removing all placements. The event
  loop therefore forwards `Event::Resize` to `App::handle_resize` and records
  the startup `terminal.clear()` (and any later explicit `terminal.clear()`
  site) through `App::note_full_screen_clear`; after the next successful draw,
  before the frame's effects are flushed, `ChromeController::revalidate`
  and `InlineImageController::revalidate` re-emit `a=p` places for every
  surviving placement. The `Event::Resize` alone cannot be the trigger: the
  event travels SIGWINCH -> reader thread -> `EventStream` and can be drawn
  behind other ready `select!` branches, so the first frame at the new size
  may perform the clear before the event is processed. `PixelChrome::plan`
  (`tui/pixel.rs`) therefore also compares the frame's rendered viewport with
  the viewport the last planned chrome spec was built for
  (`PixelChrome::planned_viewport`) and schedules the re-placement when they
  differ, so an autoresize clear is detected from the rendered geometry even
  when no event has arrived. No PNG is retransmitted: the ids and cached
  transmissions survive the clear. Nothing filters which placements come back,
  because the controller cannot know which images the terminal still holds:
  a surface whose geometry the resize changed is placed again by the debounce
  a frame or two later, while one whose rectangle survived (the face, and any
  card the new plan keeps) is emitted by nothing else. Filtering revalidation
  on geometry or viewport leaves exactly those surfaces gone. Revalidation
  assumes `Place` is sufficient for ids the terminal still holds; if a terminal
  discards the transmitted data itself, the next plan regeneration retransmits
  through the ordinary cache path.


#### Elevation ladder and desk spacing

The surface ladder is a fixed design contract in `tui/theme.rs`:

| Role | Constant | RGB | Use |
|---|---|---|---|
| Desk | `BG` | `#04060a` | terminal background, backdrop base, card gradient floor |
| Panel | `PANEL` | `#0a0e16` | main window, trust rail, card fill top |
| Elevated | `ELEVATED` | `#0f1520` | top rail, composer, selected chips |
| Cursor line | `CURSOR_LINE` | `#131a27` | focused text row, one step above elevated |

Accent (`#2ee6f6`), the semantic colors, and the ANSI palette are unchanged
apart from index 0, which is `BG` itself. Every foreground keeps at least as
much WCAG contrast against the ladder after darkening as before, the gains
being largest on the surfaces that sit closest to the text (`TAB_ACTIVE`,
`CURSOR_LINE`). The theme tests assert the exact ladder and a visible
per-channel/per-sum step between roles, not merely a monotonic ordering.

Spacing rules:

- `layout_with_chrome(area, composer_rows, chip_rows, mode)` owns the shell
  geometry for one [`ShellMode`]: `Flush` is the text-only composition and
  `Chrome` is the pixel-chrome shell. It always records `viewport = area`.
  `layout`, `layout_with_chip`, and `layout_with_desk(bool)` are thin
  compatibility wrappers that select a mode.
- In `ShellMode::Chrome` the shell is inset by one cell on all four sides when
  the viewport is at least `DESK_MARGIN_MIN_WIDTH` (80) by
  `DESK_MARGIN_MIN_HEIGHT` (24). Chrome also reserves a one-row gap between the
  tab bar and the body cards so the floating cards do not crowd the bar.
- `ShellMode::Flush` always keeps the flush composition with the body directly
  below the one-row rail, so text-only terminals stay close to the
  pre-elevation shell.
- The desk margin adds at most two rows and two columns; the rail gap adds at
  most one row. The desk drops out below 80x24, and the gap drops out when the
  body has no row to spare.
- The existing two-column main/rail gutter and one-row gutter above the
  composer are unchanged. `footer` remains the last row of the inset area.
- Card bleed is clipped to `viewport`, so a wide terminal shows cast shadow on
  the left, right, top, and bottom of each card. Clips only prevent light from
  crossing into an adjacent opaque card; they no longer pin a card's shadow to
  the viewport edge. Text and copy hitboxes are cell geometry and never depend
  on the desk margin.

## Inline transcript images and zoom

Attachments recorded by ticket 41 are owned by their transcript block
(`TranscriptBlock::attachments`). `tui/transcript.rs` reserves a stable
image block after each user message and records its geometry in
`TranscriptArtifact::images` plus a `HitboxAction::ZoomImage` hitbox. The block
height is computed from the image's pixel aspect ratio and the terminal cell
size, so streaming text never changes the image's shape or position.

`tui/inline_images.rs` owns the pixel side:

- `InlineImageController` plans absolute/sliced placements from the transcript
  scroll offset and the visible transcript rectangle. Only the visible slice of
  a partially scrolled image is placed, using the kitty source rectangle
  (`x`, `y`, `w`, `h` in pixels) with `c`/`r` display cells.
- Graphic keys include the attachment id and the display size class
  (`img:<id>@<w>x<h>`). Scrolling changes only the placement, never the key, so
  an off-screen image loses its placement (`d=p`) while its transmission stays
  cached; scrolling back re-places it without retransmitting.
- Placements are cleared on tab switch, settings/palette/picker open, zoom
  open/close, and controller reset. Clean exit and panic still rely on the
  shared effects `CleanupGraphics` delete-all sequence.
- The zoom overlay is drawn as a centered text block; when the resolved pixel
  mode is active the same source is placed at positive z inside the overlay. `Esc` or any left
  click closes it and is consumed by the overlay, so transcript scroll,
  selection, and the active tab are untouched. Inline image blocks are part of
  keyboard focus traversal (`Alt+Left`/`Alt+Right`), and `Enter` on a focused
  image opens the same zoom as a click.
- Terminals without graphics (or in a multiplexer) never emit pixel escapes.
  The artifact keeps the readable text placeholder: display filename, MIME
  type, byte size, and pixel dimensions, with a `click to zoom · open · copy`
  hint. Zoom covers the whole block; the `open` and `copy` words carry
  higher-z transcript hitboxes that call the same safe host opener
  (`LinkTarget::File`) and plain `Command::Copy` path. They are ordinary
  transcript hitboxes, so drag-selection still wins and copy text never gains
  image metadata. Animated attachments add one `motion is not preserved (first
  frame)` row; downscale/animation notes otherwise come from `Attachment.note`.
- Markdown image references in assistant messages are resolved when the message
  completes only when their canonical file lies within the workspace, session,
  or attachment roots (and the path has no parent traversal or URL scheme),
  stored with `AttachmentOrigin::Markdown`, and recorded against the block so
  they use this exact inline layout. The markdown renderer rewrites image
  syntax to alt text, so remote images and rejected targets fall back to alt
  text and are never fetched or linked.

## Transcript artifact and interaction registry

`tui/transcript.rs` renders one tab into a `TranscriptArtifact`: ordered
`TranscriptRow`s (`text` is the exact plain copy text, `spans` the styled
rendering, `links` future rich metadata) plus transcript-relative `Hitbox`es.
`TranscriptArtifact::images` carries the inline image blocks reserved after user
messages. The same module owns welcome/landing rows, text wrapping, markdown row
assembly, and tool-card body formatting, so there is one source of truth for
what the transcript says and where it is.

`InteractionRegistry` composes those hitboxes with the frame's tab strips and
trust-rail copy affordances into screen space, rebuilt every frame. Mouse
resolution is centralized in `App::handle_mouse`: an open overlay wins every
press, then active controls, then transcript hitboxes. A press on the transcript
starts a drag-selection and defers hitbox activation to release, so drag-select always wins; hover never
starts a selection. `InteractionRegistry::begin_frame` drops
hitboxes when the frame size changes, so a resize cannot leave stale controls
clickable. Copy text is only ever the artifact's plain rows (no escapes or
decoration).

The one input an overlay does not own is the mouse wheel. A wheel reaches the
active tab's transcript wherever the pointer lands, so it still scrolls with
mission control, settings, or the palette open: an overlay owns presses, never the
wheel, because a wheel moves the same transcript the page keys move. One notch
moves `WHEEL_SCROLL_ROWS` rows, and `scroll_by` keeps its tail-following rule
intact.

## Hover, links, pointer shapes, and tooltips

`MouseEventKind::Moved` updates hover state only: it never starts a selection,
captures a drag, or mutates the transcript. The hovered hitbox is resolved
through the same `InteractionRegistry` as clicks, so tabs, transcript links,
copy affordances, expand/collapse controls, and trust-rail copy rows all behave
consistently. A hovered control is painted with the hover style; drag-selection
always wins, and selection styling takes precedence over hover. With pixel
chrome on, the transcript selection also moves into the foreground through
`theme::selection(pixel_chrome)`, since the negative-z backdrop hides cell
fills.

Assistant markdown rows carry `LinkRange` metadata for inline markdown links and
safe bare URLs. Only `http`, `https`, `file`, and existing local paths survive;
control characters, malformed targets, and unsafe schemes are dropped before a
hitbox is created. A link target is re-validated through
`ctl::methods::safe_target`, so clicking a link never hands an arbitrary scheme
or shell fragment to the host. The model-initiated escape hatch
(`open_in_browser`) uses a stricter policy: only `http`/`https` URLs or canonical
regular `.html`/`.htm` documents whose content starts like HTML and that lie
under the workspace, session, or temp directory roots; paths outside those roots,
symlinks resolved out of them, non-HTML files, and arbitrary `file://` URLs are
rejected. Links inside fenced code/diff cards stay plain text. Copy text remains
exactly the visible plain rows: no escape sequences and no hidden URL metadata.

Activation returns `Command::OpenLink(LinkTarget)`; the event loop opens it
through `xdg-open` spawned directly (no shell) and turns failures into a
non-fatal footer status.

Ratatui's cell grid has no per-cell hyperlink attribute, so transcript links
cannot carry true OSC 8 metadata per cell. The feasible native-link surface is
implemented through the effects seam: hovering or keyboard-focusing a link
writes a capability-gated `Effect::HyperlinkPreview` (OSC 8 + label + reset) in
the footer, so the preview itself is terminal-native. Transcript links remain
clickable, keyboard-activatable, and safe through their hitboxes on terminals
that do not support OSC 8. Pointer shapes are requested through
`Effect::SetPointerShape` only while over a clickable surface and reset to the
default on leave; `Effects` suppresses them unless
`Capabilities.pointer_shapes` is set. Hovering a tab also draws a small tooltip
with its name, role, and current status, dismissed by moving away or Esc.

Keyboard traversal reaches the interactive transcript controls without taking
keys from the composer or modal inputs. `Alt+Left`/`Alt+Right` walk links, copy
affordances, and expand/collapse controls in visual order; Enter activates the
focused control with the same action as a click, and Esc clears focus.
Settings, the palette, the skill picker, autocomplete, and ordinary composer
text keep precedence.

## Markdown components: code cards, diffs, tables

`tui/markdown.rs` exposes `render_code_aware`, the transcript's markdown entry
point. It splits fenced code blocks out of the markdown stream and renders each
as a card while the surrounding text keeps the normal `tui-markdown` pipeline.

- A code card has a header row with language, optional filename (from an info
  string such as `rust title=src/main.rs` or `rust filename=...`), line count,
  and a `[copy]` affordance. Its hitbox is `HitboxAction::Copy(exact source)`
  and is registered in the transcript artifact, so activation flows through the
  same interaction registry as tabs and trust-rail copy. The copied text never
  includes the fence, header, gutters, or escape sequences.
- `diff`/`patch` cards color added (`+`) lines green and removed (`-`) lines
  red on the brand palette, with hunk and file headers muted/accented. Copying
  a diff yields the original patch text byte-for-byte.
- Code rows stay one source line each and are not treated as rich links, so a
  URL inside code is plain text. Code text remains ordinary cell spans and
  participates in drag-selection.
- Tables use `tui-markdown` width-aware cell wrapping and column alignment, and
  now draw one quiet divider between body rows instead of a flat grid.
- An unclosed fence (normal while streaming) still renders as a live card. The
  existing transcript cache and `REPARSE_INTERVAL` throttle still bound how
  often the whole transcript is re-parsed during deltas.

## Tool-call cards, quiet rows, and collapsible output

`bash` calls are first-class transcript entries in `tui/transcript.rs`. Each call
keeps a `ToolCard` (stable call id, exact command, timeout, start `Instant`, and
optional completion outcome) in its own tab, so a `ToolCallFinished` event updates
the same block without losing the running timer. A finished call freezes its
elapsed time, so the displayed duration stops at completion.

One presentation rule decides the shape of a standalone call:
`ToolCard::presentation(expanded)` returns
`ToolCallPresentation::Card` only when the call is expanded; every unexpanded
call in every state is `ToolCallPresentation::CompactRow`.

- A call renders as one dim, unframed row while collapsed:
  `⌘ rg --files · ✓ 0.3s · 24 lines`,
  `⌘ cargo test · ● running 1.2s`, or
  `⌘ cargo build · ✖ exit 101 · 2.5s`. The leading label is the call's
  plain-language description when present; a call without one falls back to the
  command's first line exactly as before. The raw command stays the copy/expand
  target. The status badge comes from
  `compact_status_text`: a wordless `✓` for success, `● running` while live,
  and failures that name the reason (`✖ exit N`, `✖ signal N`,
  `✖ timed out`, `✖ interrupted`). Only a quiet success carries a result hint
  (the capture's line count, bytes when the output has no newline, or the
  `→ path` pointer for non-inline output); failures omit it because the exit
  code is the result. The command is clipped to one line and the hint survives
  until the width forces it away; only the status badge survives at the
  narrowest widths. The row adds no border, body rows, or trailing blank row.
  Its whole width is one `HitboxAction::Expand` hitbox keyed by call id, and
  drag-selection still wins because the shell resolves selection before
  hitboxes.
- Expanding a call restores the framed card. Every card is one framed object on
  the elevated surface, using the same `markdown.rs` card-frame helper (top
  border, body row, bottom border) as fenced code cards, with a symmetric
  two-cell inset on both sides. The card renders:
  - one header row carrying the leading label, the live status badge, elapsed
    time, and (when there is room) the timeout: `● running 1.2s`,
    `✓ exit 0 · 1.2s`, `✖ exit 1 · 2.5s`, or the interrupted/timed-out/signal
    variants. The label is `⌘ bash` when the call has no description and the
    description (clipped to keep the badge visible) when it has one. Only the
    badge is semantically coloured — success uses the healthy palette, nonzero
    exits the error palette, and interrupted/timed-out/signal states the muted
    palette — while the frame stays neutral;
  - the exact command as the first body row with a `$ ` prompt, unchanged and
    still the click-to-copy target;
  - the outcome-shaped output as ordinary selectable rows, wrapped inside
    the card's inner width so the right border never breaks. Inline output shows
    every line; non-inline output shows only its `→ path` pointer; empty output
    adds no body rows at all.

Expanding a call shows the framed card for that call, with the full output and a
size-labelled `… N lines · collapse` control, or just `collapse` when there is
no output. Every expanded card carries the control, including a running call
with no outcome yet, so the row can always be restored. Actions live on the card
edges. `[copy cmd]` sits on the header's right edge; `[↻ retry]` joins it only
for a failed call whose turn has ended. The header degrades on narrow terminals
by dropping the timeout and right-edge actions and, before the status badge
itself, the leading label: calls without a description drop the `⌘ bash`
identity prefix, while described calls clip the description with an ellipsis
and drop it only when no room remains. The status badge is the last thing to go.
The command rows keep their exact-copy
hitbox, so clicking the command still copies the raw command byte-for-byte
without the prompt, gutters, borders, or escapes.

#### Replayed tool blocks

A transcript reloaded from disk has no live `ToolCard` state. Each
`BlockKind::Tool` block is parsed back into the same compact row: the first body
line (with the `$ ` prompt stripped) is the command and the next non-empty line
is the status. The row is keyed `block:<index>` and expands to reveal the
persisted block body. This keeps live and replayed transcripts visually
identical while preserving on-demand access to the captured output.

#### Preview and expansion

Preview selection is one pure policy, `tool_output_preview`, so tests pin it
directly instead of only through a full render. The policy is ordered:
non-inline output yields its pointer, empty output yields nothing, and inline
output yields every line. Because only expanded calls render a card body, no
card ever hides output behind an in-card preview marker.

Expansion state lives on each `TranscriptBlock` rather than at a row position,
so scrolling, streaming deltas, tab switches, and resizes preserve it. A live
call is addressed by its call id; a replayed tool block without a card is
addressed by `block:<index>`, following its current index. Running timers are
derived from `Instant` on render and the transcript cache keys on whole elapsed
seconds, so they update in place without reparsing on every frame. Tests can pin
`ToolCard::fixed_elapsed` for deterministic snapshots.

## Retry on failed tool calls

A failed `bash` call offers a `[↻ retry]` control on its header once its turn
has ended and the call is expanded. Failure state is captured on
`ToolCallFinished` into a `RetryCall` record keyed by the stable provider call
id (`AgentTab::retry_calls`), holding the exact command and `BashOutcome`; the
card itself only exposes `HitboxAction::Retry { call_id }` when the tab is idle,
so a running turn never shows a retry control.

Activating the hitbox goes through the interaction registry and
`App::handle_mouse`. The UI never executes the command: it records a
`Notice` in the tab (and in the main session transcript), then starts a normal
agent turn with a visible user message containing the original command and a
compact failure summary (exit code, signal, timeout, or interrupt, plus the
first few output lines). It uses the same `submit_message`/`start_turn_in`/
`Command::Submit { prompt, receipt }` path as typed input, so the agent records
the `UserMessage` and a failed start rolls back that retry block. If the tab became
busy after the card was drawn, the retry message is pushed onto the existing
per-tab queue and dispatched on the next `Done`, never as a duplicate
concurrent turn. Esc cancels a retried turn exactly like any other turn. Retry
messages carry no attachments, but they use the same `QueuedMessage` queue path
as attachment-bearing follow-ups, so attachment context preserved on other
queued messages is unaffected.

## Mission control and agent toasts

`tui/mission.rs` owns the `F3` overlay and the subagent toast stack. The
overlay lists every agent tab (including `main`) as a three-row card: name and
role with status, runtime turns plus token/elapsed telemetry, and the first
line of the tab's most recent transcript block.

Cards are derived from the same state the rail and trust panel render:

- name/role/status come from `AgentTab`'s `TabSessionSnapshot` (`status` is
  exactly `TabStatus::label` and uses the rail's status color);
- turns, token totals, cached tokens, context, and measured elapsed time come
  from `TabSessionSnapshot::telemetry()` and its `TabTelemetry` formatters;
  mission cards apply the live runtime turn count through
  `TabTelemetry::with_runtime_turns`, falling back to the stored turn count
  before a runtime exists. `TurnStarted(count)`, `Usage`, and `Done` update
  that tab's state live, and the rail's telemetry panel uses the same interface
  for the active tab. The rail and the mission-control card for a tab show the
  same per-agent values; there is no cross-tab aggregate in the rail.

The overlay is a centered elevated card, dimmed through the existing overlay
chrome plan when the resolved pixel mode is active, and identical in text-only mode. Card
rows are ordinary cells; the renderer returns `MissionRects { cards, close_rects }`,
each paired with a stable `TabId`. `FrameOutput::compose_interaction` registers card
rectangles as `HitboxAction::MissionCard(TabId)` and non-main close affordances
as `HitboxAction::CloseTab(TabId)`, both with `PRIORITY_OVERLAY` (the close
hitbox has the higher z so it wins over the card it overlaps). Up/Down move the
selection, Enter and a click both activate a card, and Esc (or a second `F3`)
closes. A single-tab session behaves the same way.

Closing is a UI-only action: the manager keeps every job and its final answer,
so the main agent can still retrieve a closed job's result. A settled tab is
removed immediately. Closing a live tab cancels its current turn and removes
the tab only after that turn emits `Done`, so no headless work or ghost tab is
left behind. Removal always drops the tab's queued follow-ups, pending
dispatches, and toasts targeting it; when the removed tab was active it also
resets inline-image/zoom/selection/focus state before activating the nearest
survivor. The main card has no close affordance and `x`/`Delete` on it is a
no-op with a status hint.

Subagent completion and failure raise toasts from the `Finished` bridge event.
`ToastStack` keeps insertion order, caps at `MAX_TOASTS = 3` (oldest dropped
first), and auto-dismisses after `TOAST_TTL` (5 s). Both the clock
(`push_at`, `tick`) and the TTL (`ToastStack::with_ttl`) are injectable for
tests. Hovering a toast pauses its timer and leaving resumes it by shifting
`created` forward by the hovered span; hover is resolved from the previous
frame's toast rectangles and never starts a selection. A click is
`HitboxAction::FocusToast(id)` with overlay priority: it dismisses that toast
and activates its `TabId` target. If auto-close already removed the target tab,
the click focuses main and shows a status note pointing at the main agent's
retrievable result instead of dead-ending. Toasts render only inside the
main/transcript area, which the layout always ends above the composer, so they
cannot cover it.
