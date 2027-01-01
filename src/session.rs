//! Session directory and JSONL transcript.
//!
//! Each run gets its own directory under the XDG state dir
//! (`$XDG_STATE_HOME/brokk/sessions/<uuid-v7>/`, defaulting to
//! `~/.local/state/...`). [`SessionLayout`] separates harness-private state
//! from the sandbox-visible roots the sandbox consumes:
//!
//! - `output/<n>.log` — captured command output, read-only in the sandbox
//! - `attachments/` — stored attachments, read-only in the sandbox
//! - `mcp/` — MCP binary artifacts, read-only in the sandbox
//! - `tmp/` — host side of the sandbox's shared `/tmp` scratch mount
//! - `brokk.sock` — escape-hatch socket, exposed without a writable parent
//! - `transcript.jsonl` — append-only, one self-describing JSON line per event
//! - `context.json` — harness-owned working-context file (not the audit log)
//! - `context.last-good.json` — recovery copy of the last accepted context
//! - `context.codec.json` — sidecar metadata naming the codec that wrote it
//! - `context.maintenance.json` — persisted post-pass maintenance/backoff state
//! - `context.archive-<id>.json` — archived context snapshots (pre-trim and pre-compaction history)
//! - `skills.json` — skill identities already activated in this session
//! - `session.json` — schema-versioned session metadata (workspace, config
//!   snapshot, parent/child linkage); observability, never the source of truth
//!
//! Everything outside the declared artifact roots, scratch, and socket is
//! masked from the sandbox; it is never mounted writable.
//!
//! Every transcript line carries the `turn` it belongs to, so "what happened on
//! turn N" is a filter rather than an inference over interleaved events.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::estimator::TokenDelta;

pub const SKILL_ACTIVATIONS_FILE: &str = "skills.json";

/// Sidecar metadata file written beside the transcript.
pub const SESSION_META_FILE: &str = "session.json";

/// Current [`SessionMeta`] schema version.
pub const SESSION_SCHEMA_VERSION: u32 = 1;

/// Basename of the directory bound at the sandbox's `/tmp`.
pub const TMP_DIR_NAME: &str = "tmp";

pub const CONTEXT_FILE: &str = "context.json";

pub const CONTEXT_LAST_GOOD_FILE: &str = "context.last-good.json";

pub const CONTEXT_CODEC_FILE: &str = "context.codec.json";

pub const CONTEXT_MAINTENANCE_FILE: &str = "context.maintenance.json";

/// Per-session set of skill identities whose full activation body has been
/// delivered.
///
/// Clones share the same set, so the TUI's slash path and the session's ctl
/// handler see one activation state. The set is persisted in the session
/// directory and reloaded by [`Session::open`], so reopening an existing
/// session keeps its activations. Every new [`Session`] starts empty, and a
/// subagent's separate session can never mark a skill active in the main
/// session (or in another subagent).
#[derive(Debug, Clone, Default)]
pub struct SkillActivations {
    active: Arc<Mutex<BTreeSet<String>>>,
    path: Option<PathBuf>,
}

impl SkillActivations {
    /// Loads an existing activation set, or an empty one when the file is
    /// missing or malformed.
    fn load(path: PathBuf) -> Self {
        let active = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Vec<String>>(&bytes) {
                Ok(keys) => keys.into_iter().collect(),
                Err(error) => {
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "malformed skill activation state; starting empty"
                    );
                    BTreeSet::new()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "cannot read skill activation state; starting empty"
                );
                BTreeSet::new()
            }
        };
        Self {
            active: Arc::new(Mutex::new(active)),
            path: Some(path),
        }
    }

    /// Marks `key` active. Returns `true` when it was not already active.
    ///
    /// Persistence is best-effort: a write failure is logged and never fails
    /// the activation.
    pub fn activate(&self, key: &str) -> bool {
        let snapshot = {
            let mut active = self
                .active
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !active.insert(key.to_string()) {
                return false;
            }
            self.path
                .as_ref()
                .and_then(|_| serde_json::to_vec(&*active).ok())
        };
        if let (Some(path), Some(bytes)) = (&self.path, snapshot) {
            if let Err(error) = std::fs::write(path, bytes) {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "cannot persist skill activation state"
                );
            }
        }
        true
    }

    /// Whether `key` has already been activated in this session.
    pub fn is_active(&self, key: &str) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(key)
    }
}

/// Schema-versioned metadata describing one session, stored in
/// `<session>/session.json`.
///
/// The snapshot is observability, not the source of truth: a missing or
/// malformed file never prevents a session from opening or running. The
/// embedded [`Config`] holds no secrets (provider keys are referenced only by
/// environment-variable name via `api_key_env`), so the snapshot is safe to
/// keep beside the transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub schema_version: u32,
    pub brokk_version: String,
    pub session_id: String,
    pub created_at: String,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub parent_session_dir: Option<String>,
    #[serde(default)]
    pub config: Option<crate::config::Config>,
}

impl SessionMeta {
    fn initial(id: Uuid, created_at: &str) -> Self {
        Self {
            schema_version: SESSION_SCHEMA_VERSION,
            brokk_version: env!("CARGO_PKG_VERSION").to_string(),
            session_id: id.to_string(),
            created_at: created_at.to_string(),
            workspace: None,
            parent_session_id: None,
            parent_session_dir: None,
            config: None,
        }
    }
}

/// Layout of one session's harness-private state and sandbox-visible roots.
///
/// Owned here so sandbox construction consumes the same layout as the session
/// path API: the private root holds the transcript, working context, skills and
/// metadata, while only the artifact roots, shared scratch, and control socket
/// are exposed to the sandbox. `scratch` may be another session's directory so
/// subagents share `/tmp` handoff with their parent while keeping their own
/// private state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLayout {
    dir: PathBuf,
    scratch: PathBuf,
}

impl SessionLayout {
    /// Layout for a session root, with `tmp/` as its own shared scratch.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        let scratch = dir.join(TMP_DIR_NAME);
        Self { dir, scratch }
    }

    /// Overrides the host directory bound at the sandbox's shared `/tmp`.
    pub fn with_scratch(mut self, scratch: impl Into<PathBuf>) -> Self {
        self.scratch = scratch.into();
        self
    }

    /// Harness-private session root; masked read-only in the sandbox.
    pub fn private_dir(&self) -> &Path {
        &self.dir
    }

    /// Host directory bound writable at the sandbox's shared `/tmp`.
    pub fn scratch(&self) -> &Path {
        &self.scratch
    }

    /// Captured tool output root, exposed read-only in the sandbox.
    pub fn output_dir(&self) -> PathBuf {
        self.dir.join("output")
    }

    /// Attachment root, exposed read-only in the sandbox.
    pub fn attachments_dir(&self) -> PathBuf {
        self.dir.join("attachments")
    }

    /// MCP binary-artifact root, exposed read-only in the sandbox.
    pub fn mcp_dir(&self) -> PathBuf {
        self.dir.join("mcp")
    }

    /// Sandbox-visible read-only artifact roots at their documented paths.
    pub fn artifact_dirs(&self) -> Vec<PathBuf> {
        vec![self.output_dir(), self.attachments_dir(), self.mcp_dir()]
    }

    pub fn transcript_path(&self) -> PathBuf {
        self.dir.join("transcript.jsonl")
    }

    pub fn socket_path(&self) -> PathBuf {
        self.dir.join("brokk.sock")
    }

    pub fn context_path(&self) -> PathBuf {
        self.dir.join(CONTEXT_FILE)
    }

    pub fn context_last_good_path(&self) -> PathBuf {
        self.dir.join(CONTEXT_LAST_GOOD_FILE)
    }

    pub fn context_codec_path(&self) -> PathBuf {
        self.dir.join(CONTEXT_CODEC_FILE)
    }

    pub fn context_maintenance_path(&self) -> PathBuf {
        self.dir.join(CONTEXT_MAINTENANCE_FILE)
    }

    pub fn context_archive_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("context.archive-{id}.json"))
    }

    pub fn skills_path(&self) -> PathBuf {
        self.dir.join(SKILL_ACTIVATIONS_FILE)
    }

    pub fn meta_path(&self) -> PathBuf {
        self.dir.join(SESSION_META_FILE)
    }
}

/// A single Brokk run: a time-ordered id plus its state directory.
///
/// Cheap to clone; transcripts are appended with `O_APPEND` per record, so
/// clones (or `Arc<Session>`) can record concurrently without coordination.
/// Skill activation state is shared by clones and scoped to the session.
#[derive(Debug, Clone)]
pub struct Session {
    id: Uuid,
    layout: SessionLayout,
    /// Creation timestamp carried into metadata defaults. Legacy session
    /// directories without `session.json` have an empty value.
    created_at: String,
    skill_activations: SkillActivations,
    turns: Arc<TurnTracker>,
}

/// Turn indices for one session's transcript, shared by every clone.
///
/// The index advances once per provider round trip, so a prompt and each tool
/// round it triggers are their own groups and the transcript stays groupable
/// without reconstructing round boundaries from timestamps.
#[derive(Debug, Default)]
struct TurnTracker {
    next: AtomicU64,
}

impl TurnTracker {
    /// The index of the turn currently open: the last one started, or `0`
    /// before the first, which is also what a pre-grouping line reads back as.
    fn current(&self) -> u64 {
        self.next.load(Ordering::Relaxed).saturating_sub(1)
    }

    /// The index for the first event of a turn started here.
    fn start(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }
}

impl Session {
    pub fn create() -> Result<Self> {
        Self::create_in(&sessions_root())
    }

    /// The session lives at `<root>/<uuid-v7>/`; `output/` and `tmp/` are
    /// created eagerly along with the initial metadata sidecar.
    pub fn create_in(root: &Path) -> Result<Self> {
        let id = Uuid::now_v7();
        let layout = SessionLayout::new(root.join(id.to_string()));
        std::fs::create_dir_all(layout.output_dir())?;
        std::fs::create_dir_all(layout.scratch())?;
        let created_at = now();
        let skill_activations = SkillActivations::load(layout.skills_path());
        let session = Self {
            id,
            layout,
            created_at: created_at.clone(),
            skill_activations,
            turns: Arc::new(TurnTracker::default()),
        };
        session.write_meta(&SessionMeta::initial(id, &created_at))?;
        Ok(session)
    }

    /// Session id (UUID v7, time ordered).
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Session directory.
    pub fn dir(&self) -> &Path {
        self.layout.private_dir()
    }

    /// The session's layout: private state, scratch, artifacts, and socket.
    pub fn layout(&self) -> &SessionLayout {
        &self.layout
    }

    /// Layout sharing `scratch` (the parent session's scratch for subagents).
    pub fn layout_with_scratch(&self, scratch: &Path) -> SessionLayout {
        self.layout.clone().with_scratch(scratch)
    }

    pub fn output_dir(&self) -> PathBuf {
        self.layout.output_dir()
    }

    /// Host directory bound at the sandbox's shared `/tmp`.
    pub fn tmp_dir(&self) -> PathBuf {
        self.layout.scratch().to_path_buf()
    }

    /// Path of the append-only JSONL transcript.
    pub fn transcript_path(&self) -> PathBuf {
        self.layout.transcript_path()
    }

    /// Path reserved for the escape-hatch socket.
    pub fn socket_path(&self) -> PathBuf {
        self.layout.socket_path()
    }

    /// Path of the harness-owned working-context file, inside the session
    /// directory and separate from the append-only audit transcript.
    pub fn context_path(&self) -> PathBuf {
        self.layout.context_path()
    }

    pub fn context_last_good_path(&self) -> PathBuf {
        self.layout.context_last_good_path()
    }

    /// Path of the sidecar metadata naming the codec that wrote the working
    /// context (kept outside the context file's message envelope).
    pub fn context_codec_path(&self) -> PathBuf {
        self.layout.context_codec_path()
    }

    /// Path of the sidecar persisting post-pass maintenance/backoff state.
    pub fn context_maintenance_path(&self) -> PathBuf {
        self.layout.context_maintenance_path()
    }

    /// Path of an archived working-context snapshot keyed by `id`.
    pub fn context_archive_path(&self, id: &str) -> PathBuf {
        self.layout.context_archive_path(id)
    }

    /// Path of the session metadata sidecar (`<dir>/session.json`).
    pub fn meta_path(&self) -> PathBuf {
        self.layout.meta_path()
    }

    /// Reads this session's metadata. Returns `Ok(None)` when the sidecar is
    /// missing (e.g. a legacy session directory) and an error when it exists
    /// but cannot be read or parsed.
    pub fn read_meta(&self) -> Result<Option<SessionMeta>> {
        Self::read_meta_in(self.layout.private_dir())
    }

    /// Reads metadata from an arbitrary session directory. Returns `Ok(None)`
    /// when `session.json` is missing and an error when it is malformed; callers
    /// that only need best-effort observability can warn and treat an error as
    /// absent.
    pub fn read_meta_in(dir: &Path) -> Result<Option<SessionMeta>> {
        let path = dir.join(SESSION_META_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let meta = serde_json::from_slice(&bytes).map_err(|source| {
            Error::other(format!(
                "invalid session metadata at {}: {source}",
                path.display()
            ))
        })?;
        Ok(Some(meta))
    }

    /// Atomically writes `meta` to `<dir>/session.json`.
    pub fn write_meta(&self, meta: &SessionMeta) -> Result<()> {
        let mut bytes = serde_json::to_vec_pretty(meta).map_err(|source| {
            Error::other(format!("failed to serialize session metadata: {source}"))
        })?;
        bytes.push(b'\n');
        atomic_write(&self.meta_path(), &bytes)?;
        Ok(())
    }

    /// Reads the existing sidecar (or builds initial metadata for a legacy
    /// directory), applies `f`, and writes it back atomically.
    pub fn update_meta(&self, f: impl FnOnce(&mut SessionMeta)) -> Result<()> {
        let mut meta = match self.read_meta()? {
            Some(meta) => meta,
            None => SessionMeta::initial(self.id, &self.created_at),
        };
        f(&mut meta);
        self.write_meta(&meta)
    }

    /// The session's activation set, shared with every clone.
    pub fn skill_activations(&self) -> &SkillActivations {
        &self.skill_activations
    }

    /// The turn index an event recorded outside a driven turn belongs to.
    pub fn current_turn(&self) -> u64 {
        self.turns.current()
    }

    /// Starts a new turn and returns its index.
    ///
    /// Called once per provider round trip, so the index is monotonic across
    /// the session's transcript and every later event can be grouped by it.
    pub fn begin_turn(&self) -> u64 {
        self.turns.start()
    }

    /// Opens an existing session directory.
    pub fn open(dir: &Path) -> Result<Self> {
        if !dir.is_dir() {
            return Err(Error::other(format!(
                "session directory does not exist: {}",
                dir.display()
            )));
        }
        let name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| Error::other(format!("invalid session directory: {}", dir.display())))?;
        let id = Uuid::parse_str(name).map_err(|source| {
            Error::other(format!(
                "session directory name is not a UUID ({}): {source}",
                dir.display()
            ))
        })?;
        let layout = SessionLayout::new(dir);
        let skill_activations = SkillActivations::load(layout.skills_path());
        let meta = match Self::read_meta_in(dir) {
            Ok(meta) => meta,
            Err(error) => {
                tracing::warn!(
                    path = %dir.join(SESSION_META_FILE).display(),
                    %error,
                    "ignoring malformed session metadata on open"
                );
                None
            }
        };
        let created_at = meta.map(|meta| meta.created_at).unwrap_or_default();
        let next_turn = resume_next_turn(&layout.transcript_path());
        Ok(Self {
            id,
            layout,
            created_at,
            skill_activations,
            turns: Arc::new(TurnTracker {
                next: AtomicU64::new(next_turn),
            }),
        })
    }

    /// Appends exactly one JSON line describing `event`, stamped with the
    /// session's active turn index.
    ///
    /// The file is opened with `create` + `append`, so existing lines are never
    /// rewritten, even when several clones record concurrently.
    ///
    /// This is intentionally a tiny synchronous write: it appends one line to a
    /// local file, the agent already runs it off the render path, and converting
    /// it to `spawn_blocking` would add ordering/lifetime complexity for no real
    /// latency win.
    pub fn record(&self, event: &TranscriptEvent) -> Result<()> {
        let mut event = event.clone();
        event.stamp_turn(self.turns.current());
        let mut line = serde_json::to_string(&event).map_err(|source| {
            Error::other(format!("failed to serialize transcript event: {source}"))
        })?;
        line.push('\n');

        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.transcript_path())?;
        file.write_all(line.as_bytes())?;
        Ok(())
    }

    /// Records one transcript event without aborting the turn on failure.
    ///
    /// The transcript is observability rather than the source of truth: a full
    /// disk or removed session dir must not turn a working answer into an error.
    pub(crate) fn record_or_warn(&self, event: &TranscriptEvent) {
        if let Err(error) = self.record(event) {
            tracing::warn!(%error, "failed to record transcript event");
        }
    }
}

/// One tool call requested by the model on an assistant message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptToolCall {
    pub call_id: String,
    pub name: String,
    pub arguments: String,
}

/// Provider-reported token usage for one round trip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_tokens: Option<u64>,
}

/// One self-describing transcript line, tagged with `"type"`.
///
/// Every variant carries `turn`, the index of the turn it belongs to, stamped
/// by [`Session::record`], so the events of one turn are a filter over the file
/// rather than an inference from interleaving. Lines written before grouping
/// existed omit the field and read back as turn `0`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscriptEvent {
    UserMessage {
        ts: String,
        #[serde(default)]
        turn: u64,
        content: String,
    },
    AssistantMessage {
        ts: String,
        #[serde(default)]
        turn: u64,
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<TranscriptToolCall>,
    },
    /// One actual provider request and its outcome.
    Round {
        ts: String,
        #[serde(default)]
        turn: u64,
        model: String,
        provider: String,
        wire_format: crate::config::WireFormat,
        message_count: u64,
        tool_count: u64,
        context_estimate: u64,
        #[serde(default)]
        usage: Option<TranscriptUsage>,
        retry_attempt: u32,
        /// `"completed"`, `"interrupted"`, or `"failed"`.
        outcome: String,
        duration_ms: u64,
    },
    /// A `bash` tool call issued by the model.
    ToolCall {
        ts: String,
        #[serde(default)]
        turn: u64,
        call_id: String,
        command: String,
        #[serde(default)]
        description: String,
        timeout_secs: u64,
    },
    ToolResult {
        ts: String,
        #[serde(default)]
        turn: u64,
        call_id: String,
        exit_code: Option<i32>,
        output: String,
        inline: bool,
        path: Option<String>,
        bytes: u64,
        lines: u64,
        truncated: bool,
        #[serde(default)]
        elapsed_secs: f64,
    },
    /// A skill invocation (`/name` or `brokk ctl skill`).
    ///
    /// Recorded for every activation, including a deduplicated one; `bytes`
    /// counts the text actually delivered. `--force` re-renders the canonical
    /// payload instead of the short already-active note.
    SkillInvoked {
        ts: String,
        #[serde(default)]
        turn: u64,
        name: String,
        path: String,
        source: String,
        /// Bytes actually delivered: the canonical payload or the short
        /// already-active note.
        bytes: u64,
    },
    /// An image attachment sent with a user message. Bytes are never embedded;
    /// `path` points at the stored copy in the session temp dir.
    Attachment {
        ts: String,
        #[serde(default)]
        turn: u64,
        id: String,
        mime: String,
        bytes: u64,
        width: u32,
        height: u32,
        path: String,
        origin: String,
    },
    /// A non-fatal harness/provider error.
    Error {
        ts: String,
        #[serde(default)]
        turn: u64,
        message: String,
    },
    /// A non-fatal notice shown to the user.
    Notice {
        ts: String,
        #[serde(default)]
        turn: u64,
        message: String,
    },
    /// Legacy audit record (no longer emitted): a valid model edit to the
    /// working context was loaded after the pre-adoption history was archived
    /// under `context.archive-<id>.json`. Kept so older transcripts still parse.
    ContextEditLoaded {
        ts: String,
        #[serde(default)]
        turn: u64,
        messages: u64,
    },
    /// Legacy audit record (no longer emitted): a model edit to the working
    /// context was rejected; the previous context was kept and the working file
    /// rewritten. Kept so older transcripts still parse.
    ContextEditRejected {
        ts: String,
        #[serde(default)]
        turn: u64,
        reason: String,
    },
    /// Legacy audit record (no longer emitted): the provider rejected an
    /// adopted context edit; the runtime reverted to the last-good snapshot and
    /// retried once. Kept so older transcripts still parse.
    ContextEditReverted {
        ts: String,
        #[serde(default)]
        turn: u64,
        reason: String,
    },
    /// The runtime restored or reset the working context after a corrupted
    /// working file failed to load or validate.
    ContextRestored {
        ts: String,
        #[serde(default)]
        turn: u64,
        reason: String,
    },
    /// The runtime compacted old context into a summary, archiving the original
    /// conversation before replacing the summarized prefix. Includes the
    /// before/after/saved token estimates and the summary call's
    /// provider-reported usage.
    ContextCompacted {
        ts: String,
        #[serde(default)]
        turn: u64,
        archive: String,
        #[serde(default)]
        before_tokens: u64,
        #[serde(default)]
        after_tokens: u64,
        #[serde(default)]
        saved_tokens: u64,
        summary_input_tokens: u64,
        summary_output_tokens: u64,
        #[serde(default)]
        summary_cached_tokens: Option<u64>,
    },
    /// The runtime deterministically trimmed old working context, archiving the
    /// pre-trim history before adopting stubs and bounded excerpts.
    ContextTrimmed {
        ts: String,
        #[serde(default)]
        turn: u64,
        archive: String,
        before_tokens: u64,
        after_tokens: u64,
        saved_tokens: u64,
    },
    /// Automatic context maintenance was skipped because a previous pass saved
    /// too little and the context has not yet grown enough to retry.
    ContextMaintenanceSkipped {
        ts: String,
        #[serde(default)]
        turn: u64,
        reason: String,
        before_tokens: u64,
        after_tokens: u64,
        saved_tokens: u64,
    },
    /// A context-maintenance pass failed or was not adopted; the previous
    /// context was kept and maintenance backs off.
    ContextMaintenanceFailed {
        ts: String,
        #[serde(default)]
        turn: u64,
        reason: String,
        before_tokens: u64,
        after_tokens: u64,
        saved_tokens: u64,
    },
}

impl TranscriptEvent {
    /// Tags this event with the turn index it belongs to.
    ///
    /// Producers build events without an index (a `BashOutcome` result, a TUI
    /// notice), so [`Session::record`] tags the session's active one instead of
    /// threading it through every call site. The or-pattern keeps this total: a
    /// variant without a `turn` field fails to compile. The builders pass `0`
    /// because this always overwrites it.
    fn stamp_turn(&mut self, turn: u64) {
        let slot = match self {
            Self::UserMessage { turn, .. }
            | Self::AssistantMessage { turn, .. }
            | Self::Round { turn, .. }
            | Self::ToolCall { turn, .. }
            | Self::ToolResult { turn, .. }
            | Self::SkillInvoked { turn, .. }
            | Self::Attachment { turn, .. }
            | Self::Error { turn, .. }
            | Self::Notice { turn, .. }
            | Self::ContextEditLoaded { turn, .. }
            | Self::ContextEditRejected { turn, .. }
            | Self::ContextEditReverted { turn, .. }
            | Self::ContextRestored { turn, .. }
            | Self::ContextCompacted { turn, .. }
            | Self::ContextTrimmed { turn, .. }
            | Self::ContextMaintenanceSkipped { turn, .. }
            | Self::ContextMaintenanceFailed { turn, .. } => turn,
        };
        *slot = turn;
    }

    pub fn user_message(content: impl Into<String>) -> Self {
        Self::UserMessage {
            ts: now(),
            turn: 0,
            content: content.into(),
        }
    }

    pub fn assistant_message(content: impl Into<String>) -> Self {
        Self::AssistantMessage {
            ts: now(),
            turn: 0,
            content: content.into(),
            tool_calls: Vec::new(),
        }
    }

    pub fn assistant_message_with_calls(
        content: impl Into<String>,
        tool_calls: Vec<TranscriptToolCall>,
    ) -> Self {
        Self::AssistantMessage {
            ts: now(),
            turn: 0,
            content: content.into(),
            tool_calls,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn round(
        model: impl Into<String>,
        provider: impl Into<String>,
        wire_format: crate::config::WireFormat,
        message_count: u64,
        tool_count: u64,
        context_estimate: u64,
        usage: Option<TranscriptUsage>,
        retry_attempt: u32,
        outcome: impl Into<String>,
        duration_ms: u64,
    ) -> Self {
        Self::Round {
            ts: now(),
            turn: 0,
            model: model.into(),
            provider: provider.into(),
            wire_format,
            message_count,
            tool_count,
            context_estimate,
            usage,
            retry_attempt,
            outcome: outcome.into(),
            duration_ms,
        }
    }

    pub fn tool_call(
        call_id: impl Into<String>,
        command: impl Into<String>,
        description: impl Into<String>,
        timeout_secs: u64,
    ) -> Self {
        Self::ToolCall {
            ts: now(),
            turn: 0,
            call_id: call_id.into(),
            command: command.into(),
            description: description.into(),
            timeout_secs,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tool_result(
        call_id: impl Into<String>,
        exit_code: Option<i32>,
        output: impl Into<String>,
        inline: bool,
        path: Option<String>,
        bytes: u64,
        lines: u64,
        truncated: bool,
        elapsed_secs: f64,
    ) -> Self {
        Self::ToolResult {
            ts: now(),
            turn: 0,
            call_id: call_id.into(),
            exit_code,
            output: output.into(),
            inline,
            path,
            bytes,
            lines,
            truncated,
            elapsed_secs,
        }
    }

    pub fn skill_invoked(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        bytes: u64,
    ) -> Self {
        Self::SkillInvoked {
            ts: now(),
            turn: 0,
            name: name.into(),
            path: path.into(),
            source: source.into(),
            bytes,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn attachment(
        id: impl Into<String>,
        mime: impl Into<String>,
        bytes: u64,
        width: u32,
        height: u32,
        path: impl Into<String>,
        origin: impl Into<String>,
    ) -> Self {
        Self::Attachment {
            ts: now(),
            turn: 0,
            id: id.into(),
            mime: mime.into(),
            bytes,
            width,
            height,
            path: path.into(),
            origin: origin.into(),
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self::Error {
            ts: now(),
            turn: 0,
            message: message.into(),
        }
    }

    pub fn notice(message: impl Into<String>) -> Self {
        Self::Notice {
            ts: now(),
            turn: 0,
            message: message.into(),
        }
    }

    pub fn context_edit_loaded(messages: usize) -> Self {
        Self::ContextEditLoaded {
            ts: now(),
            turn: 0,
            messages: messages as u64,
        }
    }

    pub fn context_edit_rejected(reason: impl Into<String>) -> Self {
        Self::ContextEditRejected {
            ts: now(),
            turn: 0,
            reason: reason.into(),
        }
    }

    pub fn context_edit_reverted(reason: impl Into<String>) -> Self {
        Self::ContextEditReverted {
            ts: now(),
            turn: 0,
            reason: reason.into(),
        }
    }

    pub fn context_restored(reason: impl Into<String>) -> Self {
        Self::ContextRestored {
            ts: now(),
            turn: 0,
            reason: reason.into(),
        }
    }

    pub fn context_compacted(
        archive: impl Into<String>,
        delta: TokenDelta,
        summary_input_tokens: u64,
        summary_output_tokens: u64,
        summary_cached_tokens: Option<u64>,
    ) -> Self {
        Self::ContextCompacted {
            ts: now(),
            turn: 0,
            archive: archive.into(),
            before_tokens: delta.before as u64,
            after_tokens: delta.after as u64,
            saved_tokens: delta.saved() as u64,
            summary_input_tokens,
            summary_output_tokens,
            summary_cached_tokens,
        }
    }

    pub fn context_trimmed(archive: impl Into<String>, delta: TokenDelta) -> Self {
        Self::ContextTrimmed {
            ts: now(),
            turn: 0,
            archive: archive.into(),
            before_tokens: delta.before as u64,
            after_tokens: delta.after as u64,
            saved_tokens: delta.saved() as u64,
        }
    }

    pub fn context_maintenance_skipped(
        reason: impl Into<String>,
        before_tokens: u64,
        after_tokens: u64,
        saved_tokens: u64,
    ) -> Self {
        Self::ContextMaintenanceSkipped {
            ts: now(),
            turn: 0,
            reason: reason.into(),
            before_tokens,
            after_tokens,
            saved_tokens,
        }
    }

    pub fn context_maintenance_failed(reason: impl Into<String>, delta: TokenDelta) -> Self {
        Self::ContextMaintenanceFailed {
            ts: now(),
            turn: 0,
            reason: reason.into(),
            before_tokens: delta.before as u64,
            after_tokens: delta.after as u64,
            saved_tokens: delta.saved() as u64,
        }
    }
}

/// Current UTC time as RFC3339 with millisecond precision.
fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Writes `bytes` to `path` via a sibling temp file and rename.
fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no parent")
    })?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("session");
    let temp = parent.join(format!(".{name}.tmp-{}", Uuid::now_v7()));
    let result = (|| {
        std::fs::write(&temp, bytes)?;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// The next turn index after the highest `turn` present in an existing
/// transcript. Missing files, malformed lines, and lines without a `turn`
/// field do not contribute a new index; absent any lines the result is `0`.
fn resume_next_turn(transcript: &Path) -> u64 {
    let Ok(contents) = std::fs::read_to_string(transcript) else {
        return 0;
    };
    let mut max_turn: Option<u64> = None;
    for line in contents.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let turn = value
            .get("turn")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        max_turn = Some(max_turn.map_or(turn, |max| max.max(turn)));
    }
    max_turn.map_or(0, |max| max + 1)
}

/// Returns the sessions root: `$XDG_STATE_HOME/brokk/sessions` (or
/// `~/.local/state/brokk/sessions`).
pub fn sessions_root() -> PathBuf {
    let state = dirs::state_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join(".local/state")))
        .unwrap_or_else(|| PathBuf::from(".local/state"));
    state.join("brokk").join("sessions")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_unique_session_dirs() {
        let root = tempfile::tempdir().unwrap();

        let a = Session::create_in(root.path()).unwrap();
        let b = Session::create_in(root.path()).unwrap();

        assert_ne!(a.id(), b.id());
        assert_ne!(a.dir(), b.dir());
        assert_eq!(a.dir().parent(), Some(root.path()));
        assert_eq!(a.id().get_version_num(), 7);
    }

    /// `tmp/` exists before any sandbox is built: a sandbox that binds it needs
    /// the source directory to exist, and a subagent's `/tmp` mount source is
    /// the parent's.
    #[test]
    fn creates_output_and_tmp_dirs_eagerly_and_reserves_socket_path() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();

        assert!(session.dir().is_dir());
        assert!(session.output_dir().is_dir());
        assert_eq!(session.output_dir(), session.dir().join("output"));
        assert!(session.tmp_dir().is_dir());
        assert_eq!(session.tmp_dir(), session.dir().join("tmp"));
        assert_eq!(
            session.transcript_path(),
            session.dir().join("transcript.jsonl")
        );
        assert_eq!(session.socket_path(), session.dir().join("brokk.sock"));
        assert!(!session.socket_path().exists());
        assert_eq!(session.context_path(), session.dir().join("context.json"));
        assert_eq!(
            session.context_last_good_path(),
            session.dir().join("context.last-good.json")
        );
        assert_eq!(
            session.context_archive_path("snap-1"),
            session.dir().join("context.archive-snap-1.json")
        );
        assert_ne!(session.context_path(), session.transcript_path());
        assert!(!session.context_path().exists());
    }

    #[test]
    fn layout_separates_private_state_from_artifacts_and_shared_scratch() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let layout = session.layout();

        assert_eq!(layout.private_dir(), session.dir());
        assert_eq!(layout.scratch(), session.tmp_dir());
        assert_eq!(
            layout.artifact_dirs(),
            vec![
                session.dir().join("output"),
                session.dir().join("attachments"),
                session.dir().join("mcp"),
            ]
        );
        assert_eq!(layout.transcript_path(), session.transcript_path());
        assert_eq!(layout.context_path(), session.context_path());
        assert_eq!(layout.socket_path(), session.socket_path());
        assert_eq!(layout.meta_path(), session.meta_path());

        let shared = layout.clone().with_scratch("/tmp/shared-scratch");
        assert_eq!(shared.private_dir(), layout.private_dir());
        assert_eq!(shared.scratch(), Path::new("/tmp/shared-scratch"));
    }

    #[test]
    fn xdg_state_home_override_is_respected() {
        let state = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("XDG_STATE_HOME");
        std::env::set_var("XDG_STATE_HOME", state.path());

        let session = Session::create();
        match previous {
            Some(value) => std::env::set_var("XDG_STATE_HOME", value),
            None => std::env::remove_var("XDG_STATE_HOME"),
        }
        let session = session.unwrap();

        assert_eq!(
            session.dir().parent(),
            Some(state.path().join("brokk/sessions").as_path())
        );
        assert!(session.output_dir().is_dir());
    }

    fn user_message(content: &str) -> TranscriptEvent {
        TranscriptEvent::user_message(content)
    }

    fn read_lines(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn record_appends_one_self_describing_json_line_per_event() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();

        session
            .record(&user_message("hello"))
            .expect("record user message");
        session
            .record(&TranscriptEvent::assistant_message("hi there"))
            .expect("record assistant message");

        let lines = read_lines(&session.transcript_path());
        assert_eq!(lines.len(), 2);

        let first: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(first["type"], "user_message");
        assert_eq!(first["content"], "hello");
        assert_eq!(second["type"], "assistant_message");
        assert_eq!(second["content"], "hi there");
    }

    /// Reads the `turn` index of each recorded line, in order.
    fn recorded_turns(session: &Session) -> Vec<u64> {
        read_lines(&session.transcript_path())
            .iter()
            .map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).unwrap();
                value["turn"].as_u64().expect("turn index")
            })
            .collect()
    }

    #[test]
    fn one_user_turn_groups_its_events_and_the_next_message_starts_a_new_one() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();

        let first = session.begin_turn();
        session
            .record(&TranscriptEvent::user_message("do the thing"))
            .unwrap();
        session
            .record(&TranscriptEvent::tool_call(
                "call-1",
                "ls",
                "List files",
                120,
            ))
            .unwrap();
        session
            .record(&TranscriptEvent::tool_result(
                "call-1",
                Some(0),
                "a\nb\n",
                true,
                None,
                4,
                2,
                false,
                0.1,
            ))
            .unwrap();
        session
            .record(&TranscriptEvent::assistant_message("done"))
            .unwrap();

        let second = session.begin_turn();
        session
            .record(&TranscriptEvent::user_message("next"))
            .unwrap();
        session.record(&TranscriptEvent::notice("idle")).unwrap();

        assert_eq!(second, first + 1, "turn indices increase monotonically");
        assert_eq!(
            recorded_turns(&session),
            vec![0, 0, 0, 0, 1, 1],
            "everything after a user message shares its turn"
        );
    }

    #[test]
    fn events_recorded_outside_a_turn_land_in_the_latest_turn() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();

        session.begin_turn();
        session
            .record(&TranscriptEvent::user_message("hi"))
            .unwrap();
        // A producer with no turn of its own (a skill activation, a TUI notice).
        session
            .record(&TranscriptEvent::notice("skill activated"))
            .unwrap();

        assert_eq!(recorded_turns(&session), vec![0, 0]);
        assert_eq!(session.current_turn(), 0, "an event starts no new turn");
    }

    #[test]
    fn recording_never_rewrites_existing_lines() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();

        session.record(&user_message("first")).unwrap();
        let after_first = std::fs::read_to_string(session.transcript_path()).unwrap();

        session.record(&TranscriptEvent::notice("second")).unwrap();
        let after_second = std::fs::read_to_string(session.transcript_path()).unwrap();

        assert!(after_second.starts_with(&after_first));
        assert_eq!(after_second.lines().count(), 2);
    }

    #[test]
    fn deserializes_a_handwritten_line() {
        let line = r#"{"type":"user_message","ts":"2026-12-12T10:00:00.000Z","content":"hi"}"#;

        let event: TranscriptEvent = serde_json::from_str(line).unwrap();

        assert_eq!(
            event,
            TranscriptEvent::UserMessage {
                ts: "2026-12-12T10:00:00.000Z".to_string(),
                turn: 0,
                content: "hi".to_string(),
            }
        );
    }

    #[test]
    fn all_variants_round_trip_with_snake_case_tags() {
        let events = vec![
            ("user_message", TranscriptEvent::user_message("user text")),
            (
                "assistant_message",
                TranscriptEvent::assistant_message("assistant text"),
            ),
            (
                "assistant_message",
                TranscriptEvent::assistant_message_with_calls(
                    "calling bash",
                    vec![TranscriptToolCall {
                        call_id: "call-1".to_string(),
                        name: "bash".to_string(),
                        arguments: r#"{"command":"echo hi"}"#.to_string(),
                    }],
                ),
            ),
            (
                "round",
                TranscriptEvent::round(
                    "model-1",
                    "provider-1",
                    crate::config::WireFormat::Chat,
                    4,
                    1,
                    120,
                    Some(TranscriptUsage {
                        input_tokens: 100,
                        output_tokens: 20,
                        cached_tokens: Some(30),
                    }),
                    0,
                    "completed",
                    42,
                ),
            ),
            (
                "tool_call",
                TranscriptEvent::tool_call("call-1", "echo hi", "Print greeting", 120),
            ),
            (
                "tool_result",
                TranscriptEvent::tool_result(
                    "call-1",
                    Some(0),
                    "hi\n",
                    true,
                    None,
                    3,
                    1,
                    false,
                    2.0,
                ),
            ),
            (
                "skill_invoked",
                TranscriptEvent::skill_invoked(
                    "deploy",
                    "/home/u/.agents/skills/deploy",
                    "user",
                    4096,
                ),
            ),
            (
                "attachment",
                TranscriptEvent::attachment(
                    "att-1",
                    "image/png",
                    1234,
                    640,
                    480,
                    "/tmp/session/attachments/att-1.png",
                    "paste",
                ),
            ),
            ("error", TranscriptEvent::error("network down")),
            ("notice", TranscriptEvent::notice("turn cap reached")),
            (
                "context_edit_loaded",
                TranscriptEvent::context_edit_loaded(4),
            ),
            (
                "context_edit_rejected",
                TranscriptEvent::context_edit_rejected("invalid JSON"),
            ),
            (
                "context_edit_reverted",
                TranscriptEvent::context_edit_reverted("provider rejected messages"),
            ),
            (
                "context_restored",
                TranscriptEvent::context_restored("corrupted working context"),
            ),
            (
                "context_compacted",
                TranscriptEvent::context_compacted(
                    "/tmp/session/context.archive-1.json",
                    TokenDelta::new(5000, 1800),
                    1200,
                    300,
                    Some(100),
                ),
            ),
            (
                "context_trimmed",
                TranscriptEvent::context_trimmed(
                    "/tmp/session/context.archive-2.json",
                    TokenDelta::new(5000, 4200),
                ),
            ),
            (
                "context_maintenance_skipped",
                TranscriptEvent::context_maintenance_skipped(
                    "diminishing returns: projected 75000 tokens",
                    75_000,
                    70_000,
                    0,
                ),
            ),
            (
                "context_maintenance_failed",
                TranscriptEvent::context_maintenance_failed(
                    "context compaction failed: summary was refused",
                    TokenDelta::new(80_000, 79_000),
                ),
            ),
        ];

        for (tag, event) in events {
            let json = serde_json::to_string(&event).unwrap();
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(value["type"], tag, "tag for {json}");

            let parsed: TranscriptEvent = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, event, "round trip for {json}");
        }
    }

    #[test]
    fn generated_timestamps_are_rfc3339() {
        let events = [
            TranscriptEvent::user_message("u"),
            TranscriptEvent::assistant_message("a"),
            TranscriptEvent::assistant_message_with_calls(
                "",
                vec![TranscriptToolCall {
                    call_id: "id".to_string(),
                    name: "bash".to_string(),
                    arguments: "{}".to_string(),
                }],
            ),
            TranscriptEvent::round(
                "m",
                "p",
                crate::config::WireFormat::Responses,
                1,
                1,
                10,
                None,
                0,
                "completed",
                5,
            ),
            TranscriptEvent::tool_call("id", "true", "", 1),
            TranscriptEvent::tool_result("id", None, "", false, None, 0, 0, false, 0.0),
            TranscriptEvent::skill_invoked("s", "/p", "workspace", 0),
            TranscriptEvent::attachment("id", "image/png", 1, 2, 3, "/p", "paste"),
            TranscriptEvent::error("e"),
            TranscriptEvent::notice("n"),
            TranscriptEvent::context_edit_loaded(2),
            TranscriptEvent::context_edit_rejected("bad shape"),
            TranscriptEvent::context_edit_reverted("provider rejected messages"),
            TranscriptEvent::context_restored("corrupted working context"),
            TranscriptEvent::context_compacted(
                "/tmp/a.json",
                TokenDelta::new(1000, 400),
                10,
                5,
                Some(2),
            ),
            TranscriptEvent::context_trimmed("/tmp/b.json", TokenDelta::new(500, 400)),
            TranscriptEvent::context_maintenance_skipped("diminishing", 500, 400, 0),
            TranscriptEvent::context_maintenance_failed("failed", TokenDelta::new(500, 450)),
        ];

        for event in events {
            let value = serde_json::to_value(&event).unwrap();
            let ts = value["ts"].as_str().expect("ts string");
            let parsed = chrono::DateTime::parse_from_rfc3339(ts).expect("rfc3339 timestamp");
            assert_eq!(parsed.offset().local_minus_utc(), 0, "timestamps are UTC");
        }
    }

    #[test]
    fn tool_result_preserves_the_model_facing_output_verbatim() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let output = "line one\nline \"two\"\nbackslash \\ tab\tend 日本語\n";

        let event = TranscriptEvent::tool_result(
            "call-9",
            Some(42),
            output,
            false,
            Some("/tmp/sess/output/9.log".to_string()),
            52,
            4,
            true,
            7.25,
        );
        session.record(&event).unwrap();

        let lines = read_lines(&session.transcript_path());
        assert_eq!(lines.len(), 1, "embedded newlines must not split the JSONL");
        let value: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(value["type"], "tool_result");
        assert_eq!(value["call_id"], "call-9");
        assert_eq!(value["exit_code"], 42);
        assert_eq!(value["output"], output);
        assert_eq!(value["inline"], false);
        assert_eq!(value["path"], "/tmp/sess/output/9.log");
        assert_eq!(value["bytes"], 52);
        assert_eq!(value["lines"], 4);
        assert_eq!(value["truncated"], true);
        assert_eq!(value["elapsed_secs"], 7.25);
    }

    #[test]
    fn old_and_new_transcript_lines_stay_readable_together() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let old_line = r#"{"type":"notice","ts":"2026-12-12T10:00:00.000Z","message":"old"}"#;
        let new_line =
            r#"{"type":"context_edit_loaded","ts":"2026-12-12T10:01:00.000Z","messages":3}"#;
        let reverted_line = r#"{"type":"context_edit_reverted","ts":"2026-12-12T10:02:00.000Z","reason":"bad role"}"#;
        let restored_line = r#"{"type":"context_restored","ts":"2026-12-12T10:03:00.000Z","reason":"corrupt working file"}"#;
        let compacted_line = r#"{"type":"context_compacted","ts":"2026-12-12T10:04:00.000Z","archive":"/tmp/s/context.archive-1.json","summary_input_tokens":120,"summary_output_tokens":30}"#;
        std::fs::write(
            session.transcript_path(),
            format!("{old_line}\n{new_line}\n{reverted_line}\n{restored_line}\n{compacted_line}\n"),
        )
        .unwrap();

        let lines = read_lines(&session.transcript_path());
        let events: Vec<TranscriptEvent> = lines
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        assert_eq!(events.len(), 5);
        assert_eq!(
            events[0],
            TranscriptEvent::Notice {
                ts: "2026-12-12T10:00:00.000Z".to_string(),
                turn: 0,
                message: "old".to_string(),
            }
        );
        assert_eq!(
            events[1],
            TranscriptEvent::ContextEditLoaded {
                ts: "2026-12-12T10:01:00.000Z".to_string(),
                turn: 0,
                messages: 3,
            }
        );
        assert_eq!(
            events[2],
            TranscriptEvent::ContextEditReverted {
                ts: "2026-12-12T10:02:00.000Z".to_string(),
                turn: 0,
                reason: "bad role".to_string(),
            }
        );
        assert_eq!(
            events[3],
            TranscriptEvent::ContextRestored {
                ts: "2026-12-12T10:03:00.000Z".to_string(),
                turn: 0,
                reason: "corrupt working file".to_string(),
            }
        );
        assert_eq!(
            events[4],
            TranscriptEvent::ContextCompacted {
                ts: "2026-12-12T10:04:00.000Z".to_string(),
                turn: 0,
                archive: "/tmp/s/context.archive-1.json".to_string(),
                before_tokens: 0,
                after_tokens: 0,
                saved_tokens: 0,
                summary_input_tokens: 120,
                summary_output_tokens: 30,
                summary_cached_tokens: None,
            }
        );
    }

    #[test]
    fn tool_call_records_description_and_round_trips() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let event =
            TranscriptEvent::tool_call("call-1", "git status", "Show working tree status", 120);
        session.record(&event).unwrap();

        let lines = read_lines(&session.transcript_path());
        let value: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(value["type"], "tool_call");
        assert_eq!(value["call_id"], "call-1");
        assert_eq!(value["command"], "git status");
        assert_eq!(value["description"], "Show working tree status");
        assert_eq!(value["timeout_secs"], 120);

        let parsed: TranscriptEvent = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(parsed, event);
    }

    #[test]
    fn old_tool_call_without_description_deserializes_with_empty_default() {
        let line = r#"{"type":"tool_call","ts":"2026-12-12T10:00:00.000Z","call_id":"call-old","command":"pwd","timeout_secs":120}"#;

        let event: TranscriptEvent = serde_json::from_str(line).unwrap();

        assert_eq!(
            event,
            TranscriptEvent::ToolCall {
                ts: "2026-12-12T10:00:00.000Z".to_string(),
                turn: 0,
                call_id: "call-old".to_string(),
                command: "pwd".to_string(),
                description: String::new(),
                timeout_secs: 120,
            }
        );
    }

    #[test]
    fn old_tool_result_without_elapsed_secs_deserializes_with_zero_default() {
        let line = r#"{"type":"tool_result","ts":"2026-12-12T10:00:00.000Z","call_id":"call-old","exit_code":0,"output":"hi\n","inline":true,"path":null,"bytes":3,"lines":1,"truncated":false}"#;

        let event: TranscriptEvent = serde_json::from_str(line).unwrap();

        assert_eq!(
            event,
            TranscriptEvent::ToolResult {
                ts: "2026-12-12T10:00:00.000Z".to_string(),
                turn: 0,
                call_id: "call-old".to_string(),
                exit_code: Some(0),
                output: "hi\n".to_string(),
                inline: true,
                path: None,
                bytes: 3,
                lines: 1,
                truncated: false,
                elapsed_secs: 0.0,
            }
        );
    }

    #[test]
    fn old_assistant_message_without_tool_calls_deserializes_with_empty_default() {
        let line = r#"{"type":"assistant_message","ts":"2026-12-12T10:00:00.000Z","content":"hi"}"#;

        let event: TranscriptEvent = serde_json::from_str(line).unwrap();

        assert_eq!(
            event,
            TranscriptEvent::AssistantMessage {
                ts: "2026-12-12T10:00:00.000Z".to_string(),
                turn: 0,
                content: "hi".to_string(),
                tool_calls: Vec::new(),
            }
        );
    }

    #[test]
    fn assistant_message_tool_calls_round_trip_with_omitted_empty_field() {
        let event = TranscriptEvent::assistant_message("plain");
        let value = serde_json::to_value(&event).unwrap();
        assert!(
            value.get("tool_calls").is_none(),
            "empty tool_calls stays omitted for old-line shape: {value}"
        );

        let calls = vec![TranscriptToolCall {
            call_id: "call-1".to_string(),
            name: "bash".to_string(),
            arguments: r#"{"command":"pwd"}"#.to_string(),
        }];
        let event = TranscriptEvent::assistant_message_with_calls("", calls.clone());
        let parsed: TranscriptEvent =
            serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap();
        assert_eq!(parsed, event);
        match parsed {
            TranscriptEvent::AssistantMessage { tool_calls, .. } => {
                assert_eq!(tool_calls, calls);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn round_round_trips_and_missing_optional_fields_default() {
        let event = TranscriptEvent::round(
            "model-1",
            "provider-1",
            crate::config::WireFormat::Responses,
            3,
            1,
            99,
            Some(TranscriptUsage {
                input_tokens: 10,
                output_tokens: 4,
                cached_tokens: None,
            }),
            2,
            "failed",
            17,
        );
        let json = serde_json::to_string(&event).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["type"], "round");
        assert_eq!(value["wire_format"], "responses");
        assert_eq!(value["retry_attempt"], 2);
        assert_eq!(value["outcome"], "failed");
        assert_eq!(value["duration_ms"], 17);
        let parsed: TranscriptEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, event);

        let old_line = r#"{"type":"round","ts":"2026-12-12T10:00:00.000Z","model":"m","provider":"p","wire_format":"chat","message_count":1,"tool_count":0,"context_estimate":5,"retry_attempt":0,"outcome":"completed","duration_ms":1}"#;
        let parsed: TranscriptEvent = serde_json::from_str(old_line).unwrap();
        assert_eq!(
            parsed,
            TranscriptEvent::Round {
                ts: "2026-12-12T10:00:00.000Z".to_string(),
                turn: 0,
                model: "m".to_string(),
                provider: "p".to_string(),
                wire_format: crate::config::WireFormat::Chat,
                message_count: 1,
                tool_count: 0,
                context_estimate: 5,
                usage: None,
                retry_attempt: 0,
                outcome: "completed".to_string(),
                duration_ms: 1,
            }
        );
    }

    #[test]
    fn attachment_metadata_is_recorded_without_image_bytes() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let event = TranscriptEvent::attachment(
            "att-1",
            "image/png",
            2048,
            640,
            480,
            "/tmp/session/attachments/att-1.png",
            "paste",
        );

        session.record(&event).unwrap();

        let lines = read_lines(&session.transcript_path());
        let value: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(value["type"], "attachment");
        assert_eq!(value["id"], "att-1");
        assert_eq!(value["mime"], "image/png");
        assert_eq!(value["bytes"], 2048);
        assert_eq!(value["width"], 640);
        assert_eq!(value["height"], 480);
        assert_eq!(value["origin"], "paste");
        assert!(value.get("data").is_none());
        assert!(value.get("data_base64").is_none());
    }

    #[test]
    fn skill_activations_are_shared_by_clones_and_scoped_to_a_session() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let activations = session.skill_activations();

        assert!(!activations.is_active("deploy"));
        assert!(activations.activate("deploy"));
        assert!(activations.is_active("deploy"));

        let clone = session.clone();
        assert!(clone.skill_activations().is_active("deploy"));
        assert!(!clone.skill_activations().activate("deploy"));

        let other = Session::create_in(root.path()).unwrap();
        assert!(!other.skill_activations().is_active("deploy"));
        assert!(other.skill_activations().activate("deploy"));
        assert!(session.skill_activations().is_active("deploy"));
    }

    #[test]
    fn reopening_a_session_restores_its_active_skills() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let dir = session.dir().to_path_buf();
        assert!(session
            .skill_activations()
            .activate("workspace:deploy:/ws/deploy"));
        drop(session);

        let reopened = Session::open(&dir).unwrap();

        assert!(reopened
            .skill_activations()
            .is_active("workspace:deploy:/ws/deploy"));
        assert!(!reopened
            .skill_activations()
            .is_active("user:deploy:/home/u/deploy"));
    }

    #[test]
    fn malformed_activation_state_reopens_empty() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let dir = session.dir().to_path_buf();
        drop(session);
        std::fs::write(dir.join(SKILL_ACTIVATIONS_FILE), b"not json").unwrap();

        let reopened = Session::open(&dir).unwrap();

        assert!(!reopened.skill_activations().is_active("deploy"));
    }

    #[test]
    fn transcript_survives_reopening_the_session() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let id = session.id();
        let dir = session.dir().to_path_buf();
        session.record(&user_message("before reopen")).unwrap();
        drop(session);

        let reopened = Session::open(&dir).unwrap();
        assert_eq!(reopened.id(), id);
        assert_eq!(reopened.transcript_path(), dir.join("transcript.jsonl"));
        reopened
            .record(&TranscriptEvent::notice("after reopen"))
            .unwrap();

        let lines = read_lines(&reopened.transcript_path());
        assert_eq!(lines.len(), 2);
        let first: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(first["content"], "before reopen");
        assert_eq!(second["message"], "after reopen");
    }

    #[test]
    fn create_writes_initial_metadata_sidecar() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();

        assert_eq!(session.meta_path(), session.dir().join(SESSION_META_FILE));
        let meta = session.read_meta().unwrap().expect("session.json exists");
        assert_eq!(meta.schema_version, SESSION_SCHEMA_VERSION);
        assert_eq!(meta.brokk_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(meta.session_id, session.id().to_string());
        assert!(!meta.created_at.is_empty());
        chrono::DateTime::parse_from_rfc3339(&meta.created_at).expect("created_at is RFC3339");
        assert_eq!(meta.workspace, None);
        assert_eq!(meta.parent_session_id, None);
        assert_eq!(meta.parent_session_dir, None);
        assert_eq!(meta.config, None);
    }

    #[test]
    fn update_meta_enriches_metadata_and_survives_reopen() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let dir = session.dir().to_path_buf();
        let created_at = session.read_meta().unwrap().unwrap().created_at;
        let config = crate::config::Config::default();

        session
            .update_meta(|meta| {
                meta.workspace = Some("/workspace".to_string());
                meta.parent_session_id = Some("018f0a2c-1234-7abc-9def-0123456789ab".to_string());
                meta.parent_session_dir = Some("/sessions/parent".to_string());
                meta.config = Some(config.clone());
            })
            .unwrap();
        drop(session);

        let reopened = Session::open(&dir).unwrap();
        let meta = reopened.read_meta().unwrap().unwrap();
        assert_eq!(meta.schema_version, SESSION_SCHEMA_VERSION);
        assert_eq!(meta.session_id, reopened.id().to_string());
        assert_eq!(meta.created_at, created_at);
        assert_eq!(meta.workspace.as_deref(), Some("/workspace"));
        assert_eq!(
            meta.parent_session_id.as_deref(),
            Some("018f0a2c-1234-7abc-9def-0123456789ab")
        );
        assert_eq!(meta.parent_session_dir.as_deref(), Some("/sessions/parent"));
        assert_eq!(meta.config, Some(config));

        reopened
            .update_meta(|meta| meta.workspace = Some("/other".to_string()))
            .unwrap();
        let meta = Session::open(&dir).unwrap().read_meta().unwrap().unwrap();
        assert_eq!(meta.created_at, created_at, "update preserves prior fields");
        assert_eq!(meta.workspace.as_deref(), Some("/other"));
        assert_eq!(meta.parent_session_dir.as_deref(), Some("/sessions/parent"));
    }

    #[test]
    fn missing_metadata_reads_none_and_legacy_session_opens() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let dir = session.dir().to_path_buf();
        drop(session);
        std::fs::remove_file(dir.join(SESSION_META_FILE)).unwrap();

        assert_eq!(Session::read_meta_in(&dir).unwrap(), None);
        let reopened = Session::open(&dir).unwrap();
        assert_eq!(reopened.read_meta().unwrap(), None);
        assert!(!reopened.skill_activations().is_active("none"));

        reopened
            .update_meta(|meta| meta.workspace = Some("/legacy".to_string()))
            .unwrap();
        let meta = reopened.read_meta().unwrap().unwrap();
        assert_eq!(meta.session_id, reopened.id().to_string());
        assert_eq!(meta.created_at, "");
        assert_eq!(meta.workspace.as_deref(), Some("/legacy"));
    }

    #[test]
    fn malformed_metadata_is_reported_by_reader_but_open_survives() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let dir = session.dir().to_path_buf();
        drop(session);
        std::fs::write(dir.join(SESSION_META_FILE), b"{not json").unwrap();

        assert!(Session::read_meta_in(&dir).is_err());
        let reopened = Session::open(&dir).unwrap();
        assert!(reopened.read_meta().is_err());
    }

    #[test]
    fn reopening_a_session_resumes_turn_numbering_from_the_transcript() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let dir = session.dir().to_path_buf();
        assert_eq!(session.begin_turn(), 0);
        session
            .record(&TranscriptEvent::user_message("turn zero"))
            .unwrap();
        assert_eq!(session.begin_turn(), 1);
        session
            .record(&TranscriptEvent::user_message("turn one"))
            .unwrap();
        drop(session);

        let reopened = Session::open(&dir).unwrap();
        assert_eq!(reopened.begin_turn(), 2);
        reopened
            .record(&TranscriptEvent::user_message("turn two"))
            .unwrap();
        assert_eq!(recorded_turns(&reopened), vec![0, 1, 2]);
    }

    #[test]
    fn resume_turn_skips_malformed_lines_and_handles_legacy_lines() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let dir = session.dir().to_path_buf();
        let legacy = r#"{"type":"user_message","ts":"2026-12-12T10:00:00.000Z","content":"old"}"#;
        let malformed = "{not json";
        let turn_five =
            r#"{"type":"notice","ts":"2026-12-12T10:01:00.000Z","turn":5,"message":"five"}"#;
        std::fs::write(
            session.transcript_path(),
            format!("{legacy}\n{malformed}\n{turn_five}\n"),
        )
        .unwrap();
        drop(session);

        let reopened = Session::open(&dir).unwrap();
        assert_eq!(reopened.begin_turn(), 6);
    }

    #[test]
    fn resume_turn_starts_at_zero_without_a_transcript_or_with_only_legacy_lines() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let dir = session.dir().to_path_buf();
        drop(session);

        assert_eq!(Session::open(&dir).unwrap().begin_turn(), 0);

        let legacy = r#"{"type":"user_message","ts":"2026-12-12T10:00:00.000Z","content":"old"}"#;
        std::fs::write(dir.join("transcript.jsonl"), format!("{legacy}\n")).unwrap();
        assert_eq!(Session::open(&dir).unwrap().begin_turn(), 1);
    }
}
