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
    let card = snapshot.blocks[0].card().unwrap();
    assert!(card.is_running());
    assert_eq!(card.command, "false\necho");

    session.finish_tool_call("call-1", outcome(101));
    let snapshot = session.snapshot();
    assert!(!snapshot.has_active_tool_calls());
    assert!(snapshot.blocks[0].body.contains("exit 101"));
    assert!(!snapshot.blocks[0].card().unwrap().is_running());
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
fn attachments_are_owned_by_blocks_and_findable_by_id() {
    let mut session = TabSession::new();
    let before = session.snapshot().revision;
    let index =
        session.push_block_with_attachments(BlockKind::User, "look", vec![attachment("img-1")]);
    assert_eq!(index, 0);
    let snapshot = session.snapshot();
    assert!(snapshot.revision > before);
    assert_eq!(snapshot.blocks[index].attachments()[0].id, "img-1");
    assert_eq!(snapshot.find_attachment("img-1").unwrap().id, "img-1");
    assert!(snapshot.find_attachment("missing").is_none());

    session.attach_to_block(index, vec![attachment("img-2")]);
    let snapshot = session.snapshot();
    assert_eq!(snapshot.blocks[index].attachments()[0].id, "img-2");
    assert_eq!(snapshot.find_attachment("img-2").unwrap().id, "img-2");
    assert!(snapshot.find_attachment("img-1").is_none());
}

#[test]
fn expansion_changes_revision_only_when_the_set_changes() {
    let mut session = TabSession::new();
    session.start_tool_call("call-1", "true", 30);
    let before = session.snapshot().revision;
    assert!(!session.expand_call("unknown"));
    assert_eq!(session.snapshot().revision, before);
    assert!(!session.snapshot().is_expanded("unknown"));
    assert!(session.expand_call("call-1"));
    assert!(session.snapshot().is_expanded("call-1"));
    assert!(session.snapshot().blocks[0].is_expanded());
    let expanded_revision = session.snapshot().revision;
    assert!(expanded_revision > before);
    assert!(!session.expand_call("call-1"));
    assert_eq!(session.snapshot().revision, expanded_revision);
    assert!(session.collapse_call("call-1"));
    assert!(!session.snapshot().is_expanded("call-1"));
    assert!(!session.snapshot().blocks[0].is_expanded());
    let collapsed_revision = session.snapshot().revision;
    assert!(collapsed_revision > expanded_revision);
    assert!(!session.collapse_call("call-1"));
    assert_eq!(session.snapshot().revision, collapsed_revision);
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
    assert!(session.snapshot().find_attachment("img").is_none());

    let revision = session.snapshot().revision;
    assert!(!session.clear_welcome());
    assert_eq!(session.snapshot().revision, revision);
}

#[test]
fn clear_welcome_clears_blocks_and_owned_state() {
    let mut session = TabSession::new();
    session.push_block(BlockKind::Welcome, "welcome");
    session.attach_to_block(0, vec![attachment("welcome-img")]);
    let tool_card = ToolCard::new("call-1", "true", 30);
    let tool_index = session.push_tool_card(tool_card, String::new());
    session.attach_to_block(tool_index, vec![attachment("tool-img")]);
    assert!(session.expand_call("call-1"));
    assert!(session.clear_welcome());
    let snapshot = session.snapshot();
    assert!(snapshot.blocks.is_empty());
    assert!(snapshot.find_attachment("welcome-img").is_none());
    assert!(snapshot.find_attachment("tool-img").is_none());
    assert!(!snapshot.is_expanded("call-1"));
    assert!(!snapshot.has_active_tool_calls());
}

#[test]
fn remove_first_block_drops_only_the_first_block_and_its_owned_state() {
    let mut session = TabSession::new();
    session.start_tool_call("call-first", "echo first", 30);
    session.attach_to_block(0, vec![attachment("drop-me")]);
    assert!(session.expand_call("call-first"));
    let replay_index = session.push_block(BlockKind::Tool, "$ replay\n  ✓ exit 0");
    assert_eq!(replay_index, 1);
    assert!(session.expand_call("block:1"));
    session.push_block_with_attachments(BlockKind::User, "look", vec![attachment("keep-me")]);
    let second_index = session.start_tool_call("call-second", "echo second", 30);
    assert_eq!(second_index, 3);
    assert!(session.expand_call("call-second"));

    let before = session.snapshot().revision;
    assert!(session.remove_first_block());
    let snapshot = session.snapshot();
    assert!(snapshot.revision > before);
    assert_eq!(snapshot.blocks.len(), 3);
    // The replay block moved to index 0 and keeps its own expansion; its
    // block key follows the new index.
    assert_eq!(snapshot.blocks[0].kind, BlockKind::Tool);
    assert!(snapshot.blocks[0].card().is_none());
    assert!(snapshot.blocks[0].is_expanded());
    assert!(snapshot.is_expanded("block:0"));
    assert!(!snapshot.is_expanded("block:1"));
    // The surviving user block keeps its owned attachment; the removed
    // block's attachment is gone with it.
    assert_eq!(snapshot.find_attachment("keep-me").unwrap().id, "keep-me");
    assert!(snapshot.find_attachment("drop-me").is_none());
    assert_eq!(snapshot.blocks[1].attachments().len(), 1);
    // The surviving tool card keeps its card and expansion.
    assert_eq!(snapshot.blocks[2].card().unwrap().call_id, "call-second");
    assert!(snapshot.blocks[2].is_expanded());
    assert!(snapshot.is_expanded("call-second"));
    assert!(!snapshot.is_expanded("call-first"));
    assert_eq!(snapshot.active_tool_calls, 1);
    assert_eq!(snapshot.blocks[1].body, "look");
}

#[test]
fn remove_first_block_ignores_empty_session() {
    let mut session = TabSession::new();
    let revision = session.snapshot().revision;
    assert!(!session.remove_first_block());
    assert_eq!(session.snapshot().revision, revision);
}

#[test]
fn restore_failed_submit_pops_block_with_its_owned_state_without_bumping_revision() {
    let mut session = TabSession::new();
    session.push_block_with_attachments(BlockKind::User, "prompt", vec![attachment("img")]);
    let revision = session.snapshot().revision;
    assert!(!session.restore_failed_submit("other"));
    assert_eq!(session.snapshot().revision, revision);
    assert!(session.restore_failed_submit("prompt"));
    assert!(session.snapshot().blocks.is_empty());
    assert!(
        session.snapshot().find_attachment("img").is_none(),
        "the popped block's attachment goes with it"
    );
    assert_eq!(
        session.snapshot().revision,
        revision,
        "restore does not bump revision"
    );
}

#[test]
fn clear_transcript_clears_blocks_and_owned_state() {
    let mut session = TabSession::new();
    session.start_tool_call("call-1", "true", 30);
    session.attach_to_block(0, vec![attachment("img")]);
    assert!(session.expand_call("call-1"));
    let before = session.snapshot().revision;
    session.clear_transcript();
    let snapshot = session.snapshot();
    assert!(snapshot.revision > before);
    assert!(snapshot.blocks.is_empty());
    assert!(snapshot.find_attachment("img").is_none());
    assert!(!snapshot.is_expanded("call-1"));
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
    let card = snapshot.blocks[0].card().unwrap();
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
    assert!(snapshot.blocks[0].card().unwrap().is_running());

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
        snapshot.blocks[image_index].attachments()[0].id,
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
        snapshot.blocks[block_index].attachments(),
        &[queued_image][..]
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

    let outcome = session.apply_event(AgentEvent::Done, start + Duration::from_secs(8), Some(7));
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
