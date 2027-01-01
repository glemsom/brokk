//! CLI-level tests through the compiled `brokk` binary.

use assert_cmd::Command;
use predicates::prelude::*;

#[test]
fn version_prints_the_package_version() {
    Command::cargo_bin("brokk")
        .unwrap()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn help_lists_the_launch_flags() {
    Command::cargo_bin("brokk")
        .unwrap()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--yolo-unsafe"))
        .stdout(predicate::str::contains("--ssh-agent"))
        .stdout(predicate::str::contains("--config"))
        .stdout(predicate::str::contains("--resume"));
}

#[test]
fn non_tty_run_prints_a_terminal_hint_and_exits_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");

    Command::cargo_bin("brokk")
        .unwrap()
        .env("BROKK_CONFIG", &config)
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .assert()
        .success()
        .stdout(predicate::str::contains("interactive TUI"));
}

#[test]
fn malformed_config_exits_with_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(&config, "not = [valid").unwrap();

    Command::cargo_bin("brokk")
        .unwrap()
        .env("BROKK_CONFIG", &config)
        .assert()
        .failure()
        .stderr(predicate::str::contains("invalid config"));
}

/// A selector that matches nothing is a launch error, not a silent new session.
#[test]
fn resume_with_an_unknown_selector_exits_cleanly_with_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();

    Command::cargo_bin("brokk")
        .unwrap()
        .arg("--resume")
        .arg("nonexistent-selector")
        .env("XDG_STATE_HOME", &state)
        .env_remove("BROKK_CONFIG")
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("session not found"));
}

#[test]
fn resume_with_a_recorded_selector_opens_that_session() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let root = state.join("brokk").join("sessions");
    let session = brokk::session::Session::create_in(&root).unwrap();
    session
        .record(&brokk::session::TranscriptEvent::user_message("hello"))
        .unwrap();

    Command::cargo_bin("brokk")
        .unwrap()
        .arg("--resume")
        .arg(session.id().to_string())
        .env("XDG_STATE_HOME", &state)
        .env_remove("BROKK_CONFIG")
        .assert()
        .success()
        .stdout(predicate::str::contains("not a TTY"))
        .stderr(predicate::str::is_empty());
}

/// A session directory selector opens the session it names.
#[test]
fn resume_with_a_session_directory_opens_it() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let root = state.join("brokk").join("sessions");
    let session = brokk::session::Session::create_in(&root).unwrap();
    session
        .record(&brokk::session::TranscriptEvent::user_message("hello"))
        .unwrap();

    Command::cargo_bin("brokk")
        .unwrap()
        .arg("--resume")
        .arg(session.dir())
        .env("XDG_STATE_HOME", &state)
        .env_remove("BROKK_CONFIG")
        .assert()
        .success()
        .stderr(predicate::str::is_empty());
}
