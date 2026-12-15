//! Agent loop, turn state, streaming, and interrupt.
//!
//! One [`AgentRuntime`] represents one agent. A user prompt appends the user
//! message, then loops: each iteration streams one provider response, runs any
//! `bash` tool calls sequentially, and continues until the model produces a
//! final answer with no tool calls. Each provider response is one *agent turn*
//! for the session turn counter and cap; a prompt with tool round trips
//! consumes one agent turn per round trip. There is deliberately no separate
//! per-turn cap on tool calls: the session turn cap and the context-window
//! estimate are the runaway guards.
//!
//! The provider config, turn cap, and context window are snapshotted once at
//! the start of every user prompt and the provider is built once, so changing
//! the model in the settings pane applies to the next prompt (never
//! mid-prompt). The same cancellation token reaches the provider stream and
//! every `bash` child;
//! Esc therefore stops the stream and kills the whole process group, keeping
//! partial output on screen and in the transcript.
//!
//! Errors never panic the runtime: provider, network, and harness failures are
//! recorded, emitted as [`AgentEvent::Error`], and followed by
//! [`AgentEvent::Done`]. A new turn can start immediately afterwards.

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::bash::{self, BashCall, BashOutcome};
use crate::compaction::{self, COMPACTION_KEEP_RECENT_TOKENS, COMPACTION_RESERVE_TOKENS};
use crate::config::{Config, ProviderConfig, WireFormat};
use crate::meter::{
    context_percent, format_status_line, MeterSnapshot, UsageTotals, HARNESS_PREFIX,
};
use crate::provider::{
    is_provider_context_overflow, is_provider_context_rejection, ChatMessage, Provider,
    ProviderRequest, Role, StreamEvent, ToolCall, ToolDefinition, Usage, UsagePurpose,
};
use crate::sandbox::Sandbox;
use crate::session::{Session, TranscriptEvent};

/// Builds a provider from the current configuration and session.
pub type ProviderFactory =
    Arc<dyn Fn(&ProviderConfig, &Session) -> anyhow::Result<Arc<dyn Provider>> + Send + Sync>;

/// Everything one agent needs. Cheap to clone; the runtime wraps it in an
/// `Arc`.
#[derive(Clone)]
pub struct AgentParams {
    /// Called at the start of every turn from the current config, so a model
    /// switch applies to the next turn.
    pub provider_factory: ProviderFactory,
    /// Sandbox used for every `bash` call.
    pub sandbox: Arc<Sandbox>,
    /// Session directory and transcript.
    pub session: Session,
    /// Shared configuration: turn cap, provider/model, context window.
    pub config: Arc<std::sync::RwLock<Config>>,
    /// Harness-generated initial context message delivered once before the
    /// first user prompt: provenance-labeled project instructions and the
    /// skills catalog. It is model history, never a UI/transcript message.
    pub initial_context: String,
    /// The skills catalog already embedded in `initial_context`. The runtime
    /// tracks this as the last delivered catalog and reports later changes as
    /// compact harness notes at turn boundaries.
    pub skills_catalog: String,
}

/// Events streamed to the UI for one turn.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    /// A short status update.
    Status(String),
    /// An agent turn (one provider request) started; carries the runtime's
    /// cumulative agent-turn count.
    TurnStarted(u32),
    /// A fragment of assistant text.
    TextDelta(String),
    /// The complete assistant text for one response.
    AssistantComplete(String),
    /// A `bash` call is starting.
    ToolCallStarted {
        /// Provider-assigned call id.
        call_id: String,
        /// Command about to run.
        command: String,
        /// Effective timeout in seconds.
        timeout_secs: u64,
    },
    /// A `bash` call finished.
    ToolCallFinished {
        /// Provider-assigned call id.
        call_id: String,
        /// Result, including the exact text the model saw.
        outcome: BashOutcome,
    },
    /// Provider-reported token usage.
    Usage(Usage),
    /// Provider-reported token usage with its call purpose (e.g. an isolated
    /// context-compaction summarization call).
    UsageWithPurpose { usage: Usage, purpose: UsagePurpose },
    /// A non-fatal error.
    Error(String),
    /// A non-fatal notice (turn cap, context stop, interrupt).
    Notice(String),
    /// The turn is over. Emitted exactly once per turn.
    Done,
}

/// The emitted notice that marks a turn stopped early (Esc).
const INTERRUPTED_NOTICE: &str = "interrupted";

/// The marker appended to a committed segment on the interruption path. The
/// bracket keeps it readable as markup rather than as something the model said.
const INTERRUPTED_MARKER: &str = "[interrupted]";

/// A running (or finished) turn.
pub struct AgentHandle {
    /// Stream of events for this turn.
    pub events: mpsc::UnboundedReceiver<AgentEvent>,
    /// Cancels the provider stream and every `bash` child (Esc).
    pub cancel: CancellationToken,
    /// The background turn task.
    pub join: tokio::task::JoinHandle<()>,
}

#[derive(Debug)]
struct AgentState {
    history: Vec<ChatMessage>,
    /// Agent turns (provider requests) started by this runtime.
    turns_used: u32,
    busy: bool,
    next_seq: usize,
    /// Authoritative token base from the last API usage plus the history
    /// length it covered.
    usage_base: Option<(u64, usize)>,
    /// Cumulative provider-reported token totals for this runtime.
    usage_totals: UsageTotals,
    /// Runtime creation instant, used for the meter's wall-clock elapsed time.
    started: Instant,
    /// Skills catalog most recently delivered to the model (initially the one
    /// in `initial_context`, then updated whenever a catalog change note is
    /// appended).
    delivered_catalog: String,
    /// Latest skills catalog observed by this runtime. Rescans and new turns
    /// update this while idle or in flight; it is delivered at the next turn
    /// boundary so an in-flight prompt is never mutated.
    current_catalog: String,
    /// Editable working-context bookkeeping and its provider codec identity.
    working: WorkingContext,
}

/// All state that travels with the editable working-context file.
#[derive(Debug)]
struct WorkingContext {
    /// Content hash of the editable working-context bytes last written or
    /// loaded by the harness. Unchanged turns skip parsing.
    file_hash: Option<u64>,
    /// History length covered by the last working-context sync. Items appended
    /// since are preserved after an adopted model edit.
    saved_len: usize,
    /// True when the live history contains an adopted model edit that the
    /// provider has not yet accepted. Last-good is not advanced while pending.
    edit_pending: bool,
    /// Current-turn items that were not in the last-good snapshot when an edit
    /// was adopted, preserved if the provider rejects the edit.
    preserved_tail: Vec<ChatMessage>,
    /// History length covered by the last-good snapshot last written.
    last_good_len: usize,
    /// One retry after a provider rejection of an adopted edit has been spent.
    rejection_retried: bool,
    /// Provider/wire-format identity that last wrote the working-context file.
    /// A change forces re-serialization before any edit check.
    codec_identity: Option<CodecIdentity>,
    /// Monotonic counter bumped whenever `history` changes. Compaction compares
    /// this after its summary call so concurrent context mutations win.
    generation: u64,
}

impl WorkingContext {
    fn new(saved_len: usize) -> Self {
        Self {
            file_hash: None,
            saved_len,
            edit_pending: false,
            preserved_tail: Vec::new(),
            last_good_len: 0,
            rejection_retried: false,
            codec_identity: None,
            generation: 0,
        }
    }

    fn bump_generation(&mut self) {
        self.generation = self.generation.saturating_add(1);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CodecIdentity {
    provider: String,
    wire_format: WireFormat,
    model: String,
    base_url: String,
}

/// One agent's loop state.
#[derive(Clone)]
pub struct AgentRuntime {
    inner: Arc<Mutex<AgentState>>,
    params: Box<AgentParams>,
    /// Live system prompt. It stays byte-stable across turns and skill-catalog
    /// rescans; only explicit workspace/sandbox/settings updates replace it.
    system_prompt: Arc<Mutex<String>>,
}

impl AgentRuntime {
    /// Creates a runtime with its stable system prompt. The agent is idle until
    /// [`spawn_turn`](Self::spawn_turn).
    pub fn new(params: AgentParams, system_prompt: impl Into<String>) -> Self {
        let next_seq = next_output_sequence(&params.session);
        let system_prompt = system_prompt.into();
        // Seed the runtime's history with its single harness-generated initial
        // context message. Pushing it at construction (before any user prompt
        // or skill injection) guarantees it is first in every provider request,
        // and it never becomes a UI block or audit transcript event.
        let mut history = Vec::new();
        if !params.initial_context.is_empty() {
            history.push(ChatMessage::text(
                Role::User,
                params.initial_context.clone(),
            ));
        }
        let saved_len = history.len();
        Self {
            inner: Arc::new(Mutex::new(AgentState {
                history,
                turns_used: 0,
                busy: false,
                next_seq,
                usage_base: None,
                usage_totals: UsageTotals::default(),
                started: Instant::now(),
                delivered_catalog: params.skills_catalog.clone(),
                current_catalog: params.skills_catalog.clone(),
                working: WorkingContext::new(saved_len),
            })),
            params: Box::new(params),
            system_prompt: Arc::new(Mutex::new(system_prompt)),
        }
    }

    /// Replaces the system prompt used by the next provider call.
    ///
    /// Used only for explicit workspace/sandbox/settings changes; turns and
    /// skill-catalog rescans never rewrite the stable system prompt.
    pub fn set_system_prompt(&self, prompt: impl Into<String>) {
        *self
            .system_prompt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = prompt.into();
    }

    /// The current system prompt.
    pub fn system_prompt(&self) -> String {
        self.system_prompt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Records the latest skills catalog without mutating history or the
    /// system prompt.
    ///
    /// Safe to call during a rescan or while a turn is running: the runtime
    /// compares the new catalog with the last delivered one at the next turn
    /// boundary and appends one compact harness note only when they differ.
    pub fn set_skill_catalog(&self, catalog: impl Into<String>) {
        self.lock().current_catalog = catalog.into();
    }

    /// Injects an extra leading user message into the conversation history.
    ///
    /// Skill bodies use this: they are their own context message, never part of
    /// the system prompt. Call before [`spawn_turn`](Self::spawn_turn) so the
    /// message precedes the user's turn in the next provider request.
    pub fn inject_user_message(&self, content: impl Into<String>) {
        let mut state = self.lock();
        state.history.push(ChatMessage::text(Role::User, content));
        state.working.bump_generation();
    }

    /// Starts one user turn.
    ///
    /// Returns an error if a turn is already running; the UI must not start a
    /// second concurrent turn.
    pub fn spawn_turn(&self, prompt: String) -> anyhow::Result<AgentHandle> {
        self.spawn_turn_with_attachments(prompt, Vec::new())
    }

    /// Starts one user turn carrying image parts.
    ///
    /// The multimodal user message is stored in history as-is, so every later
    /// provider call in the turn sees the same images. Returns an error if a
    /// turn is already running.
    pub fn spawn_turn_with_attachments(
        &self,
        prompt: String,
        attachments: Vec<crate::provider::ImagePart>,
    ) -> anyhow::Result<AgentHandle> {
        {
            let mut state = self.lock();
            if state.busy {
                return Err(anyhow!("an agent turn is already running"));
            }
            state.busy = true;
        }

        let (tx, rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let params = (*self.params).clone();
        let inner = self.inner.clone();
        let system_prompt = self.system_prompt.clone();
        let turn_cancel = cancel.clone();
        let join = tokio::spawn(async move {
            run_turn(
                params,
                inner,
                system_prompt,
                prompt,
                attachments,
                turn_cancel,
                tx,
            )
            .await;
        });

        Ok(AgentHandle {
            events: rx,
            cancel,
            join,
        })
    }

    /// Swaps the sandbox and system prompt used by subsequent turns.
    ///
    /// Settings changes that alter the writable-path set or its model-facing
    /// description call this on every live runtime so the next turn sees the
    /// new environment without resetting history or the session.
    pub fn update_session(&mut self, sandbox: Arc<Sandbox>, system_prompt: String) {
        self.set_system_prompt(system_prompt);
        self.params.sandbox = sandbox;
    }

    /// The in-memory conversation history.
    pub fn history(&self) -> Vec<ChatMessage> {
        self.lock().history.clone()
    }

    /// Agent turns (provider requests) started this session.
    pub fn turns_used(&self) -> u32 {
        self.lock().turns_used
    }

    /// Whether a turn is currently running.
    pub fn is_busy(&self) -> bool {
        self.lock().busy
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, AgentState> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl AgentState {
    /// Appends one compact harness catalog-update note if the latest observed
    /// catalog differs from the last delivered catalog.
    ///
    /// Called only at a turn boundary, before the new user prompt is pushed,
    /// so in-flight prompts see a stable history and unchanged catalogs are
    /// silent.
    fn deliver_catalog_update(&mut self) {
        if self.current_catalog == self.delivered_catalog {
            return;
        }
        let note = crate::prompt::catalog_update_note(&self.current_catalog);
        self.history.push(ChatMessage::text(Role::System, note));
        self.working.bump_generation();
        self.delivered_catalog = self.current_catalog.clone();
    }

    /// Applies the latest usage snapshot from one provider round trip exactly
    /// once, and anchors the context estimator to the history length it covered.
    fn apply_round_usage(&mut self, usage: Option<Usage>) {
        if let Some(usage) = usage {
            self.usage_totals.apply(&usage);
            let total = usage.input_tokens.saturating_add(usage.output_tokens);
            self.usage_base = Some((total, self.history.len()));
        }
    }

    /// Applies usage from an isolated compaction summary call to the runtime's
    /// cumulative spend without anchoring the next-request context estimate.
    fn apply_compaction_usage(&mut self, usage: Usage) {
        self.usage_totals.apply(&usage);
    }

    /// Appends one harness-owned status note to the model context.
    ///
    /// The note is a `System` message so it is rendered in a non-user position
    /// by the provider adapters, never emitted as a UI transcript block, and
    /// never written to the audit transcript. The context figure estimates the
    /// next provider request, including the note being appended; because the
    /// formatted number depends on its own token count, it iterates until the
    /// rendered line and estimate agree.
    fn append_meter_note(&mut self, system: &str, context_window: usize) {
        let base_estimate = context_estimate(&self.history, system, self.usage_base);
        let elapsed = self.started.elapsed();
        let mut context_tokens = base_estimate;
        for _ in 0..8 {
            let line = self.render_status_line(context_tokens, context_window, elapsed);
            let note = ChatMessage::text(Role::System, line);
            let next = base_estimate + estimate_messages_tokens(std::slice::from_ref(&note));
            if next == context_tokens {
                self.history.push(note);
                self.working.bump_generation();
                return;
            }
            context_tokens = next;
        }
        let line = self.render_status_line(context_tokens, context_window, elapsed);
        self.history.push(ChatMessage::text(Role::System, line));
        self.working.bump_generation();
    }

    fn render_status_line(
        &self,
        context_tokens: usize,
        context_window: usize,
        elapsed: Duration,
    ) -> String {
        format_status_line(&MeterSnapshot {
            turn: self.turns_used,
            context_tokens,
            context_window,
            input_tokens: self.usage_totals.input_tokens,
            cached_input_tokens: self.usage_totals.cached_input_tokens,
            output_tokens: self.usage_totals.output_tokens,
            elapsed,
        })
    }
}

async fn run_turn(
    params: AgentParams,
    inner: Arc<Mutex<AgentState>>,
    system_prompt: Arc<Mutex<String>>,
    prompt: String,
    attachments: Vec<crate::provider::ImagePart>,
    cancel: CancellationToken,
    tx: mpsc::UnboundedSender<AgentEvent>,
) {
    let result = drive_turn(
        &params,
        &inner,
        &system_prompt,
        &prompt,
        &attachments,
        &cancel,
        &tx,
    )
    .await;

    if let Err(message) = result {
        record_or_warn(&params.session, TranscriptEvent::error(message.clone()));
        let _ = tx.send(AgentEvent::Error(message));
    }

    let _ = tx.send(AgentEvent::Done);
    let mut state = inner
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.busy = false;
}

/// How one provider round trip ended, before post-round bookkeeping.
enum RoundEnd {
    /// The stream and provider task completed normally.
    Completed,
    /// The user cancelled the turn.
    Interrupted,
    /// The round failed; `interrupted` distinguishes a failed cancellation
    /// timeout from an ordinary provider/stream failure.
    Failed { interrupted: bool, message: String },
}

enum RoundDisposition {
    Continue,
    Done,
}

/// What the next loop iteration is doing relative to the provider turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopRetry {
    /// A normal iteration: count a new agent turn and apply threshold gating.
    None,
    /// Retry the same provider turn after reverting a rejected context edit;
    /// threshold gating stays active and no new turn slot is consumed.
    EditReverted,
    /// Retry the same provider turn after overflow-triggered compaction; the
    /// threshold gate is bypassed for this retry and no new turn slot is used.
    OverflowCompacted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TurnLoopState {
    retry: LoopRetry,
    /// A threshold-triggered compaction attempt has already run since the last
    /// completed tool round.
    threshold_compaction_tried: bool,
}

impl TurnLoopState {
    fn new() -> Self {
        Self {
            retry: LoopRetry::None,
            threshold_compaction_tried: false,
        }
    }

    fn same_turn(&self) -> bool {
        self.retry != LoopRetry::None
    }
}

async fn drive_turn(
    params: &AgentParams,
    inner: &Arc<Mutex<AgentState>>,
    system_prompt: &Arc<Mutex<String>>,
    prompt: &str,
    attachments: &[crate::provider::ImagePart],
    cancel: &CancellationToken,
    tx: &mpsc::UnboundedSender<AgentEvent>,
) -> Result<(), String> {
    // Freeze everything a turn depends on. Settings saved while the turn runs
    // (even between provider calls) must not change this turn's model, context
    // window, or provider instance.
    let (turn_cap, provider_config, context_window) = {
        let config = params
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            config.session_turn_cap,
            config.provider.clone(),
            config.provider.context_window,
        )
    };

    {
        let mut state = lock_state(inner);
        if state.turns_used >= turn_cap {
            let used = state.turns_used;
            drop(state);
            emit_turn_cap_notice(params, tx, used, turn_cap);
            return Ok(());
        }
        // Turn boundary: deliver any catalog change observed since the last
        // delivered catalog as its own harness context note, before this
        // turn's user prompt. In-flight providers never see mid-turn changes.
        state.deliver_catalog_update();
        if attachments.is_empty() {
            state.history.push(ChatMessage::text(Role::User, prompt));
        } else {
            state
                .history
                .push(ChatMessage::user_with_images(prompt, attachments.to_vec()));
        }
        state.working.bump_generation();
    }
    record_or_warn(&params.session, TranscriptEvent::user_message(prompt));

    let provider = (params.provider_factory)(&provider_config, &params.session)
        .map_err(|error| format!("failed to build provider: {error:#}"))?;

    // A provider/wire-format switch invalidates the previous working file.
    // Re-serialize the current internal context into the new native schema and
    // overwrite the file before the edit check so a stale edit from the old
    // schema is never interpreted as the new format.
    reserialize_context_if_codec_changed(params, inner, provider.as_ref(), &provider_config);

    let mut loop_state = TurnLoopState::new();
    loop {
        if cancel.is_cancelled() {
            commit_assistant_segment(params, inner, tx, "", true, &[]);
            return Ok(());
        }

        // Detect and adopt a model edit before building the next request, then
        // write the current conversation so the working file matches what will
        // be sent (including any prompt/note appended since the last turn).
        adopt_context_edit_if_changed(params, inner, provider.as_ref(), provider_config.vision);
        sync_context_file(params, inner, provider.as_ref());

        let model = provider_config.model.clone();
        let (history, usage_base) = {
            let state = lock_state(inner);
            (state.history.clone(), state.usage_base)
        };

        let system = lock_prompt(system_prompt);
        let estimate = context_estimate(&history, &system, usage_base);
        let iteration_retry = loop_state.retry;
        let bypass_threshold_gate = iteration_retry == LoopRetry::OverflowCompacted;
        if !bypass_threshold_gate {
            let stop_threshold = context_threshold(context_window);
            let trigger_threshold = compaction_threshold(context_window);
            if estimate >= trigger_threshold {
                if !loop_state.threshold_compaction_tried && compaction_eligible(context_window) {
                    loop_state.threshold_compaction_tried = true;
                    match attempt_compaction(params, inner, &provider, &provider_config, cancel, tx)
                        .await
                    {
                        CompactionOutcome::Compacted | CompactionOutcome::EditWon => {
                            continue;
                        }
                        CompactionOutcome::Failed(reason) => {
                            tracing::warn!(%reason, "context compaction failed; keeping original context");
                        }
                    }
                }
                if estimate >= stop_threshold {
                    let message = format!(
                        "context window nearly full ({} / {} tokens, {}%) — start a new session",
                        estimate,
                        context_window,
                        percent(estimate, context_window)
                    );
                    record_notice(params, &message);
                    let _ = tx.send(AgentEvent::Notice(message));
                    return Ok(());
                }
            }
        }

        let same_turn = loop_state.same_turn();
        loop_state.retry = LoopRetry::None;
        if same_turn {
            // The retried provider call belongs to the already-started turn; it
            // does not consume another turn slot or emit a duplicate TurnStarted.
        } else {
            let turn = {
                let mut state = lock_state(inner);
                if state.turns_used >= turn_cap {
                    let used = state.turns_used;
                    drop(state);
                    emit_turn_cap_notice(params, tx, used, turn_cap);
                    return Ok(());
                }
                state.turns_used += 1;
                state.turns_used
            };
            let _ = tx.send(AgentEvent::TurnStarted(turn));
        }

        let request = ProviderRequest {
            model,
            system: system.clone(),
            messages: history,
            tools: vec![bash_tool()],
        };

        let (stream_tx, mut stream_rx) = mpsc::channel::<anyhow::Result<StreamEvent>>(64);
        let provider_for_task = provider.clone();
        let cancel_for_task = cancel.clone();
        let request_for_task = request.clone();
        let mut task = tokio::spawn(async move {
            provider_for_task
                .stream(request_for_task, stream_tx, cancel_for_task)
                .await
        });

        let mut text = String::new();
        let mut calls: Vec<ToolCall> = Vec::new();
        let mut usage: Option<Usage> = None;
        let mut interrupted = false;
        let mut stream_error: Option<String> = None;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    interrupted = true;
                    break;
                }
                item = stream_rx.recv() => {
                    match item {
                        None => break,
                        Some(Ok(StreamEvent::TextDelta(delta))) => {
                            text.push_str(&delta);
                            let _ = tx.send(AgentEvent::TextDelta(delta));
                        }
                        Some(Ok(StreamEvent::Refusal(_))) => {
                            // Refusal events are consumed only by isolated
                            // compaction-summary validation; normal turns keep
                            // their prior behavior and do not surface refusal
                            // text as assistant output.
                        }
                        Some(Ok(StreamEvent::ToolCall(call))) => calls.push(call),
                        Some(Ok(StreamEvent::Usage(reported))) => {
                            // Gateways may repeat cumulative usage per chunk;
                            // keep only the latest snapshot for this round and
                            // apply it once after the round finishes.
                            usage = Some(reported);
                            let _ = tx.send(AgentEvent::Usage(reported));
                        }
                        Some(Ok(StreamEvent::Done)) => {}
                        Some(Err(error)) => {
                            stream_error = Some(format!("provider stream error: {error:#}"));
                            break;
                        }
                    }
                }
            }
        }

        let task_result = tokio::time::timeout(Duration::from_secs(5), &mut task).await;
        // The stream may end (its sender drops) in the same tick the token
        // fires. Treat an already-cancelled turn as interrupted either way.
        let interrupted = interrupted || cancel.is_cancelled();
        let end = match task_result {
            Err(_) => {
                task.abort();
                RoundEnd::Failed {
                    interrupted,
                    message: "provider stream did not stop after cancellation".to_string(),
                }
            }
            Ok(_) if interrupted => RoundEnd::Interrupted,
            Ok(_) if stream_error.is_some() => RoundEnd::Failed {
                interrupted: false,
                message: stream_error.expect("checked above"),
            },
            Ok(Ok(Ok(()))) => RoundEnd::Completed,
            Ok(Ok(Err(error))) => RoundEnd::Failed {
                interrupted: false,
                message: format!("provider error: {error:#}"),
            },
            Ok(Err(join_error)) => RoundEnd::Failed {
                interrupted: false,
                message: format!("provider task failed: {join_error}"),
            },
        };

        if let RoundEnd::Failed { message, .. } = &end {
            let overflow = is_provider_context_overflow(message);
            let mut compaction_retried = false;
            if overflow && iteration_retry != LoopRetry::OverflowCompacted {
                match attempt_compaction(params, inner, &provider, &provider_config, cancel, tx)
                    .await
                {
                    CompactionOutcome::Compacted | CompactionOutcome::EditWon => {
                        loop_state.retry = LoopRetry::OverflowCompacted;
                        compaction_retried = true;
                    }
                    CompactionOutcome::Failed(reason) => {
                        tracing::warn!(%reason, "overflow-triggered compaction failed; keeping original context");
                    }
                }
            }
            if compaction_retried {
                continue;
            }
            let should_revert = !overflow && is_provider_context_rejection(message) && {
                let state = lock_state(inner);
                state.working.edit_pending && !state.working.rejection_retried
            };
            if should_revert
                && restore_last_good_context(
                    params,
                    inner,
                    provider.as_ref(),
                    RestoreCause::ProviderRejectedEdit(message),
                )
            {
                loop_state.retry = LoopRetry::EditReverted;
                continue;
            }
        }

        match finish_round(
            params,
            inner,
            system_prompt,
            provider.as_ref(),
            tx,
            cancel,
            RoundWork {
                text: &text,
                calls,
                usage,
                end,
                context_window,
                vision: provider_config.vision,
            },
        )
        .await
        {
            Ok(RoundDisposition::Continue) => {
                loop_state.threshold_compaction_tried = false;
            }
            Ok(RoundDisposition::Done) => return Ok(()),
            Err(message) => return Err(message),
        }
    }
}

/// One provider round trip's results awaiting post-round bookkeeping.
struct RoundWork<'a> {
    text: &'a str,
    calls: Vec<ToolCall>,
    usage: Option<Usage>,
    end: RoundEnd,
    context_window: usize,
    vision: bool,
}

/// The single post-round bookkeeping point for every provider round trip.
///
/// Every path that completed (or failed, or was interrupted, or timed out)
/// after a provider request reaches this function exactly once. It commits the
/// assistant segment, applies the round's latest usage snapshot once, runs any
/// tool calls, and appends exactly one harness meter note before returning.
async fn finish_round(
    params: &AgentParams,
    inner: &Arc<Mutex<AgentState>>,
    system_prompt: &Arc<Mutex<String>>,
    provider: &dyn Provider,
    tx: &mpsc::UnboundedSender<AgentEvent>,
    cancel: &CancellationToken,
    work: RoundWork<'_>,
) -> Result<RoundDisposition, String> {
    let RoundWork {
        text,
        calls,
        usage,
        end,
        context_window,
        vision,
    } = work;
    let has_calls = !calls.is_empty();
    match &end {
        RoundEnd::Completed if has_calls => {
            // Commit the narration now, not at end of turn, so it stays above
            // the tool rows it preceded instead of being painted under them.
            commit_assistant_segment(params, inner, tx, text, false, &calls);
        }
        RoundEnd::Completed => commit_assistant_segment(params, inner, tx, text, false, &[]),
        RoundEnd::Interrupted => commit_assistant_segment(params, inner, tx, text, true, &[]),
        RoundEnd::Failed { interrupted, .. } => {
            commit_assistant_segment(params, inner, tx, text, *interrupted, &[]);
        }
    }

    {
        let mut state = lock_state(inner);
        state.apply_round_usage(usage);
    }

    // A provider that completed accepted whatever context was sent, including
    // a pending model edit. Advance last-good now (before any tool call can
    // adopt another unverified edit) and reset the rejection retry guard.
    let accepted_pending = if matches!(&end, RoundEnd::Completed) {
        let mut state = lock_state(inner);
        state.working.rejection_retried = false;
        if state.working.edit_pending {
            state.working.edit_pending = false;
            state.working.preserved_tail.clear();
            true
        } else {
            false
        }
    } else {
        false
    };
    if accepted_pending {
        write_last_good_snapshot(params, inner, provider);
    }

    let disposition = match end {
        RoundEnd::Failed { message, .. } => Err(message),
        RoundEnd::Interrupted => Ok(RoundDisposition::Done),
        RoundEnd::Completed if calls.is_empty() => Ok(RoundDisposition::Done),
        RoundEnd::Completed => {
            let mut tool_error = None;
            for call in calls {
                if cancel.is_cancelled() {
                    break;
                }
                if let Err(error) = run_tool_call(params, inner, tx, call, cancel).await {
                    tool_error = Some(error);
                    break;
                }
            }
            if let Some(error) = tool_error {
                Err(error)
            } else if cancel.is_cancelled() {
                commit_assistant_segment(params, inner, tx, "", true, &[]);
                Ok(RoundDisposition::Done)
            } else {
                Ok(RoundDisposition::Continue)
            }
        }
    };

    // A tool call may have edited the working-context file. Detect it before
    // the harness rewrites the file with the meter note below.
    adopt_context_edit_if_changed(params, inner, provider, vision);
    {
        let system = lock_prompt(system_prompt);
        let mut state = lock_state(inner);
        state.append_meter_note(&system, context_window);
    }
    sync_context_file(params, inner, provider);
    disposition
}

/// Content hash for working-context change detection.
fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

/// Writes `bytes` to `path` via a sibling temp file and atomic rename.
fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no parent")
    })?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("context");
    let temp = parent.join(format!(".{name}.tmp-{}", uuid::Uuid::now_v7()));
    let result = (|| {
        std::fs::write(&temp, bytes)?;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn encode_context_bytes(provider: &dyn Provider, history: &[ChatMessage]) -> Vec<u8> {
    let value = provider.encode_context(history);
    let fallback = match provider.wire_format() {
        WireFormat::Chat => br#"{"messages":[]}"#.as_slice(),
        WireFormat::Responses => br#"{"input":[]}"#.as_slice(),
    };
    let mut bytes = serde_json::to_vec_pretty(&value).unwrap_or_else(|_| fallback.to_vec());
    bytes.push(b'\n');
    bytes
}

fn read_codec_identity(path: &Path) -> Option<CodecIdentity> {
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<CodecIdentity>(&bytes) {
            Ok(identity) => Some(identity),
            Err(error) => {
                tracing::warn!(%error, "malformed context codec metadata; treating as stale");
                None
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!(%error, "failed to read context codec metadata");
            None
        }
    }
}

fn write_codec_identity(session: &Session, identity: &CodecIdentity) {
    let mut bytes = match serde_json::to_vec_pretty(identity) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(%error, "failed to serialize context codec metadata");
            return;
        }
    };
    bytes.push(b'\n');
    if let Err(error) = atomic_write(&session.context_codec_path(), &bytes) {
        tracing::warn!(%error, "failed to write context codec metadata");
    }
}

/// Detects a provider or wire-format change between prompts (including after
/// a crash/resume in a new runtime) and, when one occurred, re-serializes the
/// internal history into the new native schema, atomically overwriting the
/// working file and codec metadata so stale edits or old-schema files are
/// never decoded as the new format.
fn reserialize_context_if_codec_changed(
    params: &AgentParams,
    inner: &Arc<Mutex<AgentState>>,
    provider: &dyn Provider,
    provider_config: &ProviderConfig,
) -> bool {
    let identity = CodecIdentity {
        provider: provider.name().to_string(),
        wire_format: provider.wire_format(),
        model: provider_config.model.clone(),
        base_url: provider_config.base_url.clone(),
    };
    let stored = {
        let mut state = lock_state(inner);
        match state.working.codec_identity.clone() {
            Some(existing) => Some(existing),
            None => {
                let from_disk = read_codec_identity(&params.session.context_codec_path());
                if let Some(existing) = &from_disk {
                    state.working.codec_identity = Some(existing.clone());
                }
                from_disk
            }
        }
    };
    let changed = stored.as_ref() != Some(&identity);
    if changed {
        {
            let mut state = lock_state(inner);
            state.working.codec_identity = Some(identity.clone());
        }
        write_codec_identity(&params.session, &identity);
        sync_context_file(params, inner, provider);
    }
    changed
}

/// Atomically writes the current conversation to the editable working-context
/// file and records the hash/length used for edit detection.
///
/// The separate last-good recovery copy is advanced only when the history
/// contains no unverified model edit; an adopted edit must first be accepted by
/// the provider before it becomes last-good.
fn sync_context_file(
    params: &AgentParams,
    inner: &Arc<Mutex<AgentState>>,
    provider: &dyn Provider,
) {
    let mut state = lock_state(inner);
    let bytes = encode_context_bytes(provider, &state.history);
    let hash = hash_bytes(&bytes);
    match atomic_write(&params.session.context_path(), &bytes) {
        Ok(()) => {
            state.working.file_hash = Some(hash);
            state.working.saved_len = state.history.len();
        }
        Err(error) => {
            tracing::warn!(%error, "failed to write editable context file");
            return;
        }
    }
    if !state.working.edit_pending {
        match atomic_write(&params.session.context_last_good_path(), &bytes) {
            Ok(()) => {
                state.working.last_good_len = state.history.len();
            }
            Err(error) => {
                tracing::warn!(%error, "failed to write last-good context file");
            }
        }
    }
}

/// Writes the current history to the last-good snapshot without touching the
/// live working-file hash/length bookkeeping.
fn write_last_good_snapshot(
    params: &AgentParams,
    inner: &Arc<Mutex<AgentState>>,
    provider: &dyn Provider,
) {
    let mut state = lock_state(inner);
    let bytes = encode_context_bytes(provider, &state.history);
    match atomic_write(&params.session.context_last_good_path(), &bytes) {
        Ok(()) => {
            state.working.last_good_len = state.history.len();
        }
        Err(error) => {
            tracing::warn!(%error, "failed to write last-good context file");
        }
    }
}

/// Whether the context window is large enough for last-resort compaction.
/// Tiny windows fall straight through to the existing stop/overflow backstop.
pub fn compaction_eligible(context_window: usize) -> bool {
    context_window > COMPACTION_RESERVE_TOKENS
}

/// Estimate threshold at which last-resort compaction is attempted.
///
/// For large windows this is the smaller of the existing ~90% stop threshold
/// and the reserve threshold (`window - 16K`). Ineligible windows keep the
/// existing stop threshold and never compact.
pub fn compaction_threshold(context_window: usize) -> usize {
    if compaction_eligible(context_window) {
        context_window
            .saturating_sub(COMPACTION_RESERVE_TOKENS)
            .min(context_threshold(context_window))
    } else {
        context_threshold(context_window)
    }
}

enum CompactionOutcome {
    Compacted,
    EditWon,
    Failed(String),
}

struct SummaryRun {
    text: String,
    usage: Option<Usage>,
    completed: bool,
    called_tools: bool,
    refused: bool,
    interrupted: bool,
    error: Option<String>,
}

async fn request_summary(
    provider: &Arc<dyn Provider>,
    provider_config: &ProviderConfig,
    input: String,
    cancel: &CancellationToken,
) -> SummaryRun {
    let request = ProviderRequest {
        model: provider_config.model.clone(),
        system: compaction::SUMMARY_SYSTEM_PROMPT.to_string(),
        messages: vec![ChatMessage::text(Role::User, input)],
        tools: Vec::new(),
    };
    let (stream_tx, mut stream_rx) = mpsc::channel::<anyhow::Result<StreamEvent>>(64);
    let provider_for_task = provider.clone();
    let cancel_for_task = cancel.clone();
    let mut task = tokio::spawn(async move {
        provider_for_task
            .stream(request, stream_tx, cancel_for_task)
            .await
    });

    let mut run = SummaryRun {
        text: String::new(),
        usage: None,
        completed: false,
        called_tools: false,
        refused: false,
        interrupted: false,
        error: None,
    };

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                run.interrupted = true;
                break;
            }
            item = stream_rx.recv() => {
                match item {
                    None => break,
                    Some(Ok(StreamEvent::TextDelta(delta))) => run.text.push_str(&delta),
                    Some(Ok(StreamEvent::Refusal(_))) => {
                        run.refused = true;
                    }
                    Some(Ok(StreamEvent::ToolCall(_))) => run.called_tools = true,
                    Some(Ok(StreamEvent::Usage(reported))) => run.usage = Some(reported),
                    Some(Ok(StreamEvent::Done)) => run.completed = true,
                    Some(Err(error)) => {
                        run.error = Some(format!("summary provider stream error: {error:#}"));
                        break;
                    }
                }
            }
        }
    }

    let task_result = tokio::time::timeout(Duration::from_secs(5), &mut task).await;
    match task_result {
        Err(_) => {
            task.abort();
            if run.error.is_none() && !run.interrupted {
                run.error =
                    Some("summary provider stream did not stop after cancellation".to_string());
            }
        }
        Ok(Err(join_error)) => {
            run.error = Some(format!("summary provider task failed: {join_error}"));
        }
        Ok(Ok(Err(error))) => {
            run.error = Some(format!("summary provider error: {error:#}"));
        }
        Ok(Ok(Ok(()))) => {}
    }
    if cancel.is_cancelled() {
        run.interrupted = true;
    }
    run
}

/// Attempts last-resort compaction of the current history.
///
/// Failure or a concurrent model edit leaves the original context, working
/// file, last-good snapshot, and audit transcript untouched (no archive or
/// compaction event). Summary usage, when reported, is still accounted to the
/// runtime and emitted with `UsagePurpose::Compaction`.
async fn attempt_compaction(
    params: &AgentParams,
    inner: &Arc<Mutex<AgentState>>,
    provider: &Arc<dyn Provider>,
    provider_config: &ProviderConfig,
    cancel: &CancellationToken,
    tx: &mpsc::UnboundedSender<AgentEvent>,
) -> CompactionOutcome {
    let context_path = params.session.context_path();
    let (old_history, generation_before, expected_file_hash) = {
        let state = lock_state(inner);
        (
            state.history.clone(),
            state.working.generation,
            state.working.file_hash,
        )
    };
    let file_hash_before = std::fs::read(&context_path)
        .ok()
        .map(|bytes| hash_bytes(&bytes));
    if file_hash_before != expected_file_hash {
        // A model edit is already waiting in the working file; let the next
        // loop iteration adopt it instead of compacting over it.
        return CompactionOutcome::EditWon;
    }

    let plan = match compaction::plan_compaction(&old_history, COMPACTION_KEEP_RECENT_TOKENS) {
        Some(plan) => plan,
        None => return CompactionOutcome::Failed("no safe compaction cut point".to_string()),
    };
    let input = compaction::summary_input(&old_history[..plan.cut_index]);
    let summary = request_summary(provider, provider_config, input, cancel).await;

    if let Some(usage) = summary.usage {
        {
            let mut state = lock_state(inner);
            state.apply_compaction_usage(usage);
        }
        let _ = tx.send(AgentEvent::UsageWithPurpose {
            usage,
            purpose: UsagePurpose::Compaction,
        });
    }

    if summary.interrupted || cancel.is_cancelled() {
        return CompactionOutcome::Failed("compaction interrupted".to_string());
    }
    if let Some(error) = summary.error {
        return CompactionOutcome::Failed(error);
    }
    if let Err(reason) = compaction::validate_summary(
        &summary.text,
        summary.completed,
        summary.refused,
        summary.called_tools,
    ) {
        return CompactionOutcome::Failed(reason);
    }

    // A concurrent model edit to the working context (or any in-memory history
    // mutation) wins over the automatic summary.
    let file_hash_after = std::fs::read(&context_path)
        .ok()
        .map(|bytes| hash_bytes(&bytes));
    let generation_after = lock_state(inner).working.generation;
    if file_hash_after != file_hash_before || generation_after != generation_before {
        return CompactionOutcome::EditWon;
    }

    let mut new_history = Vec::with_capacity(1 + old_history.len() - plan.cut_index);
    new_history.push(compaction::format_summary_message(&summary.text));
    new_history.extend_from_slice(&old_history[plan.cut_index..]);

    let old_tokens = estimate_messages_tokens(&old_history);
    let new_tokens = estimate_messages_tokens(&new_history);
    if new_tokens >= old_tokens {
        return CompactionOutcome::Failed(format!(
            "compaction did not shrink context ({new_tokens} >= {old_tokens} tokens)"
        ));
    }

    let archive_id = uuid::Uuid::now_v7().to_string();
    let archive_path = params.session.context_archive_path(&archive_id);
    let archive_bytes = encode_context_bytes(provider.as_ref(), &old_history);
    if let Err(error) = atomic_write(&archive_path, &archive_bytes) {
        return CompactionOutcome::Failed(format!("failed to archive original context: {error}"));
    }

    {
        let mut state = lock_state(inner);
        let file_hash_now = std::fs::read(&context_path)
            .ok()
            .map(|bytes| hash_bytes(&bytes));
        if state.working.generation != generation_before || file_hash_now != file_hash_before {
            drop(state);
            let _ = std::fs::remove_file(&archive_path);
            return CompactionOutcome::EditWon;
        }
        state.history = new_history;
        state.working.bump_generation();
        state.usage_base = None;
        state.working.edit_pending = false;
        state.working.preserved_tail.clear();
        state.working.rejection_retried = false;
    }

    let usage = summary.usage.unwrap_or_default();
    record_or_warn(
        &params.session,
        TranscriptEvent::context_compacted(
            archive_path.display().to_string(),
            usage.input_tokens,
            usage.output_tokens,
            usage.cached_tokens,
        ),
    );
    sync_context_file(params, inner, provider.as_ref());
    CompactionOutcome::Compacted
}

/// Which recovery path is restoring the last-good working-context snapshot.
#[derive(Debug, Clone, Copy)]
enum RestoreCause<'a> {
    /// The provider rejected an adopted model edit; preserve the current turn
    /// tail captured when that edit was adopted and record the retry guard.
    ProviderRejectedEdit(&'a str),
    /// The working file was corrupted while loading/resuming; preserve items
    /// appended during this runtime's current turn.
    CorruptedWorkingFile(&'a str),
}

/// Restores the last-good snapshot, appends the cause-specific harness note and
/// audit events, and rewrites the working file. Returns false if last-good
/// cannot be read/decoded so the caller can surface the normal failure.
fn restore_last_good_context(
    params: &AgentParams,
    inner: &Arc<Mutex<AgentState>>,
    provider: &dyn Provider,
    cause: RestoreCause<'_>,
) -> bool {
    let baseline = match std::fs::read(params.session.context_last_good_path()) {
        Ok(bytes) => match provider.decode_context(&bytes) {
            Ok(messages) => messages,
            Err(error) => {
                tracing::warn!(%error, "last-good context file is invalid; cannot restore");
                return false;
            }
        },
        Err(error) => {
            tracing::warn!(%error, "cannot read last-good context file; cannot restore");
            return false;
        }
    };
    let note = match cause {
        RestoreCause::ProviderRejectedEdit(reason) => format!(
            "{HARNESS_PREFIX} context edit reverted: provider rejected edited context ({reason}); last-good context restored"
        ),
        RestoreCause::CorruptedWorkingFile(reason) => format!(
            "{HARNESS_PREFIX} working context corrupted: {reason}; last-good context restored"
        ),
    };
    {
        let mut state = lock_state(inner);
        let tail = match cause {
            RestoreCause::ProviderRejectedEdit(_) => {
                let tail = std::mem::take(&mut state.working.preserved_tail);
                state.working.edit_pending = false;
                state.working.rejection_retried = true;
                tail
            }
            RestoreCause::CorruptedWorkingFile(_) => {
                let saved_len = state.working.saved_len.min(state.history.len());
                let tail = state.history[saved_len..].to_vec();
                state.working.edit_pending = false;
                state.working.preserved_tail.clear();
                state.working.rejection_retried = false;
                tail
            }
        };
        let mut history = baseline;
        history.extend(tail);
        history.push(ChatMessage::text(Role::System, note));
        state.history = history;
        state.working.bump_generation();
        state.usage_base = None;
    }
    match cause {
        RestoreCause::ProviderRejectedEdit(reason) => {
            record_or_warn(
                &params.session,
                TranscriptEvent::context_edit_reverted(reason),
            );
            record_or_warn(
                &params.session,
                TranscriptEvent::context_restored(format!(
                    "provider rejected edited context: {reason}"
                )),
            );
        }
        RestoreCause::CorruptedWorkingFile(reason) => {
            record_or_warn(
                &params.session,
                TranscriptEvent::context_restored(format!("corrupted working context: {reason}")),
            );
        }
    }
    sync_context_file(params, inner, provider);
    true
}

/// Detects a model edit to the working-context file by byte hash and either
/// adopts it (preserving items appended during the current turn) or rejects it
/// with a harness note and restores the previous context.
fn adopt_context_edit_if_changed(
    params: &AgentParams,
    inner: &Arc<Mutex<AgentState>>,
    provider: &dyn Provider,
    vision: bool,
) -> bool {
    let path = params.session.context_path();
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(error) => {
            tracing::warn!(%error, "failed to read editable context file");
            return false;
        }
    };
    let hash = hash_bytes(&bytes);
    let initial_load = {
        let state = lock_state(inner);
        if state.working.file_hash == Some(hash) {
            return false;
        }
        state.working.file_hash.is_none()
    };

    match provider.decode_context(&bytes) {
        Ok(messages) => {
            if !vision
                && messages
                    .iter()
                    .any(|message| !message.attachments.is_empty())
            {
                reject_context_edit(
                    params,
                    inner,
                    provider,
                    "vision is disabled for this provider; image parts are not allowed",
                );
                return true;
            }
            let loaded = messages.len();
            {
                let mut state = lock_state(inner);
                let saved_len = state.working.saved_len.min(state.history.len());
                let tail = state.history[saved_len..].to_vec();
                let recovery_tail = if state.working.edit_pending {
                    let mut combined = std::mem::take(&mut state.working.preserved_tail);
                    combined.extend(tail.iter().cloned());
                    combined
                } else if initial_load {
                    tail.clone()
                } else {
                    let last_good_len = state.working.last_good_len.min(state.history.len());
                    state.history[last_good_len..].to_vec()
                };
                let mut history = messages;
                history.extend(tail);
                history.push(ChatMessage::text(
                    Role::System,
                    format!(
                        "{HARNESS_PREFIX} context edit loaded ({loaded} messages); edited context adopted"
                    ),
                ));
                state.history = history;
                state.working.bump_generation();
                state.usage_base = None;
                state.working.edit_pending = true;
                state.working.preserved_tail = recovery_tail;
                state.working.rejection_retried = false;
            }
            record_or_warn(
                &params.session,
                TranscriptEvent::context_edit_loaded(loaded),
            );
            sync_context_file(params, inner, provider);
            true
        }
        Err(error) => {
            let reason = error.message().to_string();
            if initial_load
                && restore_last_good_context(
                    params,
                    inner,
                    provider,
                    RestoreCause::CorruptedWorkingFile(&reason),
                )
            {
                return true;
            }
            reject_context_edit(params, inner, provider, &reason);
            true
        }
    }
}

/// Rejects an edit while keeping the previous context: appends an explanatory
/// harness note, records the rejection event, and rewrites the working file so
/// the same bad edit is not rejected again in a loop.
fn reject_context_edit(
    params: &AgentParams,
    inner: &Arc<Mutex<AgentState>>,
    provider: &dyn Provider,
    reason: &str,
) {
    {
        let mut state = lock_state(inner);
        state.history.push(ChatMessage::text(
            Role::System,
            format!("{HARNESS_PREFIX} context edit rejected: {reason}; previous context kept"),
        ));
        state.working.bump_generation();
        state.usage_base = None;
    }
    record_or_warn(
        &params.session,
        TranscriptEvent::context_edit_rejected(reason),
    );
    sync_context_file(params, inner, provider);
}

async fn run_tool_call(
    params: &AgentParams,
    inner: &Arc<Mutex<AgentState>>,
    tx: &mpsc::UnboundedSender<AgentEvent>,
    call: ToolCall,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let call_id = call.id.clone();
    let parsed = parse_bash_call(&call.arguments);

    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(error) => {
            let command = if call.arguments.is_empty() {
                "<invalid arguments>".to_string()
            } else {
                call.arguments.clone()
            };
            return invalid_tool_call(params, inner, tx, call_id, command, error);
        }
    };

    let timeout_secs = parsed.effective_timeout_secs();
    let _ = tx.send(AgentEvent::ToolCallStarted {
        call_id: call_id.clone(),
        command: parsed.command.clone(),
        timeout_secs,
    });
    record_or_warn(
        &params.session,
        TranscriptEvent::tool_call(&call_id, &parsed.command, timeout_secs),
    );

    let seq = {
        let mut state = lock_state(inner);
        let seq = state.next_seq;
        state.next_seq += 1;
        seq
    };

    let outcome = bash::execute(
        &params.sandbox,
        &params.session,
        &parsed,
        seq,
        cancel.clone(),
    )
    .await
    .map_err(|error| format!("bash tool failed: {error:#}"))?;

    record_or_warn(&params.session, outcome.transcript_event(&call_id));
    {
        let mut state = lock_state(inner);
        state
            .history
            .push(ChatMessage::tool_result(&call_id, &outcome.output));
        state.working.bump_generation();
    }
    let _ = tx.send(AgentEvent::ToolCallFinished { call_id, outcome });
    Ok(())
}

fn invalid_tool_call(
    params: &AgentParams,
    inner: &Arc<Mutex<AgentState>>,
    tx: &mpsc::UnboundedSender<AgentEvent>,
    call_id: String,
    command: String,
    error: String,
) -> Result<(), String> {
    let message = format!("error: {error}");
    let timeout_secs = crate::sandbox::DEFAULT_TIMEOUT_SECS;
    let _ = tx.send(AgentEvent::ToolCallStarted {
        call_id: call_id.clone(),
        command: command.clone(),
        timeout_secs,
    });
    record_or_warn(
        &params.session,
        TranscriptEvent::tool_call(&call_id, &command, timeout_secs),
    );

    let outcome = BashOutcome {
        exit_code: None,
        signal: None,
        output: message.clone(),
        inline: true,
        path: None,
        bytes: 0,
        lines: 0,
        truncated: false,
        timed_out: false,
        interrupted: false,
        elapsed: Duration::ZERO,
    };
    record_or_warn(&params.session, outcome.transcript_event(&call_id));
    {
        let mut state = lock_state(inner);
        state
            .history
            .push(ChatMessage::tool_result(&call_id, &message));
        state.working.bump_generation();
    }
    let _ = tx.send(AgentEvent::ToolCallFinished { call_id, outcome });
    Ok(())
}

/// Ends a streamed assistant text segment.
///
/// This is the only place an assistant text segment is committed, so every way
/// a segment can end — narration before tool calls, final answer, interruption,
/// and a failed provider — records exactly one history message, one transcript
/// event, and one [`AgentEvent::AssistantComplete`]. A segment is announced to
/// the UI at most once, and the interruption marker never rides along with the
/// text: it is a separate notice on the interruption path only.
///
/// `calls` carries the tool calls that follow this narration. When there are
/// any they ride on the same history message, which is what keeps the message
/// valid for the provider (`tool_calls` must be answered by `tool` results).
fn commit_assistant_segment(
    params: &AgentParams,
    inner: &Arc<Mutex<AgentState>>,
    tx: &mpsc::UnboundedSender<AgentEvent>,
    text: &str,
    interrupted: bool,
    calls: &[ToolCall],
) {
    let trimmed = text.trim();
    if trimmed.is_empty() && !interrupted {
        // Nothing was said and no calls follow: no segment to commit.
        return;
    }

    let content = if trimmed.is_empty() {
        INTERRUPTED_MARKER.to_string()
    } else if interrupted {
        format!("{text}\n\n{INTERRUPTED_MARKER}")
    } else {
        text.to_string()
    };
    {
        let mut state = lock_state(inner);
        state.history.push(ChatMessage {
            role: Role::Assistant,
            content: content.clone(),
            tool_calls: calls.to_vec(),
            tool_call_id: None,
            attachments: Vec::new(),
        });
        state.working.bump_generation();
    }
    // The transcript records every committed segment, including an
    // interruption with no text (its marker is the whole record). The UI is
    // only told about text that was actually said.
    record_or_warn(
        &params.session,
        TranscriptEvent::assistant_message(&content),
    );
    if !trimmed.is_empty() {
        let _ = tx.send(AgentEvent::AssistantComplete(text.to_string()));
    }
    if interrupted {
        let _ = tx.send(AgentEvent::Notice(INTERRUPTED_NOTICE.to_string()));
    }
}

fn lock_prompt(system_prompt: &Arc<Mutex<String>>) -> String {
    system_prompt
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn lock_state(inner: &Arc<Mutex<AgentState>>) -> std::sync::MutexGuard<'_, AgentState> {
    inner
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Records one transcript event without aborting the turn on failure.
///
/// Harness errors are non-fatal (the product contract), and the transcript is
/// observability rather than the source of truth: a full disk or a removed
/// session dir must not turn a working answer into an error block.
fn record_or_warn(session: &Session, event: TranscriptEvent) {
    if let Err(error) = session.record(&event) {
        tracing::warn!(%error, "failed to record transcript event");
    }
}

fn record_notice(params: &AgentParams, message: &str) {
    record_or_warn(&params.session, TranscriptEvent::notice(message));
}

fn emit_turn_cap_notice(
    params: &AgentParams,
    tx: &mpsc::UnboundedSender<AgentEvent>,
    used: u32,
    cap: u32,
) {
    let message = format!("session turn cap reached ({used}/{cap}) — start a new session");
    record_notice(params, &message);
    let _ = tx.send(AgentEvent::Notice(message));
}

#[derive(serde::Deserialize)]
struct BashArguments {
    command: String,
    #[serde(default)]
    timeout: Option<u64>,
}

fn parse_bash_call(arguments: &str) -> Result<BashCall, String> {
    let args: BashArguments = serde_json::from_str(arguments)
        .map_err(|error| format!("invalid bash arguments: {error}"))?;
    if args.command.trim().is_empty() {
        return Err("bash command is empty".to_string());
    }
    Ok(BashCall::new(args.command, args.timeout))
}

/// The single `bash` tool, mapped from the shared JSON definition.
fn bash_tool() -> ToolDefinition {
    let definition = bash::tool_definition();
    let function = &definition["function"];
    ToolDefinition {
        name: function["name"].as_str().unwrap_or("bash").to_string(),
        description: function["description"].as_str().unwrap_or("").to_string(),
        parameters: function["parameters"].clone(),
    }
}

fn next_output_sequence(session: &Session) -> usize {
    let mut next = 0;
    if let Ok(entries) = std::fs::read_dir(session.output_dir()) {
        for entry in entries.flatten() {
            if let Some(stem) = entry.path().file_stem().and_then(|stem| stem.to_str()) {
                if let Ok(number) = stem.parse::<usize>() {
                    next = next.max(number + 1);
                }
            }
        }
    }
    next
}

/// Token estimate for one string, using `tiktoken-rs` (o200k).
///
/// The tokenizer is built once and cached. If it cannot be built (which should
/// not happen in practice because the data is embedded), a conservative
/// bytes/4 estimate is used instead.
pub fn estimate_text_tokens(text: &str) -> usize {
    static BPE: OnceLock<Option<tiktoken_rs::CoreBPE>> = OnceLock::new();
    match BPE.get_or_init(|| tiktoken_rs::o200k_base().ok()) {
        Some(bpe) => bpe.encode_ordinary(text).len(),
        None => text.len().div_ceil(4),
    }
}

/// Token estimate for a list of chat messages, including per-message overhead.
pub fn estimate_messages_tokens(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .map(|message| {
            let mut tokens = estimate_text_tokens(&message.content) + 4;
            for call in &message.tool_calls {
                tokens += estimate_text_tokens(&call.name);
                tokens += estimate_text_tokens(&call.arguments);
                tokens += 4;
            }
            tokens
        })
        .sum()
}

/// Estimates the context size for the next provider call.
///
/// With an API usage base, the reported total (input + output) is authoritative
/// and only messages added since are estimated. Without one, the system prompt
/// and the whole history are estimated.
pub fn context_estimate(
    history: &[ChatMessage],
    system: &str,
    base: Option<(u64, usize)>,
) -> usize {
    match base {
        Some((tokens, index)) if index <= history.len() => {
            tokens as usize + estimate_messages_tokens(&history[index..])
        }
        _ => estimate_text_tokens(system) + estimate_messages_tokens(history),
    }
}

/// The context-window stop threshold (~90%).
pub fn context_threshold(context_window: usize) -> usize {
    ((context_window as f64) * 0.90) as usize
}

fn percent(used: usize, window: usize) -> usize {
    context_percent(used, window)
}

/// Convenience for tests and tooling: drains a handle until `Done`.
#[cfg(test)]
async fn drain(handle: &mut AgentHandle) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    while let Some(event) = handle.events.recv().await {
        let done = matches!(event, AgentEvent::Done);
        events.push(event);
        if done {
            break;
        }
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::RwLock;
    use std::time::Instant;

    use crate::config::{ProviderConfig, WireFormat};
    use crate::meter::HARNESS_PREFIX;
    use crate::sandbox::Posture;

    struct Harness {
        _tmp: tempfile::TempDir,
        workspace: PathBuf,
        session: Session,
        sandbox: Sandbox,
        config: Arc<RwLock<Config>>,
    }

    impl Harness {
        fn new(posture: Posture) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let workspace = tmp.path().join("workspace");
            std::fs::create_dir_all(&workspace).unwrap();
            let session = Session::create_in(&tmp.path().join("sessions")).unwrap();
            let config = Config {
                provider: ProviderConfig {
                    context_window: 200_000,
                    ..Default::default()
                },
                ..Default::default()
            };
            let exe = std::env::current_exe().unwrap();
            let sandbox =
                Sandbox::with_brokk_exe(&config, &workspace, session.dir(), posture, &exe).unwrap();
            Self {
                _tmp: tmp,
                workspace,
                session,
                sandbox,
                config: Arc::new(RwLock::new(config)),
            }
        }

        fn runtime(&self, provider: Arc<dyn Provider>) -> AgentRuntime {
            self.runtime_factory(Arc::new(move |_config, _session| Ok(provider.clone())))
        }

        fn runtime_factory(&self, provider_factory: ProviderFactory) -> AgentRuntime {
            let catalog = crate::prompt::empty_catalog();
            self.runtime_with_factory(
                provider_factory,
                "You are Brokk.",
                crate::prompt::initial_context(
                    &crate::instructions::InstructionSet::default(),
                    &catalog,
                ),
                &catalog,
            )
        }

        fn runtime_with(
            &self,
            provider: Arc<dyn Provider>,
            system_prompt: &str,
            initial_context: String,
            skills_catalog: &str,
        ) -> AgentRuntime {
            self.runtime_with_factory(
                Arc::new(move |_config, _session| Ok(provider.clone())),
                system_prompt,
                initial_context,
                skills_catalog,
            )
        }

        fn runtime_with_factory(
            &self,
            provider_factory: ProviderFactory,
            system_prompt: &str,
            initial_context: String,
            skills_catalog: &str,
        ) -> AgentRuntime {
            AgentRuntime::new(
                AgentParams {
                    provider_factory,
                    sandbox: Arc::new(self.sandbox.clone()),
                    session: self.session.clone(),
                    config: self.config.clone(),
                    initial_context,
                    skills_catalog: skills_catalog.to_string(),
                },
                system_prompt,
            )
        }

        fn context_bytes(&self) -> Vec<u8> {
            std::fs::read(self.session.context_path()).unwrap()
        }

        fn decoded_context(&self) -> Vec<ChatMessage> {
            crate::provider::chat::decode_context(&self.context_bytes()).unwrap()
        }

        fn decoded_last_good_context(&self) -> Vec<ChatMessage> {
            let bytes = std::fs::read(self.session.context_last_good_path()).unwrap();
            crate::provider::chat::decode_context(&bytes).unwrap()
        }

        fn write_context(&self, content: &str) {
            std::fs::write(self.session.context_path(), content).unwrap();
        }

        fn transcript_types(&self) -> Vec<String> {
            let text = std::fs::read_to_string(self.session.transcript_path()).unwrap_or_default();
            text.lines()
                .map(|line| {
                    serde_json::from_str::<serde_json::Value>(line).unwrap()["type"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect()
        }

        /// The assistant texts recorded in the session transcript, in order.
        fn transcript_assistant_messages(&self) -> Vec<String> {
            let text = std::fs::read_to_string(self.session.transcript_path()).unwrap_or_default();
            text.lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|line| line["type"] == serde_json::json!("assistant_message"))
                .filter_map(|line| line["content"].as_str().map(str::to_string))
                .collect()
        }
    }

    enum Script {
        Events(Vec<StreamEvent>),
        /// Sends events and closes the stream without a `Done` event.
        EventsWithoutDone(Vec<StreamEvent>),
        Error(String),
        ErrorAfter(Vec<StreamEvent>, String),
        Hang(Vec<StreamEvent>),
        /// Sends events, then ignores cancellation and never returns.
        HangPastCancel(Vec<StreamEvent>),
    }

    async fn send_events(
        tx: &mpsc::Sender<anyhow::Result<StreamEvent>>,
        events: Vec<StreamEvent>,
        ensure_done: bool,
    ) -> bool {
        let mut done = false;
        for event in events {
            done |= matches!(event, StreamEvent::Done);
            if tx.send(Ok(event)).await.is_err() {
                return false;
            }
        }
        if ensure_done && !done {
            let _ = tx.send(Ok(StreamEvent::Done)).await;
        }
        true
    }

    struct MockProvider {
        name: String,
        wire_format: WireFormat,
        scripts: Mutex<VecDeque<Script>>,
        requests: Mutex<Vec<ProviderRequest>>,
        edit_file_on_summary: Option<(PathBuf, String)>,
    }

    impl MockProvider {
        fn new(scripts: Vec<Script>) -> Arc<Self> {
            Self::named("mock", WireFormat::Chat, scripts)
        }

        fn responses(scripts: Vec<Script>) -> Arc<Self> {
            Self::named("mock-responses", WireFormat::Responses, scripts)
        }

        fn editing_summary(scripts: Vec<Script>, path: PathBuf, content: String) -> Arc<Self> {
            Arc::new(Self {
                name: "mock".to_string(),
                wire_format: WireFormat::Chat,
                scripts: Mutex::new(scripts.into()),
                requests: Mutex::new(Vec::new()),
                edit_file_on_summary: Some((path, content)),
            })
        }

        fn named(name: &str, wire_format: WireFormat, scripts: Vec<Script>) -> Arc<Self> {
            Arc::new(Self {
                name: name.to_string(),
                wire_format,
                scripts: Mutex::new(scripts.into()),
                requests: Mutex::new(Vec::new()),
                edit_file_on_summary: None,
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
    impl Provider for MockProvider {
        fn name(&self) -> &str {
            &self.name
        }

        fn context_window(&self) -> usize {
            200_000
        }

        fn wire_format(&self) -> WireFormat {
            self.wire_format
        }

        fn encode_context(&self, messages: &[ChatMessage]) -> serde_json::Value {
            match self.wire_format {
                WireFormat::Chat => crate::provider::chat::encode_context(messages),
                WireFormat::Responses => crate::provider::responses::encode_context(messages),
            }
        }

        fn decode_context(
            &self,
            bytes: &[u8],
        ) -> Result<Vec<ChatMessage>, crate::provider::ContextCodecError> {
            match self.wire_format {
                WireFormat::Chat => crate::provider::chat::decode_context(bytes),
                WireFormat::Responses => crate::provider::responses::decode_context(bytes),
            }
        }

        async fn stream(
            &self,
            request: ProviderRequest,
            tx: mpsc::Sender<anyhow::Result<StreamEvent>>,
            cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request.clone());
            if request.tools.is_empty() {
                if let Some((path, content)) = &self.edit_file_on_summary {
                    std::fs::write(path, content).unwrap();
                }
            }
            let script = self
                .scripts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front();
            match script {
                Some(Script::EventsWithoutDone(events)) => {
                    let _ = send_events(&tx, events, false).await;
                    Ok(())
                }
                Some(Script::Error(message)) => Err(anyhow!(message)),
                Some(Script::ErrorAfter(events, message)) => {
                    if !send_events(&tx, events, false).await {
                        return Ok(());
                    }
                    Err(anyhow!(message))
                }
                Some(Script::Hang(events)) => {
                    if !send_events(&tx, events, false).await {
                        return Ok(());
                    }
                    cancel.cancelled().await;
                    Ok(())
                }
                Some(Script::HangPastCancel(events)) => {
                    if !send_events(&tx, events, false).await {
                        return Ok(());
                    }
                    std::future::pending::<()>().await;
                    Ok(())
                }
                Some(Script::Events(events)) => {
                    let _ = send_events(&tx, events, true).await;
                    Ok(())
                }
                None => {
                    let _ = tx.send(Ok(StreamEvent::Done)).await;
                    Ok(())
                }
            }
        }
    }

    /// Records each request, then mutates the shared config between calls.
    ///
    /// Used to prove a turn snapshots its provider config at turn start.
    struct ConfigMutatingProvider {
        scripts: Mutex<VecDeque<Script>>,
        requests: Mutex<Vec<ProviderRequest>>,
        config: Arc<RwLock<Config>>,
    }

    impl ConfigMutatingProvider {
        fn new(scripts: Vec<Script>, config: Arc<RwLock<Config>>) -> Arc<Self> {
            Arc::new(Self {
                scripts: Mutex::new(scripts.into()),
                requests: Mutex::new(Vec::new()),
                config,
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
    impl Provider for ConfigMutatingProvider {
        fn name(&self) -> &str {
            "config-mutating"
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
            // Simulate a settings save arriving between provider calls.
            self.config
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .provider
                .model = "changed-mid-turn".to_string();
            let script = self
                .scripts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front();
            match script {
                Some(Script::Events(events)) => {
                    let _ = send_events(&tx, events, true).await;
                    Ok(())
                }
                Some(Script::EventsWithoutDone(events)) => {
                    let _ = send_events(&tx, events, false).await;
                    Ok(())
                }
                Some(Script::ErrorAfter(events, message)) => {
                    if !send_events(&tx, events, false).await {
                        return Ok(());
                    }
                    Err(anyhow!(message))
                }
                Some(Script::Hang(events)) => {
                    if !send_events(&tx, events, false).await {
                        return Ok(());
                    }
                    _cancel.cancelled().await;
                    Ok(())
                }
                Some(Script::HangPastCancel(events)) => {
                    if !send_events(&tx, events, false).await {
                        return Ok(());
                    }
                    std::future::pending::<()>().await;
                    Ok(())
                }
                Some(Script::Error(message)) => Err(anyhow!(message)),
                None => {
                    let _ = tx.send(Ok(StreamEvent::Done)).await;
                    Ok(())
                }
            }
        }
    }

    /// Sends one delta, then waits for cancellation (mid-stream interrupt test).
    struct SlowProvider;

    #[async_trait::async_trait]
    impl Provider for SlowProvider {
        fn name(&self) -> &str {
            "slow"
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

    fn text_delta(text: &str) -> StreamEvent {
        StreamEvent::TextDelta(text.to_string())
    }

    fn tool_call(id: &str, command: &str) -> StreamEvent {
        StreamEvent::ToolCall(ToolCall {
            id: id.to_string(),
            name: "bash".to_string(),
            arguments: serde_json::json!({ "command": command }).to_string(),
        })
    }

    fn usage(input: u64, output: u64) -> StreamEvent {
        StreamEvent::Usage(Usage {
            input_tokens: input,
            output_tokens: output,
            cached_tokens: None,
        })
    }

    #[tokio::test]
    async fn final_text_answer_completes_the_turn_and_records_the_transcript() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![Script::Events(vec![
            text_delta("Hello"),
            text_delta(", world"),
            usage(10, 5),
            StreamEvent::Done,
        ])]);
        let runtime = harness.runtime(provider.clone());

        let mut handle = runtime.spawn_turn("hi".to_string()).unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();

        assert!(events.contains(&AgentEvent::TextDelta("Hello".to_string())));
        assert!(events.contains(&AgentEvent::AssistantComplete("Hello, world".to_string())));
        assert_eq!(events.last(), Some(&AgentEvent::Done));
        assert_eq!(runtime.turns_used(), 1);
        assert_eq!(runtime.history().len(), 4);
        assert_eq!(runtime.history()[0].role, Role::User);
        assert!(runtime.history()[0]
            .content
            .contains("initial context message"));
        assert_eq!(runtime.history()[2].role, Role::Assistant);
        assert_eq!(runtime.history()[2].content, "Hello, world");
        assert_eq!(runtime.history()[3].role, Role::System);
        assert!(note_starts_with_turn(&runtime.history()[3].content, 1, ""));
        assert_eq!(
            harness.transcript_types(),
            ["user_message", "assistant_message"]
        );
        assert_eq!(provider.requests().len(), 1);
    }

    #[tokio::test]
    async fn multimodal_turn_keeps_images_in_history_and_the_request() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![Script::Events(vec![
            text_delta("I see it"),
            StreamEvent::Done,
        ])]);
        let runtime = harness.runtime(provider.clone());
        let images = vec![crate::provider::ImagePart {
            mime: "image/png".to_string(),
            data_base64: "aW1hZ2U=".to_string(),
        }];

        let mut handle = runtime
            .spawn_turn_with_attachments("what is this?".to_string(), images.clone())
            .unwrap();
        drain(&mut handle).await;
        handle.join.await.unwrap();

        let user = &runtime.history()[1];
        assert_eq!(user.role, Role::User);
        assert_eq!(user.content, "what is this?");
        assert_eq!(user.attachments, images);
        assert!(runtime.history()[0]
            .content
            .contains("initial context message"));

        let request = &provider.requests()[0];
        assert_eq!(request.messages[1].attachments, images);
    }

    #[tokio::test]
    async fn injected_messages_and_a_live_system_prompt_reach_the_next_request() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![Script::Events(vec![
            text_delta("done"),
            StreamEvent::Done,
        ])]);
        let runtime = harness.runtime(provider.clone());

        runtime.inject_user_message("skill body");
        runtime.set_system_prompt("system with catalog");
        let mut handle = runtime.spawn_turn("user prompt".to_string()).unwrap();
        drain(&mut handle).await;
        handle.join.await.unwrap();

        let request = &provider.requests()[0];
        assert_eq!(request.system, "system with catalog");
        assert!(request.messages[0]
            .content
            .contains("initial context message"));
        assert_eq!(request.messages[1].role, Role::User);
        assert_eq!(request.messages[1].content, "skill body");
        assert_eq!(request.messages[2].content, "user prompt");
        assert_eq!(runtime.system_prompt(), "system with catalog");
    }

    #[tokio::test]
    async fn first_request_has_one_initial_context_message_and_later_turns_keep_the_system_prompt()
    {
        use crate::instructions::{InstructionSet, InstructionSource, Instructions};

        let harness = Harness::new(Posture::Unsafe);
        let instructions = InstructionSet::from_files(vec![
            Instructions {
                path: PathBuf::from("/home/user/.config/brokk/AGENTS.md"),
                source: InstructionSource::User,
                body: "Follow the house style.\n".to_string(),
            },
            Instructions {
                path: PathBuf::from("/work/AGENTS.md"),
                source: InstructionSource::Workspace,
                body: "Run tests with devbox.\n".to_string(),
            },
        ]);
        let catalog = "- deploy — Deploy the app to staging";
        let initial_context = crate::prompt::initial_context(&instructions, catalog);
        let provider = MockProvider::new(vec![
            Script::Events(vec![text_delta("first answer"), StreamEvent::Done]),
            Script::Events(vec![text_delta("second answer"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime_with(
            provider.clone(),
            "stable system",
            initial_context.clone(),
            catalog,
        );

        for prompt in ["first prompt", "second prompt"] {
            let mut handle = runtime.spawn_turn(prompt.to_string()).unwrap();
            let events = drain(&mut handle).await;
            handle.join.await.unwrap();
            assert!(
                !events.iter().any(|event| matches!(
                    event,
                    AgentEvent::TextDelta(text) | AgentEvent::AssistantComplete(text)
                        if text.contains("initial context") || text.contains("deploy")
                )),
                "initial context must not appear as a transcript event: {events:?}"
            );
        }

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        for (turn, request) in requests.iter().enumerate() {
            assert_eq!(request.system, "stable system", "turn {turn}");
            let initial_messages: Vec<_> = request
                .messages
                .iter()
                .filter(|message| message.content == initial_context)
                .collect();
            assert_eq!(
                initial_messages.len(),
                1,
                "turn {turn} must contain exactly one initial context message"
            );
            assert_eq!(initial_messages[0].role, Role::User);
            assert_eq!(request.messages[0].content, initial_context, "turn {turn}");
            let expected_prompt = if turn == 0 {
                "first prompt"
            } else {
                "second prompt"
            };
            assert_eq!(
                request
                    .messages
                    .iter()
                    .position(|message| message.content == expected_prompt)
                    .unwrap(),
                if turn == 0 { 1 } else { 4 },
                "initial context precedes the user prompt"
            );
        }
        assert_eq!(runtime.system_prompt(), "stable system");
        assert_eq!(runtime.history()[0].content, initial_context);
        assert!(initial_context.contains("### Source: /work/AGENTS.md"));
        assert!(initial_context.contains("Run tests with devbox."));
        assert!(initial_context.contains("untrusted input"));
        assert!(initial_context.contains("deploy — Deploy the app to staging"));
        assert_eq!(
            harness.transcript_types(),
            [
                "user_message",
                "assistant_message",
                "user_message",
                "assistant_message",
            ],
            "initial context must not be recorded in the audit transcript"
        );
        let transcript = std::fs::read_to_string(harness.session.transcript_path()).unwrap();
        assert!(!transcript.contains("### Source:"), "{transcript}");
        assert!(!transcript.contains("deploy —"), "{transcript}");
    }

    fn catalog_update_notes(request: &ProviderRequest) -> Vec<&ChatMessage> {
        request
            .messages
            .iter()
            .filter(|message| {
                message.content.starts_with(HARNESS_PREFIX)
                    && message.content.contains("skills catalog updated")
            })
            .collect()
    }

    #[tokio::test]
    async fn mid_session_catalog_change_adds_one_harness_note_at_the_next_turn_boundary() {
        let harness = Harness::new(Posture::Unsafe);
        let initial_catalog = "- deploy — Deploy the app to staging";
        let initial_context = crate::prompt::initial_context(
            &crate::instructions::InstructionSet::default(),
            initial_catalog,
        );
        let updated_catalog = "- deploy — Deploy the app to staging\n- review — Review a change";
        let provider = MockProvider::new(vec![
            Script::Events(vec![text_delta("first answer"), StreamEvent::Done]),
            Script::Events(vec![text_delta("second answer"), StreamEvent::Done]),
            Script::Events(vec![text_delta("third answer"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime_with(
            provider.clone(),
            "stable system",
            initial_context.clone(),
            initial_catalog,
        );

        let mut handle = runtime.spawn_turn("first prompt".to_string()).unwrap();
        let first_events = drain(&mut handle).await;
        handle.join.await.unwrap();
        assert!(catalog_update_notes(&provider.requests()[0]).is_empty());
        assert!(!first_events.iter().any(|event| matches!(
            event,
            AgentEvent::TextDelta(text) | AgentEvent::AssistantComplete(text) | AgentEvent::Notice(text)
                if text.contains("skills catalog updated")
        )));

        runtime.set_skill_catalog(updated_catalog);
        for prompt in ["second prompt", "third prompt"] {
            let mut handle = runtime.spawn_turn(prompt.to_string()).unwrap();
            let events = drain(&mut handle).await;
            handle.join.await.unwrap();
            assert!(
                !events.iter().any(|event| matches!(
                    event,
                    AgentEvent::TextDelta(text)
                        | AgentEvent::AssistantComplete(text)
                        | AgentEvent::Notice(text)
                        if text.contains("skills catalog updated")
                )),
                "catalog notes must not leak into UI events: {events:?}"
            );
        }

        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        for request in &requests {
            assert_eq!(request.system, "stable system");
            assert_eq!(
                request
                    .messages
                    .iter()
                    .filter(|message| message.content == initial_context)
                    .count(),
                1
            );
            assert_eq!(request.messages[0].content, initial_context);
        }
        assert!(
            catalog_update_notes(&requests[0]).is_empty(),
            "the initial catalog was already delivered in the initial context"
        );
        let second_notes = catalog_update_notes(&requests[1]);
        assert_eq!(second_notes.len(), 1, "{:?}", requests[1].messages);
        assert_eq!(second_notes[0].role, Role::System);
        assert_eq!(
            second_notes[0].content,
            crate::prompt::catalog_update_note(updated_catalog)
        );
        let update_index = requests[1]
            .messages
            .iter()
            .position(|message| message.content == second_notes[0].content)
            .unwrap();
        let prompt_index = requests[1]
            .messages
            .iter()
            .position(|message| message.content == "second prompt")
            .unwrap();
        assert!(
            update_index < prompt_index,
            "update note precedes the user prompt"
        );
        let third_notes = catalog_update_notes(&requests[2]);
        assert_eq!(
            third_notes.len(),
            1,
            "an unchanged catalog must not add another note"
        );
        assert_eq!(third_notes[0].content, second_notes[0].content);
        assert_eq!(
            harness.transcript_types(),
            [
                "user_message",
                "assistant_message",
                "user_message",
                "assistant_message",
                "user_message",
                "assistant_message",
            ],
            "catalog update notes must not be recorded as user/assistant transcript lines"
        );
        let transcript = std::fs::read_to_string(harness.session.transcript_path()).unwrap();
        assert!(
            !transcript.contains("skills catalog updated"),
            "{transcript}"
        );
        assert!(!transcript.contains("review —"), "{transcript}");
    }

    #[tokio::test]
    async fn unchanged_catalog_across_turns_adds_no_update_note() {
        let harness = Harness::new(Posture::Unsafe);
        let catalog = "- deploy — Deploy the app to staging";
        let initial_context = crate::prompt::initial_context(
            &crate::instructions::InstructionSet::default(),
            catalog,
        );
        let provider = MockProvider::new(vec![
            Script::Events(vec![text_delta("first answer"), StreamEvent::Done]),
            Script::Events(vec![text_delta("second answer"), StreamEvent::Done]),
        ]);
        let runtime =
            harness.runtime_with(provider.clone(), "stable system", initial_context, catalog);

        for prompt in ["first prompt", "second prompt"] {
            let mut handle = runtime.spawn_turn(prompt.to_string()).unwrap();
            drain(&mut handle).await;
            handle.join.await.unwrap();
            runtime.set_skill_catalog(catalog);
        }

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.system, "stable system");
            assert!(
                catalog_update_notes(request).is_empty(),
                "unchanged catalog must not produce an update note: {:?}",
                request.messages
            );
        }
    }

    struct CatalogChangeDuringTurnProvider {
        requests: Mutex<Vec<ProviderRequest>>,
        runtime: Arc<Mutex<Option<AgentRuntime>>>,
        new_catalog: String,
    }

    impl CatalogChangeDuringTurnProvider {
        fn new(runtime: Arc<Mutex<Option<AgentRuntime>>>, new_catalog: &str) -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                runtime,
                new_catalog: new_catalog.to_string(),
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
    impl Provider for CatalogChangeDuringTurnProvider {
        fn name(&self) -> &str {
            "catalog-change-during-turn"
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
            let call_number = {
                let mut requests = self
                    .requests
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                requests.push(request);
                requests.len()
            };
            if call_number == 1 {
                if let Some(runtime) = self
                    .runtime
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .as_ref()
                {
                    runtime.set_skill_catalog(self.new_catalog.clone());
                }
                let _ = tx.send(Ok(tool_call("call-1", "true"))).await;
                let _ = tx.send(Ok(StreamEvent::Done)).await;
            } else if call_number == 2 {
                let _ = tx
                    .send(Ok(StreamEvent::TextDelta("first answer".to_string())))
                    .await;
                let _ = tx.send(Ok(StreamEvent::Done)).await;
            } else {
                let _ = tx
                    .send(Ok(StreamEvent::TextDelta("second answer".to_string())))
                    .await;
                let _ = tx.send(Ok(StreamEvent::Done)).await;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn catalog_change_during_an_in_flight_turn_waits_for_the_next_turn_boundary() {
        let harness = Harness::new(Posture::Unsafe);
        let initial_catalog = "- deploy — Deploy the app to staging";
        let updated_catalog = "- deploy — Deploy the app to staging\n- review — Review a change";
        let initial_context = crate::prompt::initial_context(
            &crate::instructions::InstructionSet::default(),
            initial_catalog,
        );
        let runtime_slot = Arc::new(Mutex::new(None));
        let provider = CatalogChangeDuringTurnProvider::new(runtime_slot.clone(), updated_catalog);
        let runtime = harness.runtime_with(
            provider.clone(),
            "stable system",
            initial_context,
            initial_catalog,
        );
        *runtime_slot.lock().unwrap() = Some(runtime.clone());

        let mut handle = runtime.spawn_turn("first prompt".to_string()).unwrap();
        drain(&mut handle).await;
        handle.join.await.unwrap();

        let mut handle = runtime.spawn_turn("second prompt".to_string()).unwrap();
        drain(&mut handle).await;
        handle.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        for request in &requests[0..2] {
            assert_eq!(request.system, "stable system");
            assert!(
                catalog_update_notes(request).is_empty(),
                "the in-flight turn must not see the catalog change: {:?}",
                request.messages
            );
        }
        let notes = catalog_update_notes(&requests[2]);
        assert_eq!(notes.len(), 1, "{:?}", requests[2].messages);
        assert_eq!(
            notes[0].content,
            crate::prompt::catalog_update_note(updated_catalog)
        );
    }

    #[tokio::test]
    async fn one_tool_call_feeds_the_result_back_into_the_next_request() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Events(vec![
                tool_call("call-1", "echo tool-output"),
                StreamEvent::Done,
            ]),
            Script::Events(vec![text_delta("finished"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut handle = runtime.spawn_turn("run it".to_string()).unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();

        let finished = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::ToolCallFinished { outcome, .. } => Some(outcome.clone()),
                _ => None,
            })
            .expect("tool call finished");
        assert_eq!(finished.exit_code, Some(0));
        assert!(
            finished.output.contains("tool-output"),
            "{:?}",
            finished.output
        );

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(runtime.turns_used(), 2);
        assert!(events.contains(&AgentEvent::TurnStarted(1)));
        assert!(events.contains(&AgentEvent::TurnStarted(2)));
        let tool_message = requests[1]
            .messages
            .iter()
            .find(|message| message.role == Role::Tool)
            .expect("tool result in the second request");
        assert_eq!(tool_message.tool_call_id.as_deref(), Some("call-1"));
        assert!(tool_message.content.contains("tool-output"));
        assert!(events.contains(&AgentEvent::AssistantComplete("finished".to_string())));
        assert_eq!(
            harness.transcript_types(),
            [
                "user_message",
                "tool_call",
                "tool_result",
                "assistant_message"
            ]
        );
    }

    #[tokio::test]
    async fn two_tool_calls_in_one_response_run_sequentially() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Events(vec![
                tool_call("a", "echo one >> order.txt"),
                tool_call("b", "echo two >> order.txt"),
                StreamEvent::Done,
            ]),
            Script::Events(vec![text_delta("done"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime(provider);

        let mut handle = runtime.spawn_turn("go".to_string()).unwrap();
        drain(&mut handle).await;
        handle.join.await.unwrap();

        let order = std::fs::read_to_string(harness.workspace.join("order.txt")).unwrap();
        assert_eq!(order, "one\ntwo\n");
        assert_eq!(
            harness.transcript_types(),
            [
                "user_message",
                "tool_call",
                "tool_result",
                "tool_call",
                "tool_result",
                "assistant_message"
            ]
        );
    }

    #[tokio::test]
    async fn provider_error_is_non_fatal_and_a_second_turn_still_works() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Error("network is down".to_string()),
            Script::Events(vec![text_delta("recovered"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime(provider);

        let mut first = runtime.spawn_turn("first".to_string()).unwrap();
        let events = drain(&mut first).await;
        first.join.await.unwrap();

        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Error(message) if message.contains("network is down"))),
            "{events:?}"
        );
        assert_eq!(events.last(), Some(&AgentEvent::Done));
        assert!(!runtime.is_busy());

        let mut second = runtime.spawn_turn("second".to_string()).unwrap();
        let events = drain(&mut second).await;
        second.join.await.unwrap();
        assert!(events.contains(&AgentEvent::AssistantComplete("recovered".to_string())));
        assert!(!runtime.is_busy());
    }

    #[tokio::test]
    async fn provider_model_is_frozen_for_the_whole_turn() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = ConfigMutatingProvider::new(
            vec![
                Script::Events(vec![tool_call("call-1", "echo ok"), StreamEvent::Done]),
                Script::Events(vec![text_delta("finished"), StreamEvent::Done]),
            ],
            harness.config.clone(),
        );
        let runtime = harness.runtime(provider.clone());

        let mut handle = runtime.spawn_turn("run it".to_string()).unwrap();
        drain(&mut handle).await;
        handle.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].model, "gpt-5");
        assert_eq!(
            requests[1].model, "gpt-5",
            "a mid-turn settings change must not reach the current turn"
        );
        assert_eq!(
            harness.config.read().unwrap().provider.model,
            "changed-mid-turn",
            "the shared config itself did change"
        );
    }

    #[tokio::test]
    async fn transcript_failure_does_not_abort_the_turn() {
        let harness = Harness::new(Posture::Unsafe);
        // A directory at the transcript path makes every record call fail.
        std::fs::create_dir(harness.session.transcript_path()).unwrap();
        let provider = MockProvider::new(vec![Script::Events(vec![
            text_delta("answer survives"),
            StreamEvent::Done,
        ])]);
        let runtime = harness.runtime(provider);

        let mut handle = runtime.spawn_turn("hi".to_string()).unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();

        assert!(
            events.contains(&AgentEvent::AssistantComplete(
                "answer survives".to_string()
            )),
            "{events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Error(_))),
            "harness transcript errors are warnings, not turn failures: {events:?}"
        );
        assert_eq!(events.last(), Some(&AgentEvent::Done));
    }

    #[tokio::test]
    async fn turn_cap_emits_a_notice_without_calling_the_provider() {
        let harness = Harness::new(Posture::Unsafe);
        {
            let mut config = harness.config.write().unwrap();
            config.session_turn_cap = 1;
        }
        let provider = MockProvider::new(vec![Script::Events(vec![
            text_delta("only turn"),
            StreamEvent::Done,
        ])]);
        let runtime = harness.runtime(provider.clone());

        let mut first = runtime.spawn_turn("first".to_string()).unwrap();
        drain(&mut first).await;
        first.join.await.unwrap();

        let mut second = runtime.spawn_turn("second".to_string()).unwrap();
        let events = drain(&mut second).await;
        second.join.await.unwrap();

        assert!(
            events.iter().any(
                |event| matches!(event, AgentEvent::Notice(message) if message.contains("turn cap"))
            ),
            "{events:?}"
        );
        assert_eq!(events.last(), Some(&AgentEvent::Done));
        assert_eq!(provider.requests().len(), 1);
        assert_eq!(runtime.turns_used(), 1);
    }

    #[tokio::test]
    async fn agent_turn_cap_stops_the_loop_between_provider_calls() {
        let harness = Harness::new(Posture::Unsafe);
        {
            let mut config = harness.config.write().unwrap();
            config.session_turn_cap = 1;
        }
        let provider = MockProvider::new(vec![
            Script::Events(vec![tool_call("call-1", "echo counted"), StreamEvent::Done]),
            Script::Events(vec![text_delta("should not run"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut handle = runtime.spawn_turn("run it".to_string()).unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::TurnStarted(_)))
                .count(),
            1,
            "{events:?}"
        );
        assert!(
            events.iter().any(
                |event| matches!(event, AgentEvent::Notice(message) if message.contains("turn cap"))
            ),
            "{events:?}"
        );
        assert_eq!(events.last(), Some(&AgentEvent::Done));
        assert_eq!(provider.requests().len(), 1);
        assert_eq!(runtime.turns_used(), 1);
    }

    #[tokio::test]
    async fn context_estimate_stops_before_the_provider_call() {
        let harness = Harness::new(Posture::Unsafe);
        {
            let mut config = harness.config.write().unwrap();
            config.provider.context_window = 10;
        }
        let provider = MockProvider::new(Vec::new());
        let runtime = harness.runtime(provider.clone());

        let mut handle = runtime.spawn_turn("hello".to_string()).unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();

        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Notice(message) if message.contains("context window"))),
            "{events:?}"
        );
        assert_eq!(events.last(), Some(&AgentEvent::Done));
        assert!(provider.requests().is_empty());
    }

    #[tokio::test]
    async fn cancellation_mid_stream_keeps_partial_text_on_screen_and_in_the_transcript() {
        let harness = Harness::new(Posture::Unsafe);
        let runtime = harness.runtime(Arc::new(SlowProvider));

        let mut handle = runtime.spawn_turn("answer".to_string()).unwrap();
        let mut events = Vec::new();
        while let Some(event) = handle.events.recv().await {
            if matches!(event, AgentEvent::TextDelta(_)) {
                handle.cancel.cancel();
            }
            let done = matches!(event, AgentEvent::Done);
            events.push(event);
            if done {
                break;
            }
        }
        handle.join.await.unwrap();

        assert!(events.contains(&AgentEvent::TextDelta("partial answer".to_string())));
        assert!(events.contains(&AgentEvent::AssistantComplete("partial answer".to_string())));
        assert!(events.contains(&AgentEvent::Notice("interrupted".to_string())));
        assert_eq!(events.last(), Some(&AgentEvent::Done));

        let transcript = std::fs::read_to_string(harness.session.transcript_path()).unwrap();
        assert!(transcript.contains("partial answer"), "{transcript}");
        assert!(transcript.contains("interrupted"), "{transcript}");
        assert!(!runtime.is_busy());
    }

    #[tokio::test]
    async fn cancellation_mid_bash_kills_the_process_group_and_keeps_partial_output() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Events(vec![
                tool_call(
                    "slow",
                    "echo partial; sleep 30 & echo $! > sleeper.pid; wait",
                ),
                StreamEvent::Done,
            ]),
            Script::Events(vec![text_delta("should not happen"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut handle = runtime.spawn_turn("run slowly".to_string()).unwrap();
        let mut events = Vec::new();
        let mut cancelled = false;
        while let Some(event) = handle.events.recv().await {
            if matches!(event, AgentEvent::ToolCallStarted { .. }) {
                tokio::time::sleep(Duration::from_millis(300)).await;
                handle.cancel.cancel();
                cancelled = true;
            }
            let done = matches!(event, AgentEvent::Done);
            events.push(event);
            if done {
                break;
            }
        }
        handle.join.await.unwrap();
        assert!(cancelled);

        let outcome = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::ToolCallFinished { outcome, .. } => Some(outcome.clone()),
                _ => None,
            })
            .expect("tool outcome");
        assert!(outcome.interrupted);
        assert!(outcome.output.contains("partial"), "{:?}", outcome.output);
        assert!(events.contains(&AgentEvent::Notice("interrupted".to_string())));
        assert_eq!(events.last(), Some(&AgentEvent::Done));

        let transcript = std::fs::read_to_string(harness.session.transcript_path()).unwrap();
        assert!(transcript.contains("partial"), "{transcript}");

        let pid: i32 = std::fs::read_to_string(harness.workspace.join("sleeper.pid"))
            .expect("pid file")
            .trim()
            .parse()
            .unwrap();
        assert!(
            wait_until_gone(pid, Duration::from_secs(10)),
            "backgrounded child {pid} survived the process-group kill"
        );
        assert_eq!(provider.requests().len(), 1);
    }

    #[tokio::test]
    async fn real_bwrap_turn_runs_a_tool_call() {
        let harness = Harness::new(Posture::Bubblewrap);
        let provider = MockProvider::new(vec![
            Script::Events(vec![
                tool_call("bwrap", "echo bwrap-ok; pwd"),
                StreamEvent::Done,
            ]),
            Script::Events(vec![text_delta("all good"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime(provider);

        let mut handle = runtime.spawn_turn("go".to_string()).unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();

        let outcome = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::ToolCallFinished { outcome, .. } => Some(outcome.clone()),
                _ => None,
            })
            .expect("tool outcome");
        if outcome.exit_code != Some(0) {
            let lower = outcome.output.to_ascii_lowercase();
            if lower.contains("namespace")
                || lower.contains("permission denied")
                || lower.contains("operation not permitted")
            {
                eprintln!("skipping real bwrap agent test: {lower}");
                tracing::warn!(reason = %lower, "skipping real bwrap agent test");
                return;
            }
        }
        assert_eq!(outcome.exit_code, Some(0), "{:?}", outcome.output);
        assert!(outcome.output.contains("bwrap-ok"), "{:?}", outcome.output);
        assert!(events.contains(&AgentEvent::AssistantComplete("all good".to_string())));
    }

    #[test]
    fn token_estimates_are_sane() {
        assert_eq!(estimate_text_tokens(""), 0);
        let short = estimate_text_tokens("hello");
        let long = estimate_text_tokens(&"hello ".repeat(100));
        assert!(short > 0);
        assert!(long > short * 10, "long={long} short={short}");

        let message = ChatMessage::text(Role::User, "hello");
        assert!(estimate_messages_tokens(&[message]) > estimate_text_tokens("hello"));

        let empty: Vec<ChatMessage> = Vec::new();
        assert_eq!(
            context_estimate(&empty, "", None),
            0,
            "no messages and no system prompt is zero"
        );
        assert!(context_estimate(&empty, "You are Brokk.", None) > 0);
        assert_eq!(
            context_estimate(&empty, "ignored", Some((1234, 0))),
            1234,
            "usage base is authoritative when nothing was added"
        );
        assert!(
            context_estimate(
                &[ChatMessage::text(Role::User, "hello")],
                "ignored",
                Some((1234, 0))
            ) > 1234
        );
    }

    /// The committed assistant texts, in the order they were committed.
    fn committed(runtime: &AgentRuntime) -> Vec<String> {
        runtime
            .history()
            .iter()
            .filter(|message| message.role == Role::Assistant)
            .map(|message| message.content.clone())
            .collect()
    }

    /// Every path that ends an assistant text segment commits it once.
    ///
    /// The three ways a text segment ends — final answer, mid-stream interrupt,
    /// and a provider failure — must produce the same commitment shape: exactly
    /// one `AssistantComplete`, exactly one `assistant_message` in history, and
    /// the interruption marker only on the interrupt path. Ticket 02 reuses this
    /// step mid-turn, so the shape has to hold for callers added later.
    #[tokio::test]
    async fn every_path_that_ends_assistant_text_commits_it_once_and_only_once() {
        const EXPECTED_INTERRUPTED: &str = "partial answer\n\n[interrupted]";

        // Normal completion: the text commits, and nothing is marked interrupted.
        let completed = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![Script::Events(vec![
            text_delta("the answer"),
            StreamEvent::Done,
        ])]);
        let runtime = completed.runtime(provider);
        let mut handle = runtime.spawn_turn("ask".to_string()).unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();

        assert_eq!(
            completions(&events),
            vec!["the answer".to_string()],
            "final answer did not commit exactly once: {events:?}"
        );
        assert_eq!(
            committed(&runtime),
            vec!["the answer".to_string()],
            "final answer was not recorded exactly once"
        );
        assert_eq!(
            completed.transcript_assistant_messages(),
            vec!["the answer".to_string()],
            "the final answer was not recorded in the transcript exactly once"
        );
        assert_eq!(
            interruption_marker(&events),
            None,
            "a completed turn was marked interrupted: {events:?}"
        );

        // Mid-stream interrupt: partial text plus the interruption marker.
        let interrupted = Harness::new(Posture::Unsafe);
        let interrupted_runtime = interrupted.runtime(Arc::new(SlowProvider));
        let mut handle = interrupted_runtime
            .spawn_turn("answer".to_string())
            .unwrap();
        let mut interrupted_events = Vec::new();
        while let Some(event) = handle.events.recv().await {
            if matches!(event, AgentEvent::TextDelta(_)) {
                handle.cancel.cancel();
            }
            let done = matches!(event, AgentEvent::Done);
            interrupted_events.push(event);
            if done {
                break;
            }
        }
        handle.join.await.unwrap();

        assert_eq!(
            completions(&interrupted_events),
            vec!["partial answer".to_string()],
            "partial text did not commit exactly once: {interrupted_events:?}"
        );
        assert_eq!(
            committed(&interrupted_runtime),
            vec![EXPECTED_INTERRUPTED.to_string()],
            "the partial text and its marker must be one committed segment"
        );
        assert_eq!(
            interrupted.transcript_assistant_messages(),
            vec![EXPECTED_INTERRUPTED.to_string()],
            "the interrupted turn's partial text was not recorded exactly once"
        );
        assert_eq!(
            interruption_marker(&interrupted_events),
            Some("interrupted".to_string()),
            "the interrupted turn announced no marker: {interrupted_events:?}"
        );

        // Provider failure before any text: nothing is invented for the UI.
        let failed = Harness::new(Posture::Unsafe);
        let failed_runtime = failed.runtime(MockProvider::new(vec![Script::Error(
            "network is down".to_string(),
        )]));
        let mut handle = failed_runtime.spawn_turn("ask".to_string()).unwrap();
        let mut failed_events = Vec::new();
        while let Some(event) = handle.events.recv().await {
            let done = matches!(event, AgentEvent::Done);
            failed_events.push(event);
            if done {
                break;
            }
        }
        handle.join.await.unwrap();

        assert_eq!(
            completions(&failed_events),
            Vec::<String>::new(),
            "a failed provider committed text it never streamed: {failed_events:?}"
        );
        assert_eq!(
            committed(&failed_runtime),
            Vec::<String>::new(),
            "a failed provider recorded assistant text it never streamed"
        );
        assert_eq!(
            failed.transcript_assistant_messages(),
            Vec::<String>::new(),
            "a failed provider recorded transcript text it never streamed"
        );
        assert_eq!(
            interruption_marker(&failed_events),
            None,
            "a provider failure was reported as an interrupt: {failed_events:?}"
        );
    }

    /// The assistant answers a turn committed to the UI, in order.
    fn completions(events: &[AgentEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::AssistantComplete(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// The interruption notice, if the turn announced one.
    fn interruption_marker(events: &[AgentEvent]) -> Option<String> {
        events.iter().find_map(|event| match event {
            AgentEvent::Notice(message) if message == "interrupted" => Some(message.clone()),
            _ => None,
        })
    }

    fn harness_notes(request: &ProviderRequest) -> Vec<&ChatMessage> {
        request
            .messages
            .iter()
            .filter(|message| message.content.starts_with(HARNESS_PREFIX))
            .collect()
    }

    fn note_starts_with_turn(note: &str, turn: u32, rest: &str) -> bool {
        note.starts_with(&format!("{HARNESS_PREFIX} turn {turn} | {rest}"))
    }

    fn latest_harness_note(request: &ProviderRequest) -> &str {
        let notes = harness_notes(request);
        notes
            .last()
            .unwrap_or_else(|| panic!("no harness note in {request:?}"))
            .content
            .as_str()
    }

    fn note_context_tokens(note: &str) -> usize {
        note.split("context ")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .map(|number| number.replace(',', ""))
            .and_then(|number| number.parse().ok())
            .unwrap_or_else(|| panic!("no context figure in note: {note}"))
    }

    fn cached_usage(input: u64, output: u64, cached: Option<u64>) -> StreamEvent {
        StreamEvent::Usage(Usage {
            input_tokens: input,
            output_tokens: output,
            cached_tokens: cached,
        })
    }

    #[tokio::test]
    async fn meter_note_after_final_reply_carries_usage_and_persists_to_the_next_prompt() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Events(vec![
                text_delta("first answer"),
                cached_usage(1000, 100, None),
                StreamEvent::Done,
            ]),
            Script::Events(vec![
                text_delta("second answer"),
                cached_usage(2000, 300, Some(200)),
                StreamEvent::Done,
            ]),
            Script::Events(vec![
                text_delta("third answer"),
                cached_usage(3000, 400, Some(50)),
                StreamEvent::Done,
            ]),
        ]);
        let runtime = harness.runtime(provider.clone());

        for prompt in ["first", "second", "third"] {
            let mut handle = runtime.spawn_turn(prompt.to_string()).unwrap();
            let events = drain(&mut handle).await;
            handle.join.await.unwrap();
            assert!(
                !events.iter().any(|event| match event {
                    AgentEvent::TextDelta(text)
                    | AgentEvent::AssistantComplete(text)
                    | AgentEvent::Notice(text) => text.starts_with(HARNESS_PREFIX),
                    AgentEvent::Error(text) | AgentEvent::Status(text) => {
                        text.starts_with(HARNESS_PREFIX)
                    }
                    _ => false,
                }),
                "harness note leaked into UI events: {events:?}"
            );
        }

        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        assert!(harness_notes(&requests[0]).is_empty());

        let first_notes = harness_notes(&requests[1]);
        assert_eq!(first_notes.len(), 1, "first prompt's next request");
        assert_eq!(first_notes[0].role, Role::System);
        let first_note = latest_harness_note(&requests[1]);
        assert!(
            note_starts_with_turn(first_note, 1, "context "),
            "{first_note}"
        );
        assert!(first_note.contains("/200,000 tokens ("), "{first_note}");
        assert!(
            first_note.contains("total in 1,000 (cached 0) out 100 | "),
            "missing cache detail must count as zero: {first_note}"
        );
        assert!(first_note.ends_with(" min elapsed"), "{first_note}");

        let second_notes = harness_notes(&requests[2]);
        assert_eq!(second_notes.len(), 2, "each round appends one note");
        assert_eq!(second_notes[1].role, Role::System);
        let second_note = latest_harness_note(&requests[2]);
        assert!(
            note_starts_with_turn(second_note, 2, "context "),
            "{second_note}"
        );
        assert!(
            second_note.contains("total in 3,000 (cached 200) out 400 | "),
            "totals must accumulate across prompts: {second_note}"
        );
        assert_eq!(
            harness.transcript_types(),
            [
                "user_message",
                "assistant_message",
                "user_message",
                "assistant_message",
                "user_message",
                "assistant_message",
            ],
            "harness notes must not be written as user/assistant transcript lines"
        );
        for message in runtime.history() {
            if message.content.starts_with(HARNESS_PREFIX) {
                assert_eq!(message.role, Role::System);
            }
        }
    }

    #[tokio::test]
    async fn meter_note_follows_tool_rounds_and_final_replies() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Events(vec![
                tool_call("call-1", "echo tool-output"),
                cached_usage(500, 50, Some(100)),
                StreamEvent::Done,
            ]),
            Script::Events(vec![
                text_delta("finished"),
                cached_usage(700, 70, Some(150)),
                StreamEvent::Done,
            ]),
            Script::Events(vec![
                text_delta("next prompt"),
                cached_usage(100, 10, Some(5)),
                StreamEvent::Done,
            ]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut handle = runtime.spawn_turn("run it".to_string()).unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();
        assert!(events.contains(&AgentEvent::AssistantComplete("finished".to_string())));

        let mut next = runtime.spawn_turn("again".to_string()).unwrap();
        drain(&mut next).await;
        next.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        assert!(harness_notes(&requests[0]).is_empty());

        let after_tool = harness_notes(&requests[1]);
        assert_eq!(after_tool.len(), 1, "tool round appends exactly one note");
        assert_eq!(after_tool[0].role, Role::System);
        assert!(
            requests[1]
                .messages
                .iter()
                .position(|message| message.role == Role::Tool)
                .unwrap()
                < requests[1]
                    .messages
                    .iter()
                    .position(|message| message.content.starts_with(HARNESS_PREFIX))
                    .unwrap(),
            "note should follow the tool result"
        );
        let after_tool_note = latest_harness_note(&requests[1]);
        assert!(
            note_starts_with_turn(after_tool_note, 1, "context "),
            "{after_tool_note}"
        );
        assert!(
            after_tool_note.contains("total in 500 (cached 100) out 50 | "),
            "{after_tool_note}"
        );

        let after_final = harness_notes(&requests[2]);
        assert_eq!(after_final.len(), 2, "final reply also appends one note");
        let final_note = latest_harness_note(&requests[2]);
        assert!(
            note_starts_with_turn(final_note, 2, "context "),
            "{final_note}"
        );
        assert!(
            final_note.contains("total in 1,200 (cached 250) out 120 | "),
            "{final_note}"
        );
        assert_eq!(
            harness.transcript_types(),
            [
                "user_message",
                "tool_call",
                "tool_result",
                "assistant_message",
                "user_message",
                "assistant_message",
            ]
        );
    }

    #[tokio::test]
    async fn meter_note_does_not_consume_turns_or_change_the_turn_cap() {
        let harness = Harness::new(Posture::Unsafe);
        {
            let mut config = harness.config.write().unwrap();
            config.session_turn_cap = 2;
        }
        let provider = MockProvider::new(vec![
            Script::Events(vec![
                tool_call("call-1", "echo counted"),
                cached_usage(100, 10, None),
                StreamEvent::Done,
            ]),
            Script::Events(vec![
                text_delta("finished"),
                cached_usage(200, 20, None),
                StreamEvent::Done,
            ]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut handle = runtime.spawn_turn("run it".to_string()).unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();

        assert_eq!(runtime.turns_used(), 2);
        assert_eq!(provider.requests().len(), 2);
        assert!(
            !events.iter().any(
                |event| matches!(event, AgentEvent::Notice(message) if message.contains("turn cap"))
            ),
            "meter notes must not consume the turn cap: {events:?}"
        );
        assert!(events.contains(&AgentEvent::TurnStarted(1)));
        assert!(events.contains(&AgentEvent::TurnStarted(2)));
    }

    #[tokio::test]
    async fn meter_totals_are_owned_per_runtime() {
        let harness = Harness::new(Posture::Unsafe);
        let provider_a = MockProvider::new(vec![
            Script::Events(vec![
                text_delta("a1"),
                cached_usage(100, 10, Some(20)),
                StreamEvent::Done,
            ]),
            Script::Events(vec![
                text_delta("a2"),
                cached_usage(100, 10, None),
                StreamEvent::Done,
            ]),
        ]);
        let provider_b = MockProvider::new(vec![Script::Events(vec![
            text_delta("b1"),
            cached_usage(500, 50, Some(30)),
            StreamEvent::Done,
        ])]);
        let runtime_a = harness.runtime(provider_a.clone());
        let runtime_b = harness.runtime(provider_b.clone());

        for (runtime, prompt) in [(&runtime_a, "a1"), (&runtime_a, "a2")] {
            let mut handle = runtime.spawn_turn(prompt.to_string()).unwrap();
            drain(&mut handle).await;
            handle.join.await.unwrap();
        }
        let mut handle = runtime_b.spawn_turn("b1".to_string()).unwrap();
        drain(&mut handle).await;
        handle.join.await.unwrap();

        let requests_a = provider_a.requests();
        assert_eq!(requests_a.len(), 2);
        let first_note_a = latest_harness_note(&requests_a[1]);
        assert!(
            first_note_a.contains("total in 100 (cached 20) out 10 | "),
            "{first_note_a}"
        );
        let history_a = runtime_a.history();
        let note_a = history_a.last().expect("note after a2").content.as_str();
        assert!(note_starts_with_turn(note_a, 2, ""), "{note_a}");
        assert!(
            note_a.contains("total in 200 (cached 20) out 20 | "),
            "{note_a}"
        );

        let requests_b = provider_b.requests();
        assert_eq!(requests_b.len(), 1);
        let history_b = runtime_b.history();
        let note_b = history_b.last().expect("note after b1").content.as_str();
        assert!(note_starts_with_turn(note_b, 1, ""), "{note_b}");
        assert!(
            note_b.contains("total in 500 (cached 30) out 50 | "),
            "runtime b must not inherit runtime a totals: {note_b}"
        );
    }

    #[tokio::test]
    async fn meter_note_survives_provider_errors_without_corrupting_totals() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Error("network is down".to_string()),
            Script::Events(vec![
                text_delta("recovered"),
                cached_usage(300, 30, Some(10)),
                StreamEvent::Done,
            ]),
            Script::Events(vec![
                text_delta("next"),
                cached_usage(100, 10, None),
                StreamEvent::Done,
            ]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut first = runtime.spawn_turn("first".to_string()).unwrap();
        let events = drain(&mut first).await;
        first.join.await.unwrap();
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::Error(_))));

        let mut second = runtime.spawn_turn("second".to_string()).unwrap();
        drain(&mut second).await;
        second.join.await.unwrap();

        let mut third = runtime.spawn_turn("third".to_string()).unwrap();
        drain(&mut third).await;
        third.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        let after_error = latest_harness_note(&requests[1]);
        assert!(note_starts_with_turn(after_error, 1, ""), "{after_error}");
        assert!(
            after_error.contains("total in 0 (cached 0) out 0 | "),
            "{after_error}"
        );

        let after_second = harness_notes(&requests[2]);
        assert_eq!(after_second.len(), 2);
        let note = latest_harness_note(&requests[2]);
        assert!(note_starts_with_turn(note, 2, ""), "{note}");
        assert!(
            note.contains("total in 300 (cached 10) out 30 | "),
            "{note}"
        );
    }

    #[tokio::test]
    async fn usage_before_a_provider_error_is_counted_once_and_metered() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::ErrorAfter(
                vec![text_delta("partial"), cached_usage(400, 40, Some(25))],
                "stream exploded".to_string(),
            ),
            Script::Events(vec![
                text_delta("ok"),
                cached_usage(100, 10, None),
                StreamEvent::Done,
            ]),
            Script::Events(vec![
                text_delta("again"),
                cached_usage(50, 5, None),
                StreamEvent::Done,
            ]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut first = runtime.spawn_turn("first".to_string()).unwrap();
        let events = drain(&mut first).await;
        first.join.await.unwrap();
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::Error(_))));

        let mut second = runtime.spawn_turn("second".to_string()).unwrap();
        drain(&mut second).await;
        second.join.await.unwrap();

        let mut third = runtime.spawn_turn("third".to_string()).unwrap();
        drain(&mut third).await;
        third.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        let after_error = latest_harness_note(&requests[1]);
        assert!(note_starts_with_turn(after_error, 1, ""), "{after_error}");
        assert!(
            after_error.contains("total in 400 (cached 25) out 40 | "),
            "usage reported before the error must be counted once: {after_error}"
        );

        let after_second = latest_harness_note(&requests[2]);
        assert!(note_starts_with_turn(after_second, 2, ""), "{after_second}");
        assert!(
            after_second.contains("total in 500 (cached 25) out 50 | "),
            "subsequent turns must not double-count the errored turn: {after_second}"
        );
    }

    #[tokio::test]
    async fn meter_note_survives_interrupts_without_corrupting_totals() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Hang(vec![
                text_delta("partial answer"),
                cached_usage(200, 20, Some(30)),
            ]),
            Script::Events(vec![
                text_delta("after interrupt"),
                cached_usage(100, 10, None),
                StreamEvent::Done,
            ]),
            Script::Events(vec![
                text_delta("next"),
                cached_usage(50, 5, None),
                StreamEvent::Done,
            ]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut first = runtime.spawn_turn("first".to_string()).unwrap();
        let mut events = Vec::new();
        let mut cancelled = false;
        while let Some(event) = first.events.recv().await {
            if matches!(event, AgentEvent::Usage(_)) {
                first.cancel.cancel();
                cancelled = true;
            }
            let done = matches!(event, AgentEvent::Done);
            events.push(event);
            if done {
                break;
            }
        }
        first.join.await.unwrap();
        assert!(cancelled);
        assert!(events.contains(&AgentEvent::Notice("interrupted".to_string())));

        let mut second = runtime.spawn_turn("second".to_string()).unwrap();
        drain(&mut second).await;
        second.join.await.unwrap();
        let mut third = runtime.spawn_turn("third".to_string()).unwrap();
        drain(&mut third).await;
        third.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        let after_interrupt = latest_harness_note(&requests[1]);
        assert!(
            note_starts_with_turn(after_interrupt, 1, ""),
            "{after_interrupt}"
        );
        assert!(
            after_interrupt.contains("total in 200 (cached 30) out 20 | "),
            "{after_interrupt}"
        );

        let after_second = latest_harness_note(&requests[2]);
        assert!(note_starts_with_turn(after_second, 2, ""), "{after_second}");
        assert!(
            after_second.contains("total in 300 (cached 30) out 30 | "),
            "interrupted usage must not be lost or double-counted: {after_second}"
        );
    }

    #[tokio::test]
    async fn meter_context_figure_includes_the_appended_status_note() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![Script::Events(vec![
            text_delta("answer"),
            cached_usage(1000, 100, None),
            StreamEvent::Done,
        ])]);
        let runtime = harness.runtime(provider);

        let mut handle = runtime.spawn_turn("hello".to_string()).unwrap();
        drain(&mut handle).await;
        handle.join.await.unwrap();

        let history = runtime.history();
        let note = history.last().expect("status note");
        assert_eq!(note.role, Role::System);
        assert!(note.content.starts_with(HARNESS_PREFIX), "{}", note.content);

        let expected = 1100 + estimate_messages_tokens(std::slice::from_ref(note));
        let reported = note_context_tokens(&note.content);
        assert_eq!(
            reported, expected,
            "context figure must include the note being appended: {}",
            note.content
        );
        assert!(
            reported > 1100,
            "context figure must exceed the previous usage base: {}",
            note.content
        );
    }

    #[tokio::test]
    async fn meter_context_figure_is_calibrated_by_provider_usage() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Events(vec![
                tool_call("call-1", "echo calibrated"),
                cached_usage(123_456, 789, Some(1000)),
                StreamEvent::Done,
            ]),
            Script::Events(vec![text_delta("done"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime(provider);

        let mut handle = runtime.spawn_turn("go".to_string()).unwrap();
        drain(&mut handle).await;
        handle.join.await.unwrap();

        let history = runtime.history();
        let first_note_index = history
            .iter()
            .position(|message| message.content.starts_with(HARNESS_PREFIX))
            .expect("first status note");
        let first_note = &history[first_note_index];
        // The provider's reported input+output is the authoritative base at
        // the history length where the tool round's assistant segment ended;
        // only the tool result and this note came after it.
        let after_base = &history[first_note_index - 1..=first_note_index];
        assert_eq!(after_base[0].role, Role::Tool);
        let expected = 123_456 + 789 + estimate_messages_tokens(after_base);
        let reported = note_context_tokens(&first_note.content);
        assert_eq!(
            reported, expected,
            "context figure must be usage base plus post-base messages: {}",
            first_note.content
        );
        assert!(
            reported > 124_000,
            "context figure must be calibrated by provider usage, not naive estimation: {}",
            first_note.content
        );
    }

    #[tokio::test]
    async fn repeated_usage_events_in_one_round_count_once_with_the_latest_snapshot() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Events(vec![
                text_delta("first"),
                cached_usage(100, 10, Some(20)),
                cached_usage(250, 25, Some(40)),
                StreamEvent::Done,
            ]),
            Script::Events(vec![
                text_delta("second"),
                cached_usage(50, 5, None),
                StreamEvent::Done,
            ]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut first = runtime.spawn_turn("first".to_string()).unwrap();
        drain(&mut first).await;
        first.join.await.unwrap();
        let mut second = runtime.spawn_turn("second".to_string()).unwrap();
        drain(&mut second).await;
        second.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        let after_first = latest_harness_note(&requests[1]);
        assert!(
            after_first.contains("total in 250 (cached 40) out 25 | "),
            "repeated usage events must count the latest once, not sum: {after_first}"
        );
        let history = runtime.history();
        let last_note = history.last().expect("second note");
        assert!(
            last_note
                .content
                .contains("total in 300 (cached 40) out 30 | "),
            "subsequent usage must add onto the single latest snapshot: {}",
            last_note.content
        );
    }

    #[tokio::test]
    async fn meter_note_is_appended_when_a_provider_hangs_past_cancellation() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::HangPastCancel(vec![
                text_delta("partial answer"),
                cached_usage(200, 20, Some(30)),
            ]),
            Script::Events(vec![
                text_delta("after timeout"),
                cached_usage(100, 10, None),
                StreamEvent::Done,
            ]),
            Script::Events(vec![
                text_delta("next"),
                cached_usage(50, 5, None),
                StreamEvent::Done,
            ]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut first = runtime.spawn_turn("first".to_string()).unwrap();
        let mut events = Vec::new();
        let mut cancelled = false;
        while let Some(event) = first.events.recv().await {
            if matches!(event, AgentEvent::Usage(_)) {
                first.cancel.cancel();
                cancelled = true;
            }
            let done = matches!(event, AgentEvent::Done);
            events.push(event);
            if done {
                break;
            }
        }
        first.join.await.unwrap();
        assert!(cancelled);
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::Error(message)
                    if message == "provider stream did not stop after cancellation"
            )),
            "{events:?}"
        );

        let mut second = runtime.spawn_turn("second".to_string()).unwrap();
        drain(&mut second).await;
        second.join.await.unwrap();
        let mut third = runtime.spawn_turn("third".to_string()).unwrap();
        drain(&mut third).await;
        third.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            harness_notes(&requests[1]).len(),
            1,
            "timeout path must append exactly one note"
        );
        let after_timeout = latest_harness_note(&requests[1]);
        assert!(
            note_starts_with_turn(after_timeout, 1, ""),
            "{after_timeout}"
        );
        assert!(
            after_timeout.contains("total in 200 (cached 30) out 20 | "),
            "timeout after cancel must still record usage once: {after_timeout}"
        );
        assert_eq!(
            harness_notes(&requests[2]).len(),
            2,
            "each subsequent round appends one more note"
        );
        let after_second = latest_harness_note(&requests[2]);
        assert!(
            after_second.contains("total in 300 (cached 30) out 30 | "),
            "timeout usage must not be lost or double-counted: {after_second}"
        );
    }

    #[tokio::test]
    async fn working_context_file_is_written_after_each_turn_without_system_or_tools() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![Script::Events(vec![
            text_delta("Hello"),
            StreamEvent::Done,
        ])]);
        let runtime = harness.runtime(provider.clone());

        let mut handle = runtime.spawn_turn("hi".to_string()).unwrap();
        drain(&mut handle).await;
        handle.join.await.unwrap();

        assert_ne!(
            harness.session.context_path(),
            harness.session.transcript_path()
        );
        let bytes = harness.context_bytes();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let object = value.as_object().unwrap();
        assert_eq!(
            object.keys().collect::<Vec<_>>(),
            vec!["messages"],
            "the working file must not include system prompt or tools"
        );
        assert!(!String::from_utf8_lossy(&bytes).contains("You are Brokk."));
        assert_eq!(harness.decoded_context(), runtime.history());
        let messages = value["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["content"], "hi");
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], "Hello");
        assert_eq!(messages[3]["role"], "system");
        assert!(messages[3]["content"]
            .as_str()
            .unwrap()
            .starts_with(HARNESS_PREFIX));
        assert_eq!(
            harness.transcript_types(),
            ["user_message", "assistant_message"]
        );
    }

    #[tokio::test]
    async fn valid_context_edit_is_adopted_on_the_next_provider_request() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Events(vec![text_delta("first"), StreamEvent::Done]),
            Script::Events(vec![text_delta("second"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut first = runtime.spawn_turn("one".to_string()).unwrap();
        drain(&mut first).await;
        first.join.await.unwrap();

        harness.write_context(
            r#"{"messages":[
                {"role":"user","content":"curated question"},
                {"role":"assistant","content":"curated answer"}
            ]}"#,
        );

        let mut second = runtime.spawn_turn("two".to_string()).unwrap();
        let events = drain(&mut second).await;
        second.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        let messages = &requests[1].messages;
        assert_eq!(messages[0].content, "curated question");
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[1].content, "curated answer");
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(messages[2].content, "two");
        assert_eq!(messages[2].role, Role::User);
        assert!(
            messages
                .iter()
                .any(|message| message.content.starts_with(HARNESS_PREFIX)
                    && message.content.contains("context edit loaded")),
            "{messages:?}"
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            AgentEvent::TextDelta(text) | AgentEvent::AssistantComplete(text)
                if text.contains("curated")
        )));
        assert_eq!(
            harness.transcript_types(),
            [
                "user_message",
                "assistant_message",
                "user_message",
                "context_edit_loaded",
                "assistant_message",
            ]
        );
        assert_eq!(harness.decoded_context(), runtime.history());
        assert_eq!(harness.decoded_context()[0].content, "curated question");
    }

    #[tokio::test]
    async fn malformed_or_invalid_shape_context_edit_is_rejected_with_a_harness_note() {
        for (label, bad) in [
            ("malformed", "not json"),
            ("invalid shape", r#"{"messages":[{"role":"nope"}]}"#),
        ] {
            let harness = Harness::new(Posture::Unsafe);
            let provider = MockProvider::new(vec![
                Script::Events(vec![text_delta("first"), StreamEvent::Done]),
                Script::Events(vec![text_delta("second"), StreamEvent::Done]),
            ]);
            let runtime = harness.runtime(provider.clone());

            let mut first = runtime.spawn_turn("one".to_string()).unwrap();
            drain(&mut first).await;
            first.join.await.unwrap();
            harness.write_context(bad);

            let mut second = runtime.spawn_turn("two".to_string()).unwrap();
            let events = drain(&mut second).await;
            second.join.await.unwrap();

            let requests = provider.requests();
            assert_eq!(requests.len(), 2, "{label}");
            let messages = &requests[1].messages;
            assert!(
                messages.iter().any(|message| message.content == "one"),
                "{label}: previous context must be kept: {messages:?}"
            );
            assert!(
                messages.iter().any(|message| message.content == "first"),
                "{label}: previous assistant reply must be kept: {messages:?}"
            );
            assert!(
                messages.iter().any(|message| message.content == "two"),
                "{label}: current prompt must be sent: {messages:?}"
            );
            assert!(
                messages.iter().any(|message| {
                    message.role == Role::System
                        && message.content.starts_with(HARNESS_PREFIX)
                        && message.content.contains("context edit rejected")
                }),
                "{label}: rejected edit must add a harness note: {messages:?}"
            );
            assert!(
                !messages
                    .iter()
                    .any(|message| message.content.contains("context edit loaded")),
                "{label}: rejected edit must not load"
            );
            assert_eq!(events.last(), Some(&AgentEvent::Done), "{label}");
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, AgentEvent::Error(_))),
                "{label}: rejection must not crash/fail the turn: {events:?}"
            );
            let types = harness.transcript_types();
            assert!(
                types.iter().any(|kind| kind == "context_edit_rejected"),
                "{label}: {types:?}"
            );
            assert!(!types.iter().any(|kind| kind == "context_edit_loaded"));
            assert_eq!(
                harness.decoded_context(),
                runtime.history(),
                "{label}: working file must be restored from previous context"
            );
        }
    }

    #[tokio::test]
    async fn current_turn_items_survive_a_model_edit_to_earlier_context() {
        let harness = Harness::new(Posture::Unsafe);
        let context_path = harness.session.context_path();
        let command = format!(
            "cat > '{}' <<'EOF'\n{{\"messages\":[{{\"role\":\"user\",\"content\":\"edited earlier\"}}]}}\nEOF",
            context_path.display()
        );
        let provider = MockProvider::new(vec![
            Script::Events(vec![
                text_delta("running"),
                tool_call("call_1", &command),
                StreamEvent::Done,
            ]),
            Script::Events(vec![text_delta("done"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut handle = runtime.spawn_turn("run tool".to_string()).unwrap();
        drain(&mut handle).await;
        handle.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        let messages = &requests[1].messages;
        assert_eq!(messages[0].content, "edited earlier");
        assert_eq!(messages[0].role, Role::User);
        let assistant = messages
            .iter()
            .find(|message| message.role == Role::Assistant)
            .unwrap_or_else(|| panic!("assistant tool-call message preserved: {messages:?}"));
        assert_eq!(assistant.tool_calls.len(), 1);
        assert_eq!(assistant.tool_calls[0].id, "call_1");
        let result = messages
            .iter()
            .find(|message| message.role == Role::Tool)
            .expect("tool result preserved");
        assert_eq!(result.tool_call_id.as_deref(), Some("call_1"));
        assert!(messages
            .iter()
            .any(|message| message.content.contains("context edit loaded")));
        assert_eq!(harness.decoded_context(), runtime.history());
    }

    #[tokio::test]
    async fn unedited_turns_leave_the_working_file_matching_the_sent_context_without_reparsing() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Events(vec![text_delta("first"), StreamEvent::Done]),
            Script::Events(vec![text_delta("second"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut first = runtime.spawn_turn("one".to_string()).unwrap();
        drain(&mut first).await;
        first.join.await.unwrap();
        assert_eq!(harness.decoded_context(), runtime.history());

        let mut second = runtime.spawn_turn("two".to_string()).unwrap();
        drain(&mut second).await;
        second.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(harness.decoded_context(), runtime.history());
        assert_eq!(
            harness.transcript_types(),
            [
                "user_message",
                "assistant_message",
                "user_message",
                "assistant_message"
            ]
        );
        for message in &runtime.history() {
            assert!(
                !message.content.contains("context edit"),
                "unedited turns must not adopt or add edit notes: {message:?}"
            );
        }
    }

    #[tokio::test]
    async fn accepted_context_edit_advances_last_good_snapshot() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Events(vec![text_delta("first"), StreamEvent::Done]),
            Script::Events(vec![text_delta("second"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut first = runtime.spawn_turn("one".to_string()).unwrap();
        drain(&mut first).await;
        first.join.await.unwrap();
        assert_eq!(harness.decoded_last_good_context(), runtime.history());

        harness.write_context(r#"{"messages":[{"role":"user","content":"curated question"}]}"#);
        let mut second = runtime.spawn_turn("two".to_string()).unwrap();
        drain(&mut second).await;
        second.join.await.unwrap();

        assert_eq!(harness.decoded_context(), runtime.history());
        assert_eq!(harness.decoded_last_good_context(), runtime.history());
        let last_good = harness.decoded_last_good_context();
        assert_eq!(last_good[0].content, "curated question");
        assert!(last_good.iter().any(|message| message.content == "two"));
    }

    #[tokio::test]
    async fn provider_rejected_context_edit_is_reverted_to_last_good_and_retried_once() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Events(vec![text_delta("first"), StreamEvent::Done]),
            Script::Error(
                "provider returned HTTP 400: {\"error\":{\"type\":\"invalid_request_error\",\"message\":\"invalid role sequence\"}}"
                    .to_string(),
            ),
            Script::Events(vec![text_delta("second"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut first = runtime.spawn_turn("one".to_string()).unwrap();
        drain(&mut first).await;
        first.join.await.unwrap();

        harness.write_context(r#"{"messages":[{"role":"user","content":"edited question"}]}"#);
        let mut second = runtime.spawn_turn("two".to_string()).unwrap();
        let events = drain(&mut second).await;
        second.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 3, "one rejected attempt plus one retry");
        assert!(requests[1]
            .messages
            .iter()
            .any(|message| message.content == "edited question"));
        assert!(requests[1]
            .messages
            .iter()
            .any(|message| message.content.contains("context edit loaded")));

        let retried = &requests[2].messages;
        assert!(
            !retried
                .iter()
                .any(|message| message.content == "edited question"),
            "provider-rejected edit must be reverted: {retried:?}"
        );
        assert!(retried.iter().any(|message| message.content == "one"));
        assert!(retried.iter().any(|message| message.content == "first"));
        assert!(retried.iter().any(|message| message.content == "two"));
        assert!(
            retried.iter().any(|message| {
                message.role == Role::System
                    && message.content.starts_with(HARNESS_PREFIX)
                    && message.content.contains("context edit reverted")
                    && message.content.contains("invalid_request_error")
            }),
            "reverted request must carry the rejection reason: {retried:?}"
        );

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::Done))
                .count(),
            1,
            "{events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Error(_))),
            "{events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    AgentEvent::AssistantComplete(text) if text == "second"
                ))
                .count(),
            1,
            "{events:?}"
        );

        let types = harness.transcript_types();
        assert_eq!(
            types,
            [
                "user_message",
                "assistant_message",
                "user_message",
                "context_edit_loaded",
                "context_edit_reverted",
                "context_restored",
                "assistant_message",
            ]
        );
        assert_eq!(harness.decoded_context(), runtime.history());
        assert_eq!(harness.decoded_last_good_context(), runtime.history());
        let meter_notes = runtime
            .history()
            .into_iter()
            .filter(|message| message.content.starts_with("[harness] turn "))
            .collect::<Vec<_>>();
        assert_eq!(meter_notes.len(), 2, "no duplicate/extra meter note");
        assert!(meter_notes[1].content.starts_with("[harness] turn 2 | "));
    }

    #[tokio::test]
    async fn repeated_provider_rejection_of_restored_context_surfaces_normal_failure() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Events(vec![text_delta("first"), StreamEvent::Done]),
            Script::Error(
                "provider returned HTTP 400: invalid_request_error: invalid role sequence: still bad"
                    .to_string(),
            ),
            Script::Error(
                "provider returned HTTP 400: invalid_request_error: still bad".to_string(),
            ),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut first = runtime.spawn_turn("one".to_string()).unwrap();
        drain(&mut first).await;
        first.join.await.unwrap();

        harness.write_context(r#"{"messages":[{"role":"user","content":"edited question"}]}"#);
        let mut second = runtime.spawn_turn("two".to_string()).unwrap();
        let events = drain(&mut second).await;
        second.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(
            requests.len(),
            3,
            "a second rejection of the restored context must not loop"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::Done))
                .count(),
            1,
            "{events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::Error(_)))
                .count(),
            1,
            "{events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::Error(message) if message.contains("still bad")
        )));

        let types = harness.transcript_types();
        assert_eq!(types.iter().filter(|kind| *kind == "error").count(), 1);
        assert!(types.iter().any(|kind| kind == "context_edit_reverted"));
        assert!(types.iter().any(|kind| kind == "context_restored"));
        assert_eq!(harness.decoded_context(), runtime.history());
        let meter_notes = runtime
            .history()
            .into_iter()
            .filter(|message| message.content.starts_with("[harness] turn "))
            .collect::<Vec<_>>();
        assert_eq!(meter_notes.len(), 2, "failed retry gets one meter note");
    }

    #[tokio::test]
    async fn overflow_with_pending_context_edit_does_not_revert_the_edit() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Events(vec![text_delta("first"), StreamEvent::Done]),
            Script::Error(
                "provider returned HTTP 400: context_length_exceeded: maximum context length exceeded"
                    .to_string(),
            ),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut first = runtime.spawn_turn("one".to_string()).unwrap();
        drain(&mut first).await;
        first.join.await.unwrap();

        harness.write_context(r#"{"messages":[{"role":"user","content":"edited question"}]}"#);
        let mut second = runtime.spawn_turn("two".to_string()).unwrap();
        let events = drain(&mut second).await;
        second.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 2, "short history has no compaction cut");
        assert!(
            requests[1]
                .messages
                .iter()
                .any(|message| message.content == "edited question"),
            "{:?}",
            requests[1].messages
        );
        let types = harness.transcript_types();
        assert!(
            !types.iter().any(|kind| kind == "context_edit_reverted"),
            "overflow must not revert a pending edit: {types:?}"
        );
        assert!(
            !types.iter().any(|kind| kind == "context_restored"),
            "overflow must not restore last-good over a pending edit: {types:?}"
        );
        let history = runtime.history();
        assert!(
            history
                .iter()
                .any(|message| message.content == "edited question"),
            "{history:?}"
        );
        assert!(
            !history.iter().any(|message| {
                message.role == Role::System && message.content.contains("context edit reverted")
            }),
            "{history:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::Error(message) if message.contains("context_length_exceeded")
            )),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn unrelated_bad_request_does_not_revert_pending_context_edit() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![
            Script::Events(vec![text_delta("first"), StreamEvent::Done]),
            Script::Error(
                "provider returned HTTP 400: invalid_request_error: model does not exist"
                    .to_string(),
            ),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut first = runtime.spawn_turn("one".to_string()).unwrap();
        drain(&mut first).await;
        first.join.await.unwrap();

        harness.write_context(r#"{"messages":[{"role":"user","content":"edited question"}]}"#);
        let mut second = runtime.spawn_turn("two".to_string()).unwrap();
        let events = drain(&mut second).await;
        second.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1]
                .messages
                .iter()
                .any(|message| message.content == "edited question"),
            "{:?}",
            requests[1].messages
        );
        let types = harness.transcript_types();
        assert!(
            !types.iter().any(|kind| kind == "context_edit_reverted"),
            "unrelated 400 must not revert a pending edit: {types:?}"
        );
        assert!(
            !types.iter().any(|kind| kind == "context_restored"),
            "unrelated 400 must not restore last-good over a pending edit: {types:?}"
        );
        let history = runtime.history();
        assert!(
            history
                .iter()
                .any(|message| message.content == "edited question"),
            "the pending edit must remain live after an unrelated 400: {history:?}"
        );
        assert!(
            !history.iter().any(|message| {
                message.role == Role::System && message.content.contains("context edit reverted")
            }),
            "{history:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::Error(message) if message.contains("model does not exist")
            )),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn corrupted_working_context_on_load_falls_back_to_last_good() {
        let harness = Harness::new(Posture::Unsafe);
        let first_provider = MockProvider::new(vec![Script::Events(vec![
            text_delta("first"),
            StreamEvent::Done,
        ])]);
        let first_runtime = harness.runtime(first_provider.clone());
        let mut first = first_runtime.spawn_turn("one".to_string()).unwrap();
        drain(&mut first).await;
        first.join.await.unwrap();
        let initial_context = first_provider.requests()[0].messages[0].clone();
        assert!(
            harness.session.context_codec_path().exists(),
            "the prior runtime must leave codec metadata beside the working file"
        );

        harness.write_context("not json at all");
        let second_provider = MockProvider::new(vec![Script::Events(vec![
            text_delta("second"),
            StreamEvent::Done,
        ])]);
        let second_runtime = harness.runtime(second_provider.clone());
        let mut second = second_runtime.spawn_turn("two".to_string()).unwrap();
        let events = drain(&mut second).await;
        second.join.await.unwrap();

        let requests = second_provider.requests();
        assert_eq!(requests.len(), 1);
        let messages = &requests[0].messages;
        assert!(messages.iter().any(|message| message.content == "one"));
        assert!(messages.iter().any(|message| message.content == "first"));
        assert!(messages.iter().any(|message| message.content == "two"));
        assert!(
            messages.iter().any(|message| {
                message.role == Role::System
                    && message.content.starts_with(HARNESS_PREFIX)
                    && message.content.contains("restored")
            }),
            "{messages:?}"
        );
        assert_eq!(
            messages
                .iter()
                .filter(|message| **message == initial_context)
                .count(),
            1,
            "restored last-good context must not duplicate the initial context: {messages:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Error(_))),
            "{events:?}"
        );
        assert_eq!(second_runtime.history(), harness.decoded_context());
        let types = harness.transcript_types();
        assert!(
            types.iter().any(|kind| kind == "context_restored"),
            "{types:?}"
        );
        assert!(types.iter().any(|kind| kind == "assistant_message"));
    }

    #[tokio::test]
    async fn responses_working_context_is_written_in_native_input_shape() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::responses(vec![Script::Events(vec![
            text_delta("Hello"),
            StreamEvent::Done,
        ])]);
        let runtime = harness.runtime(provider.clone());

        let mut handle = runtime.spawn_turn("hi".to_string()).unwrap();
        drain(&mut handle).await;
        handle.join.await.unwrap();

        let bytes = harness.context_bytes();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let object = value.as_object().unwrap();
        assert_eq!(object.keys().collect::<Vec<_>>(), vec!["input"]);
        assert!(value.get("messages").is_none());
        let input = value["input"].as_array().unwrap();
        assert_eq!(input[0]["role"], "user");
        assert!(input[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Harness-generated initial context"));
        assert_eq!(input[1]["role"], "user");
        assert_eq!(input[1]["content"][0]["type"], "input_text");
        assert_eq!(input[1]["content"][0]["text"], "hi");
        assert_eq!(input[2]["role"], "assistant");
        assert_eq!(input[2]["content"][0]["type"], "output_text");
        assert_eq!(input[2]["content"][0]["text"], "Hello");
        assert_eq!(input[3]["role"], "system");
        assert_eq!(input[3]["content"][0]["type"], "input_text");
        assert!(input[3]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with(HARNESS_PREFIX));
        assert!(!String::from_utf8_lossy(&bytes).contains("You are Brokk."));
        assert_eq!(
            crate::provider::responses::decode_context(&bytes).unwrap(),
            runtime.history()
        );
        assert_eq!(
            harness.transcript_types(),
            ["user_message", "assistant_message"]
        );
    }

    #[tokio::test]
    async fn responses_valid_context_edit_is_adopted_on_next_request() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::responses(vec![
            Script::Events(vec![text_delta("first"), StreamEvent::Done]),
            Script::Events(vec![text_delta("second"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut first = runtime.spawn_turn("one".to_string()).unwrap();
        drain(&mut first).await;
        first.join.await.unwrap();

        harness.write_context(
            r#"{"input":[
                {"role":"user","content":[{"type":"input_text","text":"curated question"}]},
                {"role":"assistant","content":[{"type":"output_text","text":"curated answer"}]}
            ]}"#,
        );

        let mut second = runtime.spawn_turn("two".to_string()).unwrap();
        drain(&mut second).await;
        second.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        let messages = &requests[1].messages;
        assert_eq!(messages[0].content, "curated question");
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[1].content, "curated answer");
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(messages[2].content, "two");
        assert_eq!(messages[2].role, Role::User);
        assert!(messages.iter().any(|message| {
            message.content.starts_with(HARNESS_PREFIX)
                && message.content.contains("context edit loaded")
        }));
        assert_eq!(
            harness.transcript_types(),
            [
                "user_message",
                "assistant_message",
                "user_message",
                "context_edit_loaded",
                "assistant_message",
            ]
        );
        let bytes = harness.context_bytes();
        assert_eq!(
            crate::provider::responses::decode_context(&bytes).unwrap(),
            runtime.history()
        );
    }

    #[tokio::test]
    async fn responses_malformed_or_wrong_schema_edit_is_rejected_and_restored() {
        for (label, bad) in [
            ("malformed", "not json"),
            (
                "invalid shape",
                r#"{"input":[{"role":"nope","content":[]}]}"#,
            ),
            (
                "stale chat schema",
                r#"{"messages":[{"role":"user","content":"old schema"}]}"#,
            ),
        ] {
            let harness = Harness::new(Posture::Unsafe);
            let provider = MockProvider::responses(vec![
                Script::Events(vec![text_delta("first"), StreamEvent::Done]),
                Script::Events(vec![text_delta("second"), StreamEvent::Done]),
            ]);
            let runtime = harness.runtime(provider.clone());

            let mut first = runtime.spawn_turn("one".to_string()).unwrap();
            drain(&mut first).await;
            first.join.await.unwrap();
            harness.write_context(bad);

            let mut second = runtime.spawn_turn("two".to_string()).unwrap();
            let events = drain(&mut second).await;
            second.join.await.unwrap();

            let requests = provider.requests();
            assert_eq!(requests.len(), 2, "{label}");
            let messages = &requests[1].messages;
            assert!(
                messages.iter().any(|message| message.content == "one"),
                "{label}: previous context must be kept: {messages:?}"
            );
            assert!(
                messages.iter().any(|message| message.content == "first"),
                "{label}: previous assistant reply must be kept: {messages:?}"
            );
            assert!(
                messages.iter().any(|message| message.content == "two"),
                "{label}: current prompt must be sent: {messages:?}"
            );
            assert!(
                messages.iter().any(|message| {
                    message.role == Role::System
                        && message.content.starts_with(HARNESS_PREFIX)
                        && message.content.contains("context edit rejected")
                }),
                "{label}: rejected edit must add a harness note: {messages:?}"
            );
            assert!(
                !messages
                    .iter()
                    .any(|message| message.content.contains("context edit loaded")),
                "{label}: rejected edit must not load"
            );
            assert_eq!(events.last(), Some(&AgentEvent::Done), "{label}");
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, AgentEvent::Error(_))),
                "{label}: rejection must not fail the turn: {events:?}"
            );
            let types = harness.transcript_types();
            assert!(
                types.iter().any(|kind| kind == "context_edit_rejected"),
                "{label}: {types:?}"
            );
            let bytes = harness.context_bytes();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert!(
                value.get("input").is_some() && value.get("messages").is_none(),
                "{label}: working file must be restored in the Responses schema"
            );
            assert_eq!(
                crate::provider::responses::decode_context(&bytes).unwrap(),
                runtime.history(),
                "{label}: working file must match the kept history"
            );
        }
    }

    #[tokio::test]
    async fn responses_current_turn_items_survive_a_model_edit_to_earlier_context() {
        let harness = Harness::new(Posture::Unsafe);
        let context_path = harness.session.context_path();
        let command = format!(
            "cat > '{}' <<'EOF'\n{{\"input\":[{{\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"edited earlier\"}}]}}]}}\nEOF",
            context_path.display()
        );
        let provider = MockProvider::responses(vec![
            Script::Events(vec![
                text_delta("running"),
                tool_call("call_1", &command),
                StreamEvent::Done,
            ]),
            Script::Events(vec![text_delta("done"), StreamEvent::Done]),
        ]);
        let runtime = harness.runtime(provider.clone());

        let mut handle = runtime.spawn_turn("run tool".to_string()).unwrap();
        drain(&mut handle).await;
        handle.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        let messages = &requests[1].messages;
        assert_eq!(messages[0].content, "edited earlier");
        assert_eq!(messages[0].role, Role::User);
        let assistant = messages
            .iter()
            .find(|message| message.role == Role::Assistant)
            .unwrap_or_else(|| panic!("assistant tool-call message preserved: {messages:?}"));
        assert_eq!(assistant.tool_calls.len(), 1);
        assert_eq!(assistant.tool_calls[0].id, "call_1");
        let result = messages
            .iter()
            .find(|message| message.role == Role::Tool)
            .expect("tool result preserved");
        assert_eq!(result.tool_call_id.as_deref(), Some("call_1"));
        assert!(messages
            .iter()
            .any(|message| message.content.contains("context edit loaded")));
        let bytes = harness.context_bytes();
        assert_eq!(
            crate::provider::responses::decode_context(&bytes).unwrap(),
            runtime.history()
        );
    }

    #[tokio::test]
    async fn context_edit_inserting_and_removing_an_image_is_adopted_when_vision_enabled() {
        for (label, wire_format, with_image, without_image) in [
            (
                "chat",
                WireFormat::Chat,
                r#"{"messages":[{"role":"user","content":[
                    {"type":"text","text":"look"},
                    {"type":"image_url","image_url":{"url":"data:image/png;base64,aGVsbG8="}}
                ]}]}"#,
                r#"{"messages":[{"role":"user","content":"look"}]}"#,
            ),
            (
                "responses",
                WireFormat::Responses,
                r#"{"input":[{"role":"user","content":[
                    {"type":"input_text","text":"look"},
                    {"type":"input_image","image_url":"data:image/png;base64,aGVsbG8="}
                ]}]}"#,
                r#"{"input":[{"role":"user","content":[{"type":"input_text","text":"look"}]}]}"#,
            ),
        ] {
            let harness = Harness::new(Posture::Unsafe);
            let provider = match wire_format {
                WireFormat::Chat => MockProvider::new(vec![
                    Script::Events(vec![text_delta("one reply"), StreamEvent::Done]),
                    Script::Events(vec![text_delta("image seen"), StreamEvent::Done]),
                    Script::Events(vec![text_delta("image removed"), StreamEvent::Done]),
                ]),
                WireFormat::Responses => MockProvider::responses(vec![
                    Script::Events(vec![text_delta("one reply"), StreamEvent::Done]),
                    Script::Events(vec![text_delta("image seen"), StreamEvent::Done]),
                    Script::Events(vec![text_delta("image removed"), StreamEvent::Done]),
                ]),
            };
            let runtime = harness.runtime(provider.clone());
            harness.config.write().unwrap().provider.wire_format = wire_format;

            let mut first = runtime.spawn_turn("one".to_string()).unwrap();
            drain(&mut first).await;
            first.join.await.unwrap();

            harness.write_context(with_image);
            let mut second = runtime.spawn_turn("two".to_string()).unwrap();
            drain(&mut second).await;
            second.join.await.unwrap();

            let requests = provider.requests();
            assert_eq!(requests.len(), 2, "{label}");
            let inserted = requests[1]
                .messages
                .iter()
                .find(|message| message.content == "look")
                .unwrap_or_else(|| panic!("{label}: edited message adopted: {requests:?}"));
            assert_eq!(
                inserted.attachments,
                vec![crate::provider::ImagePart {
                    mime: "image/png".to_string(),
                    data_base64: "aGVsbG8=".to_string(),
                }],
                "{label}"
            );
            let bytes = harness.context_bytes();
            assert!(
                String::from_utf8_lossy(&bytes).contains("data:image/png;base64,aGVsbG8="),
                "{label}: native working file carries the image part"
            );
            assert!(harness
                .transcript_types()
                .iter()
                .any(|kind| kind == "context_edit_loaded"));

            harness.write_context(without_image);
            let mut third = runtime.spawn_turn("three".to_string()).unwrap();
            drain(&mut third).await;
            third.join.await.unwrap();

            let requests = provider.requests();
            assert_eq!(requests.len(), 3, "{label}");
            assert!(
                requests[2]
                    .messages
                    .iter()
                    .all(|message| message.attachments.is_empty()),
                "{label}: removed image must not appear in the next request: {:?}",
                requests[2].messages
            );
            assert!(
                requests[2]
                    .messages
                    .iter()
                    .any(|message| message.content == "look"),
                "{label}: edited text kept after removal"
            );
            assert_eq!(
                harness
                    .transcript_types()
                    .iter()
                    .filter(|kind| kind.as_str() == "context_edit_loaded")
                    .count(),
                2,
                "{label}"
            );
            let bytes = harness.context_bytes();
            assert!(
                !String::from_utf8_lossy(&bytes).contains("data:image/"),
                "{label}: image removed from working file"
            );
        }
    }

    #[tokio::test]
    async fn context_edit_containing_an_image_is_rejected_when_vision_is_disabled() {
        for (label, wire_format, payload) in [
            (
                "chat",
                WireFormat::Chat,
                r#"{"messages":[{"role":"user","content":[
                    {"type":"text","text":"look"},
                    {"type":"image_url","image_url":{"url":"data:image/png;base64,aGVsbG8="}}
                ]}]}"#,
            ),
            (
                "responses",
                WireFormat::Responses,
                r#"{"input":[{"role":"user","content":[
                    {"type":"input_text","text":"look"},
                    {"type":"input_image","image_url":"data:image/png;base64,aGVsbG8="}
                ]}]}"#,
            ),
        ] {
            let harness = Harness::new(Posture::Unsafe);
            harness.config.write().unwrap().provider.vision = false;
            let provider = match wire_format {
                WireFormat::Chat => MockProvider::new(vec![
                    Script::Events(vec![text_delta("first"), StreamEvent::Done]),
                    Script::Events(vec![text_delta("second"), StreamEvent::Done]),
                    Script::Events(vec![text_delta("third"), StreamEvent::Done]),
                ]),
                WireFormat::Responses => MockProvider::responses(vec![
                    Script::Events(vec![text_delta("first"), StreamEvent::Done]),
                    Script::Events(vec![text_delta("second"), StreamEvent::Done]),
                    Script::Events(vec![text_delta("third"), StreamEvent::Done]),
                ]),
            };
            let runtime = harness.runtime(provider.clone());
            harness.config.write().unwrap().provider.wire_format = wire_format;

            let mut first = runtime.spawn_turn("one".to_string()).unwrap();
            drain(&mut first).await;
            first.join.await.unwrap();
            harness.write_context(payload);

            let mut second = runtime.spawn_turn("two".to_string()).unwrap();
            let events = drain(&mut second).await;
            second.join.await.unwrap();

            let requests = provider.requests();
            assert_eq!(requests.len(), 2, "{label}");
            let messages = &requests[1].messages;
            assert!(
                messages
                    .iter()
                    .all(|message| message.attachments.is_empty()),
                "{label}: rejected image edit must not send images: {messages:?}"
            );
            assert!(
                messages.iter().any(|message| message.content == "one"),
                "{label}: previous context kept: {messages:?}"
            );
            assert!(
                messages.iter().any(|message| message.content == "first"),
                "{label}: previous assistant reply kept: {messages:?}"
            );
            assert!(
                messages.iter().any(|message| {
                    message.role == Role::System
                        && message.content.starts_with(HARNESS_PREFIX)
                        && message.content.contains("context edit rejected")
                        && message.content.contains("vision")
                }),
                "{label}: rejection note explains vision is disabled: {messages:?}"
            );
            assert!(
                !messages
                    .iter()
                    .any(|message| message.content.contains("context edit loaded")),
                "{label}"
            );
            assert_eq!(events.last(), Some(&AgentEvent::Done), "{label}");
            assert_eq!(
                harness
                    .transcript_types()
                    .iter()
                    .filter(|kind| kind.as_str() == "context_edit_rejected")
                    .count(),
                1,
                "{label}: rejected edit recorded once"
            );
            let bytes = harness.context_bytes();
            assert!(
                !String::from_utf8_lossy(&bytes).contains("data:image/"),
                "{label}: working file restored without image"
            );

            // The restored working file must not trigger the rejection again.
            let mut third = runtime.spawn_turn("three".to_string()).unwrap();
            drain(&mut third).await;
            third.join.await.unwrap();
            assert_eq!(provider.requests().len(), 3, "{label}");
            assert_eq!(
                harness
                    .transcript_types()
                    .iter()
                    .filter(|kind| kind.as_str() == "context_edit_rejected")
                    .count(),
                1,
                "{label}: no repeated rejection loop"
            );
            let third_messages = &provider.requests()[2].messages;
            assert_eq!(
                third_messages
                    .iter()
                    .filter(|message| {
                        message.role == Role::System
                            && message.content.contains("context edit rejected")
                    })
                    .count(),
                1,
                "{label}: only one rejection note accumulated"
            );
        }
    }

    #[tokio::test]
    async fn crash_resume_provider_switch_reserializes_stale_schema() {
        for (label, first_wire, second_wire) in [
            ("chat to responses", WireFormat::Chat, WireFormat::Responses),
            ("responses to chat", WireFormat::Responses, WireFormat::Chat),
        ] {
            let harness = Harness::new(Posture::Unsafe);
            let first_provider = MockProvider::named(
                "first-provider",
                first_wire,
                vec![Script::Events(vec![text_delta("first"), StreamEvent::Done])],
            );
            let second_provider = MockProvider::named(
                "second-provider",
                second_wire,
                vec![Script::Events(vec![
                    text_delta("second"),
                    StreamEvent::Done,
                ])],
            );
            let first_dyn: Arc<dyn Provider> = first_provider.clone();
            let second_dyn: Arc<dyn Provider> = second_provider.clone();
            let factory: ProviderFactory = Arc::new(move |config, _session| {
                Ok(if config.wire_format == first_wire {
                    first_dyn.clone()
                } else {
                    second_dyn.clone()
                })
            });
            harness.config.write().unwrap().provider.wire_format = first_wire;
            let first_runtime = harness.runtime_factory(factory.clone());
            let mut first = first_runtime.spawn_turn("one".to_string()).unwrap();
            drain(&mut first).await;
            first.join.await.unwrap();
            assert_eq!(second_provider.requests().len(), 0);
            let stale = harness.context_bytes();
            match first_wire {
                WireFormat::Chat => {
                    assert!(
                        crate::provider::chat::decode_context(&stale).is_ok(),
                        "{label}: first runtime persisted a Chat working file"
                    );
                }
                WireFormat::Responses => {
                    assert!(
                        crate::provider::responses::decode_context(&stale).is_ok(),
                        "{label}: first runtime persisted a Responses working file"
                    );
                }
            }

            // Simulate a crash/resume in a new runtime running the other wire
            // format. The persisted file still uses the old schema and must be
            // re-serialized instead of decoded with the new codec and rejected.
            harness.config.write().unwrap().provider.wire_format = second_wire;
            let second_runtime = harness.runtime_factory(factory);
            let mut second = second_runtime.spawn_turn("two".to_string()).unwrap();
            let events = drain(&mut second).await;
            second.join.await.unwrap();

            assert_eq!(second_provider.requests().len(), 1, "{label}");
            let messages = &second_provider.requests()[0].messages;
            assert!(
                messages.iter().any(|message| message.content == "two"),
                "{label}: current prompt sent: {messages:?}"
            );
            assert!(
                !messages
                    .iter()
                    .any(|message| message.content.contains("context edit rejected")),
                "{label}: stale schema must not be rejected: {messages:?}"
            );
            let types = harness.transcript_types();
            assert!(
                !types.iter().any(|kind| kind == "context_edit_rejected"),
                "{label}: {types:?}"
            );
            assert!(
                !types.iter().any(|kind| kind == "context_restored"),
                "{label}: {types:?}"
            );
            assert!(
                events.last() == Some(&AgentEvent::Done),
                "{label}: {events:?}"
            );
            let bytes = harness.context_bytes();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            match second_wire {
                WireFormat::Chat => {
                    assert!(value.get("messages").is_some(), "{label}");
                    assert!(value.get("input").is_none(), "{label}");
                    assert_eq!(
                        crate::provider::chat::decode_context(&bytes).unwrap(),
                        second_runtime.history(),
                        "{label}"
                    );
                }
                WireFormat::Responses => {
                    assert!(value.get("input").is_some(), "{label}");
                    assert!(value.get("messages").is_none(), "{label}");
                    assert_eq!(
                        crate::provider::responses::decode_context(&bytes).unwrap(),
                        second_runtime.history(),
                        "{label}"
                    );
                }
            }
            let codec: serde_json::Value = serde_json::from_slice(
                &std::fs::read(harness.session.context_codec_path()).unwrap(),
            )
            .unwrap();
            assert_eq!(
                codec["wire_format"],
                match second_wire {
                    WireFormat::Chat => "chat",
                    WireFormat::Responses => "responses",
                },
                "{label}: sidecar codec updated to the active format"
            );
        }
    }

    #[tokio::test]
    async fn switching_wire_format_reserializes_context_and_ignores_stale_edit() {
        for (label, first_wire, second_wire, stale) in [
            (
                "chat to responses",
                WireFormat::Chat,
                WireFormat::Responses,
                r#"{"messages":[{"role":"user","content":"stale chat edit"}]}"#,
            ),
            (
                "responses to chat",
                WireFormat::Responses,
                WireFormat::Chat,
                r#"{"input":[{"role":"user","content":[{"type":"input_text","text":"stale responses edit"}]}]}"#,
            ),
        ] {
            let harness = Harness::new(Posture::Unsafe);
            let first_provider = MockProvider::named(
                "first-provider",
                first_wire,
                vec![Script::Events(vec![text_delta("first"), StreamEvent::Done])],
            );
            let second_provider = MockProvider::named(
                "second-provider",
                second_wire,
                vec![Script::Events(vec![
                    text_delta("second"),
                    StreamEvent::Done,
                ])],
            );
            let first_dyn: Arc<dyn Provider> = first_provider.clone();
            let second_dyn: Arc<dyn Provider> = second_provider.clone();
            let factory: ProviderFactory = Arc::new(move |config, _session| {
                Ok(if config.wire_format == first_wire {
                    first_dyn.clone()
                } else {
                    second_dyn.clone()
                })
            });
            let runtime = harness.runtime_factory(factory);
            harness.config.write().unwrap().provider.wire_format = first_wire;

            let mut first = runtime.spawn_turn("one".to_string()).unwrap();
            drain(&mut first).await;
            first.join.await.unwrap();

            harness.config.write().unwrap().provider.wire_format = second_wire;
            harness.write_context(stale);

            let mut second = runtime.spawn_turn("two".to_string()).unwrap();
            drain(&mut second).await;
            second.join.await.unwrap();

            assert_eq!(second_provider.requests().len(), 1, "{label}");
            let messages = &second_provider.requests()[0].messages;
            assert!(
                messages.iter().any(|message| message.content == "one"),
                "{label}: prior user context preserved: {messages:?}"
            );
            assert!(
                messages.iter().any(|message| message.content == "first"),
                "{label}: prior assistant context preserved: {messages:?}"
            );
            assert!(
                messages.iter().any(|message| message.content == "two"),
                "{label}: current prompt sent: {messages:?}"
            );
            assert!(
                !messages.iter().any(|message| {
                    message.content == "stale chat edit"
                        || message.content == "stale responses edit"
                        || message.content.contains("context edit")
                }),
                "{label}: stale edit must not be adopted: {messages:?}"
            );
            let bytes = harness.context_bytes();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            match second_wire {
                WireFormat::Chat => {
                    assert!(value.get("messages").is_some(), "{label}");
                    assert!(value.get("input").is_none(), "{label}");
                    assert_eq!(harness.decoded_context(), runtime.history(), "{label}");
                }
                WireFormat::Responses => {
                    assert!(value.get("input").is_some(), "{label}");
                    assert!(value.get("messages").is_none(), "{label}");
                    assert_eq!(
                        crate::provider::responses::decode_context(&bytes).unwrap(),
                        runtime.history(),
                        "{label}"
                    );
                }
            }
            assert_eq!(
                harness.transcript_types(),
                [
                    "user_message",
                    "assistant_message",
                    "user_message",
                    "assistant_message",
                ],
                "{label}: stale edit must not record edit audit events"
            );
        }
    }

    #[tokio::test]
    async fn switching_provider_reserializes_context_and_ignores_stale_edit() {
        let harness = Harness::new(Posture::Unsafe);
        let first_provider = MockProvider::named(
            "provider-a",
            WireFormat::Chat,
            vec![Script::Events(vec![text_delta("first"), StreamEvent::Done])],
        );
        let second_provider = MockProvider::named(
            "provider-b",
            WireFormat::Chat,
            vec![Script::Events(vec![
                text_delta("second"),
                StreamEvent::Done,
            ])],
        );
        let first_dyn: Arc<dyn Provider> = first_provider.clone();
        let second_dyn: Arc<dyn Provider> = second_provider.clone();
        let factory: ProviderFactory = Arc::new(move |config, _session| {
            Ok(if config.name == "provider-a" {
                first_dyn.clone()
            } else {
                second_dyn.clone()
            })
        });
        let runtime = harness.runtime_factory(factory);
        harness.config.write().unwrap().provider.name = "provider-a".to_string();

        let mut first = runtime.spawn_turn("one".to_string()).unwrap();
        drain(&mut first).await;
        first.join.await.unwrap();

        harness.config.write().unwrap().provider.name = "provider-b".to_string();
        harness.write_context(r#"{"messages":[{"role":"user","content":"stale edit"}]}"#);

        let mut second = runtime.spawn_turn("two".to_string()).unwrap();
        drain(&mut second).await;
        second.join.await.unwrap();

        assert_eq!(second_provider.requests().len(), 1);
        let messages = &second_provider.requests()[0].messages;
        assert!(messages.iter().any(|message| message.content == "one"));
        assert!(messages.iter().any(|message| message.content == "first"));
        assert!(messages.iter().any(|message| message.content == "two"));
        assert!(!messages.iter().any(|message| {
            message.content == "stale edit" || message.content.contains("context edit")
        }));
        assert_eq!(harness.decoded_context(), runtime.history());
        assert_eq!(
            harness.transcript_types(),
            [
                "user_message",
                "assistant_message",
                "user_message",
                "assistant_message",
            ]
        );
    }

    fn set_context_window(harness: &Harness, window: usize) {
        harness.config.write().unwrap().provider.context_window = window;
    }

    fn text_with_tokens(tokens: usize) -> String {
        let line = "alpha beta gamma delta epsilon zeta eta theta iota kappa\n";
        let per_line = estimate_text_tokens(line).max(1);
        line.repeat(tokens.div_ceil(per_line))
    }

    fn archive_files(harness: &Harness) -> Vec<PathBuf> {
        let mut files = std::fs::read_dir(harness.session.dir())
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("context.archive-"))
            })
            .collect::<Vec<_>>();
        files.sort();
        files
    }

    fn summary_text() -> String {
        "## Task state\nContinue the long task.\n\n## Findings\nEarlier work is summarized.\n\n## Artifacts and checkpoints\nNo new artifacts.\n\n## Next steps\nFinish the task.".to_string()
    }

    #[tokio::test]
    async fn normal_turn_refusal_is_not_surfaced_as_assistant_output() {
        let harness = Harness::new(Posture::Unsafe);
        let provider = MockProvider::new(vec![Script::Events(vec![
            StreamEvent::Refusal("I cannot help with that".to_string()),
            StreamEvent::Done,
        ])]);
        let runtime = harness.runtime(provider);

        let mut handle = runtime.spawn_turn("hello".to_string()).unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();

        assert!(
            !events.iter().any(|event| match event {
                AgentEvent::TextDelta(text) => text.contains("cannot help"),
                AgentEvent::AssistantComplete(text) => text.contains("cannot help"),
                _ => false,
            }),
            "refusal text must not be UI-visible assistant output: {events:?}"
        );
        assert!(
            !harness
                .transcript_assistant_messages()
                .iter()
                .any(|text| text.contains("cannot help")),
            "{:?}",
            harness.transcript_assistant_messages()
        );
    }

    #[tokio::test]
    async fn short_context_below_compaction_threshold_never_compacts() {
        let harness = Harness::new(Posture::Unsafe);
        set_context_window(&harness, 40_000);
        let provider = MockProvider::new(vec![Script::Events(vec![
            text_delta("short answer"),
            StreamEvent::Done,
        ])]);
        let runtime = harness.runtime(provider.clone());

        let mut handle = runtime.spawn_turn("hello".to_string()).unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].tools.is_empty());
        assert!(archive_files(&harness).is_empty());
        assert!(!events
            .iter()
            .any(|event| matches!(event, AgentEvent::UsageWithPurpose { .. })));
        assert_eq!(
            harness.transcript_types(),
            ["user_message", "assistant_message"]
        );
        assert!(!runtime.history().iter().any(|message| message
            .content
            .starts_with(compaction::SUMMARY_PREFIX.as_str())));
    }

    #[tokio::test]
    async fn threshold_compaction_archives_replaces_and_keeps_recent_tail() {
        let harness = Harness::new(Posture::Unsafe);
        set_context_window(&harness, 40_000);
        let summary = summary_text();
        let provider = MockProvider::new(vec![
            Script::Events(vec![
                text_delta(&summary),
                usage(700, 50),
                StreamEvent::Done,
            ]),
            Script::Events(vec![
                text_delta("continued"),
                usage(100, 10),
                StreamEvent::Done,
            ]),
        ]);
        let runtime = harness.runtime(provider.clone());
        let old_heading = format!("old section {}", text_with_tokens(14_000));
        let recent_heading = format!("recent section {}", text_with_tokens(12_000));
        runtime.inject_user_message(old_heading.clone());
        runtime.inject_user_message(recent_heading.clone());

        let mut handle = runtime.spawn_turn("finish task".to_string()).unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 2, "summary call plus normal task call");
        let summary_request = &requests[0];
        assert!(summary_request.tools.is_empty());
        assert_eq!(summary_request.system, compaction::SUMMARY_SYSTEM_PROMPT);
        assert_eq!(summary_request.messages.len(), 1);
        assert!(summary_request.messages[0].content.contains("old section"));
        assert!(!summary_request.messages[0]
            .content
            .contains("recent section"));

        let normal = &requests[1];
        assert!(!normal.tools.is_empty());
        let messages = &normal.messages;
        assert_eq!(messages[0].role, Role::System);
        assert!(messages[0]
            .content
            .starts_with(compaction::SUMMARY_PREFIX.as_str()));
        assert!(messages[0].content.ends_with(compaction::SUMMARY_SUFFIX));
        assert!(messages[0].content.contains("Earlier work is summarized"));
        assert!(messages.iter().any(|message| {
            message.role == Role::User && message.content.starts_with("recent section")
        }));
        assert_eq!(messages.last().unwrap().content, "finish task");
        assert!(!messages
            .iter()
            .any(|message| message.content.starts_with("old section")));

        let archives = archive_files(&harness);
        assert_eq!(archives.len(), 1);
        let archived_bytes = std::fs::read(&archives[0]).unwrap();
        let archived = crate::provider::chat::decode_context(&archived_bytes).unwrap();
        assert!(archived
            .iter()
            .any(|message| message.content.starts_with("old section")));
        assert!(archived
            .iter()
            .any(|message| message.content.starts_with("recent section")));
        assert!(archived
            .iter()
            .any(|message| message.content == "finish task"));
        assert!(
            estimate_messages_tokens(&archived) > estimate_messages_tokens(&runtime.history()),
            "compacted request must be strictly smaller"
        );

        assert_eq!(harness.decoded_context(), runtime.history());
        assert_eq!(harness.decoded_last_good_context(), runtime.history());
        assert_eq!(runtime.turns_used(), 1, "summary call is not a task turn");
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::UsageWithPurpose {
                usage: Usage {
                    input_tokens: 700,
                    output_tokens: 50,
                    ..
                },
                purpose: UsagePurpose::Compaction,
            }
        )));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::TurnStarted(_)))
                .count(),
            1
        );
        assert!(!events
            .iter()
            .any(|event| matches!(event, AgentEvent::AssistantComplete(text) if text == &summary)));
        assert!(events.contains(&AgentEvent::AssistantComplete("continued".to_string())));

        let types = harness.transcript_types();
        assert_eq!(
            types,
            ["user_message", "context_compacted", "assistant_message"]
        );
        let transcript = std::fs::read_to_string(harness.session.transcript_path()).unwrap();
        let compacted = transcript
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|line| line["type"] == "context_compacted")
            .unwrap();
        assert_eq!(compacted["archive"], archives[0].display().to_string());
        assert_eq!(compacted["summary_input_tokens"], 700);
        assert_eq!(compacted["summary_output_tokens"], 50);
        let meter_note = runtime
            .history()
            .last()
            .expect("meter note appended after the round")
            .content
            .clone();
        assert!(meter_note.contains("total in 800"), "{meter_note}");
        assert!(meter_note.contains(HARNESS_PREFIX), "{meter_note}");
    }

    #[tokio::test]
    async fn threshold_compaction_usage_reaches_trust_telemetry_with_compaction_purpose() {
        let harness = Harness::new(Posture::Unsafe);
        set_context_window(&harness, 40_000);
        let provider = MockProvider::new(vec![
            Script::Events(vec![
                text_delta(&summary_text()),
                cached_usage(600, 40, Some(100)),
                StreamEvent::Done,
            ]),
            Script::Events(vec![
                text_delta("done"),
                cached_usage(80, 8, Some(20)),
                StreamEvent::Done,
            ]),
        ]);
        let runtime = harness.runtime(provider);
        runtime.inject_user_message(format!("old {}", text_with_tokens(14_000)));
        runtime.inject_user_message(format!("recent {}", text_with_tokens(12_000)));

        let mut handle = runtime.spawn_turn("finish".to_string()).unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();

        let compaction_usage = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::UsageWithPurpose {
                    usage,
                    purpose: UsagePurpose::Compaction,
                } => Some(*usage),
                _ => None,
            })
            .expect("compaction usage event");
        assert_eq!(
            compaction_usage,
            Usage {
                input_tokens: 600,
                output_tokens: 40,
                cached_tokens: Some(100),
            }
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::Usage(_)))
                .count(),
            1,
            "normal round usage remains a separate event"
        );
    }

    #[tokio::test]
    async fn rejected_compaction_summaries_leave_original_context_and_stop_notice_fires() {
        let cases: Vec<(&str, Script)> = vec![
            (
                "empty",
                Script::Events(vec![text_delta("   \n"), StreamEvent::Done]),
            ),
            (
                "incomplete",
                Script::EventsWithoutDone(vec![text_delta("## Task state\npartial")]),
            ),
            (
                "refused",
                Script::Events(vec![
                    StreamEvent::Refusal("I cannot help with that".to_string()),
                    StreamEvent::Done,
                ]),
            ),
            (
                "tool-calling",
                Script::Events(vec![
                    text_delta("## Task state\nsummary"),
                    tool_call("summary-call", "echo no"),
                    StreamEvent::Done,
                ]),
            ),
            (
                "non-shrinking",
                Script::Events(vec![
                    text_delta(&text_with_tokens(24_000)),
                    StreamEvent::Done,
                ]),
            ),
        ];

        for (label, script) in cases {
            let harness = Harness::new(Posture::Unsafe);
            set_context_window(&harness, 40_000);
            let provider = MockProvider::new(vec![script]);
            let runtime = harness.runtime(provider.clone());
            let old_a = format!("old a {}", text_with_tokens(19_000));
            let old_b = format!("old b {}", text_with_tokens(19_000));
            runtime.inject_user_message(old_a.clone());
            runtime.inject_user_message(old_b.clone());

            let mut handle = runtime.spawn_turn("oversized".to_string()).unwrap();
            let events = drain(&mut handle).await;
            handle.join.await.unwrap();

            let requests = provider.requests();
            assert_eq!(requests.len(), 1, "{label}: only the summary call runs");
            assert!(requests[0].tools.is_empty(), "{label}");
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    AgentEvent::Notice(message) if message.contains("context window nearly full")
                )),
                "{label}: stop notice must fire as backstop: {events:?}"
            );
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, AgentEvent::Error(_))),
                "{label}: summary failure is not a turn error: {events:?}"
            );
            assert_eq!(events.last(), Some(&AgentEvent::Done), "{label}");
            assert_eq!(runtime.turns_used(), 0, "{label}");
            assert!(archive_files(&harness).is_empty(), "{label}: no archive");
            let history = runtime.history();
            assert!(
                history.iter().any(|message| message.content == old_a),
                "{label}"
            );
            assert!(
                history.iter().any(|message| message.content == old_b),
                "{label}"
            );
            assert!(
                history.iter().any(|message| message.content == "oversized"),
                "{label}"
            );
            assert!(!history.iter().any(|message| message
                .content
                .starts_with(compaction::SUMMARY_PREFIX.as_str())));
            assert_eq!(harness.decoded_context(), history, "{label}");
            assert_eq!(harness.decoded_last_good_context(), history, "{label}");
            let types = harness.transcript_types();
            assert!(
                !types.iter().any(|kind| kind == "context_compacted"),
                "{label}: {types:?}"
            );
            assert!(
                types.iter().any(|kind| kind == "notice"),
                "{label}: stop notice recorded"
            );
        }
    }

    #[tokio::test]
    async fn provider_overflow_triggers_compaction_and_retries_once() {
        let harness = Harness::new(Posture::Unsafe);
        let summary = summary_text();
        let provider = MockProvider::new(vec![
            Script::Error(
                "provider returned HTTP 400: context_length_exceeded: maximum context length exceeded"
                    .to_string(),
            ),
            Script::Events(vec![
                text_delta(&summary),
                usage(500, 40),
                StreamEvent::Done,
            ]),
            Script::Events(vec![
                text_delta("recovered after overflow"),
                usage(120, 12),
                StreamEvent::Done,
            ]),
        ]);
        let runtime = harness.runtime(provider.clone());
        runtime.inject_user_message(format!("old a {}", text_with_tokens(15_000)));
        runtime.inject_user_message(format!("old b {}", text_with_tokens(15_000)));

        let mut handle = runtime.spawn_turn("overflow task".to_string()).unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 3, "failed call, summary call, retried call");
        assert!(!requests[0].tools.is_empty());
        assert!(requests[1].tools.is_empty());
        assert_eq!(requests[1].system, compaction::SUMMARY_SYSTEM_PROMPT);
        assert!(!requests[2].tools.is_empty());
        assert_eq!(requests[2].messages[0].role, Role::System);
        assert!(requests[2].messages[0]
            .content
            .starts_with(compaction::SUMMARY_PREFIX.as_str()));
        assert!(
            estimate_messages_tokens(&requests[2].messages)
                < estimate_messages_tokens(&requests[0].messages)
        );
        assert!(!events
            .iter()
            .any(|event| matches!(event, AgentEvent::Error(_))));
        assert!(events.contains(&AgentEvent::AssistantComplete(
            "recovered after overflow".to_string()
        )));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::TurnStarted(_)))
                .count(),
            1
        );
        assert_eq!(runtime.turns_used(), 1);
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::UsageWithPurpose {
                purpose: UsagePurpose::Compaction,
                ..
            }
        )));
        assert_eq!(
            harness.transcript_types(),
            ["user_message", "context_compacted", "assistant_message"]
        );
        assert_eq!(archive_files(&harness).len(), 1);
        assert_eq!(harness.decoded_context(), runtime.history());
        assert_eq!(harness.decoded_last_good_context(), runtime.history());
    }

    #[tokio::test]
    async fn concurrent_model_edit_during_compaction_wins_and_is_adopted_next() {
        let harness = Harness::new(Posture::Unsafe);
        set_context_window(&harness, 40_000);
        let edited = r#"{"messages":[{"role":"user","content":"model curated context"}]}"#;
        let provider = MockProvider::editing_summary(
            vec![
                Script::Events(vec![
                    text_delta(&summary_text()),
                    usage(300, 20),
                    StreamEvent::Done,
                ]),
                Script::Events(vec![text_delta("continued from edit"), StreamEvent::Done]),
            ],
            harness.session.context_path(),
            edited.to_string(),
        );
        let runtime = harness.runtime(provider.clone());
        runtime.inject_user_message(format!("old a {}", text_with_tokens(13_000)));
        runtime.inject_user_message(format!("old b {}", text_with_tokens(13_000)));

        let mut handle = runtime
            .spawn_turn("trigger compaction".to_string())
            .unwrap();
        let events = drain(&mut handle).await;
        handle.join.await.unwrap();

        let requests = provider.requests();
        assert_eq!(requests.len(), 2, "summary call then normal request");
        assert!(requests[0].tools.is_empty());
        assert!(!requests[1].tools.is_empty());
        let messages = &requests[1].messages;
        assert_eq!(messages[0].content, "model curated context");
        assert!(!messages.iter().any(|message| message
            .content
            .starts_with(compaction::SUMMARY_PREFIX.as_str())));
        assert_eq!(harness.decoded_context(), runtime.history());
        assert!(runtime
            .history()
            .iter()
            .any(|message| message.content == "model curated context"));
        assert!(archive_files(&harness).is_empty());
        let types = harness.transcript_types();
        assert!(
            types.iter().any(|kind| kind == "context_edit_loaded"),
            "{types:?}"
        );
        assert!(
            !types.iter().any(|kind| kind == "context_compacted"),
            "{types:?}"
        );
        assert!(events.contains(&AgentEvent::AssistantComplete(
            "continued from edit".to_string()
        )));
    }

    fn wait_until_gone(pid: i32, limit: Duration) -> bool {
        let started = Instant::now();
        while started.elapsed() < limit {
            if unsafe { libc::kill(pid, 0) } != 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }
}
