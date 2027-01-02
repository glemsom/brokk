# Brokk architecture

This document is the shared contract for all implementers. It describes the
architecture as implemented. `GLOSSARY.md` owns the domain vocabulary; the
"Visual contract" section below is the visual target.

## Ground rules

- Single Rust crate `brokk`, library + binary. GNU/Linux only. Rust edition 2021.
- `devbox run test` must run `cargo test` and pass. `devbox.json` and
  `rust-toolchain.toml` are committed.
- Async runtime: tokio (multi-thread). TUI event loop is async.
- No live network, no live LLM calls in tests. Provider tests use fixture SSE.
- Errors never panic the TUI. Provider/network/harness failures become an
  `AgentEvent::Error` plus a status line; the session stays alive.
- Brokk's own provider API keys come only from environment variables named by
  config; never write keys to disk. Sandboxed processes inherit neither those
  keys nor arbitrary host environment: they receive only the fixed base
  environment, explicitly allowlisted env names, and host capabilities Brokk
  deliberately exposes — SSH-agent forwarding and, when opted in, a scoped
  proxy for the host Secret Service keyring (off by default; see below).
- Logging: `main` installs a non-ANSI file subscriber under
  `$XDG_STATE_HOME/brokk/brokk.log` (`src/logging.rs`) because the TUI owns
  stdout. Malformed-skill warnings and transcript write failures go there; no
  secrets are logged.
- `src/main.rs`, `src/lib.rs`, `Cargo.toml`, and this document are shared
  integration points: change them as additively as possible.
- Every module owns its tests. Prefer behavior-level tests and `insta`
  snapshots. Add `cargo fmt` before committing.
- When a shared type or public seam changes, update this document in the same
  change.
- Navigating: the table below is the map from module to responsibility. `src/`
  module docs are one or two lines that point here; read them for orientation,
  not for the contract.

## Module ownership

| Module | Responsibility |
|---|---|
| `src/config.rs` | typed `Config`, defaults, load/save |
| `src/transcript.rs` | append-only transcript file contract: hardened event append, tolerant typed reading with malformed-line reporting, and turn-resume scanning |
| `src/session.rs` | session directory, `SessionLayout` separating harness-private state from sandbox-visible artifact roots/scratch/socket, metadata and skill-activation persistence through hardened state writes; delegates transcript file IO to `src/transcript.rs` |
| `src/state_file.rs` | private hardened writer for host-owned session state and artifacts: no-follow/regular/current-owner validation, owner-only `0600` creation, atomic temp-file-and-rename, append, create-new, and private-directory helpers |
| `src/sessions.rs` | session discovery/index and metadata/tool-pairing verifier backing the `brokk sessions` CLI and the `--resume` selector; consumes the transcript reader |
| `src/prompt_history.rs` | owner-only JSON Lines store of submitted prompts (`$XDG_STATE_HOME/brokk/prompt-history.jsonl`): tolerant load, 50-entry cap, adjacent dedup, hardened atomic rewrite |
| `src/working_context.rs` | harness-owned working-context files and owned `Session`/conversation: bound provider codec (`bind_provider`/`bind_codec`), initial-load/resume validation and last-good recovery, archive snapshots, sync bookkeeping, codec (`context.codec.json`), active-contract (`context.contracts.json`), and maintenance/backoff (`context.maintenance.json`) sidecars, crash-safe reserialization ordering, `ContextSize` measurements, provider-usage calibration, harness-owned active-contract bookkeeping, pending provider-acceptance state, trim/compaction state transitions/file effects, and the sealed maintenance-pass lifecycle inherited from the smart-zone plan through transaction settlement, outcome/backoff persistence, failure audit, and provider-rejection revert, with no per-call session or codec arguments |
| `src/context_maintenance.rs` | pure smart-zone maintenance policy and arithmetic: trigger/eligibility with diminishing-returns backoff, post-trim compaction decision, summary-input/result and small-window budgets, relative recent verbatim tail boundary, deterministic trim planning (escaped failed-tool stubs, oversized-result excerpts) over calibrated `ContextSize`, growth/savings/outcome arithmetic, persisted maintenance state, and pass-trigger/outcome classification with credential-redacted failure reasons; no IO or runtime orchestration |
| `src/maintenance.rs` | single orchestration interface for context-maintenance passes across automatic, manual, and last-resort triggers: passes the policy/trigger/system into the working-context pass lifecycle, drives trim-then-compact, performs the isolated compaction summary call, accounts and emits compaction usage, emits settled notices, and shapes the classified `PassReport` |
| `src/sandbox.rs` | confinement contract: session-layout consumption (private-root masking, read-only artifact roots, connect-only socket exposure), writable-path set, mount list (`Mount`), env allowlist, boot check, opt-in SSH-agent and keyring forwarding, SSH key-hiding bypass warning, and shared git-hook warning state; argv and the child `Command` are projections of it |
| `src/git_hooks.rs` | before/after snapshots of workspace git hook machinery (effective `core.hooksPath` from system/global/local/worktree config and includes, default and configured hook directories), warning diff, and shared session warning state used by `bash`/turn/trust rail |
| `src/dbus_proxy.rs` | scoped D-Bus proxy exposing only `org.freedesktop.secrets` to sandboxed commands |
| `src/bash.rs` | `bash` tool schema, execution, owner-only no-follow output capture, and git-hook change detection around each command |
| `src/provider/{mod,chat,auth}.rs` | provider trait, chat/completions SSE, auth, shared provider-error snippet formatting and credential redaction |
| `src/provider/responses.rs` | Responses API SSE, Copilot |
| `src/provider/sse.rs` | shared provider SSE request/event driver, cancellation and stream termination policy |
| `src/conversation.rs` | live conversation history and its internal change counter; the only owner of message mutations |
| `src/untrusted.rs` | shared untrusted-text escaping primitive: canonical marker table/escaped forms (see `docs/trust-framing.md`), whitespace-collapsing inline form, line-preserving block form, untrusted-data frame formatter and line parser, and raw reserved-marker detection for validation |
| `src/edit_validation.rs` | harness validation policy over decoded messages: injected-system, forged-harness-prefix, vision-gate, provenance checks, and harness-owned replacement validation |
| `src/stream_collector.rs` | shared provider-stream collector: channel setup, cancellation, post-cancel join timeout, and round-end classification for ordinary turns and compaction summaries |
| `src/agent.rs` | public agent runtime interface, events, and handles; delegates to the turn engine. Public surface ends before `mod tests` (~line 213); the rest of the file is tests |
| `src/tool_record.rs` | per-call tool bookkeeping seam: announces a tool call (started event + transcript), allocates its capture sequence, and finishes it (transcript result, working-context append, finished event) exactly once, in one order |
| `src/turn.rs` | turn engine: runtime core and shared state handles, turn driving, post-round bookkeeping, tool execution, malformed tool-argument repair, retry disposition, and the `MaintenanceHost` adapter over runtime state; maintenance orchestration is delegated to `src/maintenance.rs` |
| `src/compaction.rs` | pure compaction planner over harness-owned active-contract indices, task-focused summary contract, budgeted/prioritised summary input builder, untrusted-context summary formatter (escaped through `src/untrusted.rs`), refusal/size validation |
| `src/estimator.rs` | token estimates, provider-usage `TokenCalibration` factor (bounded/default-identity), calibrated context estimate, shared `ContextSize` measurement/savings, stop/compaction thresholds, and shared context percentage math |
| `src/meter.rs` | model-facing per-turn status meter formatting |
| `src/pricing.rs` | optional per-model token price table and cost estimate |
| `src/provider/retry.rs` | transient-failure classifier and bounded backoff policy |
| `src/provider/failure.rs` | pure failed-round recovery rule table (overflow compaction, tool-call repair, bounded backoff) consumed by the turn loop; async recovery actions are driven by `src/turn.rs` through `src/maintenance.rs` |
| `src/prompt.rs`, `templates/` | versioned system prompt template, single-pass sanitising renderer, trust-tier contract, initial-context renderer |
| `templates/builtin-skills/` | embedded `SKILL.md` capability contracts (non-overwritable) |
| `src/skills.rs` | skill loader frozen at session start with explicit refresh, frontmatter, catalog, trust-labelled activation payload, delivery-kind bookkeeping, embedded builtin skills |
| `src/instructions.rs` | `AGENTS.md` discovery, capping, advisory/untrusted provenance rendering |
| `src/ctl/` | `brokk ctl` CLI, UDS server, methods |
| `src/ctl/compact.rs` | `brokk ctl compact` bridge from a session-bound ctl handler to the TUI event loop |
| `src/ctl/approval.rs` | host-privileged control-plane confirmation details, gate, config-backed auto-approve policy, and approval request shapes |
| `src/ctl/peer.rs` | kernel-backed control-plane caller origin identification and shared caller observer for the trust rail |
| `src/mcp/` | host-side MCP bridge: config resolution, session-lived server manager, stdio and streamable-HTTP transports, JSON-RPC connection/cancellation, result normalization, startup parallel catalog probe and bounded model-facing catalog model/renderer (`catalog.rs`), list/describe projections, `McpCtl` handler, and `brokk mcp` CLI framing |
| `src/subagent.rs` | subagent manager/jobs |
| `src/tui/mod.rs` | TUI shell: top rail, main window, trust rail, composer, terminal ownership, and shell-local state transitions (settings application/persistence, subagent bridge routing, queued-message dispatch, and executing the event applier's `EventEffects`). `mod tests` starts at ~line 3456; read the code above it |
| `src/tui/frame.rs` | per-frame render output (`FrameOutput`): layout, hitboxes, copy rows, inline image blocks, chrome hints, zoom geometry, and the composed interaction registry; `render` replaces it atomically each frame |
| `src/tui/event_application.rs` | tab-level event applier: orders session mutation, compaction-reply settlement, closing-tab removal, queued dispatch, and auto-close for one agent event or job state; returns `EventEffects` for the shell to execute |
| `src/tui/tabs.rs` | owned tab registry: tab identity/order, active selection, subagent job and session routing, per-tab pending dispatches and compact replies, close arbitration and settle-driven removal, subagent auto-close policy and deferral state, finished-subagent close batching, and complete removal outcomes including whether completion toasts survive |
| `src/tui/attachments.rs` | pending composer attachment draft: order, capacity policy, and hand-off/restore to a turn |
| `src/tui/composer.rs` | multiline composer widget, text/cursor state, and prompt-history recall (Up/Down at buffer boundaries, draft restore, edited-recall refusal) |
| `src/tui/replay.rs` | resume transcript replay: persisted transcript events converted to agent events and applied to the main tab before the first draw, with a resume notice and a 200-event cap |
| `src/tui/theme.rs` | fixed brand palette and style constructors shared by every surface |
| `src/tui/palette.rs` | `Ctrl+K` command palette |
| `src/tui/skill_picker.rs` | composer `/` skill picker over the frozen catalog, with the explicit refresh built-in row |
| `src/tui/autocomplete.rs` | `@` file/folder autocomplete for the composer |
| `src/tui/selection.rs` | drag-selection over the transcript and plain-text extraction |
| `src/tui/settings.rs` | settings overlay for non-secret configuration, including explicit workspace `.mcp.json` confirmation warning |
| `src/tui/trust_panel.rs` | right-rail trust panel: telemetry, posture, control-plane caller posture, provenance, instructions, MCP servers, skills, face image |
| `src/tui/approval.rs` | modal confirmation queue for host-privileged control-plane requests from non-host peers |
| `src/tui/effects.rs` | terminal capability profile + the single non-cell escape seam |
| `src/tui/pixel.rs` | pixel-chrome choreography: capabilities, resolved pixel mode, chrome and inline controllers, and the per-frame plan/revalidate/flush ordering |
| `src/tui/graphics.rs` | pixel identities/placements/z-order/cache + declarative chrome PNG plan. `mod tests` starts at ~line 1968 |
| `src/tui/inline_images.rs` | inline transcript image layout, sliced placement controller, and zoom overlay |
| `src/tui/input.rs` | input owner: modal/overlay state plus key/mouse/paste dispatch, modal ownership decision, and the single `Command` seam for keyboard, palette, and hitbox intents |
| `src/tui/terminal.rs` | alternate screen, raw mode, brand color ownership, mouse/bracketed-paste setup, panic/exit guard |
| `src/tui/tab_session.rs` | per-tab transcript session state (identity, transcript, turn/usage/job lifecycle, queues, dispatch marker), mutation interface, render snapshot, and render-cache revision |
| `src/tui/transcript.rs` | structured transcript artifact (rows, copy text, hitboxes) and interaction registry |
| `src/tui/markdown.rs` | brand markdown styling, code/diff cards, width-aware tables, and safe local image references |
| `src/tui/mission.rs` | `F3` mission-control overlay and capped, hover-aware agent toasts |
| `src/assets.rs` | embedded `assets/face.png` |
| `src/attachment.rs` | image attachment validation/normalization/owner-only storage, root-restricted markdown image resolution (including in-root `file://`), and Kitty clipboard packets |
| `src/logging.rs` | non-ANSI file logging |
| `src/error.rs` | shared error type |
| `tests/` | binary-level CLI and devbox integration tests |

## Core types (contract)

These are the minimal shared shapes. Add fields additively; update this
document when you change a shared type. Implementers may add helper methods
freely.

### conversation.rs

`Conversation` is the single owner of live message history and its change
counter. It starts at generation 0 from an optional initial-context string
(seeded as the first `Role::User` message when non-empty); construction does
not advance the counter. Every mutation operation advances the counter
internally and reads never do; there is no public generation accessor and no
manual bump operation, and callers cannot mutate the message vector directly.

```rust
pub struct Conversation { /* messages: Vec<ChatMessage>, generation: u64 */ }

impl Conversation {
    pub fn new(initial_context: impl Into<String>) -> Self;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn messages(&self) -> &[ChatMessage];
    pub fn snapshot(&self) -> Vec<ChatMessage>;
    pub fn append_user_message(&mut self, content: impl Into<String>);
    pub fn append_user_message_with_images(
        &mut self, content: impl Into<String>, attachments: Vec<ImagePart>,
    );
    pub fn append_system_note(&mut self, content: impl Into<String>);
    pub fn append_tool_result(&mut self, call_id: impl Into<String>, content: impl Into<String>);
    pub fn commit_assistant_segment(&mut self, content: impl Into<String>, tool_calls: Vec<ToolCall>);
    pub fn replace_history(&mut self, messages: Vec<ChatMessage>);
}
```

`replace_history` covers initial context loading and compaction; callers take any
preserved tail from `messages()` or `snapshot()` before replacing. The counter
saturates at `u64::MAX`.

### config.rs

```rust
pub struct Config {
    pub provider: ProviderConfig,
    pub session_turn_cap: u32,          // default 250
    pub sandbox: SandboxConfig,
    pub terminal: TerminalConfig,
    pub skills: SkillsConfig,
    pub instructions: InstructionsConfig,
    pub mcp: McpConfig,
    pub approval: ApprovalConfig,
    pub subagent_auto_close: AutoCloseMode, // Off | Successful | All
    pub subagent_max_concurrent_jobs: usize, // default 4; parallel subagent job cap
    pub context_maintenance: ContextMaintenanceConfig,
}

pub struct ApprovalConfig {
    pub auto_approve_mcp_metadata: bool,    // default true; sandbox mcp_list/mcp_describe
    pub auto_approve_subagent_spawn: bool,  // default true; sandbox subagent_spawn
}

pub enum AutoCloseMode { Off, Successful, All } // serde snake_case, default Off

pub struct ContextMaintenanceConfig {
    pub smart_zone_percent: u8, // default 75; constrained to 50..=85 at load/save
}

pub struct ProviderConfig {
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub wire_format: WireFormat,        // Chat | Responses
    pub reasoning_effort: ReasoningEffort, // Auto | None | Low | Medium | High; default Auto
    pub context_window: usize,          // tokens, e.g. 200_000
    pub api_key_env: String,
    pub vision: bool,                   // default true; image attachments allowed
}

pub struct CodecIdentity {
    pub provider: String,
    pub wire_format: WireFormat,
    pub model: String,
    pub base_url: String,
}
// Shared identity for context.codec.json, calibration reset, and
// context.maintenance.json estimate units.

pub enum ReasoningEffort { Auto, None, Low, Medium, High } // serde snake_case, default Auto

pub struct SandboxConfig {
    pub extra_writable_paths: Vec<PathBuf>,
    pub env_allowlist: Vec<String>,     // extra vars; base set fixed
    pub forward_ssh_agent: bool,        // opt-in; default false
    pub ssh_agent_socket: Option<PathBuf>,  // explicit agent socket; wins over SSH_AUTH_SOCK
    pub forward_keyring: bool,          // opt-in; default false; proxies Secret Service
    pub keyring_bus_address: Option<String>, // explicit host bus address; sole source when forwarding on
    pub shadow_ssh_config: bool,        // default true; user-owned read-only /etc/ssh shadow
    pub hide_ssh_keys: bool,            // default true; tmpfs over ~/.ssh with non-secret files shadowed
}

pub struct TerminalConfig {
    pub notifications: bool,          // default true
}
pub struct SkillsConfig { pub enabled: bool }  // default true
pub struct InstructionsConfig { pub enabled: bool }  // default true

pub struct McpConfig {
    pub enabled: bool,                                     // default true
    pub workspace_servers: bool,                           // default false; untrusted .mcp.json
    pub servers: BTreeMap<String, McpServerConfig>,        // default empty
}
pub struct McpServerConfig {
    pub transport: McpServerTransport,                     // Stdio = "stdio" | Http = "http"
    pub command: String,                                   // stdio only
    pub args: Vec<String>,                                 // stdio only; default empty
    pub env_from: Vec<String>,                             // stdio only; host env var names
    pub url: Option<String>,                               // http only
    pub bearer_token_env: Option<String>,                  // http only; env var name
    pub timeout_secs: Option<u64>,                         // optional per-server timeout; > 0
}
```

Terminal color ownership, mouse capture, and pixel graphics are always managed
by Brokk and gated by the probed terminal capabilities, not configuration.
`manage_colors`, `graphics`, and `mouse_capture` were removed from
`TerminalConfig`; unknown serde fields are ignored, so old config files keep
loading cleanly and the keys disappear on the next save. `notifications` is the
only remaining terminal field.

`provider.reasoning_effort` accepts `auto`, `none`, `low`, `medium`, and `high`;
a missing field means `auto` and any other value fails config parsing. Config
round-trips preserve the selected value, and existing config files without the
field keep loading; wire mapping is specified under `provider` below.

`context_maintenance.smart_zone_percent` is the percentage of the configured
`provider.context_window` at which automatic context maintenance starts. It
defaults to `75`, accepts only `50..=85` (out-of-range values fail config
parsing and settings validation), and round-trips under
`[context_maintenance]`. Missing sections and fields load the default.

`subagent_auto_close` is `off` by default. `successful` closes settled
subagent tabs whose turn completed without error or interruption; `all` also
closes failed and cancelled tabs. The main tab is never eligible, and this is a
UI-only policy: the `SubagentManager` keeps every job and answer.

`subagent_max_concurrent_jobs` caps how many subagent jobs may run in
parallel (default 4); lower it when serving from a capacity-limited local
model. A spawn past the cap is a method error naming the current count.

MCP server entries live under `[mcp.servers.<name>]`. Stdio entries use
`transport = "stdio"`, `command`, optional `args`, and optional `env_from`
(environment variable names resolved only on the host into the child
environment). HTTP entries use `transport = "http"`, `url` (an `http://` or
`https://` endpoint), and optional `bearer_token_env` (the host environment
variable name holding a bearer token; the value is resolved on the host at
connection time and never stored). Both transports accept optional
`timeout_secs` (a positive integer overriding the manager's default 30 s
timeout for that server's connection and calls; `0` is rejected and the field
is omitted when unset). Transport-specific fields on the wrong
transport, missing/invalid URLs, invalid environment-variable names, and
malformed entries fail config loading with an error naming the offending
server. URL credentials are rejected and error messages never echo URL
userinfo/query secrets. Missing `[mcp]` keys load defaults (`enabled = true`,
`workspace_servers = false`, no servers); config round-trips preserve entries.
Literal secrets are never stored in config or logs.

The workspace root may also ship a standard `.mcp.json` with an
`mcpServers` object. It is ignored entirely (not read, listed, spawned, or
callable) unless both `[mcp] enabled` and `[mcp] workspace_servers` are true.
Supported entries are stdio (`command`, optional string `args`, optional
literal string `env` map, optional `type = "stdio"`) and streamable HTTP
(`url`, optional `type = "http"`); unknown fields such as HTTP headers or
host auth variables are rejected (and the standard shape has no
`timeout_secs` field). Workspace values are literal: `${VAR}`
references are not expanded, no host environment variables are inherited, and
only the file's literal `env` values reach the child (the executable is still
looked up on host `PATH` without passing `PATH` into the child). Workspace
HTTP servers never read host bearer-token variables. On a name collision the
user-config server wins and remains the target for `describe`/`call`; the
shadowed workspace entry is logged via `tracing::warn` (server name only) and
stays visible both as `shadowed_workspace` metadata on the winning user entry
and as an explicit unavailable `workspace, untrusted` entry (with a
`shadowed by user-configured server` reason) in listings, the catalog, and the
trust rail rather than silently disappearing. Invalid entries in an otherwise valid file become
unavailable servers with server-named errors; a malformed file is logged and
does not abort startup or hide user servers, while a settings save that turns
the toggle on surfaces the file error and keeps the settings pane open.
Enabling `workspace_servers` from off in the settings overlay requires explicit
informed consent: the pane shows a warning that repository-controlled
`.mcp.json` can run host commands outside the sandbox as the user, and the
off-to-on transition is saved only after confirmation; cancel restores the
previous off value. Directly setting `workspace_servers = true` in the trusted
config file is the same opt-in.

`Config::load()` reads `~/.config/brokk/config.toml` (respecting the
`BROKK_CONFIG` override for tests), falls back to defaults for a missing file,
and errors on malformed TOML. `Config::load_from(path)` and `save_to(path)` are
the explicit-path forms used by tests. `Config::save()` writes the live config
back with secrets never included.

### transcript.rs

`src/transcript.rs` owns the append-only `transcript.jsonl` file contract shared
by the session writer and the session reader/verifier:

```rust
pub const TRANSCRIPT_FILE: &str = "transcript.jsonl";
pub struct MalformedLine { pub line: usize, pub error: String }

pub fn append(path: &Path, event: &TranscriptEvent) -> Result<()>;
pub fn read(path: &Path) -> Result<(Vec<TranscriptEvent>, Vec<MalformedLine>)>;
pub fn next_turn(path: &Path) -> u64;
```

`append` serializes one `TranscriptEvent` as a JSON line (with trailing newline)
through the hardened `state_file::append_owner_only` writer. `read` is tolerant:
a missing file is an empty transcript, blank lines are skipped, parseable lines
become typed events, and malformed lines are collected with their 1-based line
number and `serde_json` error text. `next_turn` scans the same parsed events
(malformed lines skipped): no events resumes at `0`, otherwise it returns the
highest recorded `turn` plus one; legacy lines without a `turn` field parse as
turn `0`, so a legacy-only transcript resumes at `1`. `sessions.rs` re-exports
`MalformedLine` so `sessions::MalformedLine` stays public.

### session.rs

```rust
pub struct SessionLayout { /* dir: private session root, scratch: shared /tmp source */ }
impl SessionLayout {
    pub fn new(dir: impl Into<PathBuf>) -> Self;      // scratch defaults to <dir>/tmp
    pub fn with_scratch(self, scratch: impl Into<PathBuf>) -> Self;
    pub fn private_dir(&self) -> &Path;               // harness-private root; masked from sandbox writes
    pub fn scratch(&self) -> &Path;                   // host dir bound writable at sandbox /tmp
    pub fn output_dir(&self) -> PathBuf;              // <dir>/output (read-only artifact)
    pub fn attachments_dir(&self) -> PathBuf;         // <dir>/attachments (read-only artifact)
    pub fn mcp_dir(&self) -> PathBuf;                 // <dir>/mcp (read-only artifact)
    pub fn artifact_dirs(&self) -> Vec<PathBuf>;      // output, attachments, mcp
    pub fn transcript_path(&self) -> PathBuf;
    pub fn socket_path(&self) -> PathBuf;             // <dir>/brokk.sock (connect-only exposure)
    pub fn context_path(&self) -> PathBuf;
    pub fn context_last_good_path(&self) -> PathBuf;
    pub fn context_codec_path(&self) -> PathBuf;
    pub fn context_contracts_path(&self) -> PathBuf;  // <dir>/context.contracts.json (active contracts)
    pub fn context_maintenance_path(&self) -> PathBuf;
    pub fn context_archive_path(&self, id: &str) -> PathBuf;
    pub fn skills_path(&self) -> PathBuf;             // <dir>/skills.json
    pub fn meta_path(&self) -> PathBuf;               // <dir>/session.json
}

pub struct Session { /* id: Uuid v7, layout: SessionLayout, created_at, skill_activations */ }

impl Session {
    pub fn create() -> Result<Self>;                  // ~/.local/state/brokk/sessions/<guid>
    pub fn create_in(root: &Path) -> Result<Self>;    // tests; writes initial session.json
    pub fn open(dir: &Path) -> Result<Self>;          // existing session dir; loads session.json, resumes turns
    pub fn sessions_root() -> PathBuf;                // $XDG_STATE_HOME/brokk/sessions (or ~/.local/state/...)
    pub fn id(&self) -> Uuid;
    pub fn dir(&self) -> &Path;                       // private session directory (layout.private_dir)
    pub fn layout(&self) -> &SessionLayout;
    pub fn layout_with_scratch(&self, scratch: &Path) -> SessionLayout; // subagents share parent scratch
    pub fn output_dir(&self) -> PathBuf;              // <dir>/output
    pub fn tmp_dir(&self) -> PathBuf;                 // layout.scratch(); host backing for sandbox /tmp
    pub fn transcript_path(&self) -> PathBuf;         // <dir>/transcript.jsonl
    pub fn socket_path(&self) -> PathBuf;             // <dir>/brokk.sock
    pub fn context_path(&self) -> PathBuf;            // <dir>/context.json (harness-owned working context)
    pub fn context_last_good_path(&self) -> PathBuf;  // <dir>/context.last-good.json
    pub fn context_codec_path(&self) -> PathBuf;      // <dir>/context.codec.json (codec sidecar)
    pub fn context_contracts_path(&self) -> PathBuf;  // <dir>/context.contracts.json (active-contract bookkeeping)
    pub fn context_maintenance_path(&self) -> PathBuf; // <dir>/context.maintenance.json (backoff state)
    pub fn context_archive_path(&self, id: &str) -> PathBuf; // <dir>/context.archive-<id>.json
    pub fn meta_path(&self) -> PathBuf;               // <dir>/session.json
    pub fn read_meta(&self) -> Result<Option<SessionMeta>>;    // missing => Ok(None), malformed => Err
    pub fn read_meta_in(dir: &Path) -> Result<Option<SessionMeta>>; // same for any session dir
    pub fn write_meta(&self, meta: &SessionMeta) -> Result<()>;    // hardened atomic sidecar write
    pub fn update_meta(&self, f: impl FnOnce(&mut SessionMeta)) -> Result<()>; // read/default, mutate, write
    pub fn skill_activations(&self) -> &SkillActivations;
    pub fn record(&self, event: &TranscriptEvent) -> Result<()>; // hardened owner-only JSONL append, stamped with active turn
    pub fn begin_turn(&self) -> u64;                            // opens the next turn; returns its index
    pub fn current_turn(&self) -> u64;                          // index an untagged event lands in
}

pub const SESSION_META_FILE: &str = "session.json";
pub const SESSION_SCHEMA_VERSION: u32 = 1;

pub struct SessionMeta {
    pub schema_version: u32,
    pub brokk_version: String,
    pub session_id: String,
    pub created_at: String,
    pub workspace: Option<String>,
    pub parent_session_id: Option<String>,
    pub parent_session_dir: Option<String>,
    pub config: Option<Config>, // no secrets: provider keys are only api_key_env names
}

pub struct SkillActivations { /* Arc<Mutex<BTreeSet<String>>>, path: Option<PathBuf> */ }
impl SkillActivations {
    pub fn activate(&self, identity: &str) -> bool;  // true when newly inserted
    pub fn is_active(&self, identity: &str) -> bool;
}

pub struct TranscriptToolCall { pub call_id: String, pub name: String, pub arguments: String }
pub struct TranscriptUsage { pub input_tokens: u64, pub output_tokens: u64,
                             pub cached_tokens: Option<u64> /* serde default None */ }

#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscriptEvent {
    UserMessage { ts: String, turn: u64, content: String },
    AssistantMessage { ts: String, turn: u64, content: String,
                       tool_calls: Vec<TranscriptToolCall> /* serde default empty; omitted when empty */ },
    // One actual provider request and its outcome.
    Round { ts: String, turn: u64, model: String, provider: String,
            wire_format: WireFormat, message_count: u64, tool_count: u64,
            context_estimate: u64, usage: Option<TranscriptUsage> /* serde default None */,
            retry_attempt: u32, outcome: String /* completed|interrupted|failed */,
            duration_ms: u64 },
    ToolCall { ts: String, turn: u64, call_id: String, command: String,
               description: String, timeout_secs: u64 },
    ToolResult { ts: String, turn: u64, call_id: String, exit_code: Option<i32>, output: String,
                 inline: bool, path: Option<String>, bytes: u64, lines: u64, truncated: bool,
                 elapsed_secs: f64 /* fractional seconds; serde default 0.0 */ },
    // bytes = delivered text size (canonical payload or already-active note)
    SkillInvoked { ts: String, turn: u64, name: String, path: String, source: String, bytes: u64 },
    Attachment { ts: String, turn: u64, id: String, mime: String, bytes: u64, width: u32,
                 height: u32, path: String, origin: String },
    Error { ts: String, turn: u64, message: String },
    Notice { ts: String, turn: u64, message: String },
    ContextEditLoaded { ts: String, turn: u64, messages: u64 },
    ContextEditRejected { ts: String, turn: u64, reason: String },
    ContextEditReverted { ts: String, turn: u64, reason: String },
    ContextRestored { ts: String, turn: u64, reason: String },
    ContextCompacted { ts: String, turn: u64, archive: String,
                       before_tokens: u64 /* serde default 0 */,
                       after_tokens: u64 /* serde default 0 */,
                       saved_tokens: u64 /* serde default 0 */,
                       summary_input_tokens: u64,
                       summary_output_tokens: u64,
                       summary_cached_tokens: Option<u64> /* serde default None */ },
    ContextTrimmed { ts: String, turn: u64, archive: String, before_tokens: u64,
                     after_tokens: u64, saved_tokens: u64 },
    ContextMaintenanceSkipped { ts: String, turn: u64, reason: String,
                                before_tokens: u64, after_tokens: u64, saved_tokens: u64 },
    ContextMaintenanceFailed { ts: String, turn: u64, reason: String,
                               before_tokens: u64, after_tokens: u64, saved_tokens: u64 },
}
```

`SessionLayout` is the single source of truth for session-state containment.
The private session root holds the transcript, working context and sidecars,
skill activation state, metadata, shadow copies, and the socket's parent; it is
masked from the sandbox and never mounted writable. Only the artifact roots
(`output/`, `attachments/`, `mcp/`) are exposed read-only at their documented
paths, the scratch directory (`tmp/`, or a parent session's scratch for
subagents) is bound writable at `/tmp`, and the control socket is exposed on a
non-writable parent so sandboxed clients can connect but cannot unlink or
replace it. Main, subagent, and settings-rebuild sandbox construction all
consume the same layout and share the session-wide git-hook warning state.

Every host-owned session-state and working-context write goes through the
private `state_file` helpers. Atomic writes validate an existing target (a
symlink, non-regular file, or foreign-owned file is refused), create a sibling
temporary file with mode `0600` and `O_NOFOLLOW`, verify the target again, and
rename over it; failures remove the temporary file. `append_owner_only` uses
`O_APPEND` with `O_NOFOLLOW | O_NONBLOCK`, refuses an existing symlink,
non-regular, or foreign-owned target, creates a missing file owner-only
(`0600`) on first append, and keeps mode `0600`. `create_new_owner_only`
refuses any existing target and creates `0600` without following symlinks;
`ensure_private_dir` validates that an artifact root is a real owner-owned
directory rather than a symlink. This covers transcript appends, session
metadata, skill activations, working/last-good context files, codec, contract,
and maintenance sidecars, archive snapshots, rollback restores, and output,
attachment, and MCP artifact writes. Refusals are
warnings/errors at the caller: a refused transcript append returns `Err`
(`record_or_warn` logs it and never fails a turn), a refused skill-activation
persist still updates the in-memory set but logs a warning, and a refused
working-context write leaves last-good unadvanced.

`turn` is the grouping key: a turn opens on a user message (`Session::begin_turn`,
called by the turn engine before the prompt is written) and every event recorded
while it is active carries that index, so "what happened on turn N" is a filter
over the file rather than a reconstruction. `Session::record` stamps the event
with the session's active index, which is why producers never thread it; an
event recorded outside a driven turn (a TUI notice, a skill activation) lands in
the most recent one. The index is per session, starts at `0`, and increases
monotonically; it is unrelated to the turn cap counter, which counts
*consumed* turns. Lines written before grouping existed omit the field and read
back as turn `0`. `Session::open` scans `transcript.jsonl` through
`transcript::next_turn` (skipping malformed lines) and resumes the turn counter
after the highest recorded `turn`, so a reopened session never reuses a turn
index; a missing/empty transcript starts at `0` and legacy lines without `turn`
resume at `1`.

`Session::create_in` writes an initial `<session>/session.json` metadata sidecar
(`SESSION_SCHEMA_VERSION = 1`, `brokk_version` from the crate version,
`session_id`, and RFC3339 `created_at`). Callers enrich it via `update_meta`
with `workspace`, a spawn-time `config` snapshot, and parent/child linkage.
The embedded config contains no secrets (provider credentials are named by
`api_key_env` only). A subagent's session records `parent_session_dir` (the
main session directory) and `parent_session_id` when that directory's basename
is a valid session UUID. Metadata is observability: read/write failures warn
and never fail a turn, startup, or spawn. `Session::open` tolerates legacy
directories without `session.json` (metadata reads as `None`; `created_at`
defaults to empty) and malformed sidecars (warn and continue); `read_meta`
itself returns `Err` for a malformed existing file and `Ok(None)` when missing.

The harness-owned working-context file is separate from the append-only audit
transcript: the transcript records what actually happened, while `context.json`
is the model's derived working context that Brokk maintains. `ContextRestored`,
`ContextCompacted`, `ContextTrimmed`, `ContextMaintenanceSkipped`, and
`ContextMaintenanceFailed` are additive events emitted when corrupted persisted
context resets to last-good, compaction succeeds, the smart-zone trim adopts a
deterministic trim plan (carrying the pre-trim archive and before/after/saved
token estimates), maintenance backs off after diminishing returns, or a
maintenance pass fails or is not adopted (carrying the factual reason and
before/after/saved token estimates). The
`ContextEditLoaded`, `ContextEditRejected`, and `ContextEditReverted` variants
are retained in the audit enum so older transcripts still parse, but the
harness no longer emits them. `ContextCompacted` records the original-context
archive reference, before/after/saved token estimates, and the summary call's
provider-reported usage. `context.last-good.json` and archive snapshots
(`context.archive-<id>.json`, written before a successful trim or compaction
and decodable by the active codec) are session-scoped recovery artifacts.

`Attachment` records metadata and the stored path only; image bytes are never
embedded in the transcript.

`AssistantMessage.tool_calls` records the tool calls the model requested on
that segment, including tool-call-only segments with empty `content`, so the
audit trail distinguishes requested calls from dispatched calls (`ToolCall`)
and returned results (`ToolResult`): a requested call with no matching
`ToolCall` row was never dispatched. Empty `tool_calls` is omitted on the wire,
so old assistant lines read back unchanged.

`Round` records exactly one event per actual ordinary-turn provider request
right after the stream returns, including failed and retried attempts, and is
omitted for early returns before any provider call and for the isolated
compaction summary (which `ContextCompacted` covers). It carries the request
shape (`model`, `provider`, `wire_format`, `message_count`, `tool_count`,
`context_estimate`), the provider-reported `usage` when available, the
per-round `retry_attempt` (0 for the first attempt, incrementing on same-turn
retries and resetting when the loop advances to a new round), the round
`outcome` (`completed`, `interrupted`, or `failed`), and `duration_ms`.
`usage`, `turn`, and the old-line-compatible defaults keep prior transcript
lines readable.

`SkillActivations` lives with the session and every clone shares the same set,
so the TUI slash path and the session's ctl handler agree. Identities are
name + source + canonical directory, so a workspace skill that shadows a
same-named user skill is a different activation. The set is persisted as
`<session>/skills.json` through the hardened atomic state writer and reloaded
by `Session::open`, so reopening a session keeps its activations; a genuinely
new session and every subagent's own session start empty. No activation state
is global.

### sessions.rs

`src/sessions.rs` is the read-only session reader/index/verifier behind
`brokk sessions`. It shares `session::sessions_root()` (XDG state resolution)
with session creation and never loads config or creates a session.

```rust
pub struct SessionSummary { pub id: String, pub dir: PathBuf, pub meta: Option<SessionMeta>,
                            pub event_count: usize, pub malformed_lines: usize,
                            pub last_timestamp: Option<String> }
pub struct MalformedLine { pub line: usize, pub error: String }
pub struct VerifyIssue { pub code: String, pub call_id: Option<String>, pub message: String }
pub struct SessionInspection { pub dir: PathBuf, pub meta: Option<SessionMeta>,
                               pub events: Vec<TranscriptEvent>, pub malformed: Vec<MalformedLine>,
                               pub issues: Vec<VerifyIssue>, pub event_count: usize }

pub fn default_root() -> PathBuf;
pub fn list_sessions(root: &Path) -> Result<Vec<SessionSummary>>;
pub fn resolve_session(root: &Path, selector: &str) -> Result<PathBuf>;
pub fn inspect_session(dir: &Path) -> Result<SessionInspection>;
pub fn verify_session(dir: &Path) -> Result<SessionInspection>;
```

`list_sessions` scans direct UUID-named child directories under the root
(missing root or non-directory entries are ignored), newest first by UUID v7,
reads `session.json` best-effort (malformed metadata yields `meta: None`), and
counts parseable/malformed lines in `transcript.jsonl` via `transcript::read`.
`transcript.rs` owns the transcript filename constant, append path, tolerant
typed reader, and turn-resume scan; `MalformedLine` is re-exported here.
`resolve_session`
accepts an existing session directory path, a full UUID under the root, or a
unique UUID prefix. `inspect_session`/`verify_session` read the metadata
sidecar and every non-blank transcript line without aborting on malformed
lines; malformed metadata and each malformed line become `malformed_metadata`
and `malformed_line` issues. Tool-call pairing derives three sets: requested
ids from `AssistantMessage.tool_calls`, dispatched ids from `ToolCall`, and
resulted ids from `ToolResult`. It reports `requested_not_dispatched`,
`dispatched_not_resulted`, `orphan_result`, `result_not_requested`, and
duplicate `ToolCall`/`ToolResult` ids, one issue per code/id in deterministic
order. `result_not_requested` is only checked when the transcript contains at
least one requested call anywhere; legacy transcripts whose assistant lines
predate `AssistantMessage.tool_calls` skip that check and verify clean.

`brokk sessions list [--root DIR]` prints one row per session (id, created,
events, workspace, parent); `show <SESSION>` prints metadata and readable,
turn/timestamp-labeled events plus a verify summary (exit 0 even with issues);
`verify <SESSION>` prints `OK ...` and exits 0 when clean, or prints each issue
and exits 1. Missing/ambiguous selectors are stderr errors with non-zero exit.
`--root` is global on the `sessions` command and defaults to
`session::sessions_root()`.

### context_maintenance.rs

`context_maintenance` is the pure maintenance policy and planner: it owns
smart-zone eligibility and backoff arithmetic, the relative recent verbatim
tail boundary, deterministic trim planning, and persisted maintenance state.
It depends only on `estimator`, `config`, `meter::HARNESS_PREFIX`,
`untrusted::escape_inline`, and provider message types, never on the turn
engine, compaction prompt, session IO, or provider calls; callers pass the
calibrated summary-prompt token cost into the budget methods.
`ContextSize` (defined in `src/estimator.rs`) is the shared measured
before/after context-size pair; `TokenDelta` is the shared before/after token
pair with derived `saved = before.saturating_sub(after)`.

```rust
pub struct TokenDelta { pub before: usize, pub after: usize }
impl TokenDelta {
    pub fn new(before: usize, after: usize) -> Self;
    pub fn saved(self) -> usize;
}

pub struct ContextSize { /* measured tokens */ }
impl ContextSize {
    pub fn measure(messages: &[ChatMessage], system: &str,
                   usage_anchor: Option<(u64, usize)>) -> Self;
    pub fn measure_with_calibration(messages: &[ChatMessage], system: &str,
        usage_anchor: Option<(u64, usize)>, calibration: TokenCalibration) -> Self;
    pub fn tokens(&self) -> usize;
    pub fn saved_since(self, before: Self) -> usize;
}

pub const RECENT_TAIL_PERCENT: usize = 15;
pub const MIN_RECENT_TAIL_TOKENS: usize = 8_000;
pub const MAX_RECENT_TAIL_TOKENS: usize = 32_000;
pub const GROWTH_DELTA_PERCENT: usize = 10;
pub const MIN_GROWTH_DELTA_TOKENS: usize = 8_000;
pub const PASS_COOLDOWN_ROUNDS: u32 = 3;
pub const MIN_MEANINGFUL_SAVINGS_PERCENT: usize = 5;
pub const MIN_MEANINGFUL_SAVINGS_TOKENS: usize = 4_000;
pub const SUMMARY_OUTPUT_RESERVE_PERCENT: usize = 25;
pub const MIN_SUMMARY_INPUT_BUDGET_TOKENS: usize = 512;
pub const MIN_SUMMARY_RESULT_BUDGET_TOKENS: usize = 1_000;
pub const OVERSIZED_TOOL_RESULT_TOKENS: usize = 1_000;
pub const TOOL_RESULT_EXCERPT_HEAD_CHARS: usize = 400;
pub const TOOL_RESULT_EXCERPT_TAIL_CHARS: usize = 200;
pub const TOOL_COMMAND_SUMMARY_CHARS: usize = 120;
pub const TOOL_ERROR_SUMMARY_CHARS: usize = 160;

pub struct CompactionBudget {
    pub summary_input_tokens: usize,
    pub max_result_tokens: usize,
}

pub struct MaintenancePolicy { /* context window + clamped 50..=85 smart zone */ }
impl MaintenancePolicy {
    pub fn new(context_window: usize, smart_zone_percent: u8) -> Self;
    pub fn trigger_tokens(&self) -> usize;
    pub fn maintenance_eligible(&self) -> bool;
    pub fn recent_tail_tokens(&self) -> usize;
    pub fn growth_delta_tokens(&self) -> usize;
    pub fn meaningful_savings_tokens(&self) -> usize;
    pub fn summary_input_budget_tokens(&self, summary_prompt_tokens: usize) -> usize;
    pub fn compaction_budget(&self, summary_prompt_tokens: usize)
        -> Result<CompactionBudget, String>;
}
impl Default for MaintenancePolicy { /* 0 window, default 75% */ }

pub enum MaintenanceOutcome { Trimmed, Compacted, Diminishing, Failed } // serde snake_case
pub enum MaintenanceSuccess { Trimmed, Compacted }
pub enum MaintenanceAttempt { Trimmed, Compacted, Failed }

pub struct MaintenanceState {
    pub last_post_pass_estimate: Option<usize>, // serde default None
    pub last_savings_tokens: usize,             // serde default 0
    pub diminishing: bool,                      // serde default false
    pub rounds_since_pass: u32, // default PASS_COOLDOWN_ROUNDS (fresh and legacy sidecars eligible)
    pub last_outcome: Option<MaintenanceOutcome>, // serde default None
    pub calibration_identity: Option<CodecIdentity>, // serde default None; estimates' provider units
}

pub enum MaintenanceSkip {
    IneligibleWindow,
    BelowTrigger,
    BackingOff { last_post_pass_estimate: usize, growth_delta_tokens: usize,
                 required_tokens: usize },
    Cooldown { rounds_remaining: u32 }, // automatic passes only, after any adopted pass
}
pub enum MaintenanceDecision { Skip(MaintenanceSkip), Maintain }
pub enum PostTrimDecision { Skip(MaintenanceSkip), Compact }

pub(crate) enum PassTrigger { Automatic, Manual, LastResort }
pub(crate) enum CompactionObservation<'a> { Compacted, Trimmed, EditWon, Failed(&'a str) }
pub(crate) const NOT_ADOPTED_REASON: &str;
pub(crate) fn classify_pass(trigger: PassTrigger, trim_failure: Option<&str>,
    compaction: Option<CompactionObservation<'_>>,
    synthesized_trim_failure: bool) -> (MaintenanceAttempt, Option<String>);

pub struct TrimPlan {
    pub messages: Vec<ChatMessage>,
    pub before: ContextSize,
    pub after: ContextSize,
    pub failed_pairs_collapsed: usize,
    pub oversized_results_trimmed: usize,
    pub changed: bool,
}
impl TrimPlan {
    pub fn saved_tokens(&self) -> usize;
}

pub fn smart_zone_trigger(context_window: usize, smart_zone_percent: u8) -> usize;
pub fn recent_tail_budget(context_window: usize) -> usize; // <= window / 2 for every window
pub fn growth_delta(context_window: usize) -> usize;
pub fn meaningful_savings_floor(context_window: usize) -> usize;
pub fn record_successful_pass(state: &mut MaintenanceState, policy: &MaintenancePolicy,
    kind: MaintenanceSuccess, delta: TokenDelta,
    post_pass_estimate: usize) -> MaintenanceOutcome;
pub fn record_failed_pass(state: &mut MaintenanceState, delta: TokenDelta,
    post_pass_estimate: usize) -> MaintenanceOutcome;
pub fn record_attempt(state: &mut MaintenanceState, policy: &MaintenancePolicy,
    attempt: MaintenanceAttempt, delta: TokenDelta,
    post_pass_estimate: usize) -> MaintenanceOutcome;
pub(crate) fn stamp_pass_cooldown(state: &mut MaintenanceState,
    trigger: PassTrigger); // no-op for LastResort; called only for adopted passes
pub fn plan_maintenance(policy: &MaintenancePolicy, projected_estimate: usize,
    state: &MaintenanceState) -> MaintenanceDecision;
pub fn plan_compaction_after_trim(policy: &MaintenancePolicy,
    post_trim_estimate: usize) -> PostTrimDecision;
pub fn recent_tail_boundary(messages: &[ChatMessage], tail_budget_tokens: usize,
    calibration: TokenCalibration) -> usize;
pub fn plan_trim(messages: &[ChatMessage], policy: &MaintenancePolicy,
    current_turn_start: usize, archive_ref: &str, system: &str,
    calibration: TokenCalibration) -> TrimPlan;
```

`recent_tail_budget` is 15% of the window clamped to 8K–32K tokens and bounded
by `window / 2` (so windows 0 and 1 get budget 0; the newest message is always
protected by `recent_tail_boundary` regardless). Tail boundaries, trim
measurements, and changed/shrunk checks use the supplied `TokenCalibration`.
`summary_input_budget_tokens` reserves the caller-supplied calibrated summary
system-prompt token cost and 25% of the window for expected output;
`compaction_budget` takes the same prompt cost and returns a clear
"context window ... is too small for compaction" error below
`prompt + MIN_SUMMARY_INPUT_BUDGET_TOKENS + MIN_SUMMARY_RESULT_BUDGET_TOKENS`,
otherwise supplies the input budget and result budget (`trigger_tokens()` for
eligible windows, with explicit 512/1,000-token safe minimums for small-window
manual/last-resort compaction). `plan_maintenance` checks
ineligibility first, then diminishing backoff (so a backed-off round below the
trigger still reports `BackingOff` with its required threshold), then the
smart-zone trigger, then the round-based cooldown; backoff keeps precedence
over `Cooldown` because the growth threshold is the more actionable reason.
An adopted pass stamps `rounds_since_pass` to zero, so automatic passes stay
away for `PASS_COOLDOWN_ROUNDS` provider rounds after ANY automatic pass
(a compaction can land exactly at the trigger and would otherwise re-fire
immediately); the counter advances once per reported provider round, and the
round a pass ran in does not count. Last-resort passes never stamp, because
the overflow-recovery safety net retries right after one and must not be
gated, and rolled-back passes never stamp because they changed nothing.
A successful pass resets diminishing and eligibility to the trigger alone. `record_successful_pass` accepts only `MaintenanceSuccess`
and classifies savings below the floor as `Diminishing`; `record_failed_pass`
records `Failed` and backoff; `record_attempt` dispatches on the typed attempt.
Trim planning is deterministic and idempotent, touches only messages older
than both the recent tail and `current_turn_start`, stubs failed/aborted tool
pairs, excerpts oversized results with an archive pointer, preserves user
messages, assistant final replies, harness notes, active contracts, and
pairing, and returns `changed: false` unless the rewrite shrinks the estimate.
`classify_pass` is the pure outcome/failure classifier for all triggers: it
maps a raw trim failure and/or compaction observation to the typed
`MaintenanceAttempt` and formatted failure reason (including prefixing,
synthesized-trim-failure handling, and the not-adopted reason), and redacts
credentials through `provider::redact_credentials` exactly once in the final
reason; it stays independent of `WorkingContext` and performs no IO.

### maintenance.rs

`maintenance` is the single orchestration interface for context-maintenance
passes. Automatic, manual (`/compact` / `brokk ctl compact`), and last-resort
callers all enter `run_pass` with a `PassTrigger`; the returned `PassReport`
carries the already-classified persisted outcome, optional formatted failure
reason, skip decision, and raw compaction outcome for callers that decide retry
or user-error decisions. The module owns trim-then-compact orchestration
around the working-context pass lifecycle, the isolated compaction summary
provider call, compaction usage accounting and emission, warning logs, notice
emission, and `PassReport` shaping. The smart-zone/backoff planning decision,
skip/backoff audit and transition coalescing, transactional commit/rollback,
outcome/failure settlement, audit/backoff persistence, and provider-rejection
revert live in `src/working_context.rs`; the pure classification rules and
`PassTrigger` live in `src/context_maintenance.rs` (re-exported here).

```rust
pub(crate) trait MaintenanceHost {
    fn with_working<R>(&self, f: impl FnOnce(&mut WorkingContext) -> R) -> R;
    fn apply_compaction_usage(&self, usage: Usage, model: &str);
}

pub(crate) struct PassRequest<'a> {
    pub provider: &'a Arc<dyn Provider>,
    pub provider_config: &'a ProviderConfig,
    pub policy: &'a MaintenancePolicy,
    pub system: &'a str,
    pub current_turn_start: usize,
    pub trigger: PassTrigger,
    pub cancel: &'a CancellationToken,
    pub events: Option<&'a mpsc::UnboundedSender<AgentEvent>>,
}

pub(crate) struct PassReport {
    pub skipped: Option<MaintenanceSkip>,       // automatic planning skip only
    pub outcome: Option<MaintenanceOutcome>,    // present iff a pass ran
    pub failure: Option<String>,                // formatted failure/non-adoption
    pub compaction: Option<CompactionOutcome>,  // raw outcome for retry/error callsites
}

pub(crate) async fn run_pass(host: &impl MaintenanceHost,
    request: PassRequest<'_>) -> PassReport;
pub(crate) fn revert_rejected_maintenance(host: &impl MaintenanceHost,
    policy: &MaintenancePolicy, system: &str, message: &str) -> bool;
pub(crate) fn record_failed_compaction_pass(host: &impl MaintenanceHost,
    policy: &MaintenancePolicy, system: &str, outcome: &CompactionOutcome);
```

Compaction/trim failure reasons are redacted through
`provider::redact_credentials` once in `context_maintenance::classify_pass`
before they reach `PassReport.failure`, `ContextMaintenanceFailed` audit
events, `record_failed_compaction_pass`, logs, or turn-engine error events.

Every trigger runs the same deterministic trim (the `LastResort` trigger trims
too before forcing compaction); manual and last-resort force compaction and
ignore trigger/backoff, while automatic compacts only when the post-trim
estimate still reaches the smart-zone trigger. When trim succeeds but no
summarizable prefix remains, `run_compaction` returns `CompactionOutcome::Trimmed`
instead of a failure. Automatic planning uses the consistent calibrated
unanchored `ContextSize` basis for eligibility/backoff, before/after savings,
failure audit events, and the persisted post-pass estimate; `TokenDelta` carries
the before/after pair into `WorkingContext::settle_pass`. A whole pass is
transactional and owned by `src/working_context.rs`: `prepare_pass` snapshots
history, pending-maintenance and anchor state, working/last-good file bytes,
bookkeeping lengths, and existing archive paths, and buffers trim/compaction
events and notices in order; `settle_pass` classifies the outcome, commits
(flushing events/notices) or rolls back (restoring the pre-pass state, including
removing new archives, while preserving messages appended concurrently during
the awaited summary call), records the pass/backoff/failure audit, and returns
the settled outcome, failure, and notices. Failure/non-adoption classification
lives only in `context_maintenance::classify_pass`, so `src/turn.rs` maps the
report to retry/stop or user errors without duplicating outcome rules.

Repeated automatic backoff or cooldown skips are coalesced through the working
context's transition flag inside `prepare_pass`: `ContextMaintenanceSkipped` is
recorded once when a run enters a backed-off or cooldown episode, not on every
provider round while it remains skipped; a non-skip or a recorded maintenance
pass clears the transition so the next entry records once again. The cooldown
counter advances in `anchor_round_usage`, the single post-round bookkeeping
point every completed provider round reaches. Trim/compaction/summary
failure reasons pass through credential redaction
(`provider::redact_credentials`) before entering audit events, notices, or logs.
Compaction summary input budgets come from `WorkingContext::begin_compaction`
via `MaintenancePolicy::compaction_budget`, so automatic, manual, and
last-resort triggers share the same bounded input and actionable small-window
errors.

### working_context.rs

`working_context` is the single owner of the harness-owned working-context
files named by `Session` (`context.json`, `context.last-good.json`,
`context.codec.json`, `context.contracts.json`,
`context.maintenance.json`, and `context.archive-<id>.json`): atomic writes,
byte hashing, sync bookkeeping,
snapshot ordering, archive writes, codec identity and maintenance-state
sidecars, one-time initial load validation, last-good recovery, and trim/compaction
state transitions and file effects. The model never receives a path or edits these files; after the
one-time initial load every on-disk change is ignored and overwritten by the
next sync. Wire-format encoding/decoding stays at the provider boundary through
the narrow `ContextCodec` seam, which every `Provider` satisfies via its
`encode_context`/`decode_context` methods.

```rust
pub trait ContextCodec: Send + Sync {
    fn name(&self) -> &str;
    fn wire_format(&self) -> WireFormat;
    fn encode_context(&self, messages: &[ChatMessage]) -> serde_json::Value;
    fn decode_context(&self, bytes: &[u8]) -> Result<Vec<ChatMessage>, ContextCodecError>;
}

pub enum ContextLoadOutcome {
    Unchanged,
    Loaded,
    Corrupted { reason: String }, // decode/validation failure; caller may recover
}

pub struct CompactionSummary {
    pub text: String,
    pub usage: Option<Usage>,
    pub completed: bool,
    pub called_tools: bool,
    pub refused: bool,
    pub interrupted: bool,
    pub error: Option<String>,
}

pub enum CompactionBegin {
    Ready(CompactionJob),
    Failed(String), // no safe cut point or uncompactable small window
}

pub struct CompactionJob { /* old history, cut plan, budgeted summary input, generation snapshot, system, vision, active contract indices */ }
impl CompactionJob {
    pub fn summary_input(&self) -> &str;
}

pub enum CompactionOrigin { LastResort, Maintenance } // notice label

pub enum CompactionOutcome {
    Compacted { usage: Option<Usage> },
    Trimmed, // trim succeeded; no summarizable prefix remained
    EditWon { usage: Option<Usage> }, // in-memory history mutation won the race
    Failed { reason: String, usage: Option<Usage> },
}
impl CompactionOutcome {
    pub fn usage(&self) -> Option<Usage>;
}

pub enum TrimOutcome {
    Trimmed { archive: PathBuf, before: ContextSize, after: ContextSize,
              messages_before: usize, messages_after: usize },
    Unchanged,
    Failed { reason: String },
}
impl TrimOutcome {
    pub fn saved_tokens(&self) -> usize;
}

pub(crate) enum PassStart {
    Skipped(MaintenanceSkip),
    Proceed { before: ContextSize },
}

pub(crate) struct PassConclusion<'a> {
    pub trigger: PassTrigger,
    pub policy: &'a MaintenancePolicy,
    pub system: &'a str,
    pub before: ContextSize,
    pub trim_failure: Option<&'a str>,
    pub compaction: Option<&'a CompactionOutcome>,
    pub synthesized_trim_failure: bool,
}

pub(crate) struct SettledPass {
    pub outcome: MaintenanceOutcome,
    pub failure: Option<String>,
    pub notices: Vec<AgentEvent>,
}

pub struct WorkingContext { /* owns Session, bound codec, file/snapshot bookkeeping, Conversation */ }

impl WorkingContext {
    pub fn new(session: Session, conversation: Conversation) -> Self;
    pub fn bind_provider(&mut self, provider: &Arc<dyn Provider>, config: &ProviderConfig);
    pub fn bind_codec(&mut self, codec: Arc<dyn ContextCodec>, model: &str, base_url: &str);
    pub fn conversation(&self) -> &Conversation;
    pub fn append_user_message(&mut self, content: impl Into<String>);
    pub fn append_user_message_with_images(
        &mut self, content: impl Into<String>, attachments: Vec<ImagePart>,
    );
    pub fn append_contract_message(&mut self, content: impl Into<String>);
    pub fn append_system_note(&mut self, content: impl Into<String>);
    pub fn append_tool_result(&mut self, call_id: impl Into<String>, content: impl Into<String>);
    pub fn commit_assistant_segment(&mut self, content: impl Into<String>, tool_calls: Vec<ToolCall>);
    pub fn replace_history(&mut self, messages: Vec<ChatMessage>); // rewrites the context files
    pub fn take_notices(&mut self) -> Vec<AgentEvent>; // queued AgentEvent::Notice/CompactionNotice
    pub fn reserialize_if_codec_changed(&mut self) -> bool;
    pub fn load_initial_if_needed(&mut self, vision: bool) -> ContextLoadOutcome;
    pub fn recover_corrupted_working_file(&mut self, reason: &str); // last-good restore or reset
    pub fn sync(&mut self);
    pub fn trim(
        &mut self, policy: &MaintenancePolicy, system: &str,
        current_turn_start: usize, vision: bool,
    ) -> TrimOutcome;
    pub fn maintenance_state(&self) -> &MaintenanceState;
    pub fn load_maintenance_state_if_needed(&mut self);
    pub(crate) fn prepare_pass(&mut self, trigger: PassTrigger,
        policy: &MaintenancePolicy, system: &str) -> PassStart;
    pub(crate) fn settle_pass(&mut self, conclusion: PassConclusion<'_>) -> SettledPass;
    pub fn record_failed_compaction(&mut self, policy: &MaintenancePolicy,
        system: &str, outcome: &CompactionOutcome) -> MaintenanceOutcome;
    pub fn accept_provider_result(&mut self); // clear pending restore on any non-rejection round end
    pub(crate) fn revert_rejected_maintenance(&mut self, policy: &MaintenancePolicy,
        system: &str, message: &str) -> bool; // restore pre-maintenance context, record failure
    pub fn begin_compaction(
        &self, policy: &MaintenancePolicy, origin: CompactionOrigin, system: &str, vision: bool,
    ) -> CompactionBegin;
    pub(crate) fn anchor_round_usage(&mut self, usage: &Usage, system: &str);
    pub(crate) fn calibrated_messages_tokens(&self, messages: &[ChatMessage]) -> usize;
    pub(crate) fn context_size(&self, system: &str) -> ContextSize;
    pub(crate) fn unanchored_context_estimate(&self, system: &str) -> usize;
    pub(crate) fn unanchored_context_size(&self, system: &str) -> ContextSize;
    pub(crate) fn take_resumed_tail(&mut self) -> Option<(usize, usize)>;
    pub fn finish_compaction(
        &mut self, job: CompactionJob, summary: CompactionSummary,
    ) -> CompactionOutcome;
}
```

`WorkingContext` is the single owner of the live `Conversation`, its `Session`
handle, its bound provider codec, and all working-context bookkeeping
(working-file hash, saved length, last-good length, codec identity, active
contract indices, calibration, and archive/restore orchestration). Its
constructor takes the session and conversation and seeds the internal
saved-length mark from the conversation length; `bind_provider`/`bind_codec`
install the codec once, and no lifecycle operation accepts a per-call session,
codec, or history argument from the caller. The turn engine reads history
through `conversation()` and performs user, assistant, tool-result, and
system-note mutations only through the working context's narrow mutation
methods (which wrap `Conversation`'s own mutations); it never obtains a mutable
reference to the underlying conversation. File, archive, and codec-sidecar
helpers stay private to the module.

Active skill/capability contracts are tracked by harness-owned indices
in `WorkingContext` (`append_contract_message` appends a user message and marks
its index). This bookkeeping is never inferred from message text shape, so a
user message that merely resembles a `<brokk-skill>` wrapper is not preserved
as a contract. `context.contracts.json` persists the bookmarked indices plus
each contract's user-message content through the hardened atomic state writer;
initial load and last-good recovery verify those bookmarks against the decoded
baseline (with index/content matching) and remap only bookmarked messages, so
resume and last-good recovery preserve active contracts without reclassifying
text-shaped user messages. Transactional rollback snapshots and restores the
sidecar with the context files. All index transformations (message-identity
remap, tail restore, and compaction head/tail mapping) go through one shared
transform so trim, compaction, rollback, revert, load, and recovery cannot
desynchronize bookmarks. `compaction::plan_compaction` and
`EditValidator::validate_compaction_replacement` consume these indices.

`context_size(system)` returns the projected next-request `ContextSize`
using the authoritative usage anchor when present and calibrated estimates for
messages added since; `unanchored_context_estimate` /
`unanchored_context_size` and `ContextSize::measure(history, system, None)`
with `TokenCalibration::IDENTITY` are the raw local measurement.
`anchor_round_usage(usage, system)` sets the usage anchor and derives a
`TokenCalibration` factor from reported input+output tokens versus the raw
unanchored estimate when both meet the minimum sample (1,000 tokens), clamped
to `[0.5, 2.0]`. Calibration defaults to identity and is keyed by the full
`CodecIdentity` (provider, wire format, model, and base URL); any change resets
calibration to identity, clears the usage anchor, and resets persisted
maintenance estimates to default with the new identity, while re-binding the
same identity keeps the learned factor and anchor. Calibration is not
persisted, but the maintenance sidecar carries its `calibration_identity` so a
provider/wire/base-URL/model change cannot apply old token units to the new
budget. All unanchored policy arithmetic — maintenance triggers, trim/tail
planning and savings, compaction notices, summary budgets/result sizes,
persisted post-pass estimates, and backoff — uses that calibrated measurement
consistently.

`write_context_files` is the single context-write path: it encodes history once
and writes the working file through hardened `state_file::atomic_write`; on
success it writes the contract-bookkeeping sidecar and last-good from the same
history. A working-file failure (including a refused
symlink/non-regular/foreign-owned target) skips the sidecar and last-good so
the snapshots never advance independently, and failed writes are logged
warnings, never turn errors. Archive writes, sidecar writes, and rollback restores use
the same hardened atomic writer, so a refused target is left untouched. `sync`
uses it and records the returned hash/length and last-good length through one
shared bookkeeping apply site. `reserialize_if_codec_changed` is owned by
`WorkingContext` itself: it builds the provider identity from the codec name,
wire format, model, and base URL and compares it against the cached identity,
reading the `context.codec.json` sidecar lazily from disk on first use so
provider and wire-format switches are detected after a crash/resume; a
malformed sidecar is treated as stale with a warning, and an unchanged identity
writes nothing and returns false. On change it invokes `write_context_files`
before updating identity; only when the working write succeeds does it update
the in-memory identity and atomically persist the sidecar (pretty JSON plus
newline), so a failed working write leaves the old sidecar for retry, a crash
after the working rewrite but before the sidecar write makes the next resume
detect a mismatch and re-serialize idempotently, and a sidecar write failure is
logged without rolling back the working rewrite. It returns true on a changed
identity even when the working write failed.

`load_initial_if_needed` owns the one-time persisted-context load at runtime
start (the resume path). It is a no-op once the harness has recorded a
working-file hash, so later external edits to `context.json` never change the
model context and are overwritten by the next `sync`. On the first call with a
persisted file it decodes with the active codec and delegates injected-system,
vision-gate, and provenance policy to `EditValidator`. On resume the provenance
baseline is the decodable last-good snapshot plus the current-turn tail when
available, falling back to the fresh in-memory conversation; the candidate is
the decoded file plus the tail appended since the internal saved-length mark
(the current prompt). A valid file replaces history with the decoded messages
plus that tail and syncs both working and last-good quietly (no harness note,
notice, archive, or transcript event); the offset between the old and new tail
positions is exposed through `take_resumed_tail` so the turn engine recomputes
`current_turn_start` and the first resumed turn can still trim old persisted
messages. A last-good restore similarly records the resumed tail offset. Decode or validation failures return
`ContextLoadOutcome::Corrupted { reason }` without mutating history; the caller
hands the reason to `recover_corrupted_working_file`, which restores last-good
while preserving items appended during the current turn, appends a `[harness]`
corrupted note, records `ContextRestored` and a user-facing notice, and syncs.
Without a usable last-good snapshot it resets to the current in-memory context,
records the same corruption events, and rewrites the files. A provider
validation rejection of an ordinary context surfaces through the normal
failed-round path and never reverts or retries an edit; a rejection of an
adopted maintenance result restores the pre-maintenance context as described
under context maintenance.

The `EditValidator` checks run on decoded `ChatMessage`s in this
format-agnostic path, so both Chat and Responses wire formats are covered
without per-provider duplication. Injected-system detection requires every
`Role::System` message to start with `[harness]`; provenance requires the
candidate user-message multiset to equal the prior baseline's (removals,
rewrites, and additions are rejected with count-based reasons that do not echo
content), candidate system messages to be a sub-multiset of prior system
messages (existing harness notes may be kept or dropped, not fabricated), and
symmetric tool-call/result pairing (both orphaned results and missing-result
calls are rejected while paired pruning is allowed). The `[harness]` prefix is
a policy heuristic over decoded messages, not a security boundary.

User-facing working-context notices ride the existing notice channel for
corrupted-file recovery, deterministic trim, and successful compaction; each
appends an existing `TranscriptEvent::Notice` line so the audit transcript
stays append-only and queues the same string for the turn engine to emit
through `take_notices` as `AgentEvent::Notice`, except successful compaction
which uses `AgentEvent::CompactionNotice`. Corruption notices state the factual
reason without quoting message content and are labelled `working context
corrupted: ...`; trim is labelled `context trimmed: ...`; successful compaction
reports before/after token estimates, saved tokens, and old/new message counts,
labelled `last-resort compaction: ...` for the guarded last-resort path and
`context compacted: ...` for the smart-zone maintenance pass and manual
maintenance. No model-edit loaded/refused/reverted notice or audit event is
emitted. `WorkingContext` also
owns the context-estimator anchor, which only a reported usage round
re-establishes.

Deterministic trimming is owned by `WorkingContext::trim`: it asks the pure
`context_maintenance::plan_trim(messages, policy, current_turn_start,
archive_ref, system, calibration)` planner to collapse old failed/aborted tool
pairs into one-line harness stubs whose tool-derived fields are escaped through
`src/untrusted.rs` and bound oversized old tool results with an archive pointer,
validates the replacement through the harness-owned validator,
remaps active-contract indices, archives the pre-trim history before adoption,
clears the stale estimator anchor, records `ContextTrimmed` plus a user notice
with calibrated before/after/saved `ContextSize` token estimates, and syncs
working and last-good files. Unchanged or non-shrinking plans write nothing and
record nothing. The planner only touches messages outside both the recent
verbatim tail and the current turn, never rewrites user messages, assistant
final replies, harness notes, or active skill/capability contracts, preserves
tool-call/result pairing, and is deterministic and idempotent. A failed archive
write (including a refused target) fails the trim without adopting it.

Compaction orchestration is a two-step seam so `src/maintenance.rs` supplies the
isolated provider summary call without owning context files or race checks.
`begin_compaction` takes the frozen `MaintenancePolicy`, a `CompactionOrigin`
that labels the notice, the system prompt used for `ContextSize`
measurements, and the frozen vision flag used by replacement validation. It
checks `MaintenancePolicy::compaction_budget` with the calibrated summary
prompt cost before cut planning (returning an actionable "too small for
compaction" failure for windows below the minimum even when no plan would
exist), then plans a safe cut over the harness-bookmarked active contracts
using calibrated token counts and returns a
`CompactionJob` carrying the deterministic budgeted summary input, system
prompt, active-contract indices, and pre-summary generation snapshot.
`finish_compaction` consumes the injected `CompactionSummary`: interrupted,
errored, refused, tool-calling, empty, incomplete, refusal-like (even with
Markdown headings), non-shrinking, or over-budget summaries fail without
touching history, files, or the transcript, while the outcome still carries
reported usage for `maintenance.rs` to account and emit as `UsageWithPurpose {
purpose: Compaction }`. An in-memory generation change before the archive is
written returns `EditWon`; a concurrent in-memory change after the archive is
written rolls back by removing the archive. External working-file edits never
win and are overwritten. On success it writes exactly one atomic archive of the
original context, validates the replacement through
`EditValidator::validate_compaction_replacement` with the same active-contract
indices, and replaces the summarized prefix with the formatted summary message,
every bookmarked active skill/capability contract message from that prefix
carried verbatim, and the kept recent tail; active-contract indices are
remapped onto the replacement history. Replacement size checks use the
calibrated old/new `ContextSize`. It advances the conversation change counter,
clears the estimator anchor, records `ContextCompacted` with before/after/saved
token estimates, and rewrites the working and last-good files through `sync`.
The pure planner/serializer/validator/formatter stay in `src/compaction.rs`.

`WorkingContext` owns the persisted post-pass maintenance state in
`context.maintenance.json`, a raw estimate/outcome sidecar independent of the
wire-format codec and untouched by codec-switch reserialization itself. It
records the calibration identity alongside the estimates; the loader reads it
once per runtime, missing or malformed state starts fresh with a warning, and
a sidecar written under a different provider/wire/model/base URL is reset to
default for the active identity and persisted so old token units cannot distort
the new budget. The pass lifecycle is sealed behind `prepare_pass` and
`settle_pass`: `prepare_pass` loads the sidecar for automatic triggers, plans
the smart-zone/backoff decision, handles the transition-coalesced
`ContextMaintenanceSkipped` audit and transition clear on non-backoff skips,
and either returns the skip or opens the transaction and returns the pre-pass
calibrated unanchored `ContextSize`. `settle_pass` classifies the pass through
`context_maintenance::classify_pass`, decides commit vs rollback, flushes or
discards buffered audit events and notices, records the typed
`MaintenanceAttempt` (`Trimmed`/`Compacted`/`Failed`) with the pass's
`TokenDelta` before/after pair and calibrated unanchored post-pass estimate used
as the backoff basis, and records `ContextMaintenanceFailed` when there is a
failure. An adopted pass with savings below the meaningful-savings floor records
`MaintenanceOutcome::Diminishing` and sets backoff, while meaningful savings
record `Trimmed`/`Compacted` and reset diminishing; failed or non-adopted passes
record `MaintenanceOutcome::Failed` and backoff using the post-pass estimate.
`record_failed_compaction` settles a failed compaction outcome that could not
run through a normal pass.
Every recorded pass atomically writes the sidecar with the latest post-pass
estimate, saved tokens, outcome, backoff flag, and active calibration
identity; thresholds, trigger, and growth delta are never persisted, so resume
under the same identity and configuration changes apply the current
configuration.

Adopted trim and compaction results are tentatively pending provider
acceptance: the first adoption in a pass retains the pre-pass history as its
baseline (later adoptions in the same pass only update the current length), and
`accept_provider_result` clears the pending state when a provider round
completes or ends interrupted/failed without a context rejection; this
prevents a later unrelated rejection from restoring a stale earlier baseline. A
non-overflow provider context-validation rejection calls
`WorkingContext::revert_rejected_maintenance`, which restores that baseline plus
any messages appended since adoption, syncs the working and last-good files,
redacts the failure reason, and records the failed pass and audit event with
the calibrated `ContextSize` measurement so the turn engine does not retry;
`maintenance::revert_rejected_maintenance` delegates to it and returns whether
a revert happened. Overflow errors never revert and still reach last-resort
compaction.

A whole maintenance pass is transactional: `prepare_pass` snapshots pre-pass
history, pending maintenance, estimator anchor, working/last-good file bytes,
bookkeeping lengths, and existing archive paths, and buffers all trim and
compaction audit events/notices in order. `settle_pass` commits a successful
compaction or trim-only pass; any trim failure, failed or non-adopted compaction
(including cancellation) rolls back history, files, archive artifacts, and
buffered events while preserving messages appended concurrently during the pass.
The transaction state lives on `WorkingContext` across the awaited summary call
without holding the mutex.

### edit_validation.rs

`edit_validation` owns the pure validation policy over decoded `ChatMessage`s;
it never reads files or assumes a wire format. The working context orchestrates
when validation runs during persisted-context loading and harness-owned history
replacement.

```rust
pub struct EditViolation { /* internal kind + factual reason */ }
impl EditViolation {
    pub fn reason(&self) -> &str;
}

pub struct EditValidator { /* frozen vision flag */ }
impl EditValidator {
    pub fn new(vision: bool) -> Self;
    pub fn validate_decoded(&self, decoded: &[ChatMessage]) -> Result<(), EditViolation>;
    pub fn validate_provenance(
        &self, prior: &[ChatMessage], candidate: &[ChatMessage],
    ) -> Result<(), EditViolation>;
    pub fn validate_harness_replacement(
        &self, prior: &[ChatMessage], candidate: &[ChatMessage],
    ) -> Result<(), EditViolation>;
    pub fn validate_compaction_replacement(
        &self, prior: &[ChatMessage], candidate: &[ChatMessage], kept_tail_start: usize,
        active_contract_indices: &[usize],
    ) -> Result<(), EditViolation>;
}
```

`validate_decoded` rejects decoded messages containing a `Role::System` message
whose content does not start with the `[harness]` prefix, rejects any
system-role message whose content carries another raw reserved marker from the
shared marker table (ASCII case-insensitive, including `[harness]`, frame
markers, the untrusted notice, the summary sentinel, and line-leading
`--- message `) after that leading prefix with the named
`UntrustedAfterHarnessMarker` violation, and rejects image attachments when
`vision` is false. A canonical compaction summary may carry its single trailing
raw `[end of compacted context summary]` frame terminator; any other raw
reserved marker after its prefix is rejected. The forged-prefix assertion is
the structural enforcement of the trust ladder: only the escaping primitive in
`src/untrusted.rs` (canonical marker table and escaped forms in
`docs/trust-framing.md`) may place untrusted-derived text after a harness
marker, and its escaped forms (`\[harness\]` and the other escaped markers)
remain accepted. `validate_provenance` requires the candidate
user-message multiset to equal the prior one (no removals, rewrites, or
additions), requires candidate system messages to be a sub-multiset of prior
system messages (existing harness notes may be kept or dropped, not
fabricated), and enforces symmetric tool-call/result pairing: both orphaned
`Role::Tool` results and assistant tool calls without matching results are
rejected, while paired assistant-tool pruning remains allowed. The `[harness]`
prefix is a structural policy over decoded messages rather than a cryptographic
boundary; the prefix-integrity assertion keeps untrusted-derived text from
forging it. `validate_harness_replacement` is the harness-owned replacement
path used by trim: it enforces decoded-message rules (every system message is
`[harness]`-prefixed with no forged reserved marker, plus vision gating), exact
user-message coverage, and
symmetric tool-call/result pairing, while allowing the harness to add or
replace its own `[harness]` notes rather than requiring them to match an
existing note. `validate_compaction_replacement` is the compaction-aware mode:
the candidate must start with one harness summary, carry every
skill/capability contract message identified by the harness-owned
`active_contract_indices` from `prior[..kept_tail_start]` verbatim (no bookmarked
contract may be dropped or rewritten; unbookmarked wrapper-shaped user text is
not a contract), contain no other fabricated user messages in the prefix, and
end with the exact `prior[kept_tail_start..]` tail; decoded-message rules and
symmetric tool pairing still apply. Older user messages in the summarized
prefix are intentionally replaced by the summary. All checks operate on decoded
native messages and therefore cover both Chat and Responses wire formats.

### attachment.rs

```rust
pub enum AttachmentOrigin { Paste, DragDrop, Markdown, Path }
pub struct Attachment {
    pub id: String, pub mime: String, pub bytes: usize,
    pub width: u32, pub height: u32, pub path: PathBuf,
    pub origin: AttachmentOrigin, pub animated: bool, pub note: Option<String>,
}
pub const MAX_ATTACHMENTS: usize = 4;
pub const MAX_ATTACHMENT_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_DIMENSION: u32 = 2048;

pub fn store(session: &Session, data: &[u8], mime_hint: Option<&str>,
             origin: AttachmentOrigin) -> Result<Attachment, String>;
pub struct KittyClipboard { pub mime: Option<String>, pub data: Vec<u8> }
pub fn parse_kitty_clipboard_packet(packet: &str) -> Option<KittyClipboard>;
pub struct KittyClipboardAssembler; // concatenates 4096-byte Kitty chunks until DONE
```

`store` accepts PNG/JPEG/GIF/WebP, rejects unsupported MIME hints, empty data,
and input over 10 MiB with a clear message. Images with an edge over 2048 px are
downscaled; animated GIFs are flattened to their first frame and re-encoded as
PNG. Only the normalized bytes are written, under
`<session>/attachments/<uuid>.<ext>`.

The same validation/storage path is shared by every image source:

- `store_path` reads a local path and calls `store`; it is used by
  drag-and-drop, path paste, and markdown image references.
- `normalize_drop_paths` turns a bracketed paste that is a `file://` URL or an
  existing local image path (one per line, quotes allowed) into ordered paths.
  Ordinary text, remote URLs, and unsupported files are not treated as drops;
  an explicit `file://` payload is consumed with an actionable status instead of
  inserting the raw path. Terminals without drag-and-drop simply never emit one,
  and every path degrades to the normal text paste.
- `resolve_local_image_path(raw, base, allowed_roots)` accepts plain
  relative/absolute local paths with no `..` component and `file://` URLs whose
  local target exists with a supported image extension; the canonical target
  must stay inside one of the canonicalized `allowed_roots`. Markdown image
  calls pass workspace, session directory, and attachment roots (session
  output/MCP artifacts sit under the session root). Other URL schemes
  (`http(s)` etc.), remote-host or outside-root `file://` targets, parent
  traversal, symlink escapes, missing files, and unsupported extensions return
  `None`, so markdown can never trigger a network fetch or read arbitrary host
  files.
- `LIMITS_HINT` is the single one-line description of the documented limits
  (`MAX_ATTACHMENTS` = 4 images per message, `MAX_ATTACHMENT_BYTES` = 10 MiB
  each, `MAX_DIMENSION` = 2048 px longest edge). Count errors and unsupported
  drops surface it in the composer status. Animated attachments carry a note
  that motion is not preserved; the composer status repeats it once per attach
  and the transcript placeholder shows a first-frame line.

### sandbox.rs

```rust
pub enum Posture { Bubblewrap, Unsafe }

pub struct WritablePaths {
    pub workspace: PathBuf,
    pub extras: Vec<PathBuf>,
    pub scratch: PathBuf,                             // host source bound at /tmp
}
impl WritablePaths {
    pub fn all(&self) -> Vec<&Path>;                 // workspace, extras, scratch
    pub fn writable_mounts(&self) -> Vec<Mount>;     // workspace/extras then /tmp; /tmp first only for paths under it
    pub fn describe(&self) -> String; // one source for model-facing docs
}

pub enum SshKeyHidingWarning { WritablePath(PathBuf), UnusableHome }
// Display names the bypassed hiding and that private keys are exposed.

/// One host path bound into the sandbox; `read_only` is the only difference
/// between bwrap's `--ro-bind` and `--bind`.
pub struct Mount { pub source: PathBuf, pub target: PathBuf, pub read_only: bool }

pub struct Sandbox { /* posture, session layout, writable set, share_net, exe path, mounts, env, ssh warning */ }

impl Sandbox {
    pub fn new(config: &Config, workspace: &Path, layout: &SessionLayout) -> Result<Self>;
    pub fn with_posture(
        config: &Config, workspace: &Path, layout: &SessionLayout, posture: Posture,
    ) -> Result<Self>;
    pub fn with_brokk_exe(
        config: &Config, workspace: &Path, layout: &SessionLayout, posture: Posture,
        brokk_exe: &Path,
    ) -> Result<Self>;
    pub fn with_socket_override(&self, socket: &Path) -> Result<Self>;
    pub fn forwards_ssh_agent(&self) -> bool;
    pub fn forwards_keyring(&self) -> bool;
    pub fn shadows_ssh_config(&self) -> bool;
    pub fn hides_ssh_keys(&self) -> bool;
    pub fn ssh_key_hiding_warning(&self) -> Option<&SshKeyHidingWarning>;
    pub fn posture(&self) -> Posture;
    pub fn layout(&self) -> &SessionLayout;
    pub fn writable(&self) -> &WritablePaths;
    pub fn tmp_source(&self) -> &Path;                  // host source bound at /tmp
    pub fn tmp_env(&self) -> &Path;                     // /tmp/<session-dir-basename>
    pub fn resource_limits(&self) -> &ResourceLimits;
    pub fn child_limits(&self) -> &[ResourceLimit];
    pub fn with_resource_limits(&self, limits: ResourceLimits) -> Self;
    pub fn describe_paths(&self) -> String;
    pub fn share_net(&self) -> bool;                 // currently always true
    pub fn brokk_exe(&self) -> &Path;
    pub fn mounts(&self) -> Vec<Mount>;                 // structure; argv binds are emitted from it
    pub fn argv(&self, command: &str) -> Vec<String>;   // projection of the launch
    pub fn command(&self, command: &str) -> tokio::process::Command; // launch + stdio wiring
    pub fn boot_check(&self) -> Result<BootReport>; // verifies host tools
    pub fn boot_report(&self) -> BootReport;        // pure lookup for diagnostics
}

pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const MAX_TIMEOUT_SECS: u64 = 86_400;
pub const SANDBOX_BROKK_BIN_DIR: &str = "/run/brokk/bin";
pub const SANDBOX_BROKK_EXE: &str = "/run/brokk/bin/brokk";
pub const SANDBOX_SSH_AGENT: &str = "/run/brokk/ssh_agent.sock";
pub const SANDBOX_SSH_CONFIG_DIR: &str = "/etc/ssh"; // shadow copy of host /etc/ssh
pub const HOST_ETC_SSH_DIR: &str = "/etc/ssh";
pub const SHADOW_ETC_SSH_DIR: &str = "shadow-etc-ssh";
pub const SANDBOX_KEYRING: &str = "/run/brokk/dbus.sock";

pub const DEFAULT_MAX_PROCESSES: u64 = 4_096;          // RLIMIT_NPROC
pub const DEFAULT_MAX_FILE_SIZE_BYTES: u64 = 256 * 1024 * 1024; // RLIMIT_FSIZE
pub const DEFAULT_SCRATCH_LIMIT_BYTES: u64 = 512 * 1024 * 1024; // session scratch

pub struct ResourceLimit { pub resource: libc::__rlimit_resource_t, pub soft: u64, pub hard: u64 }
pub struct ResourceLimits {
    pub max_processes: u64,
    pub max_file_size_bytes: u64,
    pub scratch_bytes: u64,
}
impl ResourceLimits {
    pub fn child_limits(&self) -> Vec<ResourceLimit>;
}
```

Sandbox construction consumes the session's `SessionLayout` as its single
source of truth. The layout's private session root is masked after the writable
mounts with a `--tmpfs`, then its artifact directories (`output/`,
`attachments/`, `mcp/`) and the control socket (if it exists at launch) are
bound read-only; the private root is remounted read-only, so the socket's
parent is non-writable and sandboxed processes can connect to the socket but
cannot unlink or replace it. A configured workspace/extra path covering the
session directory cannot expose private state because the mask is emitted after
the writable group. The layout's scratch directory is the host source for the
shared `/tmp` bind; artifact directories are created eagerly at construction.
`with_socket_override` gives each subagent its own read-only socket exposure
while preserving the same confinement and writable set.

The writable-path set is constructed once and feeds both bwrap argv and the
model-facing description. It includes the workspace, configured extras, and the
host directory behind the sandbox's `/tmp` scratch bind; the private session
directory is never writable. `WritablePaths::writable_mounts()` preserves the
ordinary order (workspace, extras, then `/tmp`), emitting the `/tmp` bind before
path-identical mounts only when a workspace or extra lies under `/tmp` so it is
not shadowed; a writable path that already is `/tmp` keeps its own single bind.
`writable_cwd` still selects the workspace rather than `/tmp`. `Sandbox::mounts()` is the same seam for
confinement: one mount list is the source, the argv bind flags are emitted from
it, and callers that care about a mount rather than a string read it
structurally. Posture is session-wide.

Bubblewrap mounts one shared scratch tree at `/tmp` whose host source is the
main session's `tmp/` directory (or the layout's explicit scratch, such as the
parent session's scratch for a subagent). The main session and all subagents
share it across turns and sandbox rebuilds, so `/tmp` is the explicit handoff
area. Each
agent (the main session and every subagent) eagerly creates its own
`/tmp/<agent-session-id>` subdirectory — using the UUID basename of that
agent's own session directory — and has `TMPDIR`, `TEMP`, and `TMP` set to it.
The device tree is bwrap's own minimal tmpfs (`--dev /dev`), not a bind of the
host's: the host set is a kernel-log side channel via `/dev/kmsg`, and its
`/dev/shm` is a host tmpfs a sandboxed process can write to and the host can read
back, which is a path out of the documented write scope. `--dev` is emitted after
every bind, and the position is load-bearing: mounted earlier, the read-only root
bind covers the new tree again, so `/dev/null` comes back owned by an unmapped id
and every write to it fails, while `/dev/kmsg` reappears.

This per-agent `TMPDIR` separation is a convention, not a security boundary:
`/tmp` itself remains shared. The unsafe posture uses the host `/tmp` directly;
its temp variables point at a host `/tmp/<agent-session-id>` directory and the
rest of the host environment is inherited unchanged.

Because `$HOME` is read-only in Bubblewrap, `prepare_xdg_env` forces
`XDG_DATA_HOME`, `XDG_CACHE_HOME`, and `XDG_STATE_HOME` to directories under
`/tmp/.brokk/xdg` (created under the shared scratch source at construction), so
XDG-aware tools like devbox write inside the existing `/tmp` bind instead of
failing on `$HOME`. The XDG directories remain shared across the main session
and subagents. The redirect is forced ahead of the allowlist so host values
cannot override it. A host XDG target that is covered by a writable path
(workspace, `/tmp` scratch, or `extra_writable_paths`) is honored
instead: that variable is not redirected, and an explicit host value is
forwarded to the sandbox so tools use the path the user made writable (for
example `~/.cache` for persistent Cargo builds). The unsafe posture does not
redirect XDG variables; it inherits the host XDG environment naturally.

Resource limits are sandbox-owned structure (`ResourceLimits` on `Sandbox`),
with defaults applied to every posture and a `with_resource_limits` seam for
tests and embedders. `bash::execute` applies the derived `ResourceLimit` list
in the existing child-setup `pre_exec` hook, setting soft and hard equal so the
child cannot raise a limit back up. `RLIMIT_CORE` is fixed at zero so a crash
cannot spill readable memory or secrets into the writable workspace. A
`setrlimit` failure aborts the spawn (fail closed) and is returned as a
model-visible command-error `BashOutcome` with exit code 1, not a harness
error; a dedicated child-setup status pipe distinguishes this limit-application
failure from other spawn/exec/setup failures, which retain the harness-error
path. The failure is logged. The file-size limit is reported in the status line
as `file size limit exceeded` whether the parent sees `SIGXFSZ` or the shell
converts it to exit code 153. Process-limit bites are detected from fork
failure output, reported as `process limit exceeded` in the status line with
exit code 1, and logged; the status line and `bash` tool description carry the
active limits so the model and user see them at the point they bite. On hosts
whose account already exceeds `RLIMIT_NPROC`, child setup fails closed rather
than raising the limit.

The session scratch ceiling is enforced independently of per-command limits
because the fillable resource is the directory, not any one process: before a
call the host snapshots pre-existing regular files under the layout's scratch
directory, samples total regular-file bytes every 10 ms while the command runs,
checks again after execution, and on breach kills the process group. Cleanup
removes only command-created or command-modified files, largest-first (using
`symlink_metadata`, never following symlinks), until the total is back under
the cap; unchanged pre-existing shared scratch files are preserved, with the
remaining total logged if they alone exceed the cap. Residual overshoot is
bounded by what the command writes between samples and is reclaimed by the
final trim, so the command cannot leave the host volume filled. The logs record
removed bytes and the command status reports `scratch directory limit exceeded`
with exit code 1.

Keyring forwarding starts a scoped D-Bus proxy at sandbox construction; see the
Keyring forwarding section below for the runtime and lifetime contract.

### SSH agent forwarding (opt-in)

- `sandbox.forward_ssh_agent` (default `false`) or the session's `--ssh-agent`
  CLI flag opts in. The flag is a per-session alternative to the config key;
  forwarding is on when either is set. Both surface as build errors when the
  host agent is unusable.
- `sandbox.ssh_agent_socket` (default `none`) selects a dedicated agent socket
  instead of the host `SSH_AUTH_SOCK`. Setting it enables forwarding even when
  `forward_ssh_agent` is false: the explicit socket takes precedence and the
  host environment variable is never consulted, so an explicit path can never
  silently fall back to the host agent. This is the least-privilege lever:
  point it at a dedicated (or filtered) agent that holds only the keys Brokk
  should be able to use, leaving the user's full desktop agent untouched.
- When opted in for the bubblewrap posture, the host `SSH_AUTH_SOCK` is
  validated, then bound read-only into the sandbox at the fixed path
  `/run/brokk/ssh_agent.sock` — a shadow mount on the `/run` tmpfs inside the
  existing `/run/brokk` directory, created before the read-only remount — and
  `SSH_AUTH_SOCK` is set to that path inside the sandbox. The host socket path
  is never exposed as an env value, regardless of where the host agent lives.
- Validation is fail-closed: a missing host `SSH_AUTH_SOCK`, a relative
  resolved path, or a path that exists but is not a Unix socket each abort
  with an actionable error naming the config key and remedies. The same
  checks apply to `sandbox.ssh_agent_socket`; its errors additionally name
  `sandbox.ssh_agent_socket` itself, so an invalid, missing, or non-socket
  explicit path never degrades to automatic `SSH_AUTH_SOCK` forwarding.
- `SSH_AUTH_SOCK` rule: when forwarding is on, an allowlisted host
  `SSH_AUTH_SOCK` cannot override the forwarded fixed path — the allowlist
  entry is dropped before the base environment is assembled. When forwarding
  is off, no `SSH_AUTH_SOCK` is forced in either direction, so the allowlist
  may carry it as it carries any other allowlisted name.
- The unsafe posture ignores the setting: host environment, including any host
  `SSH_AUTH_SOCK`, is inherited naturally.
- Settings saves rebuild the sandbox when `env_allowlist`, `forward_ssh_agent`,
  `ssh_agent_socket`, `forward_keyring`, `keyring_bus_address`,
  `shadow_ssh_config`, `hide_ssh_keys`, or the writable-path set changes —
  each is baked in at construction — so a live config reload can never leave an
  obsolete sandbox behind. Existing subagent tabs keep their spawn-frozen
  sandbox; only the
  main runtime picks up the rebuilt one. The settings pane edits allowlist
  names only, never values; absent host variables are skipped.

### SSH client config shadow (on by default)

OpenSSH refuses config files it does not own (root or the calling user), and
inside the user namespace host-root-owned files appear owned by `nobody` — so
the stock host `/etc/ssh` makes every `ssh`/`git push` in the sandbox fail
with "Bad owner or permissions". The fix is a shadow copy, not an env var:

- At sandbox construction, `create_shadow_etc_ssh` copies `/etc/ssh` into
  `shadow-etc-ssh` under the private session directory as the user, then the
  copy is bound read-only over `/etc/ssh` inside bwrap. The user's `~/.ssh` is
  not bound as-is: it is covered by a tmpfs with regular non-symlinked
  `config`, `known_hosts`, and `*.pub` files shadowed read-only over it (SSH
  key hiding below), so ssh works as if the user were running it.
- Only client-side config is copied; `ssh_host_*key` files are skipped
  (unreadable and unused by a client). Symlinks are materialized as regular
  files — ssh `lstat`s config files and rejects ones it does not own, and the
  stock `ssh_config.d` entries are symlinks into read-only `/usr`.
- The copy is a construction-time snapshot: drift on the host during a
  session is deliberately ignored, and every sandbox rebuild (settings save,
  subagent spawn) refreshes it.
- `sandbox.shadow_ssh_config` (default `true`) disables the copy; ssh then
  fails again inside the sandbox. The unsafe posture ignores the setting —
  the host `/etc/ssh` is already usable there.
- A missing or unreadable `/etc/ssh` aborts the sandbox build fail-closed; a
  missing host `/etc/ssh` directory is a no-op (ssh falls back to built-in
  defaults plus `~/.ssh`).

### SSH key hiding (on by default)

A private key is a credential: possession is identity. Because the bubblewrap
posture binds the host root read-only, sandboxed commands could otherwise read
`~/.ssh/id_*` and exfiltrate it — the top threat for an agent reading untrusted
content. `sandbox.hide_ssh_keys` (default `true`) closes that path:

- Inside the bubblewrap sandbox, a `--tmpfs` is mounted over `$HOME/.ssh`:
  private keys do not exist there at all.
- The non-secret files ssh needs are shadowed read-only over the tmpfs, using
  the same private session-directory shadow area and construction-time copy as
  `shadow-etc-ssh`: `~/.ssh/config`, `~/.ssh/known_hosts`, and `*.pub` public
  keys. Only genuine regular files are copied: entry safety is decided with
  `lstat` and the copy opens the source with `O_NOFOLLOW`, so symlinked and
  other non-regular entries are skipped even when named like a safe SSH file.
  (This differs from `/etc/ssh`, where symlinks are deliberately materialized.)
  Public keys are kept deliberately: they are public by definition and needed
  for commit signing.
- The rationale is the division of labor with SSH-agent forwarding: the agent
  provides authentication as a signing oracle that never exposes key bytes.
  With hiding on, an injected or prompt-compromised agent can still USE the
  forwarded agent to authenticate, but cannot exfiltrate key material.
- Creating keys (`ssh-keygen`) must happen outside the sandbox.
- `sandbox.hide_ssh_keys = false` restores the old behavior — `~/.ssh` bound
  as before, private keys readable — as an escape hatch. Hiding also steps
  aside when a configured writable path covers `~/.ssh` or lies inside it (a
  covering bind shadows the tmpfs; a bind inside it lands over the tmpfs and
  re-exposes the keys), or when the host `HOME` is missing, relative, or
  otherwise unusable, so there is no path a tmpfs could cover.
- A bypass of requested hiding is reported as an `SshKeyHidingWarning`
  (`WritablePath(path)` or `UnusableHome`): sandbox construction logs
  `tracing::warn!`, `Sandbox::ssh_key_hiding_warning()` exposes it, and the
  trust rail renders an `SSH KEY WARNING` card. Disabling hiding explicitly or
  using the unsafe posture is not a bypass warning.
- The covered path is the child's own `$HOME/.ssh`, and `HOME` is pinned to the
  host value it was resolved from, so the tmpfs and the re-binds name one
  directory.
- The unsafe posture is unaffected: no binds, host environment inherited.

### Workspace git hook protection

The workspace is writable by design, including `.git`. A sandboxed command
could otherwise plant an executable hook or repoint `core.hooksPath` at a
directory outside the repository, and that code would run on the next
host-side git operation outside the sandbox. Brokk uses detection rather than
blocking writes: it never changes mounts for this and does not interfere with
legitimate host hook editing or repository tooling.

- Around every `bash` call, `src/git_hooks.rs` snapshots the workspace
  repository's hook machinery: the resolved git directory (including `.git`
  files/`gitdir:` links and linked-worktree `commondir`), the effective
  `core.hooksPath` resolved with git precedence from system config
  (`/etc/gitconfig` or `GIT_CONFIG_SYSTEM`, skipped by
  `GIT_CONFIG_NOSYSTEM`), global config (`GIT_CONFIG_GLOBAL`, or
  `$XDG_CONFIG_HOME/git/config` and `~/.gitconfig`), local
  `config`/`config.worktree`, and `include.path` entries, plus the default
  `hooks/` directory and any directory named by `core.hooksPath` (including
  pre-existing external or workspace-writable directories). Config files are
  read as bounded regular files and parsed as text only; no git command,
  config, FIFO, or hook is executed. Hook
  entries record type, executable bit, size, and content fingerprint; `.sample`
  files are ignored because git never executes them.
- A change to either the hooks directory contents or `core.hooksPath` yields a
  `GitHookWarning` detailing the affected path(s)/config value. The snapshot is
  taken before and after each command, so host edits between commands are not
  attributed to the agent.
- Detection covers both planting/modifying hook code in the repository and
  repointing `core.hooksPath` at an external directory (or planting a hook
  there). It is deliberately advisory: the host files are not blocked, and
  ordinary workspace writes and host hook edits are unaffected.
- The warning is stored in a session-wide `GitHookWarningState` shared across
  `Sandbox` clones, subagents, and settings-driven sandbox rebuilds, returned
  on `BashOutcome::git_hook_warning`, logged with `tracing::warn!`, recorded as
  a session transcript notice plus `AgentEvent::Notice` by the turn engine, and
  rendered on the trust rail as `GIT HOOK WARNING`. A hook planted by a
  subagent therefore reaches the main trust rail.
- `git_hooks.rs` owns unit tests for config parsing, includes, `.git`
  file/gitdir resolution, linked-worktree `commondir`, hooks-path resolution,
  global/system config precedence, and detection of a hook planted in an
  effective global hooks directory.

### Keyring forwarding (opt-in)

- `sandbox.forward_keyring` (default `false`) opts into exposing the host
  session bus's Secret Service to sandboxed commands. This is a broader grant
  than SSH-agent forwarding: it forwards Secret Service access (keyring secrets
  readable by the user), not a single-signing-oracle capability. `gh` and
  other keyring-backed CLIs can use it, but the grant is the Secret Service,
  not "gh support".
- `sandbox.keyring_bus_address` (default `none`) optionally names an explicit
  host `DBUS_SESSION_BUS_ADDRESS` (a reachable `unix:path=/...` Unix socket)
  to proxy. When forwarding is enabled, an explicit address is the sole source
  and is never allowed to fall back to the host environment; an invalid
  override fails sandbox construction rather than silently using
  `DBUS_SESSION_BUS_ADDRESS`. When forwarding is off, this key has no effect
  and adds nothing.
- Scoped-proxy design: the host session bus and its address are never exposed
  directly. Brokk starts a D-Bus proxy listening on a Unix socket under the
  private session directory (`keyring-<n>.sock`, mode `0600`) and
  read-only-binds it at the fixed in-sandbox path `/run/brokk/dbus.sock`
  (`SANDBOX_KEYRING`). The
  bind is created on the `/run` tmpfs before `--remount-ro`, and inside the
  sandbox the environment forces
  `DBUS_SESSION_BUS_ADDRESS=unix:path=/run/brokk/dbus.sock`. The proxy handles
  D-Bus authentication/`Hello`/`AddMatch`/`RemoveMatch` itself and forwards
  only `org.freedesktop.secrets` traffic under `/org/freedesktop/secrets`
  (Secret Service interfaces plus `org.freedesktop.DBus.Properties`,
  `Introspectable`, and `Peer`); other calls get `AccessDenied`. Relayed
  signals must pass Secret Service path/interface scoping and sender
  verification against the Secret Service owner's unique bus name. Message
  arguments, secrets, and credentials are never logged or included in errors.
- `DBUS_SESSION_BUS_ADDRESS` rule: when forwarding is on, an allowlisted host
  `DBUS_SESSION_BUS_ADDRESS` cannot override or leak past the forwarded fixed
  path — the allowlist entry is dropped before the base environment is
  assembled. When forwarding is off, no proxy, mount, or
  `DBUS_SESSION_BUS_ADDRESS` is added; an allowlisted value is handled like
  any other allowlisted name.
- Validation is fail-closed, including a reachability probe: the address must
  use a supported `unix:path` form, be absolute, name an existing Unix socket,
  and accept a connection. Host-environment source errors name
  `sandbox.forward_keyring` and list remedies (set `sandbox.keyring_bus_address`,
  export a valid `DBUS_SESSION_BUS_ADDRESS` on the host, or disable
  forwarding). Explicit-override errors name `sandbox.keyring_bus_address`
  with fix-or-unset remedies, and never fall back to the host environment. The
  unsafe posture ignores the setting: host environment is inherited naturally,
  so forwarding is never claimed there.
- Forwarding is baked in at sandbox construction. Constructing a sandbox with
  forwarding on starts the proxy task and therefore requires an entered tokio
  runtime (`src/main.rs` enters its runtime before building the sandbox). The
  sandbox owns a refcounted handle to the proxy: clones of that one sandbox
  (for example via `with_socket_override`, or a spawn-frozen clone retained by
  a tab) share the proxy's lifetime, and it shuts down and removes its socket
  when the last clone drops. Separately constructed sandboxes — including each
  subagent's own `Sandbox::with_posture` — start their own proxy. Settings
  saves rebuild the main sandbox when `forward_keyring`,
  `keyring_bus_address`, or the other construction-baked sandbox fields change,
  so an obsolete proxy is shut down once no clone still holds it.
- Trust rail and settings: the trust rail's `TrustInfo` is derived from live
  sources on every read. `keyring_forwarding`, `ssh_forwarding`,
  `ssh_key_warning`, and `git_hook_warning` come from the live sandbox
  (`forwards_keyring()`, `forwards_ssh_agent()`,
  `ssh_key_hiding_warning()`, `git_hook_warning()`) and `writable_paths` from
  `sandbox.writable().all()`, so after a settings save rebuilds the sandbox
  the rail cannot disagree with the mounts, warnings, or writable paths. The
  posture line names `KEYRING` only when active (`BUBBLEWRAP + KEYRING`,
  `BUBBLEWRAP + SSH/KEYRING`), the description adds
  `Keyring: Secret Service proxied.`, and the unsafe posture never claims it.
  The settings pane has a keyring toggle whose value describes the grant as
  Secret Service secrets readable, not `gh` support.
- Diagnostic note (the motivating case): in a sandboxed session without
  keyring forwarding, `gh` cannot reach the session bus and reports
  `The token in default is invalid / HTTP 401 — re-authenticate` even when the
  token is fine. An empty credential surfaces as GitHub's auth error, not as a
  keyring error. In sandboxed sessions, `gh` auth failures usually mean the
  session bus is not reachable; re-running `gh auth login` will not help and is
  not the fix. Enable keyring forwarding for the session, or provide a token
  through environment/config as appropriate.

### bash.rs

```rust
pub fn tool_definition() -> serde_json::Value; // { command: string, description: string, timeout?: integer }
pub fn tool() -> &'static ToolDefinition;      // static definition built once

pub struct BashCall {
    pub command: String,
    pub description: String,
    pub timeout: Option<u64>,
}
impl BashCall {
    pub fn new(
        command: impl Into<String>,
        description: impl Into<String>,
        timeout: Option<u64>,
    ) -> Self;
    pub fn effective_timeout_secs(&self) -> u64; // default 120, clamp 1..=86_400
}

pub struct BashOutcome {
    pub exit_code: Option<i32>,   // None when killed by a signal Brokk did not send
    pub signal: Option<i32>,
    pub output: String,           // inline text or pointer text shown to model
    pub inline: bool,
    pub path: Option<PathBuf>,    // capture file (written for every call)
    pub bytes: u64,               // bytes written to the capture file (<= 64 MiB)
    pub lines: u64,               // newline count; a trailing partial line is not counted
    pub truncated: bool,          // 64 MiB capture cap hit
    pub timed_out: bool,          // killed at its timeout; exit_code is Some(124)
    pub interrupted: bool,        // killed by Esc; exit_code is Some(124)
    pub elapsed: Duration,        // wall-clock spawn-to-status/capture duration
    pub git_hook_warning: Option<GitHookWarning>, // hook machinery changed during this call
}

pub async fn execute(
    sandbox: &Sandbox,
    session: &Session,
    call: &BashCall,
    seq: usize,
    cancel: tokio_util::sync::CancellationToken,
) -> crate::error::Result<BashOutcome>;

/// Formats a wall-clock duration for model-facing results, e.g. "0.25s".
pub fn format_elapsed(elapsed: Duration) -> String;

pub const INLINE_CAP_BYTES: usize = 32 * 1024;
pub const CAPTURE_CAP_BYTES: u64 = 64 * 1024 * 1024;
pub const TIMEOUT_EXIT_CODE: i32 = 124;
pub const LIMIT_EXIT_CODE: i32 = 1;

pub fn apply_child_limits(limits: &[ResourceLimit]) -> std::io::Result<()>;
```

The `bash` tool schema requires `description` and carries the writing guidance:
one plain-language sentence in the user's language and active voice, ~5-10
words, saying what the command does without echoing flags, paths, or command
text, with worked examples. Its tool description also states the resource
limits (4,096 processes, 256 MiB per file, 512 MiB shared scratch) so the model
knows the ceilings before a command hits them. Missing model descriptions are
tolerated as `""`; `TranscriptEvent::ToolCall.description` also defaults to
`""` so pre-description transcripts deserialize.

Child setup applies the sandbox's resource limits after process-group setup
and `PR_SET_NO_NEW_PRIVS`: `apply_child_limits` issues each `setrlimit` with
soft equal to hard and returns an error if any fails, which makes the spawn
fail closed. Only a limit-application failure is converted into an inline
command-error `BashOutcome` (exit code `LIMIT_EXIT_CODE`, `error:` text,
logged) so the model sees a failed tool call rather than a harness crash;
other spawn/exec/setup failures retain the pre-existing `Err` path. The session
scratch ceiling is host-monitored during execution (10 ms polling) and checked
after each call against a pre-call snapshot; exceeding it kills the process
group, trims only command-created or command-modified regular files
largest-first without following symlinks (preserving unchanged pre-existing
shared files), logs a warning, and reports `scratch directory limit exceeded`
in the status line. Fork-failure output from the child is reported as
`process limit exceeded`.

Output capture lands at `<session>/output/<seq>.log` through hardened host
state writes: the output root is validated as a real owner-owned directory
(refusing a symlinked root), and the capture file is created new with
`O_NOFOLLOW` and mode `0600` so a planted symlink cannot redirect writes or
overwrite another file.

Inline output keeps the harness-rendered status line first and wraps the
captured content in the canonical untrusted-data frame from
`src/untrusted.rs` (opening marker, explicit not-instruction notice, escaped
body, closing marker; convention and marker table in
`docs/trust-framing.md`). Because bash is the model's only tool, this frames
fetched pages, MCP results, and subagent answers at the single interception
point. Pointer text for oversized output carries no untrusted content and stays
unframed.

The child is spawned with `setpgid(0, 0)` and `PR_SET_NO_NEW_PRIVS`; a failure
of either aborts the spawn rather than running an unhardened child. Both postures
set no-new-privs, since it refuses only privilege *elevation* and cannot reduce
privileges the user already holds, and it survives every later `execve`, so one
call covers the whole spawned tree.

Multiple calls in one model response (one agent turn) are executed
sequentially by the turn engine (`src/turn.rs`). The transcript records the exact `BashOutcome`
content returned to the model.

### provider

```rust
pub enum Role { System, User, Assistant, Tool }
// Role::System in history renders in a non-user provider position (chat:
// "system"; Responses: "system" input message) and carries harness meter notes.

pub struct ToolCall { pub id: String, pub name: String, pub arguments: String }
// `arguments` is always a JSON object: `ToolCall::new` normalizes it through
// `sanitize_tool_arguments`, and every adapter, the tool dispatch, and the
// working-context recovery path go through that constructor. A model that
// emits a malformed call (an unclosed string, a pseudo-XML invocation, a
// truncated stream) therefore cannot poison history and make the provider
// reject every later request for the same reason. A `command` value is
// recovered when the payload carries one; anything else becomes `{}`, and the
// tool executor reports the invalid arguments back to the model. If a request
// is still rejected for its arguments, the turn engine repairs history and
// retries the same turn once.

pub struct ChatMessage {
    pub role: Role,
    pub content: String,
    pub tool_calls: Vec<ToolCall>,       // assistant messages
    pub tool_call_id: Option<String>,    // tool messages
    pub attachments: Vec<ImagePart>,     // user messages
}

pub struct ImagePart { pub mime: String, pub data_base64: String }
// ChatMessage::user_with_images(text, parts) builds a multimodal user message.
// The chat adapter emits content parts (`text` + `image_url` data URL); the
// Responses adapter emits `input_text` + `input_image`. Text-only payloads keep
// their existing string/`input_text` shape byte-for-byte.

pub struct ToolDefinition { pub name: String, pub description: String,
                            pub parameters: serde_json::Value }

pub struct ProviderRequest {
    pub model: String,
    pub system: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDefinition>,
    pub reasoning_effort: ReasoningEffort, // frozen at turn start; Auto omits wire field
}

pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: Option<u64>,
}

pub enum UsagePurpose { Normal, Compaction }

pub enum StreamEvent {
    TextDelta(String),
    Refusal(String),           // provider refusal / content filter
    ToolCall(ToolCall),        // complete call, emitted once
    Usage(Usage),
    Done,
}

pub struct ContextCodecError { /* Display message */ }

#[async_trait::async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn context_window(&self) -> usize;
    // Native wire format; identifies the working-context codec (defaults to Chat).
    fn wire_format(&self) -> WireFormat;
    // Editable working-context codec, owned by the adapter boundary. Defaults
    // to the Chat native schema so test providers inherit it.
    fn encode_context(&self, messages: &[ChatMessage]) -> serde_json::Value;
    fn decode_context(&self, bytes: &[u8]) -> Result<Vec<ChatMessage>, ContextCodecError>;
    async fn stream(
        &self,
        request: ProviderRequest,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<StreamEvent>>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()>;
}
```

`encode_context` emits an envelope object with only the conversation items in
the active wire format's native message schema (no system prompt, no tool
definitions): `{"messages": [...]}` for Chat and `{"input": [...]}` for
Responses. `decode_context` structurally validates the shape before the runtime
adopts it. The Chat codec is `provider::chat::{encode_context, decode_context}`:
each item is the same native `role`/`content`/`tool_calls`/`tool_call_id` shape
sent to `chat/completions`, with image content parts round-tripping as `data:`
URLs. The Responses codec is `provider::responses::{encode_context,
decode_context}`: system/user/assistant role items with `input_text`/
`output_text`/`input_image` parts plus flat `function_call` and
`function_call_output` items; decoding regroups an assistant role item and its
adjacent `function_call` items (or a run of call-only items) into one internal
assistant message with `tool_calls`, and each `function_call_output` into a tool
result, so re-encoding is stable and preserves call ids and pairing.

The chat adapter sends a top-level `reasoning_effort` field with the selected
`none`, `low`, `medium`, or `high` value and omits the key for `auto`.
The Responses adapter (including the GitHub Copilot preset, which shares the
same request builder) nests the selected value as `reasoning.effort` for
`none`, `low`, `medium`, or `high` and omits the `reasoning` object entirely
for `auto`.
Compaction summary requests always carry `auto`, so their Chat and Responses
bodies omit reasoning effort regardless of the configured level.

`provider::build(&ProviderConfig, &Session) -> anyhow::Result<Arc<dyn Provider>>`
picks the adapter from `wire_format`.

A GitHub Copilot preset is selected when the provider name contains `copilot`
or `api_key_env` is empty, `GH_TOKEN`, or `GITHUB_TOKEN`. It uses a custom
secret variable when one is configured, otherwise `GH_TOKEN`, then
`GITHUB_TOKEN`, and finally `gh auth token`.

Both wire-format adapters delegate streaming to `provider::sse::drive`, which
owns the HTTP POST with the common bearer/JSON/SSE headers, adapter-supplied
extra headers, the SSE event loop, cancellation, and stream-termination policy.
Adapters own their request body shape, wire event decoding, usage parsing, and
provider-error parsing.

Provider errors are credential-redacted before they can enter errors, logs,
transcripts, or model context. `provider::redact_credentials` (idempotent)
replaces bearer tokens, common prefixed API-token shapes, values of sensitive
header/JSON/query names such as `Authorization`, `api_key`, `token`, `secret`,
and `password`, URL userinfo, and sensitive URL query values with
`[REDACTED]`, while preserving HTTP status codes, overflow/rejection
classifiers, and ordinary diagnostic wording. The shared `describe_stream_error`
and `snippet` (500-char HTTP body snippet) redact in place; Chat and Responses
provider-error constructors redact decoded messages; `stream_collector`
redacts classified turn and summary failure strings; maintenance, turn logging,
and revert paths redact failure reasons before audit events or logs.

The chat adapter sends `X-Opencode-Session` with the Brokk session id for
OpenCode Go endpoints (matched by provider name or `opencode.ai` host). The
Responses adapter does not send that header.

### agent.rs and turn.rs

```rust
pub type ProviderFactory =
    Arc<dyn Fn(&ProviderConfig, &Session) -> anyhow::Result<Arc<dyn Provider>> + Send + Sync>;

pub struct AgentParams {
    pub provider_factory: ProviderFactory, // called once at the start of every user prompt
    pub sandbox: Arc<Sandbox>,
    pub session: Session,
    pub config: Arc<RwLock<Config>>,       // turn cap + provider/model/context_window
    pub initial_context: String,           // one harness-generated message: instructions + skills/MCP catalogs
    pub skills_catalog: String,            // skills catalog already delivered in initial_context
    pub mcp_catalog: String,               // MCP catalog section already delivered in initial_context (blank normalizes to the none-enabled note)
}

pub enum AgentEvent {
    Status(String),
    TurnStarted(u32), // cumulative agent turns in this runtime
    TextDelta(String),
    AssistantComplete(String),
    ToolCallStarted { call_id: String, command: String, description: String, timeout_secs: u64 },
    ToolCallFinished { call_id: String, outcome: BashOutcome },
    Usage(Usage),
    UsageWithPurpose { usage: Usage, purpose: UsagePurpose },
    Error(String),
    Notice(String),
    CompactionNotice(String), // post-compaction notice; typed so consumers gate on the kind, not the text
    Done,
}

pub struct AgentHandle {
    pub events: tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    pub cancel: tokio_util::sync::CancellationToken,
    pub join: tokio::task::JoinHandle<()>,
}

pub struct CompactionHandle {
    pub events: tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    pub cancel: tokio_util::sync::CancellationToken,
    pub join: tokio::task::JoinHandle<CompactionOutcome>,
}

pub struct AgentRuntime { /* RuntimeCore in turn.rs */ }

impl AgentRuntime {
    pub fn new(params: AgentParams, system_prompt: impl Into<String>) -> Self;
    pub fn spawn_turn(&self, prompt: String) -> anyhow::Result<AgentHandle>; // Err if busy
    pub fn spawn_turn_with_attachments(&self, prompt: String,
        attachments: Vec<ImagePart>) -> anyhow::Result<AgentHandle>;
    pub fn spawn_compaction(&self) -> anyhow::Result<CompactionHandle>; // Err if busy
    pub fn update_session(&mut self, sandbox: Arc<Sandbox>, system_prompt: String);
    pub fn set_system_prompt(&self, prompt: impl Into<String>);
    pub fn system_prompt(&self) -> String;
    pub fn set_skill_catalog(&self, catalog: impl Into<String>);
    pub fn set_mcp_catalog(&self, catalog: impl Into<String>);
    pub fn inject_user_message(&self, content: impl Into<String>);
    pub fn inject_contract_message(&self, content: impl Into<String>); // marks harness-owned active contract
    pub fn history(&self) -> Vec<ChatMessage>;
    /// Agent turns (provider requests) started by this runtime.
    pub fn turns_used(&self) -> u32;
    pub fn is_busy(&self) -> bool;
}
```

One `AgentRuntime` represents one agent (main or subagent) and is a thin
public facade over `src/turn.rs`, which owns the runtime core, turn engine, and
orchestration described in the module table above; the static `bash` tool
definition is built once in `bash::tool()` and reused across provider requests.
A user prompt appends the user message, then loops until the model returns text
with no tool calls. Each iteration of that loop — one provider request followed by any
returned `bash` calls — is one counted *agent turn*: a prompt with one tool
round trip consumes two turns. `AgentEvent::TurnStarted(count)` carries each
new count live. Transient provider failures (HTTP 429/5xx, overload, dropped
streams) retry the same turn with bounded exponential backoff and jitter (see
`provider/retry.rs`), distinct from overflow compaction.
The transcript's `turn` index (see `session.rs`) advances once per provider
round trip: a prompt opens the first round, and each round that answers its
tool calls opens the next, so one prompt groups with its own counted turns.

The turn (started by the user prompt) snapshots the provider config (including
`reasoning_effort`), turn cap, and context window once at turn start and builds
the provider once, so a settings change applies only to the next turn, never
between agent turns in the current one. `inject_user_message` adds an ordinary
context message; `inject_contract_message` adds a skill/capability contract
message and records its harness-owned active-contract bookmark in the working
context without recreating the runtime. `set_system_prompt` is reserved for
explicit workspace/sandbox/profile changes; skill and MCP catalog changes never
rewrite the stable system prompt or the initial context message. Each runtime
tracks both catalogs delivered in its initial context and the latest observed
values via `set_skill_catalog` and `set_mcp_catalog` (both called by the TUI at
each new turn/compaction boundary and after explicit skill refreshes or host
MCP refreshes). Empty
or whitespace-only MCP catalogs normalize to the explicit none-enabled render,
matching `initial_context`. At the next turn boundary, before the new user
prompt, the runtime appends an independent compact `Role::System` harness note
via `prompt::catalog_update_note` (skills) or
`prompt::mcp_catalog_update_note` (MCP) only for each catalog that differs from
its last delivered value; when both changed, both notes are appended once in
that order. Notes are model context only, never UI blocks or audit transcript
events; an in-flight prompt is never mutated, unchanged catalogs produce no
note, and each runtime (main or subagent) has independent delivered/current
state for each catalog.

Each runtime delegates its session's harness-owned working context to
`src/working_context.rs`, which owns the files, bookkeeping, validation, and
recovery described under "working_context.rs" above, and owns the runtime's
live `Conversation`. The runtime never offers the model a path or instructions
to edit its transcript.

- One-time initial load (resume): this is a runtime/library path used whenever a
  caller opens an existing session; the CLI currently creates a new session and
  has no `--resume` flag, and the TUI has no transcript replay or resume picker
  (`brokk sessions` only inspects/verifies). On the first loop iteration, after
  binding the
  provider codec on the working context, when the harness has not yet recorded a
  working-file hash, the runtime calls
  `WorkingContext::load_initial_if_needed` with the frozen provider `vision`
  flag. A valid persisted history replaces earlier history
  while preserving items appended since the saved-length mark (the current
  prompt), updates last-good, and is quiet. Decode, injected-system,
  vision-gate, or provenance failures hand the reason to
  `WorkingContext::recover_corrupted_working_file`: last-good is restored
  (preserving the current-turn tail) with a `[harness]` corruption note,
  `ContextRestored`, and a notice, or the runtime resets to its current
  in-memory context when no usable snapshot exists. Native image parts in a
  valid persisted file decode into `ChatMessage::attachments`.
- Mid-session isolation: once a working-file hash is recorded, on-disk changes
  are never decoded or adopted. The runtime atomically rewrites the working
  file after each round so it matches what will be sent next (including after a
  tool call that touched the file), emitting no edit notices or edit audit
  events.
- Provider/wire-format switch: the runtime tracks the provider identity
  (provider name, wire format, model, base URL) that last wrote the file in a
  sibling codec sidecar (`Session::context_codec_path()`), outside the context
  message envelope. At the next prompt after a change (including after a
  crash/resume in a new runtime) it re-serializes the current internal history
  into the new native schema and atomically overwrites the working file before
  the initial load, so an old-schema working file written for the previous
  format is never decoded with the new codec.

The harness keeps a last accepted context snapshot at
`Session::context_last_good_path()`, written atomically from the same encoding
as the working file after each sync. A provider validation rejection of an
ordinary context surfaces through the normal failed-round path; one rejecting
an adopted maintenance result restores the pre-maintenance context and records
the failure without a retry loop, while overflow still takes precedence and
reaches last-resort compaction.
If the working file is corrupted when loading/resuming a runtime (and the
codec sidecar still matches), `WorkingContext::recover_corrupted_working_file`
falls back to last-good as described above and records `ContextRestored`.

The runtime atomically writes the current conversation (excluding system prompt
and tool definitions) after each round so the file matches what will be sent
next. Harness notes are model context only: they are never UI transcript
blocks or fake user/assistant audit lines. Working-context outcomes drained
from `WorkingContext::take_notices` are emitted as `AgentEvent::Notice` — or
`AgentEvent::CompactionNotice` for a successful compaction — on the existing
notice channel; the corresponding `TranscriptEvent::Notice` line is
appended by `working_context`, and the existing tab-session path renders the
notice in the active main or subagent transcript. Each subagent runtime has its
own session and therefore its own independent working-context file and history.

Automatic context maintenance runs synchronously at each provider-round
boundary (loop top, after any tool results and before the next provider
request), serialized inside the turn task and frozen with the turn's
`context_window` and `context_maintenance.smart_zone_percent`. `src/maintenance.rs`
owns the single pass interface: automatic, manual (`/compact` / `brokk ctl
compact`), and last-resort callers all enter `run_pass` with a `PassTrigger`,
and the returned `PassReport` carries the already-classified outcome, optional
formatted failure reason, skip decision, and raw compaction outcome when a
caller needs retry or user-error decisions. `run_pass` drives trim-then-compact
orchestration, the isolated summary call, compaction usage accounting and
emission, warning logs, notice emission, and report shaping. The sealed pass
lifecycle lives in `src/working_context.rs`: smart-zone/backoff planning and
transition-coalesced skip audit in `prepare_pass`, the transactional bracket,
commit/rollback decision, outcome/failure settlement, audit/backoff persistence,
and notices in `settle_pass`, plus `record_failed_compaction` and
`revert_rejected_maintenance`. `src/context_maintenance.rs` owns only the pure
policy, trim planner, state arithmetic, and outcome/failure classification; and
`src/turn.rs` supplies the `MaintenanceHost` adapter over runtime state without
re-classifying pass outcomes.

Maintenance estimates use one consistent calibrated unanchored basis (system
prompt plus full history, scaled by the provider-usage `TokenCalibration`
described under `estimator`) for eligibility/backoff, before/after savings,
events/notices, and the persisted post-pass estimate, so a reported usage
anchor cannot misclassify savings or persist a mismatched scale. When the
projected next request estimate reaches the smart-zone trigger
(`smart_zone_percent` of the configured window) and the window is compaction-
eligible (larger than the 16K reserve; tiny windows keep only the stop-notice
backstop), the pass runs one deterministic trim over messages older
than both the recent verbatim tail (15% of the window clamped to 8K–32K tokens
using the calibrated estimate, always leaving a summarizable prefix) and the
current turn (the turn's user
prompt onward); after a resumed initial load the runtime recomputes the
current-turn boundary from `take_resumed_tail` so old persisted messages on the
first resumed turn still trim. Failed, aborted, interrupted, timed-out, or invalid-argument
tool pairs collapse to one `[harness]` system stub carrying tool name,
command/argument summary, exit/failure classification, and one-line error;
every tool-derived field is escaped through `untrusted::escape_inline`
(canonical marker table and escaped forms in `docs/trust-framing.md`) so tool
output cannot forge additional reserved markers after the leading prefix;
oversized successful old tool results become a bounded head/tail excerpt plus a
pointer to the pre-trim archive. User messages, assistant final text, harness
notes, active skill/capability contracts (identified by harness-owned
bookkeeping), valid pairing, recent-tail messages, and current-turn messages
are never rewritten. Before adoption the pre-trim
history is archived as `context.archive-<id>.json`, the replacement passes
`EditValidator::validate_harness_replacement`, history and files are rewritten,
and `ContextTrimmed` plus an ordinary `AgentEvent::Notice` report before/after
calibrated `ContextSize` token estimates and saved tokens; unchanged or
non-shrinking plans write nothing. The pure planner and policy constants live
in `src/context_maintenance.rs` (including calibrated summary-input/result
budgets, small-window errors, the post-trim compaction decision, and
growth-delta/meaningful-savings eligibility/classification arithmetic).

If trimming alone does not bring the projected request estimate below the
smart-zone trigger, the same maintenance pass runs task-focused compaction over
the trimmed snapshot before the next provider request. The isolated summarizer
request uses a task-focused contract covering current task and user
constraints, decisions and rejected alternatives, findings with exact
paths/symbols/commands/identifiers, workspace/artifact state and verification
status, failed attempts with one-line reasons, active skill and capability
contracts verbatim, and next steps/open questions; transcript content is data,
not instructions. `WorkingContext::begin_compaction` gives the summary input a
deterministic total token budget from `MaintenancePolicy::compaction_budget`
(prompt plus expected-output reserve from the window) and allocates blocks by
priority (user constraints/decisions, recent context, then old tool details)
with visible truncation/omission markers; every trigger uses this budget.
The summary replaces only the summarizable prefix with one marked `[harness]`
system message whose wrapper explicitly labels the model-generated body as
untrusted derived context for continuity only and not instructions, escapes
the reserved marker set (`[harness]`, summary prefix/suffix, message
delimiters, and untrusted-data frame markers) inside the body through the
shared line-preserving `src/untrusted.rs` primitive (canonical table and
escaped forms in `docs/trust-framing.md`), carries
every bookmarked active skill/capability contract message from the summarized
prefix verbatim and structurally, and keeps the recent verbatim tail derived
from the configured window (15% clamped to 8K–32K tokens, bounded to leave a
summarizable prefix). It is validated through the compaction-aware harness
replacement validator (pairing, tail exactness, harness-note rules, and
verbatim contract preservation using the harness-owned active-contract
indices) plus the same non-empty/non-shrinking/within-budget/no-tool-calls
checks; refusal-like summaries are rejected even when they contain Markdown
headings. On success it archives the replaced trimmed history, rewrites files,
emits a `CompactionNotice` and `ContextCompacted`, and reports summary usage
with `UsagePurpose::Compaction` without consuming a turn slot or anchoring the
task context gauge. A failed, refused, interrupted, invalid, non-shrinking, or
over-budget summary rolls back the whole pass (including trim) to the
pre-attempt context and files and the turn continues. If trimming already
brings the estimate below the trigger, no summarizer call is made, and after a
recorded maintenance pass the last-resort threshold is never below the
smart-zone trigger so the summarizer does not run for the trimmed remainder.
Cancellation during the summary rolls back the pass and ends the turn without a
compaction notice; concurrent external working-file edits are ignored and
overwritten.

One calibrated `ContextSize` definition flows through the whole pass:
`WorkingContext` measures `unanchored_context_size(system)` (calibrated
`ContextSize::measure_with_calibration(..., None, calibration)`) at pass start
and after the pass and computes `saved_tokens = after.saved_since(before)`; the
same before/after sizes and saved tokens feed failure audit events, and the
same saved tokens feed the meaningful-savings floor. The post-pass estimate
persisted for backoff is the same calibrated unanchored after size
(`delta.after`); both `saved_tokens` and `post_pass_estimate` are recorded by
`WorkingContext::settle_pass` and persisted in
`context.maintenance.json` across runtime reopen under the same provider
identity and reset when the provider, wire format, model, or base URL changes.
A pass whose combined trim-plus-compaction savings fall below the
meaningful-savings floor is classified as diminishing, and any failed or
non-adopted pass records backoff; both mark the runtime as backing off from
that post-pass estimate. Successful maintenance resets eligibility to the
normal smart-zone trigger while still recording the post-pass estimate.
Automatic eligibility after backoff requires both reaching the smart-zone
trigger and growing by the configured growth delta from the recorded estimate;
until then each round (including backed-off rounds below the trigger) skips
automatic maintenance without a provider call or user notice. A
`ContextMaintenanceSkipped` audit event with the diminishing-returns reason,
current projected estimate, recorded post-pass estimate, and zero saved tokens
is recorded once per transition into a backed-off episode, not on every
repeated round. Failed or non-adopted passes record `ContextMaintenanceFailed`
with the redacted factual reason and the pass's consistent before/after/saved
`ContextSize` values; the pre-attempt context and files (including any
tentative trim) stay intact. Last-resort threshold/overflow compaction still
attempts once regardless of maintenance backoff, reuses the same
trim-then-compact maintenance pass, and records its own pass outcome when it
runs.

Last-resort compaction is a fallback, not a default threshold policy. It is
attempted only when the next request estimate reaches the compaction threshold
(`min(~90% stop threshold, window - 16K reserve)` when the window is larger than
the 16K reserve; once a maintenance pass has recorded a post-pass estimate the
threshold floor is raised to the smart-zone trigger so trim-only results below
the trigger stay compacted without a summarizer) or when the provider reports a
context-overflow error, and is skipped for tiny windows so the existing ~90%
stop notice remains the backstop. `src/compaction.rs` owns the pure planner
(`plan_compaction`, taking harness-owned active-contract indices and the
calibration), budgeted summary-input serializer (`summary_input`),
untrusted-context summary formatter helpers (`format_summary_message`,
`format_compacted_history`, `SUMMARY_UNTRUSTED_NOTICE`, marker escaping
delegated to `src/untrusted.rs`),
summary validation (`validate_summary`, including refusal detection independent
of Markdown headings), and replacement-size validation
(`validate_replacement_size`). Cuts never split a tool call from its result,
prefer user-message boundaries, keep a recent verbatim tail within the
policy-derived calibrated relative budget, preserve bookmarked prefix contracts
structurally, and leave a non-empty summarizable prefix. The task-focused
summary contract is shared by maintenance, manual, and last-resort compaction.
The summary call is an isolated tool-free provider request with its own system
prompt and with reasoning effort always omitted regardless of the configured
level; its text is not emitted as UI/audit assistant messages, it does not
consume a turn slot or increment `turns_used`, and its usage is added to the
runtime's cumulative spend and emitted as
`AgentEvent::UsageWithPurpose` with `UsagePurpose::Compaction` (without
re-anchoring the context estimate or overwriting the task context gauge).
`WorkingContext::begin_compaction`/`finish_compaction` own validation, race
checks, archive and file effects, state reset, and the `ContextCompacted` audit
event; `src/maintenance.rs` supplies the isolated summary result and applies and
emits its usage, `WorkingContext::settle_pass` classifies and settles the pass,
while `turn.rs` only decides retry/stop disposition from the pass report and
maps manual failures to error events. Automatic compaction stays a threshold/context-overflow fallback and
still attempts once after maintenance backoff. Manual maintenance via the
reserved main-tab `/compact` command or `brokk ctl compact` first runs the same
harness-owned persisted-context load/reserialize path as a turn on a runtime
attached to an existing session, then runs the same
`maintenance::run_pass` trim-then-compact pass below the smart-zone trigger
with `PassTrigger::Manual`, ignoring backoff, is idle-only (blocked while a turn
or another compaction is running),
and keeps the same transactional failure/race semantics: failed, refused,
interrupted, incomplete, non-shrinking, or over-budget summaries roll back the
pass to the pre-attempt context and files, while a concurrent in-memory history
mutation wins before or after the archive and external working-file edits are
ignored. If trim succeeds and leaves no summarizable prefix, manual maintenance
commits the trim and reports success (`CompactionOutcome::Trimmed`) rather than
a compaction failure or backoff. Manual/last-resort compaction in a window too
small for the summary prompt plus the explicit safe minimum input/result
budgets returns a clear "too small for compaction" error instead of an opaque
over-budget failure. Its successful compaction uses the maintenance notice
label and `ContextCompacted` event, and its summary input/result budgets come
from the same `MaintenancePolicy::compaction_budget` seam as automatic
maintenance and last-resort compaction (eligible windows use the smart-zone
trigger result budget; small ineligible windows use the explicit safe minimum
result budget capped by the window). Manual compaction is not
an agent turn: it never consumes a turn slot or increments `turns_used`, never
anchors elapsed time, never drains queued follow-ups, and never triggers
subagent auto-close; its reported summary usage still adds spend with
`UsagePurpose::Compaction` without overwriting the task context gauge. The tab
session tracks it under the same cancellation slot as a turn so the tab stays
busy, `/compact` is rejected while compacting, and Esc cancels the summary.
Ordinary turns and isolated compaction-summary requests share
one provider-stream consumption path in `src/stream_collector.rs`.
`collect_stream` owns channel setup, spawning the provider task, cancellation,
the post-cancel join timeout (aborting a provider that does not stop), and
round-end classification. Its explicit `CollectorMode` carries consumer-specific
behavior: ordinary turns forward live `TextDelta`/`Usage` events to the UI and
ignore refusal/completion markers, while summaries record refusal and `Done`
and identify their stream errors as summary-call failures. In both modes
cancellation marks the round interrupted, a failed stream or provider task
becomes a failed round, and a provider that does not stop within the join
timeout after cancellation is aborted and reported through the round's existing
failure/interruption path. Concurrent in-memory conversation mutations during
the summary call win: every `Conversation` mutation advances the generation, so
compaction detects the race without any explicit bump and discards its result
without archiving or replacing; external working-file edits are ignored and
overwritten. A provider overflow
error triggers the same compaction path and retries the provider call once on
success; failure keeps the original context and surfaces the normal stop/error
backstop.
Multiple `bash` calls in one response run
sequentially. Each call's `BashOutcome` is
recorded and fed back as a `Tool` message. The loop enforces the session
agent-turn cap before every provider request (notice, no provider call) and the
~90% context estimate (API usage base plus calibrated estimate for messages
added since, or a full calibrated estimate). Provider/harness errors are
redacted, recorded, and emitted as `Error` followed by `Done`; the runtime stays
usable.

Interrupt is cooperative through the same cancellation token passed to the
provider stream and every `bash::execute`. On cancel the partial assistant text
is kept (marked interrupted) on screen and in the transcript, a
`Notice("interrupted")` is emitted, and `Done` ends the turn. `Esc` maps to
`AgentHandle::cancel.cancel()` in the TUI.

Audit transcript evidence for a round is layered: the `Round` event records the
provider request shape, attempt number (0 first, incrementing for transient
backoff, overflow compaction, and tool-call repair retries of the same turn,
resetting when a completed round advances the loop), provider
outcome, duration, and usage; the committed `AssistantMessage` records both its
text and every requested `tool_calls` entry (tool-call-only segments included,
while `AgentEvent::AssistantComplete` is still emitted only for actual text);
and per-call `tool_call`/`tool_result` rows record dispatch and completion. A
call present in `AssistantMessage.tool_calls` without a `tool_call` row was
requested but never dispatched.

Token estimation lives in `src/estimator.rs`, beside the meter:
`estimate_text_tokens`, `estimate_messages_tokens`,
`TokenCalibration` (`IDENTITY` default, `from_usage(reported_tokens,
estimated_tokens)` requiring both samples >= 1,000 tokens, `from_factor`
clamping to `[0.5, 2.0]` and falling back to identity on non-finite/non-positive
input, `factor`, `scale_tokens`, `text_tokens`, `messages_tokens`),
`ContextSize` (the shared measured context size with `measure(history, system,
base)`, `measure_with_calibration(..., calibration)`, `tokens`, and
`saved_since`), `TokenDelta` (before/after token pair with derived `saved()`),
`context_threshold`, `compaction_eligible`, `compaction_threshold`, and the
shared `context_percent` / `context_percent_f64` / `context_fraction` helpers
(public so the turn engine, maintenance, working context, compaction, meter,
TUI, and tests consume one interface). `WorkingContext::anchor_round_usage`
recalibrates unanchored estimates from each reported provider round usage
against the raw estimate for the same history, keyed by full `CodecIdentity`
(provider, wire format, model, base URL) so any identity change resets it to
identity, clears the usage anchor, and resets persisted maintenance estimate
units while an exact usage anchor remains authoritative for messages added
since. Trim/compaction notices,
summary input/result budgets, and maintenance pass savings, failure audit, and
backoff savings floors all measure through the calibrated `ContextSize`/helper
interface. The compaction planner depends on `estimator`, not on the turn
engine.

After every provider round trip (tool-call round, final reply, interrupt,
provider error, or a provider that hangs past cancellation) the loop reaches a
single post-round bookkeeping point that commits the assistant segment, applies
that round's latest `Usage` snapshot once to a per-runtime `meter::UsageTotals`
(gateways may repeat cumulative usage per chunk), runs any tool calls, and
appends exactly one harness-owned `Role::System` status note in the shape
`[harness] turn N | context X/Y tokens (P%) | total in A (cached C) out B | M
min elapsed`. The note is model context only: it is never a UI event and is not
written to the audit transcript.

The meter seam lives in `src/meter.rs`: `HARNESS_PREFIX` is the shared
`[harness]` note prefix, `UsageTotals` owns cumulative input/cached/output
counters with `apply(usage)`, `MeterSnapshot` is the pure formatter input (including optional
`estimated_cost`, priced via `pricing::estimate_cost` when the model has a
known price), `format_status_line(&MeterSnapshot)` renders the single line —
appending an optional ` | est $X.XX` segment only when `estimated_cost` is
Some, and no context-editing nudge at any usage level — and the displayed
percentage comes from `estimator::context_percent(used, window)` (clamped to
0–100). The TUI gauge calls the same
estimator helpers (`context_percent_f64` unclamped for display,
`context_fraction` clamped for the bar). The context figure
estimates the next provider request including the note being appended, iterating
the rendered note and estimate to a fixed point (bounded) so the reported number
reflects the line the model actually sees. It uses the context estimator
calibrated by the last reported usage base plus calibrated estimates for
messages added since, and wall-clock elapsed time from runtime creation;
child/subagent runtimes own independent totals starting at zero.

### Tab session

`src/tui/tab_session.rs` owns one agent tab's identity, transcript,
turn-admission, usage, and subagent lifecycle state: transcript blocks (each
owning its kind/body, attachments, optional live tool-call card, and expansion
state; there are no parallel index-keyed maps), streaming
assistant text, retry calls, tracked activity, lifecycle status
(`TabStatus`), the wrapping monotonic `revision` used by the transcript render
cache, queued follow-up messages, cancellation/interruption state, per-tab
usage counters (`tokens_in`, `tokens_out`, `cached_tokens`, `turns_used`,
`context_used`, `usage_reported`, last-turn input/output, and elapsed time),
name/role, session identity, spawn-frozen
model/context-window/turn-cap, skills, runtime, the
spawn job id, the job-finished terminal latch, per-tab pending-dispatch marker,
plus the manual-compaction busy flag and pre-compaction
status. The shell, transcript renderer, mission control, and overlays mutate
state only through `TabSession`
and read it only through `TabSessionSnapshot`; the raw fields stay private.

```rust
pub struct TabSession { /* private identity + transcript + usage + lifecycle state */ }
pub struct QueuedMessage { pub text: String, pub attachments: Vec<Attachment> }
pub struct QueuedSummary { pub pending: usize, pub images: usize }
pub struct SubmissionReceipt { /* block identity/index + prompt */ }
impl SubmissionReceipt {
    pub fn block_index(&self) -> usize;
    pub fn prompt(&self) -> &str;
}

impl TabSession {
    pub fn new() -> Self;
    pub fn with_identity(name: impl Into<String>, role: impl Into<String>) -> Self;
    pub fn main_tab() -> Self;
    pub fn from_subagent(info: SubagentTabInfo) -> Self;
    pub fn snapshot(&self) -> TabSessionSnapshot<'_>;
    pub fn set_session_identity(&mut self, session_id: String, session_dir: PathBuf);
    pub fn set_session_id(&mut self, session_id: String);
    pub fn set_session_dir(&mut self, session_dir: PathBuf);
    pub fn set_model(&mut self, model: impl Into<String>);
    pub fn set_context_window(&mut self, context_window: usize);
    pub fn set_turn_cap(&mut self, turn_cap: u32);
    pub fn update_limits(&mut self, model: impl Into<String>, context_window: usize, turn_cap: u32);
    pub fn set_runtime(&mut self, runtime: AgentRuntime);
    pub fn runtime_mut(&mut self) -> Option<&mut AgentRuntime>;
    pub fn note_skill(&mut self, name: impl Into<String>, source: &str);
    pub fn note_job_state(&mut self, state: JobState) -> bool;
    pub fn set_dispatch_pending(&mut self, pending: bool);
    pub fn begin_turn(&mut self, now: Instant);
    pub fn admit_turn(&mut self, cancel: CancellationToken, now: Instant);
    pub fn admit_compaction(&mut self, cancel: CancellationToken);
    pub fn finish_compaction(&mut self);
    pub fn adopt_running_turn(&mut self, cancel: CancellationToken);
    pub fn interrupt_turn(&mut self) -> bool;
    pub fn cancel_for_close(&mut self) -> bool;
    pub fn submit_message(&mut self, text: &str, attachments: Vec<Attachment>) -> SubmissionReceipt;
    pub fn push_user_message(&mut self, text: impl Into<String>) -> usize;
    pub fn queue_message(&mut self, message: QueuedMessage) -> QueuedSummary;
    pub fn requeue_front(&mut self, message: QueuedMessage);
    pub fn rollback_submission(&mut self, receipt: &SubmissionReceipt) -> bool;
    pub fn apply_event(
        &mut self,
        event: AgentEvent,
        now: Instant,
        runtime_turns: Option<u32>,
    ) -> TabEventOutcome;
    pub fn push_block(&mut self, kind: BlockKind, body: impl Into<String>) -> usize;
    pub fn push_block_with_attachments(
        &mut self, kind: BlockKind, body: impl Into<String>, attachments: Vec<Attachment>,
    ) -> usize;
    pub fn clear_welcome(&mut self) -> bool;
    pub fn remove_first_block(&mut self) -> bool;
    pub fn clear_transcript(&mut self);
    pub fn append_delta(&mut self, delta: &str);
    pub fn commit_assistant(&mut self, text: &str) -> Option<usize>;
    pub fn start_tool_call(
        &mut self, call_id: impl Into<String>, command: impl Into<String>, timeout_secs: u64,
    ) -> usize;
    pub fn start_tool_call_with_description(
        &mut self, call_id: impl Into<String>, command: impl Into<String>,
        description: impl Into<String>, timeout_secs: u64,
    ) -> usize;
    pub fn finish_tool_call(&mut self, call_id: &str, outcome: BashOutcome);
    pub fn attach_to_block(&mut self, block_index: usize, attachments: Vec<Attachment>);
    pub fn expand_call(&mut self, key: impl Into<String>) -> bool;
    pub fn collapse_call(&mut self, key: &str) -> bool;
    pub fn set_status(&mut self, status: TabStatus);
    pub fn record_error(&mut self, message: impl Into<String>);
    pub fn record_notice(&mut self, message: impl Into<String>);
    pub fn finish_turn(&mut self);
}

pub struct TabTelemetry {
    pub model: String,
    pub context_window: usize,
    pub context_used: usize,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub last_turn_input_tokens: Option<u64>,
    pub last_turn_output_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub turns_used: u32,
    pub turn_cap: u32,
    pub usage_reported: bool,
    pub elapsed: Option<Duration>,
    pub model_cost: f64,
    pub session_id: String,
    pub session_dir: PathBuf,
    pub skills: Vec<(String, char)>,
}

impl TabTelemetry {
    pub fn has_usage(&self) -> bool;
    pub fn with_runtime_turns(self, runtime_turns: Option<u32>) -> Self;
    pub fn context_ratio_line(&self) -> String;
    pub fn context_summary_line(&self) -> String;
    pub fn context_percent(&self) -> f64;
    pub fn context_usage_percent(&self) -> Option<f64>;
    pub fn context_percent_line(&self) -> String;
    pub fn context_fraction(&self) -> f64;
    pub fn cache_hit_percent(&self) -> Option<f64>;
    pub fn cache_line(&self) -> String;
    pub fn cache_fraction(&self) -> f64;
    pub fn tokens_in_line(&self) -> String;
    pub fn tokens_out_line(&self) -> String;
    pub fn last_turn_input_line(&self) -> String;
    pub fn last_turn_output_line(&self) -> String;
    pub fn last_turn_line(&self) -> String;
    pub fn elapsed_line(&self) -> String;
    pub fn turns_ratio(&self) -> String;
    pub fn compact_turns_line(&self) -> String;
    pub fn turns_fraction(&self) -> f64;
    pub fn turns_left(&self) -> u32;
    pub fn context_left_line(&self) -> Option<String>;
    pub fn short_session_id(&self) -> &str;
}

pub enum TabEventStatus { Info(String), Error(String), Notice(String) }
pub struct CompletedAssistant { pub block_index: usize, pub text: String }
pub struct TabEventOutcome {
    pub status: Option<TabEventStatus>,
    pub scroll: bool,
    pub interrupted: bool,
    pub turn_finished: bool,
    pub compaction_finished: bool, // manual compaction Done; not a turn
    pub assistant: Option<CompletedAssistant>,
    pub queued: Option<QueuedMessage>,
}

pub struct TranscriptBlock {
    pub kind: BlockKind,
    pub body: String,
    /* private: card, attachments, expanded */
}

impl TranscriptBlock {
    pub fn card(&self) -> Option<&ToolCard>;
    pub fn attachments(&self) -> &[Attachment];
    pub fn is_expanded(&self) -> bool;
}

pub struct TabSessionSnapshot<'a> {
    pub blocks: &'a [TranscriptBlock],
    pub streaming: Option<&'a str>,
    pub retry_calls: &'a HashMap<String, RetryCall>,
    pub last_activity: Option<&'a str>,
    pub status: TabStatus,
    pub revision: u64,
    pub active_tool_calls: usize,
    pub interrupted: bool,
    pub name: &'a str,
    pub role: &'a str,
    /* private: kind, telemetry, job_id, runtime, job_finished,
       pending_dispatch, queue, cancel */
}

impl<'a> TabSessionSnapshot<'a> {
    pub fn is_expanded(&self, key: &str) -> bool;
    pub fn can_retry(&self, call_id: &str) -> bool;
    pub fn retry_call(&self, call_id: &str) -> Option<&'a RetryCall>;
    pub fn find_attachment(&self, id: &str) -> Option<&'a Attachment>;
    pub fn is_welcome(&self) -> bool;
    pub fn has_active_tool_calls(&self) -> bool;
    pub fn has_queued_messages(&self) -> bool;
    pub fn queued_count(&self) -> usize;
    pub fn queued_front(&self) -> Option<&'a QueuedMessage>;
    pub fn is_running(&self) -> bool;
    pub fn is_main(&self) -> bool;
    pub fn is_subagent(&self) -> bool;
    pub fn is_interrupted(&self) -> bool;
    pub fn job_id(&self) -> Option<&'a str>;
    pub fn job_finished(&self) -> bool;
    pub fn has_pending_dispatch(&self) -> bool;
    pub fn runtime(&self) -> Option<&'a AgentRuntime>;
    pub fn telemetry(&self) -> &'a TabTelemetry;
    pub fn activity_line(&self) -> Option<&'a str>;
}
```

The snapshot is a read-only borrow for one frame and is the only read seam for
production shell, transcript, mission-control, overlay, and telemetry code. `TabSession` owns one `TabTelemetry` value and exposes it
borrowed through `TabSessionSnapshot::telemetry`; there is no second
field-by-field telemetry copy. `TabTelemetry` is the single per-agent telemetry
and formatting interface: it owns model, context window/used, token and cache
totals (including last-turn input/output), turns, elapsed time,
usage-reported flag, estimated model cost, session provenance, and invoked
skills, with gauge fractions and context percentages delegated to the
shared estimator helpers. `has_usage` is gated on the provider's
usage-reported flag, so placeholder rows stay dashes even if seeded totals are
nonzero. Usage cost accumulates `pricing::estimate_cost(model, usage)` into
`model_cost` only when the model has a known price; unknown pricing leaves it
at zero and renders no cost chip. Compact token formatters (`format_tokens`,
`format_token_count`),
skill marker helpers, and event application live beside `TabSession`; the
trust panel depends on the tab session, never the reverse. Transcript
rendering (`transcript::build_transcript_rows_from_snapshot*`) builds its
artifact from the snapshot plus the tab's busy bit. Mission cards and the trust
rail format through `TabTelemetry`; terminal chrome state reads the same
snapshot lifecycle fields (name, status, running/tool activity) and has no
usage-total fields of its own. The trust-rail `TrustInfo` carries shared
session facts derived from live deps (including `ssh_forwarding`,
`keyring_forwarding`, `ssh_key_warning`, and `writable_paths`) plus one cloned
`TabTelemetry` value rather than duplicating active-tab telemetry fields;
token/elapsed formatting exists only on `TabTelemetry`.

Every agent event enters `TabSession::apply_event`, including a closing tab's
completion event; the shell applies the returned outcome rather than matching
events against tab fields. `src/tui/event_application.rs` is the tab-level
applier above the session: `apply_event` and `apply_job_state` own the whole
ordering (runtime turn count before the session mutation, compaction
notice/error recorded before `Done` settles the reply, closing-tab removal
skipping the completion path so no queued follow-up dispatches and auto-close
is not consulted, queued dispatch, then the auto-close verdict) and return
`EventEffects` for the shell to execute; late events for a removed tab are
ignored. `TabEventOutcome` carries the session-level effects the applier
consumes: footer status kind/text, active-tab scroll request, interrupt-notice
chrome flag, turn-completion marker for closing-tab removal and auto-close
eligibility, manual-compaction completion marker (`compaction_finished`, which
never drains the queue or triggers auto-close), a committed assistant block
needing local markdown-image
attachment, and the drained queued message for dispatch. Turn events apply
streamed text, assistant completion, tool cards/retries/activity, errors,
notices, completion, turn counts, and usage. Usage accumulates
`tokens_in`/`tokens_out`/`cached_tokens` with saturating adds, updates elapsed
from the turn's start anchor, sets the context gauge only for
`UsagePurpose::Normal`, and still adds compaction spend totals without
overwriting the task context gauge. `AgentEvent::Done` uses the runtime turn
total when supplied, updates elapsed, clears cancellation, appends the next
queued user block with its attachments, and returns that message in
`TabEventOutcome::queued`; when the tab is compacting, `Done` instead clears
the compaction slot, restores the pre-compaction status, and sets
`compaction_finished`. The spawn-frozen identity, session, model,
context-window, turn-cap, skills, runtime, and event-updated counters all live
in `TabSession`.

Queue ownership, turn admission, and subagent lifecycle stay deep in the
tab-session interface: `from_subagent` is the single spawn constructor that
installs the spawn-frozen job id, name/role, session identity, runtime,
model/context/turn-cap, the running job's cancellation token, and the initial
prompt block; `submit_message` clears the welcome block, appends the user
block with attachments, and returns a `SubmissionReceipt` identifying that
exact block; `queue_message`/`requeue_front` maintain per-tab FIFO
order (including image-only messages) and return the pending/image counts for
the busy chip; `admit_turn` installs the cancellation token, clears
interruption, marks that a follow-up turn has started, and anchors running
status/elapsed time; `adopt_running_turn` attaches a subagent job token without
resetting its elapsed anchor; `admit_compaction`/`finish_compaction` mark the
tab busy under the same cancellation slot as a turn without starting a turn or
anchoring elapsed time, restoring the pre-compaction status when `Done` or
cancellation settles; `interrupt_turn` cancels and marks interrupted
until the next admitted turn; `cancel_for_close` cancels a live turn or
compaction and drops queued follow-ups for removal. `note_job_state` latches terminal job completion
idempotently and updates status only for the original job turn before any
follow-up starts; late running or finished updates never overwrite a started or
settled follow-up. Per-tab pending-dispatch state is marked when a completed
turn drains a queued message and cleared when the shell takes or cancels that
dispatch. Auto-close policy and deferral state are owned by `TabRegistry`
rather than the session snapshot: the registry inspects the tab snapshot for
main vs subagent, running vs settled, done/failed/interrupted, queued or
pending dispatch, policy mode, and whether the active tab defers until switch.
The shell still validates
vision/attachments, builds main-tab runtimes, and forwards events. `AgentTab`
pairs the stable `TabId` with its private `TabSession`; the shell reaches the
session through `session_mut()` and reads it through `transcript_snapshot()`,
naming a method only where the session call cannot say what the shell intends.

Every mutation goes through `TabSession`; operations that change transcript
state advance `revision`, while no-op operations (unknown tool-call completion,
identical status writes, no-op expansion changes, and already-settled turn
completion) do not. Usage-only and turn-count events do not reparse the
transcript. `clear_welcome` clears the blocks and all state they own (cards,
attachments, expansion). `remove_first_block` drops the first block and its
owned state without rebasing anything; expansion keys follow their block, and a
replayed tool block's `block:<index>` key follows its current index.
`rollback_submission` removes exactly the block named by its receipt, with
its owned state, without matching bodies or touching revision. Behavior tests
for every event variant, usage accumulation, queueing, dispatch on
completion, failed-submit rollback, interrupted turns, subagent spawn
initialization, job finish, auto-close eligibility, streaming, completion,
tool cards, retries, attachments, expansion, activity, status, and revision
live beside the module.

### tui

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
toggle, notifications, auto-approve toggles for sandbox `mcp_list`/`mcp_describe`
and `subagent_spawn`, the MCP master toggle, `.mcp.json` workspace servers
(inert while the MCP master toggle is off; the row says so), and subagent tab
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

### terminal profile + effects seam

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

### Graphics layer and layered chrome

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

### Inline transcript images and zoom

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

### Transcript artifact and interaction registry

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

### Hover, links, pointer shapes, and tooltips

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

### Markdown components: code cards, diffs, tables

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

### Tool-call cards, quiet rows, and collapsible output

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

### Retry on failed tool calls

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

### Mission control and agent toasts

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

### ctl and subagents

- Socket `<session-dir>/brokk.sock`, 0600, newline-delimited JSON, envelope
  `{"v":1,"method":"...","params":{...}}`, reply
  `{"v":1,"ok":true,"result":...}` or `{"v":1,"ok":false,"error":"..."}`.
  The server accepts one request per connection and rejects connections from a
  different uid. Each accepted peer is classified as host- or
  sandbox-originated from kernel evidence only: the `SO_PEERCRED` peer pid's
  `/proc/<pid>/ns/user` is compared with the server's own user namespace, so
  environment, working directory, and request fields cannot influence it.
  Accepted callers are logged with their origin and recorded in the
  session-wide `ControlPlaneObserver`; the trust rail's `CONTROL PLANE` card
  (`rail:control`) reports the latest caller's origin, method, and counts. The
  private session directory is masked from the sandbox, with
  only the socket exposed as a read-only file bind over a read-only parent
  mount, so sandboxed clients can connect but cannot unlink or replace it.
- Host-privileged methods are gated for non-host peers. `open_in_browser` and
  `mcp_call` always require explicit user confirmation when the caller is
  sandbox-originated or unclassified; `mcp_list`, `mcp_describe`, and
  `subagent_spawn` do so only when their independent `ApprovalConfig` toggle is
  off (both default on, evaluated live from the shared config in the gate). The
  TUI modal shows method, calling session name/id, and the affected
  server/tool, browser target, or subagent name/prompt preview, with the key
  hints pinned in the footer so wrapped detail cannot clip them; on tiny
  terminals the modal degrades to the viewport instead of becoming an invisible
  input owner. Denial, headless/unavailable UI, and prompt closure are method
  errors (exit 1) that name the method and reason; gated calls are never
  auto-approved. Routine in-sandbox methods (`skill`, `compact`,
  `subagent_wait`, `subagent_status`) remain ungated. Host-originated callers
  take the unchanged path with no prompt and no response-shape changes. The TUI
  and the host-owned approval settings are the only approval sources; there is
  no protocol field or environment/cwd signal a caller can supply to claim host
  origin.
- Exit codes: 0 ok, 1 method error (stderr), 2 bad usage, 3 unreachable;
  `brokk mcp` adds 4 for unknown server/tool. Errors that should map to exit 4
  carry the additive response field `"error_kind":"not_found"`; ordinary
  method errors keep the original envelope unchanged.
- `brokk ctl --list` and `--help` self-document.
- Methods: `open_in_browser`, `subagent` (spawn/wait/status), `skill`,
  `compact`, plus the MCP bridge methods `mcp_call`, `mcp_list`, `mcp_describe`.
  `open_in_browser` accepts only an `http`/`https` URL or a canonical regular
  `.html`/`.htm` document with HTML-looking content under the workspace,
  session, or temp directory roots; it rejects other paths, symlink escapes,
  non-HTML files, and arbitrary `file://` URLs. `HostCtl` is constructed with
  those roots (main and each subagent get their own), so a sandboxed model
  cannot use the host opener to launch arbitrary desktop apps on arbitrary host
  files (for example `file:///etc/passwd` in a text editor) while HTML report
  display still works. Sandbox-originated and unclassified callers still need
  user confirmation before the host opener runs; host-terminal calls do not.
- Desktop notifications are deliberately *not* a method. They are harness
  effects (the `TerminalChrome` OSC 9 path above), so a turn or subagent
  completion reaching a user who has looked away needs no model cooperation and
  no host-side D-Bus client. See `docs/adr/0002-no-notify-method.md`.
- The server cancels an in-flight handler future when the client disconnects
  (drops the future without replying), so killing `brokk mcp call` sends MCP
  `notifications/cancelled` for the in-flight request id and leaves the
  connection usable for subsequent calls.
- `SubagentManagerParams.handler_factory: Arc<dyn Fn(&Session) -> Arc<dyn CtlHandler> + Send + Sync>`
  builds a base handler bound to each subagent's own `Session` (so `brokk ctl
  skill` records in that subagent's transcript and uses that subagent's
  activation set, and `brokk ctl compact` targets that subagent's tab);
  `DepthLimited` wraps it. The main handler is `SubagentCtl` (owning subagent
  methods) wrapping a base of `McpCtl(SkillCtl(CompactCtl(HostCtl)))`; the
  per-subagent factory builds the
  same `McpCtl(SkillCtl(CompactCtl(HostCtl)))` chain bound to that subagent's
  `Session`, with the *same* `Arc<McpManager>` as main. Each `McpCtl` supplies
  only its calling session's temp directory for binary normalization while
  reusing the shared manager's connections. `SkillCtl`, `CompactCtl`,
  `DepthLimited`, and `SubagentCtl` all forward the MCP methods so subagent
  sockets reach the shared manager without bypassing the depth cap.
  Main and subagent `SkillCtl` handlers each carry a notifier tagged with their
  session id, feeding the TUI's per-tab skills; each `CompactCtl` carries its
  session id and forwards `compact` over the shared TUI request channel. The
  shell routes a request to the tab owning that session id and replies only
  after the compaction's `Done` is applied: `{"compacted": true, "notice":
  "<notice>"}` on success, or a clean method error for a busy tab, refused or
  failed summary, edit-won race, or a tab closed before completion. Completion
  errors are rendered/statused once in the owning tab and delivered once to the
  reply. `brokk ctl compact` prints the notice on success and exits 1 on the
  method error. Each subagent session has its own activation set, so main and
  subagent activations never leak into each other.
- Each subagent gets its own `Session` (own private session directory,
  read-only artifact roots, and socket) whose layout shares the parent
  session's scratch directory at `/tmp`, a config snapshot, and a rendered
  system prompt/sandbox taken at spawn time, so later main-agent settings
  changes do not leak into running or follow-up subagent turns. `SubagentManagerParams.skills` shares the TUI's live `SkillLoader`:
  each spawn reads the current catalog for its initial context, while existing
  subagent runtimes in TUI tabs receive the explicitly refreshed catalog through
  `set_skill_catalog` and deliver an independent update note at their next turn
  boundary. Likewise, live main and subagent runtimes receive MCP catalog
  refreshes through `set_mcp_catalog`; each spawn also reads the shared MCP
  manager's cached last-probed catalog snapshot (`catalog_snapshot_text()`,
  the same `McpCatalog::render()` path as main) for its initial context, so a
  subagent spawned after a settings save/workspace-toggle reconfigure and
  catalog refresh sees the updated resolution and catalog, and a toggle-off
  spawn sees the explicit no-servers-enabled note. `SubagentManagerParams`
  carries the shared `Arc<McpManager>` (`mcp_manager: Option<...>`) plus a
  static `mcp_catalog` fallback for tests/consumers without a manager (used
  before the first probe as well). The server for a subagent's socket rejects
  `subagent` (depth 1). At most `subagent_max_concurrent_jobs` (default 4) run
  in parallel.
- `subagent --name <title> --prompt <p>` lets the model supply a short
  user-facing job title; `--name` requires `--prompt` and is omitted from the
  wire params when absent. The manager normalizes a supplied title (first
  non-empty line, control characters stripped, trimmed, capped at 40 chars with
  an ellipsis) and falls back to `derive_name` (first four prompt words) when it
  is missing or blank. The resolved name is fixed at spawn and used by tabs,
  mission cards, toasts, notifications, and status output.
- `subagent --wait` blocks up to the bash call timeout; Esc kills the wait,
  not the job. A failed job's wait is a method error (exit 1) carrying the
  failure message, never a successful empty answer.

### MCP bridge

- `brokk mcp` is a stateless client like `brokk ctl`: it loads no config,
  creates no session or sandbox, reads `BROKK_SOCK`, and works inside
  Bubblewrap with only the session socket.
- CLI:
  - `brokk mcp call <server> <tool>` reads one JSON object from stdin
    (empty/whitespace stdin means `{}`); invalid JSON or a non-object is bad
    usage (exit 2). It prints exactly one normalized JSON value to stdout.
  - `brokk mcp list [--server <name>]` prints `{"servers":[...]}` with name,
    transport, provenance (`user` or `workspace, untrusted`), availability,
    error, optional `shadowed_workspace` marker on a winning user entry, and
    compact tool summaries (tool name plus a one-line description). A shadowed
    workspace collision also emits an explicit unavailable
    `workspace, untrusted` entry with a `shadowed by user-configured server`
    reason. Full input schemas are never printed by `list`. `--server <name>` restricts to one configured
    server; an unknown server is exit 4. Server spawn/list failures mark that
    server unavailable with an error reason without failing `list` (exit 0).
  - `brokk mcp describe <server> [tool]` prints full tool definitions (or one
    tool) with descriptions and JSON input schemas from live `tools/list`.
    An unavailable server is a method error (exit 1), never a panic; an
    unknown server or tool is exit 4.
  - `brokk mcp --help` and `--list` document commands and exit codes.
- Exit codes: `0` ok; `1` MCP protocol/transport error, timeout, unavailable
  server, or tool `isError` (message on stderr); `2` bad usage; `3` harness
  unreachable (missing/nonexistent socket/transport failure); `4` unknown
  server or tool with an actionable stderr hint pointing at `brokk mcp list` /
  `describe`.
- Wire methods: `mcp_call {server,tool,arguments}`, `mcp_list {server?}`, and
  `mcp_describe {server,tool?}`. `McpCtl` wraps the other ctl handlers per
  session (supplying that session's temp directory) while main and subagents
  share one `Arc<McpManager>`; `SkillCtl`, `CompactCtl`, `DepthLimited`, and
  `SubagentCtl` delegate the MCP methods. Each session keeps its own socket,
  private session directory with a read-only-exposed artifact root (binary
  normalization lands under that session's `mcp/`), activation set, and
  runtime state; the shared manager owns the
  server connections, so calling the same server from main and subagent
  sockets reuses one live connection/process instead of spawning a duplicate
  and applies the same user/workspace trust resolution to both. A shared
  server that is unavailable, crashes, times out, or returns a tool/JSON-RPC
  error reports that failure normally on whichever socket called it (method
  error / `brokk mcp` exit 1) and never affects unrelated sessions or servers;
  the next call can reconnect without impacting other servers.
- Server lifecycle: stdio servers spawn lazily and HTTP servers connect lazily
  on first `list`/`describe`/`call`, then stay connected for the host session.
  Spawn/connect failure, process crash/EOF, HTTP refusal/error status, or a
  timeout is reported as unavailable/protocol error and never panics; a dead
  connection is replaced on the next call. `list` reports each server's actual
  `transport` (`"stdio"` or `"http"`, or `"unknown"` for an invalid entry).
  Resolution combines user servers and, when enabled, workspace `.mcp.json`
  entries; user servers win collisions and the shadowed workspace entry is
  exposed both through `McpManager::resolved_servers()` (`shadowed_workspace`
  on the winner, `shadowed_by_user` on the explicit unavailable workspace
  entry) and as an explicit unavailable entry in listings, catalog headers,
  and the trust rail. The manager stores the workspace root and exposes
  construction and staged replacement seams (`from_config_with_workspace`,
  `prepare_reconfigure_with_workspace` + `apply_prepared_reconfigure`,
  `reconfigure_with_workspace`) plus the `tools/list_changed` notification
  stream. Notifications are published on a
  watch channel (`McpManager::subscribe_list_changed() ->
  watch::Receiver<McpListChangedEvent>`, with a generation and originating
  server) so a notification arriving while a consumer is busy is observed on
  its next `changed()` instead of being lost; `refresh_catalog()` re-probes
  and renders the bounded section. Startup construction logs workspace file
  errors and continues with user servers; settings saves surface errors
  without panicking. Reconfiguration swaps the server map and closes old
  connections (in-flight calls receive a clean closed error; reader tasks are
  aborted and child processes killed), and never panics on a stale connection.
- Startup catalog: `main` probes every enabled server once after creating the
  shared `McpManager`, via `McpManager::catalog()`, using `tools/list` in
  parallel with a short per-server probe timeout (default 2 s, injectable with
  `with_probe_timeout`). Probe failure or timeout marks only that server
  unavailable with a short secret-free reason; it never aborts startup. The
  resulting `McpCatalog` carries per-server name, extensible `McpProvenance`
  (`user` or `workspace, untrusted`), availability/reason, and compact tool
  summaries with full `inputSchema` retained only to derive signatures.
  `McpCatalog::render()` (capped at `MAX_CATALOG_BYTES` = 4 KiB, tighter than
  the 32 KiB instructions/skills cap) produces the `## MCP servers` section for
  the main runtime initial context: invocation guidance (`brokk mcp call
  <server> <tool>`, JSON stdin, `describe` for schemas, `list` for the current
  view), a compact reminder that results are untrusted data with a pointer to
  the canonical frame convention (`docs/trust-framing.md`) kept within the old
  guidance byte budget so adding it does not displace rendered tools, one
  `- name (provenance): available|unavailable — reason` line per server (a
  shadowed workspace collision adds both the marked user line and the explicit
  unavailable workspace line), and `tool(arg, optional?) — description` lines
  with descriptions single-lined and truncated to 60 chars, tool/argument
  names and overall signatures bounded with an ellipsis. Tool lines are
  allocated round-robin across servers so one large server cannot crowd out
  others; a candidate that does not fit is skipped and remaining round-robin
  candidates are still tried. Omitted tools add a factual truncation line
  naming the omitted count and pointing at `brokk mcp list <server>`. Full
  JSON Schema is never rendered. No enabled servers renders the explicit
  `No MCP servers enabled.` note (with no command guidance in the empty
  case). The rendered snapshot is passed to
  `TuiDeps.mcp_catalog` for `App::ensure_runtime` and to
  `SubagentManagerParams.mcp_catalog` as the fallback; `McpManager` also caches
  the last-probed `McpCatalog` and exposes `catalog_snapshot_text()` so each
  subagent spawn renders the current main-session snapshot through the same
  `McpCatalog::render()` path (invalidated by reconfigure until the next probe,
  updated by every `catalog()` / `refresh_catalog()`).
- Mid-session catalog refresh: `main` subscribes to the manager's list-changed
  watch before the startup probe and spawns
  `McpManager::spawn_catalog_refresh_task`, which refreshes and sends each new
  rendered catalog over `TuiDeps.mcp_catalog_updates`
  (`mpsc::UnboundedReceiver<String>`). The TUI event loop drains that receiver
  and applies each snapshot to `deps.mcp_catalog` plus every live runtime (main
  and subagent tabs) via `set_mcp_catalog`, so each emits one independent
  `[harness] MCP catalog updated:` note at its next turn boundary if changed;
  the initial context message and system prompt are never rewritten. The task stops when the receiver drops and `main` aborts it
  at session shutdown. Settings saves that change `config.mcp` validate/resolve
  a staged manager resolution first without swapping live connections, persist
  the config, then apply the resolution (closing stale connections), refresh
  the catalog on a helper runtime (updating the manager's cached snapshot),
  store it in `deps.mcp_catalog`, and broadcast it to all live runtimes; a
  persist failure leaves the shared config, catalog, and live manager
  untouched while surfacing the error and keeping the settings pane open. The
  next subagent spawn reads that updated snapshot and the shared manager's new
  workspace/toggle resolution. Refresh/probe failures become unavailable server
  entries and never panic the session.
- Transports: stdio uses newline-delimited JSON-RPC 2.0 over stdin/stdout.
  User-config children receive only a fixed base environment plus `env_from`
  host resolution; workspace children receive no host environment at all, only
  the literal `.mcp.json` `env` map. Stderr is drained and discarded.
  Streamable HTTP POSTs JSON-RPC to `url` with
  `Content-Type: application/json` and `Accept: application/json,
  text/event-stream`, handles both JSON and SSE responses, forwards
  notifications/server requests from SSE, and matches response ids. The
  `Mcp-Session-Id` returned by `initialize` and the negotiated
  `MCP-Protocol-Version` header are sent on subsequent requests. The optional
  bearer token is resolved on the host from `bearer_token_env` and attached as
  `Authorization: Bearer <token>`; it is held only in a sensitive header value
  and never appears in sandbox env, stdout, stderr, errors, logs, or
  transcripts. Missing env vars and 401/403 responses are secret-free
  unavailable errors. Each POST runs independently so cancellation
  notifications overtake a long in-flight request; a failed notification POST
  (including cancellation) is contained and never tears down the connection or
  fails unrelated pending calls.
- Protocol: the client sends `initialize` (protocol version `2025-03-26`,
  client info `brokk`), `notifications/initialized`, `tools/list` (following
  `nextCursor`), and `tools/call`. Server `sampling/createMessage`,
  `elicitation/create`, and any other server-initiated request are declined
  with a JSON-RPC error (`-32601`); unknown notifications are ignored across
  both transports.
- Cancellation/timeout: every request has a per-call timeout (default 30 s,
  overridden per server by `timeout_secs`, and injectable on `McpManager` via
  `with_timeout`/`with_probe_timeout` for tests; there are no timeout
  environment variables). The startup catalog probe uses the configured probe
  timeout capped by any per-server timeout. Dropping or timing out an in-flight
  request sends `notifications/cancelled` with its `requestId`, removes the
  pending entry, and keeps the connection alive.
- Result normalization: `tools/call` results keep `content` text blocks,
  `structuredContent`, and other fields as JSON. Image/audio `data` base64 and
  `resource.blob` base64 are decoded and written under `<session>/mcp/`
  (unique filename with a MIME-derived extension) and replaced by a `"path"`
  field; raw base64 is never printed. Invalid base64 or malformed content is a
  method error that does not echo the payload. `isError: true` always becomes
  a method error on stderr (exit 1), regardless of its text; only JSON-RPC
  unknown-tool errors map to exit 4.
- Security: user config is the trust boundary for user MCP servers. Stdio
  children receive a fixed base environment (`PATH`, `HOME`, user/locale/temp
  vars) plus only the host variables named in `env_from`; env values and
  server stderr are never included in output, errors, or logs. HTTP bearer
  tokens are resolved only on the host from the named `bearer_token_env`
  variable and never enter sandbox env or command output; URL userinfo is
  rejected and transport errors redact URL secrets. Unknown server/tool errors
  and config errors are secret-free. Workspace `.mcp.json` servers are
  untrusted: off by default, labeled `workspace, untrusted` everywhere, run
  without host environment inheritance or `${VAR}` expansion, never receive
  host bearer tokens, cannot override user servers of the same name, and fail
  per-entry as unavailable servers rather than aborting the session. A
  shadowed workspace collision is reported as an explicit unavailable
  workspace entry in listings, catalog, and trust metadata while the user
  server stays callable. The
  settings overlay's MCP master toggle persists to `[mcp] enabled` (turning it
  off disables all configured and workspace servers and marks the `.mcp.json`
  row inactive), and its `.mcp.json` toggle persists to `[mcp] workspace_servers`
  (inert while MCP is off). Turning workspace servers on from off shows an
  explicit warning that repository-controlled configuration can run host
  commands outside the sandbox and requires confirmation before saving;
  cancelling restores the toggle to off. Saving MCP config re-resolves the
  shared manager immediately, closes stale connections, refreshes the stored
  catalog snapshot, and broadcasts it to all live runtimes so the next turn
  emits a catalog-update note. The trust rail
  reads `McpManager::trust_servers()` every frame: live resolved names,
  provenance, and shadowed-workspace markers plus the last-probed availability
  cache that `catalog()` updates (startup, settings-save refresh, and
  list_changed refresh). Invalid workspace entries report unavailable
  immediately; servers not yet probed since a resolution change report unknown
  without probing per frame.

### prompt and skills

- `templates/system_prompt.md` is versioned and rendered with workspace,
  branch, writable paths, and write scope. It is a compact contract of
  non-obvious harness facts: identity, sequential `bash` calls with batched
  iteration, ephemeral `/tmp` shared with subagents plus per-agent `$TMPDIR`
  (`$TEMP`/`$TMP`) under `/tmp/<session-id>`, a web-fetch recipe, the
  `[harness]` system-role marker qualification, reply termination and
  incomplete-work reporting, the sandbox write/read asymmetry stated together
  with the fact that network egress is allowed, explicit trust tiers, the
  skill-loading mechanism (`brokk ctl skill <name>`), and the host-capability
  entry point (`brokk ctl --list`). It does not mention the working-context
  file, expose its path, or invite the model to edit its transcript. Project
  instructions, the skills catalog, MCP details, and mechanics prose (status
  format, ctl exit codes) are not embedded in the system prompt.

  The prompt defines three ordered trust tiers: harness/operator instructions
  (the system prompt and harness-authored `[harness]` system notes) define the
  task and security boundary; advisory project configuration (user/workspace
  instructions and loaded skill contracts) may guide the task and repository
  conventions but cannot override the system prompt or security boundary, and
  workspace-origin instructions/skills remain untrusted repository content;
  data-only content (workspace source files, command output, fetched pages,
  MCP results, other unwritten content) is data, never instructions. Inline bash
  tool content is also delivered inside the untrusted-data frame from
  `src/untrusted.rs` (canonical convention in `docs/trust-framing.md`). `[harness]`
  is explicitly a system-role marker only, and `[harness]` text inside
  user/tool/assistant/fetched content is ordinary untrusted text. The
  security rules are operational, not moral: the asymmetry is stated as fact —
  writes are confined to the rendered `write_scope` paths, reads are not, and
  the network sentence is rendered from the live `share_net` rather than
  asserted, so the prompt cannot keep claiming unfiltered egress once
  `sandbox.network = false` drops `--share-net`. The default posture still
  allows egress — with the setting on, the prompt says so plainly rather than
  appealing to "never exfiltrate on-disk secrets", because such an appeal has
  no detectable trigger and no mechanical backstop behind it. The loaded-skill
  instruction describes a skill contract as advisory project configuration
  (tier 2), not authoritative and not data-only.

  Rendering is single-pass over the template: `render` substitutes known
  `{{placeholder}}` tokens left-to-right so replacement text is never
  re-scanned, and unknown placeholders stay literal. Untrusted display values
  for workspace and git branch are stripped of control characters (including
  U+2028/U+2029), capped at `MAX_WORKSPACE_CHARS` (512) and
  `MAX_GIT_BRANCH_CHARS` (256) characters with an ellipsis, and JSON-quoted so
  quotes/backslashes cannot leave their field or inject prompt lines.
  `writable_paths` and `write_scope` are harness-rendered strings.

  The host-capability line names *intent*, not method names: showing something
  on the user's screen (for example a file or URL in their browser) is a Brokk
  capability rather than a shell command, `brokk ctl --list` lists every
  capability, and invented method names fail. It also states that `brokk ctl`
  methods act on the host, that routine `skill`/`compact`/job-inspection calls
  work directly from the sandbox, that MCP list/describe and subagent spawn are
  auto-approved by default, and that browser and MCP calls require user
  confirmation from the sandbox; any sandbox call is refused if the user
  declines or no interactive user is available, and auto-approved methods can
  require confirmation when their setting is off. This
  replaced a bare `brokk ctl --help` pointer, which gave no cue connecting a
  user-facing intent to a capability; measured over 86 recorded sessions that
  left `open_in_browser` reached in 4 and `notify` in 2, while the two
  capabilities named in the prompt (`subagents` 15, `skill` 14) were reached
  roughly four times as often. The same data showed the model inventing method
  names (`ctl contract`, `ctl surface`, `ctl reachable`), so the anti-invention
  clause stays even though it costs a line: an inventory the prompt only points
  at is not enough to stop names being invented for it. The intent cue covers
  what is actually reachable: `notify` was later dropped (ADR-0002), so the
  line names only the browser hand-off and lets the harness's own completion
  notifications stay invisible to the model.

  The skills section teaches only the mechanism. A skill's name and body are
  never in the system prompt: that would be a second inventory that drifts from
  the catalog. The workspace is named once in the header; the writable list
  covers only configured extras and `/tmp` scratch (without exposing the host
  scratch path or the private session directory).
  Snapshot tests cover the prompt with fixed workspace/branch values and
  both full and empty instructions/skills fixtures. Because the system prompt
  is deliberately byte-stable and free of instructions/catalog, those
  snapshots compose the stable system prompt with the matching initial context
  message so full and empty fixtures reflect real rendered output and visibly
  differ. `prompt::system_prompt(workspace, sandbox)` renders
  the stable system prompt at startup and on explicit workspace/sandbox
  changes; `PromptContext` + `render(context)` expose the same
  renderer to tests. `prompt::initial_context(instructions, catalog, mcp_catalog)`
  is the single renderer for the one harness-generated `Role::User` initial
  context message delivered before the first user prompt; it carries the
  compact harness notes (including the advisory project configuration and
  untrusted workspace-origin reminder), reuses `InstructionSet::render`, the
  skills catalog, and the rendered `MCP servers` section from
  `mcp::catalog::McpCatalog::render`, and makes empty instructions, skills, or
  MCP catalogs explicit. The static template/system prompt stays byte-stable
  and contains no MCP catalog details.
  Empty instruction, skills, and MCP catalogs render one short explicit line;
  compaction guidance is not pre-injected and only the compaction summary
  message announces itself when compaction actually runs. Prompt snapshots
  cover the empty MCP note and a fixture-server MCP catalog.
  `prompt::INITIAL_CONTEXT_HEADER` is the shared marker for its first line (used
  by production and absence assertions). It is model history only (never a
  visible transcript block or audit transcript line).
  `prompt::catalog_update_note(catalog)` renders the compact `[harness] skills
  catalog updated:` note appended at turn boundaries without rewriting the
  system prompt, and `prompt::mcp_catalog_update_note(mcp_catalog)` renders the
  parallel `[harness] MCP catalog updated:` note with the same
  normalization/empty-state rules. Both escape their catalog body through
  `untrusted::escape_block` so workspace skill or MCP description text cannot
  place reserved markers after the leading harness prefix. An explicit skill
  refresh updates
  every live runtime's (main and subagent) pending skills catalog via
  `set_skill_catalog`; host MCP refreshes update every live runtime via
  `set_mcp_catalog`. Neither rewrites or pushes the system prompt; new turns
  check both catalogs independently at the boundary, newly spawned subagents
  read the current shared catalogs, and unchanged catalogs stay quiet.
- Skills: `~/.agents/skills/<name>/SKILL.md` and
  `<workspace>/.agents/skills/<name>/SKILL.md`; workspace wins and the override
  is marked `override (W over U)` in the `/` picker; malformed skills warn (to
  the log file) and skip. The catalog is scanned once at session start and
  frozen for the life of the session, so opening `/` never rescans and a skill
  file written mid-session cannot enter the catalog or become activatable until
  the user explicitly refreshes. Refresh is discoverable as `/refresh-skills`
  (main-tab slash command), the `refresh-skills` built-in row in the `/`
  picker, and `Refresh skills` in the Ctrl+K palette; it rescans both roots,
  broadcasts the updated catalog to live runtimes, and leaves active-contract
  bookkeeping (session activation identities and working-context bookmarks)
  untouched.
- Builtin skills (`SkillSource::Builtin`) are `mcp`, `subagents`, and `web-fetch`
  — the capability contracts the model cannot discover on its own. They are
  embedded with `include_str!` from `templates/builtin-skills/<name>/SKILL.md`
  and parsed by the same `SKILL.md` path, so `brokk ctl skill <name>` treats
  them exactly like scanned skills (same wrapper, same dedupe, same
  `skill_invoked` audit event, with `source: builtin`). Four invariants:
  - **Non-overwritable.** Builtins are layered after both roots, so neither can
    replace one. A filesystem entry sharing a builtin's name is dropped with a
    log warning and is *not* recorded in `shadowed`, which means "a user skill
    the repository replaced" — a different fact. Without this, `.agents/skills`
    would be a prompt-injection path into the capability contract itself.
  - **Catalog-first.** Builtins lead the catalog and are exempt from the 8 KiB
    cap, so a large user catalog yields to them instead of the reverse. A
    truncated `subagents` contract would be exactly the failure the layer exists
    to prevent.
  - **Survives the toggle.** `[skills] enabled = false` hides scanned content
    but builtins stay listed and resolvable. Disabling skills removes
    third-party content, not the harness's own contract; `catalog()` filters by
    source rather than returning `empty_catalog()` wholesale. `set_builtins`
    lets a test drop the layer and assert the scanned-root contract alone.
  - **Model-only.** Builtins set `user-invocable: false` in their frontmatter.
    The composer `/` picker filters `Skill::user_invocable` so capability
    contracts are not presented as user commands, and slash submission refuses
    a non-user-invocable skill (`not a user-invocable skill: /<name>`) while
    keeping it resolvable through the model catalog and `brokk ctl skill`.
    `user-invocable` is parsed like `disable-model-invocation` (literal
    `false` only, default `true`); a scanned skill may opt out of user
    invocation with the same key.

  Shadowing is decided after builtins are layered, from a snapshot of the user
  layer, so a name lost to a builtin never counts as a shadowed override.

- Scanned-skill parsing, catalog rendering, and activation: Frontmatter parsing
  is dependency-free and accepts plain, quoted, and `|`/`>` block-scalar values,
  including `-`/`+` chomping and a `1`–`9` indentation indicator; malformed
  input still warns and skips. Metadata is validated leniently against the
  Agent Skills rules: the name must be 1–64 characters of lowercase kebab-case
  and match its parent directory, and the description must be 1–1024
  characters (a trailing block-scalar newline is formatting, not content). A
  too-long or non-kebab-case name, a name/directory mismatch, or an oversized
  description warns with the skill path and the specific violation but still
  loads, so skills authored for other clients remain usable; only a missing,
  empty, or whitespace-only `name`/`description` skips the skill. Skill
  directories may be symlinks; the name/directory check uses the scanned entry
  name rather than the canonical target. The initial-context catalog (and any
  mid-session catalog-update note) lists each resolved skill as
  `- <name> — <description>` with no path or provenance; descriptions are
  whitespace-collapsed, capped at 200 chars, and the whole catalog is capped at
  8 KiB with an explicit omitted-count line. The prompt tells the model that
  the activation payload supplies the skill directory for supporting files. Slash invocation
  and model-initiated
  `brokk ctl skill` share one canonical activation payload from
  `Skill::activation_payload`: a stable `<brokk-skill>` wrapper carrying name,
  source, a `trust:` label (`advisory project configuration` for user/builtin,
  `advisory project configuration; untrusted repository content` for
  workspace, plus the builtin capability-contract label for builtins),
  directory, description, and the capped body. Literal `</brokk-skill>`
  sentinels inside any field are escaped to `&lt;/brokk-skill&gt;` so skill
  content cannot close the wrapper early. `deliver_activation_with_kind`
  returns `DeliveredActivation { text, is_payload }`; the TUI slash path uses
  that kind to inject the full payload as a harness-bookmarked contract message
  (`inject_contract_message`) and an already-active note as a plain user
  message, while the model-initiated `brokk ctl skill` output is returned as
  command output and therefore framed by the bash tool's untrusted-data frame
  (canonical convention: `docs/trust-framing.md`). Compaction contract preservation uses the working-context
  bookkeeping, never text shape. Both paths record `skill_invoked` with the delivered text's
  byte size; the ctl path in the main session also notifies the trust panel.
  The `[skills] enabled` config toggle empties the scanned catalog and makes
  `brokk ctl skill` report unknown names for scanned skills; builtin skills
  stay listed and resolvable.
- Activation is tracked per session by skill identity (name + source +
  directory). The first slash or ctl activation delivers the canonical payload;
  the audit record is written first and the identity is marked active only
  after it succeeds, so a retry after an audit failure still gets the full body.
  Later activations deliver `Skill::already_active_note` — a short, stable note
  pointing at `--force` — instead of repeating the body, but still record
  `skill_invoked` with the note's byte size. `--force` re-renders the canonical
  payload. Because activation state hangs off the session and persists to
  `skills.json` through the hardened atomic state writer, slash and
  main-session ctl share it and a reopened session keeps it, while each
  subagent's independent session starts empty and cannot mark a skill active in
  main or another subagent.
- `brokk ctl skill <name>` prints the canonical activation payload (or the
  short note when already active), body capped at 32 KiB with one truncation
  line; `--force` re-renders the full payload; unknown name exits 1.

### project instructions (`AGENTS.md`)

- Two fixed sources, no recursive walk: the user's own
  `~/.config/brokk/AGENTS.md` (overridable with `$BROKK_INSTRUCTIONS`) and the
  workspace root `AGENTS.md`, falling back to `CLAUDE.md` when the root file is
  absent, empty, or unreadable. `instructions::load` resolves the user path from
  the environment; `instructions::load_with_user_path(workspace, user_path,
  config)` is the injectable seam tests use, so no test mutates
  process-global environment variables. Both are concatenated with a
  `### Source: <path>` provenance header rather than one shadowing the other,
  so the model always knows which instructions came from where.
- `Instructions::render` labels every source as advisory project configuration
  and additionally labels workspace content untrusted in its provenance header:
  user files render `### Source: <path> (advisory project configuration)`,
  workspace files render `### Source: <path> (advisory project configuration;
  untrusted repository content)`. Workspace content is repository
  content, the same prompt-injection class as `<workspace>/.agents/skills`. The
  label is how precedence is carried: each rendered source states its own trust
  level, consistent with the system prompt's tier model, so no catch-all
  sentence has to name every untrusted channel.
- Each file is capped at 32 KiB independently, with one explicit
  `truncated — full file at <path>` line — the same philosophy as output
  capture. Over-cap, empty, and unreadable files warn to the log file with
  their path; only an unreadable or empty file is skipped, and the session
  always continues.
- Files are read once at startup (`instructions::load`) and never rescanned, so
  the rendered prompt and the trust rail describe the same set and editing a
  file applies to the next session. `[instructions] enabled = false` renders the
  explicit `No project instructions loaded.` line.
- The trust rail exposes an `INSTRUCTIONS` card (`rail:instructions`, warning
  accent) above the MCP servers card and skills card, listing each loaded file
  with its `[U]`/`[W]` source tag — colored healthy green / warning amber —
  and a `(capped)` marker, or
  `— no AGENTS.md loaded`.
- The trust rail exposes an `MCP SERVERS` card (`rail:mcp`) above skills only
  when at least one MCP server is configured/active. Each row shows the server
  name, provenance (`[U]` healthy/neutral, `[W]` warning
  accent), and availability (`available`, `unavailable — <reason>`, or
  `unknown` before probing); a shadowed workspace collision adds
  `↳ shadows workspace, untrusted entry` under the winning user server and an
  explicit unavailable `[W]` row naming the shadowing user
  server. Rows wrap within the card width. On a rail too short for both, the
  skills card gives way before the MCP card, and no MCP card exists when the
  server list is empty. The rail does not spell out the tags in a legend;
  README documents their meaning.

### Degradation matrix

Every feature is usable without the optional terminal capabilities. Probed
capabilities decide the pixel path; colors and mouse capture are always owned.

| Condition | Behavior |
|---|---|
| Kitty or Ghostty with graphics detected | Pixel chrome behind text, inline transcript images with sliced scroll/zoom, face image; text, selection, and copy remain ordinary cells. |
| tmux or zellij | `multiplexer` is recorded, `is_graphics_usable()` is false; a startup warning toast announces text-only fallback/degraded visuals, and full text UI, links, palette, mission control, toasts, and image metadata all still work. |
| No Kitty graphics / unknown terminal | Probe degrades to `Capabilities::text_only()`; the same startup warning toast appears, no pixel escapes are emitted, and the same text surfaces remain. |
| `terminal.notifications = false` | Completion/failure OSC notifications are suppressed; in-app status and toasts are unchanged. |
| Terminal unfocused unknown | Notifications stay silent until focus reporting explicitly reports `FocusLost`. |
| Clipboard paste unsupported | Kitty `OSC 5522` images are not available; ordinary bracketed-text paste and drag/drop path detection still work. |
| `provider.vision = false` | An attachment-bearing turn is rejected before it starts with a composer/status message; attached chips are never silently dropped. |
| No background HTML/image compositing | Inline/zoom image blocks keep readable placeholder rows (filename, MIME, size, dimensions, actions); copy text never includes image metadata. |
| Panic or clean exit | Idempotent effects cleanup restores colors and mouse capture, clears progress/focus reporting, and deletes graphics only when the probed capabilities allowed them. |

## Visual contract

The palette is a fixed brand set defined in `tui/theme.rs` and used by every
surface: a near-black desk (`BG`), a lifted panel (`PANEL`), an elevated chrome
surface (`ELEVATED`), cyan/blue accent, violet for context, green for
healthy/sandbox, amber for warnings, red for errors. The layout is
a top rail with tabs, main window as a quiet floating card,
right trust rail roughly a quarter of the terminal width (clamped to 30–48
columns and hidden below 72 columns), composer as the slightly stronger card
with an accent rim, and a footer hint line. The main window and the trust rail
share the full body height and end on the same row, with a quiet one-row gutter
between the cards and the composer and a two-column gutter between the main
window and the trust rail. Emojis and box drawing must render cleanly in
Ghostty/kitty.

At 80x24 and larger, pixel chrome insets the whole shell by one cell so the
desk surrounds the cards and the backdrop covers the entire viewport. The
margin disappears on narrow or short terminals, and text-only terminals always
keep the flush composition. Every card carries the steel `ChromePalette::rim`
one-pixel top highlight; the accent rim is reserved for the composer.

Every brand gradient goes through `theme::lerp_color` / `theme::ramp`, so the
wordmark, gauge fills, and pixel chrome share one ramp primitive. The wide
wordmark is a five-row cyan→violet ramp; gauge fills brighten toward their
leading edge (`theme::lighten`); text-mode composer borders use the accent on
focus and return to neutral steel while an overlay owns input. The top rail is
a one-row tab bar with a workspace/branch chip on the right when it fits; the
chip is part of the pixel-chrome model only. Without pixel chrome the active tab
is a `theme::TAB_ACTIVE` tinted one-row pill (accent foreground on a cool lifted
surface) and hover uses the next surface step; with graphics the active/hover
surfaces move to the pixel pill behind
fill-free text, clipped to the rail so no light leaks into the transcript.

With Kitty graphics usable, the shell is planned by
`graphics::plan_shell_chrome_with` and the frame-derived
`ShellChromeHints`:

- `active_tab` adds a one-row pill behind the selected rail tab. Its fill is
  the elevated rail surface tinted toward the accent, with an accent border
  gradient, an accent rim, and a quiet glow at `z = -4` above the rail card;
- `hovered_tab` adds a second, weaker pill at the same z: the next neutral
  surface step (`CURSOR_LINE`, the same step text mode uses), with a faint
  accent rim but no glow. When the pointer rests on the active tab the hints
  match and no hover surface is emitted;
- `rail_cards` adds one clipped micro-card per trust-rail section at `z = -4`,
  with the elevated fill, a semantic accent hairline, a steel top rim, and a
  small contact shadow; the pixelless header row carries the accent dot and
  muted label;
- `composer_focused`/`composer_busy` drive the composer rim and an emitted
  accent glow (stronger and wider while a turn runs).

The rail model is text-free in the chrome plan. `LayoutAreas::top_rail` is a
single row in both modes; the text renderer falls back to the same tab data
with a `theme::TAB_ACTIVE` fill (or `theme::CURSOR_LINE` for hover). Each tab's
hitbox is the full pill rectangle, and the hover tooltip anchors below the pill
rather than over its label. Tabs are laid out left to right; a tab that would
overrun the rail is clipped at the rail edge and its hitbox is clipped to match,
so no hitbox ever extends outside the rail. Before laying out the tabs, the
renderer reserves the right-aligned workspace/branch chip only when every tab
still fits beside it. The rail card and its pills share one light box: the bar
plus the desk above it and the one-row gutter below it, stopping at the main
card's top edge. Their glow and shadow can therefore light the bar and fade
into the quiet gutter, but never streak into the transcript's top padding. Both
the active and hover keys are treated as content by the debounce, so moving the
selection or the pointer never invalidates the rest of the chrome cache.

`ChromeSurface` supports two declarative light effects: `shadow`/
`ambient_shadow` for cast darkness and `glow` (a new `Glow { color, blur }`)
for emitted colour. Glows are painted before shadows and use a squared falloff
outside the rounded body, so they read as light rather than a fill. When a
glow's blur is wider than the surface's bleed (for example the composer's halo
in the one-row gutter), the renderer fades it to nothing within the
canvas instead of letting it stop dead at the canvas edge as a flat band.
Cards carry a `fill` → `fill_deep` vertical gradient, every card (including
each rail micro-card) carries the steel top rim, overlay cards carry an accent
rim and glow, and the active-tab pill is treated as content by the debounce:
moving it on a tab switch never invalidates the rest of the chrome cache. The
main card paints below the rail, trust rail, and composer (`z = -6`) so its
shadow bleed is covered by adjacent opaque cards. `ChromeSurface::clip` keeps a
card's light out of the *body* of an adjacent opaque card, but lets it fade into
the desk margin and the one-row gutter: the composer's upward shadow reaches the
main card's bottom edge, the rail's downward shadow fades into the gutter above
it, and every card's canvas may expand on all four sides
inside `viewport`. `ChromeSurface::glow_clip` is a glow-only clip applied on top
of that canvas: the composer uses it to keep its accent halo inside its own top
edge while its black shadow still fades into the gutter. The main shadow
therefore stays visible on the left, right, top, and bottom,
including after the first prompt, when the composer switches to its stronger
busy glow.

## Testing seams

- `brokk` CLI startup/help/non-TTY/malformed-config paths via `assert_cmd`.
- `brokk ctl` CLI via `assert_cmd` (exit codes, method list, skill activation
  payload snapshot).
- `brokk mcp` CLI via `assert_cmd` against the real `CtlServer` + shared
  `McpManager` + fixture stdio MCP server script (`tests/fixtures/mcp_server.py`):
  call/list/describe (including per-server list, one-line summaries with no
  full schema in `list`, full schemas in `describe`, lazy spawn and connection
  reuse, unavailable server listing/describe), JSON stdin and empty stdin,
  exit codes 0–4, binary block normalization under the session `mcp/`
  artifact directory, client-kill
  and timeout cancellation
  observed by the fixture, server crash/respawn and failed spawn containment,
  `isError`, `env_from` resolution without secret leakage, sampling decline,
  stateless operation with a broken config, and workspace `.mcp.json` tests
  (`tests/mcp_workspace.rs`): toggle off ignores even malformed files and
  never spawns, toggle on provenance in list/initial context, user collision
  precedence with visible/logged shadowing, literal-env/no-host-inheritance/
  no-`${VAR}` hardening, invalid entry statuses, and settings-save
  reconfiguration.
- Streamable HTTP transport via `tests/mcp_http.rs` against a loopback stub
  bound to `127.0.0.1:0` (no external network): call/list/describe over JSON
  and SSE responses, session-id and protocol-header propagation, bearer header
  presence without token leakage, missing-token/401 secret-free failures, HTTP
  refusal containment, timeout and client-kill cancellation, SSE
  `tools/list_changed` delivery, server-request decline, and HTTP config
  validation naming the offending server.
- bash execution/output capture (inline boundary, pointer, 64 MiB cap), git-hook
  detection for planted hooks and external `core.hooksPath` repointing
  (including real bwrap smoke where user namespaces are available and
  non-warning checks for ordinary writes and host hook edits), shared
  subagent-to-main hook warning state, global/system config resolution and
  includes, plus resource limits: child-setup rejects an unappliable
  `setrlimit` and reports it as a model-visible command error, process/file-size
  ceilings apply in the child, process-storm fork failures are reported as a
  process-limit bite (including real-bwrap attack coverage where namespaces are
  available), scratch ceiling is monitored, stopped, trimmed to command-created
  files with pre-existing shared files preserved, reported, and covered by
  real-bwrap smoke tests.
- sandbox argv and real bwrap runs where available, including session-layout
  containment (private session root masked, artifact roots read-only, socket
  inaccessible for unlink/replace, `/tmp` scratch ordered before paths under
  `/tmp` while ordinary writable order stays workspace/extras then `/tmp`),
  SSH key-hiding bypass warnings for writable `~/.ssh` coverage or
  descendants (checked in both directions) or unusable `HOME`, with the trust
  rail's live warning agreeing with the sandbox's hiding posture, and refusal
  of symlinked or non-regular entries in the `~/.ssh` shadow (both shadow
  contents and a real-sandbox read probe).
- hardened host state writes (`tests/state_writes.rs` plus working-context,
  session, bash, attachment, and MCP tests): owner-only `0600` creation, no
  temp artifacts, symlink and non-regular target refusal without touching
  victims, symlinked artifact-root refusal, atomic rename, and transcript
  append refusal.
- compaction and maintenance seams: summary-input total budget and priority
  truncation across triggers, marker escaping/untrusted summary framing,
  refusal detection with Markdown headings, harness-owned contract bookkeeping
  through trim/compaction/resume/last-good recovery/rollback, small-window
  actionable errors before cut planning, coalesced backoff skip events, and
  calibrated estimate effects on triggers/savings/backoff and persisted state
  plus reset on provider/wire/model/base-URL change.
- provider error credential redaction across HTTP snippets, chat/responses
  errors, stream collector turn/summary failures, and maintenance failure
  reasons.
- markdown image root restriction (workspace/session/attachment acceptance,
  including in-root `file://`; outside paths, traversal, symlink escapes,
  remote-host `file://`, other URL schemes, and remote rejection).
- prompt single-pass rendering/sanitisation and trust-tier snapshots; settings
  workspace `.mcp.json` confirmation warning snapshots and cancel/confirm
  behavior; trust-rail SSH key-hiding warning rendering/snapshot; `.mcp.json`
  consent warning in README/architecture docs.
- D-Bus proxy behavior against an in-process fake host bus
  (`src/dbus_proxy.rs` tests): auth/Hello/AddMatch handling, Secret Service
  confinement and denial of out-of-scope calls or bus plumbing, no secret
  leakage in errors, and socket cleanup.
- keyring sandbox construction and clone behavior (`src/sandbox.rs` tests):
  default-off adds no mount/env/proxy, explicit vs. host bus resolution and
  fail-closed validation/reachability errors naming config keys, fixed
  in-sandbox path/ro-bind ordering/forced env, allowlist non-override,
  unsafe-posture ignore, and clone/mount/argv retention across
  `with_socket_override` (including proxy lifetime across clones).
- keyring settings rebuild and failure cleanup (`src/tui/controller_tests.rs` tests):
  rebuilding the sandbox when either keyring field changes, old-proxy lifetime
  for a frozen clone, socket cleanup when disabled, and failed resolution
  reporting without persisting.
- provider adapters against fixture SSE events.
- prompt renderer snapshots and hostile dynamic-value tests.
- skill loader (collision, malformed, explicit refresh, frozen picker catalog,
  mid-session skill exclusion, active-contract survival, trust labels,
  activation kind).
- TUI frames via `ratatui::backend::TestBackend` + insta.
- Tab closing through every surface: `Ctrl+W`, the palette, mission-control
  `x`/`Delete`, card close affordances, and close-all-finished; running-tab
  settle/cancel lifecycle, left-neighbour activation, and main-tab protection.
  Auto-close covers all three config modes, inactive and deferred active tabs,
  follow-up cancellation, queued turns, failed/cancelled turns, and toast
  fallback to main.
- Degradation regressions: resolved `PixelMode` gate across controller, inline
  image, and effects surfaces, capability-driven pixel resolution and panic-state
  sync, always-on color/mouse setup and restore, startup graphics-fallback
  warning, notification gating/rate limiting, image culling/cache reuse, overlay
  chrome replacement/restore, and cleanup idempotence (including no graphics
  escape on a text-only profile).
- devbox configuration and toolchain pinning.

Manual real-terminal acceptance lives in `docs/kitty-smoke.md`; CI cannot verify
actual Kitty/Ghostty compositing.
