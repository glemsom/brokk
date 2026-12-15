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
        .stdout(predicate::str::contains("--config"));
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
