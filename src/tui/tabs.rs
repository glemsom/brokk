//! Owned registry of live agent tabs.
//!
//! This module is the single owner of tab identity, active-tab selection,
//! subagent job routing, and the close/removal lifecycle. Close requests decide
//! between cancelling a running tab into a deferred closing state and removing
//! a settled tab immediately; settle events remove closing tabs through
//! [`TabRegistry::remove_if_closing`]. Rendering reads tabs by index or
//! iteration; every lifecycle transition goes through a method here so callers
//! cannot leave the active index or routing tables stale.

use std::collections::{HashMap, HashSet};
use std::ops::{Index, IndexMut};
use std::slice;

use crate::subagent::SubagentTabInfo;
use crate::tui::{AgentTab, TabId};

/// The result of activating a tab position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Activated {
    pub id: TabId,
    pub index: usize,
    /// True when the active tab actually changed.
    pub switched: bool,
}

/// A tab removed by [`TabRegistry::remove`].
pub struct RemovedTab {
    pub tab: AgentTab,
    /// True when the removed tab was active, so the caller must reset the
    /// per-view state for the newly selected survivor.
    pub active_changed: bool,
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

pub struct TabRegistry {
    tabs: Vec<AgentTab>,
    active: usize,
    subagent_tabs: HashMap<String, TabId>,
    closing_tabs: HashSet<TabId>,
}

impl TabRegistry {
    pub fn new(main: AgentTab) -> Self {
        Self {
            tabs: vec![main],
            active: 0,
            subagent_tabs: HashMap::new(),
            closing_tabs: HashSet::new(),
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

    pub fn first_mut(&mut self) -> Option<&mut AgentTab> {
        self.tabs.first_mut()
    }

    pub fn tab(&self, id: TabId) -> Option<&AgentTab> {
        self.tabs.iter().find(|tab| tab.id == id)
    }

    pub fn tab_mut(&mut self, id: TabId) -> Option<&mut AgentTab> {
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }

    pub fn iter(&self) -> slice::Iter<'_, AgentTab> {
        self.tabs.iter()
    }

    pub fn iter_mut(&mut self) -> slice::IterMut<'_, AgentTab> {
        self.tabs.iter_mut()
    }

    pub fn as_slice(&self) -> &[AgentTab] {
        &self.tabs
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
        if self.tabs[index].session_mut().cancel_for_close() {
            self.closing_tabs.insert(id);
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
        })
    }
}

impl Index<usize> for TabRegistry {
    type Output = AgentTab;

    fn index(&self, index: usize) -> &Self::Output {
        &self.tabs[index]
    }
}

impl IndexMut<usize> for TabRegistry {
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

impl<'a> IntoIterator for &'a mut TabRegistry {
    type Item = &'a mut AgentTab;
    type IntoIter = slice::IterMut<'a, AgentTab>;

    fn into_iter(self) -> Self::IntoIter {
        self.tabs.iter_mut()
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
                session.dir(),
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
}
