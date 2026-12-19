//! Per-tab transcript session state and its read-only render snapshot.
//!
//! Ownership, snapshot contract, and revision rules live in
//! `docs/architecture.md#tab-session`. Shell, controller, rendering, mission
//! control, and overlays mutate through [`TabSession`] and read through
//! [`TabSessionSnapshot`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ratatui::style::Style;
use tokio_util::sync::CancellationToken;

use super::theme;
use super::transcript::{tool_block_body, tool_call_failed, RetryCall, ToolCard};
use crate::agent::{AgentEvent, AgentRuntime, INTERRUPTED_NOTICE};
use crate::attachment::{self, Attachment};
use crate::bash::BashOutcome;
use crate::config::AutoCloseMode;
use crate::provider::{Usage, UsagePurpose};
use crate::subagent::{JobState, SubagentTabInfo};

const MAIN_ROLE: &str = "main orchestrator";

/// The type of a transcript block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Welcome,
    User,
    Assistant,
    /// A `bash` tool run.
    Tool,
    Error,
    Notice,
    /// A skill invocation (slash command or model-initiated).
    Skill,
}

/// One transcript block in an agent tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptBlock {
    /// Block kind, controlling the header and color.
    pub kind: BlockKind,
    /// Body text; assistant bodies are rendered as markdown.
    pub body: String,
}

/// One user message waiting for a busy tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedMessage {
    /// The typed text (may be empty for an image-only message).
    pub text: String,
    pub attachments: Vec<Attachment>,
}

impl QueuedMessage {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    /// First line of the message, for the pending chip.
    pub fn preview(&self) -> &str {
        self.text.lines().next().unwrap_or_default()
    }
}

/// Receipt for a queued message, used for the busy-queue chip status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuedSummary {
    pub pending: usize,
    pub images: usize,
}

fn user_block_body(text: &str, attachments: &[Attachment]) -> String {
    let mut body = text.to_string();
    for attachment in attachments {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&format!(
            "[attachment: {} · {} · {}x{}]",
            attachment.mime,
            attachment::human_bytes(attachment.bytes as u64),
            attachment.width,
            attachment.height
        ));
    }
    body
}

/// Subtle lifecycle marker on an agent tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TabStatus {
    /// Never run / no turn yet.
    #[default]
    Idle,
    /// A turn is running.
    Running,
    /// The last turn completed.
    Done,
    /// The last turn ended with an error.
    Failed,
}

impl TabStatus {
    pub(crate) fn marker(self) -> Option<&'static str> {
        match self {
            Self::Idle => None,
            Self::Running => Some("●"),
            Self::Done => Some("✓"),
            Self::Failed => Some("✖"),
        }
    }

    /// Human-readable state for the tab tooltip.
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    pub(crate) fn style(self) -> Style {
        match self {
            Self::Idle => theme::muted(),
            Self::Running => theme::accent(),
            Self::Done => theme::healthy(),
            Self::Failed => theme::error(),
        }
    }
}

/// Footer status requested by an applied agent event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabEventStatus {
    /// Transient informational status (2s in the shell).
    Info(String),
    /// Error status; the shell takes the first line for the footer (5s).
    Error(String),
    /// Non-fatal notice (4s).
    Notice(String),
}

/// An assistant completion whose local markdown images still need attaching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedAssistant {
    pub block_index: usize,
    pub text: String,
}

/// Explicit app-level effects of applying one agent event to a tab session.
///
/// The shell uses this to update footer status, scroll, chrome interruption,
/// queue dispatch, and auto-close eligibility without matching on event
/// variants or reading tab-session internals.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TabEventOutcome {
    /// Footer status to apply when this tab is active.
    pub status: Option<TabEventStatus>,
    /// Request to follow the tail when this tab is active.
    pub scroll: bool,
    /// Mark the terminal chrome interrupted (interrupt notice).
    pub interrupted: bool,
    /// The turn completed; the shell dispatches the queued message and checks
    /// auto-close eligibility.
    pub turn_finished: bool,
    /// Manual compaction completed; not a turn, so no queue drain or
    /// auto-close eligibility is implied.
    pub compaction_finished: bool,
    /// Assistant block whose local markdown images need recording.
    pub assistant: Option<CompletedAssistant>,
    /// Next queued message drained on turn completion, for dispatch by the
    /// shell after the tab's transcript state was updated.
    pub queued: Option<QueuedMessage>,
}

/// Eligibility disposition for the subagent auto-close policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoCloseDisposition {
    /// Main, running, or non-terminal tabs keep any existing deferral state.
    Inapplicable,
    /// Policy/queue state disqualifies the tab; clear any deferral.
    Disqualified,
    /// Eligible, but the tab is active: defer until the user switches away.
    Deferred,
    /// Eligible and inactive: remove the tab now.
    CloseNow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabKind {
    Main,
    Subagent,
}

/// Formats a token count compactly (`200.0k`, `1.2m`).
pub fn format_tokens(tokens: usize) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}m", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// Formats a cumulative token count (`u64`) compactly.
pub fn format_token_count(tokens: u64) -> String {
    format_tokens(tokens.min(usize::MAX as u64) as usize)
}

/// Records a skill invocation in a `(name, source marker)` list in place.
///
/// Shared by the trust snapshot and each agent tab so repeated invocations
/// update the source marker rather than duplicating a row.
pub fn record_skill(skills: &mut Vec<(String, char)>, name: impl Into<String>, source: &str) {
    let name = name.into();
    let marker = source_marker(source);
    if let Some(existing) = skills
        .iter_mut()
        .find(|(existing_name, _)| *existing_name == name)
    {
        existing.1 = marker;
    } else {
        skills.push((name, marker));
    }
}

/// Normalizes a skill source to the panel's `U`/`W` marker.
pub fn source_marker(source: &str) -> char {
    match source.trim().to_ascii_lowercase().as_str() {
        "workspace" | "w" => 'W',
        "user" | "u" => 'U',
        other => other
            .chars()
            .next()
            .map(|ch| ch.to_ascii_uppercase())
            .unwrap_or('?'),
    }
}

/// Owned telemetry snapshot and formatting for one agent tab.
#[derive(Debug, Clone, PartialEq, Default)]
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
    /// Cumulative estimated cost in USD across recorded usage; 0.0 while the
    /// model's pricing is unknown (renders no cost chip).
    pub model_cost: f64,
    pub session_id: String,
    pub session_dir: PathBuf,
    pub skills: Vec<(String, char)>,
}

impl TabTelemetry {
    pub fn has_usage(&self) -> bool {
        self.usage_reported
    }

    pub fn with_runtime_turns(mut self, runtime_turns: Option<u32>) -> Self {
        if let Some(turns) = runtime_turns {
            self.turns_used = turns;
        }
        self
    }

    /// `used / window` for the context row, with `—` before usage arrives.
    #[cfg(test)]
    pub fn context_line(&self) -> String {
        format!("Context Window   {}", self.context_ratio_line())
    }

    pub fn context_ratio_line(&self) -> String {
        let used = if self.has_usage() {
            format_tokens(self.context_used)
        } else {
            "—".to_string()
        };
        format!("{used} / {}", format_tokens(self.context_window))
    }

    pub fn context_summary_line(&self) -> String {
        match self.context_left_line() {
            Some(left) => format!("{} · {left} free", self.context_percent_line()),
            None => self.context_percent_line(),
        }
    }

    /// Percentage of the context window currently used.
    pub fn context_percent(&self) -> f64 {
        crate::estimator::context_percent_f64(self.context_used, self.context_window)
    }

    /// Context percentage, or `None` until usage is reported.
    pub fn context_usage_percent(&self) -> Option<f64> {
        self.has_usage().then(|| self.context_percent())
    }

    /// Formatted context percentage, or `—` before usage arrives.
    pub fn context_percent_line(&self) -> String {
        self.context_usage_percent()
            .map(|percent| format!("{percent:.1}%"))
            .unwrap_or_else(|| "—".to_string())
    }

    /// Context bar fraction, clamped to `0.0..=1.0`.
    pub fn context_fraction(&self) -> f64 {
        crate::estimator::context_fraction(self.context_used, self.context_window)
    }

    /// Cache hit percentage (`cached / input`), when reported.
    pub fn cache_hit_percent(&self) -> Option<f64> {
        if !self.has_usage() {
            return None;
        }
        match self.cached_tokens {
            Some(cached) if self.tokens_in > 0 => {
                Some((cached as f64 / self.tokens_in as f64) * 100.0)
            }
            _ => None,
        }
    }

    /// The cache row value: a percentage or `—`.
    pub fn cache_line(&self) -> String {
        match self.cache_hit_percent() {
            Some(percent) => format!("{percent:.1}%"),
            None => "—".to_string(),
        }
    }

    /// Cache bar fraction (`0.0..=1.0`).
    pub fn cache_fraction(&self) -> f64 {
        self.cache_hit_percent()
            .map(|percent| (percent / 100.0).clamp(0.0, 1.0))
            .unwrap_or(0.0)
    }

    /// Cumulative input tokens, or `—` before usage arrives.
    pub fn tokens_in_line(&self) -> String {
        if self.has_usage() {
            format_token_count(self.tokens_in)
        } else {
            "—".to_string()
        }
    }

    /// Cumulative output tokens, or `—` before usage arrives.
    pub fn tokens_out_line(&self) -> String {
        if self.has_usage() {
            format_token_count(self.tokens_out)
        } else {
            "—".to_string()
        }
    }

    /// Input tokens reported by the provider for the most recently started turn.
    pub fn last_turn_input_line(&self) -> String {
        self.last_turn_input_tokens
            .map(format_token_count)
            .unwrap_or_else(|| "—".to_string())
    }

    /// Output tokens reported by the provider for the most recently started turn.
    pub fn last_turn_output_line(&self) -> String {
        self.last_turn_output_tokens
            .map(format_token_count)
            .unwrap_or_else(|| "—".to_string())
    }

    pub fn last_turn_line(&self) -> String {
        format!(
            "last in {} · out {}",
            self.last_turn_input_line(),
            self.last_turn_output_line()
        )
    }

    pub fn elapsed_line(&self) -> String {
        self.elapsed
            .map(|elapsed| format!("{:.1}s", elapsed.as_secs_f64()))
            .unwrap_or_else(|| "—".to_string())
    }

    /// `turns / cap`.
    pub fn turns_ratio(&self) -> String {
        format!("{} / {}", self.turns_used, self.turn_cap)
    }

    /// `Turns / Session Cap   turns / cap`.
    #[cfg(test)]
    pub fn turns_line(&self) -> String {
        format!("Turns / Session Cap   {}", self.turns_ratio())
    }

    pub fn compact_turns_line(&self) -> String {
        format!(
            "{}/{} · {} left",
            self.turns_used,
            self.turn_cap,
            self.turns_left()
        )
    }

    /// Turn bar fraction, clamped to `0.0..=1.0`.
    pub fn turns_fraction(&self) -> f64 {
        if self.turn_cap == 0 {
            0.0
        } else {
            (self.turns_used as f64 / self.turn_cap as f64).clamp(0.0, 1.0)
        }
    }

    /// Turns still available under the session cap.
    pub fn turns_left(&self) -> u32 {
        self.turn_cap.saturating_sub(self.turns_used)
    }

    /// Tokens still free in the context window, or `None` before usage.
    pub fn context_left_line(&self) -> Option<String> {
        self.has_usage()
            .then(|| format_tokens(self.context_window.saturating_sub(self.context_used)))
    }

    /// A short session id for narrow rails.
    pub fn short_session_id(&self) -> &str {
        self.session_id.get(..8).unwrap_or(&self.session_id)
    }
}

/// Read-only view of one tab's transcript, lifecycle, and usage state.
#[derive(Clone, Copy)]
pub struct TabSessionSnapshot<'a> {
    pub blocks: &'a [TranscriptBlock],
    pub streaming: Option<&'a str>,
    pub tool_cards: &'a HashMap<usize, ToolCard>,
    pub block_attachments: &'a HashMap<usize, Vec<Attachment>>,
    pub expanded_calls: &'a HashSet<String>,
    pub retry_calls: &'a HashMap<String, RetryCall>,
    pub last_activity: Option<&'a str>,
    pub status: TabStatus,
    pub revision: u64,
    pub active_tool_calls: usize,
    pub interrupted: bool,
    pub name: &'a str,
    pub role: &'a str,
    kind: TabKind,
    telemetry: &'a TabTelemetry,
    job_id: Option<&'a str>,
    runtime: Option<&'a AgentRuntime>,
    job_finished: bool,
    auto_close_deferred: bool,
    pending_dispatch: bool,
    queue: &'a VecDeque<QueuedMessage>,
    cancel: Option<&'a CancellationToken>,
}

impl fmt::Debug for TabSessionSnapshot<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TabSessionSnapshot")
            .field("name", &self.name)
            .field("status", &self.status)
            .field("revision", &self.revision)
            .field("blocks", &self.blocks.len())
            .field("queue", &self.queue.len())
            .field("runtime", &self.runtime.is_some())
            .finish()
    }
}

impl<'a> TabSessionSnapshot<'a> {
    /// Whether a collapsible region is expanded.
    pub fn is_expanded(&self, key: &str) -> bool {
        self.expanded_calls.contains(key)
    }

    /// Whether a failed call has retry data to offer.
    pub fn can_retry(&self, call_id: &str) -> bool {
        self.retry_calls.contains_key(call_id)
    }

    /// Retry data for a failed call, keyed by provider call id.
    pub fn retry_call(&self, call_id: &str) -> Option<&'a RetryCall> {
        self.retry_calls.get(call_id)
    }

    /// Finds an attachment by its stable id across all blocks.
    pub fn find_attachment(&self, id: &str) -> Option<&'a Attachment> {
        self.block_attachments
            .values()
            .flatten()
            .find(|attachment| attachment.id == id)
    }

    /// Whether the tab is still showing only its initial welcome block.
    pub fn is_welcome(&self) -> bool {
        self.blocks.len() == 1
            && self.blocks[0].kind == BlockKind::Welcome
            && self.streaming.is_none()
    }

    /// Whether any tool call has started but not yet finished.
    pub fn has_active_tool_calls(&self) -> bool {
        self.active_tool_calls > 0
    }

    /// Whether a turn is live and cancellable.
    pub fn is_running(&self) -> bool {
        self.cancel.is_some()
    }

    pub fn is_main(&self) -> bool {
        self.kind == TabKind::Main
    }

    pub fn is_subagent(&self) -> bool {
        !self.is_main()
    }

    #[cfg(test)]
    pub fn is_settled(&self) -> bool {
        !self.is_running() && matches!(self.status, TabStatus::Done | TabStatus::Failed)
    }

    #[cfg(test)]
    pub fn is_done(&self) -> bool {
        self.status == TabStatus::Done
    }

    #[cfg(test)]
    pub fn is_failed(&self) -> bool {
        self.status == TabStatus::Failed
    }

    pub fn is_interrupted(&self) -> bool {
        self.interrupted
    }

    pub fn job_id(&self) -> Option<&'a str> {
        self.job_id
    }

    pub fn job_finished(&self) -> bool {
        self.job_finished
    }

    pub fn auto_close_deferred(&self) -> bool {
        self.auto_close_deferred
    }

    pub fn has_pending_dispatch(&self) -> bool {
        self.pending_dispatch
    }

    pub fn runtime(&self) -> Option<&'a AgentRuntime> {
        self.runtime
    }

    pub fn telemetry(&self) -> &'a TabTelemetry {
        self.telemetry
    }

    pub fn auto_close_disposition(
        &self,
        mode: AutoCloseMode,
        active: bool,
    ) -> AutoCloseDisposition {
        if mode == AutoCloseMode::Off {
            return AutoCloseDisposition::Disqualified;
        }
        if self.is_main() || self.is_running() {
            return AutoCloseDisposition::Inapplicable;
        }
        if !matches!(self.status, TabStatus::Done | TabStatus::Failed) {
            return AutoCloseDisposition::Inapplicable;
        }
        if self.has_queued_messages() || self.pending_dispatch {
            return AutoCloseDisposition::Disqualified;
        }
        let successful = self.status == TabStatus::Done && !self.interrupted;
        if !mode.should_close(successful) {
            return AutoCloseDisposition::Disqualified;
        }
        if active {
            AutoCloseDisposition::Deferred
        } else {
            AutoCloseDisposition::CloseNow
        }
    }

    #[cfg(test)]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_some_and(|cancel| cancel.is_cancelled())
    }

    #[cfg(test)]
    pub fn cancel_token(&self) -> Option<&'a CancellationToken> {
        self.cancel
    }

    pub fn has_queued_messages(&self) -> bool {
        !self.queue.is_empty()
    }

    pub fn queued_count(&self) -> usize {
        self.queue.len()
    }

    pub fn queued_front(&self) -> Option<&'a QueuedMessage> {
        self.queue.front()
    }

    /// The tab's activity line: the tracked first meaningful line, falling
    /// back to the newest non-empty transcript block or streaming text.
    pub fn activity_line(&self) -> Option<&'a str> {
        if let Some(activity) = self.last_activity {
            return Some(activity);
        }
        let body = self
            .blocks
            .iter()
            .rev()
            .find(|block| !block.body.trim().is_empty())
            .map(|block| block.body.as_str())
            .or(self.streaming);
        body.and_then(|body| {
            body.lines()
                .find(|line| !line.trim().is_empty())
                .map(str::trim)
        })
        .filter(|line| !line.is_empty())
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct TelemetrySeed {
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cached_tokens: Option<u64>,
    pub context_used: usize,
    pub turns_used: u32,
    pub elapsed: Duration,
}

/// The privately owned state of one agent tab.
#[derive(Clone)]
pub struct TabSession {
    kind: TabKind,
    job_id: Option<String>,
    name: String,
    role: String,
    telemetry: TabTelemetry,
    runtime: Option<AgentRuntime>,
    job_finished: bool,
    followup_started: bool,
    auto_close_deferred: bool,
    pending_dispatch: bool,
    blocks: Vec<TranscriptBlock>,
    streaming: Option<String>,
    tool_blocks: HashMap<String, usize>,
    tool_cards: HashMap<usize, ToolCard>,
    block_attachments: HashMap<usize, Vec<Attachment>>,
    expanded_calls: HashSet<String>,
    retry_calls: HashMap<String, RetryCall>,
    last_activity: Option<String>,
    status: TabStatus,
    revision: u64,
    run_started: Option<Instant>,
    queue: VecDeque<QueuedMessage>,
    cancel: Option<CancellationToken>,
    interrupted: bool,
    compacting: bool,
    status_before_compaction: Option<TabStatus>,
}

impl fmt::Debug for TabSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let snapshot = self.snapshot();
        f.debug_struct("TabSession")
            .field("name", &snapshot.name)
            .field("status", &snapshot.status)
            .field("revision", &snapshot.revision)
            .field("blocks", &snapshot.blocks.len())
            .field("queue", &snapshot.queue.len())
            .finish()
    }
}

impl Default for TabSession {
    fn default() -> Self {
        Self::new()
    }
}

impl TabSession {
    pub fn new() -> Self {
        Self {
            kind: TabKind::Subagent,
            job_id: None,
            name: String::new(),
            role: String::new(),
            telemetry: TabTelemetry::default(),
            runtime: None,
            job_finished: false,
            followup_started: false,
            auto_close_deferred: false,
            pending_dispatch: false,
            blocks: Vec::new(),
            streaming: None,
            tool_blocks: HashMap::new(),
            tool_cards: HashMap::new(),
            block_attachments: HashMap::new(),
            expanded_calls: HashSet::new(),
            retry_calls: HashMap::new(),
            last_activity: None,
            status: TabStatus::Idle,
            revision: 0,
            run_started: None,
            queue: VecDeque::new(),
            cancel: None,
            interrupted: false,
            compacting: false,
            status_before_compaction: None,
        }
    }

    pub fn with_identity(name: impl Into<String>, role: impl Into<String>) -> Self {
        let mut session = Self::new();
        session.name = name.into();
        session.role = role.into();
        session
    }

    pub fn main_tab() -> Self {
        let mut session = Self::with_identity("main", MAIN_ROLE);
        session.kind = TabKind::Main;
        session
    }

    pub fn from_subagent(info: SubagentTabInfo) -> Self {
        let mut session = Self::with_identity(info.name, info.role);
        session.job_id = Some(info.id);
        session.telemetry.session_id = info.session_id;
        session.telemetry.session_dir = info.session_dir;
        session.telemetry.model = info.model;
        session.telemetry.context_window = info.context_window;
        session.telemetry.turn_cap = info.turn_cap;
        session.runtime = Some(info.runtime);
        session.adopt_running_turn(info.cancel);
        session.push_block(BlockKind::User, info.prompt);
        session
    }

    /// The single read-only view consumed by transcript rendering, mission
    /// control, and other read-only surfaces.
    pub fn snapshot(&self) -> TabSessionSnapshot<'_> {
        TabSessionSnapshot {
            blocks: &self.blocks,
            streaming: self.streaming.as_deref(),
            tool_cards: &self.tool_cards,
            block_attachments: &self.block_attachments,
            expanded_calls: &self.expanded_calls,
            retry_calls: &self.retry_calls,
            last_activity: self.last_activity.as_deref(),
            status: self.status,
            revision: self.revision,
            active_tool_calls: self.tool_blocks.len(),
            interrupted: self.interrupted,
            name: &self.name,
            role: &self.role,
            kind: self.kind,
            telemetry: &self.telemetry,
            job_id: self.job_id.as_deref(),
            runtime: self.runtime.as_ref(),
            job_finished: self.job_finished,
            auto_close_deferred: self.auto_close_deferred,
            pending_dispatch: self.pending_dispatch,
            queue: &self.queue,
            cancel: self.cancel.as_ref(),
        }
    }

    pub fn set_session_identity(&mut self, session_id: String, session_dir: PathBuf) {
        self.set_session_id(session_id);
        self.set_session_dir(session_dir);
    }

    pub fn set_session_id(&mut self, session_id: String) {
        self.telemetry.session_id = session_id;
    }

    pub fn set_session_dir(&mut self, session_dir: PathBuf) {
        self.telemetry.session_dir = session_dir;
    }

    pub fn set_model(&mut self, model: impl Into<String>) {
        self.telemetry.model = model.into();
    }

    pub fn set_context_window(&mut self, context_window: usize) {
        self.telemetry.context_window = context_window;
    }

    pub fn set_turn_cap(&mut self, turn_cap: u32) {
        self.telemetry.turn_cap = turn_cap;
    }

    pub fn update_limits(
        &mut self,
        model: impl Into<String>,
        context_window: usize,
        turn_cap: u32,
    ) {
        self.telemetry.model = model.into();
        self.telemetry.context_window = context_window;
        self.telemetry.turn_cap = turn_cap;
    }

    pub fn set_runtime(&mut self, runtime: AgentRuntime) {
        self.runtime = Some(runtime);
    }

    pub fn runtime_mut(&mut self) -> Option<&mut AgentRuntime> {
        self.runtime.as_mut()
    }

    pub fn note_skill(&mut self, name: impl Into<String>, source: &str) {
        record_skill(&mut self.telemetry.skills, name, source);
    }

    pub fn note_job_state(&mut self, state: JobState) -> bool {
        let (status, terminal) = match state {
            JobState::Running => (TabStatus::Running, false),
            JobState::Done => (TabStatus::Done, true),
            JobState::Failed => (TabStatus::Failed, true),
        };
        if !self.job_finished && !self.followup_started && !self.is_running() {
            self.set_status(status);
        }
        self.job_finished |= terminal;
        terminal
    }

    pub fn defer_auto_close(&mut self) -> bool {
        if self.auto_close_deferred {
            false
        } else {
            self.auto_close_deferred = true;
            true
        }
    }

    pub fn clear_auto_close_deferral(&mut self) {
        self.auto_close_deferred = false;
    }

    pub fn set_dispatch_pending(&mut self, pending: bool) {
        self.pending_dispatch = pending;
    }

    fn is_running(&self) -> bool {
        self.cancel.is_some()
    }

    /// Starts a new turn on this tab: marks running and anchors the measured
    /// elapsed window at `now`.
    pub fn begin_turn(&mut self, now: Instant) {
        self.run_started = Some(now);
        self.set_status(TabStatus::Running);
    }

    pub fn admit_turn(&mut self, cancel: CancellationToken, now: Instant) {
        self.interrupted = false;
        self.compacting = false;
        self.status_before_compaction = None;
        self.followup_started = true;
        self.cancel = Some(cancel);
        self.begin_turn(now);
    }

    /// Starts manual compaction: marks the tab busy and running under the
    /// same cancellation slot as a turn, but does not start a turn or anchor
    /// elapsed time.
    pub fn admit_compaction(&mut self, cancel: CancellationToken) {
        self.interrupted = false;
        self.compacting = true;
        self.status_before_compaction = Some(self.status);
        self.cancel = Some(cancel);
        self.set_status(TabStatus::Running);
    }

    /// Ends manual compaction, clearing the cancellation slot and restoring
    /// the pre-compaction status unless an error changed it.
    pub fn finish_compaction(&mut self) {
        self.cancel = None;
        self.compacting = false;
        self.interrupted = false;
        if self.status == TabStatus::Running {
            if let Some(previous) = self.status_before_compaction.take() {
                self.set_status(previous);
            }
        }
        self.status_before_compaction = None;
    }

    /// Subagent adoption keeps the elapsed anchor unset until usage arrives.
    pub fn adopt_running_turn(&mut self, cancel: CancellationToken) {
        self.compacting = false;
        self.status_before_compaction = None;
        self.cancel = Some(cancel);
        self.set_status(TabStatus::Running);
    }

    pub fn interrupt_turn(&mut self) -> bool {
        let Some(cancel) = self.cancel.clone() else {
            return false;
        };
        cancel.cancel();
        self.interrupted = true;
        true
    }

    pub fn cancel_for_close(&mut self) -> bool {
        let Some(cancel) = self.cancel.clone() else {
            return false;
        };
        cancel.cancel();
        self.queue.clear();
        self.pending_dispatch = false;
        true
    }

    pub fn submit_message(&mut self, text: &str, attachments: Vec<Attachment>) -> usize {
        self.clear_welcome();
        let body = user_block_body(text, &attachments);
        self.push_block_with_attachments(BlockKind::User, body, attachments)
    }

    /// Appends a plain user message block.
    pub fn push_user_message(&mut self, text: impl Into<String>) -> usize {
        self.push_block(BlockKind::User, text)
    }

    pub fn queue_message(&mut self, message: QueuedMessage) -> QueuedSummary {
        let images = message.attachments.len();
        self.queue.push_back(message);
        QueuedSummary {
            pending: self.queue.len(),
            images,
        }
    }

    /// Restores a failed dispatch at the front of this tab's queue.
    pub fn requeue_front(&mut self, message: QueuedMessage) {
        self.queue.push_front(message);
    }

    /// Applies one agent turn event to this tab and returns the app-level
    /// effects the shell still needs to perform.
    pub fn apply_event(
        &mut self,
        event: AgentEvent,
        now: Instant,
        runtime_turns: Option<u32>,
    ) -> TabEventOutcome {
        let mut outcome = TabEventOutcome::default();
        match event {
            AgentEvent::Status(text) => {
                outcome.status = Some(TabEventStatus::Info(text));
            }
            AgentEvent::TurnStarted(turn) => {
                self.telemetry.turns_used = turn;
                self.telemetry.last_turn_input_tokens = None;
                self.telemetry.last_turn_output_tokens = None;
            }
            AgentEvent::TextDelta(delta) => {
                self.append_delta(&delta);
                outcome.scroll = true;
            }
            AgentEvent::AssistantComplete(text) => {
                if let Some(block_index) = self.commit_assistant(&text) {
                    outcome.assistant = Some(CompletedAssistant { block_index, text });
                }
                outcome.scroll = true;
            }
            AgentEvent::ToolCallStarted {
                call_id,
                command,
                description,
                timeout_secs,
            } => {
                self.start_tool_call_with_description(call_id, command, description, timeout_secs);
                outcome.scroll = true;
            }
            AgentEvent::ToolCallFinished {
                call_id,
                outcome: finished,
            } => {
                self.finish_tool_call(&call_id, finished);
                outcome.scroll = true;
            }
            AgentEvent::Usage(usage) => {
                self.record_usage(usage, UsagePurpose::Normal, now);
            }
            AgentEvent::UsageWithPurpose { usage, purpose } => {
                self.record_usage(usage, purpose, now);
            }
            AgentEvent::Error(message) => {
                self.record_error(message.clone());
                outcome.status = Some(TabEventStatus::Error(message));
                outcome.scroll = true;
            }
            AgentEvent::Notice(message) => {
                if message == INTERRUPTED_NOTICE {
                    outcome.interrupted = true;
                }
                self.record_notice(message.clone());
                outcome.status = Some(TabEventStatus::Notice(message));
                outcome.scroll = true;
            }
            AgentEvent::Done => {
                if self.compacting {
                    self.finish_compaction();
                    outcome.compaction_finished = true;
                } else {
                    if let Some(turns) = runtime_turns {
                        self.telemetry.turns_used = turns;
                    }
                    self.refresh_elapsed(now);
                    self.cancel = None;
                    self.finish_turn();
                    let queued = self.queue.pop_front();
                    if let Some(message) = &queued {
                        self.push_block_with_attachments(
                            BlockKind::User,
                            user_block_body(&message.text, &message.attachments),
                            message.attachments.clone(),
                        );
                    }
                    outcome.queued = queued;
                    outcome.turn_finished = true;
                }
                outcome.scroll = true;
            }
        }
        outcome
    }

    fn refresh_elapsed(&mut self, now: Instant) {
        if let Some(started) = self.run_started {
            self.telemetry.elapsed = Some(now.saturating_duration_since(started));
        }
    }

    fn record_usage(&mut self, usage: Usage, purpose: UsagePurpose, now: Instant) {
        if !self.compacting {
            self.run_started.get_or_insert(now);
            self.refresh_elapsed(now);
        }
        self.telemetry.usage_reported = true;
        self.telemetry.tokens_in = self.telemetry.tokens_in.saturating_add(usage.input_tokens);
        self.telemetry.tokens_out = self
            .telemetry
            .tokens_out
            .saturating_add(usage.output_tokens);
        if let Some(cached) = usage.cached_tokens {
            self.telemetry.cached_tokens = Some(
                self.telemetry
                    .cached_tokens
                    .unwrap_or(0)
                    .saturating_add(cached),
            );
        }
        if let Some(cost) = crate::pricing::estimate_cost(&self.telemetry.model, &usage) {
            self.telemetry.model_cost += cost;
        }
        if purpose == UsagePurpose::Normal && !self.compacting {
            self.telemetry.context_used =
                usage.input_tokens.saturating_add(usage.output_tokens) as usize;
            self.telemetry.last_turn_input_tokens = Some(
                self.telemetry
                    .last_turn_input_tokens
                    .unwrap_or(0)
                    .saturating_add(usage.input_tokens),
            );
            self.telemetry.last_turn_output_tokens = Some(
                self.telemetry
                    .last_turn_output_tokens
                    .unwrap_or(0)
                    .saturating_add(usage.output_tokens),
            );
        }
    }

    #[cfg(test)]
    pub(crate) fn set_cancel_for_test(&mut self, cancel: Option<CancellationToken>) {
        self.cancel = cancel;
    }

    #[cfg(test)]
    pub(crate) fn seed_telemetry(&mut self, seed: TelemetrySeed) {
        self.telemetry.tokens_in = seed.tokens_in;
        self.telemetry.tokens_out = seed.tokens_out;
        self.telemetry.last_turn_input_tokens = Some(seed.tokens_in);
        self.telemetry.last_turn_output_tokens = Some(seed.tokens_out);
        self.telemetry.cached_tokens = seed.cached_tokens;
        self.telemetry.context_used = seed.context_used;
        self.telemetry.turns_used = seed.turns_used;
        self.telemetry.elapsed = Some(seed.elapsed);
        self.telemetry.usage_reported = true;
    }

    fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// Appends a block without advancing the revision; callers bump once after
    /// all related state for the operation is in place.
    fn push_raw_block(&mut self, kind: BlockKind, body: impl Into<String>) -> usize {
        let index = self.blocks.len();
        self.blocks.push(TranscriptBlock {
            kind,
            body: body.into(),
        });
        index
    }

    fn has_welcome_first(&self) -> bool {
        self.blocks
            .first()
            .is_some_and(|block| block.kind == BlockKind::Welcome)
    }

    /// Appends one block and advances the render revision.
    pub fn push_block(&mut self, kind: BlockKind, body: impl Into<String>) -> usize {
        self.push_block_with_attachments(kind, body, Vec::new())
    }

    /// Appends one block with attachments recorded against its index.
    pub fn push_block_with_attachments(
        &mut self,
        kind: BlockKind,
        body: impl Into<String>,
        attachments: Vec<Attachment>,
    ) -> usize {
        let index = self.push_raw_block(kind, body);
        if !attachments.is_empty() {
            self.block_attachments.insert(index, attachments);
        }
        self.bump();
        index
    }

    /// Clears the welcome landing block and its attachments when it is still
    /// the first block, so the first real message replaces it.
    pub fn clear_welcome(&mut self) -> bool {
        if !self.has_welcome_first() {
            return false;
        }
        self.blocks.clear();
        self.block_attachments.clear();
        self.bump();
        true
    }

    /// Removes the first block and rebases state keyed by block index.
    pub fn remove_first_block(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        self.blocks.remove(0);
        // Keep index-keyed state aligned after the shift; stale index 0 entries
        // are dropped rather than saturating back onto block 0.
        self.block_attachments = self
            .block_attachments
            .drain()
            .filter_map(|(index, attachments)| index.checked_sub(1).map(|i| (i, attachments)))
            .collect();
        self.tool_cards = self
            .tool_cards
            .drain()
            .filter_map(|(index, card)| index.checked_sub(1).map(|i| (i, card)))
            .collect();
        self.tool_blocks = self
            .tool_blocks
            .drain()
            .filter_map(|(call_id, index)| index.checked_sub(1).map(|i| (call_id, i)))
            .collect();
        self.expanded_calls = self
            .expanded_calls
            .drain()
            .filter_map(|key| {
                let Some(index) = key.strip_prefix("block:") else {
                    return Some(key);
                };
                let Ok(index) = index.parse::<usize>() else {
                    return Some(key);
                };
                index.checked_sub(1).map(|i| format!("block:{i}"))
            })
            .collect();
        self.bump();
        true
    }

    /// Clears every block and its index-keyed transcript state.
    pub fn clear_transcript(&mut self) {
        let changed = !self.blocks.is_empty()
            || !self.tool_blocks.is_empty()
            || !self.tool_cards.is_empty()
            || !self.block_attachments.is_empty();
        self.blocks.clear();
        self.tool_blocks.clear();
        self.tool_cards.clear();
        self.block_attachments.clear();
        if changed {
            self.bump();
        }
    }

    /// Appends streamed assistant text. The text stays pending until
    /// [`Self::commit_assistant`].
    pub fn append_delta(&mut self, delta: &str) {
        if delta.is_empty() && self.streaming.is_some() {
            return;
        }
        self.streaming
            .get_or_insert_with(String::new)
            .push_str(delta);
        self.bump();
    }

    /// Commits an assistant message: clears streaming text, appends the
    /// completed block when non-empty, records its activity, and returns the
    /// new block index for attachments.
    pub fn commit_assistant(&mut self, text: &str) -> Option<usize> {
        let changed = self.streaming.is_some() || !text.is_empty();
        self.streaming = None;
        let index = if text.is_empty() {
            None
        } else {
            let index = self.push_raw_block(BlockKind::Assistant, text);
            self.note_activity(text);
            Some(index)
        };
        if changed {
            self.bump();
        }
        index
    }

    /// Records the start of a bash tool call and its live status card.
    pub fn start_tool_call(
        &mut self,
        call_id: impl Into<String>,
        command: impl Into<String>,
        timeout_secs: u64,
    ) -> usize {
        self.start_tool_call_with_description(call_id, command, "", timeout_secs)
    }

    pub fn start_tool_call_with_description(
        &mut self,
        call_id: impl Into<String>,
        command: impl Into<String>,
        description: impl Into<String>,
        timeout_secs: u64,
    ) -> usize {
        let call_id = call_id.into();
        let command = command.into();
        let block_index = self.push_raw_block(
            BlockKind::Tool,
            format!("$ {command}\n  running · timeout {timeout_secs}s"),
        );
        self.tool_blocks.insert(call_id.clone(), block_index);
        self.last_activity = Some(command.lines().next().unwrap_or_default().to_string());
        self.tool_cards.insert(
            block_index,
            ToolCard::new(call_id, command, timeout_secs).with_description(description),
        );
        self.bump();
        block_index
    }

    /// Inserts a pre-built tool card as a tool block (test fixture helper for
    /// deterministic replay-style rendering fixtures).
    #[cfg(test)]
    pub(crate) fn push_tool_card(&mut self, card: ToolCard, body: impl Into<String>) -> usize {
        let index = self.push_raw_block(BlockKind::Tool, body);
        self.tool_cards.insert(index, card);
        self.bump();
        index
    }

    /// Records a tool call's completion, updating its card, block body, and
    /// retry record.
    pub fn finish_tool_call(&mut self, call_id: &str, outcome: BashOutcome) {
        let Some(block_index) = self.tool_blocks.remove(call_id) else {
            return;
        };
        let mut command = String::new();
        if let Some(card) = self.tool_cards.get_mut(&block_index) {
            card.finish(outcome.clone());
            command = card.command.clone();
        }
        if let Some(block) = self.blocks.get_mut(block_index) {
            block.body = tool_block_body(&command, &outcome);
        }
        if !command.is_empty() && tool_call_failed(&outcome) {
            self.retry_calls.insert(
                call_id.to_string(),
                RetryCall::new(call_id, command, outcome),
            );
        } else {
            self.retry_calls.remove(call_id);
        }
        self.bump();
    }

    /// Records attachment metadata against an existing block.
    pub fn attach_to_block(&mut self, block_index: usize, attachments: Vec<Attachment>) {
        self.block_attachments.insert(block_index, attachments);
        self.bump();
    }

    /// Expands one collapsible call/block key. Returns whether it changed.
    pub fn expand_call(&mut self, key: impl Into<String>) -> bool {
        if self.expanded_calls.insert(key.into()) {
            self.bump();
            true
        } else {
            false
        }
    }

    /// Collapses one collapsible call/block key. Returns whether it changed.
    pub fn collapse_call(&mut self, key: &str) -> bool {
        if self.expanded_calls.remove(key) {
            self.bump();
            true
        } else {
            false
        }
    }

    /// Records a failed call's retry data, keyed by provider call id (test
    /// fixture helper; production writes retries through `finish_tool_call`).
    #[cfg(test)]
    pub(crate) fn record_retry(&mut self, retry: RetryCall) {
        self.retry_calls.insert(retry.call_id.clone(), retry);
        self.bump();
    }

    /// Pops only a matching trailing user block; index-keyed maps and revision
    /// stay unchanged.
    pub fn restore_failed_submit(&mut self, prompt: &str) -> bool {
        let matches = self
            .blocks
            .last()
            .is_some_and(|block| block.kind == BlockKind::User && block.body == prompt);
        if matches {
            self.blocks.pop();
            true
        } else {
            false
        }
    }

    /// Records status; identical status is a no-op.
    pub fn set_status(&mut self, status: TabStatus) {
        if self.status != status {
            self.status = status;
            self.bump();
        }
    }

    /// Records a provider/harness error block and marks the tab failed.
    pub fn record_error(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.status = TabStatus::Failed;
        self.push_raw_block(BlockKind::Error, message.clone());
        self.note_activity(&message);
        self.bump();
    }

    /// Records a notice block and its activity.
    pub fn record_notice(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.push_raw_block(BlockKind::Notice, message.clone());
        self.note_activity(&message);
        self.bump();
    }

    /// Marks the turn finished while preserving a sticky failed marker.
    pub fn finish_turn(&mut self) {
        if self.status != TabStatus::Failed && self.status != TabStatus::Done {
            self.status = TabStatus::Done;
            self.bump();
        }
    }

    /// Records the first non-empty line of a block as this tab's activity.
    fn note_activity(&mut self, body: &str) {
        if let Some(line) = body.lines().find(|line| !line.trim().is_empty()) {
            self.last_activity = Some(line.trim().to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentParams, ProviderFactory};
    use crate::attachment::AttachmentOrigin;
    use crate::config::Config;
    use crate::sandbox::{Posture, Sandbox};
    use crate::session::Session;
    use crate::subagent::SubagentTabInfo;
    use std::path::PathBuf;
    use std::sync::{Arc, RwLock};
    use std::time::Duration;

    fn outcome(exit_code: i32) -> BashOutcome {
        BashOutcome {
            exit_code: Some(exit_code),
            signal: None,
            output: format!("exit code: {exit_code}\n\noutput line"),
            inline: true,
            path: Some(PathBuf::from("/tmp/out.log")),
            bytes: 11,
            lines: 1,
            truncated: false,
            timed_out: false,
            interrupted: false,
            elapsed: Duration::ZERO,
        }
    }

    fn attachment(id: &str) -> Attachment {
        Attachment {
            id: id.to_string(),
            mime: "image/png".to_string(),
            bytes: 123,
            width: 10,
            height: 10,
            path: PathBuf::from(format!("/tmp/{id}.png")),
            origin: AttachmentOrigin::Paste,
            animated: false,
            note: None,
        }
    }

    #[test]
    fn streaming_accumulates_and_completion_commits_a_block() {
        let mut session = TabSession::new();
        session.append_delta("# Heading\n\n");
        session.append_delta("body");
        let snapshot = session.snapshot();
        assert_eq!(snapshot.streaming, Some("# Heading\n\nbody"));
        assert!(snapshot.blocks.is_empty());

        let index = session.commit_assistant("# Heading\n\nbody");
        assert_eq!(index, Some(0));
        let snapshot = session.snapshot();
        assert_eq!(snapshot.streaming, None);
        assert_eq!(snapshot.blocks.len(), 1);
        assert_eq!(snapshot.blocks[0].kind, BlockKind::Assistant);
        assert_eq!(snapshot.blocks[0].body, "# Heading\n\nbody");
        assert_eq!(snapshot.activity_line(), Some("# Heading"));
    }

    #[test]
    fn empty_assistant_completion_clears_streaming_without_adding_a_block() {
        let mut session = TabSession::new();
        session.append_delta("partial");
        let revision = session.snapshot().revision;
        assert_eq!(session.commit_assistant(""), None);
        let snapshot = session.snapshot();
        assert_eq!(snapshot.streaming, None);
        assert!(snapshot.blocks.is_empty());
        assert!(snapshot.revision > revision);

        let settled = snapshot.revision;
        assert_eq!(session.commit_assistant(""), None);
        assert_eq!(
            session.snapshot().revision,
            settled,
            "no-op completion must not advance the revision"
        );
    }

    #[test]
    fn tool_calls_track_running_card_and_failed_retry() {
        let mut session = TabSession::new();
        session.start_tool_call("call-1", "false\necho", 30);
        let snapshot = session.snapshot();
        assert!(snapshot.has_active_tool_calls());
        assert_eq!(snapshot.activity_line(), Some("false"));
        let card = snapshot.tool_cards.get(&0).unwrap();
        assert!(card.is_running());
        assert_eq!(card.command, "false\necho");

        session.finish_tool_call("call-1", outcome(101));
        let snapshot = session.snapshot();
        assert!(!snapshot.has_active_tool_calls());
        assert!(snapshot.blocks[0].body.contains("exit 101"));
        assert!(!snapshot.tool_cards.get(&0).unwrap().is_running());
        assert!(snapshot.can_retry("call-1"));
        let retry = snapshot.retry_call("call-1").unwrap();
        assert_eq!(retry.command, "false\necho");
        assert_eq!(retry.summary(), "exit 101");

        session.start_tool_call("call-2", "true", 30);
        session.finish_tool_call("call-2", outcome(0));
        assert!(!session.snapshot().can_retry("call-2"));
        assert!(session.snapshot().can_retry("call-1"));

        let revision = session.snapshot().revision;
        session.finish_tool_call("unknown-call", outcome(0));
        assert_eq!(
            session.snapshot().revision,
            revision,
            "unknown tool completion is a no-op"
        );
    }

    #[test]
    fn record_retry_is_visible_through_snapshot_and_advances_revision() {
        let mut session = TabSession::new();
        let retry = RetryCall::new("call-1", "cargo test", outcome(101));
        let before = session.snapshot().revision;
        session.record_retry(retry);
        let snapshot = session.snapshot();
        assert!(snapshot.revision > before);
        assert!(snapshot.can_retry("call-1"));
        let stored = snapshot.retry_call("call-1").unwrap();
        assert_eq!(stored.command, "cargo test");
        assert_eq!(stored.summary(), "exit 101");
        assert!(snapshot.retry_call("missing").is_none());
    }

    #[test]
    fn attachments_are_keyed_by_block_and_findable_by_id() {
        let mut session = TabSession::new();
        let before = session.snapshot().revision;
        let index =
            session.push_block_with_attachments(BlockKind::User, "look", vec![attachment("img-1")]);
        assert_eq!(index, 0);
        let snapshot = session.snapshot();
        assert!(snapshot.revision > before);
        assert_eq!(
            snapshot.block_attachments.get(&index).unwrap()[0].id,
            "img-1"
        );
        assert_eq!(snapshot.find_attachment("img-1").unwrap().id, "img-1");
        assert!(snapshot.find_attachment("missing").is_none());

        session.attach_to_block(index, vec![attachment("img-2")]);
        let snapshot = session.snapshot();
        assert_eq!(snapshot.find_attachment("img-2").unwrap().id, "img-2");
        assert!(snapshot.find_attachment("img-1").is_none());
    }

    #[test]
    fn expansion_changes_revision_only_when_the_set_changes() {
        let mut session = TabSession::new();
        let before = session.snapshot().revision;
        assert!(session.expand_call("call-1"));
        assert!(session.snapshot().is_expanded("call-1"));
        let expanded_revision = session.snapshot().revision;
        assert!(expanded_revision > before);
        assert!(!session.expand_call("call-1"));
        assert_eq!(session.snapshot().revision, expanded_revision);
        assert!(session.collapse_call("call-1"));
        assert!(!session.snapshot().is_expanded("call-1"));
        assert!(!session.collapse_call("call-1"));
    }

    #[test]
    fn activity_falls_back_to_newest_nonempty_block_or_streaming_text() {
        let mut session = TabSession::new();
        session.push_block(BlockKind::User, "\n first line \nsecond");
        assert_eq!(session.snapshot().activity_line(), Some("first line"));
        session.push_block(BlockKind::Notice, "   ");
        assert_eq!(session.snapshot().activity_line(), Some("first line"));
        session.append_delta("\n streamed line");
        assert_eq!(
            session.snapshot().activity_line(),
            Some("first line"),
            "tracked activity wins over derived fallback"
        );

        let mut fresh = TabSession::new();
        fresh.append_delta("\n streamed line");
        assert_eq!(fresh.snapshot().activity_line(), Some("streamed line"));
    }

    #[test]
    fn status_progression_and_errors_drive_revision_and_snapshot() {
        let mut session = TabSession::new();
        let initial = session.snapshot().revision;
        assert_eq!(session.snapshot().status, TabStatus::Idle);
        session.set_status(TabStatus::Running);
        assert_eq!(session.snapshot().status, TabStatus::Running);
        let running = session.snapshot().revision;
        assert!(running > initial);
        session.set_status(TabStatus::Running);
        assert_eq!(
            session.snapshot().revision,
            running,
            "identical status is a no-op"
        );

        session.record_error("boom\nmore");
        let snapshot = session.snapshot();
        assert_eq!(snapshot.status, TabStatus::Failed);
        assert_eq!(snapshot.blocks.last().unwrap().kind, BlockKind::Error);
        assert_eq!(snapshot.activity_line(), Some("boom"));
        let failed = snapshot.revision;
        assert!(failed > running);

        session.finish_turn();
        let snapshot = session.snapshot();
        assert_eq!(snapshot.status, TabStatus::Failed, "failure is sticky");
        assert_eq!(
            snapshot.revision, failed,
            "finishing an already failed turn is a no-op"
        );

        session.set_status(TabStatus::Running);
        let running = session.snapshot().revision;
        session.finish_turn();
        let done_revision = session.snapshot().revision;
        assert_eq!(session.snapshot().status, TabStatus::Done);
        assert!(done_revision > running);
        session.finish_turn();
        assert_eq!(session.snapshot().revision, done_revision);
    }

    #[test]
    fn welcome_clear_replaces_placeholder_and_marks_revision() {
        let mut session = TabSession::new();
        let index = session.push_block(BlockKind::Welcome, "welcome");
        session.attach_to_block(index, vec![attachment("img")]);
        assert!(session.snapshot().is_welcome());
        let before = session.snapshot().revision;
        assert!(session.clear_welcome());
        assert!(!session.snapshot().is_welcome());
        assert!(session.snapshot().revision > before);
        assert!(session.snapshot().blocks.is_empty());
        assert!(session.snapshot().block_attachments.is_empty());

        let revision = session.snapshot().revision;
        assert!(!session.clear_welcome());
        assert_eq!(session.snapshot().revision, revision);
    }

    #[test]
    fn clear_welcome_leaves_other_state_untouched_like_legacy_clear() {
        let mut session = TabSession::new();
        session.push_block(BlockKind::Welcome, "welcome");
        let tool_card = ToolCard::new("call-1", "true", 30);
        session.push_tool_card(tool_card, String::new());
        session.expand_call("call-1");
        assert!(session.clear_welcome());
        let snapshot = session.snapshot();
        assert!(snapshot.blocks.is_empty());
        assert!(snapshot.tool_cards.contains_key(&1));
        assert!(snapshot.is_expanded("call-1"));
    }

    #[test]
    fn remove_first_block_rebases_index_keyed_state_without_saturating() {
        let mut session = TabSession::new();
        session.start_tool_call("call-first", "echo first", 30);
        session.attach_to_block(0, vec![attachment("drop-me")]);
        session.push_block_with_attachments(BlockKind::User, "look", vec![attachment("keep-me")]);
        session.start_tool_call("call-second", "echo second", 30);
        session.expand_call("block:0");
        session.expand_call("block:2");
        session.expand_call("block:not-a-number");
        session.expand_call("call-first");

        let before = session.snapshot().revision;
        assert!(session.remove_first_block());
        let snapshot = session.snapshot();
        assert!(snapshot.revision > before);
        assert_eq!(snapshot.blocks.len(), 2);
        // Index 0 maps were dropped; the old block 1 is now block 0.
        assert_eq!(snapshot.find_attachment("keep-me").unwrap().id, "keep-me");
        assert!(snapshot.find_attachment("drop-me").is_none());
        assert!(snapshot.block_attachments.contains_key(&0));
        assert!(!snapshot.tool_cards.contains_key(&0));
        assert!(snapshot.tool_cards.contains_key(&1));
        assert_eq!(snapshot.tool_cards.get(&1).unwrap().call_id, "call-second");
        assert_eq!(snapshot.active_tool_calls, 1);
        // block:0 dropped, block:* shifted down, call-id keys preserved.
        assert!(!snapshot.is_expanded("block:0"));
        assert!(snapshot.is_expanded("block:1"));
        assert!(snapshot.is_expanded("block:not-a-number"));
        assert!(snapshot.is_expanded("call-first"));
        assert_eq!(snapshot.blocks[0].body, "look");
    }

    #[test]
    fn remove_first_block_ignores_empty_session() {
        let mut session = TabSession::new();
        let revision = session.snapshot().revision;
        assert!(!session.remove_first_block());
        assert_eq!(session.snapshot().revision, revision);
    }

    #[test]
    fn restore_failed_submit_matches_legacy_pop_only_behavior() {
        let mut session = TabSession::new();
        let index =
            session.push_block_with_attachments(BlockKind::User, "prompt", vec![attachment("img")]);
        let revision = session.snapshot().revision;
        assert!(!session.restore_failed_submit("other"));
        assert_eq!(session.snapshot().revision, revision);
        assert!(session.restore_failed_submit("prompt"));
        assert!(session.snapshot().blocks.is_empty());
        assert!(
            session.snapshot().block_attachments.contains_key(&index),
            "legacy restore popped only the block"
        );
        assert_eq!(
            session.snapshot().revision,
            revision,
            "legacy restore did not bump revision"
        );
    }

    #[test]
    fn clear_transcript_clears_blocks_and_index_keyed_state() {
        let mut session = TabSession::new();
        session.start_tool_call("call-1", "true", 30);
        session.attach_to_block(0, vec![attachment("img")]);
        let before = session.snapshot().revision;
        session.clear_transcript();
        let snapshot = session.snapshot();
        assert!(snapshot.revision > before);
        assert!(snapshot.blocks.is_empty());
        assert!(snapshot.tool_cards.is_empty());
        assert!(snapshot.block_attachments.is_empty());
        assert!(!snapshot.has_active_tool_calls());

        let revision = snapshot.revision;
        session.clear_transcript();
        assert_eq!(session.snapshot().revision, revision);
    }

    #[test]
    fn status_event_returns_info_status_without_mutating_transcript() {
        let mut session = TabSession::new();
        let revision = session.snapshot().revision;
        let outcome = session.apply_event(
            AgentEvent::Status("thinking".to_string()),
            Instant::now(),
            None,
        );
        assert_eq!(
            outcome,
            TabEventOutcome {
                status: Some(TabEventStatus::Info("thinking".to_string())),
                ..TabEventOutcome::default()
            }
        );
        assert_eq!(session.snapshot().revision, revision);
    }

    #[test]
    fn turn_started_updates_the_turn_total() {
        let mut session = TabSession::new();
        let outcome = session.apply_event(AgentEvent::TurnStarted(3), Instant::now(), None);
        assert_eq!(outcome, TabEventOutcome::default());
        assert_eq!(session.snapshot().telemetry().turns_used, 3);
    }

    #[test]
    fn text_delta_and_assistant_complete_apply_streaming_events() {
        let mut session = TabSession::new();
        let delta = session.apply_event(
            AgentEvent::TextDelta("partial ".to_string()),
            Instant::now(),
            None,
        );
        assert!(delta.scroll);
        assert_eq!(delta.status, None);
        assert_eq!(session.snapshot().streaming, Some("partial "));

        let complete = session.apply_event(
            AgentEvent::AssistantComplete("partial answer".to_string()),
            Instant::now(),
            None,
        );
        assert!(complete.scroll);
        assert_eq!(
            complete.assistant,
            Some(CompletedAssistant {
                block_index: 0,
                text: "partial answer".to_string(),
            })
        );
        let snapshot = session.snapshot();
        assert_eq!(snapshot.streaming, None);
        assert_eq!(snapshot.blocks[0].body, "partial answer");
        assert_eq!(snapshot.activity_line(), Some("partial answer"));
    }

    #[test]
    fn tool_started_event_carries_description_to_the_live_card() {
        let mut session = TabSession::new();
        session.apply_event(
            AgentEvent::ToolCallStarted {
                call_id: "call-1".to_string(),
                command: "git reset --hard origin/main".to_string(),
                description: "Discard all local changes and match remote main".to_string(),
                timeout_secs: 30,
            },
            Instant::now(),
            None,
        );
        let snapshot = session.snapshot();
        let card = snapshot.tool_cards.get(&0).unwrap();
        assert_eq!(card.command, "git reset --hard origin/main");
        assert_eq!(
            card.description,
            "Discard all local changes and match remote main"
        );
    }

    #[test]
    fn tool_events_apply_cards_retries_and_activity() {
        let mut session = TabSession::new();
        let started = session.apply_event(
            AgentEvent::ToolCallStarted {
                call_id: "call-1".to_string(),
                command: "false\necho".to_string(),
                description: String::new(),
                timeout_secs: 30,
            },
            Instant::now(),
            None,
        );
        assert!(started.scroll);
        let snapshot = session.snapshot();
        assert!(snapshot.has_active_tool_calls());
        assert_eq!(snapshot.activity_line(), Some("false"));
        assert!(snapshot.tool_cards.get(&0).unwrap().is_running());

        let finished = session.apply_event(
            AgentEvent::ToolCallFinished {
                call_id: "call-1".to_string(),
                outcome: outcome(101),
            },
            Instant::now(),
            None,
        );
        assert!(finished.scroll);
        let snapshot = session.snapshot();
        assert!(!snapshot.has_active_tool_calls());
        assert!(snapshot.blocks[0].body.contains("exit 101"));
        assert!(snapshot.can_retry("call-1"));
        assert_eq!(snapshot.retry_call("call-1").unwrap().summary(), "exit 101");
    }

    #[test]
    fn error_and_notice_events_return_status_scroll_and_interruption() {
        let mut session = TabSession::new();
        let error = session.apply_event(
            AgentEvent::Error("boom\nsecond line".to_string()),
            Instant::now(),
            None,
        );
        assert_eq!(
            error.status,
            Some(TabEventStatus::Error("boom\nsecond line".to_string()))
        );
        assert!(error.scroll);
        assert!(!error.interrupted);
        assert!(!error.turn_finished);
        assert_eq!(session.snapshot().status, TabStatus::Failed);
        assert_eq!(session.snapshot().blocks[0].kind, BlockKind::Error);
        assert_eq!(session.snapshot().activity_line(), Some("boom"));

        let interrupted = session.apply_event(
            AgentEvent::Notice(INTERRUPTED_NOTICE.to_string()),
            Instant::now(),
            None,
        );
        assert!(interrupted.interrupted);
        assert!(interrupted.scroll);
        assert_eq!(
            interrupted.status,
            Some(TabEventStatus::Notice(INTERRUPTED_NOTICE.to_string()))
        );
        assert_eq!(session.snapshot().blocks[1].kind, BlockKind::Notice);
        assert_eq!(session.snapshot().activity_line(), Some(INTERRUPTED_NOTICE));

        let notice = session.apply_event(
            AgentEvent::Notice("turn cap reached".to_string()),
            Instant::now(),
            None,
        );
        assert!(!notice.interrupted);
        assert_eq!(
            notice.status,
            Some(TabEventStatus::Notice("turn cap reached".to_string()))
        );
    }

    #[test]
    fn done_event_finishes_turn_elapsed_and_runtime_turn_total() {
        let start = Instant::now();
        let mut session = TabSession::new();
        session.begin_turn(start);
        assert_eq!(session.snapshot().status, TabStatus::Running);
        session.apply_event(AgentEvent::TurnStarted(2), start, None);
        let outcome = session.apply_event(
            AgentEvent::Done,
            start + Duration::from_millis(1500),
            Some(5),
        );
        assert!(outcome.turn_finished);
        assert!(outcome.scroll);
        assert_eq!(outcome.status, None);
        let snapshot = session.snapshot();
        assert_eq!(snapshot.status, TabStatus::Done);
        assert_eq!(snapshot.telemetry().turns_used, 5);
        assert_eq!(
            snapshot.telemetry().elapsed,
            Some(Duration::from_millis(1500))
        );
    }

    #[test]
    fn done_event_preserves_a_sticky_failure() {
        let start = Instant::now();
        let mut session = TabSession::new();
        session.begin_turn(start);
        session.apply_event(AgentEvent::Error("boom".to_string()), start, None);
        let outcome = session.apply_event(AgentEvent::Done, start, None);
        assert!(outcome.turn_finished);
        assert_eq!(session.snapshot().status, TabStatus::Failed);
    }

    #[test]
    fn usage_events_accumulate_totals_and_compaction_keeps_the_task_gauge() {
        let start = Instant::now();
        let mut session = TabSession::new();
        session.begin_turn(start);
        let revision = session.snapshot().revision;

        let outcome = session.apply_event(
            AgentEvent::Usage(Usage {
                input_tokens: 1_000,
                output_tokens: 200,
                cached_tokens: Some(100),
            }),
            start + Duration::from_millis(500),
            None,
        );
        assert_eq!(outcome, TabEventOutcome::default());
        let snapshot = session.snapshot();
        assert_eq!(snapshot.telemetry().tokens_in, 1_000);
        assert_eq!(snapshot.telemetry().tokens_out, 200);
        assert_eq!(snapshot.telemetry().cached_tokens, Some(100));
        assert_eq!(snapshot.telemetry().context_used, 1_200);
        assert!(snapshot.telemetry().usage_reported);
        assert_eq!(
            snapshot.telemetry().elapsed,
            Some(Duration::from_millis(500))
        );

        session.apply_event(
            AgentEvent::UsageWithPurpose {
                usage: Usage {
                    input_tokens: 600,
                    output_tokens: 40,
                    cached_tokens: Some(50),
                },
                purpose: UsagePurpose::Compaction,
            },
            start + Duration::from_millis(1_500),
            None,
        );
        let snapshot = session.snapshot();
        assert_eq!(snapshot.telemetry().tokens_in, 1_600);
        assert_eq!(snapshot.telemetry().tokens_out, 240);
        assert_eq!(snapshot.telemetry().cached_tokens, Some(150));
        assert_eq!(
            snapshot.telemetry().context_used,
            1_200,
            "compaction spend must not overwrite the task context gauge"
        );
        assert_eq!(
            snapshot.telemetry().elapsed,
            Some(Duration::from_millis(1_500))
        );
        assert_eq!(
            snapshot.revision, revision,
            "usage does not reparse transcript"
        );

        session.apply_event(
            AgentEvent::UsageWithPurpose {
                usage: Usage {
                    input_tokens: 300,
                    output_tokens: 50,
                    cached_tokens: Some(25),
                },
                purpose: UsagePurpose::Normal,
            },
            start + Duration::from_secs(2),
            None,
        );
        let snapshot = session.snapshot();
        assert_eq!(snapshot.telemetry().tokens_in, 1_900);
        assert_eq!(snapshot.telemetry().tokens_out, 290);
        assert_eq!(snapshot.telemetry().cached_tokens, Some(175));
        assert_eq!(snapshot.telemetry().context_used, 350);
        assert_eq!(snapshot.telemetry().elapsed, Some(Duration::from_secs(2)));
    }

    #[test]
    fn usage_without_cached_tokens_and_without_begin_turn_anchors_at_first_usage() {
        let first = Instant::now();
        let mut session = TabSession::new();
        session.apply_event(
            AgentEvent::Usage(Usage {
                input_tokens: 10,
                output_tokens: 5,
                cached_tokens: None,
            }),
            first,
            None,
        );
        let snapshot = session.snapshot();
        assert_eq!(snapshot.telemetry().cached_tokens, None);
        assert_eq!(snapshot.telemetry().elapsed, Some(Duration::ZERO));
        assert_eq!(snapshot.telemetry().context_used, 15);

        session.apply_event(
            AgentEvent::Usage(Usage {
                input_tokens: 2,
                output_tokens: 1,
                cached_tokens: Some(4),
            }),
            first + Duration::from_secs(3),
            None,
        );
        let snapshot = session.snapshot();
        assert_eq!(snapshot.telemetry().tokens_in, 12);
        assert_eq!(snapshot.telemetry().tokens_out, 6);
        assert_eq!(snapshot.telemetry().cached_tokens, Some(4));
        assert_eq!(snapshot.telemetry().context_used, 3);
        assert_eq!(snapshot.telemetry().elapsed, Some(Duration::from_secs(3)));
    }

    #[test]
    fn every_transcript_mutation_advances_the_render_revision() {
        let mut session = TabSession::new();
        let mut last = session.snapshot().revision;
        let mut assert_advanced = |session: &TabSession, step: &str| {
            let revision = session.snapshot().revision;
            assert!(
                revision > last,
                "{step} must advance the render revision ({last} -> {revision})"
            );
            last = revision;
        };

        session.push_block(BlockKind::User, "prompt");
        assert_advanced(&session, "push_block");
        session.attach_to_block(0, vec![attachment("img")]);
        assert_advanced(&session, "attach_to_block");
        session.append_delta("stream");
        assert_advanced(&session, "append_delta");
        session.commit_assistant("answer");
        assert_advanced(&session, "commit_assistant");
        session.start_tool_call("call", "true", 30);
        assert_advanced(&session, "start_tool_call");
        session.finish_tool_call("call", outcome(0));
        assert_advanced(&session, "finish_tool_call");
        session.expand_call("call");
        assert_advanced(&session, "expand_call");
        session.collapse_call("call");
        assert_advanced(&session, "collapse_call");
        session.record_notice("notice");
        assert_advanced(&session, "record_notice");
        session.record_error("error");
        assert_advanced(&session, "record_error");
        session.set_status(TabStatus::Running);
        assert_advanced(&session, "set_status");
        session.finish_turn();
        assert_advanced(&session, "finish_turn");
        session.clear_transcript();
        assert_advanced(&session, "clear_transcript");
    }

    #[test]
    fn submit_and_queue_preserve_order_image_only_messages_and_summary() {
        let mut session = TabSession::new();
        session.push_block(BlockKind::Welcome, "welcome");
        let index = session.submit_message("first", Vec::new());
        assert_eq!(index, 0);
        let snapshot = session.snapshot();
        assert!(!snapshot.is_welcome());
        assert_eq!(snapshot.blocks[0].kind, BlockKind::User);
        assert_eq!(snapshot.blocks[0].body, "first");

        assert_eq!(
            session.queue_message(QueuedMessage::text("second")),
            QueuedSummary {
                pending: 1,
                images: 0
            }
        );
        let image_only = QueuedMessage {
            text: String::new(),
            attachments: vec![attachment("queued-img")],
        };
        assert_eq!(
            session.queue_message(image_only.clone()),
            QueuedSummary {
                pending: 2,
                images: 1
            }
        );
        let snapshot = session.snapshot();
        assert!(snapshot.has_queued_messages());
        assert_eq!(snapshot.queued_count(), 2);
        assert_eq!(snapshot.queued_front().unwrap().text, "second");

        let restored = QueuedMessage::text("restored");
        session.requeue_front(restored.clone());
        assert_eq!(session.snapshot().queued_front(), Some(&restored));
        assert_eq!(session.snapshot().queued_count(), 3);

        let image_index = session.submit_message("", vec![attachment("only-image")]);
        let snapshot = session.snapshot();
        assert!(snapshot.blocks[image_index].body.contains("[attachment:"));
        assert_eq!(
            snapshot.block_attachments.get(&image_index).unwrap()[0].id,
            "only-image"
        );
    }

    #[test]
    fn done_event_drains_next_queued_message_and_clears_cancellation() {
        let start = Instant::now();
        let mut session = TabSession::new();
        let cancel = CancellationToken::new();
        session.admit_turn(cancel.clone(), start);
        session.push_user_message("first");
        let queued_image = attachment("follow-up-img");
        let second = QueuedMessage {
            text: "second".to_string(),
            attachments: vec![queued_image.clone()],
        };
        session.queue_message(second.clone());
        session.queue_message(QueuedMessage::text("third"));
        assert!(session.snapshot().is_running());

        let outcome = session.apply_event(
            AgentEvent::Done,
            start + Duration::from_millis(800),
            Some(2),
        );
        assert!(outcome.turn_finished);
        assert_eq!(outcome.queued, Some(second));
        let snapshot = session.snapshot();
        assert_eq!(snapshot.status, TabStatus::Done);
        assert!(!snapshot.is_running());
        assert!(!snapshot.is_cancelled());
        assert_eq!(
            snapshot.telemetry().elapsed,
            Some(Duration::from_millis(800))
        );
        assert_eq!(snapshot.queued_count(), 1);
        assert_eq!(snapshot.queued_front().unwrap().text, "third");
        let block_index = snapshot.blocks.len() - 1;
        assert_eq!(snapshot.blocks[block_index].kind, BlockKind::User);
        assert!(snapshot.blocks[block_index].body.contains("second"));
        assert!(snapshot.blocks[block_index].body.contains("[attachment:"));
        assert_eq!(
            snapshot.block_attachments.get(&block_index).unwrap(),
            &vec![queued_image]
        );
    }

    #[test]
    fn compaction_is_not_a_turn_and_preserves_queue_elapsed_and_status() {
        let start = Instant::now();
        let mut session = TabSession::new();
        let first_cancel = CancellationToken::new();
        session.admit_turn(first_cancel, start);
        session.apply_event(
            AgentEvent::Usage(Usage {
                input_tokens: 100,
                output_tokens: 20,
                cached_tokens: Some(10),
            }),
            start + Duration::from_secs(2),
            None,
        );
        session.apply_event(AgentEvent::Done, start + Duration::from_secs(2), Some(1));
        session.queue_message(QueuedMessage::text("queued follow-up"));
        let before_done = session.snapshot();
        let before_tokens_in = before_done.telemetry().tokens_in;
        let before_tokens_out = before_done.telemetry().tokens_out;
        let before_context = before_done.telemetry().context_used;
        let before_elapsed = before_done.telemetry().elapsed;
        let before_turns = before_done.telemetry().turns_used;
        assert_eq!(before_done.status, TabStatus::Done);

        let compact_cancel = CancellationToken::new();
        session.admit_compaction(compact_cancel.clone());
        let admitted = session.snapshot();
        assert!(admitted.is_running());
        assert_eq!(admitted.status, TabStatus::Running);

        session.apply_event(
            AgentEvent::UsageWithPurpose {
                usage: Usage {
                    input_tokens: 30,
                    output_tokens: 5,
                    cached_tokens: Some(4),
                },
                purpose: UsagePurpose::Compaction,
            },
            start + Duration::from_secs(6),
            None,
        );
        let usage = session.snapshot();
        assert_eq!(usage.telemetry().tokens_in, before_tokens_in + 30);
        assert_eq!(usage.telemetry().tokens_out, before_tokens_out + 5);
        assert_eq!(usage.telemetry().cached_tokens, Some(14));
        assert_eq!(usage.telemetry().context_used, before_context);
        assert_eq!(usage.telemetry().elapsed, before_elapsed);
        assert_eq!(usage.telemetry().turns_used, before_turns);

        let outcome =
            session.apply_event(AgentEvent::Done, start + Duration::from_secs(8), Some(7));
        assert!(!outcome.turn_finished);
        assert!(outcome.compaction_finished);
        assert_eq!(outcome.queued, None);
        let snapshot = session.snapshot();
        assert!(!snapshot.is_running());
        assert!(!snapshot.is_cancelled());
        assert_eq!(snapshot.status, TabStatus::Done);
        assert_eq!(snapshot.queued_count(), 1);
        assert_eq!(snapshot.telemetry().turns_used, before_turns);
        assert_eq!(snapshot.telemetry().elapsed, before_elapsed);
    }

    #[test]
    fn interrupted_compaction_finishes_without_turn_finished_and_keeps_failure_status() {
        let start = Instant::now();
        let mut session = TabSession::new();
        let cancel = CancellationToken::new();
        session.admit_compaction(cancel.clone());
        assert!(session.interrupt_turn());
        assert!(cancel.is_cancelled());

        session.apply_event(
            AgentEvent::Error("compaction failed: compaction interrupted".to_string()),
            start + Duration::from_secs(1),
            None,
        );
        let outcome = session.apply_event(AgentEvent::Done, start + Duration::from_secs(1), None);
        assert!(!outcome.turn_finished);
        assert!(outcome.compaction_finished);
        let snapshot = session.snapshot();
        assert!(!snapshot.is_running());
        assert_eq!(snapshot.status, TabStatus::Failed);
        assert!(!snapshot.interrupted);
    }

    #[test]
    fn interrupted_turns_cancel_tokens_and_stay_marked_until_next_admission() {
        let start = Instant::now();
        let mut session = TabSession::new();
        assert!(!session.interrupt_turn());
        assert!(!session.snapshot().interrupted);

        let first_cancel = CancellationToken::new();
        session.admit_turn(first_cancel.clone(), start);
        assert!(session.snapshot().is_running());
        assert!(session.interrupt_turn());
        assert!(first_cancel.is_cancelled());
        assert!(session.snapshot().is_cancelled());
        assert!(session.snapshot().interrupted);

        session.apply_event(
            AgentEvent::Notice(INTERRUPTED_NOTICE.to_string()),
            start,
            None,
        );
        let done = session.apply_event(AgentEvent::Done, start, None);
        assert!(done.turn_finished);
        assert!(session.snapshot().interrupted, "Done keeps the marker");
        assert!(!session.snapshot().is_running());

        let second_cancel = CancellationToken::new();
        session.admit_turn(second_cancel.clone(), start);
        let snapshot = session.snapshot();
        assert!(!snapshot.interrupted, "new admission clears the marker");
        assert_eq!(snapshot.status, TabStatus::Running);
        assert!(snapshot.is_running());
        assert!(!second_cancel.is_cancelled());
    }

    #[test]
    fn adopted_running_turn_and_cancel_for_close_track_cancellation_and_queue() {
        let start = Instant::now();
        let mut session = TabSession::new();
        let cancel = CancellationToken::new();
        session.adopt_running_turn(cancel.clone());
        let snapshot = session.snapshot();
        assert_eq!(snapshot.status, TabStatus::Running);
        assert!(snapshot.is_running());
        assert_eq!(
            snapshot.telemetry().elapsed,
            None,
            "subagent adoption has no anchor"
        );

        session.queue_message(QueuedMessage::text("queued"));
        assert!(session.cancel_for_close());
        assert!(cancel.is_cancelled());
        assert!(!session.snapshot().has_queued_messages());
        assert!(!session.snapshot().interrupted);

        let mut settled = TabSession::new();
        assert!(!settled.cancel_for_close());
        settled.admit_turn(CancellationToken::new(), start);
        settled.apply_event(AgentEvent::Done, start, None);
        assert!(!settled.cancel_for_close());
    }

    fn spawned_subagent_session() -> (TabSession, CancellationToken) {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let session = Session::create_in(&root.path().join("subagent-session")).unwrap();
        let config = Config::default();
        let sandbox = Arc::new(
            Sandbox::with_brokk_exe(
                &config,
                &workspace,
                session.dir(),
                Posture::Unsafe,
                &std::env::current_exe().unwrap(),
            )
            .unwrap(),
        );
        let provider_factory: ProviderFactory =
            Arc::new(|_, _| Err(anyhow::anyhow!("no provider in tab-session tests")));
        let runtime = AgentRuntime::new(
            AgentParams {
                provider_factory,
                sandbox,
                session: session.clone(),
                config: Arc::new(RwLock::new(config)),
                initial_context: String::new(),
                skills_catalog: String::new(),
            },
            "You are Brokk.",
        );
        let cancel = CancellationToken::new();
        let info = SubagentTabInfo {
            id: "job-1".to_string(),
            name: "worker".to_string(),
            role: "subagent".to_string(),
            prompt: "do the work".to_string(),
            runtime,
            cancel: cancel.clone(),
            session_id: session.id().to_string(),
            session_dir: session.dir().to_path_buf(),
            model: "worker-model".to_string(),
            context_window: 64_000,
            turn_cap: 12,
        };
        (TabSession::from_subagent(info), cancel)
    }

    #[test]
    fn subagent_constructor_carries_spawn_frozen_state_and_prompt() {
        let (session, _cancel) = spawned_subagent_session();
        let snapshot = session.snapshot();
        assert!(snapshot.is_subagent());
        assert!(!snapshot.is_main());
        assert_eq!(snapshot.name, "worker");
        assert_eq!(snapshot.role, "subagent");
        assert_eq!(snapshot.telemetry().model, "worker-model");
        assert_eq!(snapshot.telemetry().context_window, 64_000);
        assert_eq!(snapshot.telemetry().turn_cap, 12);
        assert_eq!(snapshot.job_id(), Some("job-1"));
        assert!(!snapshot.telemetry().session_id.is_empty());
        assert_eq!(snapshot.status, TabStatus::Running);
        assert!(snapshot.is_running());
        assert!(snapshot.runtime().is_some());
        assert!(!snapshot.job_finished());
        assert_eq!(snapshot.blocks.len(), 1);
        assert_eq!(snapshot.blocks[0].kind, BlockKind::User);
        assert_eq!(snapshot.blocks[0].body, "do the work");
    }

    #[test]
    fn job_finish_is_idempotent_and_queued_followup_keeps_running_status() {
        let (mut session, _cancel) = spawned_subagent_session();
        let start = Instant::now();
        session.queue_message(QueuedMessage::text("follow up"));
        let done = session.apply_event(AgentEvent::Done, start, None);
        assert!(done.turn_finished);
        assert_eq!(session.snapshot().status, TabStatus::Done);
        session.admit_turn(CancellationToken::new(), start);

        assert!(session.note_job_state(JobState::Done));
        let snapshot = session.snapshot();
        assert_eq!(
            snapshot.status,
            TabStatus::Running,
            "finished job must not overwrite a started queued follow-up"
        );
        assert!(snapshot.job_finished());
        assert!(session.note_job_state(JobState::Done));
        assert_eq!(session.snapshot().status, TabStatus::Running);
        assert!(session.snapshot().job_finished());

        let mut settled = TabSession::new();
        assert!(settled.note_job_state(JobState::Failed));
        assert_eq!(settled.snapshot().status, TabStatus::Failed);
        assert!(settled.snapshot().is_failed());
        assert!(settled.snapshot().job_finished());
        assert!(settled.note_job_state(JobState::Failed));
        assert_eq!(settled.snapshot().status, TabStatus::Failed);
    }

    #[test]
    fn telemetry_interface_formats_zero_usage_cache_context_elapsed_and_compaction() {
        let start = Instant::now();
        let mut session = TabSession::new();
        session.update_limits("model-x", 200_000, 50);
        session.admit_turn(CancellationToken::new(), start);
        let telemetry = session.snapshot().telemetry();
        assert!(!telemetry.has_usage());
        assert_eq!(telemetry.tokens_in_line(), "—");
        assert_eq!(telemetry.tokens_out_line(), "—");
        assert_eq!(telemetry.cache_line(), "—");
        assert_eq!(telemetry.elapsed_line(), "—");
        assert_eq!(telemetry.context_line(), "Context Window   — / 200.0k");
        assert_eq!(telemetry.context_percent_line(), "—");
        assert_eq!(telemetry.context_left_line(), None);
        assert_eq!(telemetry.turns_ratio(), "0 / 50");
        assert_eq!(telemetry.turns_line(), "Turns / Session Cap   0 / 50");
        assert_eq!(telemetry.last_turn_line(), "last in — · out —");

        session.apply_event(
            AgentEvent::Status("refresh".to_string()),
            start + Duration::from_secs(2),
            None,
        );
        session.apply_event(
            AgentEvent::TurnStarted(4),
            start + Duration::from_secs(2),
            None,
        );
        session.apply_event(
            AgentEvent::Usage(Usage {
                input_tokens: 1_000,
                output_tokens: 200,
                cached_tokens: Some(250),
            }),
            start + Duration::from_secs(2),
            None,
        );
        let telemetry = session.snapshot().telemetry();
        assert!(telemetry.has_usage());
        assert_eq!(telemetry.tokens_in_line(), "1.0k");
        assert_eq!(telemetry.tokens_out_line(), "200");
        assert_eq!(telemetry.cache_hit_percent(), Some(25.0));
        assert_eq!(telemetry.cache_line(), "25.0%");
        assert_eq!(telemetry.cache_fraction(), 0.25);
        assert_eq!(telemetry.context_used, 1_200);
        assert_eq!(telemetry.context_percent(), 0.6);
        assert_eq!(telemetry.context_percent_line(), "0.6%");
        assert_eq!(telemetry.context_fraction(), 0.006);
        assert_eq!(telemetry.context_ratio_line(), "1.2k / 200.0k");
        assert_eq!(telemetry.elapsed_line(), "2.0s");
        assert_eq!(telemetry.last_turn_line(), "last in 1.0k · out 200");
        assert_eq!(telemetry.turns_ratio(), "4 / 50");
        assert_eq!(telemetry.turns_left(), 46);

        session.apply_event(
            AgentEvent::UsageWithPurpose {
                usage: Usage {
                    input_tokens: 600,
                    output_tokens: 40,
                    cached_tokens: Some(50),
                },
                purpose: UsagePurpose::Compaction,
            },
            start + Duration::from_secs(3),
            None,
        );
        let telemetry = session.snapshot().telemetry();
        assert_eq!(telemetry.tokens_in_line(), "1.6k");
        assert_eq!(telemetry.tokens_out_line(), "240");
        assert_eq!(telemetry.context_used, 1_200);
        assert_eq!(telemetry.context_percent_line(), "0.6%");
        assert_eq!(telemetry.elapsed_line(), "3.0s");
        assert_eq!(telemetry.last_turn_line(), "last in 1.0k · out 200");

        session.apply_event(
            AgentEvent::TurnStarted(5),
            start + Duration::from_secs(4),
            None,
        );
        assert_eq!(
            session.snapshot().telemetry().last_turn_line(),
            "last in — · out —"
        );
        session.apply_event(
            AgentEvent::Usage(Usage {
                input_tokens: 30,
                output_tokens: 10,
                cached_tokens: None,
            }),
            start + Duration::from_secs(5),
            None,
        );
        let telemetry = session.snapshot().telemetry();
        assert_eq!(telemetry.last_turn_line(), "last in 30 · out 10");
        assert_eq!(telemetry.tokens_in_line(), "1.6k");
        assert_eq!(telemetry.tokens_out_line(), "250");
        // No known price for the empty model id: cost stays unknown, not $0.
        assert_eq!(telemetry.model_cost, 0.0);
    }

    #[test]
    fn model_cost_accumulates_only_for_priced_models() {
        let start = Instant::now();
        let mut session = TabSession::new();
        session.set_model("gpt-4o");
        session.begin_turn(start);
        session.apply_event(
            AgentEvent::Usage(Usage {
                input_tokens: 1_000_000,
                output_tokens: 0,
                cached_tokens: None,
            }),
            start,
            None,
        );
        let cost = session.snapshot().telemetry().model_cost;
        assert!((cost - 2.50).abs() < 1e-9, "{cost}");

        let mut unknown = TabSession::new();
        unknown.begin_turn(start);
        unknown.apply_event(
            AgentEvent::Usage(Usage {
                input_tokens: 1_000_000,
                output_tokens: 0,
                cached_tokens: None,
            }),
            start,
            None,
        );
        assert_eq!(unknown.snapshot().telemetry().model_cost, 0.0);
    }

    #[test]
    fn telemetry_usage_gates_on_reported_flag_and_runtime_turns_override() {
        let mut telemetry = TabTelemetry {
            tokens_in: 100,
            tokens_out: 50,
            cached_tokens: Some(10),
            context_used: 50,
            context_window: 1_000,
            turns_used: 2,
            turn_cap: 10,
            usage_reported: false,
            elapsed: Some(Duration::from_secs(1)),
            ..TabTelemetry::default()
        };
        assert!(!telemetry.has_usage());
        assert_eq!(telemetry.tokens_in_line(), "—");
        assert_eq!(telemetry.tokens_out_line(), "—");
        assert_eq!(telemetry.cache_line(), "—");
        assert_eq!(telemetry.context_percent_line(), "—");
        assert_eq!(telemetry.context_ratio_line(), "— / 1.0k");
        assert_eq!(telemetry.context_left_line(), None);
        assert_eq!(telemetry.last_turn_line(), "last in — · out —");

        telemetry.usage_reported = true;
        assert!(telemetry.has_usage());
        assert_eq!(telemetry.tokens_in_line(), "100");
        assert_eq!(telemetry.tokens_out_line(), "50");
        assert_eq!(telemetry.cache_line(), "10.0%");
        assert_eq!(telemetry.context_percent_line(), "5.0%");
        assert_eq!(telemetry.context_summary_line(), "5.0% · 950 free");
        assert_eq!(telemetry.compact_turns_line(), "2/10 · 8 left");
        assert_eq!(
            telemetry.clone().with_runtime_turns(Some(7)).turns_ratio(),
            "7 / 10"
        );
        assert_eq!(
            telemetry.clone().with_runtime_turns(None).turns_ratio(),
            "2 / 10"
        );
    }

    #[test]
    fn late_original_job_finish_does_not_overwrite_settled_followup_status() {
        let (mut session, _cancel) = spawned_subagent_session();
        let start = Instant::now();
        session.queue_message(QueuedMessage::text("follow up"));
        session.apply_event(AgentEvent::Done, start, None);
        session.admit_turn(CancellationToken::new(), start);
        session.apply_event(
            AgentEvent::Error("follow-up failed".to_string()),
            start,
            None,
        );
        session.apply_event(AgentEvent::Done, start, None);
        assert_eq!(session.snapshot().status, TabStatus::Failed);
        assert!(session.snapshot().is_failed());

        assert!(session.note_job_state(JobState::Done));
        let snapshot = session.snapshot();
        assert_eq!(
            snapshot.status,
            TabStatus::Failed,
            "late original job finish must not overwrite a settled follow-up"
        );
        assert!(snapshot.job_finished());
    }

    #[test]
    fn terminal_job_latch_ignores_later_running_and_finished_states() {
        let mut session = TabSession::new();
        assert!(session.note_job_state(JobState::Done));
        assert_eq!(session.snapshot().status, TabStatus::Done);
        assert!(session.snapshot().job_finished());

        assert!(!session.note_job_state(JobState::Running));
        assert_eq!(session.snapshot().status, TabStatus::Done);
        assert!(session.snapshot().job_finished());

        assert!(session.note_job_state(JobState::Failed));
        assert_eq!(session.snapshot().status, TabStatus::Done);
        assert!(session.snapshot().job_finished());

        assert!(session.note_job_state(JobState::Done));
        assert_eq!(session.snapshot().status, TabStatus::Done);
        assert!(session.snapshot().job_finished());
    }

    #[test]
    fn auto_close_disposition_covers_main_running_terminal_queue_and_deferral() {
        let mode_all = AutoCloseMode::All;
        let mode_success = AutoCloseMode::Successful;
        let mut main = TabSession::main_tab();
        assert!(main.snapshot().is_main());
        main.set_status(TabStatus::Done);
        assert_eq!(
            main.snapshot().auto_close_disposition(mode_all, false),
            AutoCloseDisposition::Inapplicable
        );

        let (mut running, _cancel) = spawned_subagent_session();
        assert_eq!(
            running.snapshot().auto_close_disposition(mode_all, false),
            AutoCloseDisposition::Inapplicable
        );
        running.apply_event(AgentEvent::Done, Instant::now(), None);
        assert_eq!(
            running.snapshot().auto_close_disposition(mode_all, false),
            AutoCloseDisposition::CloseNow
        );
        assert_eq!(
            running.snapshot().auto_close_disposition(mode_all, true),
            AutoCloseDisposition::Deferred
        );
        running.set_dispatch_pending(true);
        assert!(running.snapshot().has_pending_dispatch());
        assert_eq!(
            running.snapshot().auto_close_disposition(mode_all, false),
            AutoCloseDisposition::Disqualified
        );
        running.set_dispatch_pending(false);
        assert_eq!(
            running.snapshot().auto_close_disposition(mode_all, false),
            AutoCloseDisposition::CloseNow
        );
        assert_eq!(
            running
                .snapshot()
                .auto_close_disposition(AutoCloseMode::Off, false),
            AutoCloseDisposition::Disqualified
        );
        running.queue_message(QueuedMessage::text("queued"));
        assert_eq!(
            running.snapshot().auto_close_disposition(mode_all, false),
            AutoCloseDisposition::Disqualified
        );

        let mut failed = TabSession::new();
        failed.record_error("boom");
        assert!(failed.snapshot().is_failed());
        assert!(failed.snapshot().is_settled());
        assert_eq!(
            failed
                .snapshot()
                .auto_close_disposition(mode_success, false),
            AutoCloseDisposition::Disqualified
        );
        assert_eq!(
            failed.snapshot().auto_close_disposition(mode_all, false),
            AutoCloseDisposition::CloseNow
        );

        let mut interrupted = TabSession::new();
        interrupted.admit_turn(CancellationToken::new(), Instant::now());
        assert!(interrupted.interrupt_turn());
        interrupted.apply_event(AgentEvent::Done, Instant::now(), None);
        let snap = interrupted.snapshot();
        assert!(snap.is_interrupted());
        assert!(snap.is_done());
        assert_eq!(
            snap.auto_close_disposition(mode_success, false),
            AutoCloseDisposition::Disqualified
        );
        assert_eq!(
            snap.auto_close_disposition(mode_all, false),
            AutoCloseDisposition::CloseNow
        );

        let mut deferred = TabSession::new();
        deferred.set_status(TabStatus::Done);
        assert!(deferred.defer_auto_close());
        assert!(!deferred.defer_auto_close());
        assert!(deferred.snapshot().auto_close_deferred());
        deferred.clear_auto_close_deferral();
        assert!(!deferred.snapshot().auto_close_deferred());
    }
}
