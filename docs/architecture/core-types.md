# Core types (contract)

Shared shapes and their contracts across the runtime.

These are the minimal shared shapes. Add fields additively; update this
document when you change a shared type. Implementers may add helper methods
freely.

## conversation.rs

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

## config.rs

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
    pub auto_approve_open_in_browser: bool, // default false; sandbox open_in_browser
    pub auto_approve_mcp_metadata: bool,    // default true; sandbox mcp_list/mcp_describe
    pub auto_approve_mcp_call: bool,        // default false; sandbox mcp_call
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

## transcript.rs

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

## session.rs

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

## sessions.rs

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

## working_context.rs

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

## edit_validation.rs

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

## untrusted.rs (trust framing)

`src/untrusted.rs` is the single harness-owned implementation of untrusted-text
escaping; call sites must not reimplement marker escaping or frame formatting.

Reserved markers are matched ASCII case-insensitively and replaced with their
backslash-escaped form (`\[harness\]`, `\[end of compacted context summary\]`,
`\[begin untrusted data\]`, `\[end of untrusted data\]`, the untrusted-data
notice, and line-leading `--- message `). Escaping only matches raw markers, so
already-escaped markers pass through unchanged.

- `untrusted::escape_block` trims outer whitespace and preserves internal line
  structure while escaping the marker table (summary bodies, framed payloads).
- `untrusted::escape_inline` collapses every whitespace run to a single space,
  then escapes (single-line notes, tool-derived fields).
- `untrusted::frame_untrusted` wraps a body in the untrusted-data frame:
  opening marker, explicit not-instruction notice, escaped body, closing
  marker — all four required. Content containing any reserved marker cannot
  close or forge the frame because escaping replaces it first.
- `untrusted::first_untrusted_body_line` extracts the first content line from a
  plain result or through a frame wrapper, so failed-tool classification does
  not re-encode frame grammar.
- `untrusted::contains_raw_reserved_marker` detects any unescaped reserved
  marker for validation.

The bash tool applies the frame to inline command output: the harness-authored
status line stays outside, the captured content is framed. Because `bash` is the
model's only tool, this covers fetched web pages, MCP results, and subagent
answers without source-specific wrappers. The audit transcript records the exact
model-facing framed output.

Context trimming keeps framed tool results inside the frame (oversized excerpts
replace only the middle). Compaction escapes the marker table in the
model-generated summary body and keeps framed tool results in the recent
verbatim tail unchanged. The edit validator treats framed tool-role content as
data, not harness-authored system structure.

A system-role message is harness-authored only when it starts with
`\[harness\]` and carries no other raw reserved marker after that prefix; the
edit validator enforces this with the named `UntrustedAfterHarnessMarker`
violation. A canonical compaction summary is the sole exception for its single
trailing raw `\[end of compacted context summary\]` frame terminator.

## attachment.rs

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
## context_maintenance.rs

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

## maintenance.rs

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

