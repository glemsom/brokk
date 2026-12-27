//! See `docs/architecture.md` (working_context.rs contract).

use crate::agent::AgentEvent;
use crate::compaction::{self, COMPACTION_KEEP_RECENT_TOKENS};
use crate::config::{ProviderConfig, WireFormat};
use crate::conversation::Conversation;
use crate::edit_validation::EditValidator;
use crate::estimator::{context_estimate, estimate_messages_tokens};
use crate::meter::HARNESS_PREFIX;
use crate::provider::{
    is_provider_context_overflow, is_provider_context_rejection, ChatMessage, ContextCodecError,
    ImagePart, Provider, ToolCall, Usage,
};
use crate::session::{Session, TranscriptEvent};

/// Prefix of the user-facing compaction notice.
const COMPACTION_NOTICE_PREFIX: &str = "last-resort compaction:";

/// The narrow codec seam the working-context module encodes and decodes with.
///
/// Every [`Provider`] satisfies it through its `encode_context` and
/// `decode_context` methods, so wire-format logic stays at the provider
/// boundary while tests can supply a fake codec without streaming support.
pub trait ContextCodec {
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

/// Working-file bytes that differ from the harness's last known hash.
#[derive(Debug)]
pub struct ChangedWorkingFile {
    pub bytes: Vec<u8>,
    /// True when the harness had not yet recorded any working-file hash.
    pub initial_load: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditOutcome {
    Unchanged,
    Adopted,
    Rejected,
    /// Initial load failed to decode; the caller may recover from last-good.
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
    EditWon,
    Failed(String),
}

/// A planned compaction waiting for its injected summary result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionJob {
    old_history: Vec<ChatMessage>,
    plan: compaction::CompactionPlan,
    summary_input: String,
    generation_before: u64,
    file_hash_before: Option<u64>,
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
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CodecIdentity {
    provider: String,
    wire_format: WireFormat,
    model: String,
    base_url: String,
}

/// Bookkeeping that travels with the editable working-context files.
#[derive(Debug)]
pub struct WorkingContext {
    file_hash: Option<u64>,
    saved_len: usize,
    last_good_len: usize,
    edit_pending: bool,
    preserved_tail: Vec<ChatMessage>,
    rejection_retried: bool,
    codec_identity: Option<CodecIdentity>,
    conversation: Conversation,
    pending_notices: Vec<AgentEvent>,
    /// Authoritative token base from the last reported round usage plus the
    /// history length it covered. The anchor is stale once history is rewritten;
    /// only a reported usage round re-anchors it.
    usage_anchor: Option<(u64, usize)>,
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

impl WorkingContext {
    pub fn new(conversation: Conversation) -> Self {
        let saved_len = conversation.len();
        Self {
            file_hash: None,
            saved_len,
            last_good_len: 0,
            edit_pending: false,
            preserved_tail: Vec::new(),
            rejection_retried: false,
            codec_identity: None,
            conversation,
            pending_notices: Vec::new(),
            usage_anchor: None,
        }
    }

    /// Anchors the context estimate to the history this provider round covered.
    pub(crate) fn anchor_round_usage(&mut self, usage: &Usage) {
        let total = usage.input_tokens.saturating_add(usage.output_tokens);
        self.usage_anchor = Some((total, self.conversation.len()));
    }

    /// Estimates the context size of the next provider request.
    pub(crate) fn context_estimate(&self, system: &str) -> usize {
        context_estimate(self.conversation.messages(), system, self.usage_anchor)
    }

    pub fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    pub fn append_user_message(&mut self, content: impl Into<String>) {
        self.conversation.append_user_message(content);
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

    /// Replaces the conversation with a corrected copy of it, keeping the
    /// pending-edit bookkeeping and rewriting the context files.
    pub fn replace_history<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        codec: &C,
        messages: Vec<ChatMessage>,
    ) {
        self.conversation.replace_history(messages);
        self.usage_anchor = None;
        self.sync(session, codec);
    }

    /// Drains user-facing notices produced by working-context outcomes for the
    /// UI notice channel.
    pub fn take_notices(&mut self) -> Vec<AgentEvent> {
        std::mem::take(&mut self.pending_notices)
    }

    fn record_notice(&mut self, session: &Session, message: String) {
        self.push_notice(session, message, AgentEvent::Notice);
    }

    fn record_compaction_notice(&mut self, session: &Session, message: String) {
        self.push_notice(session, message, AgentEvent::CompactionNotice);
    }

    fn push_notice(&mut self, session: &Session, message: String, kind: fn(String) -> AgentEvent) {
        session.record_or_warn(&TranscriptEvent::notice(&message));
        self.pending_notices.push(kind(message));
    }

    /// Clears pending-edit recovery bookkeeping so the next sync can advance
    /// last-good from the current history (used after compaction).
    fn clear_edit_pending(&mut self) {
        self.edit_pending = false;
        self.preserved_tail.clear();
        self.rejection_retried = false;
    }

    fn mark_edit_adopted(&mut self, preserved_tail: Vec<ChatMessage>) {
        self.edit_pending = true;
        self.preserved_tail = preserved_tail;
        self.rejection_retried = false;
    }

    /// Records a completed provider call. Resets the rejection retry guard and
    /// promotes a pending edit to last-good. Returns true when a pending edit
    /// was promoted.
    pub fn accept_provider_result<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        codec: &C,
    ) -> bool {
        self.rejection_retried = false;
        if self.edit_pending {
            self.edit_pending = false;
            self.preserved_tail.clear();
            self.write_last_good(session, codec);
            true
        } else {
            false
        }
    }

    /// Re-serializes before any edit check can decode a stale-schema file.
    pub fn reserialize_if_codec_changed<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        codec: &C,
        provider_config: &ProviderConfig,
    ) -> bool {
        let identity = CodecIdentity {
            provider: codec.name().to_string(),
            wire_format: codec.wire_format(),
            model: provider_config.model.clone(),
            base_url: provider_config.base_url.clone(),
        };
        let stored = match self.codec_identity.clone() {
            Some(existing) => Some(existing),
            None => {
                let from_disk = read_codec_identity(&session.context_codec_path());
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
            session,
            codec,
            self.conversation.messages(),
            !self.edit_pending,
        );
        if outcome.working_hash.is_some() {
            self.codec_identity = Some(identity.clone());
            write_codec_identity(session, &identity);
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

    /// Writes the current history to the last-good snapshot without touching
    /// the live working-file hash/length bookkeeping.
    fn write_last_good<C: ContextCodec + ?Sized>(&mut self, session: &Session, codec: &C) {
        let history_len = self.conversation.len();
        if write_last_good_only(session, codec, self.conversation.messages()) {
            self.last_good_len = history_len;
        }
    }

    /// Unchanged files are never decoded.
    pub fn adopt_edit_if_changed<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        codec: &C,
        vision: bool,
    ) -> EditOutcome {
        let Some(ChangedWorkingFile {
            bytes,
            initial_load,
        }) = self.read_changed_file(session)
        else {
            return EditOutcome::Unchanged;
        };

        let decoded = codec
            .decode_context(&bytes)
            .map_err(|error| error.message().to_string());
        // Hoisted out of the decision core: the pure planner needs the
        // persisted baseline as an already-read value on initial load. The
        // trade-off: on a working file that fails to decode or validate, the
        // last-good file is now read anyway, so its "last-good context file
        // is invalid" warn can fire where the old code skipped it.
        let persisted_baseline = if initial_load {
            read_decodable_last_good(session, codec)
        } else {
            None
        };

        let plan = plan_edit_adoption(EditAdoptionInputs {
            decoded,
            initial_load,
            history: self.conversation.messages(),
            saved_len: self.saved_len,
            last_good_len: self.last_good_len,
            persisted_baseline: persisted_baseline.as_deref(),
            edit_pending: self.edit_pending,
            preserved_tail: &self.preserved_tail,
            vision,
        });

        match plan {
            EditAdoptionPlan::Adopt {
                prior,
                new_history,
                recovery_tail,
                loaded,
                rewritten_before,
            } => {
                if let Err(error) = write_archive(session, &prior, codec) {
                    let reason = format!("failed to archive prior context: {error}");
                    if initial_load {
                        return EditOutcome::Corrupted { reason };
                    }
                    self.reject_edit(session, codec, &reason);
                    return EditOutcome::Rejected;
                }
                self.conversation.replace_history(new_history);
                self.usage_anchor = None;
                self.mark_edit_adopted(recovery_tail);
                session.record_or_warn(&TranscriptEvent::context_edit_loaded(loaded));
                let notice =
                    format!("working context rewritten: {rewritten_before} -> {loaded} messages");
                self.record_notice(session, notice);
                self.sync(session, codec);
                EditOutcome::Adopted
            }
            EditAdoptionPlan::Reject { reason } => {
                self.reject_edit(session, codec, &reason);
                EditOutcome::Rejected
            }
            EditAdoptionPlan::Corrupt { reason } => EditOutcome::Corrupted { reason },
        }
    }

    /// Rewrites the working file so the rejected edit is not re-read.
    pub fn reject_edit<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        codec: &C,
        reason: &str,
    ) {
        self.conversation.append_system_note(format!(
            "{HARNESS_PREFIX} context edit rejected: {reason}; previous context kept"
        ));
        session.record_or_warn(&TranscriptEvent::context_edit_rejected(reason));
        self.usage_anchor = None;
        let notice = format!("working context rewrite refused: {reason}");
        self.record_notice(session, notice);
        self.sync(session, codec);
    }

    /// Reverts a pending model edit when the provider rejected the edited
    /// context and the single retry guard has not been consumed. Context
    /// overflow and unrelated bad requests never revert.
    pub fn revert_rejected_edit_if_needed<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        codec: &C,
        error_message: &str,
    ) -> bool {
        if is_provider_context_overflow(error_message)
            || !is_provider_context_rejection(error_message)
            || !self.edit_pending
            || self.rejection_retried
        {
            return false;
        }
        self.restore_last_good(
            session,
            codec,
            RestoreCause::ProviderRejectedEdit(error_message),
        )
    }

    /// Falls back to `reject_edit` when no usable last-good snapshot exists.
    pub fn recover_corrupted_working_file<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        codec: &C,
        reason: &str,
    ) {
        if !self.restore_last_good(session, codec, RestoreCause::CorruptedWorkingFile(reason)) {
            self.reject_edit(session, codec, reason);
        }
    }

    fn restore_last_good<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        codec: &C,
        cause: RestoreCause<'_>,
    ) -> bool {
        let baseline = match read_last_good_file(session) {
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
        let (note, tail, notice) = match cause {
            RestoreCause::ProviderRejectedEdit(reason) => {
                self.edit_pending = false;
                self.rejection_retried = true;
                session.record_or_warn(&TranscriptEvent::context_edit_reverted(reason));
                session.record_or_warn(&TranscriptEvent::context_restored(format!(
                    "provider rejected edited context: {reason}"
                )));
                (
                    format!(
                        "{HARNESS_PREFIX} context edit reverted: provider rejected edited context ({reason}); last-good context restored"
                    ),
                    std::mem::take(&mut self.preserved_tail),
                    format!(
                        "working context rewrite refused: provider rejected edited context ({reason}); last-good context restored"
                    ),
                )
            }
            RestoreCause::CorruptedWorkingFile(reason) => {
                let saved_len = self.saved_len.min(self.conversation.len());
                let tail = self.conversation.messages()[saved_len..].to_vec();
                self.clear_edit_pending();
                session.record_or_warn(&TranscriptEvent::context_restored(format!(
                    "corrupted working context: {reason}"
                )));
                (
                    format!(
                        "{HARNESS_PREFIX} working context corrupted: {reason}; last-good context restored"
                    ),
                    tail,
                    format!(
                        "working context rewrite refused: {reason}; last-good context restored"
                    ),
                )
            }
        };
        self.record_notice(session, notice);
        let mut restored = baseline;
        restored.extend(tail);
        restored.push(ChatMessage::text(crate::provider::Role::System, note));
        self.conversation.replace_history(restored);
        self.usage_anchor = None;
        self.sync(session, codec);
        true
    }

    /// Unchanged or unreadable files are a no-op.
    pub fn read_changed_file(&self, session: &Session) -> Option<ChangedWorkingFile> {
        let bytes = match std::fs::read(session.context_path()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                tracing::warn!(%error, "failed to read editable context file");
                return None;
            }
        };
        let hash = hash_bytes(&bytes);
        if self.file_hash == Some(hash) {
            return None;
        }
        Some(ChangedWorkingFile {
            bytes,
            initial_load: self.file_hash.is_none(),
        })
    }

    /// Last-good is not advanced while an unverified model edit is pending.
    pub fn sync<C: ContextCodec + ?Sized>(&mut self, session: &Session, codec: &C) {
        let outcome = write_context_files(
            session,
            codec,
            self.conversation.messages(),
            !self.edit_pending,
        );
        self.apply_write_outcome(outcome);
    }

    /// An already-waiting model edit wins before any summary call.
    pub fn begin_compaction(&self, session: &Session) -> CompactionBegin {
        let file_hash_before = working_file_hash(session);
        if file_hash_before != self.file_hash {
            // A model edit is already waiting in the working file; let the
            // next loop iteration adopt it instead of compacting over it.
            return CompactionBegin::EditWon;
        }
        let plan = match compaction::plan_compaction(
            self.conversation.messages(),
            COMPACTION_KEEP_RECENT_TOKENS,
        ) {
            Some(plan) => plan,
            None => return CompactionBegin::Failed("no safe compaction cut point".to_string()),
        };
        let old_history = self.conversation.snapshot();
        let summary_input = compaction::summary_input(&old_history[..plan.cut_index]);
        CompactionBegin::Ready(CompactionJob {
            old_history,
            plan,
            summary_input,
            generation_before: self.conversation.generation(),
            file_hash_before,
        })
    }

    /// See `docs/architecture.md` for the compaction ownership contract.
    pub fn finish_compaction<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        codec: &C,
        job: CompactionJob,
        summary: CompactionSummary,
    ) -> CompactionOutcome {
        self.finish_compaction_with(session, codec, job, summary, |_| {})
    }

    fn finish_compaction_with<C: ContextCodec + ?Sized, F: FnOnce(&Session)>(
        &mut self,
        session: &Session,
        codec: &C,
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

        // A concurrent model edit to the working file (or any in-memory
        // history mutation) wins over the automatic summary.
        if self.edit_won(session, &job) {
            return CompactionOutcome::EditWon { usage };
        }

        let mut new_history = Vec::with_capacity(1 + job.old_history.len() - job.plan.cut_index);
        new_history.push(compaction::format_summary_message(&summary.text));
        new_history.extend_from_slice(&job.old_history[job.plan.cut_index..]);

        let old_tokens = estimate_messages_tokens(&job.old_history);
        let new_tokens = estimate_messages_tokens(&new_history);
        if new_tokens >= old_tokens {
            return CompactionOutcome::Failed {
                reason: format!(
                    "compaction did not shrink context ({new_tokens} >= {old_tokens} tokens)"
                ),
                usage,
            };
        }

        let archive_path = match write_archive(session, &job.old_history, codec) {
            Ok(path) => path,
            Err(error) => {
                return CompactionOutcome::Failed {
                    reason: format!("failed to archive original context: {error}"),
                    usage,
                };
            }
        };
        after_archive(session);
        if self.edit_won(session, &job) {
            let _ = remove_archive(&archive_path);
            return CompactionOutcome::EditWon { usage };
        }

        let old_len = job.old_history.len();
        let new_len = new_history.len();
        self.conversation.replace_history(new_history);
        self.usage_anchor = None;
        self.clear_edit_pending();
        let reported = usage.unwrap_or_default();
        session.record_or_warn(&TranscriptEvent::context_compacted(
            archive_path.display().to_string(),
            reported.input_tokens,
            reported.output_tokens,
            reported.cached_tokens,
        ));
        let notice = format!("{COMPACTION_NOTICE_PREFIX} {old_len} -> {new_len} messages");
        self.record_compaction_notice(session, notice);
        self.sync(session, codec);
        CompactionOutcome::Compacted { usage }
    }

    fn edit_won(&self, session: &Session, job: &CompactionJob) -> bool {
        working_file_hash(session) != job.file_hash_before
            || self.conversation.generation() != job.generation_before
    }
}

/// Inputs for [`plan_edit_adoption`]: the decoded candidate (or a decode
/// failure), the load/routing flags, and the already-read baseline and
/// pending-tail state. No `Session`, codec, or disk — the planner is pure.
#[derive(Debug)]
struct EditAdoptionInputs<'a> {
    decoded: Result<Vec<ChatMessage>, String>,
    initial_load: bool,
    history: &'a [ChatMessage],
    saved_len: usize,
    last_good_len: usize,
    persisted_baseline: Option<&'a [ChatMessage]>,
    edit_pending: bool,
    preserved_tail: &'a [ChatMessage],
    vision: bool,
}

/// Pure decision for one working-file edit adoption. Validation *effects*
/// (archive, notices, sync) stay in the IO wrapper; only routing decisions
/// live here.
#[derive(Debug)]
enum EditAdoptionPlan {
    Adopt {
        prior: Vec<ChatMessage>,
        new_history: Vec<ChatMessage>,
        recovery_tail: Vec<ChatMessage>,
        loaded: usize,
        rewritten_before: usize,
    },
    Reject {
        reason: String,
    },
    Corrupt {
        reason: String,
    },
}

fn plan_edit_adoption(inputs: EditAdoptionInputs) -> EditAdoptionPlan {
    let EditAdoptionInputs {
        decoded,
        initial_load,
        history,
        saved_len,
        last_good_len,
        persisted_baseline,
        edit_pending,
        preserved_tail,
        vision,
    } = inputs;

    let messages = match decoded {
        Ok(messages) => messages,
        Err(reason) => {
            return if initial_load {
                EditAdoptionPlan::Corrupt { reason }
            } else {
                EditAdoptionPlan::Reject { reason }
            };
        }
    };

    let validator = EditValidator::new(vision);
    if let Err(violation) = validator.validate_decoded(&messages) {
        return if initial_load && violation.corrupts_initial_load() {
            EditAdoptionPlan::Corrupt {
                reason: violation.reason().to_string(),
            }
        } else {
            EditAdoptionPlan::Reject {
                reason: violation.reason().to_string(),
            }
        };
    }

    let loaded = messages.len();
    let history_len = history.len();
    let saved_len = saved_len.min(history_len);
    let tail: Vec<ChatMessage> = history[saved_len..].to_vec();
    let mut candidate = messages.clone();
    candidate.extend(tail.iter().cloned());

    // On initial load the fresh in-memory conversation lacks the persisted
    // user turns; compare against last-good plus the current-turn tail instead.
    // Notice counts use the persisted prior working-context length (last-good
    // when available on initial load, otherwise the in-memory fallback;
    // saved_len mid-session), excluding the current-turn tail.
    let rewritten_before = if initial_load {
        persisted_baseline
            .map(<[ChatMessage]>::len)
            .unwrap_or(history_len)
    } else {
        saved_len
    };
    let prior = match persisted_baseline {
        Some(baseline) => {
            let mut prior = baseline.to_vec();
            prior.extend(tail.iter().cloned());
            prior
        }
        None => history.to_vec(),
    };

    if let Err(violation) = validator.validate_provenance(&prior, &candidate) {
        return if initial_load {
            EditAdoptionPlan::Corrupt {
                reason: violation.reason().to_string(),
            }
        } else {
            EditAdoptionPlan::Reject {
                reason: violation.reason().to_string(),
            }
        };
    }

    let recovery_tail = if edit_pending {
        let mut combined = preserved_tail.to_vec();
        combined.extend(tail.iter().cloned());
        combined
    } else if initial_load {
        tail.clone()
    } else {
        let last_good_len = last_good_len.min(history_len);
        history[last_good_len..].to_vec()
    };

    let mut new_history = messages;
    new_history.extend(tail);
    new_history.push(ChatMessage::text(
        crate::provider::Role::System,
        format!("{HARNESS_PREFIX} context edit loaded ({loaded} messages); edited context adopted"),
    ));

    EditAdoptionPlan::Adopt {
        prior,
        new_history,
        recovery_tail,
        loaded,
        rewritten_before,
    }
}

fn working_file_hash(session: &Session) -> Option<u64> {
    std::fs::read(session.context_path())
        .ok()
        .map(|bytes| hash_bytes(&bytes))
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
    let bytes = encode_context_bytes(codec, history);
    atomic_write(&path, &bytes)?;
    Ok(path)
}

fn remove_archive(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

pub(crate) fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

/// Writes `bytes` to `path` via a sibling temp file and atomic rename.
pub(crate) fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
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

/// Writes the working file and, when requested, the last-good snapshot from
/// one encoding. A working-file failure skips last-good so the snapshots never
/// advance independently.
fn write_context_files<C: ContextCodec + ?Sized>(
    session: &Session,
    codec: &C,
    history: &[ChatMessage],
    advance_last_good: bool,
) -> ContextWriteOutcome {
    let bytes = encode_context_bytes(codec, history);
    let history_len = history.len();
    let working_hash = match atomic_write(&session.context_path(), &bytes) {
        Ok(()) => Some(hash_bytes(&bytes)),
        Err(error) => {
            tracing::warn!(%error, "failed to write editable context file");
            return ContextWriteOutcome {
                working_hash: None,
                history_len,
                advanced_last_good: false,
            };
        }
    };
    let advanced_last_good = advance_last_good && write_last_good_bytes(session, &bytes);
    ContextWriteOutcome {
        working_hash,
        history_len,
        advanced_last_good,
    }
}

fn write_last_good_only<C: ContextCodec + ?Sized>(
    session: &Session,
    codec: &C,
    history: &[ChatMessage],
) -> bool {
    let bytes = encode_context_bytes(codec, history);
    write_last_good_bytes(session, &bytes)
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
