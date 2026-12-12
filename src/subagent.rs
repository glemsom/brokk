//! Subagents: parallel agent jobs with their own session, socket, and
//! transcript (ticket #12).
//!
//! The [`SubagentManager`] owns the jobs. Spawning creates a fresh [`Session`]
//! (own temp dir + `BROKK_SOCK`), an [`AgentRuntime`] that shares the main
//! agent's provider factory/config/workspace, and a depth-limited ctl server so
//! the job's own `bash` calls can use the escape hatch but *cannot* spawn more
//! subagents.
//!
//! ## Composition
//!
//! `main.rs` composes the handlers explicitly:
//!
//! ```text
//! base     = SkillCtl::new(HostCtl::new(), skills, session)
//! manager  = SubagentManager::new(... base.clone() ...)
//! main ctl = SubagentCtl::new(base, manager)   -> start on the main socket
//! sub ctl  = DepthLimited::new(base)            -> start on each subagent socket
//! ```
//!
//! If skills are unavailable, pass a plain `HostCtl` as `base`; the
//! `DepthLimited` wrapper delegates `skill` unchanged and the base decides
//! whether to answer or return its method error.
//!
//! Keeping the base handler separate from [`SubagentCtl`] is what prevents a
//! cycle: subagent servers never see the spawn methods. Ticket #11 (skills) and
//! #17 (polish) can wrap [`DepthLimited`]/[`SubagentCtl`] without touching the
//! manager.
//!
//! ## Lifecycle
//!
//! `spawn` returns a job id immediately and runs the turn in the background.
//! At most [`MAX_CONCURRENT_JOBS`] jobs may be running; completed jobs stay in
//! the manager so their status and final answer remain retrievable. When a job
//! finishes, its ctl server is shut down and its socket removed; the session
//! directory and transcript are kept.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::agent::{AgentEvent, AgentParams, AgentRuntime, ProviderFactory};
use crate::config::Config;
use crate::ctl::{CtlError, CtlHandler, CtlResult, CtlServer, CtlServerHandle};
use crate::sandbox::{Posture, Sandbox};
use crate::session::Session;

/// Maximum number of concurrently running subagent jobs.
pub const MAX_CONCURRENT_JOBS: usize = 4;

/// Lifecycle state of one subagent job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    /// The initial turn is still running.
    Running,
    /// The turn finished; the final answer is available.
    Done,
    /// The turn ended with a harness/provider error.
    Failed,
}

impl JobState {
    /// Lower-case label used by the status method and CLI.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }
}

/// One job's observable state. Completed jobs keep this snapshot so `status`
/// and `wait` keep working after the job has finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobStatus {
    /// Stable job id returned by `spawn`.
    pub id: String,
    /// Derived name shown in the TUI tab.
    pub name: String,
    /// Short role shown next to the tab name.
    pub role: String,
    /// The prompt the job was spawned with.
    pub prompt: String,
    /// Current lifecycle state.
    pub state: JobState,
    /// Seconds spent running (or total runtime once finished).
    pub elapsed_secs: u64,
    /// Final answer, once the job finished.
    pub answer: Option<String>,
    /// Error message, when the job failed.
    pub error: Option<String>,
    /// The job's own session directory.
    pub session_dir: PathBuf,
}

/// Result of a successful spawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnedSubagent {
    /// Job id used by wait/status.
    pub id: String,
    /// Derived tab name.
    pub name: String,
    /// Short role description.
    pub role: String,
    /// The job's own session directory.
    pub session_dir: PathBuf,
}

/// A spawn notification handed to the TUI so it can create a tab and hook the
/// job's event stream into the existing per-tab UI bridge.
pub struct SubagentTabInfo {
    /// Job id.
    pub id: String,
    /// Derived tab name.
    pub name: String,
    /// Short role description.
    pub role: String,
    /// Original prompt (shown as the first user block).
    pub prompt: String,
    /// The job's runtime, so the TUI can run follow-up turns via
    /// `start_turn_in`.
    pub runtime: AgentRuntime,
    /// Cancels this job's turn (Esc on the tab).
    pub cancel: CancellationToken,
}

/// UI bridge events for spawned subagents.
pub enum SubagentUiEvent {
    /// A job was spawned; create its tab and keep the runtime.
    Spawned(SubagentTabInfo),
    /// One event from the job's agent turn.
    Event {
        /// Job id.
        id: String,
        /// The agent event.
        event: AgentEvent,
    },
    /// The job finished; update its tab marker.
    Finished {
        /// Job id.
        id: String,
        /// Final state.
        state: JobState,
    },
}

/// Everything the manager needs from the main process.
pub struct SubagentManagerParams {
    /// Main agent's provider factory, inherited at spawn time.
    pub provider_factory: ProviderFactory,
    /// Shared configuration (provider/model, turn cap, sandbox extras).
    pub config: Arc<std::sync::RwLock<Config>>,
    /// Workspace shared with the main agent.
    pub workspace: PathBuf,
    /// Session-wide sandbox posture.
    pub posture: Posture,
    /// System prompt used for subagent turns.
    pub system_prompt: String,
    /// Base handler for subagent sockets (host methods, plus skills when #11
    /// lands). It is wrapped in [`DepthLimited`] before serving.
    pub base_handler: Arc<dyn CtlHandler>,
    /// Optional bridge into the TUI.
    pub event_tx: Option<mpsc::UnboundedSender<SubagentUiEvent>>,
    /// Optional sessions root (tests); defaults to [`Session::create`].
    pub session_root: Option<PathBuf>,
}

struct JobStateData {
    state: JobState,
    answer: Option<String>,
    error: Option<String>,
    finished_at: Option<Instant>,
}

struct Job {
    id: String,
    name: String,
    role: String,
    prompt: String,
    session: Session,
    started: Instant,
    state: Mutex<JobStateData>,
    finished: watch::Sender<bool>,
    cancel: CancellationToken,
}

impl Job {
    fn status(&self) -> JobStatus {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let end = state.finished_at.unwrap_or_else(Instant::now);
        JobStatus {
            id: self.id.clone(),
            name: self.name.clone(),
            role: self.role.clone(),
            prompt: self.prompt.clone(),
            state: state.state,
            elapsed_secs: end.saturating_duration_since(self.started).as_secs(),
            answer: state.answer.clone(),
            error: state.error.clone(),
            session_dir: self.session.dir().to_path_buf(),
        }
    }

    fn snapshot(&self) -> (JobState, Option<String>) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (state.state, state.answer.clone())
    }
}

/// Owns subagent jobs and enforces the concurrency limit.
pub struct SubagentManager {
    params: SubagentManagerParams,
    jobs: Mutex<HashMap<String, Arc<Job>>>,
}

impl SubagentManager {
    /// Builds a manager. Wrap it in an `Arc` and share it with [`SubagentCtl`].
    pub fn new(params: SubagentManagerParams) -> Self {
        Self {
            params,
            jobs: Mutex::new(HashMap::new()),
        }
    }

    fn jobs_guard(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Job>>> {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Spawns a background subagent and returns its id immediately.
    ///
    /// Returns a method error when the job limit is reached or when the
    /// subagent's session/socket/sandbox cannot be created.
    pub fn spawn(&self, prompt: String) -> CtlResult<SpawnedSubagent> {
        if prompt.trim().is_empty() {
            return Err(CtlError::method("subagent prompt must not be empty"));
        }

        let mut jobs = self.jobs_guard();
        let running = jobs
            .values()
            .filter(|job| job.status().state == JobState::Running)
            .count();
        if running >= MAX_CONCURRENT_JOBS {
            return Err(CtlError::method(format!(
                "too many concurrent subagents ({running}/{MAX_CONCURRENT_JOBS}); wait for one to finish"
            )));
        }

        let session = match &self.params.session_root {
            Some(root) => Session::create_in(root),
            None => Session::create(),
        }
        .map_err(|error| CtlError::method(format!("cannot create subagent session: {error}")))?;

        let config = self
            .params
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let sandbox = Sandbox::with_posture(
            &config,
            &self.params.workspace,
            session.dir(),
            self.params.posture,
        )
        .and_then(|sandbox| sandbox.with_socket_override(&session.socket_path()))
        .map_err(|error| CtlError::method(format!("cannot create subagent sandbox: {error}")))?;

        let depth_limited: Arc<dyn CtlHandler> =
            Arc::new(DepthLimited::new(self.params.base_handler.clone()));
        let ctl = CtlServer::start(session.socket_path(), depth_limited)
            .map_err(|error| CtlError::method(format!("cannot start subagent ctl: {error}")))?;

        let runtime = AgentRuntime::new(AgentParams {
            provider_factory: self.params.provider_factory.clone(),
            sandbox: Arc::new(sandbox),
            session: session.clone(),
            config: self.params.config.clone(),
            system_prompt: self.params.system_prompt.clone(),
        });
        let handle = runtime
            .spawn_turn(prompt.clone())
            .map_err(|error| CtlError::method(format!("cannot start subagent turn: {error}")))?;
        let AgentHandleParts {
            events,
            cancel,
            join,
        } = AgentHandleParts::from(handle);

        let id = uuid::Uuid::now_v7().to_string();
        let name = derive_name(&prompt);
        let role = "subagent".to_string();
        let (finished, _) = watch::channel(false);
        let job = Arc::new(Job {
            id: id.clone(),
            name: name.clone(),
            role: role.clone(),
            prompt,
            session: session.clone(),
            started: Instant::now(),
            state: Mutex::new(JobStateData {
                state: JobState::Running,
                answer: None,
                error: None,
                finished_at: None,
            }),
            finished,
            cancel: cancel.clone(),
        });
        jobs.insert(id.clone(), job.clone());
        drop(jobs);

        if let Some(tx) = &self.params.event_tx {
            let _ = tx.send(SubagentUiEvent::Spawned(SubagentTabInfo {
                id: id.clone(),
                name: name.clone(),
                role: role.clone(),
                prompt: job.prompt.clone(),
                runtime: runtime.clone(),
                cancel,
            }));
        }

        let event_tx = self.params.event_tx.clone();
        let job_id = id.clone();
        tokio::spawn(async move {
            forward_job(job_id, job, events, join, ctl, event_tx).await;
        });

        Ok(SpawnedSubagent {
            id,
            name,
            role,
            session_dir: session.dir().to_path_buf(),
        })
    }

    /// Blocks until `id` finishes and returns its final answer.
    pub async fn wait(&self, id: &str) -> CtlResult<String> {
        let job = self.job(id)?;
        let mut finished = job.finished.subscribe();
        loop {
            let (state, answer) = job.snapshot();
            if state != JobState::Running {
                return Ok(answer.unwrap_or_default());
            }
            if *finished.borrow() {
                continue;
            }
            if finished.changed().await.is_err() {
                // The forwarding task is the only sender; if it vanished the
                // stored state is authoritative.
                let (state, answer) = job.snapshot();
                if state == JobState::Running {
                    return Err(CtlError::method(format!(
                        "subagent {id} stopped without reporting a result"
                    )));
                }
                return Ok(answer.unwrap_or_default());
            }
        }
    }

    /// Returns a one-job status snapshot. Unknown ids are method errors.
    pub fn status(&self, id: &str) -> CtlResult<JobStatus> {
        Ok(self.job(id)?.status())
    }

    /// All known jobs, oldest insertion first (HashMap order is not stable, so
    /// sort by start time via the id's time ordering).
    pub fn jobs(&self) -> Vec<JobStatus> {
        let mut all: Vec<JobStatus> = self.jobs_guard().values().map(|job| job.status()).collect();
        all.sort_by(|a, b| a.id.cmp(&b.id));
        all
    }

    /// Cancels one job's running turn (if any). Returns whether the id exists.
    pub fn cancel(&self, id: &str) -> bool {
        match self.jobs_guard().get(id) {
            Some(job) => {
                job.cancel.cancel();
                true
            }
            None => false,
        }
    }

    /// Cancels every running job. Used when the TUI exits.
    pub fn cancel_all(&self) {
        for job in self.jobs_guard().values() {
            job.cancel.cancel();
        }
    }

    fn job(&self, id: &str) -> CtlResult<Arc<Job>> {
        self.jobs_guard()
            .get(id)
            .cloned()
            .ok_or_else(|| CtlError::method(format!("unknown subagent job: {id}")))
    }
}

struct AgentHandleParts {
    events: mpsc::UnboundedReceiver<AgentEvent>,
    cancel: CancellationToken,
    join: tokio::task::JoinHandle<()>,
}

impl From<crate::agent::AgentHandle> for AgentHandleParts {
    fn from(handle: crate::agent::AgentHandle) -> Self {
        Self {
            events: handle.events,
            cancel: handle.cancel,
            join: handle.join,
        }
    }
}

async fn forward_job(
    id: String,
    job: Arc<Job>,
    mut events: mpsc::UnboundedReceiver<AgentEvent>,
    join: tokio::task::JoinHandle<()>,
    ctl: CtlServerHandle,
    event_tx: Option<mpsc::UnboundedSender<SubagentUiEvent>>,
) {
    let mut answer = String::new();
    let mut error: Option<String> = None;

    while let Some(event) = events.recv().await {
        match &event {
            AgentEvent::AssistantComplete(text) => answer = text.clone(),
            AgentEvent::Error(message) => error = Some(message.clone()),
            _ => {}
        }
        if let Some(tx) = &event_tx {
            let _ = tx.send(SubagentUiEvent::Event {
                id: id.clone(),
                event,
            });
        }
    }
    let _ = join.await;

    // Remove the job's socket before declaring it done, so a completed job
    // never leaves a reachable ctl server behind.
    let _ = ctl.shutdown().await;

    let state = if error.is_some() {
        JobState::Failed
    } else {
        JobState::Done
    };
    {
        let mut data = job
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        data.state = state;
        data.answer = Some(answer);
        data.error = error;
        data.finished_at = Some(Instant::now());
    }
    let _ = job.finished.send(true);
    if let Some(tx) = &event_tx {
        let _ = tx.send(SubagentUiEvent::Finished { id, state });
    }
}

/// Derives a short tab name from the first few words of the prompt.
pub fn derive_name(prompt: &str) -> String {
    let mut name = prompt
        .split_whitespace()
        .take(4)
        .collect::<Vec<_>>()
        .join(" ");
    if name.is_empty() {
        name = "subagent".to_string();
    }
    const MAX_CHARS: usize = 28;
    if name.chars().count() > MAX_CHARS {
        name = name.chars().take(MAX_CHARS - 1).collect();
        name.push('…');
    }
    name
}

/// Delegates every method except `subagent_*` to `inner`.
///
/// Subagent sockets are served through this wrapper: they may open
/// browsers/notifications/read skills, but one level is the depth cap.
pub struct DepthLimited<H: CtlHandler + ?Sized> {
    inner: Arc<H>,
}

impl<H: CtlHandler + ?Sized> DepthLimited<H> {
    /// Wraps a base handler. The usual call site is
    /// `DepthLimited::new(base.clone())` where `base: Arc<dyn CtlHandler>`.
    pub fn new(inner: Arc<H>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl<H: CtlHandler + ?Sized> CtlHandler for DepthLimited<H> {
    async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
        self.inner.open_in_browser(target).await
    }

    async fn notify(&self, title: String, body: String) -> CtlResult<Value> {
        self.inner.notify(title, body).await
    }

    async fn subagent_spawn(&self, _prompt: String) -> CtlResult<Value> {
        Err(depth_error())
    }

    async fn subagent_wait(&self, _id: String) -> CtlResult<Value> {
        Err(depth_error())
    }

    async fn subagent_status(&self, _id: String) -> CtlResult<Value> {
        Err(depth_error())
    }

    async fn skill(&self, name: String) -> CtlResult<Value> {
        self.inner.skill(name).await
    }
}

fn depth_error() -> CtlError {
    CtlError::method("subagents cannot spawn or inspect subagents (depth limit: one level)")
}

/// The main agent's ctl handler: owns `subagent_*`, delegates the rest.
pub struct SubagentCtl<H: CtlHandler + ?Sized> {
    inner: Arc<H>,
    manager: Arc<SubagentManager>,
}

impl<H: CtlHandler + ?Sized> SubagentCtl<H> {
    /// Composes the subagent methods over `inner` (host methods, and skills once
    /// #11 lands).
    pub fn new(inner: Arc<H>, manager: Arc<SubagentManager>) -> Self {
        Self { inner, manager }
    }
}

#[async_trait]
impl<H: CtlHandler + ?Sized> CtlHandler for SubagentCtl<H> {
    async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
        self.inner.open_in_browser(target).await
    }

    async fn notify(&self, title: String, body: String) -> CtlResult<Value> {
        self.inner.notify(title, body).await
    }

    async fn subagent_spawn(&self, prompt: String) -> CtlResult<Value> {
        let spawned = self.manager.spawn(prompt)?;
        Ok(json!({
            "id": spawned.id,
            "name": spawned.name,
            "role": spawned.role,
        }))
    }

    async fn subagent_wait(&self, id: String) -> CtlResult<Value> {
        Ok(Value::String(self.manager.wait(&id).await?))
    }

    async fn subagent_status(&self, id: String) -> CtlResult<Value> {
        let status = self.manager.status(&id)?;
        Ok(json!({
            "id": status.id,
            "name": status.name,
            "status": status.state.as_str(),
            "elapsed_secs": status.elapsed_secs,
        }))
    }

    async fn skill(&self, name: String) -> CtlResult<Value> {
        self.inner.skill(name).await
    }
}

#[cfg(test)]
mod tests {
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
    use crate::provider::{Provider, ProviderRequest, StreamEvent, ToolCall};
    use std::time::Duration;

    struct Harness {
        _tmp: tempfile::TempDir,
        workspace: PathBuf,
        base: Arc<MockBase>,
        manager: Arc<SubagentManager>,
        events: mpsc::UnboundedReceiver<SubagentUiEvent>,
    }

    impl Harness {
        fn new(provider: Arc<dyn Provider>) -> Self {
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
            let base = MockBase::new();
            let (event_tx, events) = mpsc::unbounded_channel();
            let factory: ProviderFactory = Arc::new(move |_config| Ok(provider.clone()));
            let manager = Arc::new(SubagentManager::new(SubagentManagerParams {
                provider_factory: factory,
                config: config.clone(),
                workspace: workspace.clone(),
                posture: Posture::Unsafe,
                system_prompt: "You are Brokk.".to_string(),
                base_handler: base.clone(),
                event_tx: Some(event_tx),
                session_root: Some(tmp.path().join("sessions")),
            }));
            Self {
                _tmp: tmp,
                workspace,
                base,
                manager,
                events,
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
                None => {
                    let _ = tx.send(Ok(StreamEvent::Done)).await;
                }
            }
            Ok(())
        }
    }

    struct MockBase {
        opens: AtomicUsize,
        notifies: AtomicUsize,
        skills: AtomicUsize,
    }

    impl MockBase {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                opens: AtomicUsize::new(0),
                notifies: AtomicUsize::new(0),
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

        async fn notify(&self, title: String, body: String) -> CtlResult<Value> {
            self.notifies.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "notified": true, "title": title, "body": body }))
        }

        async fn skill(&self, name: String) -> CtlResult<Value> {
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
            .spawn("investigate the flaky test".to_string())
            .unwrap();
        assert!(!spawned.id.is_empty());
        assert_eq!(spawned.name, "investigate the flaky test");

        let tab = harness.drain_spawned().expect("spawned tab");
        assert_eq!(tab.id, spawned.id);
        assert_eq!(tab.role, "subagent");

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
    async fn fifth_concurrent_spawn_is_a_method_error() {
        let harness = Harness::new(Arc::new(HangingProvider));
        for index in 0..MAX_CONCURRENT_JOBS {
            harness
                .manager
                .spawn(format!("job {index}"))
                .expect("spawn within limit");
        }

        let error = harness.manager.spawn("fifth".to_string()).unwrap_err();
        assert!(
            error.to_string().contains("too many concurrent subagents"),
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
        assert!(limited
            .notify("T".to_string(), "B".to_string())
            .await
            .is_ok());
        assert_eq!(
            limited.skill("deploy".to_string()).await.unwrap(),
            json!("skill deploy")
        );
        assert_eq!(base.opens.load(Ordering::SeqCst), 1);
        assert_eq!(base.notifies.load(Ordering::SeqCst), 1);
        assert_eq!(base.skills.load(Ordering::SeqCst), 1);

        for result in [
            limited.subagent_spawn("nested".to_string()).await,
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

        let spawned = harness.manager.spawn("slow job".to_string()).unwrap();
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
    async fn subagent_socket_is_owner_only_and_removed_when_the_job_finishes() {
        let gate = Arc::new(Notify::new());
        let harness = Harness::new(Arc::new(GatedProvider { gate: gate.clone() }));

        let spawned = harness.manager.spawn("socket test".to_string()).unwrap();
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
            .spawn("record the socket".to_string())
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
    async fn unknown_job_ids_are_method_errors() {
        let harness = Harness::new(Arc::new(HangingProvider));
        assert!(harness.manager.status("nope").is_err());
        assert!(harness.manager.wait("nope").await.is_err());
    }
}
