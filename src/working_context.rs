//! Harness-owned working-context files, owned session/conversation and bound
//! codec, `ContextSize`-based trim/compaction state effects, and the sealed
//! maintenance-pass lifecycle with its transaction, outcome settlement, and
//! backoff persistence. See `docs/architecture/core-types.md` (working_context.rs contract).

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::agent::AgentEvent;
use crate::compaction;
use crate::config::{CodecIdentity, ProviderConfig, WireFormat};
use crate::context_maintenance::{
    self, CompactionObservation, MaintenanceAttempt, MaintenanceOutcome, MaintenancePolicy,
    MaintenanceSkip, MaintenanceState, PassTrigger, PASS_COOLDOWN_ROUNDS,
};
use crate::conversation::Conversation;
use crate::edit_validation::EditValidator;
use crate::estimator::{ContextSize, TokenCalibration, TokenDelta};
use crate::meter::HARNESS_PREFIX;
use crate::provider::{
    redact_credentials, ChatMessage, ContextCodecError, ImagePart, Provider, ToolCall, Usage,
};
use crate::session::{Session, TranscriptEvent};
use crate::state_file::atomic_write;

/// Prefix of the user-facing last-resort compaction notice.
const COMPACTION_NOTICE_PREFIX: &str = "last-resort compaction:";
/// Prefix of a smart-zone maintenance compaction notice.
const MAINTENANCE_COMPACTION_NOTICE_PREFIX: &str = "context compacted:";

/// Which path requested a compaction, used to label its user-facing notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionOrigin {
    LastResort,
    Maintenance,
}

impl CompactionOrigin {
    fn notice_prefix(self) -> &'static str {
        match self {
            Self::LastResort => COMPACTION_NOTICE_PREFIX,
            Self::Maintenance => MAINTENANCE_COMPACTION_NOTICE_PREFIX,
        }
    }
}

/// The narrow codec seam the working-context module encodes and decodes with.
///
/// Every [`Provider`] satisfies it through its `encode_context` and
/// `decode_context` methods, so wire-format logic stays at the provider
/// boundary while tests can supply a fake codec without streaming support.
pub trait ContextCodec: Send + Sync {
    fn name(&self) -> &str;
    fn wire_format(&self) -> WireFormat;
    fn encode_context(&self, messages: &[ChatMessage]) -> serde_json::Value;
    fn decode_context(&self, bytes: &[u8]) -> Result<Vec<ChatMessage>, ContextCodecError>;
}

impl<T: Provider + ?Sized> ContextCodec for T {
    fn name(&self) -> &str {
        Provider::name(self)
    }

    fn wire_format(&self) -> WireFormat {
        Provider::wire_format(self)
    }

    fn encode_context(&self, messages: &[ChatMessage]) -> serde_json::Value {
        Provider::encode_context(self, messages)
    }

    fn decode_context(&self, bytes: &[u8]) -> Result<Vec<ChatMessage>, ContextCodecError> {
        Provider::decode_context(self, bytes)
    }
}

/// Adapts a type-erased provider handle to the codec seam.
struct ProviderCodec(Arc<dyn Provider>);

impl ContextCodec for ProviderCodec {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn wire_format(&self) -> WireFormat {
        self.0.wire_format()
    }

    fn encode_context(&self, messages: &[ChatMessage]) -> serde_json::Value {
        self.0.encode_context(messages)
    }

    fn decode_context(&self, bytes: &[u8]) -> Result<Vec<ChatMessage>, ContextCodecError> {
        self.0.decode_context(bytes)
    }
}

struct BoundCodec {
    codec: Arc<dyn ContextCodec>,
    model: String,
    base_url: String,
}

impl std::fmt::Debug for BoundCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundCodec")
            .field("codec", &self.codec.name())
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .finish()
    }
}

/// Outcome of the one-time initial load of a persisted working-context file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextLoadOutcome {
    /// No unseen persisted file was available (fresh session or already loaded).
    Unchanged,
    Loaded,
    /// The persisted file failed to decode or validate; the caller may recover
    /// from last-good.
    Corrupted {
        reason: String,
    },
}

/// Result of one isolated compaction summary call, supplied by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionSummary {
    pub text: String,
    pub usage: Option<Usage>,
    pub completed: bool,
    pub called_tools: bool,
    pub refused: bool,
    pub interrupted: bool,
    pub error: Option<String>,
}

/// Outcome of the pre-summary race check and cut planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactionBegin {
    Ready(CompactionJob),
    Failed(String),
}

/// A planned compaction waiting for its injected summary result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionJob {
    old_history: Vec<ChatMessage>,
    plan: compaction::CompactionPlan,
    summary_input: String,
    generation_before: u64,
    origin: CompactionOrigin,
    max_result_tokens: usize,
    active_contracts: Vec<usize>,
    system: String,
    vision: bool,
}

impl CompactionJob {
    pub fn summary_input(&self) -> &str {
        &self.summary_input
    }
}

/// Final compaction disposition, carrying reported summary usage for accounting
/// and emission on every path where a summary call ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactionOutcome {
    Compacted {
        usage: Option<Usage>,
    },
    /// Trim succeeded and compaction was unnecessary because no summarizable
    /// prefix remained.
    Trimmed,
    EditWon {
        usage: Option<Usage>,
    },
    Failed {
        reason: String,
        usage: Option<Usage>,
    },
}

impl CompactionOutcome {
    pub fn usage(&self) -> Option<Usage> {
        match self {
            Self::Compacted { usage } | Self::EditWon { usage } | Self::Failed { usage, .. } => {
                *usage
            }
            Self::Trimmed => None,
        }
    }
}

fn compaction_observation(outcome: &CompactionOutcome) -> CompactionObservation<'_> {
    match outcome {
        CompactionOutcome::Compacted { .. } => CompactionObservation::Compacted,
        CompactionOutcome::Trimmed => CompactionObservation::Trimmed,
        CompactionOutcome::EditWon { .. } => CompactionObservation::EditWon,
        CompactionOutcome::Failed { reason, .. } => CompactionObservation::Failed(reason),
    }
}

/// Outcome of one synchronous deterministic trim pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrimOutcome {
    Trimmed {
        archive: std::path::PathBuf,
        before: ContextSize,
        after: ContextSize,
        messages_before: usize,
        messages_after: usize,
    },
    Unchanged,
    Failed {
        reason: String,
    },
}

impl TrimOutcome {
    pub fn saved_tokens(&self) -> usize {
        match self {
            Self::Trimmed { before, after, .. } => after.saved_since(*before),
            Self::Unchanged | Self::Failed { .. } => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ContractBookmark {
    index: usize,
    content: String,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct ContractBookkeeping {
    #[serde(default)]
    contracts: Vec<ContractBookmark>,
}

/// The pre-maintenance history retained until the provider accepts the
/// adopted maintenance result, plus the history length right after adoption so
/// messages appended later (for example a new user prompt) survive a revert.
#[derive(Debug, Clone)]
struct PendingMaintenance {
    baseline: Vec<ChatMessage>,
    baseline_contracts: std::collections::BTreeSet<usize>,
    adopted_len: usize,
}

#[derive(Debug)]
enum MaintenancePassAction {
    Event(TranscriptEvent),
    Notice { message: String, compaction: bool },
}

#[derive(Debug)]
struct MaintenancePassTransaction {
    pre_history: Vec<ChatMessage>,
    pre_contracts: std::collections::BTreeSet<usize>,
    adopted_len: usize,
    pre_usage_anchor: Option<(u64, usize)>,
    pre_pending_maintenance: Option<PendingMaintenance>,
    pre_file_hash: Option<u64>,
    pre_saved_len: usize,
    pre_last_good_len: usize,
    pre_working_bytes: Option<Vec<u8>>,
    pre_last_good_bytes: Option<Vec<u8>>,
    pre_contracts_bytes: Option<Vec<u8>>,
    pre_archives: std::collections::BTreeSet<std::path::PathBuf>,
    actions: Vec<MaintenancePassAction>,
}

/// Which kind of automatic skip is currently being audited, so a run records
/// at most one transcript event per uninterrupted episode of that kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkipEpisode {
    BackingOff,
    Cooldown,
}

/// How a maintenance pass starts: either an automatic planning skip or an open
/// transaction with the measured pre-pass context size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PassStart {
    Skipped(MaintenanceSkip),
    Proceed { before: ContextSize },
}

/// Inputs for settling one maintenance pass.
pub(crate) struct PassConclusion<'a> {
    pub trigger: PassTrigger,
    pub policy: &'a MaintenancePolicy,
    pub system: &'a str,
    pub before: ContextSize,
    /// Raw trim failure reason, before classification adds its prefix/redaction.
    pub trim_failure: Option<&'a str>,
    pub compaction: Option<&'a CompactionOutcome>,
    pub synthesized_trim_failure: bool,
}

/// Which pass triggered a settled recording and whether it was adopted.
pub(crate) struct SettledAdoption {
    pub trigger: PassTrigger,
    pub adopted: bool,
}

/// The classified, recorded, and settled result of one maintenance pass.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SettledPass {
    pub outcome: MaintenanceOutcome,
    pub failure: Option<String>,
    pub notices: Vec<AgentEvent>,
}

/// Bookkeeping that travels with the harness-owned working-context files.
#[derive(Debug)]
pub struct WorkingContext {
    session: Session,
    codec: Option<BoundCodec>,
    file_hash: Option<u64>,
    saved_len: usize,
    last_good_len: usize,
    codec_identity: Option<CodecIdentity>,
    conversation: Conversation,
    /// Harness-owned indices of active skill/capability contract messages in
    /// `conversation`. Never inferred from message text shape so user text
    /// merely shaped like a skill wrapper is not preserved as a contract.
    active_contracts: std::collections::BTreeSet<usize>,
    pending_notices: Vec<AgentEvent>,
    /// Authoritative token base from the last reported round usage plus the
    /// history length it covered. The anchor is stale once history is rewritten;
    /// only a reported usage round re-anchors it.
    usage_anchor: Option<(u64, usize)>,
    calibration: TokenCalibration,
    calibration_identity: Option<CodecIdentity>,
    maintenance_state: MaintenanceState,
    maintenance_loaded: bool,
    /// Set when an adopted pass stamps the cooldown: the provider round the
    /// pass ran in is not quiet, so it must not consume a cooldown round.
    skip_cooldown_round: bool,
    skip_episode_recorded: Option<SkipEpisode>,
    pending_maintenance: Option<PendingMaintenance>,
    maintenance_pass: Option<MaintenancePassTransaction>,
    resumed_tail: Option<(usize, usize)>,
}

impl WorkingContext {
    pub fn new(session: Session, conversation: Conversation) -> Self {
        let saved_len = conversation.len();
        Self {
            session,
            codec: None,
            file_hash: None,
            saved_len,
            last_good_len: 0,
            codec_identity: None,
            conversation,
            active_contracts: std::collections::BTreeSet::new(),
            pending_notices: Vec::new(),
            usage_anchor: None,
            calibration: TokenCalibration::IDENTITY,
            calibration_identity: None,
            maintenance_state: MaintenanceState::default(),
            maintenance_loaded: false,
            skip_cooldown_round: false,
            skip_episode_recorded: None,
            pending_maintenance: None,
            maintenance_pass: None,
            resumed_tail: None,
        }
    }

    pub fn bind_provider(&mut self, provider: &Arc<dyn Provider>, config: &ProviderConfig) {
        self.bind_codec_inner(
            Arc::new(ProviderCodec(provider.clone())),
            &config.model,
            &config.base_url,
        );
    }

    pub fn bind_codec(&mut self, codec: Arc<dyn ContextCodec>, model: &str, base_url: &str) {
        self.bind_codec_inner(codec, model, base_url);
    }

    fn bind_codec_inner(&mut self, codec: Arc<dyn ContextCodec>, model: &str, base_url: &str) {
        let identity = CodecIdentity::new(codec.name(), codec.wire_format(), model, base_url);
        if self.calibration_identity.as_ref() != Some(&identity) {
            let had_identity = self.calibration_identity.is_some();
            let loaded_stale_state = self.maintenance_loaded
                && self
                    .maintenance_state
                    .calibration_identity
                    .as_ref()
                    .is_some_and(|stored| stored != &identity);
            self.calibration = TokenCalibration::IDENTITY;
            self.calibration_identity = Some(identity.clone());
            self.usage_anchor = None;
            if had_identity || loaded_stale_state {
                self.reset_maintenance_state_for_identity(&identity);
            }
        }
        self.codec = Some(BoundCodec {
            codec,
            model: model.to_string(),
            base_url: base_url.to_string(),
        });
    }

    fn reset_maintenance_state_for_identity(&mut self, identity: &CodecIdentity) {
        self.maintenance_state = MaintenanceState {
            calibration_identity: Some(identity.clone()),
            ..MaintenanceState::default()
        };
        if self.maintenance_loaded {
            self.persist_maintenance_state();
        }
    }

    pub(crate) fn calibrated_messages_tokens(&self, messages: &[ChatMessage]) -> usize {
        self.calibration.messages_tokens(messages)
    }

    fn bound_codec(&self) -> &BoundCodec {
        self.codec.as_ref().expect(
            "working context has no bound codec; call bind_provider or bind_codec before using it",
        )
    }

    /// The persisted post-pass maintenance state used for backoff decisions.
    pub fn maintenance_state(&self) -> &MaintenanceState {
        &self.maintenance_state
    }

    /// Loads the maintenance sidecar once per runtime, like the codec sidecar.
    /// Missing or malformed state starts from the default (no backoff).
    pub fn load_maintenance_state_if_needed(&mut self) {
        if self.maintenance_loaded {
            return;
        }
        self.maintenance_loaded = true;
        match std::fs::read(self.session.context_maintenance_path()) {
            Ok(bytes) => match serde_json::from_slice::<MaintenanceState>(&bytes) {
                Ok(state) => {
                    let mismatched = match (
                        state.calibration_identity.as_ref(),
                        self.calibration_identity.as_ref(),
                    ) {
                        (Some(stored), Some(current)) => stored != current,
                        _ => false,
                    };
                    if mismatched {
                        let identity = self.calibration_identity.clone();
                        tracing::info!(
                            "provider identity changed; discarding persisted maintenance state"
                        );
                        self.maintenance_state = MaintenanceState {
                            calibration_identity: identity,
                            ..MaintenanceState::default()
                        };
                        self.persist_maintenance_state();
                    } else {
                        self.maintenance_state = state;
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "malformed maintenance state; treating as fresh"
                    );
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%error, "failed to read maintenance state");
            }
        }
    }

    /// Returns true once per uninterrupted skip episode of the given kind, so
    /// repeated automatic skips do not flood the transcript. A change of skip
    /// kind (backoff <-> cooldown) starts a new episode and records again,
    /// because the audited reason would otherwise go stale.
    fn note_skip_transition(&mut self, episode: SkipEpisode) -> bool {
        if self.skip_episode_recorded == Some(episode) {
            false
        } else {
            self.skip_episode_recorded = Some(episode);
            true
        }
    }

    fn clear_skip_transition(&mut self) {
        self.skip_episode_recorded = None;
    }

    /// Records a maintenance attempt and persists the post-pass estimate;
    /// stamping the cooldown for adopted passes happens in `record_pass_result`
    /// so the pure recording path stays trigger-agnostic.
    fn record_pass_attempt(
        &mut self,
        policy: &MaintenancePolicy,
        attempt: MaintenanceAttempt,
        delta: TokenDelta,
        post_pass_estimate: usize,
    ) -> MaintenanceOutcome {
        self.load_maintenance_state_if_needed();
        self.maintenance_state.calibration_identity = self.calibration_identity.clone();
        let recorded = context_maintenance::record_attempt(
            &mut self.maintenance_state,
            policy,
            attempt,
            delta,
            post_pass_estimate,
        );
        self.persist_maintenance_state();
        recorded
    }

    /// Plans an automatic pass (or skips it with transition-coalesced audit),
    /// then opens the pass transaction and returns the pre-pass size.
    pub(crate) fn prepare_pass(
        &mut self,
        trigger: PassTrigger,
        policy: &MaintenancePolicy,
        system: &str,
    ) -> PassStart {
        if trigger == PassTrigger::Automatic {
            self.load_maintenance_state_if_needed();
            let estimate_before = self.unanchored_context_estimate(system);
            let decision = context_maintenance::plan_maintenance(
                policy,
                estimate_before,
                &self.maintenance_state,
            );
            if let context_maintenance::MaintenanceDecision::Skip(skip) = decision {
                match skip {
                    MaintenanceSkip::BackingOff {
                        last_post_pass_estimate,
                        growth_delta_tokens,
                        required_tokens,
                    } => {
                        if self.note_skip_transition(SkipEpisode::BackingOff) {
                            let reason = format!(
                                "diminishing returns: projected {estimate_before} tokens is below retry threshold {required_tokens} (last post-pass {last_post_pass_estimate} + growth delta {growth_delta_tokens}; smart-zone trigger {})",
                                policy.trigger_tokens()
                            );
                            self.session.record_or_warn(
                                &TranscriptEvent::context_maintenance_skipped(
                                    reason,
                                    estimate_before as u64,
                                    last_post_pass_estimate as u64,
                                    0,
                                ),
                            );
                        }
                    }
                    MaintenanceSkip::Cooldown { rounds_remaining } => {
                        if self.note_skip_transition(SkipEpisode::Cooldown) {
                            let reason = format!(
                                "cooldown after automatic maintenance pass: {rounds_remaining} quiet round(s) remain (smart-zone trigger {})",
                                policy.trigger_tokens()
                            );
                            self.session.record_or_warn(
                                &TranscriptEvent::context_maintenance_skipped(
                                    reason,
                                    estimate_before as u64,
                                    estimate_before as u64,
                                    0,
                                ),
                            );
                        }
                    }
                    MaintenanceSkip::IneligibleWindow | MaintenanceSkip::BelowTrigger => {
                        self.clear_skip_transition();
                    }
                }
                return PassStart::Skipped(skip);
            }
        }
        let before = self.unanchored_context_size(system);
        self.open_pass_transaction();
        PassStart::Proceed { before }
    }

    /// Classifies, commits or rolls back, records state/backoff and the failure
    /// audit, and drains notices produced by the pass.
    pub(crate) fn settle_pass(&mut self, conclusion: PassConclusion<'_>) -> SettledPass {
        let compaction = conclusion.compaction.map(compaction_observation);
        let (attempt, failure) = context_maintenance::classify_pass(
            conclusion.trigger,
            conclusion.trim_failure,
            compaction,
            conclusion.synthesized_trim_failure,
        );
        let rollback = conclusion.trim_failure.is_some()
            || matches!(
                conclusion.compaction,
                Some(CompactionOutcome::Failed { .. } | CompactionOutcome::EditWon { .. })
            );
        let notices = if rollback {
            self.rollback_pass_transaction();
            Vec::new()
        } else {
            self.commit_pass_transaction();
            self.take_notices()
        };
        let outcome = self.record_pass_result(
            conclusion.policy,
            conclusion.system,
            conclusion.before,
            attempt,
            failure.clone(),
            SettledAdoption {
                trigger: conclusion.trigger,
                adopted: !rollback,
            },
        );
        SettledPass {
            outcome,
            failure,
            notices,
        }
    }

    /// Records a compaction outcome that could not run through the normal pass.
    pub fn record_failed_compaction(
        &mut self,
        policy: &MaintenancePolicy,
        system: &str,
        outcome: &CompactionOutcome,
    ) -> MaintenanceOutcome {
        let before = self.unanchored_context_size(system);
        self.settle_pass(PassConclusion {
            trigger: PassTrigger::Manual,
            policy,
            system,
            before,
            trim_failure: None,
            compaction: Some(outcome),
            synthesized_trim_failure: false,
        })
        .outcome
    }

    /// Captures the pre-pass state so the whole trim-then-compact pass can be
    /// committed or rolled back as one unit.
    fn open_pass_transaction(&mut self) {
        let pre_working_bytes = std::fs::read(self.session.context_path()).ok();
        let pre_last_good_bytes = std::fs::read(self.session.context_last_good_path()).ok();
        let pre_contracts_bytes = std::fs::read(self.session.context_contracts_path()).ok();
        self.maintenance_pass = Some(MaintenancePassTransaction {
            pre_history: self.conversation.snapshot(),
            pre_contracts: self.active_contracts.clone(),
            adopted_len: self.conversation.len(),
            pre_usage_anchor: self.usage_anchor,
            pre_pending_maintenance: self.pending_maintenance.clone(),
            pre_file_hash: self.file_hash,
            pre_saved_len: self.saved_len,
            pre_last_good_len: self.last_good_len,
            pre_working_bytes,
            pre_last_good_bytes,
            pre_contracts_bytes,
            pre_archives: archive_paths(&self.session),
            actions: Vec::new(),
        });
    }

    /// Flushes the buffered trim/compaction audit events and notices in order.
    fn commit_pass_transaction(&mut self) {
        let Some(transaction) = self.maintenance_pass.take() else {
            return;
        };
        for action in transaction.actions {
            match action {
                MaintenancePassAction::Event(event) => self.session.record_or_warn(&event),
                MaintenancePassAction::Notice {
                    message,
                    compaction,
                } => {
                    self.session
                        .record_or_warn(&TranscriptEvent::notice(&message));
                    self.pending_notices.push(if compaction {
                        AgentEvent::CompactionNotice(message)
                    } else {
                        AgentEvent::Notice(message)
                    });
                }
            }
        }
    }

    /// Restores the pre-pass context and files, keeping messages appended
    /// concurrently during the pass.
    fn rollback_pass_transaction(&mut self) {
        let Some(transaction) = self.maintenance_pass.take() else {
            return;
        };
        let current = self.conversation.messages();
        let tail = if current.len() > transaction.adopted_len {
            current[transaction.adopted_len..].to_vec()
        } else {
            Vec::new()
        };
        let restored_len = transaction.pre_history.len();
        let mut restored_contracts = transaction.pre_contracts;
        restored_contracts.extend(transform_contract_indices(
            self.active_contracts.iter().copied(),
            ContractTransform::Tail {
                old_start: transaction.adopted_len,
                new_start: restored_len,
            },
        ));
        let mut restored = transaction.pre_history;
        restored.extend(tail);
        self.conversation.replace_history(restored);
        self.active_contracts = restored_contracts;
        self.usage_anchor = transaction.pre_usage_anchor;
        self.pending_maintenance = transaction.pre_pending_maintenance;
        self.file_hash = transaction.pre_file_hash;
        self.saved_len = transaction.pre_saved_len;
        self.last_good_len = transaction.pre_last_good_len;
        restore_optional_file(self.session.context_path(), transaction.pre_working_bytes);
        restore_optional_file(
            self.session.context_last_good_path(),
            transaction.pre_last_good_bytes,
        );
        restore_optional_file(
            self.session.context_contracts_path(),
            transaction.pre_contracts_bytes,
        );
        for archive in archive_paths(&self.session).difference(&transaction.pre_archives) {
            let _ = std::fs::remove_file(archive);
        }
    }

    /// Offset information for recomputing the current-turn boundary after a
    /// resumed initial load: `(new tail start, old saved length)`.
    pub(crate) fn take_resumed_tail(&mut self) -> Option<(usize, usize)> {
        self.resumed_tail.take()
    }

    /// Full unanchored context estimate used consistently for maintenance
    /// eligibility, savings, and persisted post-pass state.
    pub(crate) fn unanchored_context_estimate(&self, system: &str) -> usize {
        self.unanchored_context_size(system).tokens()
    }

    pub(crate) fn unanchored_context_size(&self, system: &str) -> ContextSize {
        ContextSize::measure_with_calibration(
            self.conversation.messages(),
            system,
            None,
            self.calibration,
        )
    }

    /// Marks the adopted maintenance result as awaiting provider acceptance.
    ///
    /// The first adoption in a pass keeps its pre-maintenance baseline; later
    /// adoptions update only the current length so a rejection restores the
    /// context before the whole pass while still preserving appended messages.
    fn note_maintenance_adoption(
        &mut self,
        baseline: Option<(Vec<ChatMessage>, std::collections::BTreeSet<usize>)>,
    ) {
        let len = self.conversation.len();
        if let Some(transaction) = &mut self.maintenance_pass {
            transaction.adopted_len = len;
        }
        match &mut self.pending_maintenance {
            Some(pending) => pending.adopted_len = len,
            None => {
                if let Some((baseline, baseline_contracts)) = baseline {
                    self.pending_maintenance = Some(PendingMaintenance {
                        baseline,
                        baseline_contracts,
                        adopted_len: len,
                    });
                }
            }
        }
    }

    /// Clears the pending maintenance restore after a provider round accepts
    /// the resulting context or ends without a context rejection.
    pub fn accept_provider_result(&mut self) {
        self.pending_maintenance = None;
    }

    /// Restores the pre-maintenance context after a provider context
    /// validation rejection, preserving messages appended after adoption, and
    /// records the failed backoff pass and audit event.
    pub(crate) fn revert_rejected_maintenance(
        &mut self,
        policy: &MaintenancePolicy,
        system: &str,
        message: &str,
    ) -> bool {
        let before = self.unanchored_context_size(system);
        let Some(pending) = self.pending_maintenance.take() else {
            return false;
        };
        let messages = self.conversation.messages();
        let adopted_len = pending.adopted_len.min(messages.len());
        let tail = messages[adopted_len..].to_vec();
        let baseline_len = pending.baseline.len();
        let mut restored_contracts = pending.baseline_contracts;
        restored_contracts.extend(transform_contract_indices(
            self.active_contracts.iter().copied(),
            ContractTransform::Tail {
                old_start: adopted_len,
                new_start: baseline_len,
            },
        ));
        let mut restored = pending.baseline;
        restored.extend(tail);
        self.conversation.replace_history(restored);
        self.active_contracts = restored_contracts;
        self.usage_anchor = None;
        self.sync();
        let failure =
            redact_credentials(&format!("provider rejected maintained context: {message}"));
        self.record_pass_result(
            policy,
            system,
            before,
            MaintenanceAttempt::Failed,
            Some(failure),
            SettledAdoption {
                trigger: PassTrigger::Automatic,
                // The provider rejected the adopted rewrite, so the runtime
                // is back where the pass started: the reverted pass must not
                // start a cooldown window of its own.
                adopted: false,
            },
        );
        true
    }

    /// Records one settled pass. `settled` reports whether the pass was
    /// adopted; a rolled-back or provider-reverted pass passes `false` so it
    /// records backoff without stamping the cooldown.
    fn record_pass_result(
        &mut self,
        policy: &MaintenancePolicy,
        system: &str,
        before: ContextSize,
        attempt: MaintenanceAttempt,
        failure: Option<String>,
        settled: SettledAdoption,
    ) -> MaintenanceOutcome {
        let after = self.unanchored_context_size(system);
        let delta = TokenDelta::new(before.tokens(), after.tokens());
        self.clear_skip_transition();
        let recorded = self.record_pass_attempt(policy, attempt, delta, delta.after);
        if settled.adopted {
            context_maintenance::stamp_pass_cooldown(&mut self.maintenance_state, settled.trigger);
            // The provider round the pass ran in is not quiet: it must not
            // consume one of the cooldown's rounds.
            self.skip_cooldown_round = true;
            self.persist_maintenance_state();
        }
        if let Some(reason) = failure {
            self.session
                .record_or_warn(&TranscriptEvent::context_maintenance_failed(reason, delta));
        }
        recorded
    }

    fn persist_maintenance_state(&self) {
        let mut bytes = match serde_json::to_vec_pretty(&self.maintenance_state) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(%error, "failed to serialize maintenance state");
                return;
            }
        };
        bytes.push(b'\n');
        if let Err(error) = atomic_write(&self.session.context_maintenance_path(), &bytes) {
            tracing::warn!(%error, "failed to write maintenance state");
        }
    }

    /// Anchors the context estimate to the history this provider round covered
    /// and recalibrates the unanchored estimator from the reported usage.
    pub(crate) fn anchor_round_usage(&mut self, usage: &Usage, system: &str) {
        let total = usage.input_tokens.saturating_add(usage.output_tokens);
        self.usage_anchor = Some((total, self.conversation.len()));
        let raw = ContextSize::measure(self.conversation.messages(), system, None).tokens();
        if let Some(calibration) = TokenCalibration::from_usage(total, raw) {
            self.calibration = calibration;
        }
        self.advance_pass_cooldown();
    }

    /// Test hook: clears the automatic-pass cooldown so a test can drive the
    /// next turn past a pass the cooldown would otherwise gate.
    #[cfg(test)]
    pub(crate) fn expire_pass_cooldown_for_test(&mut self) {
        self.load_maintenance_state_if_needed();
        self.maintenance_state.rounds_since_pass = PASS_COOLDOWN_ROUNDS;
        self.skip_cooldown_round = false;
        self.persist_maintenance_state();
    }

    /// Advances the automatic-pass cooldown by one provider round.
    ///
    /// Every completed provider round reaches `anchor_round_usage` exactly
    /// once, so rounds that never planned a pass (no usage reported because
    /// the provider call failed) simply do not count toward the cooldown.
    fn advance_pass_cooldown(&mut self) {
        if std::mem::take(&mut self.skip_cooldown_round) {
            return;
        }
        if self.maintenance_state.rounds_since_pass >= PASS_COOLDOWN_ROUNDS {
            return;
        }
        self.maintenance_state.rounds_since_pass += 1;
        self.persist_maintenance_state();
    }

    /// Measures the context size of the next provider request.
    pub(crate) fn context_size(&self, system: &str) -> ContextSize {
        ContextSize::measure_with_calibration(
            self.conversation.messages(),
            system,
            self.usage_anchor,
            self.calibration,
        )
    }

    pub fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    pub fn append_user_message(&mut self, content: impl Into<String>) {
        self.conversation.append_user_message(content);
    }

    /// Appends a harness-authored active skill or capability contract message.
    pub fn append_contract_message(&mut self, content: impl Into<String>) {
        self.conversation.append_user_message(content);
        if let Some(index) = self.conversation.len().checked_sub(1) {
            self.active_contracts.insert(index);
        }
    }

    pub fn append_user_message_with_images(
        &mut self,
        content: impl Into<String>,
        attachments: Vec<ImagePart>,
    ) {
        self.conversation
            .append_user_message_with_images(content, attachments);
    }

    pub fn append_system_note(&mut self, content: impl Into<String>) {
        self.conversation.append_system_note(content);
    }

    pub fn append_tool_result(&mut self, call_id: impl Into<String>, content: impl Into<String>) {
        self.conversation.append_tool_result(call_id, content);
    }

    pub fn commit_assistant_segment(
        &mut self,
        content: impl Into<String>,
        tool_calls: Vec<ToolCall>,
    ) {
        self.conversation
            .commit_assistant_segment(content, tool_calls);
    }

    /// Replaces the conversation with a corrected copy of it and rewrites the
    /// context files.
    pub fn replace_history(&mut self, messages: Vec<ChatMessage>) {
        let old_messages = self.conversation.snapshot();
        let remapped = transform_contract_indices(
            self.active_contracts.iter().copied(),
            ContractTransform::ByMessage {
                old_messages: &old_messages,
                new_messages: &messages,
            },
        );
        self.conversation.replace_history(messages);
        self.active_contracts = remapped;
        self.usage_anchor = None;
        self.sync();
    }

    /// Drains user-facing notices produced by working-context outcomes for the
    /// UI notice channel.
    pub fn take_notices(&mut self) -> Vec<AgentEvent> {
        std::mem::take(&mut self.pending_notices)
    }

    fn record_notice(&mut self, message: String) {
        self.push_notice(message, false);
    }

    fn record_compaction_notice(&mut self, message: String) {
        self.push_notice(message, true);
    }

    fn push_notice(&mut self, message: String, compaction: bool) {
        if let Some(transaction) = &mut self.maintenance_pass {
            transaction.actions.push(MaintenancePassAction::Notice {
                message,
                compaction,
            });
            return;
        }
        self.session
            .record_or_warn(&TranscriptEvent::notice(&message));
        self.pending_notices.push(if compaction {
            AgentEvent::CompactionNotice(message)
        } else {
            AgentEvent::Notice(message)
        });
    }

    fn record_event(&mut self, event: TranscriptEvent) {
        if let Some(transaction) = &mut self.maintenance_pass {
            transaction
                .actions
                .push(MaintenancePassAction::Event(event));
        } else {
            self.session.record_or_warn(&event);
        }
    }

    /// Re-serializes before any initial load can decode a stale-schema file.
    pub fn reserialize_if_codec_changed(&mut self) -> bool {
        let codec = self.bound_codec().codec.clone();
        let identity = CodecIdentity {
            provider: codec.name().to_string(),
            wire_format: codec.wire_format(),
            model: self.bound_codec().model.clone(),
            base_url: self.bound_codec().base_url.clone(),
        };
        let stored = match self.codec_identity.clone() {
            Some(existing) => Some(existing),
            None => {
                let from_disk = read_codec_identity(&self.session.context_codec_path());
                if let Some(existing) = &from_disk {
                    self.codec_identity = Some(existing.clone());
                }
                from_disk
            }
        };
        if stored.as_ref() == Some(&identity) {
            return false;
        }
        let outcome = write_context_files(
            &self.session,
            codec.as_ref(),
            self.conversation.messages(),
            &self.active_contracts,
        );
        if outcome.working_hash.is_some() {
            self.codec_identity = Some(identity.clone());
            write_codec_identity(&self.session, &identity);
        }
        self.apply_write_outcome(outcome);
        true
    }

    fn apply_write_outcome(&mut self, outcome: ContextWriteOutcome) {
        if outcome.working_hash.is_some() {
            self.file_hash = outcome.working_hash;
            self.saved_len = outcome.history_len;
        }
        if outcome.advanced_last_good {
            self.last_good_len = outcome.history_len;
        }
    }

    /// Loads the persisted working context once; see `docs/architecture/core-types.md`
    /// for the load, validation, and recovery contract.
    pub fn load_initial_if_needed(&mut self, vision: bool) -> ContextLoadOutcome {
        if self.file_hash.is_some() {
            return ContextLoadOutcome::Unchanged;
        }
        let Some(bytes) = self.read_unseen_working_file(&self.session) else {
            return ContextLoadOutcome::Unchanged;
        };
        let codec = self.bound_codec().codec.clone();

        let decoded = codec
            .decode_context(&bytes)
            .map_err(|error| error.message().to_string());
        let persisted_baseline = read_decodable_last_good(&self.session, codec.as_ref());
        let plan = plan_initial_load(InitialLoadInputs {
            decoded,
            history: self.conversation.messages(),
            saved_len: self.saved_len,
            persisted_baseline: persisted_baseline.as_deref(),
            vision,
        });

        match plan {
            InitialLoadPlan::Load { new_history } => {
                let old_saved_len = self.saved_len;
                let old_len = self.conversation.len();
                let tail_source_start = old_saved_len.min(old_len);
                let tail_start = new_history
                    .len()
                    .saturating_sub(old_len - tail_source_start);
                let mut loaded_contracts = read_persisted_contracts(
                    &self.session,
                    &new_history[..tail_start.min(new_history.len())],
                );
                loaded_contracts.extend(transform_contract_indices(
                    self.active_contracts.iter().copied(),
                    ContractTransform::Tail {
                        old_start: tail_source_start,
                        new_start: tail_start,
                    },
                ));
                self.conversation.replace_history(new_history);
                self.active_contracts = loaded_contracts;
                self.resumed_tail = Some((tail_start, old_saved_len));
                self.usage_anchor = None;
                self.sync();
                ContextLoadOutcome::Loaded
            }
            InitialLoadPlan::Corrupt { reason } => ContextLoadOutcome::Corrupted { reason },
        }
    }

    /// Restores last-good after a corrupted persisted working file, keeping the
    /// current-turn tail. Falls back to the current in-memory context when no
    /// usable last-good snapshot exists.
    pub fn recover_corrupted_working_file(&mut self, reason: &str) {
        if !self.restore_last_good(reason) {
            self.reset_after_corruption(reason);
        }
    }

    fn restore_last_good(&mut self, reason: &str) -> bool {
        let codec = self.bound_codec().codec.clone();
        let baseline = match read_last_good_file(&self.session) {
            Ok(bytes) => match codec.decode_context(&bytes) {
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
        let saved_len = self.saved_len.min(self.conversation.len());
        let tail = self.conversation.messages()[saved_len..].to_vec();
        self.session
            .record_or_warn(&TranscriptEvent::context_restored(format!(
                "corrupted working context: {reason}"
            )));
        self.record_notice(format!(
            "working context corrupted: {reason}; last-good context restored"
        ));
        let old_saved_len = self.saved_len;
        let tail_start = baseline.len();
        let tail_len = tail.len();
        let tail_source_start = self.conversation.len() - tail_len;
        let mut restored_contracts = read_persisted_contracts(&self.session, &baseline);
        restored_contracts.extend(transform_contract_indices(
            self.active_contracts.iter().copied(),
            ContractTransform::Tail {
                old_start: tail_source_start,
                new_start: tail_start,
            },
        ));
        let mut restored = baseline;
        restored.extend(tail);
        restored.push(ChatMessage::text(
            crate::provider::Role::System,
            format!(
                "{HARNESS_PREFIX} working context corrupted: {reason}; last-good context restored"
            ),
        ));
        self.conversation.replace_history(restored);
        self.active_contracts = restored_contracts;
        self.resumed_tail = Some((tail_start, old_saved_len));
        self.usage_anchor = None;
        self.sync();
        true
    }

    fn reset_after_corruption(&mut self, reason: &str) {
        self.session
            .record_or_warn(&TranscriptEvent::context_restored(format!(
                "corrupted working context: {reason}; no last-good available"
            )));
        self.record_notice(format!(
            "working context corrupted: {reason}; no last-good context available"
        ));
        self.conversation.append_system_note(format!(
            "{HARNESS_PREFIX} working context corrupted: {reason}; no last-good context available; starting from current context"
        ));
        self.resumed_tail = None;
        self.usage_anchor = None;
        self.sync();
    }

    /// Reads the working file only before the harness has recorded its hash.
    /// Missing or unreadable files are a no-op.
    fn read_unseen_working_file(&self, session: &Session) -> Option<Vec<u8>> {
        let bytes = match std::fs::read(session.context_path()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                tracing::warn!(%error, "failed to read working context file");
                return None;
            }
        };
        if self.file_hash == Some(hash_bytes(&bytes)) {
            return None;
        }
        Some(bytes)
    }

    /// Writes the current history to the working file and advances last-good.
    pub fn sync(&mut self) {
        let codec = self.bound_codec().codec.clone();
        let outcome = write_context_files(
            &self.session,
            codec.as_ref(),
            self.conversation.messages(),
            &self.active_contracts,
        );
        self.apply_write_outcome(outcome);
    }

    /// Runs one deterministic trim pass; see `docs/architecture/core-types.md` for the
    /// trim, validation, archive, and reporting contract.
    pub fn trim(
        &mut self,
        policy: &MaintenancePolicy,
        system: &str,
        current_turn_start: usize,
        vision: bool,
    ) -> TrimOutcome {
        let codec = self.bound_codec().codec.clone();
        let old_history = self.conversation.snapshot();
        let archive_path = self
            .session
            .context_archive_path(&uuid::Uuid::now_v7().to_string());
        let plan = context_maintenance::plan_trim(
            &old_history,
            policy,
            current_turn_start,
            &archive_path.display().to_string(),
            system,
            self.calibration,
        );
        if !plan.changed {
            return TrimOutcome::Unchanged;
        }
        if let Err(violation) =
            EditValidator::new(vision).validate_harness_replacement(&old_history, &plan.messages)
        {
            return TrimOutcome::Failed {
                reason: violation.reason().to_string(),
            };
        }
        if let Err(error) = write_archive_at(&archive_path, &old_history, codec.as_ref()) {
            return TrimOutcome::Failed {
                reason: format!("failed to archive pre-trim context: {error}"),
            };
        }
        let messages_before = old_history.len();
        let messages_after = plan.messages.len();
        let before = plan.before;
        let after = plan.after;
        let delta = TokenDelta::new(before.tokens(), after.tokens());
        let saved = delta.saved();
        let pending_baseline = self
            .pending_maintenance
            .is_none()
            .then(|| (old_history.clone(), self.active_contracts.clone()));
        let new_contracts = transform_contract_indices(
            self.active_contracts.iter().copied(),
            ContractTransform::ByMessage {
                old_messages: &old_history,
                new_messages: &plan.messages,
            },
        );
        self.conversation.replace_history(plan.messages);
        self.active_contracts = new_contracts;
        self.note_maintenance_adoption(pending_baseline);
        self.usage_anchor = None;
        self.record_event(TranscriptEvent::context_trimmed(
            archive_path.display().to_string(),
            delta,
        ));
        let notice = format!(
            "context trimmed: {} -> {} tokens ({} saved), {} -> {} messages",
            delta.before, delta.after, saved, messages_before, messages_after
        );
        self.record_notice(notice);
        self.sync();
        TrimOutcome::Trimmed {
            archive: archive_path,
            before,
            after,
            messages_before,
            messages_after,
        }
    }

    pub fn begin_compaction(
        &self,
        policy: &MaintenancePolicy,
        origin: CompactionOrigin,
        system: &str,
        vision: bool,
    ) -> CompactionBegin {
        let prompt_tokens = self
            .calibration
            .text_tokens(compaction::SUMMARY_SYSTEM_PROMPT);
        let budget = match policy.compaction_budget(prompt_tokens) {
            Ok(budget) => budget,
            Err(reason) => return CompactionBegin::Failed(reason),
        };
        let active_contracts: Vec<usize> = self.active_contracts.iter().copied().collect();
        let plan = match compaction::plan_compaction(
            self.conversation.messages(),
            policy.recent_tail_tokens(),
            &active_contracts,
            self.calibration,
        ) {
            Some(plan) => plan,
            None => return CompactionBegin::Failed("no safe compaction cut point".to_string()),
        };
        let old_history = self.conversation.snapshot();
        let summary_input = compaction::summary_input(
            &old_history[..plan.cut_index],
            budget.summary_input_tokens,
            self.calibration,
        );
        CompactionBegin::Ready(CompactionJob {
            old_history,
            plan,
            summary_input,
            generation_before: self.conversation.generation(),
            origin,
            max_result_tokens: budget.max_result_tokens,
            active_contracts: active_contracts.clone(),
            system: system.to_string(),
            vision,
        })
    }

    /// See `docs/architecture/core-types.md` for the compaction ownership contract.
    pub fn finish_compaction(
        &mut self,
        job: CompactionJob,
        summary: CompactionSummary,
    ) -> CompactionOutcome {
        self.finish_compaction_with(job, summary, |_| {})
    }

    fn finish_compaction_with<F: FnOnce(&Session)>(
        &mut self,
        job: CompactionJob,
        summary: CompactionSummary,
        after_archive: F,
    ) -> CompactionOutcome {
        let usage = summary.usage;
        if summary.interrupted {
            return CompactionOutcome::Failed {
                reason: "compaction interrupted".to_string(),
                usage,
            };
        }
        if let Some(error) = summary.error {
            return CompactionOutcome::Failed {
                reason: error,
                usage,
            };
        }
        if let Err(reason) = compaction::validate_summary(
            &summary.text,
            summary.completed,
            summary.refused,
            summary.called_tools,
        ) {
            return CompactionOutcome::Failed { reason, usage };
        }

        // Any in-memory history mutation wins over the automatic summary.
        if self.edit_won(&job) {
            return CompactionOutcome::EditWon { usage };
        }

        let new_history = compaction::format_compacted_history(
            &summary.text,
            &job.plan.preserved_contracts,
            &job.old_history[job.plan.cut_index..],
        );
        if let Err(violation) = EditValidator::new(job.vision).validate_compaction_replacement(
            &job.old_history,
            &new_history,
            job.plan.cut_index,
            &job.active_contracts,
        ) {
            return CompactionOutcome::Failed {
                reason: violation.reason().to_string(),
                usage,
            };
        }

        let old_size = ContextSize::measure_with_calibration(
            &job.old_history,
            &job.system,
            None,
            self.calibration,
        );
        let new_size = ContextSize::measure_with_calibration(
            &new_history,
            &job.system,
            None,
            self.calibration,
        );
        if let Err(reason) =
            compaction::validate_replacement_size(old_size, new_size, job.max_result_tokens)
        {
            return CompactionOutcome::Failed { reason, usage };
        }

        let codec = self.bound_codec().codec.clone();
        let archive_path = match write_archive(&self.session, &job.old_history, codec.as_ref()) {
            Ok(path) => path,
            Err(error) => {
                return CompactionOutcome::Failed {
                    reason: format!("failed to archive original context: {error}"),
                    usage,
                };
            }
        };
        after_archive(&self.session);
        if self.edit_won(&job) {
            let _ = remove_archive(&archive_path);
            return CompactionOutcome::EditWon { usage };
        }

        let old_len = job.old_history.len();
        let new_len = new_history.len();
        let cut_index = job.plan.cut_index;
        let kept_start = 1 + job.plan.preserved_contracts.len();
        let new_contracts = transform_contract_indices(
            job.active_contracts.iter().copied(),
            ContractTransform::Compaction {
                cut_index,
                kept_start,
            },
        );
        let pending_baseline = self
            .pending_maintenance
            .is_none()
            .then(|| (job.old_history.clone(), self.active_contracts.clone()));
        self.conversation.replace_history(new_history);
        self.active_contracts = new_contracts;
        self.note_maintenance_adoption(pending_baseline);
        self.usage_anchor = None;
        let reported = usage.unwrap_or_default();
        let old_tokens = old_size.tokens();
        let new_tokens = new_size.tokens();
        let delta = TokenDelta::new(old_tokens, new_tokens);
        let saved_tokens = delta.saved();
        self.record_event(TranscriptEvent::context_compacted(
            archive_path.display().to_string(),
            delta,
            reported.input_tokens,
            reported.output_tokens,
            reported.cached_tokens,
        ));
        let notice = format!(
            "{} {old_tokens} -> {new_tokens} tokens ({saved_tokens} saved), {old_len} -> {new_len} messages",
            job.origin.notice_prefix()
        );
        self.record_compaction_notice(notice);
        self.sync();
        CompactionOutcome::Compacted { usage }
    }

    fn edit_won(&self, job: &CompactionJob) -> bool {
        self.conversation.generation() != job.generation_before
    }
}

/// Inputs for [`plan_initial_load`]. The planner is pure: it takes the decoded
/// candidate (or a decode failure), the in-memory history and saved-length
/// mark, the already-read last-good baseline, and the frozen vision flag.
#[derive(Debug)]
struct InitialLoadInputs<'a> {
    decoded: Result<Vec<ChatMessage>, String>,
    history: &'a [ChatMessage],
    saved_len: usize,
    persisted_baseline: Option<&'a [ChatMessage]>,
    vision: bool,
}

/// Decision for loading the persisted working context at runtime start.
#[derive(Debug)]
enum InitialLoadPlan {
    Load { new_history: Vec<ChatMessage> },
    Corrupt { reason: String },
}

fn plan_initial_load(inputs: InitialLoadInputs) -> InitialLoadPlan {
    let InitialLoadInputs {
        decoded,
        history,
        saved_len,
        persisted_baseline,
        vision,
    } = inputs;

    let messages = match decoded {
        Ok(messages) => messages,
        Err(reason) => return InitialLoadPlan::Corrupt { reason },
    };

    let validator = EditValidator::new(vision);
    if let Err(violation) = validator.validate_decoded(&messages) {
        return InitialLoadPlan::Corrupt {
            reason: violation.reason().to_string(),
        };
    }

    let history_len = history.len();
    let saved_len = saved_len.min(history_len);
    let tail: Vec<ChatMessage> = history[saved_len..].to_vec();
    let mut candidate = messages.clone();
    candidate.extend(tail.iter().cloned());

    // On resume the fresh in-memory conversation lacks the persisted user
    // turns; compare against last-good plus the current-turn tail instead.
    let prior = match persisted_baseline {
        Some(baseline) => {
            let mut prior = baseline.to_vec();
            prior.extend(tail.iter().cloned());
            prior
        }
        None => history.to_vec(),
    };

    if let Err(violation) = validator.validate_provenance(&prior, &candidate) {
        return InitialLoadPlan::Corrupt {
            reason: violation.reason().to_string(),
        };
    }

    let mut new_history = messages;
    new_history.extend(tail);
    InitialLoadPlan::Load { new_history }
}

fn read_last_good_file(session: &Session) -> std::io::Result<Vec<u8>> {
    std::fs::read(session.context_last_good_path())
}

fn read_decodable_last_good<C: ContextCodec + ?Sized>(
    session: &Session,
    codec: &C,
) -> Option<Vec<ChatMessage>> {
    let bytes = match read_last_good_file(session) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(%error, "cannot read last-good context file");
            return None;
        }
    };
    match codec.decode_context(&bytes) {
        Ok(messages) => Some(messages),
        Err(error) => {
            tracing::warn!(%error, "last-good context file is invalid");
            None
        }
    }
}

fn write_archive<C: ContextCodec + ?Sized>(
    session: &Session,
    history: &[ChatMessage],
    codec: &C,
) -> std::io::Result<std::path::PathBuf> {
    let archive_id = uuid::Uuid::now_v7().to_string();
    let path = session.context_archive_path(&archive_id);
    write_archive_at(&path, history, codec)?;
    Ok(path)
}

fn write_archive_at<C: ContextCodec + ?Sized>(
    path: &std::path::Path,
    history: &[ChatMessage],
    codec: &C,
) -> std::io::Result<()> {
    let bytes = encode_context_bytes(codec, history);
    atomic_write(path, &bytes)
}

fn remove_archive(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

fn archive_paths(session: &Session) -> std::collections::BTreeSet<std::path::PathBuf> {
    std::fs::read_dir(session.dir())
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("context.archive-"))
        })
        .collect()
}

fn restore_optional_file(path: std::path::PathBuf, bytes: Option<Vec<u8>>) {
    match bytes {
        Some(bytes) => {
            if let Err(error) = atomic_write(&path, &bytes) {
                tracing::warn!(%error, path = %path.display(), "failed to restore context file");
            }
        }
        None => {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// One shared mapping from old active-contract indices to a rewritten history.
enum ContractTransform<'a> {
    /// Match each bookmarked message by identity in order.
    ByMessage {
        old_messages: &'a [ChatMessage],
        new_messages: &'a [ChatMessage],
    },
    /// Keep only bookmarks at/after `old_start`, shifted to `new_start`.
    Tail { old_start: usize, new_start: usize },
    /// Preserve pre-cut bookmarks as leading contracts after the summary and
    /// shift post-cut bookmarks past the kept tail start.
    Compaction { cut_index: usize, kept_start: usize },
}

fn transform_contract_indices(
    old_indices: impl IntoIterator<Item = usize>,
    transform: ContractTransform<'_>,
) -> BTreeSet<usize> {
    let old_indices: Vec<usize> = old_indices.into_iter().collect();
    let mut remapped = BTreeSet::new();
    match transform {
        ContractTransform::ByMessage {
            old_messages,
            new_messages,
        } => {
            let mut cursor = 0usize;
            for old_index in old_indices {
                let Some(message) = old_messages.get(old_index) else {
                    continue;
                };
                while cursor < new_messages.len() {
                    if &new_messages[cursor] == message {
                        remapped.insert(cursor);
                        cursor += 1;
                        break;
                    }
                    cursor += 1;
                }
            }
        }
        ContractTransform::Tail {
            old_start,
            new_start,
        } => {
            for index in old_indices {
                if index >= old_start {
                    remapped.insert(new_start + (index - old_start));
                }
            }
        }
        ContractTransform::Compaction {
            cut_index,
            kept_start,
        } => {
            let mut preserved_rank = 0usize;
            for index in old_indices {
                if index < cut_index {
                    remapped.insert(1 + preserved_rank);
                    preserved_rank += 1;
                } else {
                    remapped.insert(kept_start + (index - cut_index));
                }
            }
        }
    }
    remapped
}

fn contract_bookkeeping(
    history: &[ChatMessage],
    active_contracts: &BTreeSet<usize>,
) -> ContractBookkeeping {
    ContractBookkeeping {
        contracts: active_contracts
            .iter()
            .filter_map(|index| {
                history.get(*index).and_then(|message| {
                    (message.role == crate::provider::Role::User).then(|| ContractBookmark {
                        index: *index,
                        content: message.content.clone(),
                    })
                })
            })
            .collect(),
    }
}

fn write_contract_bookkeeping(
    session: &Session,
    history: &[ChatMessage],
    active_contracts: &BTreeSet<usize>,
) {
    let bookkeeping = contract_bookkeeping(history, active_contracts);
    let mut bytes = match serde_json::to_vec_pretty(&bookkeeping) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(%error, "failed to serialize contract bookkeeping");
            return;
        }
    };
    bytes.push(b'\n');
    if let Err(error) = atomic_write(&session.context_contracts_path(), &bytes) {
        tracing::warn!(%error, "failed to write contract bookkeeping");
    }
}

fn read_persisted_contracts(session: &Session, history: &[ChatMessage]) -> BTreeSet<usize> {
    let bytes = match std::fs::read(session.context_contracts_path()) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return BTreeSet::new(),
        Err(error) => {
            tracing::warn!(%error, "failed to read contract bookkeeping");
            return BTreeSet::new();
        }
    };
    let bookkeeping: ContractBookkeeping = match serde_json::from_slice(&bytes) {
        Ok(bookkeeping) => bookkeeping,
        Err(error) => {
            tracing::warn!(%error, "malformed contract bookkeeping; ignoring");
            return BTreeSet::new();
        }
    };
    let mut matched = BTreeSet::new();
    let mut pending = Vec::new();
    for bookmark in bookkeeping.contracts {
        let exact = history.get(bookmark.index).is_some_and(|message| {
            message.role == crate::provider::Role::User && message.content == bookmark.content
        });
        if exact && !matched.contains(&bookmark.index) {
            matched.insert(bookmark.index);
        } else {
            pending.push(bookmark.content);
        }
    }
    for content in pending {
        if let Some((index, _)) = history.iter().enumerate().find(|(index, message)| {
            message.role == crate::provider::Role::User
                && message.content == content
                && !matched.contains(index)
        }) {
            matched.insert(index);
        }
    }
    matched
}

pub(crate) fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

pub(crate) fn encode_context_bytes<C: ContextCodec + ?Sized>(
    codec: &C,
    history: &[ChatMessage],
) -> Vec<u8> {
    let value = codec.encode_context(history);
    let fallback = match codec.wire_format() {
        WireFormat::Chat => br#"{"messages":[]}"#.as_slice(),
        WireFormat::Responses => br#"{"input":[]}"#.as_slice(),
    };
    let mut bytes = serde_json::to_vec_pretty(&value).unwrap_or_else(|_| fallback.to_vec());
    bytes.push(b'\n');
    bytes
}

fn read_codec_identity(path: &std::path::Path) -> Option<CodecIdentity> {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ContextWriteOutcome {
    working_hash: Option<u64>,
    history_len: usize,
    advanced_last_good: bool,
}

/// Writes the working file and then the last-good snapshot from one encoding.
/// A working-file failure skips last-good so the snapshots never advance
/// independently.
fn write_context_files<C: ContextCodec + ?Sized>(
    session: &Session,
    codec: &C,
    history: &[ChatMessage],
    active_contracts: &BTreeSet<usize>,
) -> ContextWriteOutcome {
    let bytes = encode_context_bytes(codec, history);
    let history_len = history.len();
    let working_hash = match atomic_write(&session.context_path(), &bytes) {
        Ok(()) => Some(hash_bytes(&bytes)),
        Err(error) => {
            tracing::warn!(%error, "failed to write working context file");
            return ContextWriteOutcome {
                working_hash: None,
                history_len,
                advanced_last_good: false,
            };
        }
    };
    write_contract_bookkeeping(session, history, active_contracts);
    let advanced_last_good = write_last_good_bytes(session, &bytes);
    ContextWriteOutcome {
        working_hash,
        history_len,
        advanced_last_good,
    }
}

fn write_last_good_bytes(session: &Session, bytes: &[u8]) -> bool {
    match atomic_write(&session.context_last_good_path(), bytes) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, "failed to write last-good context file");
            false
        }
    }
}

#[cfg(test)]
mod tests;
