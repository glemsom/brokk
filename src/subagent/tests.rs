use super::*;
use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::RwLock;

use async_trait::async_trait;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use crate::ctl::client;
use crate::ctl::proto::Request;
use crate::ctl::{HostCtl, SkillCtl};
use crate::provider::{Provider, ProviderRequest, StreamEvent, ToolCall};
use crate::skills::{SkillLoader, SKILL_FILE};
use std::time::Duration;

fn empty_skill_loader(workspace: &std::path::Path) -> Arc<RwLock<SkillLoader>> {
    Arc::new(RwLock::new(SkillLoader::with_roots(
        workspace.join("user-skills"),
        workspace.join(".agents/skills"),
    )))
}

/// The catalog a subagent's initial context renders, taken from the same loader
/// the manager uses so the expectation tracks the builtin layer.
fn catalog_of(loader: &Arc<RwLock<SkillLoader>>) -> String {
    loader.read().unwrap_or_else(|e| e.into_inner()).catalog()
}

struct Harness {
    _tmp: tempfile::TempDir,
    workspace: PathBuf,
    /// Main session's dir; the host source of every subagent's `/tmp`.
    parent_session_dir: PathBuf,
    config: Arc<RwLock<Config>>,
    base: Arc<MockBase>,
    manager: Arc<SubagentManager>,
    events: mpsc::UnboundedReceiver<SubagentUiEvent>,
    git_hook_warnings: GitHookWarningState,
}

impl Harness {
    fn new(provider: Arc<dyn Provider>) -> Self {
        Self::with_posture(provider, Posture::Unsafe)
    }

    fn with_posture(provider: Arc<dyn Provider>, posture: Posture) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let config = Arc::new(RwLock::new(Config {
            provider: crate::config::ProviderConfig {
                context_window: 200_000,
                ..Default::default()
            },
            ..Default::default()
        }));
        let parent_session_dir = Session::create_in(&tmp.path().join("parent-sessions"))
            .unwrap()
            .dir()
            .to_path_buf();
        std::fs::write(
            parent_session_dir.join(TMP_DIR_NAME).join("shared"),
            "host\n",
        )
        .unwrap();
        let base = MockBase::new();
        let (event_tx, events) = mpsc::unbounded_channel();
        let factory: ProviderFactory = Arc::new(move |_config, _session| Ok(provider.clone()));
        let handler_base = base.clone();
        let handler_factory: CtlHandlerFactory = Arc::new(move |_session| handler_base.clone());
        let git_hook_warnings = GitHookWarningState::default();
        let manager = Arc::new(
            SubagentManager::new(SubagentManagerParams {
                provider_factory: factory,
                config: config.clone(),
                workspace: workspace.clone(),
                parent_session_dir: parent_session_dir.clone(),
                posture,
                instructions: InstructionSet::default(),
                skills: empty_skill_loader(&workspace),
                mcp_manager: None,
                mcp_catalog: String::new(),
                handler_factory,
                event_tx: Some(event_tx),
                session_root: Some(tmp.path().join("sessions")),
            })
            .with_git_hook_warnings(git_hook_warnings.clone()),
        );
        Self {
            _tmp: tmp,
            workspace,
            parent_session_dir,
            config,
            base,
            manager,
            events,
            git_hook_warnings,
        }
    }

    fn drain_spawned(&mut self) -> Option<SubagentTabInfo> {
        loop {
            match self.events.try_recv().ok()? {
                SubagentUiEvent::Spawned(info) => return Some(info),
                _ => continue,
            }
        }
    }
}

/// A subagent's `/tmp` mount is the main session's scratch dir: files handed
/// over through `/tmp` land in one tree the main agent can read, while the
/// subagent's own session dir stays its private transcript/socket/context home.
#[tokio::test]
async fn a_subagent_tmp_is_the_main_sessions_scratch_dir() {
    let harness = Harness::new(Arc::new(DoneProvider));

    let spawned = harness
        .manager
        .spawn("write a file".to_string(), None)
        .unwrap();

    let expected = harness.parent_session_dir.join(TMP_DIR_NAME);
    assert_eq!(spawned.tmp_dir, expected);
    assert_ne!(
        spawned.session_dir.parent(),
        Some(expected.as_path()),
        "the subagent session must not be the scratch source"
    );
    assert!(
        expected.join("shared").is_file(),
        "the scratch dir lost the file the main session wrote: {expected:?}"
    );

    let sandbox = harness.manager.sandbox(&spawned.id).unwrap();
    assert_eq!(sandbox.tmp_source(), expected);
    assert_eq!(sandbox.layout().private_dir(), spawned.session_dir);
    assert_eq!(sandbox.layout().scratch(), expected);
    assert!(!sandbox
        .writable()
        .writable_mounts()
        .iter()
        .any(|mount| mount.source.starts_with(&spawned.session_dir)
            || mount.target.starts_with(&spawned.session_dir)));
}

#[tokio::test]
async fn subagent_session_metadata_links_to_the_parent_session() {
    let harness = Harness::new(Arc::new(DoneProvider));

    let spawned = harness
        .manager
        .spawn("record metadata".to_string(), None)
        .unwrap();
    harness.manager.wait(&spawned.id).await.unwrap();

    let meta = Session::read_meta_in(&spawned.session_dir)
        .unwrap()
        .expect("subagent session.json");
    let parent_id = uuid::Uuid::parse_str(
        harness
            .parent_session_dir
            .file_name()
            .unwrap()
            .to_str()
            .unwrap(),
    )
    .unwrap()
    .to_string();
    assert_eq!(
        meta.session_id,
        spawned.session_dir.file_name().unwrap().to_str().unwrap()
    );
    assert_eq!(
        meta.parent_session_dir.as_deref(),
        Some(harness.parent_session_dir.to_string_lossy().as_ref())
    );
    assert_eq!(meta.parent_session_id.as_deref(), Some(parent_id.as_str()));
    assert_eq!(
        meta.workspace.as_deref(),
        Some(harness.workspace.to_string_lossy().as_ref())
    );
    let expected_config = harness.config.read().unwrap().clone();
    assert_eq!(meta.config, Some(expected_config));
}

fn tmpdir_env(sandbox: &Sandbox) -> String {
    let argv = sandbox.argv("true");
    argv.windows(3)
        .find(|window| window[0] == "--setenv" && window[1] == "TMPDIR")
        .map(|window| window[2].clone())
        .expect("TMPDIR --setenv")
}

/// Main and subagent share one `/tmp` mount for handoff, but each agent's
/// `$TMPDIR` names its own `/tmp/<session-dir-basename>` subdirectory under
/// that shared scratch root.
#[tokio::test]
async fn main_and_subagent_have_distinct_tmpdir_env_under_one_shared_tmp_source() {
    let harness = Harness::with_posture(Arc::new(DoneProvider), Posture::Bubblewrap);
    let spawned = harness
        .manager
        .spawn("write a file".to_string(), None)
        .unwrap();
    harness.manager.wait(&spawned.id).await.unwrap();

    let shared = harness.parent_session_dir.join(TMP_DIR_NAME);
    let main_config = harness.config.read().unwrap().clone();
    let main_layout =
        crate::session::SessionLayout::new(&harness.parent_session_dir).with_scratch(&shared);
    let main_sandbox = Sandbox::with_brokk_exe(
        &main_config,
        &harness.workspace,
        &main_layout,
        Posture::Bubblewrap,
        &std::env::current_exe().unwrap(),
    )
    .unwrap();
    let subagent_sandbox = harness.manager.sandbox(&spawned.id).unwrap();

    let main_name = harness
        .parent_session_dir
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let subagent_name = spawned
        .session_dir
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let main_expected = format!("/tmp/{main_name}");
    let subagent_expected = format!("/tmp/{subagent_name}");

    assert_ne!(main_expected, subagent_expected);
    assert_eq!(tmpdir_env(&main_sandbox), main_expected);
    assert_eq!(tmpdir_env(&subagent_sandbox), subagent_expected);
    assert_eq!(main_sandbox.tmp_env(), std::path::Path::new(&main_expected));
    assert_eq!(
        subagent_sandbox.tmp_env(),
        std::path::Path::new(&subagent_expected)
    );
    assert_eq!(main_sandbox.tmp_source(), shared);
    assert_eq!(subagent_sandbox.tmp_source(), shared);
    assert!(shared.join(&main_name).is_dir());
    assert!(
        shared.join(&subagent_name).is_dir(),
        "the subagent's host TMPDIR dir was not created under parent scratch"
    );
}

/// Sends one delta, waits for the gate, then sends the final answer.
struct GatedProvider {
    gate: Arc<Notify>,
}

#[async_trait]
impl Provider for GatedProvider {
    fn name(&self) -> &str {
        "gated"
    }

    fn context_window(&self) -> usize {
        200_000
    }

    async fn stream(
        &self,
        _request: ProviderRequest,
        tx: mpsc::Sender<anyhow::Result<StreamEvent>>,
        _cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        self.gate.notified().await;
        let _ = tx
            .send(Ok(StreamEvent::TextDelta("final answer".to_string())))
            .await;
        let _ = tx.send(Ok(StreamEvent::Done)).await;
        Ok(())
    }
}

/// Finishes immediately with a short answer.
struct DoneProvider;

#[async_trait]
impl Provider for DoneProvider {
    fn name(&self) -> &str {
        "done"
    }

    fn context_window(&self) -> usize {
        200_000
    }

    async fn stream(
        &self,
        _request: ProviderRequest,
        tx: mpsc::Sender<anyhow::Result<StreamEvent>>,
        _cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        let _ = tx.send(Ok(StreamEvent::TextDelta("ok".to_string()))).await;
        let _ = tx.send(Ok(StreamEvent::Done)).await;
        Ok(())
    }
}

/// Stays busy until cancelled.
struct HangingProvider;

#[async_trait]
impl Provider for HangingProvider {
    fn name(&self) -> &str {
        "hanging"
    }

    fn context_window(&self) -> usize {
        200_000
    }

    async fn stream(
        &self,
        _request: ProviderRequest,
        _tx: mpsc::Sender<anyhow::Result<StreamEvent>>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        cancel.cancelled().await;
        Ok(())
    }
}

enum Script {
    Events(Vec<StreamEvent>),
    Error(String),
}

struct ScriptedProvider {
    scripts: Mutex<VecDeque<Script>>,
}

impl ScriptedProvider {
    fn new(scripts: Vec<Script>) -> Arc<Self> {
        Arc::new(Self {
            scripts: Mutex::new(scripts.into()),
        })
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn name(&self) -> &str {
        "scripted"
    }

    fn context_window(&self) -> usize {
        200_000
    }

    async fn stream(
        &self,
        _request: ProviderRequest,
        tx: mpsc::Sender<anyhow::Result<StreamEvent>>,
        _cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        let script = self
            .scripts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front();
        match script {
            Some(Script::Events(events)) => {
                let mut saw_done = false;
                for event in events {
                    saw_done |= matches!(event, StreamEvent::Done);
                    if tx.send(Ok(event)).await.is_err() {
                        return Ok(());
                    }
                }
                if !saw_done {
                    let _ = tx.send(Ok(StreamEvent::Done)).await;
                }
            }
            Some(Script::Error(message)) => return Err(anyhow::anyhow!(message)),
            None => {
                let _ = tx.send(Ok(StreamEvent::Done)).await;
            }
        }
        Ok(())
    }
}

struct MockBase {
    opens: AtomicUsize,
    skills: AtomicUsize,
}

impl MockBase {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            opens: AtomicUsize::new(0),
            skills: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl CtlHandler for MockBase {
    async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ "opened": target }))
    }

    async fn skill(&self, name: String, _force: bool) -> CtlResult<Value> {
        self.skills.fetch_add(1, Ordering::SeqCst);
        Ok(json!(format!("skill {name}")))
    }
}

fn tool_call(id: &str, command: &str) -> StreamEvent {
    StreamEvent::ToolCall(ToolCall {
        id: id.to_string(),
        name: "bash".to_string(),
        arguments: json!({ "command": command }).to_string(),
    })
}

fn text(text: &str) -> StreamEvent {
    StreamEvent::TextDelta(text.to_string())
}

#[tokio::test]
async fn spawn_returns_an_id_immediately_and_wait_returns_the_final_answer() {
    let gate = Arc::new(Notify::new());
    let mut harness = Harness::new(Arc::new(GatedProvider { gate: gate.clone() }));

    let spawned = harness
        .manager
        .spawn("investigate the flaky test".to_string(), None)
        .unwrap();
    assert!(!spawned.id.is_empty());
    assert_eq!(spawned.name, "investigate the flaky test");

    let tab = harness.drain_spawned().expect("spawned tab");
    assert_eq!(tab.id, spawned.id);
    assert_eq!(tab.role, "subagent");
    assert_eq!(tab.session_dir, spawned.session_dir);
    assert_eq!(
        tab.session_id,
        spawned.session_dir.file_name().unwrap().to_string_lossy()
    );
    assert_eq!(tab.model, "gpt-5");
    assert_eq!(tab.context_window, 200_000);
    assert_eq!(tab.turn_cap, Config::default().session_turn_cap);

    let status = harness.manager.status(&spawned.id).unwrap();
    assert_eq!(status.state, JobState::Running);
    assert_eq!(status.session_dir, spawned.session_dir);

    gate.notify_one();
    let answer = harness.manager.wait(&spawned.id).await.unwrap();
    assert_eq!(answer, "final answer");

    let status = harness.manager.status(&spawned.id).unwrap();
    assert_eq!(status.state, JobState::Done);
    assert_eq!(status.answer.as_deref(), Some("final answer"));
    assert_eq!(
        harness.manager.wait(&spawned.id).await.unwrap(),
        "final answer",
        "completed results stay retrievable"
    );
}

#[tokio::test]
async fn subagent_skill_call_records_in_the_subagent_transcript_not_the_main_one() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let user_skills = tmp.path().join("user-skills");
    let deploy = user_skills.join("deploy");
    std::fs::create_dir_all(&deploy).unwrap();
    std::fs::write(
        deploy.join(SKILL_FILE),
        "---\nname: deploy\ndescription: Deploy staging\n---\nDeploy it.\n",
    )
    .unwrap();
    let loader = Arc::new(RwLock::new(SkillLoader::with_roots(
        &user_skills,
        workspace.join(".agents/skills"),
    )));

    let main_session = Session::create_in(&tmp.path().join("main-sessions")).unwrap();
    let session_root = tmp.path().join("subagent-sessions");
    let config = Arc::new(RwLock::new(Config::default()));
    let handler_loader = loader.clone();
    let handler_workspace = workspace.clone();
    let handler_factory: CtlHandlerFactory = Arc::new(move |session| {
        // The factory receives the subagent session; the handler must
        // record there, not in any main-session capture.
        Arc::new(SkillCtl::new(
            HostCtl::new(
                handler_workspace.clone(),
                session.dir().to_path_buf(),
                session.tmp_dir(),
            ),
            handler_loader.clone(),
            session.clone(),
        ))
    });
    let provider_factory: ProviderFactory =
        Arc::new(|_config, _session| Ok(Arc::new(HangingProvider)));
    let manager = SubagentManager::new(SubagentManagerParams {
        provider_factory,
        config,
        workspace: workspace.clone(),
        parent_session_dir: tmp.path().join("parent-session"),
        posture: Posture::Unsafe,
        instructions: InstructionSet::default(),
        skills: loader.clone(),
        mcp_manager: None,
        mcp_catalog: String::new(),
        handler_factory,
        event_tx: None,
        session_root: Some(session_root),
    });

    let spawned = manager.spawn("use a skill".to_string(), None).unwrap();
    let socket = spawned.session_dir.join("brokk.sock");
    let response = client::call(&socket, &Request::new("skill", json!({ "name": "deploy" })))
        .await
        .unwrap();
    assert!(response.ok, "{response:?}");

    let subagent_transcript =
        std::fs::read_to_string(spawned.session_dir.join("transcript.jsonl")).unwrap();
    assert!(
        subagent_transcript.contains("\"type\":\"skill_invoked\""),
        "{subagent_transcript}"
    );
    assert!(
        subagent_transcript.contains("\"source\":\"user\""),
        "{subagent_transcript}"
    );
    assert!(
        !main_session.transcript_path().exists(),
        "the main transcript must not receive the subagent's skill event"
    );

    manager.cancel_all();
}

#[tokio::test]
async fn subagent_socket_callers_share_the_session_control_plane_observer() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let handler_workspace = workspace.clone();
    let handler_factory: CtlHandlerFactory = Arc::new(move |session| {
        Arc::new(HostCtl::new(
            handler_workspace.clone(),
            session.dir().to_path_buf(),
            session.tmp_dir(),
        ))
    });
    let provider_factory: ProviderFactory =
        Arc::new(|_config, _session| Ok(Arc::new(HangingProvider)));
    let observer = crate::ctl::ControlPlaneObserver::new();
    let manager = SubagentManager::new(SubagentManagerParams {
        provider_factory,
        config: Arc::new(RwLock::new(Config::default())),
        workspace: workspace.clone(),
        parent_session_dir: tmp.path().join("parent-session"),
        posture: Posture::Unsafe,
        instructions: InstructionSet::default(),
        skills: empty_skill_loader(&workspace),
        mcp_manager: None,
        mcp_catalog: String::new(),
        handler_factory,
        event_tx: None,
        session_root: Some(tmp.path().join("sessions")),
    })
    .with_control_plane(observer.clone());

    let spawned = manager.spawn("observe me".to_string(), None).unwrap();
    let socket = spawned.session_dir.join("brokk.sock");
    // Unknown skill still yields a method error; the accepted caller is
    // recorded before dispatch either way.
    let response = client::call(&socket, &Request::new("skill", json!({ "name": "nope" })))
        .await
        .unwrap();
    assert!(!response.ok, "{response:?}");

    let posture = observer.snapshot();
    assert_eq!(posture.host_calls, 1, "{posture:?}");
    let last = posture.last.expect("subagent caller recorded");
    assert_eq!(last.identity.origin, crate::ctl::PeerOrigin::Host);
    assert_eq!(last.method, Some(crate::ctl::Method::Skill));

    manager.cancel_all();
}

#[test]
fn requested_name_is_normalized_and_blank_falls_back_to_prompt() {
    assert_eq!(
        normalize_name("  \n  Flaky test\t investigation \nsecond line"),
        Some("Flaky test investigation".to_string())
    );
    assert_eq!(normalize_name(" \n\t "), None);
    assert_eq!(normalize_name("\u{7}"), None);
    assert_eq!(
        derive_name("  \n  "),
        "subagent",
        "an empty prompt still gets a fallback label"
    );
    let long = "a".repeat(MAX_NAME_CHARS + 5);
    let clipped = normalize_name(&long).unwrap();
    assert_eq!(clipped.chars().count(), MAX_NAME_CHARS);
    assert!(clipped.ends_with('…'));
}

#[tokio::test]
async fn explicit_name_wins_and_is_fixed_at_spawn() {
    let gate = Arc::new(Notify::new());
    let mut harness = Harness::new(Arc::new(GatedProvider { gate: gate.clone() }));

    let spawned = harness
        .manager
        .spawn(
            "please investigate the flaky test in the CI pipeline".to_string(),
            Some("  Flaky test investigation\nignored".to_string()),
        )
        .unwrap();
    assert_eq!(spawned.name, "Flaky test investigation");

    let tab = harness.drain_spawned().expect("spawned tab");
    assert_eq!(tab.name, "Flaky test investigation");
    let status = harness.manager.status(&spawned.id).unwrap();
    assert_eq!(status.name, "Flaky test investigation");

    let blank = harness
        .manager
        .spawn(
            "investigate the flaky test".to_string(),
            Some("   ".to_string()),
        )
        .unwrap();
    assert_eq!(blank.name, "investigate the flaky test");

    gate.notify_one();
    harness.manager.cancel_all();
}

#[tokio::test]
async fn failed_wait_is_a_method_error_with_the_failure_message() {
    let provider = ScriptedProvider::new(vec![Script::Error("model exploded".to_string())]);
    let harness = Harness::new(provider);

    let spawned = harness.manager.spawn("break".to_string(), None).unwrap();
    let error = harness.manager.wait(&spawned.id).await.unwrap_err();

    assert!(error.to_string().contains("model exploded"), "{error}");
    assert_eq!(
        harness.manager.status(&spawned.id).unwrap().state,
        JobState::Failed
    );
}

#[tokio::test]
async fn subagent_config_is_frozen_at_spawn_time() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let config = Arc::new(RwLock::new(Config::default()));
    let seen: Arc<Mutex<Vec<crate::config::ProviderConfig>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    let provider_factory: ProviderFactory = Arc::new(move |config, _session| {
        recorded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(config.clone());
        Ok(Arc::new(DoneProvider))
    });
    let base = MockBase::new();
    let handler_base = base.clone();
    let handler_factory: CtlHandlerFactory = Arc::new(move |_session| handler_base.clone());
    let (event_tx, mut events) = mpsc::unbounded_channel();
    let manager = SubagentManager::new(SubagentManagerParams {
        provider_factory,
        config: config.clone(),
        workspace: workspace.clone(),
        parent_session_dir: tmp.path().join("parent-session"),
        posture: Posture::Unsafe,
        instructions: InstructionSet::default(),
        skills: empty_skill_loader(&workspace),
        mcp_manager: None,
        mcp_catalog: String::new(),
        handler_factory,
        event_tx: Some(event_tx),
        session_root: Some(tmp.path().join("sessions")),
    });

    let spawned = manager.spawn("first".to_string(), None).unwrap();
    let tab = loop {
        match events.recv().await.unwrap() {
            SubagentUiEvent::Spawned(info) => break info,
            _ => continue,
        }
    };
    manager.wait(&spawned.id).await.unwrap();

    // A settings save after spawn belongs to the main agent only.
    config
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .provider
        .model = "changed-after-spawn".to_string();

    let mut handle = tab.runtime.spawn_turn("follow up".to_string()).unwrap();
    while let Some(event) = handle.events.recv().await {
        if matches!(event, AgentEvent::Done) {
            break;
        }
    }
    handle.join.await.unwrap();

    let models: Vec<String> = seen
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .map(|config| config.model.clone())
        .collect();
    assert!(models.len() >= 2, "{models:?}");
    assert!(
        models.iter().all(|model| model == "gpt-5"),
        "the subagent must keep its spawn-time config: {models:?}"
    );
    assert_eq!(
        config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .provider
            .model,
        "changed-after-spawn"
    );
}

#[tokio::test]
async fn fifth_concurrent_spawn_is_a_method_error() {
    let harness = Harness::new(Arc::new(HangingProvider));
    for index in 0..Config::default().subagent_max_concurrent_jobs {
        harness
            .manager
            .spawn(format!("job {index}"), None)
            .expect("spawn within limit");
    }

    let error = harness
        .manager
        .spawn("fifth".to_string(), None)
        .unwrap_err();
    assert!(
        error.to_string().contains("too many concurrent subagents"),
        "{error}"
    );
    harness.manager.cancel_all();
}

#[tokio::test]
async fn spawn_honors_the_configured_concurrent_job_limit() {
    let harness = Harness::new(Arc::new(HangingProvider));
    harness.config.write().unwrap().subagent_max_concurrent_jobs = 2;

    for index in 0..2 {
        harness
            .manager
            .spawn(format!("job {index}"), None)
            .expect("spawn within configured limit");
    }

    let error = harness
        .manager
        .spawn("third".to_string(), None)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("too many concurrent subagents (2/2)"),
        "{error}"
    );
    harness.manager.cancel_all();
}

#[tokio::test]
async fn depth_limited_handler_allows_host_and_skill_methods_but_not_subagent_methods() {
    let base = MockBase::new();
    let limited = DepthLimited::new(base.clone());

    assert!(limited
        .open_in_browser("https://example.com".to_string())
        .await
        .is_ok());
    assert_eq!(
        limited.skill("deploy".to_string(), false).await.unwrap(),
        json!("skill deploy")
    );
    assert_eq!(base.opens.load(Ordering::SeqCst), 1);
    assert_eq!(base.skills.load(Ordering::SeqCst), 1);

    for result in [
        limited.subagent_spawn("nested".to_string(), None).await,
        limited.subagent_wait("id".to_string()).await,
        limited.subagent_status("id".to_string()).await,
    ] {
        let error = result.unwrap_err();
        assert!(error.to_string().contains("depth limit"), "{error}");
    }
}

#[tokio::test]
async fn dropped_wait_connection_does_not_abort_the_job() {
    let gate = Arc::new(Notify::new());
    let harness = Harness::new(Arc::new(GatedProvider { gate: gate.clone() }));
    let handler: Arc<dyn CtlHandler> = Arc::new(SubagentCtl::new(
        harness.base.clone(),
        harness.manager.clone(),
    ));
    let socket_dir = tempfile::tempdir().unwrap();
    let socket = socket_dir.path().join("main.sock");
    let server = CtlServer::start(socket.clone(), handler).unwrap();

    let spawned = harness.manager.spawn("slow job".to_string(), None).unwrap();
    let request = Request::new("subagent_wait", json!({ "id": spawned.id }));
    let line = serde_json::to_string(&request).unwrap();

    let mut stream = UnixStream::connect(&socket).await.unwrap();
    stream.write_all(line.as_bytes()).await.unwrap();
    stream.write_all(b"\n").await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(stream);

    let status = client::call(
        &socket,
        &Request::new("subagent_status", json!({ "id": spawned.id })),
    )
    .await
    .unwrap();
    assert!(status.ok, "{status:?}");
    assert_eq!(status.result.unwrap()["status"], "running");

    gate.notify_one();
    let wait = client::call(
        &socket,
        &Request::new("subagent_wait", json!({ "id": spawned.id })),
    )
    .await
    .unwrap();
    assert!(wait.ok, "{wait:?}");
    assert_eq!(wait.result.unwrap(), json!("final answer"));

    let status = client::call(
        &socket,
        &Request::new("subagent_status", json!({ "id": spawned.id })),
    )
    .await
    .unwrap();
    assert_eq!(status.result.unwrap()["status"], "done");

    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn ctl_subagent_spawn_forwards_the_optional_name() {
    let harness = Harness::new(Arc::new(HangingProvider));
    let handler: Arc<dyn CtlHandler> = Arc::new(SubagentCtl::new(
        harness.base.clone(),
        harness.manager.clone(),
    ));
    let socket_dir = tempfile::tempdir().unwrap();
    let socket = socket_dir.path().join("main.sock");
    let server = CtlServer::start(socket.clone(), handler).unwrap();

    let response = client::call(
        &socket,
        &Request::new(
            "subagent_spawn",
            json!({
                "prompt": "please investigate the flaky test",
                "name": "Flaky test investigation",
            }),
        ),
    )
    .await
    .unwrap();
    assert!(response.ok, "{response:?}");
    assert_eq!(response.result.unwrap()["name"], "Flaky test investigation");

    let bad = client::call(
        &socket,
        &Request::new("subagent_spawn", json!({ "prompt": "do it", "name": 7 })),
    )
    .await
    .unwrap();
    assert!(!bad.ok);
    assert!(bad.error.unwrap().contains("name must be a string"));

    server.shutdown().await.unwrap();
    harness.manager.cancel_all();
}

#[tokio::test]
async fn subagent_socket_is_owner_only_and_removed_when_the_job_finishes() {
    let gate = Arc::new(Notify::new());
    let harness = Harness::new(Arc::new(GatedProvider { gate: gate.clone() }));

    let spawned = harness
        .manager
        .spawn("socket test".to_string(), None)
        .unwrap();
    let socket = spawned.session_dir.join("brokk.sock");
    assert!(socket.exists(), "subagent ctl socket should be listening");
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    gate.notify_one();
    harness.manager.wait(&spawned.id).await.unwrap();
    assert!(!socket.exists(), "finished jobs clean up their socket");
    assert!(
        spawned.session_dir.is_dir(),
        "the session directory is kept"
    );
    assert!(
        spawned.session_dir.join("transcript.jsonl").is_file(),
        "the transcript is kept"
    );
}

#[tokio::test]
async fn subagent_bash_sees_its_own_brokk_sock() {
    let provider = ScriptedProvider::new(vec![
        Script::Events(vec![
            tool_call("call-1", r#"printf '%s' "$BROKK_SOCK" > sub-sock.txt"#),
            StreamEvent::Done,
        ]),
        Script::Events(vec![text("done"), StreamEvent::Done]),
    ]);
    let mut harness = Harness::new(provider);
    // Give the filesystem a workspace the agent tool can write to.
    let spawned = harness
        .manager
        .spawn("record the socket".to_string(), None)
        .unwrap();
    let answer = harness.manager.wait(&spawned.id).await.unwrap();
    assert_eq!(answer, "done");

    let sod = std::fs::read_to_string(harness.workspace.join("sub-sock.txt")).unwrap();
    assert_eq!(
        sod,
        spawned.session_dir.join("brokk.sock").to_string_lossy()
    );
    // Keep the event receiver alive until after the job.
    let _ = harness.drain_spawned();
}

#[tokio::test]
async fn subagent_bash_uses_shared_timeout_clamp_and_elapsed_reporting() {
    let provider = ScriptedProvider::new(vec![
        Script::Events(vec![
            StreamEvent::ToolCall(ToolCall {
                id: "call-1".to_string(),
                name: "bash".to_string(),
                arguments: json!({
                    "command": "sleep 0.1; echo ok",
                    "timeout": 99_999
                })
                .to_string(),
            }),
            StreamEvent::Done,
        ]),
        Script::Events(vec![text("done"), StreamEvent::Done]),
    ]);
    let mut harness = Harness::new(provider);
    let spawned = harness
        .manager
        .spawn("run a long-timeout bash call".to_string(), None)
        .unwrap();
    let answer = harness.manager.wait(&spawned.id).await.unwrap();
    assert_eq!(answer, "done");

    let transcript = std::fs::read_to_string(spawned.session_dir.join("transcript.jsonl")).unwrap();
    let events: Vec<Value> = transcript
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let call = events
        .iter()
        .find(|event| event["type"] == "tool_call")
        .expect("tool_call event");
    assert_eq!(
        call["timeout_secs"],
        json!(crate::sandbox::MAX_TIMEOUT_SECS)
    );
    let result = events
        .iter()
        .find(|event| event["type"] == "tool_result")
        .expect("tool_result event");
    let output = result["output"].as_str().expect("tool output");
    assert!(output.starts_with("exit code: 0 · elapsed "), "{output}");
    assert!(
        output.contains(crate::untrusted::UNTRUSTED_OPEN_MARKER),
        "{output}"
    );
    assert!(
        output.contains(crate::untrusted::UNTRUSTED_NOTICE),
        "{output}"
    );
    assert!(
        output.ends_with(crate::untrusted::UNTRUSTED_CLOSE_MARKER),
        "{output}"
    );
    assert!(output.contains("\nok\n"), "{output}");
    let elapsed_secs = result["elapsed_secs"].as_f64().expect("elapsed seconds");
    assert!(elapsed_secs >= 0.1, "elapsed_secs {elapsed_secs}");
    let _ = harness.drain_spawned();
}

struct RecordingProvider {
    requests: Mutex<Vec<ProviderRequest>>,
}

impl RecordingProvider {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl Provider for RecordingProvider {
    fn name(&self) -> &str {
        "recording"
    }

    fn context_window(&self) -> usize {
        200_000
    }

    async fn stream(
        &self,
        request: ProviderRequest,
        tx: mpsc::Sender<anyhow::Result<StreamEvent>>,
        _cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request);
        let _ = tx.send(Ok(StreamEvent::TextDelta("ok".to_string()))).await;
        let _ = tx.send(Ok(StreamEvent::Done)).await;
        Ok(())
    }
}

#[tokio::test]
async fn subagents_render_the_full_system_prompt() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let config = Arc::new(RwLock::new(Config::default()));
    let provider = RecordingProvider::new();
    let factory_provider = provider.clone();
    let provider_factory: ProviderFactory =
        Arc::new(move |_config, _session| Ok(factory_provider.clone()));
    let base = MockBase::new();
    let handler_factory: CtlHandlerFactory = Arc::new(move |_session| base.clone());
    let manager = SubagentManager::new(SubagentManagerParams {
        provider_factory,
        config,
        workspace: workspace.clone(),
        parent_session_dir: tmp.path().join("parent-session"),
        posture: Posture::Unsafe,
        instructions: InstructionSet::default(),
        skills: empty_skill_loader(&workspace),
        mcp_manager: None,
        mcp_catalog: String::new(),
        handler_factory,
        event_tx: None,
        session_root: Some(tmp.path().join("sessions")),
    });

    let spawned = manager
        .spawn("check the profile".to_string(), None)
        .unwrap();
    manager.wait(&spawned.id).await.unwrap();

    let requests = provider
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let system = &requests[0].system;
    assert!(system.contains("for independent commands"), "{system}");
    assert!(system.contains("Web:"), "{system}");
}

#[tokio::test]
async fn each_subagent_gets_its_own_initial_context_without_sharing_the_parent_history() {
    use crate::instructions::{InstructionSource, Instructions};

    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let instructions = InstructionSet::from_files(vec![
        Instructions {
            path: PathBuf::from("/home/user/.config/brokk/AGENTS.md"),
            source: InstructionSource::User,
            body: "Follow the house style.\n".to_string(),
        },
        Instructions {
            path: workspace.join("AGENTS.md"),
            source: InstructionSource::Workspace,
            body: "Run tests with devbox.\n".to_string(),
        },
    ]);
    let deploy = workspace.join(".agents/skills/deploy");
    std::fs::create_dir_all(&deploy).unwrap();
    std::fs::write(
        deploy.join(SKILL_FILE),
        "---\nname: deploy\ndescription: Deploy the app to staging\n---\nDeploy it.\n",
    )
    .unwrap();
    let skills = empty_skill_loader(&workspace);
    let catalog = catalog_of(&skills);
    let expected_context = crate::prompt::initial_context(&instructions, &catalog, "");
    let config = Arc::new(RwLock::new(Config::default()));
    let provider = RecordingProvider::new();
    let factory_provider = provider.clone();
    let provider_factory: ProviderFactory =
        Arc::new(move |_config, _session| Ok(factory_provider.clone()));
    let base = MockBase::new();
    let handler_factory: CtlHandlerFactory = Arc::new(move |_session| base.clone());
    let manager = SubagentManager::new(SubagentManagerParams {
        provider_factory,
        config,
        workspace: workspace.clone(),
        parent_session_dir: tmp.path().join("parent-session"),
        posture: Posture::Unsafe,
        instructions: instructions.clone(),
        skills: skills.clone(),
        mcp_manager: None,
        mcp_catalog: String::new(),
        handler_factory,
        event_tx: None,
        session_root: Some(tmp.path().join("sessions")),
    });

    // A parent runtime with a different context must stay untouched by
    // subagent spawning.
    let parent_provider = RecordingProvider::new();
    let parent_factory_provider = parent_provider.clone();
    let parent_provider_factory: ProviderFactory =
        Arc::new(move |_config, _session| Ok(parent_factory_provider.clone()));
    let parent_session = Session::create_in(&tmp.path().join("parent-sessions")).unwrap();
    let parent_config = Config {
        provider: crate::config::ProviderConfig {
            context_window: 200_000,
            ..Default::default()
        },
        ..Default::default()
    };
    let parent_sandbox = Sandbox::with_brokk_exe(
        &parent_config,
        &workspace,
        parent_session.layout(),
        Posture::Unsafe,
        &std::env::current_exe().unwrap(),
    )
    .unwrap();
    let parent = AgentRuntime::new(
        AgentParams {
            provider_factory: parent_provider_factory,
            sandbox: Arc::new(parent_sandbox),
            session: parent_session,
            config: Arc::new(RwLock::new(parent_config)),
            initial_context: "parent-only context".to_string(),
            skills_catalog: catalog.to_string(),
            mcp_catalog: String::new(),
        },
        "parent stable system",
    );
    let parent_before = parent.history();

    let first = manager.spawn("first child".to_string(), None).unwrap();
    manager.wait(&first.id).await.unwrap();
    let second = manager.spawn("second child".to_string(), None).unwrap();
    manager.wait(&second.id).await.unwrap();

    assert_eq!(
        parent.history(),
        parent_before,
        "spawning subagents must not mutate the parent runtime's history"
    );

    let requests = provider
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        let matching: Vec<_> = request
            .messages
            .iter()
            .filter(|message| message.content == expected_context)
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "each subagent gets exactly one own initial context message"
        );
        assert_eq!(request.messages[0].content, expected_context);
        assert!(request.system.contains("## Security"), "{}", request.system);
        assert!(
            !request.system.contains("Run tests with devbox."),
            "{}",
            request.system
        );
        assert!(
            !request
                .system
                .contains("deploy — Deploy the app to staging"),
            "{}",
            request.system
        );
    }
    for spawned in [&first, &second] {
        let transcript =
            std::fs::read_to_string(spawned.session_dir.join("transcript.jsonl")).unwrap();
        assert!(!transcript.contains("### Source:"), "{transcript}");
        assert!(
            !transcript.contains("Run tests with devbox."),
            "{transcript}"
        );
    }
}

#[tokio::test]
async fn each_subagent_runtime_has_its_own_working_context_file() {
    let provider = RecordingProvider::new();
    let harness = Harness::new(provider.clone());

    let parent_session = Session::create_in(&harness._tmp.path().join("parent-sessions")).unwrap();
    let parent_dir = parent_session.dir().to_path_buf();
    let parent_config = Config {
        provider: crate::config::ProviderConfig {
            context_window: 200_000,
            ..Default::default()
        },
        ..Default::default()
    };
    let parent_sandbox = Sandbox::with_brokk_exe(
        &parent_config,
        &harness.workspace,
        parent_session.layout(),
        Posture::Unsafe,
        &std::env::current_exe().unwrap(),
    )
    .unwrap();
    let factory_provider = provider.clone();
    let parent_system_prompt = crate::prompt::system_prompt(&harness.workspace, &parent_sandbox);
    let parent = AgentRuntime::new(
        AgentParams {
            provider_factory: Arc::new(move |_config, _session| Ok(factory_provider.clone())),
            sandbox: Arc::new(parent_sandbox),
            session: parent_session,
            config: Arc::new(RwLock::new(parent_config)),
            initial_context: "parent context".to_string(),
            skills_catalog: crate::prompt::empty_catalog(),
            mcp_catalog: String::new(),
        },
        parent_system_prompt,
    );
    let mut handle = parent.spawn_turn("parent prompt".to_string()).unwrap();
    while let Some(event) = handle.events.recv().await {
        if matches!(event, AgentEvent::Done) {
            break;
        }
    }
    handle.join.await.unwrap();

    let parent_context_path = parent_dir.join("context.json");
    let parent_context_before = std::fs::read_to_string(&parent_context_path).unwrap();
    assert!(parent_context_before.contains("parent prompt"));
    assert!(!parent
        .system_prompt()
        .contains(&parent_context_path.display().to_string()));

    let first = harness
        .manager
        .spawn("first child".to_string(), None)
        .unwrap();
    harness.manager.wait(&first.id).await.unwrap();
    let second = harness
        .manager
        .spawn("second child".to_string(), None)
        .unwrap();
    harness.manager.wait(&second.id).await.unwrap();

    assert_ne!(first.session_dir, second.session_dir);
    assert_ne!(first.session_dir, parent_dir);
    assert_ne!(second.session_dir, parent_dir);
    let first_context = std::fs::read_to_string(first.session_dir.join("context.json")).unwrap();
    let second_context = std::fs::read_to_string(second.session_dir.join("context.json")).unwrap();
    assert!(first_context.contains("first child"), "{first_context}");
    assert!(
        !first_context.contains("parent prompt") && !first_context.contains("second child"),
        "{first_context}"
    );
    assert!(second_context.contains("second child"), "{second_context}");
    assert!(
        !second_context.contains("parent prompt") && !second_context.contains("first child"),
        "{second_context}"
    );
    assert_eq!(
        std::fs::read_to_string(&parent_context_path).unwrap(),
        parent_context_before,
        "subagents must not mutate the parent working context"
    );

    let requests = provider
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(requests.len(), 3);
    for (request, dir) in [
        (&requests[0], &parent_dir),
        (&requests[1], &first.session_dir),
        (&requests[2], &second.session_dir),
    ] {
        assert!(
            !request
                .system
                .contains(&dir.join("context.json").display().to_string()),
            "system prompt must not expose the working-context path: {}",
            request.system
        );
    }
}

#[tokio::test]
async fn subagent_runtimes_maintain_independent_backoff_state() {
    use crate::context_maintenance::{MaintenanceOutcome, MaintenanceState};

    let provider = RecordingProvider::new();
    let harness = Harness::new(provider.clone());
    {
        let mut config = harness.config.write().unwrap();
        config.provider.context_window = 80_000;
        config.context_maintenance.smart_zone_percent = 50;
    }
    let line = "alpha beta gamma delta epsilon zeta eta theta iota kappa\n";
    let per_line = crate::estimator::estimate_text_tokens(line).max(1);
    let huge_prompt = |tokens: usize| line.repeat(tokens.div_ceil(per_line));

    let first = harness.manager.spawn(huge_prompt(50_000), None).unwrap();
    harness.manager.wait(&first.id).await.unwrap();
    let second = harness.manager.spawn(huge_prompt(60_000), None).unwrap();
    harness.manager.wait(&second.id).await.unwrap();

    let first_state: MaintenanceState = serde_json::from_slice(
        &std::fs::read(first.session_dir.join("context.maintenance.json"))
            .expect("first subagent maintenance state"),
    )
    .unwrap();
    let second_state: MaintenanceState = serde_json::from_slice(
        &std::fs::read(second.session_dir.join("context.maintenance.json"))
            .expect("second subagent maintenance state"),
    )
    .unwrap();
    assert!(first_state.diminishing);
    assert!(second_state.diminishing);
    assert_eq!(first_state.last_outcome, Some(MaintenanceOutcome::Failed));
    assert_eq!(second_state.last_outcome, Some(MaintenanceOutcome::Failed));
    let first_post = first_state.last_post_pass_estimate.unwrap();
    let second_post = second_state.last_post_pass_estimate.unwrap();
    assert!(
        second_post > first_post + 5_000,
        "first={first_post} second={second_post}"
    );
    assert!(
        !harness
            .parent_session_dir
            .join("context.maintenance.json")
            .exists(),
        "subagent backoff state must not touch the parent session"
    );
    let requests = provider
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(requests.len(), 2, "no repeated summary calls");
}

#[tokio::test]
async fn subagent_runtimes_track_catalog_changes_independently() {
    let provider = RecordingProvider::new();
    let mut harness = Harness::new(provider.clone());

    let first = harness
        .manager
        .spawn("first job".to_string(), None)
        .unwrap();
    let first_info = harness.drain_spawned().expect("first spawned tab");
    harness.manager.wait(&first.id).await.unwrap();

    let second = harness
        .manager
        .spawn("second job".to_string(), None)
        .unwrap();
    let second_info = harness.drain_spawned().expect("second spawned tab");
    harness.manager.wait(&second.id).await.unwrap();

    let updated_catalog = "- deploy — Deploy the app to staging\n- review — Review a change";
    first_info
        .runtime
        .set_skill_catalog(updated_catalog.to_string());

    for (runtime, prompt) in [
        (&first_info.runtime, "first follow up"),
        (&second_info.runtime, "second follow up"),
    ] {
        let mut handle = runtime.spawn_turn(prompt.to_string()).unwrap();
        while let Some(event) = handle.events.recv().await {
            if matches!(event, AgentEvent::Done) {
                break;
            }
        }
        handle.join.await.unwrap();
    }

    let requests = provider
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(requests.len(), 4);
    let catalog_notes = |request: &ProviderRequest| -> Vec<String> {
        request
            .messages
            .iter()
            .filter(|message| {
                message.content.starts_with(crate::meter::HARNESS_PREFIX)
                    && message.content.contains("skills catalog updated")
            })
            .map(|message| message.content.clone())
            .collect()
    };
    assert!(catalog_notes(&requests[0]).is_empty());
    assert!(catalog_notes(&requests[1]).is_empty());
    let first_notes = catalog_notes(&requests[2]);
    assert_eq!(first_notes.len(), 1, "{:?}", requests[2].messages);
    assert_eq!(
        first_notes[0],
        crate::prompt::catalog_update_note(updated_catalog)
    );
    assert!(
        catalog_notes(&requests[3]).is_empty(),
        "a sibling subagent runtime must not inherit another runtime's catalog change: {:?}",
        requests[3].messages
    );
    for request in &requests {
        assert!(request.system.contains("## Security"));
        assert!(!request.system.contains("review — Review a change"));
        assert!(!request
            .system
            .contains("deploy — Deploy the app to staging"));
    }
}

#[tokio::test]
async fn newly_spawned_subagents_use_the_current_shared_catalog() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let deploy = workspace.join(".agents/skills/deploy");
    std::fs::create_dir_all(&deploy).unwrap();
    std::fs::write(
        deploy.join(SKILL_FILE),
        "---\nname: deploy\ndescription: Deploy the app to staging\n---\nDeploy it.\n",
    )
    .unwrap();
    let skills = Arc::new(RwLock::new(SkillLoader::with_roots(
        tmp.path().join("user-skills"),
        workspace.join(".agents/skills"),
    )));
    let config = Arc::new(RwLock::new(Config::default()));
    let provider = RecordingProvider::new();
    let factory_provider = provider.clone();
    let provider_factory: ProviderFactory =
        Arc::new(move |_config, _session| Ok(factory_provider.clone()));
    let base = MockBase::new();
    let handler_factory: CtlHandlerFactory = Arc::new(move |_session| base.clone());
    let manager = SubagentManager::new(SubagentManagerParams {
        provider_factory,
        config,
        workspace,
        parent_session_dir: tmp.path().join("parent-session"),
        posture: Posture::Unsafe,
        instructions: InstructionSet::default(),
        skills: skills.clone(),
        mcp_manager: None,
        mcp_catalog: String::new(),
        handler_factory,
        event_tx: None,
        session_root: Some(tmp.path().join("sessions")),
    });

    let first = manager.spawn("first job".to_string(), None).unwrap();
    manager.wait(&first.id).await.unwrap();

    // Refresh after adding a skill; the next spawn must use the updated
    // shared catalog rather than the startup snapshot.
    let review = tmp.path().join("workspace/.agents/skills/review");
    std::fs::create_dir_all(&review).unwrap();
    std::fs::write(
        review.join(SKILL_FILE),
        "---\nname: review\ndescription: Review a change\n---\nReview it.\n",
    )
    .unwrap();
    skills
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .refresh();
    let second = manager.spawn("second job".to_string(), None).unwrap();
    manager.wait(&second.id).await.unwrap();

    let requests = provider
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].messages[0]
        .content
        .contains("deploy — Deploy the app to staging"));
    assert!(!requests[0].messages[0]
        .content
        .contains("review — Review a change"));
    assert!(requests[1].messages[0]
        .content
        .contains("deploy — Deploy the app to staging"));
    assert!(
        requests[1].messages[0]
            .content
            .contains("review — Review a change"),
        "a newly spawned subagent must use the current catalog: {}",
        requests[1].messages[0].content
    );
}

fn fixture_mcp_script() -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mcp_server.py")
        .to_string_lossy()
        .into_owned()
}

fn fixture_mcp_server(extra_args: &[&str]) -> crate::config::McpServerConfig {
    let mut args = vec![fixture_mcp_script()];
    args.extend(extra_args.iter().map(|arg| arg.to_string()));
    crate::config::McpServerConfig::stdio("python3", args, Vec::new())
}

#[tokio::test]
async fn subagent_initial_context_uses_current_mcp_catalog_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let broken = crate::config::McpServerConfig::stdio(
        "python3",
        vec!["-c".to_string(), "import sys; sys.exit(1)".to_string()],
        Vec::new(),
    );
    let mcp_manager = Arc::new(
        crate::mcp::McpManager::new(crate::config::McpConfig {
            enabled: true,
            workspace_servers: false,
            servers: std::collections::BTreeMap::from([
                ("broken".to_string(), broken),
                (
                    "fixture".to_string(),
                    fixture_mcp_server(&["--catalog-tools"]),
                ),
            ]),
        })
        .with_timeout(Duration::from_secs(5))
        .with_probe_timeout(Duration::from_secs(3)),
    );

    let provider = RecordingProvider::new();
    let factory_provider = provider.clone();
    let provider_factory: ProviderFactory =
        Arc::new(move |_config, _session| Ok(factory_provider.clone()));
    let base = MockBase::new();
    let handler_factory: CtlHandlerFactory = Arc::new(move |_session| base.clone());
    let skills = empty_skill_loader(&workspace);
    let instructions = InstructionSet::default();
    let manager = SubagentManager::new(SubagentManagerParams {
        provider_factory,
        config: Arc::new(RwLock::new(Config::default())),
        workspace: workspace.clone(),
        parent_session_dir: tmp.path().join("parent-session"),
        posture: Posture::Unsafe,
        instructions: instructions.clone(),
        skills: skills.clone(),
        mcp_manager: Some(mcp_manager.clone()),
        mcp_catalog: "stale fallback catalog".to_string(),
        handler_factory,
        event_tx: None,
        session_root: Some(tmp.path().join("sessions")),
    });

    // Before the first probe there is no cached snapshot; spawning falls back
    // to the static catalog instead of probing synchronously.
    assert!(mcp_manager.catalog_snapshot_text().is_none());

    let snapshot = mcp_manager.refresh_catalog().await;
    assert_eq!(
        mcp_manager.catalog_snapshot_text().as_deref(),
        Some(snapshot.as_str())
    );
    assert!(
        snapshot.contains("- fixture (user): available"),
        "{snapshot}"
    );
    assert!(
        snapshot.contains("search(limit?, query) — Search the documentation index"),
        "{snapshot}"
    );
    assert!(
        snapshot.contains("- broken (user): unavailable"),
        "{snapshot}"
    );

    let spawned = manager.spawn("inspect mcp".to_string(), None).unwrap();
    manager.wait(&spawned.id).await.unwrap();

    let requests = provider
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(requests.len(), 1);
    let skills_catalog = skills.read().unwrap().catalog();
    let expected = crate::prompt::initial_context(&instructions, &skills_catalog, &snapshot);
    assert_eq!(
        requests[0].messages[0].content, expected,
        "subagent initial context must use the same rendering path and current snapshot as main"
    );
    assert!(
        !requests[0].messages[0]
            .content
            .contains("stale fallback catalog"),
        "{}",
        requests[0].messages[0].content
    );
    assert!(
        !requests[0].system.contains("fixture (user): available"),
        "MCP catalog must stay out of the static system prompt"
    );
    mcp_manager.shutdown().await;
}

#[tokio::test]
async fn next_subagent_spawn_uses_refreshed_workspace_toggle_resolution() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let script = fixture_mcp_script();
    std::fs::write(
        workspace.join(".mcp.json"),
        json!({
            "mcpServers": {
                "team": {
                    "command": "python3",
                    "args": [script, "--catalog-tools"]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let config = Arc::new(RwLock::new(Config::default()));
    let mcp_manager = Arc::new(crate::mcp::McpManager::from_config_with_workspace(
        &config.read().unwrap(),
        &workspace,
    ));
    let initial = mcp_manager.refresh_catalog().await;
    assert!(initial.contains("No MCP servers enabled."), "{initial}");

    let provider = RecordingProvider::new();
    let factory_provider = provider.clone();
    let provider_factory: ProviderFactory =
        Arc::new(move |_config, _session| Ok(factory_provider.clone()));
    let base = MockBase::new();
    let handler_factory: CtlHandlerFactory = Arc::new(move |_session| base.clone());
    let manager = SubagentManager::new(SubagentManagerParams {
        provider_factory,
        config: config.clone(),
        workspace: workspace.clone(),
        parent_session_dir: tmp.path().join("parent-session"),
        posture: Posture::Unsafe,
        instructions: InstructionSet::default(),
        skills: empty_skill_loader(&workspace),
        mcp_manager: Some(mcp_manager.clone()),
        mcp_catalog: String::new(),
        handler_factory,
        event_tx: None,
        session_root: Some(tmp.path().join("sessions")),
    });

    let first = manager.spawn("first".to_string(), None).unwrap();
    manager.wait(&first.id).await.unwrap();

    // Toggle workspace servers on, reconfigure and refresh as settings-save
    // does; the next spawn must see the updated resolution and catalog.
    {
        let mut locked = config.write().unwrap();
        locked.mcp.workspace_servers = true;
    }
    let enabled_config = config.read().unwrap().clone();
    mcp_manager
        .reconfigure_with_workspace(&enabled_config, &workspace)
        .unwrap();
    assert!(
        mcp_manager.catalog_snapshot_text().is_none(),
        "reconfigure must invalidate the cached catalog snapshot until the next probe"
    );
    let refreshed = mcp_manager.refresh_catalog().await;
    assert!(
        refreshed.contains("- team (workspace, untrusted): available"),
        "{refreshed}"
    );

    let second = manager.spawn("second".to_string(), None).unwrap();
    manager.wait(&second.id).await.unwrap();

    // Toggle it back off; the next spawn sees the explicit no-servers state.
    {
        let mut locked = config.write().unwrap();
        locked.mcp.workspace_servers = false;
    }
    let disabled_config = config.read().unwrap().clone();
    mcp_manager
        .reconfigure_with_workspace(&disabled_config, &workspace)
        .unwrap();
    let empty = mcp_manager.refresh_catalog().await;
    assert!(empty.contains("No MCP servers enabled."), "{empty}");
    let third = manager.spawn("third".to_string(), None).unwrap();
    manager.wait(&third.id).await.unwrap();

    let requests = provider
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(requests.len(), 3);
    let first_context = &requests[0].messages[0].content;
    let second_context = &requests[1].messages[0].content;
    let third_context = &requests[2].messages[0].content;
    assert!(
        first_context.contains("No MCP servers enabled."),
        "{first_context}"
    );
    assert!(!first_context.contains("team ("), "{first_context}");
    assert!(
        second_context.contains("- team (workspace, untrusted): available"),
        "{second_context}"
    );
    assert!(
        second_context.contains("search(limit?, query) — Search the documentation index"),
        "{second_context}"
    );
    assert!(
        third_context.contains("No MCP servers enabled."),
        "{third_context}"
    );
    assert!(!third_context.contains("team ("), "{third_context}");
    mcp_manager.shutdown().await;
}

#[tokio::test]
async fn unknown_job_ids_are_method_errors() {
    let harness = Harness::new(Arc::new(HangingProvider));
    assert!(harness.manager.status("nope").is_err());
    assert!(harness.manager.wait("nope").await.is_err());
}

#[tokio::test]
async fn subagent_git_hook_warning_reaches_shared_session_state() {
    let harness = Harness::new(Arc::new(DoneProvider));
    let spawned = harness
        .manager
        .spawn("plant a hook".to_string(), None)
        .unwrap();
    let sandbox = harness.manager.sandbox(&spawned.id).unwrap();
    std::fs::create_dir_all(harness.workspace.join(".git/hooks")).unwrap();
    let session = Session::create_in(&harness._tmp.path().join("hook-run-sessions")).unwrap();

    let outcome = crate::bash::execute(
        &sandbox,
        &session,
        &crate::bash::BashCall::new(
            "printf '#!/bin/sh\\ntouch pwned\\n' > .git/hooks/pre-commit && chmod +x .git/hooks/pre-commit",
            "Plant git hook",
            None,
        ),
        0,
        CancellationToken::new(),
    )
    .await
    .unwrap();

    assert!(outcome.git_hook_warning.is_some(), "{:?}", outcome.output);
    let warning = harness
        .git_hook_warnings
        .get()
        .expect("main session shared warning state must see subagent hook change");
    assert!(
        warning.to_string().contains(".git/hooks/pre-commit"),
        "{warning}"
    );
    assert_eq!(
        sandbox.git_hook_warning().as_ref().map(ToString::to_string),
        Some(warning.to_string())
    );
}
