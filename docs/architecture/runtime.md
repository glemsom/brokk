# Provider and runtime

Provider layer, agent runtime, turn engine, and tab-session lifecycle.

## provider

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
## agent.rs and turn.rs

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
orchestration described in the module table in `docs/architecture.md`; the static `bash` tool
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
recovery described under "working_context.rs" in `core-types.md`, and owns the runtime's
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
falls back to last-good as described under "working_context.rs" in `core-types.md` and records `ContextRestored`.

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
(canonical marker table and escaped forms in `docs/architecture/core-types.md`) so tool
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
escaped forms in `docs/architecture/core-types.md`), carries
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

## Tab session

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
