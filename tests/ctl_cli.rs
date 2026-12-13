//! CLI-level tests for `brokk ctl`: exit-code mapping and end-to-end framing
//! through the compiled binary.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use assert_cmd::Command;
use async_trait::async_trait;
use brokk::ctl::{CtlError, CtlHandler, CtlResult, CtlServer, CtlServerHandle, SkillCtl};
use brokk::session::Session;
use brokk::skills::{SkillLoader, SKILL_FILE};
use predicates::prelude::*;
use serde_json::{json, Value};
use tokio::runtime::Runtime;

struct MockCtl;

#[async_trait]
impl CtlHandler for MockCtl {
    async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
        Ok(json!({ "opened": target }))
    }

    async fn notify(&self, _title: String, _body: String) -> CtlResult<Value> {
        Err(CtlError::method("notifications are disabled"))
    }
}

struct SubagentMockCtl;

#[async_trait]
impl CtlHandler for SubagentMockCtl {
    async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
        Ok(json!({ "opened": target }))
    }

    async fn notify(&self, _title: String, _body: String) -> CtlResult<Value> {
        Ok(json!({ "notified": true }))
    }

    async fn subagent_spawn(&self, _prompt: String) -> CtlResult<Value> {
        Ok(json!({ "id": "job-7", "name": "do the thing", "role": "subagent" }))
    }

    async fn subagent_wait(&self, id: String) -> CtlResult<Value> {
        if id == "job-7" {
            Ok(json!("final answer"))
        } else {
            Err(CtlError::method(format!("unknown subagent job: {id}")))
        }
    }

    async fn subagent_status(&self, id: String) -> CtlResult<Value> {
        if id == "job-7" {
            Ok(json!({ "id": "job-7", "status": "running", "elapsed_secs": 2 }))
        } else {
            Err(CtlError::method(format!("unknown subagent job: {id}")))
        }
    }
}

struct ServerFixture {
    _tmp: tempfile::TempDir,
    socket: PathBuf,
    runtime: Runtime,
    handle: Option<CtlServerHandle>,
}

impl ServerFixture {
    fn start() -> Self {
        Self::start_with(Arc::new(MockCtl))
    }

    fn start_with(handler: Arc<dyn CtlHandler>) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("brokk.sock");
        // A multi-thread runtime keeps serving while this thread runs the
        // compiled binary with `assert_cmd`.
        let runtime = Runtime::new().unwrap();
        let handle = {
            let _guard = runtime.enter();
            CtlServer::start(socket.clone(), handler).expect("start ctl server")
        };
        Self {
            _tmp: tmp,
            socket,
            runtime,
            handle: Some(handle),
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::cargo_bin("brokk").unwrap();
        command.env("BROKK_SOCK", &self.socket);
        command
    }
}

impl Drop for ServerFixture {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = self.runtime.block_on(handle.shutdown());
        }
    }
}

fn bare_command() -> Command {
    let mut command = Command::cargo_bin("brokk").unwrap();
    command.env_remove("BROKK_SOCK");
    command
}

#[test]
fn list_documents_methods_and_exit_codes() {
    bare_command()
        .args(["ctl", "--list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("open_in_browser"))
        .stdout(predicate::str::contains("notify"))
        .stdout(predicate::str::contains("subagent"))
        .stdout(predicate::str::contains("skill"))
        .stdout(predicate::str::contains("Exit codes"));
}

#[test]
fn help_documents_methods_and_exit_codes() {
    bare_command()
        .args(["ctl", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("open_in_browser"))
        .stdout(predicate::str::contains("subagent"))
        .stdout(predicate::str::contains("3  harness unreachable"));
}

#[test]
fn missing_brokk_sock_exits_3() {
    bare_command()
        .args(["ctl", "notify", "--title", "t", "--body", "b"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("BROKK_SOCK"));
}

#[test]
fn nonexistent_socket_exits_3() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope.sock");

    bare_command()
        .env("BROKK_SOCK", missing)
        .args(["ctl", "open_in_browser", "https://example.com"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("cannot connect"));
}

#[test]
fn notify_missing_required_flags_is_bad_usage() {
    bare_command().args(["ctl", "notify"]).assert().code(2);
}

#[test]
fn subagent_without_a_mode_is_bad_usage() {
    bare_command()
        .args(["ctl", "subagent"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("exactly one"));
}

#[test]
fn ctl_without_a_method_is_bad_usage() {
    bare_command()
        .arg("ctl")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("method is required"));
}

#[test]
fn successful_method_prints_the_result() {
    let fixture = ServerFixture::start();
    fixture
        .command()
        .args(["ctl", "open_in_browser", "https://example.com"])
        .assert()
        .success()
        .stdout(predicate::str::contains("opened https://example.com"));
}

#[test]
fn method_error_exits_1_and_prints_to_stderr() {
    let fixture = ServerFixture::start();
    fixture
        .command()
        .args(["ctl", "notify", "--title", "t", "--body", "b"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("notifications are disabled"))
        .stdout(predicate::str::is_empty());
}

#[test]
fn unwired_method_exits_1() {
    let fixture = ServerFixture::start();
    fixture
        .command()
        .args(["ctl", "skill", "deploy"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("not available in this context"));
}

#[test]
fn subagent_cli_prints_id_status_and_final_answer() {
    let fixture = ServerFixture::start_with(Arc::new(SubagentMockCtl));

    fixture
        .command()
        .args(["ctl", "subagent", "--prompt", "do the thing"])
        .assert()
        .success()
        .stdout(predicate::str::contains("job-7"));

    fixture
        .command()
        .args(["ctl", "subagent", "--status", "job-7"])
        .assert()
        .success()
        .stdout(predicate::str::contains("job-7 running · 2s"));

    fixture
        .command()
        .args(["ctl", "subagent", "--wait", "job-7"])
        .assert()
        .success()
        .stdout(predicate::str::contains("final answer"));

    fixture
        .command()
        .args(["ctl", "subagent", "--wait", "missing"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("unknown subagent job"));
}

struct SkillFixture {
    _tmp: tempfile::TempDir,
    socket: PathBuf,
    skill_dir: PathBuf,
    runtime: Runtime,
    handle: Option<CtlServerHandle>,
}

impl SkillFixture {
    fn start() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let skill_dir = workspace.join(".agents/skills/deploy");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join(SKILL_FILE),
            "---\nname: deploy\ndescription: Deploy the app to staging\n---\n\nRun `scripts/deploy.sh`.\n",
        )
        .unwrap();
        let loader =
            SkillLoader::with_roots(tmp.path().join("user"), workspace.join(".agents/skills"));
        let session = Session::create_in(&tmp.path().join("sessions")).unwrap();
        let handler: Arc<dyn CtlHandler> = Arc::new(SkillCtl::new(
            MockCtl,
            Arc::new(RwLock::new(loader)),
            session,
        ));
        let socket = tmp.path().join("brokk.sock");
        let runtime = Runtime::new().unwrap();
        let handle = {
            let _guard = runtime.enter();
            CtlServer::start(socket.clone(), handler).expect("start skill ctl server")
        };
        Self {
            _tmp: tmp,
            socket,
            skill_dir: std::fs::canonicalize(skill_dir).unwrap(),
            runtime,
            handle: Some(handle),
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::cargo_bin("brokk").unwrap();
        command.env("BROKK_SOCK", &self.socket);
        command
    }
}

impl Drop for SkillFixture {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = self.runtime.block_on(handle.shutdown());
        }
    }
}

#[test]
fn skill_prints_the_canonical_activation_payload_snapshot() {
    let fixture = SkillFixture::start();
    let output = fixture
        .command()
        .args(["ctl", "skill", "deploy"])
        .output()
        .unwrap();
    assert!(output.status.success());

    let stdout = String::from_utf8(output.stdout).unwrap();
    let stdout = stdout.replace(
        &fixture.skill_dir.display().to_string(),
        "/abs/skills/deploy",
    );
    insta::assert_snapshot!(stdout, @r###"
    <brokk-skill>
    name: deploy
    source: workspace
    directory: /abs/skills/deploy
    description: Deploy the app to staging

    Run `scripts/deploy.sh`.
    </brokk-skill>

    "###);
}

#[test]
fn unknown_skill_exits_1_with_stderr_and_no_payload() {
    let fixture = SkillFixture::start();
    fixture
        .command()
        .args(["ctl", "skill", "nope"])
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("unknown skill: nope"));
}

#[test]
fn skill_ctl_keeps_host_methods_working() {
    let fixture = SkillFixture::start();
    fixture
        .command()
        .args(["ctl", "open_in_browser", "https://example.com"])
        .assert()
        .success()
        .stdout(predicate::str::contains("opened https://example.com"));
}
