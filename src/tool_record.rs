//! Per-call tool bookkeeping: the single ordered seam that announces a tool
//! call, records its transcript events, appends its result to the working
//! context, and finishes it.
//!
//! See `docs/architecture/runtime.md` (tool-record seam).

use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use crate::agent::AgentEvent;
use crate::bash::BashOutcome;
use crate::session::{Session, TranscriptEvent};
use crate::turn::AgentState;

/// Owns the event, transcript, and working-context ordering for one tool call.
/// Consumed by [`ToolCallRecord::finish`], so a call is announced exactly once
/// and finished exactly once.
pub(crate) struct ToolCallRecord {
    session: Session,
    events: mpsc::UnboundedSender<AgentEvent>,
    state: Arc<Mutex<AgentState>>,
    call_id: String,
}

impl ToolCallRecord {
    /// Announces the call: emits [`AgentEvent::ToolCallStarted`] and records
    /// the transcript `tool_call` event, in that order.
    pub(crate) fn start(
        session: &Session,
        events: &mpsc::UnboundedSender<AgentEvent>,
        state: &Arc<Mutex<AgentState>>,
        call_id: &str,
        command: &str,
        description: &str,
        timeout_secs: u64,
    ) -> Self {
        let _ = events.send(AgentEvent::ToolCallStarted {
            call_id: call_id.to_string(),
            command: command.to_string(),
            description: description.to_string(),
            timeout_secs,
        });
        session.record_or_warn(&TranscriptEvent::tool_call(
            call_id,
            command,
            description,
            timeout_secs,
        ));
        Self {
            session: session.clone(),
            events: events.clone(),
            state: state.clone(),
            call_id: call_id.to_string(),
        }
    }

    /// Allocates the output sequence for this call's capture file. Paths that
    /// never execute a command (rejected arguments) do not call this.
    pub(crate) fn reserve_seq(&self) -> usize {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let seq = guard.next_seq;
        guard.next_seq += 1;
        seq
    }

    /// Records the outcome and finishes the call: records the transcript
    /// `tool_result` event, appends the tool result to the working context,
    /// and emits [`AgentEvent::ToolCallFinished`], in that order.
    pub(crate) fn finish(self, outcome: BashOutcome) {
        let call_id = self.call_id.clone();
        self.session
            .record_or_warn(&outcome.transcript_event(&call_id));
        {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.working.append_tool_result(&call_id, &outcome.output);
        }
        let _ = self
            .events
            .send(AgentEvent::ToolCallFinished { call_id, outcome });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::Conversation;
    use crate::provider::Role;
    use crate::working_context::WorkingContext;

    fn fixture() -> (Session, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(&tmp.path().join("sessions")).unwrap();
        (session, tmp)
    }

    fn state(session: &Session) -> Arc<Mutex<AgentState>> {
        Arc::new(Mutex::new(AgentState::new_for_tool_record(
            WorkingContext::new(session.clone(), Conversation::new("seed")),
        )))
    }

    fn outcome(output: &str) -> BashOutcome {
        BashOutcome {
            exit_code: Some(0),
            signal: None,
            output: output.to_string(),
            inline: true,
            path: None,
            bytes: 0,
            lines: 0,
            truncated: false,
            timed_out: false,
            interrupted: false,
            elapsed: std::time::Duration::ZERO,
            git_hook_warning: None,
        }
    }

    fn last_tool_message(state: &Arc<Mutex<AgentState>>) -> (Role, String) {
        let guard = state.lock().unwrap();
        let history = guard.working.conversation().snapshot();
        let last = history.last().unwrap();
        (last.role, last.content.clone())
    }

    fn tool_result_lines(state: &Arc<Mutex<AgentState>>, call_id: &str) -> String {
        let guard = state.lock().unwrap();
        let history = guard.working.conversation().snapshot();
        history
            .iter()
            .filter(|message| message.tool_call_id.as_deref() == Some(call_id))
            .map(|message| message.content.clone())
            .collect::<Vec<_>>()
            .join("|")
    }

    #[test]
    fn start_emits_started_then_records_transcript_tool_call() {
        let (session, _tmp) = fixture();
        let state = state(&session);
        let (events, mut rx) = mpsc::unbounded_channel();

        let record = ToolCallRecord::start(
            &session,
            &events,
            &state,
            "call-1",
            "pwd",
            "Show current directory",
            30,
        );
        drop(record);

        match rx.try_recv().unwrap() {
            AgentEvent::ToolCallStarted {
                call_id,
                command,
                description,
                timeout_secs,
            } => {
                assert_eq!(call_id, "call-1");
                assert_eq!(command, "pwd");
                assert_eq!(description, "Show current directory");
                assert_eq!(timeout_secs, 30);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(rx.try_recv().is_err());

        let text = std::fs::read_to_string(session.transcript_path()).unwrap();
        let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(first["type"], "tool_call");
        assert_eq!(first["call_id"], "call-1");
        assert_eq!(first["command"], "pwd");
        assert_eq!(first["description"], "Show current directory");
        assert_eq!(first["timeout_secs"], 30);
    }

    #[test]
    fn reserve_seq_allocates_monotonic_sequences() {
        let (session, _tmp) = fixture();
        let state = state(&session);
        let (events, _rx) = mpsc::unbounded_channel();
        let record = ToolCallRecord::start(&session, &events, &state, "call-1", "pwd", "", 30);

        assert_eq!(record.reserve_seq(), 0);
        assert_eq!(record.reserve_seq(), 1);
        assert_eq!(record.reserve_seq(), 2);
    }

    #[test]
    fn finish_appends_working_context_exactly_once_and_emits_finished() {
        let (session, _tmp) = fixture();
        let state = state(&session);
        let (events, mut rx) = mpsc::unbounded_channel();

        ToolCallRecord::start(&session, &events, &state, "call-1", "pwd", "", 30)
            .finish(outcome("ok\n"));

        match rx.try_recv().unwrap() {
            AgentEvent::ToolCallStarted { call_id, .. } => assert_eq!(call_id, "call-1"),
            other => panic!("unexpected event: {other:?}"),
        }
        match rx.try_recv().unwrap() {
            AgentEvent::ToolCallFinished { call_id, outcome } => {
                assert_eq!(call_id, "call-1");
                assert_eq!(outcome.output, "ok\n");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(rx.try_recv().is_err());

        assert_eq!(
            tool_result_lines(&state, "call-1"),
            "ok\n",
            "the tool result must be appended exactly once"
        );
        let (role, content) = last_tool_message(&state);
        assert_eq!(role, Role::Tool);
        assert_eq!(content, "ok\n");
    }

    #[test]
    fn finish_records_transcript_result_after_result_append_and_start_records_before() {
        let (session, _tmp) = fixture();
        let state = state(&session);
        let (events, _rx) = mpsc::unbounded_channel();

        ToolCallRecord::start(&session, &events, &state, "call-1", "pwd", "", 30)
            .finish(outcome("done"));

        let text = std::fs::read_to_string(session.transcript_path()).unwrap();
        let events: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], "tool_call");
        assert_eq!(events[1]["type"], "tool_result");
        assert_eq!(events[1]["call_id"], "call-1");
        assert_eq!(events[1]["output"], "done");
    }
}
