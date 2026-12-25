//! Owned registry of live agent tabs.
//!
//! This module is the single owner of tab identity, active-tab selection,
//! subagent job routing, and deferred closing. Rendering reads tabs by index
//! or iteration; every lifecycle transition goes through a method here so
//! callers cannot leave the active index or routing tables stale.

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

    /// Appends a tab and returns its stable identity.
    pub fn push(&mut self, tab: AgentTab) -> TabId {
        let id = tab.id;
        self.tabs.push(tab);
        id
    }

    /// Adds a subagent tab and registers its job id for event routing.
    /// Returns `(tab_id, job_id)`.
    pub fn push_subagent(&mut self, info: SubagentTabInfo) -> (TabId, String) {
        let tab = AgentTab::from_subagent(info);
        let id = tab.id;
        let job_id = tab
            .transcript_snapshot()
            .job_id()
            .expect("subagent spawn carries job identity")
            .to_string();
        self.push(tab);
        self.subagent_tabs.insert(job_id.clone(), id);
        (id, job_id)
    }

    pub fn register_job(&mut self, job_id: impl Into<String>, tab_id: TabId) {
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

    /// Marks a tab as waiting for its turn to settle before removal.
    /// Returns false when the tab is unknown.
    pub fn mark_closing(&mut self, id: TabId) -> bool {
        if self.index_of(id).is_none() {
            return false;
        }
        self.closing_tabs.insert(id)
    }

    /// Clears the closing mark, returning whether it was set. A finish event
    /// uses this to detect that a close request won over the finish marker.
    pub fn take_closing(&mut self, id: TabId) -> bool {
        self.closing_tabs.remove(&id)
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
    use std::path::Path;

    fn main() -> AgentTab {
        AgentTab::main(Path::new("."), "unsafe")
    }

    fn sub(name: &str) -> AgentTab {
        AgentTab::new(name, "subagent")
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
    fn closing_marks_are_cleared_on_take_and_removal() {
        let mut tabs = TabRegistry::new(main());
        let one = tabs.push(sub("one"));
        assert!(tabs.mark_closing(one));
        assert!(tabs.is_closing(one));
        assert!(tabs.has_closing());
        assert!(tabs.take_closing(one));
        assert!(!tabs.is_closing(one));

        tabs.mark_closing(one);
        tabs.remove(one);
        assert!(!tabs.has_closing());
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
