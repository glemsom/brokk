//! Per-tab transcript session state and its read-only render snapshot.
//!
//! One [`TabSession`] owns everything a tab renders in its transcript: blocks,
//! streaming assistant text, live tool cards, block attachments, expansion
//! state, retry records, activity, lifecycle status, and the monotonic
//! revision that drives render caching. The shell, controller, transcript
//! renderer, mission control, and overlays mutate this state only through the
//! module interface and read it only through [`TabSessionSnapshot`].

use std::collections::{HashMap, HashSet};

use ratatui::style::Style;

use super::theme;
use super::transcript::{tool_block_body, tool_call_failed, RetryCall, ToolCard};
use crate::attachment::Attachment;
use crate::bash::BashOutcome;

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

/// Read-only view of one tab's transcript state for rendering and mission
/// control. It borrows the session for one frame; it cannot mutate state.
#[derive(Debug, Clone, Copy)]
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

/// The privately owned transcript state of one agent tab.
#[derive(Debug, Clone)]
pub struct TabSession {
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
}

impl Default for TabSession {
    fn default() -> Self {
        Self::new()
    }
}

impl TabSession {
    pub fn new() -> Self {
        Self {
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
        }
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
        }
    }

    pub fn status(&self) -> TabStatus {
        self.status
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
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
        let index = self.blocks.len();
        self.blocks.push(TranscriptBlock {
            kind,
            body: body.into(),
        });
        if !attachments.is_empty() {
            self.block_attachments.insert(index, attachments);
        }
        self.bump();
        index
    }

    /// Clears the welcome landing block (and paired index-keyed state) when it
    /// is still the first block, so the first real message replaces it.
    pub fn clear_welcome(&mut self) -> bool {
        if self.has_welcome_first() {
            self.clear_transcript();
            true
        } else {
            false
        }
    }

    /// Removes the first block (the welcome placeholder on a retry path).
    pub fn remove_first_block(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        self.blocks.remove(0);
        // Keep index-keyed state aligned after the shift.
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
        for index in self.tool_blocks.values_mut() {
            *index = index.saturating_sub(1);
        }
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
        self.streaming
            .get_or_insert_with(String::new)
            .push_str(delta);
        self.bump();
    }

    /// Commits an assistant message: clears streaming text, appends the
    /// completed block when non-empty, records its activity, and returns the
    /// new block index for attachments.
    pub fn commit_assistant(&mut self, text: &str) -> Option<usize> {
        self.streaming = None;
        let index = if text.is_empty() {
            None
        } else {
            let index = self.blocks.len();
            self.blocks.push(TranscriptBlock {
                kind: BlockKind::Assistant,
                body: text.to_string(),
            });
            self.note_activity(text);
            Some(index)
        };
        self.bump();
        index
    }

    /// Records the start of a bash tool call and its live status card.
    pub fn start_tool_call(
        &mut self,
        call_id: impl Into<String>,
        command: impl Into<String>,
        timeout_secs: u64,
    ) -> usize {
        let call_id = call_id.into();
        let command = command.into();
        let block_index = self.blocks.len();
        self.blocks.push(TranscriptBlock {
            kind: BlockKind::Tool,
            body: format!("$ {command}\n  running · timeout {timeout_secs}s"),
        });
        self.tool_blocks.insert(call_id.clone(), block_index);
        self.last_activity = Some(command.lines().next().unwrap_or_default().to_string());
        self.tool_cards
            .insert(block_index, ToolCard::new(call_id, command, timeout_secs));
        self.bump();
        block_index
    }

    /// Inserts a pre-built tool card as a tool block. Used by replay-style
    /// rendering fixtures whose cards carry deterministic elapsed times.
    pub fn push_tool_card(&mut self, card: ToolCard, body: impl Into<String>) -> usize {
        let index = self.blocks.len();
        self.blocks.push(TranscriptBlock {
            kind: BlockKind::Tool,
            body: body.into(),
        });
        self.tool_cards.insert(index, card);
        self.bump();
        index
    }

    /// Records a tool call's completion, updating its card, block body, and
    /// retry record.
    pub fn finish_tool_call(&mut self, call_id: &str, outcome: BashOutcome) {
        if let Some(block_index) = self.tool_blocks.remove(call_id) {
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

    /// Records a failed call's retry data, keyed by provider call id.
    pub fn record_retry(&mut self, retry: RetryCall) {
        self.retry_calls.insert(retry.call_id.clone(), retry);
        self.bump();
    }

    pub fn retry_call(&self, call_id: &str) -> Option<&RetryCall> {
        self.retry_calls.get(call_id)
    }

    /// Finds an attachment by its stable id across all blocks.
    pub fn find_attachment(&self, id: &str) -> Option<&Attachment> {
        self.block_attachments
            .values()
            .flatten()
            .find(|attachment| attachment.id == id)
    }

    /// Removes the last block when it is the user block matching `prompt`.
    pub fn undo_user_block(&mut self, prompt: &str) -> bool {
        let matches = self
            .blocks
            .last()
            .is_some_and(|block| block.kind == BlockKind::User && block.body == prompt);
        if matches {
            let index = self.blocks.len() - 1;
            self.blocks.pop();
            self.block_attachments.remove(&index);
            self.bump();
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
        self.blocks.push(TranscriptBlock {
            kind: BlockKind::Error,
            body: message.clone(),
        });
        self.note_activity(&message);
        self.bump();
    }

    /// Records a notice block and its activity.
    pub fn record_notice(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.blocks.push(TranscriptBlock {
            kind: BlockKind::Notice,
            body: message.clone(),
        });
        self.note_activity(&message);
        self.bump();
    }

    /// Marks the turn finished while preserving a sticky failed marker.
    pub fn finish_turn(&mut self) {
        if self.status != TabStatus::Failed {
            self.status = TabStatus::Done;
        }
        self.bump();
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
    use crate::attachment::AttachmentOrigin;
    use std::path::PathBuf;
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
        let revision = session.revision();
        assert_eq!(session.commit_assistant(""), None);
        let snapshot = session.snapshot();
        assert_eq!(snapshot.streaming, None);
        assert!(snapshot.blocks.is_empty());
        assert!(snapshot.revision > revision);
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
        let retry = session.retry_call("call-1").unwrap();
        assert_eq!(retry.command, "false\necho");
        assert_eq!(retry.summary(), "exit 101");

        session.start_tool_call("call-2", "true", 30);
        session.finish_tool_call("call-2", outcome(0));
        assert!(!session.snapshot().can_retry("call-2"));
        assert!(session.snapshot().can_retry("call-1"));
    }

    #[test]
    fn attachments_are_keyed_by_block_and_findable_by_id() {
        let mut session = TabSession::new();
        let index = session.push_block(BlockKind::User, "look");
        session.attach_to_block(index, vec![attachment("img-1")]);
        let snapshot = session.snapshot();
        assert_eq!(
            snapshot.block_attachments.get(&index).unwrap()[0].id,
            "img-1"
        );
        assert_eq!(session.find_attachment("img-1").unwrap().id, "img-1");
        assert!(session.find_attachment("missing").is_none());
    }

    #[test]
    fn expansion_changes_revision_only_when_the_set_changes() {
        let mut session = TabSession::new();
        let before = session.revision();
        assert!(session.expand_call("call-1"));
        assert!(session.snapshot().is_expanded("call-1"));
        let expanded_revision = session.revision();
        assert!(expanded_revision > before);
        assert!(!session.expand_call("call-1"));
        assert_eq!(session.revision(), expanded_revision);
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
        let initial = session.revision();
        assert_eq!(session.status(), TabStatus::Idle);
        session.set_status(TabStatus::Running);
        assert_eq!(session.status(), TabStatus::Running);
        let running = session.revision();
        assert!(running > initial);
        session.set_status(TabStatus::Running);
        assert_eq!(session.revision(), running, "identical status is a no-op");

        session.record_error("boom\nmore");
        let snapshot = session.snapshot();
        assert_eq!(snapshot.status, TabStatus::Failed);
        assert_eq!(snapshot.blocks.last().unwrap().kind, BlockKind::Error);
        assert_eq!(snapshot.activity_line(), Some("boom"));
        let failed = snapshot.revision;
        assert!(failed > running);

        session.finish_turn();
        assert_eq!(session.status(), TabStatus::Failed, "failure is sticky");
        assert!(session.revision() > failed);

        session.set_status(TabStatus::Running);
        session.finish_turn();
        assert_eq!(session.status(), TabStatus::Done);
    }

    #[test]
    fn welcome_clear_replaces_placeholder_and_marks_revision() {
        let mut session = TabSession::new();
        session.push_block(BlockKind::Welcome, "welcome");
        assert!(session.snapshot().is_welcome());
        let before = session.revision();
        assert!(session.clear_welcome());
        assert!(!session.snapshot().is_welcome());
        assert!(session.revision() > before);
        assert!(session.snapshot().blocks.is_empty());
    }

    #[test]
    fn undo_user_block_restores_failed_submit_state() {
        let mut session = TabSession::new();
        let index =
            session.push_block_with_attachments(BlockKind::User, "prompt", vec![attachment("img")]);
        assert!(!session.undo_user_block("other"));
        assert!(session.undo_user_block("prompt"));
        assert!(session.snapshot().blocks.is_empty());
        assert!(!session.snapshot().block_attachments.contains_key(&index));
    }

    #[test]
    fn every_transcript_mutation_advances_the_render_revision() {
        let mut session = TabSession::new();
        let mut last = session.revision();
        let mut assert_advanced = |session: &TabSession, step: &str| {
            let revision = session.revision();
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
        session.finish_turn();
        assert_advanced(&session, "finish_turn");
        session.clear_transcript();
        assert_advanced(&session, "clear_transcript");
    }
}
