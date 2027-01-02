//! Startup replay of a resumed session's transcript into transcript blocks.
//!
//! Conversion is pure: given transcript events it produces the same
//! [`AgentEvent`] stream a live turn would have produced, and the shell feeds
//! them through [`TabSession::apply_event`]. That keeps the resumed history in
//! the shape live turns leave behind, so rendering, expansion keys, and
//! telemetry need no resume-specific path.

use std::time::Duration;

use crate::agent::AgentEvent;
use crate::bash::BashOutcome;
use crate::provider::{Usage, UsagePurpose};
use crate::session::TranscriptEvent;
use crate::tui::tab_session::TabSession;

/// Replay history cap: startup stays fast on a long-lived session.
const MAX_REPLAYED_EVENTS: usize = 200;

/// One harness notice replayed ahead of the history, naming the resumed session.
pub fn resume_notice(session_id: &str) -> AgentEvent {
    AgentEvent::Notice(format!("resumed session {session_id}"))
}

/// The live-turn events for one transcript event, in transcript order.
fn events_for(event: &TranscriptEvent) -> Vec<AgentEvent> {
    match event {
        // A user turn replays as a notice, not a user block: a user block marks
        // the tab as having a live turn, and the model receives no replayed
        // history anyway (its initial context is loaded on the first turn).
        TranscriptEvent::UserMessage { content, .. } => vec![AgentEvent::Notice(content.clone())],
        TranscriptEvent::AssistantMessage {
            content,
            tool_calls,
            ..
        } => {
            let mut events = Vec::with_capacity(tool_calls.len() + 1);
            if !content.trim().is_empty() {
                events.push(AgentEvent::AssistantComplete(content.clone()));
            }
            for call in tool_calls {
                events.push(AgentEvent::ToolCallStarted {
                    call_id: call.call_id.clone(),
                    command: tool_call_command(call),
                    description: String::new(),
                    timeout_secs: 0,
                });
            }
            events
        }
        TranscriptEvent::ToolCall {
            call_id,
            command,
            description,
            timeout_secs,
            ..
        } => vec![AgentEvent::ToolCallStarted {
            call_id: call_id.clone(),
            command: command.clone(),
            description: description.clone(),
            timeout_secs: *timeout_secs,
        }],
        TranscriptEvent::ToolResult {
            call_id,
            exit_code,
            output,
            inline,
            path,
            bytes,
            lines,
            truncated,
            elapsed_secs,
            ..
        } => vec![AgentEvent::ToolCallFinished {
            call_id: call_id.clone(),
            outcome: BashOutcome {
                exit_code: *exit_code,
                signal: None,
                output: output.clone(),
                inline: *inline,
                path: path.as_deref().map(std::path::PathBuf::from),
                bytes: *bytes,
                lines: *lines,
                truncated: *truncated,
                // A replayed call never timed out or was interrupted live; both
                // are recoverable from its exit code (timeouts record exit 124).
                timed_out: false,
                interrupted: false,
                elapsed: Duration::from_secs_f64(*elapsed_secs),
                git_hook_warning: None,
            },
        }],
        TranscriptEvent::SkillInvoked { name, .. } => vec![AgentEvent::Notice(format!(
            "skill {name} was active in this session"
        ))],
        TranscriptEvent::Attachment { .. } => Vec::new(),
        TranscriptEvent::Error { message, .. } => vec![AgentEvent::Error(message.clone())],
        TranscriptEvent::Notice { message, .. } => vec![AgentEvent::Notice(message.clone())],
        // A recorded round restores the rail's token totals; its outcome is
        // already carried by the turn's error blocks.
        TranscriptEvent::Round { usage, .. } => usage
            .iter()
            .map(|usage| AgentEvent::UsageWithPurpose {
                usage: Usage {
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cached_tokens: usage.cached_tokens,
                },
                purpose: UsagePurpose::Normal,
            })
            .collect(),
        TranscriptEvent::ContextCompacted {
            before_tokens,
            after_tokens,
            ..
        } => vec![AgentEvent::CompactionNotice(format!(
            "this session's context was compacted ({before_tokens} → {after_tokens} tokens)"
        ))],
        TranscriptEvent::ContextRestored { reason, .. } => {
            vec![AgentEvent::Notice(format!(
                "context was restored: {reason}"
            ))]
        }
        TranscriptEvent::ContextEditLoaded { messages, .. } => vec![AgentEvent::Notice(format!(
            "this session loaded a pre-adoption context of {messages} messages"
        ))],
        TranscriptEvent::ContextEditRejected { reason, .. }
        | TranscriptEvent::ContextEditReverted { reason, .. } => vec![AgentEvent::Notice(format!(
            "this session rejected a context edit: {reason}"
        ))],
        TranscriptEvent::ContextTrimmed {
            before_tokens,
            after_tokens,
            ..
        } => vec![AgentEvent::CompactionNotice(format!(
            "this session's context was trimmed ({before_tokens} → {after_tokens} tokens)"
        ))],
        TranscriptEvent::ContextMaintenanceSkipped { reason, .. } => {
            vec![AgentEvent::Notice(format!(
                "context maintenance was skipped: {reason}"
            ))]
        }
        TranscriptEvent::ContextMaintenanceFailed { reason, .. } => vec![AgentEvent::Notice(
            format!("context maintenance failed: {reason}"),
        )],
    }
}

/// The command recorded in an assistant tool-call request: only `bash` is
/// executed, so its command argument is the one worth showing.
fn tool_call_command(call: &crate::session::TranscriptToolCall) -> String {
    let arguments: serde_json::Value = match serde_json::from_str(&call.arguments) {
        Ok(arguments) => arguments,
        Err(error) => {
            tracing::warn!(
                call_id = %call.call_id,
                %error,
                "malformed tool-call arguments while replaying a session"
            );
            return format!("{} (malformed arguments)", call.name);
        }
    };
    match arguments.get("command").and_then(serde_json::Value::as_str) {
        Some(command) => command.to_string(),
        None => call.name.clone(),
    }
}

/// Clears the welcome block and replays the session transcript onto `tab`.
///
/// Returns the number of agent events applied. An empty transcript applies
/// nothing and leaves the welcome block in place.
pub fn replay_into(tab: &mut TabSession, events: &[TranscriptEvent], session_id: &str) -> usize {
    if events.is_empty() {
        return 0;
    }
    // Cap: a long-lived session must not slow startup down.
    let cap = events.len().min(MAX_REPLAYED_EVENTS);
    let skipped = events.len() - cap;
    tab.clear_welcome();
    let mut applied = 0;
    tab.apply_event(resume_notice(session_id), std::time::Instant::now(), None);
    applied += 1;
    if skipped > 0 {
        tab.apply_event(
            AgentEvent::Notice(format!(
                "replayed the last {cap} of {n} transcript events",
                n = events.len()
            )),
            std::time::Instant::now(),
            None,
        );
        applied += 1;
    }
    for event in events.iter().skip(skipped) {
        for agent_event in events_for(event) {
            tab.apply_event(agent_event, std::time::Instant::now(), None);
            applied += 1;
        }
    }
    applied
}

#[cfg(test)]
mod tests;
