//! Per-tab transcript session state and its read-only render snapshot.
//!
//! Ownership, snapshot contract, and revision rules live in
//! `docs/architecture.md#tab-session`. Shell, controller, rendering, mission
//! control, and overlays mutate through [`TabSession`] and read through
//! [`TabSessionSnapshot`].

use std::collections::{HashMap, VecDeque};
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
    Tool,
    Error,
    Notice,
    Skill,
}

/// One transcript block in an agent tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptBlock {
    pub kind: BlockKind,
    pub body: String,
    card: Option<ToolCard>,
    attachments: Vec<Attachment>,
    expanded: bool,
}

impl TranscriptBlock {
    pub fn card(&self) -> Option<&ToolCard> {
        self.card.as_ref()
    }

    pub fn attachments(&self) -> &[Attachment] {
        &self.attachments
    }

    pub fn is_expanded(&self) -> bool {
        self.expanded
    }

    /// A carded tool block is keyed by its call id; a replayed tool block
    /// without a card is keyed by its current index.
    fn matches_expansion_key(&self, index: usize, key: &str) -> bool {
        match &self.card {
            Some(card) => card.key() == key,
            None => self.kind == BlockKind::Tool && key == format!("block:{index}"),
        }
    }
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

pub fn format_tokens(tokens: usize) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}m", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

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

    pub fn context_percent(&self) -> f64 {
        crate::estimator::context_percent_f64(self.context_used, self.context_window)
    }

    pub fn context_usage_percent(&self) -> Option<f64> {
        self.has_usage().then(|| self.context_percent())
    }

    /// Formatted context percentage, or `—` before usage arrives.
    pub fn context_percent_line(&self) -> String {
        self.context_usage_percent()
            .map(|percent| format!("{percent:.1}%"))
            .unwrap_or_else(|| "—".to_string())
    }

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

    pub fn cache_line(&self) -> String {
        match self.cache_hit_percent() {
            Some(percent) => format!("{percent:.1}%"),
            None => "—".to_string(),
        }
    }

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

    pub fn last_turn_input_line(&self) -> String {
        self.last_turn_input_tokens
            .map(format_token_count)
            .unwrap_or_else(|| "—".to_string())
    }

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

    pub fn turns_fraction(&self) -> f64 {
        if self.turn_cap == 0 {
            0.0
        } else {
            (self.turns_used as f64 / self.turn_cap as f64).clamp(0.0, 1.0)
        }
    }

    pub fn turns_left(&self) -> u32 {
        self.turn_cap.saturating_sub(self.turns_used)
    }

    /// Tokens still free in the context window, or `None` before usage.
    pub fn context_left_line(&self) -> Option<String> {
        self.has_usage()
            .then(|| format_tokens(self.context_window.saturating_sub(self.context_used)))
    }

    pub fn short_session_id(&self) -> &str {
        self.session_id.get(..8).unwrap_or(&self.session_id)
    }
}

/// Read-only view of one tab's transcript, lifecycle, and usage state.
#[derive(Clone, Copy)]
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
    pub fn is_expanded(&self, key: &str) -> bool {
        self.blocks
            .iter()
            .enumerate()
            .find(|(index, block)| block.matches_expansion_key(*index, key))
            .is_some_and(|(_, block)| block.is_expanded())
    }

    pub fn can_retry(&self, call_id: &str) -> bool {
        self.retry_calls.contains_key(call_id)
    }

    pub fn retry_call(&self, call_id: &str) -> Option<&'a RetryCall> {
        self.retry_calls.get(call_id)
    }

    /// Finds an attachment by its stable id across all blocks.
    pub fn find_attachment(&self, id: &str) -> Option<&'a Attachment> {
        self.blocks
            .iter()
            .flat_map(|block| block.attachments())
            .find(|attachment| attachment.id == id)
    }

    /// Whether the tab is still showing only its initial welcome block.
    pub fn is_welcome(&self) -> bool {
        self.blocks.len() == 1
            && self.blocks[0].kind == BlockKind::Welcome
            && self.streaming.is_none()
    }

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
            retry_calls: &self.retry_calls,
            last_activity: self.last_activity.as_deref(),
            status: self.status,
            revision: self.revision,
            active_tool_calls: self
                .blocks
                .iter()
                .filter(|block| block.card().is_some_and(ToolCard::is_running))
                .count(),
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
            card: None,
            attachments: Vec::new(),
            expanded: false,
        });
        index
    }

    fn has_welcome_first(&self) -> bool {
        self.blocks
            .first()
            .is_some_and(|block| block.kind == BlockKind::Welcome)
    }

    pub fn push_block(&mut self, kind: BlockKind, body: impl Into<String>) -> usize {
        self.push_block_with_attachments(kind, body, Vec::new())
    }

    pub fn push_block_with_attachments(
        &mut self,
        kind: BlockKind,
        body: impl Into<String>,
        attachments: Vec<Attachment>,
    ) -> usize {
        let index = self.blocks.len();
        self.blocks.push(TranscriptBlock {
            kind,
            body: body.into(),
            card: None,
            attachments,
            expanded: false,
        });
        self.bump();
        index
    }

    /// Clears the welcome landing block and any block-owned state when it is
    /// still the first block, so the first real message replaces it.
    pub fn clear_welcome(&mut self) -> bool {
        if !self.has_welcome_first() {
            return false;
        }
        self.blocks.clear();
        self.bump();
        true
    }

    pub fn remove_first_block(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        self.blocks.remove(0);
        self.bump();
        true
    }

    /// Clears every block and its owned transcript state.
    pub fn clear_transcript(&mut self) {
        if self.blocks.is_empty() {
            return;
        }
        self.blocks.clear();
        self.bump();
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
        let body = format!("$ {command}\n  running · timeout {timeout_secs}s");
        let last_activity = command.lines().next().unwrap_or_default().to_string();
        let block_index = self.blocks.len();
        self.blocks.push(TranscriptBlock {
            kind: BlockKind::Tool,
            body,
            card: Some(ToolCard::new(call_id, command, timeout_secs).with_description(description)),
            attachments: Vec::new(),
            expanded: false,
        });
        self.last_activity = Some(last_activity);
        self.bump();
        block_index
    }

    /// Inserts a pre-built tool card as a tool block (test fixture helper for
    /// deterministic replay-style rendering fixtures).
    #[cfg(test)]
    pub(crate) fn push_tool_card(&mut self, card: ToolCard, body: impl Into<String>) -> usize {
        let index = self.blocks.len();
        self.blocks.push(TranscriptBlock {
            kind: BlockKind::Tool,
            body: body.into(),
            card: Some(card),
            attachments: Vec::new(),
            expanded: false,
        });
        self.bump();
        index
    }

    /// Records a tool call's completion, updating its card, block body, and
    /// retry record.
    pub fn finish_tool_call(&mut self, call_id: &str, outcome: BashOutcome) {
        let Some(index) = self.blocks.iter().position(|block| {
            block
                .card
                .as_ref()
                .is_some_and(|card| card.call_id == call_id && card.is_running())
        }) else {
            return;
        };
        let block = &mut self.blocks[index];
        let card = block.card.as_mut().expect("matched block owns a tool card");
        card.finish(outcome.clone());
        let command = card.command.clone();
        block.body = tool_block_body(&command, &outcome);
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

    pub fn attach_to_block(&mut self, block_index: usize, attachments: Vec<Attachment>) {
        if let Some(block) = self.blocks.get_mut(block_index) {
            block.attachments = attachments;
            self.bump();
        }
    }

    fn block_index_for_key(&self, key: &str) -> Option<usize> {
        self.blocks
            .iter()
            .enumerate()
            .find(|(index, block)| block.matches_expansion_key(*index, key))
            .map(|(index, _)| index)
    }

    /// Expands the block matching `key`; unknown keys and already-expanded
    /// blocks are no-ops.
    pub fn expand_call(&mut self, key: impl Into<String>) -> bool {
        let key = key.into();
        let Some(index) = self.block_index_for_key(&key) else {
            return false;
        };
        let block = &mut self.blocks[index];
        if block.expanded {
            return false;
        }
        block.expanded = true;
        self.bump();
        true
    }

    /// Collapses the block matching `key`; unknown keys and already-collapsed
    /// blocks are no-ops.
    pub fn collapse_call(&mut self, key: &str) -> bool {
        let Some(index) = self.block_index_for_key(key) else {
            return false;
        };
        let block = &mut self.blocks[index];
        if !block.expanded {
            return false;
        }
        block.expanded = false;
        self.bump();
        true
    }

    /// Records a failed call's retry data, keyed by provider call id (test
    /// fixture helper; production writes retries through `finish_tool_call`).
    #[cfg(test)]
    pub(crate) fn record_retry(&mut self, retry: RetryCall) {
        self.retry_calls.insert(retry.call_id.clone(), retry);
        self.bump();
    }

    /// Pops only a matching trailing user block, dropping its owned attachments
    /// and expansion state; revision stays unchanged.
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
mod tests;
