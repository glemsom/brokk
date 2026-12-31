//! Binary-level tests for `brokk sessions` (`list`, `show`, `verify`).

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use brokk::config::{Config, WireFormat};
use brokk::session::{Session, TranscriptEvent, TranscriptToolCall, TranscriptUsage};
use predicates::prelude::*;
use tempfile::TempDir;

fn state_and_root(tmp: &TempDir) -> (PathBuf, PathBuf) {
    let state = tmp.path().join("state");
    let root = state.join("brokk").join("sessions");
    (state, root)
}

fn command(state: &Path) -> Command {
    let mut command = Command::cargo_bin("brokk").unwrap();
    command.env("XDG_STATE_HOME", state);
    command.env_remove("BROKK_CONFIG");
    command
}

fn record_paired_call(session: &Session, call_id: &str) {
    session
        .record(&TranscriptEvent::assistant_message_with_calls(
            "checking",
            vec![TranscriptToolCall {
                call_id: call_id.to_string(),
                name: "bash".to_string(),
                arguments: "{\"command\":\"pwd\"}".to_string(),
            }],
        ))
        .unwrap();
    session
        .record(&TranscriptEvent::tool_call(call_id, "pwd", "print dir", 30))
        .unwrap();
    session
        .record(&TranscriptEvent::tool_result(
            call_id,
            Some(0),
            "/work",
            true,
            None,
            5,
            1,
            false,
            0.01,
        ))
        .unwrap();
}

#[test]
fn sessions_list_shows_id_workspace_and_event_count() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, root) = state_and_root(&tmp);
    let session = Session::create_in(&root).unwrap();
    session
        .update_meta(|meta| meta.workspace = Some("/workspace/alpha".to_string()))
        .unwrap();
    session
        .record(&TranscriptEvent::user_message("hello"))
        .unwrap();
    session
        .record(&TranscriptEvent::assistant_message("hi"))
        .unwrap();
    session.record(&TranscriptEvent::notice("note")).unwrap();

    let output = command(&state).args(["sessions", "list"]).output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let id = session.id().to_string();
    let row = stdout
        .lines()
        .find(|line| line.contains(&id))
        .expect("session row present");
    let columns: Vec<&str> = row.split_whitespace().collect();
    assert_eq!(columns[0], id);
    assert_eq!(columns[2], "3");
    assert_eq!(columns[3], "/workspace/alpha");
    assert_eq!(columns[4], "-");
}

#[test]
fn sessions_list_empty_root_prints_clear_message() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, _root) = state_and_root(&tmp);

    command(&state)
        .args(["sessions", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("no sessions found"));
}

#[test]
fn sessions_list_respects_explicit_root_before_or_after_subcommand() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, _root) = state_and_root(&tmp);
    let custom_root = tmp.path().join("custom-sessions");
    let session = Session::create_in(&custom_root).unwrap();
    let id = session.id().to_string();
    let root_arg = custom_root.to_string_lossy().into_owned();

    command(&state)
        .args(["sessions", "list", "--root", &root_arg])
        .assert()
        .success()
        .stdout(predicate::str::contains(&id));

    command(&state)
        .args(["sessions", "--root", &root_arg, "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains(&id));
}

#[test]
fn sessions_show_prints_metadata_and_transcript_events() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, root) = state_and_root(&tmp);
    let session = Session::create_in(&root).unwrap();
    session
        .update_meta(|meta| {
            meta.workspace = Some("/workspace/show".to_string());
            let mut config = Config::default();
            config.provider.name = "test-provider".to_string();
            config.provider.model = "test-model".to_string();
            config.provider.wire_format = WireFormat::Responses;
            meta.config = Some(config);
        })
        .unwrap();
    session.begin_turn();
    session
        .record(&TranscriptEvent::user_message("hello from user"))
        .unwrap();
    session
        .record(&TranscriptEvent::assistant_message_with_calls(
            "assistant reply",
            vec![TranscriptToolCall {
                call_id: "call_show".to_string(),
                name: "bash".to_string(),
                arguments: "{\"command\":\"echo hi\"}".to_string(),
            }],
        ))
        .unwrap();
    session
        .record(&TranscriptEvent::round(
            "test-model",
            "test-provider",
            WireFormat::Responses,
            2,
            1,
            42,
            Some(TranscriptUsage {
                input_tokens: 10,
                output_tokens: 5,
                cached_tokens: Some(2),
            }),
            0,
            "completed",
            12,
        ))
        .unwrap();
    session
        .record(&TranscriptEvent::tool_call(
            "call_show",
            "echo hi",
            "say hi",
            30,
        ))
        .unwrap();
    session
        .record(&TranscriptEvent::tool_result(
            "call_show",
            Some(0),
            "hi output",
            true,
            None,
            9,
            1,
            false,
            0.05,
        ))
        .unwrap();

    let id = session.id().to_string();
    command(&state)
        .args(["sessions", "show", &id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Schema version: 1"))
        .stdout(predicate::str::contains("Workspace: /workspace/show"))
        .stdout(predicate::str::contains(
            "Provider: test-provider model=test-model wire_format=responses",
        ))
        .stdout(predicate::str::contains("hello from user"))
        .stdout(predicate::str::contains("assistant reply"))
        .stdout(predicate::str::contains(
            "requested_tool_call: call_id=call_show",
        ))
        .stdout(predicate::str::contains("round"))
        .stdout(predicate::str::contains("input_tokens=10"))
        .stdout(predicate::str::contains("tool_call"))
        .stdout(predicate::str::contains("echo hi"))
        .stdout(predicate::str::contains("tool_result"))
        .stdout(predicate::str::contains("hi output"))
        .stdout(predicate::str::contains(
            "Verify: OK (5 events, 1 tool calls)",
        ));
}

#[test]
fn sessions_show_flags_corruption_but_still_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, root) = state_and_root(&tmp);
    let session = Session::create_in(&root).unwrap();
    session
        .record(&TranscriptEvent::assistant_message_with_calls(
            "",
            vec![TranscriptToolCall {
                call_id: "call_missing".to_string(),
                name: "bash".to_string(),
                arguments: "{}".to_string(),
            }],
        ))
        .unwrap();

    let id = session.id().to_string();
    command(&state)
        .args(["sessions", "show", &id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Verify issues: 1"))
        .stdout(predicate::str::contains("requested_not_dispatched"))
        .stdout(predicate::str::contains("call_missing"));
}

#[test]
fn sessions_verify_succeeds_for_paired_session() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, root) = state_and_root(&tmp);
    let session = Session::create_in(&root).unwrap();
    record_paired_call(&session, "call_ok");

    let id = session.id().to_string();
    command(&state)
        .args(["sessions", "verify", &id])
        .assert()
        .success()
        .stdout(predicate::str::contains("OK"))
        .stdout(predicate::str::contains("3 events, 1 tool calls"));
}

#[test]
fn sessions_verify_fails_on_unmatched_requested_call() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, root) = state_and_root(&tmp);
    let session = Session::create_in(&root).unwrap();
    session
        .record(&TranscriptEvent::assistant_message_with_calls(
            "",
            vec![TranscriptToolCall {
                call_id: "call_unmatched".to_string(),
                name: "bash".to_string(),
                arguments: "{}".to_string(),
            }],
        ))
        .unwrap();

    let id = session.id().to_string();
    command(&state)
        .args(["sessions", "verify", &id])
        .assert()
        .failure()
        .code(1)
        .stdout(predicate::str::contains("requested_not_dispatched"))
        .stdout(predicate::str::contains("call_id=call_unmatched"));
}

#[test]
fn sessions_verify_reports_missing_selector_on_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, _root) = state_and_root(&tmp);

    command(&state)
        .args(["sessions", "verify", "ffffffff"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("not found"));
}

#[test]
fn help_lists_sessions_commands_and_root_option() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, _root) = state_and_root(&tmp);

    command(&state)
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("sessions"));

    command(&state)
        .args(["sessions", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("list"))
        .stdout(predicate::str::contains("show"))
        .stdout(predicate::str::contains("verify"))
        .stdout(predicate::str::contains("--root"));
}
