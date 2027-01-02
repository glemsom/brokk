//! Owned registry of live agent tabs.
//!
//! This module is the single owner of tab identity, active-tab selection,
//! subagent job and session routing, per-tab pending dispatches and compact
//! replies, and the close/removal lifecycle. Close requests decide between
//! cancelling a running tab into a deferred closing state and removing a
//! settled tab immediately; settle events remove closing tabs through
//! [`TabRegistry::remove_if_closing`]. Rendering reads tabs by index or
//! iteration; production mutations go through tab-scoped methods here so
//! callers cannot leave the active index, routing tables, or pending tab state
//! stale.

use std::collections::{HashMap, HashSet};
use std::ops::Index;
use std::slice;

use tokio::sync::oneshot;

use crate::config::AutoCloseMode;
use crate::subagent::SubagentTabInfo;
use crate::tui::tab_session::{QueuedMessage, TabStatus};
use crate::tui::{AgentTab, TabId};

/// The result of activating a tab position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Activated {
    pub id: TabId,
    pub index: usize,
    /// True when the active tab actually changed.
    pub switched: bool,
}

/// A tab removed by [`TabRegistry::remove`] or an auto-close outcome.
pub struct RemovedTab {
    pub tab: AgentTab,
    /// True when the removed tab was active, so the caller must reset the
    /// per-view state for the newly selected survivor.
    pub active_changed: bool,
    /// True when the removal came from auto-close, so the tab's completion
    /// toast stays available and falls back to main when clicked.
    pub keep_toasts: bool,
}

/// Eligibility disposition for the subagent auto-close policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoCloseDisposition {
    /// Main, running, or non-terminal tabs keep any existing deferral state.
    Inapplicable,
    /// Policy/queue state disqualifies the tab; clear any deferral.
    Disqualified,
    /// Eligible, but the tab is active: defer until the user switches away.
    Deferred,
    /// Eligible and inactive: remove the tab now.
    CloseNow,
}

/// The result of one registry-owned auto-close evaluation.
pub enum AutoCloseOutcome {
    /// Nothing observable changed (inapplicable, disqualified, already
    /// deferred, or already gone).
    None,
    /// The tab is eligible but active; its close waits for a tab switch.
    Deferred { name: String },
    /// The tab was removed now; completion toasts targeting it survive.
    Removed(Box<RemovedTab>),
}

/// The outcome of [`TabRegistry::request_close`].
pub enum CloseRequest {
    /// No tab has this identity.
    Unknown,
    /// The main tab is never closable.
    MainProtected,
    /// A close is already pending for this running tab.
    AlreadyClosing,
    /// A running tab was cancelled and marked closing; removal waits for its
    /// turn or compaction to settle.
    Cancelled { name: String, active: bool },
    /// A settled tab was removed immediately.
    Removed(Box<RemovedTab>),
}

struct PendingCompactReply {
    reply: oneshot::Sender<Result<String, String>>,
    notice: Option<String>,
    error: Option<String>,
}

pub struct TabRegistry {
    tabs: Vec<AgentTab>,
    active: usize,
    subagent_tabs: HashMap<String, TabId>,
    closing_tabs: HashSet<TabId>,
    auto_close_deferred: HashSet<TabId>,
    pending_dispatches: Vec<(TabId, QueuedMessage)>,
    compact_replies: HashMap<TabId, PendingCompactReply>,
}

impl TabRegistry {
    pub fn new(main: AgentTab) -> Self {
        Self {
            tabs: vec![main],
            active: 0,
            subagent_tabs: HashMap::new(),
            closing_tabs: HashSet::new(),
            auto_close_deferred: HashSet::new(),
            pending_dispatches: Vec::new(),
            compact_replies: HashMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    pub fn active_id(&self) -> Option<TabId> {
        self.id_at(self.active)
    }

    pub fn active(&self) -> &AgentTab {
        &self.tabs[self.active.min(self.tabs.len() - 1)]
    }

    pub fn active_mut(&mut self) -> &mut AgentTab {
        let index = self.active.min(self.tabs.len() - 1);
        &mut self.tabs[index]
    }

    pub fn last(&self) -> Option<&AgentTab> {
        self.tabs.last()
    }

    pub fn is_active(&self, id: TabId) -> bool {
        self.active_id() == Some(id)
    }

    pub fn index_of(&self, id: TabId) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.id == id)
    }

    pub fn id_at(&self, index: usize) -> Option<TabId> {
        self.tabs.get(index).map(|tab| tab.id)
    }

    pub fn get(&self, index: usize) -> Option<&AgentTab> {
        self.tabs.get(index)
    }

    pub fn main_mut(&mut self) -> Option<&mut AgentTab> {
        self.tabs.iter_mut().find(|tab| tab.is_main())
    }

    pub fn tab(&self, id: TabId) -> Option<&AgentTab> {
        self.tabs.iter().find(|tab| tab.id == id)
    }

    pub fn tab_mut(&mut self, id: TabId) -> Option<&mut AgentTab> {
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }

    /// Display label for the tab owning `session_id`, or a closed-session
    /// fallback for approvals whose tab has already been removed.
    pub fn session_label(&self, session_id: &str) -> String {
        self.tab_for_session(session_id)
            .and_then(|id| self.tab(id))
            .map(|tab| tab.transcript_snapshot().name.to_string())
            .unwrap_or_else(|| "closed session".to_string())
    }

    pub fn tab_for_session(&self, session_id: &str) -> Option<TabId> {
        self.tabs
            .iter()
            .find(|tab| {
                let snapshot = tab.transcript_snapshot();
                !snapshot.telemetry().session_id.is_empty()
                    && snapshot.telemetry().session_id == session_id
            })
            .map(|tab| tab.id)
    }

    pub fn tab_for_session_mut(&mut self, session_id: &str) -> Option<&mut AgentTab> {
        let index = self.tabs.iter().position(|tab| {
            let snapshot = tab.transcript_snapshot();
            !snapshot.telemetry().session_id.is_empty()
                && snapshot.telemetry().session_id == session_id
        })?;
        self.tabs.get_mut(index)
    }

    pub fn iter(&self) -> slice::Iter<'_, AgentTab> {
        self.tabs.iter()
    }

    pub fn as_slice(&self) -> &[AgentTab] {
        &self.tabs
    }

    pub fn clear_auto_close_deferrals(&mut self) {
        self.auto_close_deferred.clear();
    }

    pub fn clear_auto_close_deferral(&mut self, id: TabId) {
        self.auto_close_deferred.remove(&id);
    }

    pub fn is_auto_close_deferred(&self, id: TabId) -> bool {
        self.auto_close_deferred.contains(&id)
    }

    fn auto_close_disposition(&self, id: TabId, mode: AutoCloseMode) -> AutoCloseDisposition {
        let Some(tab) = self.tab(id) else {
            return AutoCloseDisposition::Inapplicable;
        };
        let snapshot = tab.transcript_snapshot();
        if mode == AutoCloseMode::Off {
            return AutoCloseDisposition::Disqualified;
        }
        if snapshot.is_main() || snapshot.is_running() {
            return AutoCloseDisposition::Inapplicable;
        }
        if !matches!(snapshot.status, TabStatus::Done | TabStatus::Failed) {
            return AutoCloseDisposition::Inapplicable;
        }
        if snapshot.has_queued_messages() || snapshot.has_pending_dispatch() {
            return AutoCloseDisposition::Disqualified;
        }
        let successful = snapshot.status == TabStatus::Done && !snapshot.is_interrupted();
        if !mode.should_close(successful) {
            return AutoCloseDisposition::Disqualified;
        }
        if self.is_active(id) {
            AutoCloseDisposition::Deferred
        } else {
            AutoCloseDisposition::CloseNow
        }
    }

    /// Evaluates the live auto-close policy for one settled tab.
    ///
    /// An active eligible tab is deferred until the user switches away, while
    /// an inactive eligible tab is removed immediately with its completion
    /// toast preserved. A disqualified tab clears any earlier deferral; an
    /// inapplicable tab leaves deferral state untouched.
    pub fn consider_auto_close(&mut self, id: TabId, mode: AutoCloseMode) -> AutoCloseOutcome {
        match self.auto_close_disposition(id, mode) {
            AutoCloseDisposition::Inapplicable => AutoCloseOutcome::None,
            AutoCloseDisposition::Disqualified => {
                self.auto_close_deferred.remove(&id);
                AutoCloseOutcome::None
            }
            AutoCloseDisposition::Deferred => {
                let Some(name) = self
                    .tab(id)
                    .map(|tab| tab.transcript_snapshot().name.to_string())
                else {
                    return AutoCloseOutcome::None;
                };
                if self.auto_close_deferred.insert(id) {
                    AutoCloseOutcome::Deferred { name }
                } else {
                    AutoCloseOutcome::None
                }
            }
            AutoCloseDisposition::CloseNow => {
                self.auto_close_deferred.remove(&id);
                match self.remove(id) {
                    Some(mut removed) => {
                        removed.keep_toasts = true;
                        AutoCloseOutcome::Removed(Box::new(removed))
                    }
                    None => AutoCloseOutcome::None,
                }
            }
        }
    }

    /// Closes deferred tabs once the user has activated another tab. The live
    /// policy is re-checked per tab so turning auto-close off cancels pending
    /// closes by clearing their deferrals.
    pub fn close_deferred_auto_closes(
        &mut self,
        newly_active: TabId,
        mode: AutoCloseMode,
    ) -> Vec<AutoCloseOutcome> {
        let deferred: Vec<TabId> = self
            .tabs
            .iter()
            .filter(|tab| tab.id != newly_active && self.auto_close_deferred.contains(&tab.id))
            .map(|tab| tab.id)
            .collect();
        let mut outcomes = Vec::new();
        for id in deferred {
            match self.consider_auto_close(id, mode) {
                AutoCloseOutcome::None => {}
                outcome => outcomes.push(outcome),
            }
        }
        outcomes
    }

    /// Requests closing every settled subagent tab, leaving main and running
    /// tabs alone. The caller applies each close request through the same
    /// path as a manual close so cancellation and removal stay consistent.
    pub fn close_finished_subagent_tabs(&mut self) -> Vec<(TabId, CloseRequest)> {
        let ids: Vec<TabId> = self
            .tabs
            .iter()
            .filter(|tab| {
                let snapshot = tab.transcript_snapshot();
                snapshot.is_subagent() && !snapshot.is_running()
            })
            .map(|tab| tab.id)
            .collect();
        ids.into_iter()
            .map(|id| (id, self.request_close(id)))
            .collect()
    }

    /// Marks the target session dispatch-pending (when its tab still exists)
    /// and records the due message by stable tab identity.
    pub fn queue_dispatch(&mut self, id: TabId, message: QueuedMessage) {
        if let Some(tab) = self.tab_mut(id) {
            tab.set_dispatch_pending(true);
        }
        self.pending_dispatches.push((id, message));
    }

    /// Drains due queued messages and clears the pending marker on every
    /// surviving target tab.
    pub fn take_pending_dispatches(&mut self) -> Vec<(TabId, QueuedMessage)> {
        let pending = std::mem::take(&mut self.pending_dispatches);
        for (id, _) in &pending {
            if let Some(tab) = self.tab_mut(*id) {
                tab.set_dispatch_pending(false);
            }
        }
        pending
    }

    pub fn pending_dispatches(&self) -> &[(TabId, QueuedMessage)] {
        &self.pending_dispatches
    }

    pub fn register_compact_reply(
        &mut self,
        id: TabId,
        reply: oneshot::Sender<Result<String, String>>,
    ) {
        self.compact_replies.insert(
            id,
            PendingCompactReply {
                reply,
                notice: None,
                error: None,
            },
        );
    }

    pub(crate) fn note_compact_event(
        &mut self,
        id: TabId,
        notice: Option<String>,
        error: Option<String>,
    ) {
        if let Some(pending) = self.compact_replies.get_mut(&id) {
            if let Some(notice) = notice {
                pending.notice = Some(notice);
            }
            if let Some(error) = error {
                pending.error = Some(error);
            }
        }
    }

    /// Settles the tab's pending compact reply: the recorded error wins,
    /// else the compaction notice text, else a generic success. Callers must
    /// record the notice/error events first (see
    /// [`crate::tui::event_application`]).
    pub(crate) fn settle_compact_reply(&mut self, id: TabId) {
        if let Some(pending) = self.compact_replies.remove(&id) {
            let result = match pending.error {
                Some(error) => Err(error),
                None => Ok(pending
                    .notice
                    .unwrap_or_else(|| "context compacted".to_string())),
            };
            let _ = pending.reply.send(result);
        }
    }

    fn insert(&mut self, tab: AgentTab) -> TabId {
        let id = tab.id;
        self.tabs.push(tab);
        id
    }

    /// Appends a tab and returns its stable identity.
    #[cfg(test)]
    pub(crate) fn push(&mut self, tab: AgentTab) -> TabId {
        self.insert(tab)
    }

    /// Adds a subagent tab and registers its job id for event routing.
    /// Returns `(tab_id, job_id)`.
    pub fn push_subagent(&mut self, info: SubagentTabInfo) -> (TabId, String) {
        let job_id = info.id.clone();
        let tab = AgentTab::from_subagent(info);
        let id = self.insert(tab);
        self.register_job(job_id.clone(), id);
        (id, job_id)
    }

    fn register_job(&mut self, job_id: impl Into<String>, tab_id: TabId) {
        self.subagent_tabs.insert(job_id.into(), tab_id);
    }

    pub fn job_tab(&self, job_id: &str) -> Option<TabId> {
        self.subagent_tabs.get(job_id).copied()
    }

    /// Selects a tab by position. Returns `None` when the position is out of
    /// range, leaving the active tab unchanged.
    pub fn activate_index(&mut self, index: usize) -> Option<Activated> {
        if index >= self.tabs.len() {
            return None;
        }
        let switched = index != self.active;
        self.active = index;
        Some(Activated {
            id: self.tabs[index].id,
            index,
            switched,
        })
    }

    /// Selects a tab by identity; missing ids are ignored.
    pub fn activate_id(&mut self, id: TabId) -> Option<Activated> {
        let index = self.index_of(id)?;
        self.activate_index(index)
    }

    pub fn is_closing(&self, id: TabId) -> bool {
        self.closing_tabs.contains(&id)
    }

    pub fn has_closing(&self) -> bool {
        !self.closing_tabs.is_empty()
    }

    /// Requests closing a tab by identity.
    ///
    /// A running tab is cancelled and marked closing; its removal waits for the
    /// turn or compaction to settle. A settled tab is removed immediately. The
    /// main tab is never closable.
    pub fn request_close(&mut self, id: TabId) -> CloseRequest {
        let Some(index) = self.index_of(id) else {
            return CloseRequest::Unknown;
        };
        if self.tabs[index].is_main() {
            return CloseRequest::MainProtected;
        }
        if self.closing_tabs.contains(&id) {
            return CloseRequest::AlreadyClosing;
        }
        let active = index == self.active;
        let name = self.tabs[index].transcript_snapshot().name.to_string();
        if self.tabs[index].cancel_for_close() {
            self.closing_tabs.insert(id);
            self.pending_dispatches.retain(|(target, _)| *target != id);
            return CloseRequest::Cancelled { name, active };
        }
        match self.remove(id) {
            Some(removed) => CloseRequest::Removed(Box::new(removed)),
            None => CloseRequest::Unknown,
        }
    }

    /// Removes a tab if a close request marked it closing. Returns `None` when
    /// the tab is not closing or no longer exists.
    pub fn remove_if_closing(&mut self, id: TabId) -> Option<RemovedTab> {
        if !self.closing_tabs.contains(&id) {
            return None;
        }
        self.remove(id)
    }

    /// Removes a non-main tab by identity, keeping the active position on a
    /// survivor and preferring the left neighbour when the active tab goes.
    /// The main tab and the last tab are never removed.
    pub fn remove(&mut self, id: TabId) -> Option<RemovedTab> {
        let index = self.index_of(id)?;
        if self.tabs[index].is_main() || self.tabs.len() <= 1 {
            return None;
        }
        let active_id = self.active_id();
        let was_active = index == self.active;
        let tab = self.tabs.remove(index);
        self.subagent_tabs.retain(|_, tab_id| *tab_id != id);
        self.closing_tabs.remove(&id);
        self.auto_close_deferred.remove(&id);
        self.pending_dispatches.retain(|(target, _)| *target != id);
        if let Some(pending) = self.compact_replies.remove(&id) {
            let _ = pending.reply.send(Err(
                "agent tab closed before compaction finished".to_string()
            ));
        }

        let active_changed = if was_active {
            self.active = index
                .saturating_sub(1)
                .min(self.tabs.len().saturating_sub(1));
            true
        } else {
            self.active = active_id
                .and_then(|active| self.index_of(active))
                .unwrap_or(0);
            false
        };
        Some(RemovedTab {
            tab,
            active_changed,
            keep_toasts: false,
        })
    }
}

impl Index<usize> for TabRegistry {
    type Output = AgentTab;

    fn index(&self, index: usize) -> &Self::Output {
        &self.tabs[index]
    }
}

// Production mutates tabs through the tab-scoped lifecycle methods above; this
// impl exists only so existing test fixtures can reach a test tab by index.
#[cfg(test)]
impl std::ops::IndexMut<usize> for TabRegistry {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        &mut self.tabs[index]
    }
}

impl<'a> IntoIterator for &'a TabRegistry {
    type Item = &'a AgentTab;
    type IntoIter = slice::Iter<'a, AgentTab>;

    fn into_iter(self) -> Self::IntoIter {
        self.tabs.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentParams, AgentRuntime, ProviderFactory};
    use crate::config::Config;
    use crate::sandbox::{Posture, Sandbox};
    use crate::session::Session;
    use std::path::Path;
    use std::sync::{Arc, RwLock};
    use std::time::Instant;
    use tokio_util::sync::CancellationToken;

    fn main() -> AgentTab {
        AgentTab::main(Path::new("."), "unsafe")
    }

    fn sub(name: &str) -> AgentTab {
        AgentTab::new(name, "subagent")
    }

    fn subagent_info(job_id: &str) -> SubagentTabInfo {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let session = Session::create_in(&root.path().join("session")).unwrap();
        let config = Config::default();
        let sandbox = Arc::new(
            Sandbox::with_brokk_exe(
                &config,
                &workspace,
                session.layout(),
                Posture::Unsafe,
                &std::env::current_exe().unwrap(),
            )
            .unwrap(),
        );
        let provider_factory: ProviderFactory =
            Arc::new(|_, _| Err(anyhow::anyhow!("no provider in tabs tests")));
        let runtime = AgentRuntime::new(
            AgentParams {
                provider_factory,
                sandbox,
                session: session.clone(),
                config: Arc::new(RwLock::new(config)),
                initial_context: String::new(),
                skills_catalog: String::new(),
                mcp_catalog: String::new(),
            },
            "You are Brokk.",
        );
        SubagentTabInfo {
            id: job_id.to_string(),
            name: "worker".to_string(),
            role: "subagent".to_string(),
            prompt: "do the work".to_string(),
            runtime,
            cancel: CancellationToken::new(),
            session_id: session.id().to_string(),
            session_dir: session.dir().to_path_buf(),
            model: "worker-model".to_string(),
            context_window: 64_000,
            turn_cap: 12,
        }
    }

    #[test]
    fn activation_ignores_out_of_range_and_tracks_switches() {
        let mut tabs = TabRegistry::new(main());
        let first = tabs.push(sub("one"));
        assert_eq!(tabs.activate_index(5), None);
        assert_eq!(tabs.active_index(), 0);

        let activated = tabs.activate_id(first).unwrap();
        assert!(activated.switched);
        assert_eq!(activated.index, 1);
        assert_eq!(tabs.active_id(), Some(first));

        let again = tabs.activate_index(1).unwrap();
        assert!(!again.switched);
    }

    #[test]
    fn removing_the_active_tab_prefers_the_left_neighbour() {
        let mut tabs = TabRegistry::new(main());
        let one = tabs.push(sub("one"));
        let two = tabs.push(sub("two"));
        tabs.activate_id(two);

        let removed = tabs.remove(two).unwrap();
        assert!(removed.active_changed);
        assert_eq!(removed.tab.id, two);
        assert_eq!(tabs.active_id(), Some(one));
        assert_eq!(tabs.len(), 2);
    }

    #[test]
    fn removing_an_inactive_tab_keeps_the_active_identity() {
        let mut tabs = TabRegistry::new(main());
        let one = tabs.push(sub("one"));
        let two = tabs.push(sub("two"));
        tabs.activate_id(two);

        let removed = tabs.remove(one).unwrap();
        assert!(!removed.active_changed);
        assert_eq!(tabs.active_id(), Some(two));
        assert_eq!(tabs.active_index(), 1);
    }

    #[test]
    fn main_and_last_tab_are_never_removed() {
        let mut tabs = TabRegistry::new(main());
        assert!(tabs.remove(tabs.active_id().unwrap()).is_none());
        assert_eq!(tabs.len(), 1);
    }

    #[test]
    fn request_close_rejects_unknown_and_main_tabs() {
        let mut tabs = TabRegistry::new(main());
        let main_id = tabs.active_id().unwrap();
        assert!(matches!(
            tabs.request_close(main_id),
            CloseRequest::MainProtected
        ));
        let ghost = AgentTab::new("ghost", "subagent").id;
        assert!(matches!(tabs.request_close(ghost), CloseRequest::Unknown));
        assert_eq!(tabs.len(), 1);
        assert!(!tabs.has_closing());
    }

    #[test]
    fn request_close_cancels_running_tab_and_defers_removal() {
        let mut tabs = TabRegistry::new(main());
        let mut tab = sub("worker");
        let cancel = CancellationToken::new();
        tab.session_mut().admit_turn(cancel.clone(), Instant::now());
        let id = tabs.push(tab);
        assert!(tabs.activate_id(id).unwrap().switched);

        match tabs.request_close(id) {
            CloseRequest::Cancelled { name, active } => {
                assert_eq!(name, "worker");
                assert!(active);
            }
            _ => panic!("expected a deferred close for a running tab"),
        }
        assert!(cancel.is_cancelled());
        assert!(tabs.is_closing(id));
        assert!(tabs.has_closing());
        assert!(tabs.tab(id).is_some());

        assert!(matches!(
            tabs.request_close(id),
            CloseRequest::AlreadyClosing
        ));
        assert_eq!(tabs.len(), 2);
    }

    #[test]
    fn request_close_removes_settled_tab_immediately() {
        let mut tabs = TabRegistry::new(main());
        let one = tabs.push(sub("one"));
        let two = tabs.push(sub("two"));
        tabs.activate_id(two);

        match tabs.request_close(two) {
            CloseRequest::Removed(removed) => {
                assert!(removed.active_changed);
                assert_eq!(removed.tab.id, two);
            }
            _ => panic!("expected immediate removal for a settled tab"),
        }
        assert_eq!(tabs.active_id(), Some(one));
        assert_eq!(tabs.len(), 2);

        let three = tabs.push(sub("three"));
        match tabs.request_close(three) {
            CloseRequest::Removed(removed) => assert!(!removed.active_changed),
            _ => panic!("expected immediate removal for a settled tab"),
        }
        assert_eq!(tabs.active_id(), Some(one));
        assert!(!tabs.has_closing());
    }

    #[test]
    fn remove_if_closing_removes_only_closing_tabs_and_clears_marks() {
        let mut tabs = TabRegistry::new(main());
        let open = tabs.push(sub("open"));
        assert!(tabs.remove_if_closing(open).is_none());
        assert!(tabs.tab(open).is_some());

        let mut running = sub("running");
        running
            .session_mut()
            .admit_turn(CancellationToken::new(), Instant::now());
        let closing = tabs.push(running);
        assert!(matches!(
            tabs.request_close(closing),
            CloseRequest::Cancelled { .. }
        ));
        assert!(tabs.is_closing(closing));

        let removed = tabs
            .remove_if_closing(closing)
            .expect("closing tab is removed");
        assert_eq!(removed.tab.id, closing);
        assert!(!tabs.is_closing(closing));
        assert!(!tabs.has_closing());
        assert!(tabs.remove_if_closing(closing).is_none());
    }

    #[test]
    fn push_subagent_registers_job_routing_and_removal_drops_it() {
        let mut tabs = TabRegistry::new(main());
        let (id, job_id) = tabs.push_subagent(subagent_info("job-1"));
        assert_eq!(job_id, "job-1");
        assert_eq!(tabs.job_tab("job-1"), Some(id));
        assert_eq!(
            tabs.tab(id).unwrap().transcript_snapshot().job_id(),
            Some("job-1")
        );

        assert!(matches!(
            tabs.request_close(id),
            CloseRequest::Cancelled { .. }
        ));
        assert_eq!(tabs.job_tab("job-1"), Some(id));
        tabs.remove_if_closing(id).expect("closing tab is removed");
        assert_eq!(tabs.job_tab("job-1"), None);
    }

    #[test]
    fn job_routing_drops_removed_tabs() {
        let mut tabs = TabRegistry::new(main());
        let one = tabs.push(sub("one"));
        tabs.register_job("job-1", one);
        assert_eq!(tabs.job_tab("job-1"), Some(one));
        tabs.remove(one);
        assert_eq!(tabs.job_tab("job-1"), None);
    }
    #[test]
    fn session_routing_matches_only_non_empty_session_ids() {
        let mut tabs = TabRegistry::new(main());
        let one = tabs.push(sub("one"));
        let two = tabs.push(sub("two"));
        tabs.tab_mut(one)
            .unwrap()
            .session_mut()
            .set_session_id("session-a".to_string());
        tabs.tab_mut(two)
            .unwrap()
            .session_mut()
            .set_session_id("session-b".to_string());

        assert_eq!(tabs.tab_for_session("session-a"), Some(one));
        assert_eq!(tabs.tab_for_session("session-b"), Some(two));
        assert_eq!(tabs.tab_for_session(""), None);
        assert_eq!(tabs.tab_for_session("missing"), None);
        assert_eq!(tabs.session_label("session-a"), "one");
        assert_eq!(tabs.session_label("missing"), "closed session");

        tabs.tab_for_session_mut("session-b")
            .unwrap()
            .session_mut()
            .note_skill("alpha", "user");
        let skills = tabs
            .tab(two)
            .unwrap()
            .transcript_snapshot()
            .telemetry()
            .skills
            .clone();
        assert_eq!(skills, vec![("alpha".to_string(), 'U')]);
        assert!(tabs
            .tab(one)
            .unwrap()
            .transcript_snapshot()
            .telemetry()
            .skills
            .is_empty());
        assert!(tabs.tab_for_session_mut("missing").is_none());
    }

    #[test]
    fn queue_dispatch_marks_pending_and_take_clears_it() {
        let mut tabs = TabRegistry::new(main());
        let id = tabs.push(sub("one"));
        tabs.queue_dispatch(id, QueuedMessage::text("due message"));

        assert!(tabs
            .tab(id)
            .unwrap()
            .transcript_snapshot()
            .has_pending_dispatch());
        assert_eq!(tabs.pending_dispatches().len(), 1);
        assert_eq!(tabs.pending_dispatches()[0].0, id);
        assert_eq!(tabs.pending_dispatches()[0].1.text, "due message");

        let drained = tabs.take_pending_dispatches();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0, id);
        assert_eq!(drained[0].1.text, "due message");
        assert!(!tabs
            .tab(id)
            .unwrap()
            .transcript_snapshot()
            .has_pending_dispatch());
        assert!(tabs.pending_dispatches().is_empty());
        assert!(tabs.take_pending_dispatches().is_empty());
    }

    #[test]
    fn remove_drops_pending_dispatches_and_fails_compact_reply() {
        let mut tabs = TabRegistry::new(main());
        let one = tabs.push(sub("one"));
        let two = tabs.push(sub("two"));
        tabs.queue_dispatch(one, QueuedMessage::text("one pending"));
        tabs.queue_dispatch(two, QueuedMessage::text("two pending"));
        let (reply_tx, mut reply_rx) = oneshot::channel();
        tabs.register_compact_reply(one, reply_tx);

        tabs.remove(one).expect("non-main tab is removed");

        let remaining: Vec<_> = tabs
            .pending_dispatches()
            .iter()
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(remaining, vec![two]);
        let error = reply_rx
            .try_recv()
            .expect("reply sent on removal")
            .unwrap_err();
        assert_eq!(error, "agent tab closed before compaction finished");
    }

    #[test]
    fn remove_if_closing_drops_pending_dispatches_and_fails_compact_reply() {
        let mut tabs = TabRegistry::new(main());
        let mut running = sub("running");
        running
            .session_mut()
            .admit_turn(CancellationToken::new(), Instant::now());
        let id = tabs.push(running);
        assert!(matches!(
            tabs.request_close(id),
            CloseRequest::Cancelled { .. }
        ));
        tabs.queue_dispatch(id, QueuedMessage::text("late pending"));
        let (reply_tx, mut reply_rx) = oneshot::channel();
        tabs.register_compact_reply(id, reply_tx);

        let removed = tabs.remove_if_closing(id).expect("closing tab is removed");

        assert_eq!(removed.tab.id, id);
        assert!(tabs.pending_dispatches().is_empty());
        let error = reply_rx
            .try_recv()
            .expect("reply sent on removal")
            .unwrap_err();
        assert_eq!(error, "agent tab closed before compaction finished");
    }

    #[test]
    fn request_close_cancelled_drops_pending_dispatches_but_keeps_routing() {
        let mut tabs = TabRegistry::new(main());
        let mut running = sub("worker");
        let cancel = CancellationToken::new();
        running
            .session_mut()
            .admit_turn(cancel.clone(), Instant::now());
        let id = tabs.push(running);
        tabs.register_job("job-1", id);
        tabs.queue_dispatch(id, QueuedMessage::text("cancel me"));

        assert!(matches!(
            tabs.request_close(id),
            CloseRequest::Cancelled { .. }
        ));

        assert!(cancel.is_cancelled());
        assert!(tabs.tab(id).is_some());
        assert_eq!(tabs.job_tab("job-1"), Some(id));
        assert!(tabs.pending_dispatches().is_empty());
    }

    fn done_sub(name: &str) -> AgentTab {
        let mut tab = sub(name);
        tab.session_mut().set_status(TabStatus::Done);
        tab
    }

    fn failed_sub(name: &str) -> AgentTab {
        let mut tab = sub(name);
        tab.session_mut().record_error("boom");
        tab
    }

    #[test]
    fn auto_close_disposition_covers_main_running_terminal_queue_and_interruption() {
        let mut tabs = TabRegistry::new(main());
        let main_id = tabs.active_id().unwrap();
        tabs.tab_mut(main_id)
            .unwrap()
            .session_mut()
            .set_status(TabStatus::Done);
        assert!(matches!(
            tabs.consider_auto_close(main_id, AutoCloseMode::All),
            AutoCloseOutcome::None
        ));
        assert!(tabs.tab(main_id).is_some());

        let mut running = sub("running");
        let cancel = CancellationToken::new();
        running
            .session_mut()
            .admit_turn(cancel.clone(), Instant::now());
        let running_id = tabs.push(running);
        assert!(matches!(
            tabs.consider_auto_close(running_id, AutoCloseMode::All),
            AutoCloseOutcome::None
        ));
        assert!(tabs.tab(running_id).is_some());
        assert!(!cancel.is_cancelled());

        let done_id = tabs.push(done_sub("done"));
        match tabs.consider_auto_close(done_id, AutoCloseMode::All) {
            AutoCloseOutcome::Removed(removed) => {
                assert!(removed.keep_toasts);
                assert_eq!(removed.tab.id, done_id);
            }
            _ => panic!("expected inactive done tab to close immediately"),
        }
        assert!(tabs.tab(done_id).is_none());

        let pending_id = tabs.push(done_sub("pending"));
        tabs.queue_dispatch(pending_id, QueuedMessage::text("queued dispatch"));
        assert!(matches!(
            tabs.consider_auto_close(pending_id, AutoCloseMode::All),
            AutoCloseOutcome::None
        ));
        assert!(tabs.tab(pending_id).is_some());

        let queued_id = tabs.push(done_sub("queued"));
        tabs.tab_mut(queued_id)
            .unwrap()
            .session_mut()
            .queue_message(QueuedMessage::text("follow up"));
        assert!(matches!(
            tabs.consider_auto_close(queued_id, AutoCloseMode::All),
            AutoCloseOutcome::None
        ));
        assert!(tabs.tab(queued_id).is_some());

        let failed_id = tabs.push(failed_sub("failed"));
        assert!(matches!(
            tabs.consider_auto_close(failed_id, AutoCloseMode::Successful),
            AutoCloseOutcome::None
        ));
        assert!(tabs.tab(failed_id).is_some());
        match tabs.consider_auto_close(failed_id, AutoCloseMode::All) {
            AutoCloseOutcome::Removed(removed) => assert_eq!(removed.tab.id, failed_id),
            _ => panic!("expected inactive failed tab to close under All"),
        }

        let mut interrupted = sub("interrupted");
        interrupted
            .session_mut()
            .admit_turn(CancellationToken::new(), Instant::now());
        assert!(interrupted.session_mut().interrupt_turn());
        interrupted
            .session_mut()
            .apply_event(crate::agent::AgentEvent::Done, Instant::now(), None);
        let interrupted_id = tabs.push(interrupted);
        assert!(matches!(
            tabs.consider_auto_close(interrupted_id, AutoCloseMode::Successful),
            AutoCloseOutcome::None
        ));
        assert!(tabs.tab(interrupted_id).is_some());
        match tabs.consider_auto_close(interrupted_id, AutoCloseMode::All) {
            AutoCloseOutcome::Removed(removed) => assert_eq!(removed.tab.id, interrupted_id),
            _ => panic!("expected interrupted tab to close under All"),
        }
    }

    #[test]
    fn auto_close_off_disqualifies_and_clears_deferrals() {
        let mut tabs = TabRegistry::new(main());
        let id = tabs.push(done_sub("worker"));
        assert!(matches!(
            tabs.consider_auto_close(id, AutoCloseMode::Off),
            AutoCloseOutcome::None
        ));
        assert!(tabs.tab(id).is_some());

        assert!(tabs.activate_id(id).unwrap().switched);
        match tabs.consider_auto_close(id, AutoCloseMode::All) {
            AutoCloseOutcome::Deferred { name } => assert_eq!(name, "worker"),
            _ => panic!("expected active eligible tab to defer"),
        }
        assert!(tabs.is_auto_close_deferred(id));
        assert!(matches!(
            tabs.consider_auto_close(id, AutoCloseMode::Off),
            AutoCloseOutcome::None
        ));
        assert!(!tabs.is_auto_close_deferred(id));
        assert!(tabs.tab(id).is_some());
    }

    #[test]
    fn auto_close_defers_only_on_first_consideration_and_clears_on_demand() {
        let mut tabs = TabRegistry::new(main());
        let id = tabs.push(done_sub("worker"));
        tabs.activate_id(id);

        match tabs.consider_auto_close(id, AutoCloseMode::Successful) {
            AutoCloseOutcome::Deferred { name } => assert_eq!(name, "worker"),
            _ => panic!("expected first consideration to defer"),
        }
        assert!(tabs.is_auto_close_deferred(id));
        assert!(matches!(
            tabs.consider_auto_close(id, AutoCloseMode::Successful),
            AutoCloseOutcome::None
        ));

        tabs.clear_auto_close_deferral(id);
        assert!(!tabs.is_auto_close_deferred(id));
        assert!(matches!(
            tabs.consider_auto_close(id, AutoCloseMode::Successful),
            AutoCloseOutcome::Deferred { .. }
        ));
        tabs.clear_auto_close_deferrals();
        assert!(!tabs.is_auto_close_deferred(id));
    }

    #[test]
    fn disqualifying_a_deferred_tab_clears_deferral_but_inapplicable_keeps_it() {
        let mut tabs = TabRegistry::new(main());
        let id = tabs.push(done_sub("worker"));
        tabs.activate_id(id);
        assert!(matches!(
            tabs.consider_auto_close(id, AutoCloseMode::All),
            AutoCloseOutcome::Deferred { .. }
        ));

        tabs.tab_mut(id)
            .unwrap()
            .session_mut()
            .admit_turn(CancellationToken::new(), Instant::now());
        assert!(matches!(
            tabs.consider_auto_close(id, AutoCloseMode::All),
            AutoCloseOutcome::None
        ));
        assert!(
            tabs.is_auto_close_deferred(id),
            "running tab is inapplicable and keeps deferral state"
        );

        let queued_id = tabs.push(done_sub("queued"));
        tabs.activate_id(queued_id);
        assert!(matches!(
            tabs.consider_auto_close(queued_id, AutoCloseMode::All),
            AutoCloseOutcome::Deferred { .. }
        ));
        tabs.tab_mut(queued_id)
            .unwrap()
            .session_mut()
            .queue_message(QueuedMessage::text("follow up"));
        assert!(matches!(
            tabs.consider_auto_close(queued_id, AutoCloseMode::All),
            AutoCloseOutcome::None
        ));
        assert!(!tabs.is_auto_close_deferred(queued_id));
    }

    #[test]
    fn close_deferred_auto_closes_closes_switched_away_tab_and_off_cancels() {
        let mut tabs = TabRegistry::new(main());
        let main_id = tabs.active_id().unwrap();
        let id = tabs.push(done_sub("worker"));
        tabs.activate_id(id);
        assert!(matches!(
            tabs.consider_auto_close(id, AutoCloseMode::All),
            AutoCloseOutcome::Deferred { .. }
        ));
        assert!(tabs
            .close_deferred_auto_closes(id, AutoCloseMode::All)
            .is_empty());

        tabs.activate_id(main_id);
        let outcomes = tabs.close_deferred_auto_closes(main_id, AutoCloseMode::All);
        assert_eq!(outcomes.len(), 1);
        match &outcomes[0] {
            AutoCloseOutcome::Removed(removed) => {
                assert_eq!(removed.tab.id, id);
                assert!(removed.keep_toasts);
            }
            _ => panic!("expected deferred tab to be removed"),
        }
        assert!(tabs.tab(id).is_none());

        let id = tabs.push(done_sub("worker"));
        tabs.activate_id(id);
        assert!(matches!(
            tabs.consider_auto_close(id, AutoCloseMode::All),
            AutoCloseOutcome::Deferred { .. }
        ));
        tabs.activate_id(main_id);
        assert!(tabs
            .close_deferred_auto_closes(main_id, AutoCloseMode::Off)
            .is_empty());
        assert!(tabs.tab(id).is_some());
        assert!(!tabs.is_auto_close_deferred(id));
    }

    #[test]
    fn close_finished_subagent_tabs_leaves_main_and_running_tabs_alone() {
        let mut tabs = TabRegistry::new(main());
        let main_id = tabs.active_id().unwrap();
        let finished = tabs.push(done_sub("finished"));
        let mut running = sub("running");
        running
            .session_mut()
            .admit_turn(CancellationToken::new(), Instant::now());
        let running_id = tabs.push(running);

        let requests = tabs.close_finished_subagent_tabs();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, finished);
        assert!(matches!(requests[0].1, CloseRequest::Removed(_)));
        assert!(tabs.tab(finished).is_none());
        assert_eq!(tabs.tab(main_id).map(|tab| tab.id), Some(main_id));
        assert!(tabs.tab(running_id).is_some());
    }
}
