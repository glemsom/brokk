//! Turn engine: turn driving, post-round bookkeeping, and tool execution.
//!
//! Context-maintenance orchestration lives in `maintenance.rs`; this module
//! supplies its runtime host adapter. See `docs/architecture/runtime.md` (turn.rs
//! contract).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agent::{AgentEvent, AgentHandle, AgentParams, CompactionHandle, INTERRUPTED_NOTICE};
use crate::bash::{self, BashCall, BashOutcome};
use crate::context_maintenance::MaintenancePolicy;
use crate::conversation::Conversation;
use crate::maintenance::{self, MaintenanceHost, PassRequest, PassTrigger};
use crate::meter::{format_status_line, MeterSnapshot, UsageTotals};
use crate::pricing;
pub(crate) use crate::provider::failure::LoopRetry;
use crate::provider::failure::{self, RoundDisposition};
use crate::provider::retry::{self, RetryPolicy};
use crate::provider::{
    is_provider_context_overflow, is_provider_context_rejection, redact_credentials,
    sanitize_tool_arguments, ChatMessage, ImagePart, ProviderRequest, Role, ToolCall, Usage,
};
use crate::sandbox::Sandbox;
use crate::session::{Session, TranscriptEvent, TranscriptToolCall, TranscriptUsage};
use crate::stream_collector::{
    collect_stream, CollectedStream, CollectorMode, RoundEnd, StreamSink,
};
use crate::working_context::{CompactionOutcome, ContextLoadOutcome, WorkingContext};

/// The marker appended to a committed segment on the interruption path. The
/// bracket keeps it readable as markup rather than as something the model said.
const INTERRUPTED_MARKER: &str = "[interrupted]";

/// The runtime state shared by every turn and by [`crate::agent::AgentRuntime`].
#[derive(Clone)]
pub(crate) struct RuntimeCore {
    state: Arc<Mutex<AgentState>>,
    params: Box<AgentParams>,
    /// Live system prompt. It stays byte-stable across turns and skill-catalog
    /// rescans; only explicit workspace/sandbox/settings updates replace it.
    system_prompt: Arc<Mutex<String>>,
}

impl RuntimeCore {
    pub(crate) fn new(params: AgentParams, system_prompt: impl Into<String>) -> Self {
        let next_seq = next_output_sequence(&params.session);
        let system_prompt = system_prompt.into();
        // Seed the runtime's history with its single harness-generated initial
        // context message. Constructing the conversation places it first in
        // every provider request, and it never becomes a UI block or audit
        // transcript event.
        let conversation = Conversation::new(params.initial_context.clone());
        Self {
            state: Arc::new(Mutex::new(AgentState {
                turns_used: 0,
                busy: false,
                next_seq,
                usage_totals: UsageTotals::default(),
                estimated_cost: 0.0,
                provider_model: String::new(),
                started: Instant::now(),
                delivered_catalog: params.skills_catalog.clone(),
                current_catalog: params.skills_catalog.clone(),
                delivered_mcp_catalog: crate::prompt::normalized_mcp_catalog(&params.mcp_catalog),
                current_mcp_catalog: crate::prompt::normalized_mcp_catalog(&params.mcp_catalog),
                working: WorkingContext::new(params.session.clone(), conversation),
            })),
            params: Box::new(params),
            system_prompt: Arc::new(Mutex::new(system_prompt)),
        }
    }

    pub(crate) fn set_system_prompt(&self, prompt: String) {
        *self
            .system_prompt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = prompt;
    }

    pub(crate) fn system_prompt(&self) -> String {
        self.system_prompt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn set_skill_catalog(&self, catalog: String) {
        self.lock().current_catalog = catalog;
    }

    pub(crate) fn set_mcp_catalog(&self, catalog: String) {
        self.lock().current_mcp_catalog = crate::prompt::normalized_mcp_catalog(&catalog);
    }

    pub(crate) fn inject_user_message(&self, content: String) {
        let mut state = self.lock();
        state.working.append_user_message(content);
    }

    pub(crate) fn inject_contract_message(&self, content: String) {
        let mut state = self.lock();
        state.working.append_contract_message(content);
    }

    pub(crate) fn spawn_turn(
        &self,
        prompt: String,
        attachments: Vec<ImagePart>,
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
        let engine = TurnEngine {
            params: (*self.params).clone(),
            state: self.state.clone(),
            system_prompt: self.system_prompt.clone(),
            events: tx,
            cancel: cancel.clone(),
        };
        let join = tokio::spawn(async move {
            engine.run_turn(prompt, attachments).await;
        });

        Ok(AgentHandle {
            events: rx,
            cancel,
            join,
        })
    }

    /// See [`crate::agent::AgentRuntime::spawn_compaction`].
    pub(crate) fn spawn_compaction(&self) -> anyhow::Result<CompactionHandle> {
        {
            let mut state = self.lock();
            if state.busy {
                return Err(anyhow!("an agent turn or compaction is already running"));
            }
            state.busy = true;
        }

        let (tx, rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let state = self.state.clone();
        let params = (*self.params).clone();
        let system_prompt = self.system_prompt.clone();
        let join = tokio::spawn(async move {
            let outcome = {
                let (provider_config, smart_zone_percent, system) = {
                    let config = params
                        .config
                        .read()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let system = system_prompt
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone();
                    (
                        config.provider.clone(),
                        config.context_maintenance.smart_zone_percent,
                        system,
                    )
                };
                let policy =
                    MaintenancePolicy::new(provider_config.context_window, smart_zone_percent);
                let host = StateMaintenanceHost { state: &state };
                match (params.provider_factory)(&provider_config, &params.session) {
                    Ok(provider) => {
                        lock_agent_state(&state)
                            .working
                            .bind_provider(&provider, &provider_config);
                        let load_notices = {
                            let mut state = lock_agent_state(&state);
                            state.working.load_maintenance_state_if_needed();
                            if params.session.context_path().exists() {
                                state.working.reserialize_if_codec_changed();
                            }
                            state.load_initial_context_if_needed(provider_config.vision);
                            state.working.take_notices()
                        };
                        for event in load_notices {
                            let _ = tx.send(event);
                        }
                        let current_turn_start = {
                            let state = lock_agent_state(&state);
                            state.working.conversation().len()
                        };
                        let report = maintenance::run_pass(
                            &host,
                            PassRequest {
                                provider: &provider,
                                provider_config: &provider_config,
                                policy: &policy,
                                system: &system,
                                current_turn_start,
                                trigger: PassTrigger::Manual,
                                cancel: &cancel_task,
                                events: Some(&tx),
                            },
                        )
                        .await;
                        let outcome =
                            report
                                .compaction
                                .unwrap_or_else(|| CompactionOutcome::Failed {
                                    reason: "manual compaction produced no compaction outcome"
                                        .to_string(),
                                    usage: None,
                                });
                        match &outcome {
                            CompactionOutcome::Failed { reason, .. } => {
                                let reason = redact_credentials(reason);
                                let _ = tx.send(AgentEvent::Error(format!(
                                    "compaction failed: {reason}"
                                )));
                            }
                            CompactionOutcome::EditWon { .. } => {
                                let _ = tx.send(AgentEvent::Error(
                                    "compaction aborted: context changed during compaction; original context kept"
                                        .to_string(),
                                ));
                            }
                            CompactionOutcome::Compacted { .. } | CompactionOutcome::Trimmed => {}
                        }
                        outcome
                    }
                    Err(error) => {
                        let reason =
                            redact_credentials(&format!("failed to build provider: {error:#}"));
                        let _ = tx.send(AgentEvent::Error(format!("compaction failed: {reason}")));
                        let outcome = CompactionOutcome::Failed {
                            reason,
                            usage: None,
                        };
                        maintenance::record_failed_compaction_pass(
                            &host, &policy, &system, &outcome,
                        );
                        outcome
                    }
                }
            };
            let _ = tx.send(AgentEvent::Done);
            lock_agent_state(&state).busy = false;
            outcome
        });

        Ok(CompactionHandle {
            events: rx,
            cancel,
            join,
        })
    }

    pub(crate) fn update_session(&mut self, sandbox: Arc<Sandbox>, system_prompt: String) {
        self.set_system_prompt(system_prompt);
        self.params.sandbox = sandbox;
    }

    pub(crate) fn session(&self) -> Session {
        self.params.session.clone()
    }

    pub(crate) fn history(&self) -> Vec<ChatMessage> {
        self.lock().working.conversation().snapshot()
    }

    pub(crate) fn turns_used(&self) -> u32 {
        self.lock().turns_used
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.lock().busy
    }

    #[cfg(test)]
    pub(crate) fn expire_maintenance_cooldown(&self) {
        self.lock().working.expire_pass_cooldown_for_test();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, AgentState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[derive(Debug)]
pub(crate) struct AgentState {
    turns_used: u32,
    busy: bool,
    pub(crate) next_seq: usize,
    usage_totals: UsageTotals,
    /// Cumulative estimated cost in USD across every round whose model has
    /// known pricing; stays 0.0 (and renders no cost) when pricing is unknown.
    estimated_cost: f64,
    /// Model id of the turn that last mutated usage, refreshed at every
    /// provider call (the turn loop freezes the model config per turn).
    provider_model: String,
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
    /// MCP catalog section most recently delivered to the model (initially the
    /// one embedded in `initial_context`, normalized like that message).
    delivered_mcp_catalog: String,
    /// Latest MCP catalog section observed by this runtime, delivered at the
    /// next turn boundary only when it differs from the delivered one.
    current_mcp_catalog: String,
    /// Harness-owned working-context bookkeeping and its provider codec identity.
    pub(crate) working: WorkingContext,
}

impl AgentState {
    #[cfg(test)]
    pub(crate) fn new_for_tool_record(working: WorkingContext) -> Self {
        Self {
            turns_used: 0,
            busy: false,
            next_seq: 0,
            usage_totals: UsageTotals::default(),
            estimated_cost: 0.0,
            provider_model: String::new(),
            started: Instant::now(),
            delivered_catalog: String::new(),
            current_catalog: String::new(),
            delivered_mcp_catalog: crate::prompt::normalized_mcp_catalog(""),
            current_mcp_catalog: crate::prompt::normalized_mcp_catalog(""),
            working,
        }
    }

    fn load_initial_context_if_needed(&mut self, vision: bool) {
        if let ContextLoadOutcome::Corrupted { reason } =
            self.working.load_initial_if_needed(vision)
        {
            self.working.recover_corrupted_working_file(&reason);
        }
    }

    /// Appends one compact harness catalog-update note if the latest observed
    /// catalog differs from the last delivered catalog.
    ///
    /// Called only at a turn boundary, before the new user prompt is pushed,
    /// so in-flight prompts see a stable history and unchanged catalogs are
    /// silent.
    fn deliver_catalog_update(&mut self) {
        if self.current_catalog != self.delivered_catalog {
            let note = crate::prompt::catalog_update_note(&self.current_catalog);
            self.working.append_system_note(note);
            self.delivered_catalog = self.current_catalog.clone();
        }
        if self.current_mcp_catalog != self.delivered_mcp_catalog {
            let note = crate::prompt::mcp_catalog_update_note(&self.current_mcp_catalog);
            self.working.append_system_note(note);
            self.delivered_mcp_catalog = self.current_mcp_catalog.clone();
        }
    }

    /// Applies the latest usage snapshot from one provider round trip exactly
    /// once.
    fn apply_round_usage(&mut self, usage: Option<Usage>, model: &str, system: &str) {
        if let Some(usage) = usage {
            self.working.anchor_round_usage(&usage, system);
            self.usage_totals.apply(&usage);
            if let Some(cost) = pricing::estimate_cost(model, &usage) {
                self.estimated_cost += cost;
            }
        }
    }

    /// Repairs malformed tool-call arguments in the owned history.
    ///
    /// Returns the ids of the repaired calls plus the full history, so the
    /// caller can replace the conversation only when something changed. Only
    /// arguments that cannot parse as a JSON object are touched.
    fn repair_invalid_tool_calls(&mut self) -> (Vec<String>, Vec<ChatMessage>) {
        let mut repaired = Vec::new();
        let history = self
            .working
            .conversation()
            .messages()
            .iter()
            .map(|message| {
                if message.role != Role::Assistant || message.tool_calls.is_empty() {
                    return message.clone();
                }
                let calls: Vec<ToolCall> = message
                    .tool_calls
                    .iter()
                    .map(|call| {
                        let sanitized = sanitize_tool_arguments(call.arguments.clone());
                        if sanitized != call.arguments {
                            repaired.push(call.id.clone());
                        }
                        ToolCall::new(&call.id, &call.name, sanitized)
                    })
                    .collect();
                ChatMessage {
                    role: message.role,
                    content: message.content.clone(),
                    tool_calls: calls,
                    tool_call_id: message.tool_call_id.clone(),
                    attachments: message.attachments.clone(),
                }
            })
            .collect();
        (repaired, history)
    }

    /// Applies usage from an isolated compaction summary call to the runtime's
    /// cumulative spend without anchoring the next-request context estimate.
    fn apply_compaction_usage(&mut self, usage: Usage, model: &str) {
        self.usage_totals.apply(&usage);
        if let Some(cost) = pricing::estimate_cost(model, &usage) {
            self.estimated_cost += cost;
        }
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
        let base_estimate = self.working.context_size(system).tokens();
        let elapsed = self.started.elapsed();
        let mut context_tokens = base_estimate;
        for _ in 0..8 {
            let line = self.render_status_line(context_tokens, context_window, elapsed);
            let note = ChatMessage::text(Role::System, line.clone());
            let next = base_estimate
                + self
                    .working
                    .calibrated_messages_tokens(std::slice::from_ref(&note));
            if next == context_tokens {
                self.working.append_system_note(line);
                return;
            }
            context_tokens = next;
        }
        let line = self.render_status_line(context_tokens, context_window, elapsed);
        self.working.append_system_note(line);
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
            estimated_cost: (self.estimated_cost > 0.0).then_some(self.estimated_cost),
        })
    }
}

/// One turn's shared state handles.
struct TurnEngine {
    params: AgentParams,
    state: Arc<Mutex<AgentState>>,
    system_prompt: Arc<Mutex<String>>,
    events: mpsc::UnboundedSender<AgentEvent>,
    cancel: CancellationToken,
}

/// Forwards live turn stream events to the UI event channel.
struct TurnEventSink<'a> {
    events: &'a mpsc::UnboundedSender<AgentEvent>,
}

impl StreamSink for TurnEventSink<'_> {
    fn text_delta(&mut self, delta: String) {
        let _ = self.events.send(AgentEvent::TextDelta(delta));
    }

    fn usage(&mut self, usage: Usage) {
        let _ = self.events.send(AgentEvent::Usage(usage));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TurnLoopState {
    retry: LoopRetry,
    /// A threshold-triggered compaction attempt has already run since the last
    /// completed tool round.
    threshold_compaction_tried: bool,
    /// Consecutive transient-failure retries for the current provider round;
    /// resets as soon as one round completes successfully.
    transient_attempts: u32,
    /// Retry index of the current round shape, recorded on each `Round` event
    /// as `retry_attempt`; reset when the loop advances to a new round.
    round_attempt: u32,
}

impl TurnLoopState {
    fn new() -> Self {
        Self {
            retry: LoopRetry::None,
            threshold_compaction_tried: false,
            transient_attempts: 0,
            round_attempt: 0,
        }
    }

    fn same_turn(&self) -> bool {
        self.retry != LoopRetry::None
    }
}

impl TurnEngine {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, AgentState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn system_prompt_string(&self) -> String {
        self.system_prompt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn record_notice(&self, message: &str) {
        self.params
            .session
            .record_or_warn(&TranscriptEvent::notice(message));
    }

    fn emit_turn_cap_notice(&self, used: u32, cap: u32) {
        let message = format!("session turn cap reached ({used}/{cap}) — start a new session");
        self.record_notice(&message);
        let _ = self.events.send(AgentEvent::Notice(message));
    }

    fn emit_notices(&self, notices: Vec<AgentEvent>) {
        for event in notices {
            let _ = self.events.send(event);
        }
    }

    fn load_initial_context_if_needed(&self, vision: bool) -> Option<(usize, usize)> {
        let (notices, resumed_tail) = {
            let mut state = self.lock_state();
            state.load_initial_context_if_needed(vision);
            (
                state.working.take_notices(),
                state.working.take_resumed_tail(),
            )
        };
        self.emit_notices(notices);
        resumed_tail
    }

    /// Heals malformed tool-call arguments in history after a provider rejected
    /// the request for them, returning whether anything changed.
    ///
    /// Malformed tool-call arguments in history are repaired in place so the
    /// next attempt can succeed.
    fn repair_invalid_tool_calls(&self) -> bool {
        let (repaired, history) = {
            let mut state = self.lock_state();
            state.repair_invalid_tool_calls()
        };
        if repaired.is_empty() {
            return false;
        }
        tracing::warn!(calls = %repaired.join(","), "repaired malformed tool call arguments");
        self.params
            .session
            .record_or_warn(&TranscriptEvent::notice(format!(
                "repaired malformed tool call arguments ({})",
                repaired.join(", ")
            )));

        {
            let mut state = self.lock_state();
            state.working.replace_history(history);
        }
        true
    }

    async fn run_turn(self, prompt: String, attachments: Vec<ImagePart>) {
        let result = self.drive_turn(&prompt, &attachments).await;

        if let Err(message) = result {
            self.params
                .session
                .record_or_warn(&TranscriptEvent::error(message.clone()));
            let _ = self.events.send(AgentEvent::Error(message));
        }

        let _ = self.events.send(AgentEvent::Done);
        self.lock_state().busy = false;
    }

    async fn drive_turn(&self, prompt: &str, attachments: &[ImagePart]) -> Result<(), String> {
        // Freeze everything a turn depends on. Settings saved while the turn
        // runs (even between provider calls) must not change this turn's
        // model, context window, or provider instance.
        let (turn_cap, provider_config, context_window, smart_zone_percent) = {
            let config = self
                .params
                .config
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                config.session_turn_cap,
                config.provider.clone(),
                config.provider.context_window,
                config.context_maintenance.smart_zone_percent,
            )
        };
        let maintenance_policy = MaintenancePolicy::new(context_window, smart_zone_percent);

        let mut current_turn_start = {
            let mut state = self.lock_state();
            if state.turns_used >= turn_cap {
                let used = state.turns_used;
                drop(state);
                self.emit_turn_cap_notice(used, turn_cap);
                return Ok(());
            }
            // Turn boundary: deliver any catalog change observed since the
            // last delivered catalog as its own harness context note, before
            // this turn's user prompt. In-flight providers never see mid-turn
            // changes.
            state.deliver_catalog_update();
            if attachments.is_empty() {
                state.working.append_user_message(prompt);
            } else {
                state
                    .working
                    .append_user_message_with_images(prompt, attachments.to_vec());
            }
            let current_turn_start = state.working.conversation().len().saturating_sub(1);
            // Opening the turn before anything is written is what makes the
            // prompt and its first provider round one groupable unit; later
            // rounds of the same prompt open their own index.
            let _ = self.params.session.begin_turn();
            current_turn_start
        };
        self.params
            .session
            .record_or_warn(&TranscriptEvent::user_message(prompt));

        let provider = (self.params.provider_factory)(&provider_config, &self.params.session)
            .map_err(|error| format!("failed to build provider: {error:#}"))?;

        {
            let mut state = self.lock_state();
            state.working.bind_provider(&provider, &provider_config);
        }

        // A provider/wire-format switch invalidates the previous working file.
        // Re-serialize the current internal context into the new native schema
        // and overwrite the file before the initial load so a stale file from
        // the old schema is never interpreted as the new format.
        {
            let mut state = self.lock_state();
            let AgentState { working, .. } = &mut *state;
            working.reserialize_if_codec_changed();
        }

        let host = StateMaintenanceHost { state: &self.state };
        let mut loop_state = TurnLoopState::new();
        loop {
            if self.cancel.is_cancelled() {
                self.commit_assistant_segment("", true, &[]);
                return Ok(());
            }

            // Load the persisted working context once at runtime start, then
            // write the current conversation so the working file matches what
            // will be sent (including any prompt/note appended since the last
            // turn). On-disk edits after that first load are never adopted.
            if let Some((tail_start, old_saved_len)) =
                self.load_initial_context_if_needed(provider_config.vision)
            {
                current_turn_start = tail_start + current_turn_start.saturating_sub(old_saved_len);
            }
            self.lock_state().working.sync();

            let model = provider_config.model.clone();
            let system = self.system_prompt_string();
            self.lock_state().provider_model = model.clone();
            let maintenance_report = maintenance::run_pass(
                &host,
                PassRequest {
                    provider: &provider,
                    provider_config: &provider_config,
                    policy: &maintenance_policy,
                    system: &system,
                    current_turn_start,
                    trigger: PassTrigger::Automatic,
                    cancel: &self.cancel,
                    events: Some(&self.events),
                },
            )
            .await;
            if maintenance_report.skipped.is_none() && self.cancel.is_cancelled() {
                self.commit_assistant_segment("", true, &[]);
                return Ok(());
            }

            let (history, estimate, last_resort_floor) = {
                let state = self.lock_state();
                let floor = if state
                    .working
                    .maintenance_state()
                    .last_post_pass_estimate
                    .is_some()
                {
                    maintenance_policy.trigger_tokens()
                } else {
                    0
                };
                (
                    state.working.conversation().snapshot(),
                    state.working.context_size(&system).tokens(),
                    floor,
                )
            };
            let iteration_retry = loop_state.retry;
            match failure::plan_context_gate(
                estimate,
                context_window,
                last_resort_floor,
                iteration_retry,
                loop_state.threshold_compaction_tried,
            ) {
                failure::ContextGate::Proceed => {}
                failure::ContextGate::TryCompaction => {
                    loop_state.threshold_compaction_tried = true;
                    let report = maintenance::run_pass(
                        &host,
                        PassRequest {
                            provider: &provider,
                            provider_config: &provider_config,
                            policy: &maintenance_policy,
                            system: &system,
                            current_turn_start,
                            trigger: PassTrigger::LastResort,
                            cancel: &self.cancel,
                            events: Some(&self.events),
                        },
                    )
                    .await;
                    match report.compaction {
                        Some(CompactionOutcome::Compacted { .. })
                        | Some(CompactionOutcome::Trimmed)
                        | Some(CompactionOutcome::EditWon { .. }) => {
                            continue;
                        }
                        Some(CompactionOutcome::Failed { reason, .. }) => {
                            let reason = redact_credentials(&reason);
                            tracing::warn!(%reason, "context compaction failed; keeping original context");
                            // A failed attempt must not defer the stop check
                            // past this iteration: re-plan with the attempt
                            // consumed, which can only yield the stop notice.
                            if let failure::ContextGate::Stop(message) = failure::plan_context_gate(
                                estimate,
                                context_window,
                                last_resort_floor,
                                iteration_retry,
                                true,
                            ) {
                                self.record_notice(&message);
                                let _ = self.events.send(AgentEvent::Notice(message));
                                return Ok(());
                            }
                        }
                        None => {}
                    }
                }
                failure::ContextGate::Stop(message) => {
                    self.record_notice(&message);
                    let _ = self.events.send(AgentEvent::Notice(message));
                    return Ok(());
                }
            }

            let same_turn = loop_state.same_turn();
            loop_state.retry = LoopRetry::None;
            if same_turn {
                // The retried provider call belongs to the already-started
                // turn; it does not consume another turn slot or emit a
                // duplicate TurnStarted.
            } else {
                let turn = {
                    let mut state = self.lock_state();
                    if state.turns_used >= turn_cap {
                        let used = state.turns_used;
                        drop(state);
                        self.emit_turn_cap_notice(used, turn_cap);
                        return Ok(());
                    }
                    state.turns_used += 1;
                    state.turns_used
                };
                let _ = self.events.send(AgentEvent::TurnStarted(turn));
            }

            let request = ProviderRequest {
                model: model.clone(),
                system: system.clone(),
                messages: history,
                tools: vec![bash::tool().clone()],
                reasoning_effort: provider_config.reasoning_effort,
            };
            let message_count = request.messages.len() as u64;
            let tool_count = request.tools.len() as u64;
            let retry_attempt = loop_state.round_attempt;

            let round_started = Instant::now();
            let CollectedStream {
                text,
                calls,
                usage,
                end,
                ..
            } = {
                let mut sink = TurnEventSink {
                    events: &self.events,
                };
                collect_stream(
                    &provider,
                    request,
                    &self.cancel,
                    CollectorMode::Turn { sink: &mut sink },
                )
                .await
            };
            let duration_ms = round_started.elapsed().as_millis() as u64;
            let outcome = match &end {
                RoundEnd::Completed => "completed",
                RoundEnd::Interrupted => "interrupted",
                RoundEnd::Failed { .. } => "failed",
            };
            let transcript_usage = usage.map(|usage| TranscriptUsage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cached_tokens: usage.cached_tokens,
            });
            self.params.session.record_or_warn(&TranscriptEvent::round(
                &model,
                provider.name(),
                provider.wire_format(),
                message_count,
                tool_count,
                estimate as u64,
                transcript_usage,
                retry_attempt,
                outcome,
                duration_ms,
            ));

            if let RoundEnd::Failed { message, .. } = &end {
                if is_provider_context_rejection(message) && !is_provider_context_overflow(message)
                {
                    maintenance::revert_rejected_maintenance(
                        &host,
                        &maintenance_policy,
                        &system,
                        message,
                    );
                }
                self.lock_state().working.accept_provider_result();
                let mut tried = failure::TriedRules::default();
                loop {
                    match failure::next_recovery(
                        message,
                        iteration_retry,
                        loop_state.transient_attempts,
                        tried,
                    ) {
                        None => break,
                        Some(failure::RecoveryAction::CompactOverflow) => {
                            let report = maintenance::run_pass(
                                &host,
                                PassRequest {
                                    provider: &provider,
                                    provider_config: &provider_config,
                                    policy: &maintenance_policy,
                                    system: &system,
                                    current_turn_start,
                                    trigger: PassTrigger::LastResort,
                                    cancel: &self.cancel,
                                    events: Some(&self.events),
                                },
                            )
                            .await;
                            match report.compaction {
                                Some(CompactionOutcome::Compacted { .. })
                                | Some(CompactionOutcome::Trimmed)
                                | Some(CompactionOutcome::EditWon { .. }) => {
                                    loop_state.retry = LoopRetry::OverflowCompacted;
                                    break;
                                }
                                Some(CompactionOutcome::Failed { reason, .. }) => {
                                    let reason = redact_credentials(&reason);
                                    tracing::warn!(%reason, "overflow-triggered compaction failed; keeping original context");
                                    tried.mark_tried(false);
                                }
                                None => {
                                    tried.mark_tried(false);
                                }
                            }
                        }
                        // The runtime heals malformed tool-call arguments in
                        // history before retrying the same turn.
                        Some(failure::RecoveryAction::RepairToolCalls) => {
                            if self.repair_invalid_tool_calls() {
                                loop_state.retry = LoopRetry::InvalidToolCallsRepaired;
                                break;
                            }
                            tried.mark_tried(true);
                        }
                        // The planned delay carries no jitter; the actual
                        // sleep delay is drawn here so the plan stays pure.
                        Some(failure::RecoveryAction::Backoff(attempt, _)) => {
                            if self.cancel.is_cancelled() {
                                break;
                            }
                            let policy = RetryPolicy::default();
                            let jitter = fastrand::f64();
                            let delay = retry::backoff_delay(&policy, attempt - 1, jitter);
                            let _ = self.events.send(AgentEvent::Status(format!(
                                "transient provider error — retrying in {:.1}s (attempt {}/{})",
                                delay.as_secs_f64(),
                                attempt,
                                policy.max_attempts
                            )));
                            tokio::select! {
                                _ = self.cancel.cancelled() => {
                                    self.commit_assistant_segment("", true, &[]);
                                    return Ok(());
                                }
                                _ = tokio::time::sleep(delay) => {}
                            }
                            loop_state.transient_attempts = attempt;
                            loop_state.retry = LoopRetry::TransientBackoff;
                            break;
                        }
                    }
                }
                if loop_state.same_turn() {
                    loop_state.round_attempt += 1;
                    continue;
                }
            }

            match self
                .finish_round(
                    &model,
                    &system,
                    RoundWork {
                        text: &text,
                        calls,
                        usage,
                        end,
                        context_window,
                    },
                )
                .await
            {
                Ok(RoundDisposition::Continue) => {
                    loop_state.threshold_compaction_tried = false;
                    loop_state.transient_attempts = 0;
                    loop_state.round_attempt = 0;
                }
                Ok(RoundDisposition::Done) => return Ok(()),
                Err(message) => return Err(message),
            }
        }
    }

    /// The single post-round bookkeeping point for every provider round trip.
    ///
    /// Every path that completed (or failed, or was interrupted, or timed out)
    /// after a provider request reaches this function exactly once. It commits
    /// the assistant segment, applies the round's latest usage snapshot once,
    /// runs any tool calls, and appends exactly one harness meter note before
    /// returning.
    async fn finish_round(
        &self,
        model: &str,
        system: &str,
        work: RoundWork<'_>,
    ) -> Result<RoundDisposition, String> {
        let RoundWork {
            text,
            calls,
            usage,
            end,
            context_window,
        } = work;
        let has_calls = !calls.is_empty();
        match &end {
            RoundEnd::Completed if has_calls => {
                // Commit the narration now, not at end of turn, so it stays
                // above the tool rows it preceded instead of being painted
                // under them.
                self.commit_assistant_segment(text, false, &calls);
            }
            RoundEnd::Completed => self.commit_assistant_segment(text, false, &[]),
            RoundEnd::Interrupted => self.commit_assistant_segment(text, true, &[]),
            RoundEnd::Failed { interrupted, .. } => {
                self.commit_assistant_segment(text, *interrupted, &[]);
            }
        }

        self.lock_state().apply_round_usage(usage, model, system);
        self.lock_state().working.accept_provider_result();

        let disposition = failure::plan_round_disposition(&end, has_calls);
        // The planner cannot run tool calls; a call error fails the round even
        // though the plan said to continue.
        let disposition = if disposition == RoundDisposition::Continue {
            let mut tool_error = None;
            for call in calls {
                if self.cancel.is_cancelled() {
                    break;
                }
                if let Err(error) = self.run_tool_call(call).await {
                    tool_error = Some(error);
                    break;
                }
            }
            if let Some(error) = tool_error {
                Err(error)
            } else if self.cancel.is_cancelled() {
                self.commit_assistant_segment("", true, &[]);
                Ok(RoundDisposition::Done)
            } else {
                Ok(disposition)
            }
        } else if let RoundEnd::Failed { message, .. } = end {
            Err(message)
        } else {
            Ok(disposition)
        };

        {
            let system = self.system_prompt_string();
            let mut state = self.lock_state();
            state.append_meter_note(&system, context_window);
        }
        self.lock_state().working.sync();
        // Only a round that continues with another provider request opens the
        // next transcript index, so this round's tool events stay grouped with
        // the round that produced them.
        if matches!(disposition, Ok(RoundDisposition::Continue)) {
            self.params.session.begin_turn();
        }
        disposition
    }

    async fn run_tool_call(&self, mut call: ToolCall) -> Result<(), String> {
        let call_id = call.id.clone();
        // History only ever holds verified arguments, but a call can reach here
        // without passing the boundary (a resumed session, a persisted working
        // file), so it is normalized before dispatch.
        let call = ToolCall::new(call.id, call.name, std::mem::take(&mut call.arguments));
        let parsed = parse_bash_call(&call.arguments);

        let parsed = match parsed {
            Ok(parsed) => parsed,
            Err(error) => {
                let command = if call.arguments.is_empty() {
                    "<invalid arguments>".to_string()
                } else {
                    call.arguments.clone()
                };
                return self.invalid_tool_call(call_id, command, error);
            }
        };

        let timeout_secs = parsed.effective_timeout_secs();
        let record = crate::tool_record::ToolCallRecord::start(
            &self.params.session,
            &self.events,
            &self.state,
            &call_id,
            &parsed.command,
            &parsed.description,
            timeout_secs,
        );
        let seq = record.reserve_seq();

        let outcome = bash::execute(
            &self.params.sandbox,
            &self.params.session,
            &parsed,
            seq,
            self.cancel.clone(),
        )
        .await
        .map_err(|error| format!("bash tool failed: {error:#}"))?;
        let git_hook_warning = outcome.git_hook_warning.clone();

        record.finish(outcome);
        if let Some(warning) = git_hook_warning {
            let message = warning.to_string();
            self.record_notice(&message);
            let _ = self.events.send(AgentEvent::Notice(message));
        }
        Ok(())
    }

    /// Records a call whose arguments were rejected as feedback for that call.
    ///
    /// The audit record and the tool result are the only places the payload
    /// survives, so `command` is never normalized here even though history keeps
    /// valid JSON only.
    fn invalid_tool_call(
        &self,
        call_id: String,
        command: String,
        error: String,
    ) -> Result<(), String> {
        let feedback = format!("error: {error}");
        let timeout_secs = crate::sandbox::DEFAULT_TIMEOUT_SECS;
        let record = crate::tool_record::ToolCallRecord::start(
            &self.params.session,
            &self.events,
            &self.state,
            &call_id,
            &command,
            "",
            timeout_secs,
        );
        let outcome = BashOutcome {
            exit_code: None,
            signal: None,
            output: feedback,
            inline: true,
            path: None,
            bytes: 0,
            lines: 0,
            truncated: false,
            timed_out: false,
            interrupted: false,
            elapsed: Duration::ZERO,
            git_hook_warning: None,
        };
        record.finish(outcome);
        Ok(())
    }

    /// Ends a streamed assistant text segment; see [`SegmentCommitter`].
    fn commit_assistant_segment(&self, text: &str, interrupted: bool, calls: &[ToolCall]) {
        SegmentCommitter {
            state: &self.state,
            session: &self.params.session,
            events: &self.events,
        }
        .commit(text, interrupted, calls);
    }
}

/// The commit rules for one assistant text segment, as produced by
/// [`plan_segment_commit`].
///
/// A segment is committed in exactly one place, so every way it can end —
/// narration before tool calls, final answer, interruption, and a failed
/// provider — records exactly one history message, one transcript event, and
/// one [`AgentEvent::AssistantComplete`]. A segment is announced to the UI at
/// most once, and the interruption marker never rides along with the text: it
/// is a separate notice on the interruption path only.
#[derive(Debug, PartialEq, Eq)]
struct SegmentCommit {
    /// History content: the text with the interruption marker composed in
    /// (marker alone when nothing was said).
    content: String,
    /// The text as actually said, empty when there is no text to announce.
    complete_text: String,
    /// Tool calls that follow the narration, carried on the same history
    /// message so the provider sees `tool_calls` answered by `tool` results.
    calls: Vec<ToolCall>,
    record_transcript: bool,
    announce_complete: bool,
    notice_interrupted: bool,
}

/// Plans the commit of one assistant text segment. Returns `None` when the
/// segment carries nothing: no text, not interrupted, no calls.
fn plan_segment_commit(text: &str, interrupted: bool, calls: &[ToolCall]) -> Option<SegmentCommit> {
    let trimmed = text.trim();
    if trimmed.is_empty() && !interrupted && calls.is_empty() {
        return None;
    }
    let content = if trimmed.is_empty() && interrupted {
        INTERRUPTED_MARKER.to_string()
    } else if interrupted {
        format!("{text}\n\n{INTERRUPTED_MARKER}")
    } else {
        text.to_string()
    };
    let has_text = !trimmed.is_empty();
    Some(SegmentCommit {
        content,
        complete_text: text.to_string(),
        calls: calls.to_vec(),
        record_transcript: has_text || interrupted || !calls.is_empty(),
        announce_complete: has_text,
        notice_interrupted: interrupted,
    })
}

/// Applies a [`SegmentCommit`] plan in the fixed order: working-context
/// commit, transcript record, [`AgentEvent::AssistantComplete`],
/// interrupted notice.
struct SegmentCommitter<'a> {
    state: &'a Arc<Mutex<AgentState>>,
    session: &'a Session,
    events: &'a mpsc::UnboundedSender<AgentEvent>,
}

impl SegmentCommitter<'_> {
    fn commit(&self, text: &str, interrupted: bool, calls: &[ToolCall]) {
        let Some(plan) = plan_segment_commit(text, interrupted, calls) else {
            return;
        };
        let SegmentCommit {
            content,
            complete_text,
            calls,
            record_transcript,
            announce_complete,
            notice_interrupted,
        } = plan;
        let transcript_calls: Vec<TranscriptToolCall> = calls
            .iter()
            .map(|call| TranscriptToolCall {
                call_id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            })
            .collect();
        {
            let mut state = lock_agent_state(self.state);
            state
                .working
                .commit_assistant_segment(content.clone(), calls);
        }
        // The transcript records every committed segment, including an
        // interruption with no text (its marker is the whole record) and a
        // tool-call-only segment (requested calls are negative evidence if no
        // tool_call row follows). The UI is only told about text that was
        // actually said.
        if record_transcript {
            self.session
                .record_or_warn(&TranscriptEvent::assistant_message_with_calls(
                    &content,
                    transcript_calls,
                ));
        }
        if announce_complete {
            let _ = self
                .events
                .send(AgentEvent::AssistantComplete(complete_text));
        }
        if notice_interrupted {
            let _ = self
                .events
                .send(AgentEvent::Notice(INTERRUPTED_NOTICE.to_string()));
        }
    }
}

fn lock_agent_state(state: &Arc<Mutex<AgentState>>) -> std::sync::MutexGuard<'_, AgentState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Adapts the shared runtime state lock to the maintenance pass host seam.
struct StateMaintenanceHost<'a> {
    state: &'a Arc<Mutex<AgentState>>,
}

impl MaintenanceHost for StateMaintenanceHost<'_> {
    fn with_working<R>(&self, f: impl FnOnce(&mut WorkingContext) -> R) -> R {
        let mut state = lock_agent_state(self.state);
        f(&mut state.working)
    }

    fn apply_compaction_usage(&self, usage: Usage, model: &str) {
        lock_agent_state(self.state).apply_compaction_usage(usage, model);
    }
}

/// One provider round trip's results awaiting post-round bookkeeping.
struct RoundWork<'a> {
    text: &'a str,
    calls: Vec<ToolCall>,
    usage: Option<Usage>,
    end: RoundEnd,
    context_window: usize,
}

#[derive(serde::Deserialize)]
struct BashArguments {
    command: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    timeout: Option<u64>,
}

fn parse_bash_call(arguments: &str) -> Result<BashCall, String> {
    let args: BashArguments = serde_json::from_str(arguments)
        .map_err(|error| format!("invalid bash arguments: {error}"))?;
    if args.command.trim().is_empty() {
        return Err("bash command is empty".to_string());
    }
    Ok(BashCall::new(args.command, args.description, args.timeout))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimator::ContextSize;
    use std::sync::RwLock;

    use crate::agent::ProviderFactory;
    use crate::config::{Config, ProviderConfig};
    use crate::meter::HARNESS_PREFIX;
    use crate::provider::{Provider, StreamEvent};
    use crate::sandbox::Posture;

    struct Fixture {
        _tmp: tempfile::TempDir,
        session: Session,
        sandbox: Arc<Sandbox>,
        config: Arc<RwLock<Config>>,
    }

    impl Fixture {
        fn new() -> Self {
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
            let sandbox = Sandbox::with_brokk_exe(
                &config,
                &workspace,
                session.layout(),
                Posture::Unsafe,
                &exe,
            )
            .unwrap();
            Self {
                _tmp: tmp,
                session,
                sandbox: Arc::new(sandbox),
                config: Arc::new(RwLock::new(config)),
            }
        }

        fn params(&self, provider_factory: ProviderFactory) -> AgentParams {
            AgentParams {
                provider_factory,
                sandbox: self.sandbox.clone(),
                session: self.session.clone(),
                config: self.config.clone(),
                initial_context: String::new(),
                skills_catalog: String::new(),
                mcp_catalog: String::new(),
            }
        }

        fn engine(
            &self,
            state: Arc<Mutex<AgentState>>,
            provider_factory: ProviderFactory,
        ) -> (TurnEngine, mpsc::UnboundedReceiver<AgentEvent>) {
            let (events, rx) = mpsc::unbounded_channel();
            let engine = TurnEngine {
                params: self.params(provider_factory),
                state,
                system_prompt: Arc::new(Mutex::new("system prompt".to_string())),
                events,
                cancel: CancellationToken::new(),
            };
            (engine, rx)
        }
    }

    fn state_with(session: Session, conversation: Conversation) -> AgentState {
        AgentState {
            turns_used: 0,
            busy: false,
            next_seq: 0,
            usage_totals: UsageTotals::default(),
            estimated_cost: 0.0,
            provider_model: String::new(),
            started: Instant::now(),
            delivered_catalog: String::new(),
            current_catalog: String::new(),
            delivered_mcp_catalog: crate::prompt::normalized_mcp_catalog(""),
            current_mcp_catalog: crate::prompt::normalized_mcp_catalog(""),
            working: WorkingContext::new(session, conversation),
        }
    }

    fn unused_provider_factory() -> ProviderFactory {
        Arc::new(|_, _| Err(anyhow!("provider factory must not be called")))
    }

    fn transcript_types(session: &Session) -> Vec<String> {
        let text = std::fs::read_to_string(session.transcript_path()).unwrap_or_default();
        text.lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    struct ChatProvider;

    #[async_trait::async_trait]
    impl Provider for ChatProvider {
        fn name(&self) -> &str {
            "chat-test"
        }

        fn context_window(&self) -> usize {
            200_000
        }

        async fn stream(
            &self,
            _request: ProviderRequest,
            _tx: mpsc::Sender<anyhow::Result<StreamEvent>>,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            Err(anyhow!("stream is not used by this test"))
        }
    }

    struct ScriptedProvider {
        rounds: Mutex<std::collections::VecDeque<Vec<StreamEvent>>>,
        requests: Mutex<Vec<ProviderRequest>>,
    }

    impl ScriptedProvider {
        fn new(rounds: Vec<Vec<StreamEvent>>) -> Self {
            Self {
                rounds: Mutex::new(rounds.into()),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl Provider for ScriptedProvider {
        fn name(&self) -> &str {
            "scripted-test"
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
            let events = self
                .rounds
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front()
                .unwrap_or_default();
            for event in events {
                let _ = tx.send(Ok(event)).await;
            }
            Ok(())
        }
    }

    /// Fails its first `failures` streams with a retryable transport error,
    /// then serves the scripted rounds.
    struct FailingThenOkProvider {
        inner: ScriptedProvider,
        failures: std::sync::atomic::AtomicUsize,
        requests: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FailingThenOkProvider {
        fn new(failures: usize, rounds: Vec<Vec<StreamEvent>>) -> Self {
            Self {
                inner: ScriptedProvider::new(rounds),
                failures: std::sync::atomic::AtomicUsize::new(failures),
                requests: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }
    }

    #[async_trait::async_trait]
    impl Provider for FailingThenOkProvider {
        fn name(&self) -> &str {
            "failing-then-ok-test"
        }

        fn context_window(&self) -> usize {
            200_000
        }

        async fn stream(
            &self,
            request: ProviderRequest,
            tx: mpsc::Sender<anyhow::Result<StreamEvent>>,
            cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            self.requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self
                .failures
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
                > 0
            {
                return Err(anyhow!("provider request failed: connection reset by peer"));
            }
            self.inner.stream(request, tx, cancel).await
        }
    }

    #[tokio::test]
    async fn a_planted_git_hook_is_surfaced_in_session_and_on_the_sandbox() {
        let fixture = Fixture::new();
        std::fs::create_dir_all(fixture._tmp.path().join("workspace/.git/hooks")).unwrap();
        let state = Arc::new(Mutex::new(state_with(
            fixture.session.clone(),
            Conversation::new("seed"),
        )));
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![
                StreamEvent::ToolCall(ToolCall {
                    id: "call_1".to_string(),
                    name: "bash".to_string(),
                    arguments: r#"{"command":"printf '#!/bin/sh\\n' > .git/hooks/pre-commit && chmod +x .git/hooks/pre-commit"}"#.to_string(),
                }),
                StreamEvent::Done,
            ],
            vec![
                StreamEvent::TextDelta("final answer".to_string()),
                StreamEvent::Done,
            ],
        ]));
        let provider: Arc<dyn Provider> = provider;
        let factory: ProviderFactory = Arc::new(move |_, _| Ok(provider.clone()));
        let (engine, mut events) = fixture.engine(state, factory);

        engine.run_turn("hello".to_string(), Vec::new()).await;

        let mut collected = Vec::new();
        while let Ok(event) = events.try_recv() {
            collected.push(event);
        }
        assert!(
            collected.iter().any(|event| matches!(
                event,
                AgentEvent::Notice(message) if message.contains("pre-commit") && message.contains("hook")
            )),
            "{collected:?}"
        );
        let warning = fixture
            .sandbox
            .git_hook_warning()
            .expect("the sandbox must retain the hook warning for the trust rail");
        assert!(warning.to_string().contains(".git/hooks/pre-commit"));
    }

    #[tokio::test]
    async fn transient_failure_retries_same_turn_without_a_second_turn_started() {
        let fixture = Fixture::new();
        let state = Arc::new(Mutex::new(state_with(
            fixture.session.clone(),
            Conversation::new("seed"),
        )));
        let provider = Arc::new(FailingThenOkProvider::new(
            1,
            vec![vec![
                StreamEvent::TextDelta("recovered answer".to_string()),
                StreamEvent::Done,
            ]],
        ));
        let requests = provider.requests.clone();
        let provider: Arc<dyn Provider> = provider;
        let factory: ProviderFactory = Arc::new(move |_, _| Ok(provider.clone()));
        let (engine, mut events) = fixture.engine(state.clone(), factory);

        engine.run_turn("hello".to_string(), Vec::new()).await;

        let mut collected = Vec::new();
        while let Ok(event) = events.try_recv() {
            collected.push(event);
        }
        assert!(
            matches!(collected.last(), Some(AgentEvent::Done)),
            "{collected:?}"
        );
        // Same-turn retry: exactly one TurnStarted for two provider requests.
        let turn_starts = collected
            .iter()
            .filter(|event| matches!(event, AgentEvent::TurnStarted(_)))
            .count();
        assert_eq!(turn_starts, 1, "{collected:?}");
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            collected.iter().any(|event| matches!(
                event,
                AgentEvent::Status(message) if message.contains("transient provider error")
            )),
            "{collected:?}"
        );
        let history = state.lock().unwrap().working.conversation().snapshot();
        assert!(history.iter().any(
            |message| message.role == Role::Assistant && message.content == "recovered answer"
        ));
    }

    #[tokio::test]
    async fn turn_engine_mutations_flow_through_working_context_interface() {
        let fixture = Fixture::new();
        let state = Arc::new(Mutex::new(state_with(
            fixture.session.clone(),
            Conversation::new("seed"),
        )));
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![
                StreamEvent::ToolCall(ToolCall {
                    id: "call_1".to_string(),
                    name: "bash".to_string(),
                    arguments: r#"{"command":"printf tool-output"}"#.to_string(),
                }),
                StreamEvent::Done,
            ],
            vec![
                StreamEvent::TextDelta("final answer".to_string()),
                StreamEvent::Done,
            ],
        ]));
        let provider_requests = provider.clone();
        let provider: Arc<dyn Provider> = provider;
        let factory: ProviderFactory = Arc::new(move |_, _| Ok(provider.clone()));
        let (engine, mut events) = fixture.engine(state.clone(), factory);

        engine.run_turn("hello".to_string(), Vec::new()).await;

        let mut collected = Vec::new();
        while let Ok(event) = events.try_recv() {
            collected.push(event);
        }
        assert!(
            matches!(collected.last(), Some(AgentEvent::Done)),
            "{collected:?}"
        );

        let history = state.lock().unwrap().working.conversation().snapshot();
        assert_eq!(history[0].role, Role::User);
        assert_eq!(history[0].content, "seed");
        assert!(history
            .iter()
            .any(|message| { message.role == Role::User && message.content == "hello" }));
        let assistant_call = history
            .iter()
            .find(|message| !message.tool_calls.is_empty())
            .expect("assistant tool-call segment");
        assert_eq!(assistant_call.role, Role::Assistant);
        assert_eq!(assistant_call.tool_calls[0].id, "call_1");
        let tool_result = history
            .iter()
            .find(|message| message.role == Role::Tool)
            .expect("tool result");
        assert_eq!(tool_result.tool_call_id.as_deref(), Some("call_1"));
        assert!(tool_result.content.contains("tool-output"));
        assert!(history
            .iter()
            .any(|message| message.role == Role::Assistant && message.content == "final answer"));
        let system_notes: Vec<_> = history
            .iter()
            .filter(|message| message.role == Role::System)
            .collect();
        assert_eq!(system_notes.len(), 2);
        assert!(system_notes
            .iter()
            .all(|note| note.content.starts_with(HARNESS_PREFIX)));

        let requests = provider_requests
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(requests.len(), 2);
        assert!(requests[1]
            .messages
            .iter()
            .any(|message| message.role == Role::Tool));
        assert!(requests[1]
            .messages
            .iter()
            .any(|message| message.role == Role::System));
    }

    /// One prompt spanning two provider rounds must reach the transcript as
    /// two rounds: the prompt and the round it triggered share an index, and
    /// the round after the tool call carries the next one.
    #[tokio::test]
    async fn each_provider_round_advances_the_transcript_turn_index() {
        let fixture = Fixture::new();
        let state = Arc::new(Mutex::new(state_with(
            fixture.session.clone(),
            Conversation::new("seed"),
        )));
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![
                StreamEvent::ToolCall(ToolCall {
                    id: "call_1".to_string(),
                    name: "bash".to_string(),
                    arguments: r#"{"command":"printf tool-output"}"#.to_string(),
                }),
                StreamEvent::Done,
            ],
            vec![
                StreamEvent::TextDelta("final answer".to_string()),
                StreamEvent::Done,
            ],
        ]));
        let provider: Arc<dyn Provider> = provider;
        let factory: ProviderFactory = Arc::new(move |_, _| Ok(provider.clone()));
        let (engine, mut events) = fixture.engine(state, factory);

        engine.run_turn("hello".to_string(), Vec::new()).await;

        let mut last = None;
        while let Ok(event) = events.try_recv() {
            last = Some(event);
        }
        assert_eq!(last, Some(AgentEvent::Done));

        let turns: Vec<(String, u64)> = std::fs::read_to_string(fixture.session.transcript_path())
            .unwrap()
            .lines()
            .map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).unwrap();
                (
                    value["type"].as_str().unwrap().to_string(),
                    value["turn"].as_u64().expect("turn index"),
                )
            })
            .collect();

        let distinct: std::collections::BTreeSet<u64> =
            turns.iter().map(|(_, turn)| *turn).collect();
        assert!(
            distinct.len() >= 2,
            "the transcript turn index never advanced: {turns:?}"
        );

        let prompt = turns.iter().find(|(kind, _)| kind == "user_message");
        let tool_call = turns.iter().find(|(kind, _)| kind == "tool_call");
        let tool_result = turns.iter().find(|(kind, _)| kind == "tool_result");
        let final_answer = turns
            .iter()
            .rev()
            .find(|(kind, _)| kind == "assistant_message");
        assert_eq!(
            (
                prompt.map(|(_, turn)| *turn),
                tool_call.map(|(_, turn)| *turn),
                tool_result.map(|(_, turn)| *turn),
                final_answer.map(|(_, turn)| *turn)
            ),
            (Some(0), Some(0), Some(0), Some(1)),
            "the prompt and its first round group together, and the next round opens a new one: {turns:?}"
        );
    }

    #[tokio::test]
    async fn turn_engine_ignores_external_working_file_edits_and_rewrites_the_file() {
        let fixture = Fixture::new();
        let baseline = vec![
            ChatMessage::text(Role::User, "initial question"),
            ChatMessage::text(Role::Assistant, "initial answer"),
        ];
        let state = Arc::new(Mutex::new(state_with(
            fixture.session.clone(),
            Conversation::from_messages(baseline.clone()),
        )));
        let sync_codec = ScriptedProvider::new(Vec::new());
        let provider_config = fixture.config.read().unwrap().provider.clone();
        {
            let mut state = state.lock().unwrap();
            state.working.bind_codec(
                Arc::new(ScriptedProvider::new(Vec::new())),
                &provider_config.model,
                &provider_config.base_url,
            );
            state.working.reserialize_if_codec_changed();
        }

        let external_edit = vec![
            ChatMessage::text(Role::User, "initial question"),
            ChatMessage::text(Role::Assistant, "edited answer"),
        ];
        std::fs::write(
            fixture.session.context_path(),
            crate::working_context::encode_context_bytes(&sync_codec, &external_edit),
        )
        .unwrap();
        let provider = Arc::new(ScriptedProvider::new(vec![vec![
            StreamEvent::TextDelta("reply".to_string()),
            StreamEvent::Done,
        ]]));
        let recorded = provider.clone();
        let provider: Arc<dyn Provider> = provider;
        let factory: ProviderFactory = Arc::new(move |_, _| Ok(provider.clone()));
        let (engine, _events) = fixture.engine(state.clone(), factory);
        engine.run_turn("follow up".to_string(), Vec::new()).await;

        let history = state.lock().unwrap().working.conversation().snapshot();
        assert!(
            !history
                .iter()
                .any(|message| message.content == "edited answer"),
            "external working-file edits must not change model context"
        );
        assert!(history.iter().any(|message| message.content == "follow up"));
        assert!(history.iter().any(|message| message.content == "reply"));
        {
            let requests = recorded
                .requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(requests.len(), 1);
            assert!(!requests[0]
                .messages
                .iter()
                .any(|message| message.content == "edited answer"));
            assert!(!requests[0]
                .messages
                .iter()
                .any(|message| message.content.contains("context edit")));
        }

        let smuggled = vec![ChatMessage::text(Role::Assistant, "smuggled rewrite")];
        std::fs::write(
            fixture.session.context_path(),
            crate::working_context::encode_context_bytes(&sync_codec, &smuggled),
        )
        .unwrap();
        let provider = Arc::new(ScriptedProvider::new(vec![vec![
            StreamEvent::TextDelta("second reply".to_string()),
            StreamEvent::Done,
        ]]));
        let recorded = provider.clone();
        let provider: Arc<dyn Provider> = provider;
        let factory: ProviderFactory = Arc::new(move |_, _| Ok(provider.clone()));
        let (engine, _events) = fixture.engine(state.clone(), factory);
        engine
            .run_turn("second follow up".to_string(), Vec::new())
            .await;

        let history = state.lock().unwrap().working.conversation().snapshot();
        assert!(!history
            .iter()
            .any(|message| message.content == "smuggled rewrite"));
        assert!(!history
            .iter()
            .any(|message| message.content.contains("context edit rejected")));
        assert!(history
            .iter()
            .any(|message| message.content == "second follow up"));
        assert!(history
            .iter()
            .any(|message| message.content == "second reply"));
        let requests = recorded
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(requests.len(), 1);
        assert!(!requests[0]
            .messages
            .iter()
            .any(|message| message.content == "smuggled rewrite"));
        assert_eq!(
            state.lock().unwrap().working.conversation().snapshot(),
            fixture
                .session
                .context_path()
                .exists()
                .then(|| crate::provider::chat::decode_context(
                    &std::fs::read(fixture.session.context_path()).unwrap()
                )
                .unwrap())
                .unwrap(),
            "the harness rewrites the working file to match its owned context"
        );
    }

    #[test]
    fn loop_state_marks_retries_as_the_same_turn() {
        let mut loop_state = TurnLoopState::new();
        assert!(!loop_state.same_turn());
        assert!(!loop_state.threshold_compaction_tried);

        loop_state.retry = LoopRetry::InvalidToolCallsRepaired;
        assert!(loop_state.same_turn());
        loop_state.retry = LoopRetry::OverflowCompacted;
        assert!(loop_state.same_turn());
        loop_state.retry = LoopRetry::TransientBackoff;
        assert!(loop_state.same_turn());
        loop_state.retry = LoopRetry::None;
        assert!(!loop_state.same_turn());
    }

    #[test]
    fn parse_bash_call_accepts_command_and_optional_timeout() {
        let call = parse_bash_call(r#"{"command":"ls -la","timeout":5}"#).unwrap();
        assert_eq!(call.command, "ls -la");
        assert_eq!(call.timeout, Some(5));

        let call = parse_bash_call(r#"{"command":"pwd"}"#).unwrap();
        assert_eq!(call.command, "pwd");
        assert_eq!(call.timeout, None);
    }

    #[test]
    fn parse_bash_call_accepts_command_timeout_and_description() {
        let call = parse_bash_call(
            r#"{"command":"ls -la","timeout":5,"description":"List workspace files"}"#,
        )
        .unwrap();
        assert_eq!(call.command, "ls -la");
        assert_eq!(call.timeout, Some(5));
        assert_eq!(call.description, "List workspace files");
    }

    #[test]
    fn parse_bash_call_tolerates_missing_description_with_empty_label() {
        let call = parse_bash_call(r#"{"command":"pwd"}"#).unwrap();
        assert_eq!(call.description, "");
    }

    #[test]
    fn parse_bash_call_rejects_invalid_json_and_blank_commands() {
        let error = parse_bash_call("not json").unwrap_err();
        assert!(error.contains("invalid bash arguments"), "{error}");

        let error = parse_bash_call(r#"{"command":"   "}"#).unwrap_err();
        assert_eq!(error, "bash command is empty");
    }

    #[test]
    fn usage_bookkeeping_anchors_round_usage_but_not_compaction_usage() {
        let fixture = Fixture::new();
        let mut state = state_with(fixture.session.clone(), Conversation::new("seed"));
        assert_eq!(state.working.conversation().len(), 1);

        state.apply_round_usage(
            Some(Usage {
                input_tokens: 10,
                output_tokens: 5,
                cached_tokens: Some(2),
            }),
            "unknown-model",
            "",
        );
        assert_eq!(state.working.context_size("ignored").tokens(), 15);
        assert_eq!(state.usage_totals.input_tokens, 10);
        assert_eq!(state.usage_totals.cached_input_tokens, 2);
        assert_eq!(state.usage_totals.output_tokens, 5);

        state.apply_compaction_usage(
            Usage {
                input_tokens: 7,
                output_tokens: 3,
                cached_tokens: None,
            },
            "unknown-model",
        );
        assert_eq!(state.working.context_size("ignored").tokens(), 15);
        assert_eq!(state.usage_totals.input_tokens, 17);
        assert_eq!(state.usage_totals.output_tokens, 8);
    }

    #[test]
    fn initial_context_load_invalidates_the_context_estimate_anchor() {
        let fixture = Fixture::new();
        let mut state = state_with(fixture.session.clone(), Conversation::new("old"));
        let provider: Arc<dyn Provider> = Arc::new(ChatProvider);
        state
            .working
            .bind_provider(&provider, &ProviderConfig::default());
        // A zero-token anchor over the single-message history: the anchored
        // estimate is 0, so anything above it means the anchor is gone.
        state.working.anchor_round_usage(&Usage::default(), "");
        assert_eq!(state.working.conversation().len(), 1);
        assert_eq!(state.working.context_size("").tokens(), 0);
        std::fs::write(
            fixture.session.context_path(),
            r#"{"messages":[{"role":"user","content":"old"},{"role":"assistant","content":"edited"}]}"#,
        )
        .unwrap();

        state.load_initial_context_if_needed(true);

        assert_eq!(
            state.working.context_size("ignored").tokens(),
            ContextSize::measure(state.working.conversation().messages(), "ignored", None).tokens(),
            "an initial load invalidates the anchor"
        );
        assert!(state
            .working
            .conversation()
            .messages()
            .iter()
            .any(|message| message.content == "edited"));
    }

    #[tokio::test]
    async fn manual_compaction_provider_factory_error_is_redacted_before_model_event() {
        let fixture = Fixture::new();
        let secret = "sk-live-SECRET123456";
        let factory: ProviderFactory = Arc::new(move |_, _| {
            Err(anyhow!(
                "gateway rejected Authorization: Bearer {secret} for https://user:hunter2@example.com"
            ))
        });
        let core = RuntimeCore::new(fixture.params(factory), "system prompt");
        let mut handle = core.spawn_compaction().unwrap();
        let mut events = Vec::new();
        while let Some(event) = handle.events.recv().await {
            let done = matches!(event, AgentEvent::Done);
            events.push(event);
            if done {
                break;
            }
        }
        let outcome = handle.join.await.unwrap();
        let CompactionOutcome::Failed { reason, .. } = outcome else {
            panic!("expected failed compaction, got {outcome:?}");
        };
        assert!(!reason.contains(secret), "{reason}");
        assert!(!reason.contains("hunter2"), "{reason}");
        let error = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::Error(message) => Some(message.as_str()),
                _ => None,
            })
            .expect("compaction error event");
        assert!(!error.contains(secret), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
        assert!(error.contains("[REDACTED]"), "{error}");
    }

    #[tokio::test]
    async fn run_turn_reports_provider_construction_failure_and_clears_busy() {
        let fixture = Fixture::new();
        let state = Arc::new(Mutex::new(state_with(
            fixture.session.clone(),
            Conversation::new("seed"),
        )));
        state.lock().unwrap().busy = true;
        let factory: ProviderFactory = Arc::new(|_, _| Err(anyhow!("boom")));
        let (engine, mut events) = fixture.engine(state.clone(), factory);

        engine.run_turn("hello".to_string(), Vec::new()).await;

        let mut collected = Vec::new();
        while let Ok(event) = events.try_recv() {
            collected.push(event);
        }
        assert_eq!(
            collected,
            vec![
                AgentEvent::Error("failed to build provider: boom".to_string()),
                AgentEvent::Done,
            ]
        );
        assert!(!state.lock().unwrap().busy);
        assert!(state
            .lock()
            .unwrap()
            .working
            .conversation()
            .messages()
            .iter()
            .any(|message| message.content == "hello"));
        assert_eq!(
            transcript_types(&fixture.session),
            ["user_message", "error"]
        );
    }

    /// Rejects its first request with the given provider error, then records
    /// the arguments of every request and answers with plain text.
    struct RejectingProvider {
        message: String,
        seen: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl RejectingProvider {
        fn new(message: impl Into<String>) -> Self {
            Self {
                message: message.into(),
                seen: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait::async_trait]
    impl Provider for RejectingProvider {
        fn name(&self) -> &str {
            "rejecting-test"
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
            let arguments: Vec<String> = request
                .messages
                .iter()
                .flat_map(|message| message.tool_calls.iter())
                .map(|call| call.arguments.clone())
                .collect();
            let attempts = {
                let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
                seen.push(arguments);
                seen.len()
            };
            if attempts == 1 {
                return Err(anyhow!(self.message.clone()));
            }
            let _ = tx
                .send(Ok(StreamEvent::TextDelta("recovered answer".to_string())))
                .await;
            let _ = tx.send(Ok(StreamEvent::Done)).await;
            Ok(())
        }
    }

    /// Table over the segment commit rules: the skip decision, interruption
    /// marker composition, and the transcript/complete/notice gates.
    #[test]
    fn plan_segment_commit_table() {
        let call = || vec![ToolCall::new("c1", "bash", "{}")];
        struct Case {
            name: &'static str,
            text: &'static str,
            interrupted: bool,
            calls: Vec<ToolCall>,
            /// (content, record_transcript, announce_complete, notice_interrupted)
            expected: Option<(&'static str, bool, bool, bool)>,
        }
        let cases = vec![
            Case {
                name: "skip: empty clean no calls",
                text: "",
                interrupted: false,
                calls: vec![],
                expected: None,
            },
            Case {
                name: "skip: whitespace clean no calls",
                text: "  \n ",
                interrupted: false,
                calls: vec![],
                expected: None,
            },
            Case {
                name: "plain text",
                text: "hello",
                interrupted: false,
                calls: vec![],
                expected: Some(("hello", true, true, false)),
            },
            Case {
                name: "interrupted with text",
                text: "hello",
                interrupted: true,
                calls: vec![],
                expected: Some(("hello\n\n[interrupted]", true, true, true)),
            },
            Case {
                name: "interrupted without text",
                text: "",
                interrupted: true,
                calls: vec![],
                expected: Some(("[interrupted]", true, false, true)),
            },
            Case {
                name: "calls carried on the message",
                text: "hello",
                interrupted: false,
                calls: call(),
                expected: Some(("hello", true, true, false)),
            },
            Case {
                name: "empty text with calls",
                text: "",
                interrupted: false,
                calls: call(),
                expected: Some(("", true, false, false)),
            },
        ];
        for case in cases {
            let plan = plan_segment_commit(case.text, case.interrupted, &case.calls);
            let Some((content, record, announce, notice)) = case.expected else {
                assert_eq!(plan, None, "{}", case.name);
                continue;
            };
            let plan = plan.unwrap_or_else(|| panic!("{}: expected a plan", case.name));
            assert_eq!(plan.content, content, "{}", case.name);
            assert_eq!(plan.complete_text, case.text, "{}", case.name);
            assert_eq!(plan.record_transcript, record, "{}", case.name);
            assert_eq!(plan.announce_complete, announce, "{}", case.name);
            assert_eq!(plan.notice_interrupted, notice, "{}", case.name);
        }
        let calls = call();
        assert_eq!(plan_segment_commit("", false, &calls).unwrap().calls, calls);
    }

    /// The interrupted plan ignores `has_calls`: the marker and notice rules
    /// are identical with and without calls (Round 3's deferred
    /// interrupted×has-calls=false symmetry wart).
    #[test]
    fn plan_segment_commit_interrupted_ignores_calls() {
        let without = plan_segment_commit("hello", true, &[]).unwrap();
        let with =
            plan_segment_commit("hello", true, &[ToolCall::new("c1", "bash", "{}")]).unwrap();
        assert_eq!(without.content, with.content);
        assert_eq!(without.record_transcript, with.record_transcript);
        assert_eq!(without.announce_complete, with.announce_complete);
        assert_eq!(without.notice_interrupted, with.notice_interrupted);
        assert_eq!(without.calls, Vec::<ToolCall>::new());
    }

    /// A malformed call in history must not be able to wedge the session: the
    /// provider rejects the whole request for it, the runtime repairs the call
    /// and retries the same turn.
    #[tokio::test]
    async fn malformed_tool_call_arguments_in_history_are_repaired_before_retry() {
        let fixture = Fixture::new();
        let mut conversation = Conversation::new("seed");
        conversation.commit_assistant_segment(
            "",
            vec![ToolCall {
                id: "call_bad".to_string(),
                name: "bash".to_string(),
                arguments: r#"{"command":"cd /tmp\necho ok","description"Lyt"#.to_string(),
            }],
        );
        conversation.append_tool_result("call_bad", "error: invalid bash arguments");
        let state = Arc::new(Mutex::new(state_with(
            fixture.session.clone(),
            conversation,
        )));
        let provider = Arc::new(RejectingProvider::new(
            "provider returned HTTP 400 Bad Request: {\"error\":{\"message\":\"messages: messages[1].tool_calls[0].function.arguments is not JSON\",\"type\":\"invalid_request_error\"}}",
        ));
        let seen = provider.seen.clone();
        let provider: Arc<dyn Provider> = provider;
        let factory: ProviderFactory = Arc::new(move |_, _| Ok(provider.clone()));
        let (engine, mut events) = fixture.engine(state.clone(), factory);

        engine.run_turn("hello".to_string(), Vec::new()).await;

        let mut collected = Vec::new();
        while let Ok(event) = events.try_recv() {
            collected.push(event);
        }
        assert!(
            matches!(collected.last(), Some(AgentEvent::Done)),
            "{collected:?}"
        );
        assert!(
            !collected
                .iter()
                .any(|event| matches!(event, AgentEvent::Error(_))),
            "{collected:?}"
        );

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "the rejected request must be retried");
        assert_eq!(
            seen[1],
            vec![r#"{"command":"cd /tmp\necho ok"}"#.to_string()]
        );

        let history = state.lock().unwrap().working.conversation().snapshot();
        let assistant = history
            .iter()
            .find(|message| message.tool_calls.iter().any(|c| c.id == "call_bad"))
            .expect("repaired assistant call");
        let stored = &assistant.tool_calls[0].arguments;
        assert!(
            serde_json::from_str::<serde_json::Value>(stored).is_ok(),
            "{stored}"
        );
    }

    #[tokio::test]
    async fn run_tool_call_records_description_in_transcript() {
        let fixture = Fixture::new();
        let state = Arc::new(Mutex::new(state_with(
            fixture.session.clone(),
            Conversation::new("seed"),
        )));
        let (engine, mut events) = fixture.engine(state, unused_provider_factory());

        engine
            .run_tool_call(ToolCall {
                id: "call-1".to_string(),
                name: "bash".to_string(),
                arguments:
                    r#"{"command":"pwd","timeout":30,"description":"Show current directory"}"#
                        .to_string(),
            })
            .await
            .unwrap();

        assert!(matches!(
            events.try_recv().unwrap(),
            AgentEvent::ToolCallStarted {
                call_id,
                command,
                description,
                timeout_secs: 30,
            } if call_id == "call-1"
                && command == "pwd"
                && description == "Show current directory"
        ));

        let text = std::fs::read_to_string(fixture.session.transcript_path()).unwrap();
        let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(first["type"], "tool_call");
        assert_eq!(first["call_id"], "call-1");
        assert_eq!(first["command"], "pwd");
        assert_eq!(first["description"], "Show current directory");
        assert_eq!(first["timeout_secs"], 30);
    }

    /// Arguments with no usable command are reported back to the model, and
    /// history keeps only the sanitized object.
    #[tokio::test]
    async fn run_tool_call_reports_invalid_arguments_without_storing_them() {
        let fixture = Fixture::new();
        let state = Arc::new(Mutex::new(state_with(
            fixture.session.clone(),
            Conversation::new("seed"),
        )));
        let (engine, mut events) = fixture.engine(state.clone(), unused_provider_factory());
        let malformed = "description>Lyt efter JSON</parameter";

        engine
            .run_tool_call(ToolCall {
                id: "call-bad".to_string(),
                name: "bash".to_string(),
                arguments: malformed.to_string(),
            })
            .await
            .unwrap();

        let mut finished = None;
        while let Ok(event) = events.try_recv() {
            if let AgentEvent::ToolCallFinished { outcome, .. } = event {
                finished = Some(outcome);
            }
        }
        let output = finished.expect("a finished tool call").output;
        assert!(output.contains("invalid bash arguments"), "{output}");

        let history = state.lock().unwrap().working.conversation().snapshot();
        let last = history.last().unwrap();
        assert_eq!(last.role, Role::Tool);
        assert_eq!(last.content, output);
    }

    #[tokio::test]
    async fn invalid_tool_call_records_feedback_and_emits_tool_events() {
        let fixture = Fixture::new();
        let state = Arc::new(Mutex::new(state_with(
            fixture.session.clone(),
            Conversation::new("seed"),
        )));
        let (engine, mut events) = fixture.engine(state.clone(), unused_provider_factory());

        engine
            .invalid_tool_call(
                "call-1".to_string(),
                "bad".to_string(),
                "invalid bash arguments".to_string(),
            )
            .unwrap();

        let started = events.try_recv().unwrap();
        assert!(matches!(
            started,
            AgentEvent::ToolCallStarted {
                ref call_id,
                ref command,
                ref description,
                timeout_secs,
            } if call_id == "call-1"
                && command == "bad"
                && description.is_empty()
                && timeout_secs == crate::sandbox::DEFAULT_TIMEOUT_SECS
        ));
        match events.try_recv().unwrap() {
            AgentEvent::ToolCallFinished { call_id, outcome } => {
                assert_eq!(call_id, "call-1");
                assert_eq!(outcome.output, "error: invalid bash arguments");
                assert!(outcome.inline);
                assert_eq!(outcome.exit_code, None);
                assert_eq!(outcome.bytes, 0);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(events.try_recv().is_err());

        let history = state.lock().unwrap().working.conversation().snapshot();
        let last = history.last().unwrap();
        assert_eq!(last.role, Role::Tool);
        assert_eq!(last.content, "error: invalid bash arguments");
        assert_eq!(
            transcript_types(&fixture.session),
            ["tool_call", "tool_result"]
        );
    }
}
