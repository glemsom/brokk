//! Public agent runtime facade: [`AgentRuntime`], [`AgentParams`],
//! [`AgentEvent`], and [`AgentHandle`].
//!
//! `AgentRuntime` delegates turn execution and shared runtime state to
//! `crate::turn`. See `docs/architecture/runtime.md` for the agent and turn contracts.

use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::bash::BashOutcome;
use crate::config::{Config, ProviderConfig};
use crate::provider::{ChatMessage, Provider, Usage, UsagePurpose};
use crate::sandbox::Sandbox;
use crate::session::Session;
use crate::turn::RuntimeCore;

/// Builds a provider from the current configuration and session.
pub type ProviderFactory =
    Arc<dyn Fn(&ProviderConfig, &Session) -> anyhow::Result<Arc<dyn Provider>> + Send + Sync>;

/// Everything one agent needs. Cheap to clone; the runtime wraps it in an
/// `Arc`.
#[derive(Clone)]
pub struct AgentParams {
    /// Called at the start of every turn from the current config, so a model
    /// switch applies to the next turn.
    pub provider_factory: ProviderFactory,
    /// Sandbox used for every `bash` call.
    pub sandbox: Arc<Sandbox>,
    pub session: Session,
    /// Shared configuration: turn cap, provider/model, context window.
    pub config: Arc<std::sync::RwLock<Config>>,
    /// Harness-generated initial context message delivered once before the
    /// first user prompt: provenance-labeled project instructions and the
    /// skills catalog. It is model history, never a UI/transcript message.
    pub initial_context: String,
    /// The skills catalog already embedded in `initial_context`. The runtime
    /// tracks this as the last delivered catalog and reports later changes as
    /// compact harness notes at turn boundaries.
    pub skills_catalog: String,
    /// The MCP catalog section already embedded in `initial_context`. Tracked
    /// independently from the skills catalog and delivered as its own compact
    /// harness note at the next turn boundary when it changes.
    pub mcp_catalog: String,
}

/// The notice emitted when a turn is interrupted (Esc).
pub const INTERRUPTED_NOTICE: &str = "interrupted";

/// Events streamed to the UI for one turn.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    Status(String),
    /// An agent turn (one provider request) started; carries the runtime's
    /// cumulative agent-turn count.
    TurnStarted(u32),
    /// A fragment of assistant text.
    TextDelta(String),
    /// The complete assistant text for one response.
    AssistantComplete(String),
    /// A `bash` call is starting.
    ToolCallStarted {
        call_id: String,
        command: String,
        /// Plain-language call description; empty when the model omitted it.
        description: String,
        timeout_secs: u64,
    },
    /// A `bash` call finished.
    ToolCallFinished {
        call_id: String,
        /// Result, including the exact text the model saw.
        outcome: BashOutcome,
    },
    Usage(Usage),
    /// Provider-reported token usage with its call purpose (e.g. an isolated
    /// context-compaction summarization call).
    UsageWithPurpose {
        usage: Usage,
        purpose: UsagePurpose,
    },
    /// A non-fatal error.
    Error(String),
    /// A non-fatal notice (turn cap, context stop, interrupt).
    Notice(String),
    /// The notice emitted after a successful compaction. Typed so consumers
    /// gate on the event kind instead of the notice text.
    CompactionNotice(String),
    /// The turn is over. Emitted exactly once per turn.
    Done,
}

/// A running (or finished) turn.
pub struct AgentHandle {
    pub events: mpsc::UnboundedReceiver<AgentEvent>,
    /// Cancels the provider stream and every `bash` child (Esc).
    pub cancel: CancellationToken,
    pub join: tokio::task::JoinHandle<()>,
}

/// A running (or finished) manual context compaction.
pub struct CompactionHandle {
    pub events: mpsc::UnboundedReceiver<AgentEvent>,
    pub cancel: CancellationToken,
    pub join: tokio::task::JoinHandle<crate::working_context::CompactionOutcome>,
}

/// One agent's loop state.
#[derive(Clone)]
pub struct AgentRuntime {
    core: RuntimeCore,
}

impl AgentRuntime {
    /// Creates a runtime with its stable system prompt. The agent is idle until
    /// [`spawn_turn`](Self::spawn_turn).
    pub fn new(params: AgentParams, system_prompt: impl Into<String>) -> Self {
        Self {
            core: RuntimeCore::new(params, system_prompt),
        }
    }

    /// Replaces the system prompt used by the next provider call.
    ///
    /// Used only for explicit workspace/sandbox/settings changes; turns and
    /// skill-catalog rescans never rewrite the stable system prompt.
    pub fn set_system_prompt(&self, prompt: impl Into<String>) {
        self.core.set_system_prompt(prompt.into());
    }

    pub fn system_prompt(&self) -> String {
        self.core.system_prompt()
    }

    /// Records the latest skills catalog without mutating history or the
    /// system prompt.
    ///
    /// Safe to call after an explicit refresh or while a turn is running: the runtime
    /// compares the new catalog with the last delivered one at the next turn
    /// boundary and appends one compact harness note only when they differ.
    pub fn set_skill_catalog(&self, catalog: impl Into<String>) {
        self.core.set_skill_catalog(catalog.into());
    }

    /// Records the latest MCP catalog without mutating history or the system
    /// prompt.
    ///
    /// Independent of the skills catalog: the next turn boundary appends one
    /// compact MCP harness note only if this differs from the last delivered
    /// catalog. An empty string normalizes to the explicit none-enabled note.
    pub fn set_mcp_catalog(&self, catalog: impl Into<String>) {
        self.core.set_mcp_catalog(catalog.into());
    }

    /// Injects an extra leading user message into the conversation history.
    ///
    /// Skill bodies use this: they are their own context message, never part of
    /// the system prompt. Call before [`spawn_turn`](Self::spawn_turn) so the
    /// message precedes the user's turn in the next provider request.
    pub fn inject_user_message(&self, content: impl Into<String>) {
        self.core.inject_user_message(content.into());
    }

    /// Like [`Self::inject_user_message`], but records the message in
    /// harness-owned working-context bookkeeping as an active skill or
    /// capability contract so compaction preserves it verbatim.
    pub fn inject_contract_message(&self, content: impl Into<String>) {
        self.core.inject_contract_message(content.into());
    }

    /// Starts one user turn.
    ///
    /// Returns an error if a turn is already running; the UI must not start a
    /// second concurrent turn.
    pub fn spawn_turn(&self, prompt: String) -> anyhow::Result<AgentHandle> {
        self.spawn_turn_with_attachments(prompt, Vec::new())
    }

    /// Starts one user turn carrying image parts.
    ///
    /// The multimodal user message is stored in history as-is, so every later
    /// provider call in the turn sees the same images. Returns an error if a
    /// turn is already running.
    pub fn spawn_turn_with_attachments(
        &self,
        prompt: String,
        attachments: Vec<crate::provider::ImagePart>,
    ) -> anyhow::Result<AgentHandle> {
        self.core.spawn_turn(prompt, attachments)
    }

    /// Starts a manual context-maintenance pass (trim then compaction).
    ///
    /// Runs below the smart-zone trigger and bypasses backoff, uses the same
    /// guarded working-context path as automatic maintenance, and returns an
    /// error while a turn or another compaction is already running.
    pub fn spawn_compaction(&self) -> anyhow::Result<CompactionHandle> {
        self.core.spawn_compaction()
    }

    /// Swaps the sandbox and system prompt used by subsequent turns.
    ///
    /// Settings changes that alter the writable-path set or its model-facing
    /// description call this on every live runtime so the next turn sees the
    /// new environment without resetting history or the session.
    pub fn update_session(&mut self, sandbox: Arc<Sandbox>, system_prompt: String) {
        self.core.update_session(sandbox, system_prompt);
    }

    pub fn history(&self) -> Vec<ChatMessage> {
        self.core.history()
    }

    #[cfg(test)]
    pub(crate) fn expire_maintenance_cooldown(&self) {
        self.core.expire_maintenance_cooldown();
    }

    /// The session this runtime records into (its own for a subagent tab).
    pub fn session(&self) -> Session {
        self.core.session()
    }

    pub fn turns_used(&self) -> u32 {
        self.core.turns_used()
    }

    pub fn is_busy(&self) -> bool {
        self.core.is_busy()
    }
}

#[cfg(test)]
async fn drain(handle: &mut AgentHandle) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    while let Some(event) = handle.events.recv().await {
        let done = matches!(event, AgentEvent::Done);
        events.push(event);
        if done {
            break;
        }
    }
    events
}

#[cfg(test)]
mod tests;
