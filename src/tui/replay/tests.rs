use super::*;
use crate::config::WireFormat;
use crate::session::TranscriptToolCall;
use crate::tui::tab_session::{BlockKind, TabStatus};

/// A main tab with the welcome landing block, like a fresh startup.
fn welcome_tab() -> TabSession {
    let mut session = TabSession::main_tab();
    session.push_block(BlockKind::Welcome, "Brokk is ready.");
    session
}

fn kinds(session: &TabSession) -> Vec<BlockKind> {
    session
        .snapshot()
        .blocks
        .iter()
        .map(|block| block.kind)
        .collect()
}

fn bodies(session: &TabSession) -> Vec<String> {
    session
        .snapshot()
        .blocks
        .iter()
        .map(|block| block.body.clone())
        .collect()
}

#[test]
fn an_empty_transcript_leaves_the_welcome_block_alone() {
    let mut session = welcome_tab();
    assert_eq!(replay_into(&mut session, &[], "0123abcd-0000"), 0);
    assert_eq!(kinds(&session), vec![BlockKind::Welcome]);
}

#[test]
fn replay_clears_the_welcome_block_and_opens_with_the_resume_notice() {
    let mut session = welcome_tab();
    replay_into(
        &mut session,
        &[TranscriptEvent::notice("a note")],
        "0123abcd-0000",
    );

    assert_eq!(kinds(&session), vec![BlockKind::Notice, BlockKind::Notice]);
    assert_eq!(
        bodies(&session).first().cloned(),
        Some("resumed session 0123abcd-0000".to_string())
    );
}

#[test]
fn user_and_assistant_events_become_user_and_assistant_blocks() {
    let mut session = welcome_tab();
    let events = vec![
        TranscriptEvent::user_message("how do I list sessions?"),
        TranscriptEvent::assistant_message("with `brokk sessions list`."),
    ];
    replay_into(&mut session, &events, "0123abcd-0000");

    let history: Vec<_> = session
        .snapshot()
        .blocks
        .iter()
        .map(|block| (block.kind, block.body.as_str()))
        .collect();
    assert_eq!(
        history,
        vec![
            (BlockKind::Notice, "resumed session 0123abcd-0000"),
            (BlockKind::Notice, "how do I list sessions?"),
            (BlockKind::Assistant, "with `brokk sessions list`."),
        ]
    );
}

#[test]
fn a_blank_assistant_message_adds_no_block() {
    let mut session = welcome_tab();
    replay_into(
        &mut session,
        &[TranscriptEvent::assistant_message("   ")],
        "0123abcd-0000",
    );

    assert_eq!(kinds(&session), vec![BlockKind::Notice]);
}

#[test]
fn a_recorded_tool_call_replays_as_one_finished_tool_block() {
    let mut session = welcome_tab();
    let events = vec![
        TranscriptEvent::tool_call("call_1", "pwd", "print dir", 30),
        TranscriptEvent::tool_result(
            "call_1",
            Some(0),
            "ok\n\n/work",
            true,
            None,
            5,
            1,
            false,
            0.2,
        ),
    ];
    replay_into(&mut session, &events, "0123abcd-0000");

    let blocks = session.snapshot().blocks;
    let tool = blocks
        .iter()
        .find(|block| block.kind == BlockKind::Tool)
        .expect("one tool block");
    assert_eq!(tool.body, "$ pwd\n  ✓ exit 0 · 5 bytes · 1 lines\n  /work");
    let card = tool.card().expect("replayed call keeps its card");
    assert!(!card.is_running());
    assert_eq!(card.call_id, "call_1");
    assert_eq!(card.description, "print dir");
}

#[test]
fn a_failed_tool_call_replays_its_exit_code() {
    let mut session = welcome_tab();
    replay_into(
        &mut session,
        &[
            TranscriptEvent::tool_call("call_1", "false", "", 30),
            TranscriptEvent::tool_result("call_1", Some(1), "boom", true, None, 4, 1, false, 0.0),
        ],
        "0123abcd-0000",
    );

    let tool = session
        .snapshot()
        .blocks
        .iter()
        .find(|block| block.kind == BlockKind::Tool)
        .expect("one tool block");
    assert!(tool.body.contains("✖ exit 1"));
}

#[test]
fn an_assistant_tool_request_replays_its_bash_command() {
    let mut session = welcome_tab();
    let events = vec![TranscriptEvent::assistant_message_with_calls(
        "checking",
        vec![TranscriptToolCall {
            call_id: "call_1".to_string(),
            name: "bash".to_string(),
            arguments: "{\"command\":\"ls -la\"}".to_string(),
        }],
    )];
    replay_into(&mut session, &events, "0123abcd-0000");

    let tool = session
        .snapshot()
        .blocks
        .iter()
        .find(|block| block.kind == BlockKind::Tool)
        .expect("one tool block");
    assert!(tool.body.contains("$ ls -la"));
    assert!(tool.body.contains("running"));
}

#[test]
fn malformed_tool_call_arguments_replay_as_a_labeled_placeholder() {
    let mut session = welcome_tab();
    let events = vec![TranscriptEvent::assistant_message_with_calls(
        "checking",
        vec![TranscriptToolCall {
            call_id: "call_1".to_string(),
            name: "bash".to_string(),
            arguments: "{not json".to_string(),
        }],
    )];
    replay_into(&mut session, &events, "0123abcd-0000");

    let tool = session
        .snapshot()
        .blocks
        .iter()
        .find(|block| block.kind == BlockKind::Tool)
        .expect("one tool block");
    assert!(tool.body.contains("bash (malformed arguments)"));
}

#[test]
fn errors_and_notices_keep_their_block_kinds() {
    let mut session = welcome_tab();
    let events = vec![
        TranscriptEvent::error("provider said no"),
        TranscriptEvent::notice("context nearly full"),
    ];
    replay_into(&mut session, &events, "0123abcd-0000");

    assert!(bodies(&session).contains(&"provider said no".to_string()));
    assert!(bodies(&session).contains(&"context nearly full".to_string()));
    assert!(kinds(&session).contains(&BlockKind::Error));
}

#[test]
fn a_round_event_restores_usage_telemetry_without_adding_a_block() {
    let mut session = welcome_tab();
    let round = TranscriptEvent::round(
        "claude-sonnet-4",
        "anthropic",
        WireFormat::Chat,
        3,
        1,
        1_500,
        Some(crate::session::TranscriptUsage {
            input_tokens: 1_200,
            output_tokens: 300,
            cached_tokens: None,
        }),
        0,
        "completed",
        900,
    );
    replay_into(&mut session, &[round], "0123abcd-0000");

    // Only the resume notice: restoring usage adds no block.
    assert_eq!(kinds(&session), vec![BlockKind::Notice]);
    let telemetry = session.snapshot().telemetry();
    assert_eq!(telemetry.tokens_in, 1_200);
    assert_eq!(telemetry.tokens_out, 300);
}

#[test]
fn a_recorded_round_adds_no_block_of_its_own() {
    let mut session = welcome_tab();
    let round = TranscriptEvent::round(
        "claude-sonnet-4",
        "anthropic",
        WireFormat::Chat,
        1,
        0,
        0,
        None,
        0,
        "failed",
        10,
    );
    replay_into(&mut session, &[round], "0123abcd-0000");

    assert_eq!(kinds(&session), vec![BlockKind::Notice]);
    assert_eq!(session.snapshot().telemetry().tokens_in, 0);
}

#[test]
fn replay_is_capped_at_the_most_recent_events() {
    let mut session = welcome_tab();
    let events: Vec<TranscriptEvent> = (0..500)
        .map(|index| TranscriptEvent::user_message(format!("message {index}")))
        .collect();
    let applied = replay_into(&mut session, &events, "0123abcd-0000");

    assert_eq!(applied, MAX_REPLAYED_EVENTS + 2);
    assert_eq!(session.snapshot().blocks.len(), MAX_REPLAYED_EVENTS + 2);
    assert!(bodies(&session)
        .last()
        .is_some_and(|body| body == "message 499"));
    assert!(bodies(&session)
        .iter()
        .any(|body| body.contains("replayed the last")));
}

#[test]
fn a_malformed_transcript_line_does_not_stop_the_replay() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("transcript.jsonl");
    let good = serde_json::to_string(&TranscriptEvent::user_message("still here")).unwrap();
    std::fs::write(&path, format!("{{not json\n{good}\n")).unwrap();

    let (events, malformed) = crate::transcript::read(&path).unwrap();
    let mut session = welcome_tab();
    replay_into(&mut session, &events, "0123abcd-0000");

    assert_eq!(malformed.len(), 1);
    assert!(bodies(&session).contains(&"still here".to_string()));
}

#[test]
fn replay_replaces_the_welcome_block_and_leaves_the_status_to_the_shell() {
    let mut session = welcome_tab();
    replay_into(
        &mut session,
        &[TranscriptEvent::user_message("hi")],
        "0123abcd-0000",
    );
    // The shell marks a resumed tab done; replay itself only replaces the block.
    assert_eq!(session.snapshot().status, TabStatus::Idle);
    assert!(!session
        .snapshot()
        .blocks
        .iter()
        .any(|block| block.kind == BlockKind::Welcome));
}
