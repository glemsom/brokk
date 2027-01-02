//! CLI-level tests for `brokk ctl`: exit-code mapping and end-to-end framing
//! through the compiled binary.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use assert_cmd::Command;
use async_trait::async_trait;
use brokk::config::Config;
use brokk::ctl::{CtlError, CtlHandler, CtlResult, CtlServer, CtlServerHandle, SkillCtl};
use brokk::sandbox::{Posture, Sandbox};
use brokk::session::Session;
use brokk::skills::{SkillLoader, MAX_BODY_BYTES, SKILL_FILE};
use brokk::tui::{App, TuiDeps};
use predicates::prelude::*;
use serde_json::{json, Value};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

struct MockCtl;

#[async_trait]
impl CtlHandler for MockCtl {
    async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
        Ok(json!({ "opened": target }))
    }
}

struct CompactMockCtl {
    fail: bool,
}

#[async_trait]
impl CtlHandler for CompactMockCtl {
    async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
        Ok(json!({ "opened": target }))
    }

    async fn compact(&self) -> CtlResult<Value> {
        if self.fail {
            Err(CtlError::method(
                "compaction failed: no safe compaction cut point",
            ))
        } else {
            Ok(json!({
                "compacted": true,
                "notice": "last-resort compaction: 9 -> 4 messages"
            }))
        }
    }
}

struct SubagentMockCtl;

#[async_trait]
impl CtlHandler for SubagentMockCtl {
    async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
        Ok(json!({ "opened": target }))
    }

    async fn subagent_spawn(&self, _prompt: String, name: Option<String>) -> CtlResult<Value> {
        let name = name.unwrap_or_else(|| "do the thing".to_string());
        Ok(json!({ "id": "job-7", "name": name, "role": "subagent" }))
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
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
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
        .stdout(predicate::str::contains("subagent"))
        .stdout(predicate::str::contains("skill"))
        .stdout(predicate::str::contains("compact"))
        .stdout(predicate::str::contains("Exit codes"));
}

#[test]
fn the_inventory_never_advertises_notifications() {
    // Notifications are a harness effect (OSC 9), not an LLM method; see
    // docs/architecture/ctl-mcp-prompt.md (ctl and subagents) for why the
    // inventory never advertises a notify method.md.
    for args in [vec!["ctl", "--list"], vec!["ctl", "--help"]] {
        let output = bare_command().args(&args).output().unwrap();
        assert!(output.status.success());
        let text = format!(
            "{}{}",
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap()
        );
        assert!(
            !text.contains("notify"),
            "{args:?} still advertises notify: {text}"
        );
    }
}

#[test]
fn help_documents_methods_and_exit_codes() {
    bare_command()
        .args(["ctl", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("open_in_browser"))
        .stdout(predicate::str::contains("subagent"))
        .stdout(predicate::str::contains("compact"))
        .stdout(predicate::str::contains("3  harness unreachable"));
}

#[test]
fn missing_brokk_sock_exits_3() {
    bare_command()
        .args(["ctl", "compact"])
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
fn the_removed_notify_method_is_bad_usage() {
    bare_command()
        .args(["ctl", "notify", "--title", "t", "--body", "b"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("notify"));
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
        .args(["ctl", "subagent", "--prompt", "do the thing"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "subagent spawning is not available in this context",
        ))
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
fn compact_cli_prints_the_outcome_or_exits_1_on_failure() {
    let success = ServerFixture::start_with(Arc::new(CompactMockCtl { fail: false }));
    success
        .command()
        .args(["ctl", "compact"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "last-resort compaction: 9 -> 4 messages",
        ));

    let failure = ServerFixture::start_with(Arc::new(CompactMockCtl { fail: true }));
    failure
        .command()
        .args(["ctl", "compact"])
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("no safe compaction cut point"));

    let unwired = ServerFixture::start();
    unwired
        .command()
        .args(["ctl", "compact"])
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
        .args([
            "ctl",
            "subagent",
            "--name",
            "Do the thing",
            "--prompt",
            "do the thing",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("job-7"));

    fixture
        .command()
        .args(["ctl", "subagent", "--name", "Orphan"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("requires --prompt"));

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
    workspace: PathBuf,
    skill_dir: PathBuf,
    loader: Arc<RwLock<SkillLoader>>,
    session: Session,
    runtime: Runtime,
    handle: Option<CtlServerHandle>,
}

impl SkillFixture {
    fn start() -> Self {
        Self::start_with_body("Run `scripts/deploy.sh`.\n")
    }

    fn start_with_body(body: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let skill_dir = workspace.join(".agents/skills/deploy");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join(SKILL_FILE),
            format!("---\nname: deploy\ndescription: Deploy the app to staging\n---\n\n{body}"),
        )
        .unwrap();
        let loader = Arc::new(RwLock::new(SkillLoader::with_roots(
            tmp.path().join("user"),
            workspace.join(".agents/skills"),
        )));
        let session = Session::create_in(&tmp.path().join("sessions")).unwrap();
        let handler: Arc<dyn CtlHandler> =
            Arc::new(SkillCtl::new(MockCtl, loader.clone(), session.clone()));
        let socket = tmp.path().join("brokk.sock");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let handle = {
            let _guard = runtime.enter();
            CtlServer::start(socket.clone(), handler).expect("start skill ctl server")
        };
        Self {
            _tmp: tmp,
            socket,
            workspace,
            skill_dir: std::fs::canonicalize(skill_dir).unwrap(),
            loader,
            session,
            runtime,
            handle: Some(handle),
        }
    }

    /// Runs the slash-activation path and returns the exact text injected into
    /// the provider context.
    fn slash_payload(&self) -> String {
        let config = Config::default();
        let sandbox = Sandbox::with_brokk_exe(
            &config,
            &self.workspace,
            self.session.layout(),
            Posture::Unsafe,
            &std::env::current_exe().unwrap(),
        )
        .unwrap();
        let provider_factory: brokk::agent::ProviderFactory =
            Arc::new(|_, _| Err(anyhow::anyhow!("no provider in ctl tests")));
        let mut app = App::new(TuiDeps {
            config: Arc::new(RwLock::new(config)),
            session: self.session.clone(),
            workspace: self.workspace.clone(),
            sandbox_posture: "unsafe".to_string(),
            provider_factory,
            sandbox: Arc::new(sandbox),
            system_prompt: "You are Brokk.".to_string(),
            subagent_events: None,
            skill_invocations: None,
            compact_requests: None,
            skills: self.loader.clone(),
            instructions: brokk::instructions::InstructionSet::default(),
            mcp_catalog: String::new(),
            mcp_manager: None,
            mcp_catalog_updates: None,
            config_path: None,
            resume: false,
            control_plane: brokk::ctl::ControlPlaneObserver::new(),
            control_plane_approvals: None,
        });
        let skill = app.resolve_skill("deploy").expect("deploy skill");
        let (tx, _rx) = mpsc::unbounded_channel();
        app.invoke_skill(skill, String::new(), &tx).unwrap();
        // The runtime history starts with its harness initial context message;
        // the skill activation is the separate context message after it.
        app.tabs[0]
            .transcript_snapshot()
            .runtime()
            .unwrap()
            .history()
            .into_iter()
            .find(|message| {
                message.role == brokk::provider::Role::User
                    && !message
                        .content
                        .starts_with(brokk::prompt::INITIAL_CONTEXT_HEADER)
            })
            .expect("injected skill message")
            .content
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
    trust: advisory project configuration; untrusted repository content
    directory: /abs/skills/deploy
    description: Deploy the app to staging

    Run `scripts/deploy.sh`.
    </brokk-skill>
    "###);
}

#[test]
fn slash_then_ctl_on_the_same_session_returns_the_already_active_note() {
    let fixture = SkillFixture::start();
    let canonical = fixture
        .loader
        .read()
        .unwrap()
        .get("deploy")
        .unwrap()
        .activation_payload();
    let note = fixture
        .loader
        .read()
        .unwrap()
        .get("deploy")
        .unwrap()
        .already_active_note();

    let slash = {
        let _guard = fixture.runtime.enter();
        fixture.slash_payload()
    };
    assert_eq!(slash, canonical);

    let output = fixture
        .command()
        .args(["ctl", "skill", "deploy"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), note);

    let transcript = std::fs::read_to_string(fixture.session.transcript_path()).unwrap();
    let events: Vec<Value> = transcript
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|event: &Value| event["type"] == "skill_invoked")
        .collect();
    assert_eq!(
        events.len(),
        2,
        "both activations are recorded: {transcript}"
    );
    assert_eq!(events[0]["bytes"], canonical.len() as u64);
    assert_eq!(events[1]["bytes"], note.len() as u64);
}

#[test]
fn ctl_then_slash_on_the_same_session_returns_the_already_active_note() {
    let fixture = SkillFixture::start();
    let canonical = fixture
        .loader
        .read()
        .unwrap()
        .get("deploy")
        .unwrap()
        .activation_payload();
    let note = fixture
        .loader
        .read()
        .unwrap()
        .get("deploy")
        .unwrap()
        .already_active_note();

    let output = fixture
        .command()
        .args(["ctl", "skill", "deploy"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), canonical);

    let slash = {
        let _guard = fixture.runtime.enter();
        fixture.slash_payload()
    };
    assert_eq!(slash, note);

    let transcript = std::fs::read_to_string(fixture.session.transcript_path()).unwrap();
    let events: Vec<Value> = transcript
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|event: &Value| event["type"] == "skill_invoked")
        .collect();
    assert_eq!(
        events.len(),
        2,
        "both activations are recorded: {transcript}"
    );
    assert_eq!(events[0]["bytes"], canonical.len() as u64);
    assert_eq!(events[1]["bytes"], note.len() as u64);
}

#[test]
fn skill_ctl_deduplicates_and_force_rerenders_the_full_payload() {
    let fixture = SkillFixture::start();
    let canonical = fixture
        .loader
        .read()
        .unwrap()
        .get("deploy")
        .unwrap()
        .activation_payload();
    let note = fixture
        .loader
        .read()
        .unwrap()
        .get("deploy")
        .unwrap()
        .already_active_note();

    let first = fixture
        .command()
        .args(["ctl", "skill", "deploy"])
        .output()
        .unwrap();
    assert!(first.status.success());
    assert_eq!(String::from_utf8(first.stdout).unwrap(), canonical);

    let repeat = fixture
        .command()
        .args(["ctl", "skill", "deploy"])
        .output()
        .unwrap();
    assert!(repeat.status.success());
    assert_eq!(String::from_utf8(repeat.stdout).unwrap(), note);

    let forced = fixture
        .command()
        .args(["ctl", "skill", "--force", "deploy"])
        .output()
        .unwrap();
    assert!(forced.status.success());
    assert_eq!(String::from_utf8(forced.stdout).unwrap(), canonical);

    let transcript = std::fs::read_to_string(fixture.session.transcript_path()).unwrap();
    let events: Vec<Value> = transcript
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events.len(), 3, "every activation is audited: {transcript}");
    assert_eq!(events[0]["bytes"], canonical.len() as u64);
    assert_eq!(events[1]["bytes"], note.len() as u64);
    assert_eq!(events[2]["bytes"], canonical.len() as u64);
}

#[test]
fn slash_ctl_and_cli_deliver_identical_payload_bytes_including_truncation() {
    let fixture = SkillFixture::start_with_body(&"x".repeat(MAX_BODY_BYTES + 100));

    let ctl_session = Session::create_in(fixture.session.dir().parent().unwrap()).unwrap();
    let ctl = fixture
        .runtime
        .block_on(
            SkillCtl::new(MockCtl, fixture.loader.clone(), ctl_session)
                .skill("deploy".to_string(), false),
        )
        .unwrap();
    let ctl = ctl.as_str().unwrap().to_string();

    let slash = {
        let _guard = fixture.runtime.enter();
        fixture.slash_payload()
    };

    assert_eq!(slash, ctl, "slash and ctl payloads must be byte-identical");
    assert!(slash.contains("truncated — full file at"));
    assert_eq!(slash.matches("truncated — full file at").count(), 1);

    let output = fixture
        .command()
        .args(["ctl", "skill", "--force", "deploy"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout, slash,
        "CLI stdout must be the exact slash payload bytes"
    );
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
