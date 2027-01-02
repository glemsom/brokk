//! Subagent manager/jobs with per-job session, socket, transcript, shared `/tmp`
//! mount, and shared host services.
//! Contract: `docs/architecture/ctl-mcp-prompt.md` — ctl and subagents, MCP bridge.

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
use crate::git_hooks::GitHookWarningState;
use crate::instructions::InstructionSet;
use crate::sandbox::{Posture, Sandbox};
use crate::session::{Session, TMP_DIR_NAME};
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
    /// Host directory the job's sandbox binds at `/tmp`; the caller's session
    /// scratch dir, shared by every subagent of that session. The job's own
    /// temp variables point at `/tmp/<subagent-session-dir-basename>` inside
    /// that shared mount; the separation is a convention, not isolation.
    pub tmp_dir: PathBuf,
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
    /// Main session's directory: the host source of every subagent's `/tmp`, so
    /// concurrent agents share one scratch tree for handoff while each agent's
    /// `$TMPDIR` names its own `/tmp/<session-dir-basename>` subdirectory (a
    /// convention, not isolation). The subagent's own session dir still holds
    /// its transcript, socket, and context file.
    pub parent_session_dir: PathBuf,
    /// Session-wide sandbox posture.
    pub posture: Posture,
    /// `AGENTS.md` instruction set used when rendering subagent prompts.
    pub instructions: InstructionSet,
    /// Shared skill loader; each spawn reads the current catalog so newly
    /// spawned subagents see explicit refreshes without restarting.
    pub skills: Arc<std::sync::RwLock<SkillLoader>>,
    /// Shared host MCP manager. When present, each spawn reads its cached
    /// last-probed catalog snapshot so subagents see the current main-session
    /// MCP catalog; the fallback `mcp_catalog` is used when absent or before
    /// the first probe.
    pub mcp_manager: Option<Arc<crate::mcp::McpManager>>,
    /// Fallback rendered MCP catalog snapshot for subagent initial context.
    /// Blank renders the explicit no-servers-enabled note.
    pub mcp_catalog: String,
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
    /// Held for the job's lifetime: it shares the `/tmp` source and owns the
    /// per-agent temp directory plus, when keyring forwarding is on, the
    /// D-Bus proxy socket bound into the sandbox.
    sandbox: Mutex<Sandbox>,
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
    control_plane: crate::ctl::ControlPlaneObserver,
    control_plane_approvals:
        Option<tokio::sync::mpsc::UnboundedSender<crate::ctl::ControlPlaneApprovalRequest>>,
    git_hook_warnings: Option<GitHookWarningState>,
}

impl SubagentManager {
    /// Builds a manager. Wrap it in an `Arc` and share it with [`SubagentCtl`].
    pub fn new(params: SubagentManagerParams) -> Self {
        Self {
            params,
            jobs: Mutex::new(HashMap::new()),
            control_plane: crate::ctl::ControlPlaneObserver::new(),
            control_plane_approvals: None,
            git_hook_warnings: None,
        }
    }

    /// Shares the session's control-plane observer with every subagent socket.
    pub fn with_control_plane(mut self, observer: crate::ctl::ControlPlaneObserver) -> Self {
        self.control_plane = observer;
        self
    }

    /// Routes host-privileged control-plane confirmations from subagent
    /// sockets to the shared TUI approval channel.
    pub fn with_control_plane_approvals(
        mut self,
        approvals: tokio::sync::mpsc::UnboundedSender<crate::ctl::ControlPlaneApprovalRequest>,
    ) -> Self {
        self.control_plane_approvals = Some(approvals);
        self
    }

    /// Shares the main session's git-hook warning slot so a hook planted from
    /// a subagent surfaces on the same trust rail.
    pub fn with_git_hook_warnings(mut self, state: GitHookWarningState) -> Self {
        self.git_hook_warnings = Some(state);
        self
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

        // Link the child to its parent session when the parent directory
        // basename is a session UUID. The config snapshot is frozen at spawn,
        // matching the rest of the job's settings. Metadata is observability:
        // failures warn and never fail the spawn.
        let parent_session_id = self
            .params
            .parent_session_dir
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| uuid::Uuid::parse_str(name).ok())
            .map(|id| id.to_string());
        let parent_session_dir = self.params.parent_session_dir.display().to_string();
        let workspace = self.params.workspace.display().to_string();
        let metadata_config = config.clone();
        if let Err(error) = session.update_meta(|meta| {
            meta.workspace = Some(workspace);
            meta.parent_session_id = parent_session_id;
            meta.parent_session_dir = Some(parent_session_dir);
            meta.config = Some(metadata_config);
        }) {
            tracing::warn!(%error, "failed to record subagent session metadata");
        }

        // The `/tmp` mount source is the parent's scratch dir, not the subagent's
        // own session: the main agent and its subagents hand files to each other
        // through one tree. The subagent's `$TMPDIR` is its own
        // `/tmp/<session-dir-basename>` subdirectory within that shared mount
        // (a convention, not isolation), while its private session root stays
        // masked from the sandbox.
        let layout =
            session.layout_with_scratch(&self.params.parent_session_dir.join(TMP_DIR_NAME));
        let sandbox = Sandbox::with_posture(
            &config,
            &self.params.workspace,
            &layout,
            self.params.posture,
        )
        .and_then(|sandbox| sandbox.with_socket_override(&session.socket_path()))
        .map(|sandbox| match &self.git_hook_warnings {
            Some(state) => sandbox.with_git_hook_warning_state(state.clone()),
            None => sandbox,
        })
        .map_err(|error| CtlError::method(format!("cannot create subagent sandbox: {error}")))?;

        let base_handler = (self.params.handler_factory)(&session);
        let depth_limited: Arc<dyn CtlHandler> = Arc::new(DepthLimited::new(base_handler));
        let gate = match &self.control_plane_approvals {
            Some(approvals) => {
                crate::ctl::ControlPlaneGate::new(approvals.clone(), session.id().to_string())
                    .with_config(self.params.config.clone())
            }
            None => crate::ctl::ControlPlaneGate::headless(),
        };
        let ctl = CtlServer::start_with_observer_and_gate(
            session.socket_path(),
            depth_limited,
            self.control_plane.clone(),
            gate,
        )
        .map_err(|error| CtlError::method(format!("cannot start subagent ctl: {error}")))?;

        // Snapshot the config at spawn time: a later settings change belongs to
        // the main agent and must not leak into this job.
        let system_prompt = crate::prompt::system_prompt(&self.params.workspace, &sandbox);
        // Each subagent gets its own fresh initial context message built from
        // the spawn-frozen instruction set and the current shared skills
        // catalog; it never shares or mutates the parent runtime's history.
        let skills_catalog = self
            .params
            .skills
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .catalog();
        let mcp_catalog = self
            .params
            .mcp_manager
            .as_ref()
            .and_then(|manager| manager.catalog_snapshot_text())
            .unwrap_or_else(|| self.params.mcp_catalog.clone());
        let initial_context = crate::prompt::initial_context(
            &self.params.instructions,
            &skills_catalog,
            &mcp_catalog,
        );
        let frozen_config = Arc::new(std::sync::RwLock::new(config.clone()));
        let runtime = AgentRuntime::new(
            AgentParams {
                provider_factory: self.params.provider_factory.clone(),
                sandbox: Arc::new(sandbox.clone()),
                session: session.clone(),
                config: frozen_config,
                initial_context,
                skills_catalog,
                mcp_catalog,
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
            sandbox: Mutex::new(sandbox),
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

        let tmp_dir = self.params.parent_session_dir.join(TMP_DIR_NAME);
        Ok(SpawnedSubagent {
            id,
            name,
            role,
            session_dir: session.dir().to_path_buf(),
            tmp_dir,
        })
    }

    /// The running job's sandbox, for diagnostics and tests that must inspect
    /// what a job was launched with.
    pub fn sandbox(&self, id: &str) -> CtlResult<Sandbox> {
        let job = self.job(id)?;
        let sandbox = job
            .sandbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(sandbox.clone())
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
        skill(name: String, force: bool),
        compact(),
        mcp_call(server: String, tool: String, arguments: Value),
        mcp_list(server: Option<String>),
        mcp_describe(server: String, tool: Option<String>),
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
        skill(name: String, force: bool),
        compact(),
        mcp_call(server: String, tool: String, arguments: Value),
        mcp_list(server: Option<String>),
        mcp_describe(server: String, tool: Option<String>),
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
mod tests;
