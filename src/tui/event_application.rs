//! Tab-level application of agent events: every rule that turns one event
//! into registry mutations plus the effects the shell must execute.
//!
//! The interface is event in, effects out. [`apply_event`] and
//! [`apply_job_state`] are the only places where the session mutation,
//! compaction-reply bookkeeping, closing-tab removal, queued dispatch, and
//! auto-close evaluation are ordered; the shell executes the returned
//! [`EventEffects`] and never re-derives the order from event shapes.
//!
//! The ordering rules that used to live only in code sequence are part of
//! the contract:
//!
//! - Late events for a removed tab are ignored: both entry points return
//!   `None`.
//! - A tab marked closing is removed as soon as its turn or compaction
//!   settles, and that removal skips the completion path: the drained queued
//!   follow-up is dropped by the registry instead of being dispatched, and
//!   auto-close is not consulted.
//! - The runtime's live turn counter outranks the event-reported count, and
//!   compaction notices/errors are recorded before `Done` settles the reply.

use std::time::{Duration, Instant};

use crate::agent::{AgentEvent, AgentRuntime};
use crate::subagent::JobState;
use crate::tui::tab_session::TabEventStatus;
use crate::tui::tabs::{RemovedTab, TabRegistry};
use crate::tui::TabId;

/// The auto-close disposition of one applied event or job state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClosePolicy {
    /// Nothing to close: the evaluation was precluded or inapplicable.
    #[default]
    None,
    /// A settled transition finished the job; apply the live policy.
    AutoClose,
}

/// Everything the shell must execute for one applied agent event or job
/// state. Pure registry mutations (compact-reply bookkeeping, closing-tab
/// removal, queued dispatch, deferral marking) have already run inside the
/// entry points; only view-local and out-of-band work comes back here.
#[derive(Default)]
pub struct EventEffects {
    /// Footer status for an active tab, with its display duration.
    pub status: Option<(String, Duration)>,
    /// Assistant block whose local markdown images still need attaching.
    pub attach_images: Option<(usize, String)>,
    /// Esc interrupted the running turn; raise the chrome flag.
    pub interrupted: bool,
    /// Follow the transcript tail (the entry point already gated on the tab
    /// being active and tail-following being on).
    pub scroll: bool,
    /// A tab was removed by this application, with its toast disposition
    /// already baked in; run its view-local bookkeeping.
    pub removed: Option<RemovedTab>,
    /// Apply the live auto-close policy to this tab.
    pub close_policy: ClosePolicy,
    /// The manager's terminal job state for a finished subagent, for the
    /// toast and desktop-notification paths.
    pub finished: Option<FinishedJob>,
}

/// A subagent whose manager-side job reached a terminal state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedJob {
    pub name: String,
    pub failed: bool,
}

/// The shell view fact [`apply_event`] reads to gate its scroll effect:
/// whether the transcript view is pinned to the tail. Snapshotted by the
/// caller so the mutable registry and the view can be passed together.
#[derive(Debug, Clone, Copy)]
pub struct ViewFacts {
    /// Whether the transcript view is pinned to the tail.
    pub follow_tail: bool,
}

/// Applies one agent event for the tab with stable identity `id`.
///
/// Returns `None` when the tab is gone: late events are ignored. Otherwise
/// all tab-side rules run in order and the shell-side residue is returned as
/// effects.
pub fn apply_event(
    id: TabId,
    event: AgentEvent,
    tabs: &mut TabRegistry,
    view: ViewFacts,
    now: Instant,
) -> Option<EventEffects> {
    let tab = tabs.tab(id)?;
    let is_active = tabs.is_active(id);
    let runtime_turns = tab
        .transcript_snapshot()
        .runtime()
        .map(AgentRuntime::turns_used);
    let compact_notice = match &event {
        AgentEvent::CompactionNotice(message) => Some(message.clone()),
        _ => None,
    };
    let compact_error = match &event {
        AgentEvent::Error(message) => Some(message.clone()),
        _ => None,
    };
    let is_done = matches!(event, AgentEvent::Done);
    let outcome = tabs
        .tab_mut(id)
        .expect("tab existence was just checked")
        .session_mut()
        .apply_event(event, now, runtime_turns);
    tabs.note_compact_event(id, compact_notice, compact_error);
    if is_done {
        tabs.settle_compact_reply(id);
    }

    let mut effects = EventEffects::default();
    if outcome.turn_finished || outcome.compaction_finished {
        if let Some(mut removed) = tabs.remove_if_closing(id) {
            // The cancelled turn or compaction settled: removal preempts the
            // completion path so no queued follow-up dispatches and
            // auto-close is not consulted.
            removed.keep_toasts = false;
            effects.removed = Some(removed);
            return Some(effects);
        }
    }
    if is_active {
        if let Some(status) = outcome.status {
            effects.status = Some(footer_status(status));
        }
    }
    effects.attach_images = outcome
        .assistant
        .map(|assistant| (assistant.block_index, assistant.text));
    effects.interrupted = outcome.interrupted;
    if let Some(message) = outcome.queued {
        tabs.queue_dispatch(id, message);
    }
    effects.scroll = outcome.scroll && is_active && view.follow_tail;
    // A follow-up turn on an already-finished job is settled by its own
    // `Done`; the manager's one-shot `Finished` event is long gone.
    if outcome.turn_finished
        && tabs
            .tab(id)
            .is_some_and(|tab| tab.transcript_snapshot().job_finished())
    {
        effects.close_policy = ClosePolicy::AutoClose;
    }
    Some(effects)
}

/// Applies the subagent manager's one-shot `Finished` state for job `job_id`.
///
/// Returns `None` when the job routes to no live tab. A close requested while
/// the job was running wins over its finish marker and toast. Otherwise the
/// terminal state is latched on the session, the status and finish effects
/// are reported, and a terminal transition asks the shell to evaluate
/// auto-close.
pub fn apply_job_state(
    job_id: &str,
    state: JobState,
    tabs: &mut TabRegistry,
) -> Option<EventEffects> {
    let tab_id = tabs.job_tab(job_id)?;
    if let Some(mut removed) = tabs.remove_if_closing(tab_id) {
        // A close requested while this job was running wins over its finish
        // marker and toast.
        removed.keep_toasts = true;
        return Some(EventEffects {
            removed: Some(removed),
            ..EventEffects::default()
        });
    }
    let terminal = tabs.tab_mut(tab_id)?.session_mut().note_job_state(state);
    let name = tabs.tab(tab_id)?.transcript_snapshot().name.to_string();
    let mut effects = EventEffects::default();
    if tabs.is_active(tab_id) {
        effects.status = Some((
            format!("subagent {name} {}", state.as_str()),
            Duration::from_secs(3),
        ));
    }
    // Completion and failure raise a capped, clickable toast; a running
    // finish is not a terminal transition.
    effects.finished = match state {
        JobState::Done => Some(FinishedJob {
            name,
            failed: false,
        }),
        JobState::Failed => Some(FinishedJob { name, failed: true }),
        JobState::Running => None,
    };
    // The toast/notification paths run first; closing the tab now keeps its
    // completion toast alive for the fallback.
    if terminal {
        effects.close_policy = ClosePolicy::AutoClose;
    }
    Some(effects)
}

/// Maps a session event status to the shell's footer text and duration.
fn footer_status(status: TabEventStatus) -> (String, Duration) {
    match status {
        TabEventStatus::Info(text) => (text, Duration::from_secs(2)),
        TabEventStatus::Error(message) => {
            let first = message.lines().next().unwrap_or(&message);
            (format!("error: {first}"), Duration::from_secs(5))
        }
        TabEventStatus::Notice(message) => (message, Duration::from_secs(4)),
    }
}

#[cfg(test)]
mod tests;
