//! Subagents: parallel agent jobs with their own session, socket, and
//! transcript.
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
//! cycle: subagent servers never see the spawn methods. Skills and other
//! handlers wrap [`DepthLimited`]/[`SubagentCtl`] without touching the manager.
//!
//! ## Lifecycle
//!
//! `spawn` returns a job id immediately and runs the turn in the background.
//! At most `Config::subagent_max_concurrent_jobs` jobs may be running; completed jobs stay in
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
use crate::ctl::methods::delegate_ctl;
use crate::ctl::{CtlError, CtlHandler, CtlResult, CtlServer, CtlServerHandle};
use crate::instructions::InstructionSet;
use crate::sandbox::{Posture, Sandbox};
use crate::session::Session;
use crate::skills::SkillLoader;

/// Builds the base ctl handler for a subagent's own session.
pub type CtlHandlerFactory = Arc<dyn Fn(&Session) -> Arc<dyn CtlHandler> + Send + Sync>;

/// Lifecycle state of one subagent job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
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
    pub name: String,
    pub role: String,
    pub prompt: String,
    pub state: JobState,
    /// Seconds spent running (or total runtime once finished).
    pub elapsed_secs: u64,
    pub answer: Option<String>,
    pub error: Option<String>,
    pub session_dir: PathBuf,
}

/// Result of a successful spawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnedSubagent {
    /// Job id used by wait/status.
    pub id: String,
    pub name: String,
    pub role: String,
    pub session_dir: PathBuf,
}

/// A spawn notification handed to the TUI so it can create a tab and hook the
/// job's event stream into the existing per-tab UI bridge.
pub struct SubagentTabInfo {
    pub id: String,
    pub name: String,
    pub role: String,
    pub prompt: String,
    /// The job's runtime, so the TUI can run follow-up turns via
    /// `start_turn_in`.
    pub runtime: AgentRuntime,
    /// Cancels this job's turn (Esc on the tab).
    pub cancel: CancellationToken,
    pub session_id: String,
    pub session_dir: PathBuf,
    pub model: String,
    pub context_window: usize,
    pub turn_cap: u32,
}

/// UI bridge events for spawned subagents.
pub enum SubagentUiEvent {
    /// A job was spawned; create its tab and keep the runtime.
    Spawned(SubagentTabInfo),
    Event {
        id: String,
        event: AgentEvent,
    },
    Finished {
        id: String,
        state: JobState,
    },
}

/// Everything the manager needs from the main process.
pub struct SubagentManagerParams {
    pub provider_factory: ProviderFactory,
    /// Shared configuration (provider/model, turn cap, sandbox extras).
    pub config: Arc<std::sync::RwLock<Config>>,
    pub workspace: PathBuf,
    /// Session-wide sandbox posture.
    pub posture: Posture,
    /// `AGENTS.md` instruction set used when rendering subagent prompts.
    pub instructions: InstructionSet,
    /// Shared skill loader; each spawn reads the current catalog so newly
    /// spawned subagents see rescans without restarting.
    pub skills: Arc<std::sync::RwLock<SkillLoader>>,
    /// Called with the subagent's own [`Session`] so `brokk ctl skill` records
    /// into that subagent's transcript, never the main one. The result is
    /// wrapped in [`DepthLimited`] before serving.
    pub handler_factory: CtlHandlerFactory,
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
    /// `name` is an optional short title; blank or missing titles fall back to
    /// [`derive_name`]. The resolved name is fixed at spawn so tabs, toasts,
    /// and mission cards refer to the job consistently.
    ///
    /// Returns a method error when the job limit is reached or when the
    /// subagent's session/socket/sandbox cannot be created.
    pub fn spawn(&self, prompt: String, name: Option<String>) -> CtlResult<SpawnedSubagent> {
        if prompt.trim().is_empty() {
            return Err(CtlError::method("subagent prompt must not be empty"));
        }
        let name = match name.as_deref().and_then(normalize_name) {
            Some(name) => name,
            None => derive_name(&prompt),
        };

        let config = self
            .params
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let max_jobs = config.subagent_max_concurrent_jobs;

        let mut jobs = self.jobs_guard();
        let running = jobs
            .values()
            .filter(|job| job.status().state == JobState::Running)
            .count();
        if running >= max_jobs {
            return Err(CtlError::method(format!(
                "too many concurrent subagents ({running}/{max_jobs}); wait for one to finish"
            )));
        }

        let session = match &self.params.session_root {
            Some(root) => Session::create_in(root),
            None => Session::create(),
        }
        .map_err(|error| CtlError::method(format!("cannot create subagent session: {error}")))?;

        let sandbox = Sandbox::with_posture(
            &config,
            &self.params.workspace,
            session.dir(),
            self.params.posture,
        )
        .and_then(|sandbox| sandbox.with_socket_override(&session.socket_path()))
        .map_err(|error| CtlError::method(format!("cannot create subagent sandbox: {error}")))?;

        let base_handler = (self.params.handler_factory)(&session);
        let depth_limited: Arc<dyn CtlHandler> = Arc::new(DepthLimited::new(base_handler));
        let ctl = CtlServer::start(session.socket_path(), depth_limited)
            .map_err(|error| CtlError::method(format!("cannot start subagent ctl: {error}")))?;

        // Snapshot the config at spawn time: a later settings change belongs to
        // the main agent and must not leak into this job.
        let system_prompt =
            crate::prompt::system_prompt(&self.params.workspace, &sandbox, &session.context_path());
        // Each subagent gets its own fresh initial context message built from
        // the spawn-frozen instruction set and the current shared skills
        // catalog; it never shares or mutates the parent runtime's history.
        let skills_catalog = self
            .params
            .skills
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .catalog();
        let initial_context =
            crate::prompt::initial_context(&self.params.instructions, &skills_catalog);
        let frozen_config = Arc::new(std::sync::RwLock::new(config.clone()));
        let runtime = AgentRuntime::new(
            AgentParams {
                provider_factory: self.params.provider_factory.clone(),
                sandbox: Arc::new(sandbox),
                session: session.clone(),
                config: frozen_config,
                initial_context,
                skills_catalog,
            },
            system_prompt,
        );
        let handle = runtime
            .spawn_turn(prompt.clone())
            .map_err(|error| CtlError::method(format!("cannot start subagent turn: {error}")))?;
        let AgentHandleParts {
            events,
            cancel,
            join,
        } = AgentHandleParts::from(handle);

        let id = uuid::Uuid::now_v7().to_string();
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
                session_id: session.id().to_string(),
                session_dir: session.dir().to_path_buf(),
                model: config.provider.model.clone(),
                context_window: config.provider.context_window,
                turn_cap: config.session_turn_cap,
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
                return finished_result(&job, id, state, answer);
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
                return finished_result(&job, id, state, answer);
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

/// Maps a finished job to its method result.
///
/// A failed job is a method error (CLI exit 1) carrying the failure message;
/// never a successful empty answer.
fn finished_result(
    job: &Job,
    id: &str,
    state: JobState,
    answer: Option<String>,
) -> CtlResult<String> {
    match state {
        JobState::Done => Ok(answer.unwrap_or_default()),
        JobState::Failed => {
            let message = job
                .status()
                .error
                .unwrap_or_else(|| format!("subagent {id} failed"));
            Err(CtlError::method(message))
        }
        JobState::Running => Err(CtlError::method(format!("subagent {id} is still running"))),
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

const MAX_NAME_CHARS: usize = 40;

pub fn derive_name(prompt: &str) -> String {
    let mut name = prompt
        .split_whitespace()
        .take(4)
        .collect::<Vec<_>>()
        .join(" ");
    if name.is_empty() {
        name = "subagent".to_string();
    }
    clip_name(&name)
}

fn clip_name(name: &str) -> String {
    if name.chars().count() <= MAX_NAME_CHARS {
        return name.to_string();
    }
    let mut clipped: String = name.chars().take(MAX_NAME_CHARS - 1).collect();
    clipped.push('…');
    clipped
}

/// Normalizes a caller-supplied title: first non-empty line, control
/// characters removed, trimmed, clipped. Returns `None` when nothing remains.
fn normalize_name(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|line| !line.is_empty())?;
    let cleaned: String = line.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return None;
    }
    Some(clip_name(cleaned))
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
    delegate_ctl!(inner;
        open_in_browser(target: String),
        notify(title: String, body: String),
        skill(name: String, force: bool),
        compact(),
    );

    async fn subagent_spawn(&self, _prompt: String, _name: Option<String>) -> CtlResult<Value> {
        Err(depth_error())
    }

    async fn subagent_wait(&self, _id: String) -> CtlResult<Value> {
        Err(depth_error())
    }

    async fn subagent_status(&self, _id: String) -> CtlResult<Value> {
        Err(depth_error())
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
    /// Composes the subagent methods over `inner` (host and skill methods).
    pub fn new(inner: Arc<H>, manager: Arc<SubagentManager>) -> Self {
        Self { inner, manager }
    }
}

#[async_trait]
impl<H: CtlHandler + ?Sized> CtlHandler for SubagentCtl<H> {
    delegate_ctl!(inner;
        open_in_browser(target: String),
        notify(title: String, body: String),
        skill(name: String, force: bool),
        compact(),
    );

    async fn subagent_spawn(&self, prompt: String, name: Option<String>) -> CtlResult<Value> {
        let spawned = self.manager.spawn(prompt, name)?;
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

    struct Harness {
        _tmp: tempfile::TempDir,
        workspace: PathBuf,
        config: Arc<RwLock<Config>>,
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
            let factory: ProviderFactory = Arc::new(move |_config, _session| Ok(provider.clone()));
            let handler_base = base.clone();
            let handler_factory: CtlHandlerFactory = Arc::new(move |_session| handler_base.clone());
            let manager = Arc::new(SubagentManager::new(SubagentManagerParams {
                provider_factory: factory,
                config: config.clone(),
                workspace: workspace.clone(),
                posture: Posture::Unsafe,
                instructions: InstructionSet::default(),
                skills: empty_skill_loader(&workspace),
                handler_factory,
                event_tx: Some(event_tx),
                session_root: Some(tmp.path().join("sessions")),
            }));
            Self {
                _tmp: tmp,
                workspace,
                config,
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
        let handler_factory: CtlHandlerFactory = Arc::new(move |session| {
            // The factory receives the subagent session; the handler must
            // record there, not in any main-session capture.
            Arc::new(SkillCtl::new(
                HostCtl::new(),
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
            posture: Posture::Unsafe,
            instructions: InstructionSet::default(),
            skills: empty_skill_loader(&workspace),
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
            posture: Posture::Unsafe,
            instructions: InstructionSet::default(),
            skills: empty_skill_loader(&workspace),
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
        assert!(limited
            .notify("T".to_string(), "B".to_string())
            .await
            .is_ok());
        assert_eq!(
            limited.skill("deploy".to_string(), false).await.unwrap(),
            json!("skill deploy")
        );
        assert_eq!(base.opens.load(Ordering::SeqCst), 1);
        assert_eq!(base.notifies.load(Ordering::SeqCst), 1);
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

        let transcript =
            std::fs::read_to_string(spawned.session_dir.join("transcript.jsonl")).unwrap();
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
        assert!(output.contains("\n\nok\n"), "{output}");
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
            posture: Posture::Unsafe,
            instructions: InstructionSet::default(),
            skills: empty_skill_loader(&workspace),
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
        assert!(system.contains("batch independent work"), "{system}");
        assert!(system.contains("## Web"), "{system}");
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
        let catalog = "- deploy — Deploy the app to staging";
        let expected_context = crate::prompt::initial_context(&instructions, catalog);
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
            posture: Posture::Unsafe,
            instructions: instructions.clone(),
            skills: empty_skill_loader(&workspace),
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
            parent_session.dir(),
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
            assert!(
                request.system.contains("## Security and trust"),
                "{}",
                request.system
            );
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
    async fn each_subagent_runtime_has_its_own_editable_context_file() {
        let provider = RecordingProvider::new();
        let harness = Harness::new(provider.clone());

        let parent_session =
            Session::create_in(&harness._tmp.path().join("parent-sessions")).unwrap();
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
            parent_session.dir(),
            Posture::Unsafe,
            &std::env::current_exe().unwrap(),
        )
        .unwrap();
        let factory_provider = provider.clone();
        let parent_system_prompt = crate::prompt::system_prompt(
            &harness.workspace,
            &parent_sandbox,
            &parent_session.context_path(),
        );
        let parent = AgentRuntime::new(
            AgentParams {
                provider_factory: Arc::new(move |_config, _session| Ok(factory_provider.clone())),
                sandbox: Arc::new(parent_sandbox),
                session: parent_session,
                config: Arc::new(RwLock::new(parent_config)),
                initial_context: "parent context".to_string(),
                skills_catalog: crate::prompt::empty_catalog(),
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
        assert!(parent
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
        let first_context =
            std::fs::read_to_string(first.session_dir.join("context.json")).unwrap();
        let second_context =
            std::fs::read_to_string(second.session_dir.join("context.json")).unwrap();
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
        assert!(requests[0]
            .system
            .contains(&parent_context_path.display().to_string()));
        assert!(requests[1]
            .system
            .contains(&first.session_dir.join("context.json").display().to_string()));
        assert!(requests[2].system.contains(
            &second
                .session_dir
                .join("context.json")
                .display()
                .to_string()
        ));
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
            assert!(request.system.contains("## Security and trust"));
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
            posture: Posture::Unsafe,
            instructions: InstructionSet::default(),
            skills: skills.clone(),
            handler_factory,
            event_tx: None,
            session_root: Some(tmp.path().join("sessions")),
        });

        let first = manager.spawn("first job".to_string(), None).unwrap();
        manager.wait(&first.id).await.unwrap();

        // Rescan after adding a skill; the next spawn must use the updated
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
            .scan();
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

    #[tokio::test]
    async fn unknown_job_ids_are_method_errors() {
        let harness = Harness::new(Arc::new(HangingProvider));
        assert!(harness.manager.status("nope").is_err());
        assert!(harness.manager.wait("nope").await.is_err());
    }
}
