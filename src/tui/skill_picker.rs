//! Composer `/` skill picker.
//!
//! Opening the picker rescans the shared [`SkillLoader`] so newly created
//! skills appear without a restart. Typing filters the catalog through
//! `nucleo-matcher` (the same fuzzy engine as `@` autocomplete); the selected
//! skill is completed into the composer as `/<name> ` so trailing text can be
//! added before Enter.
//!
//! The picker deliberately lives in its own module so the composer's
//! autocomplete and queue work can evolve independently.

use std::collections::HashSet;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::skills::{Skill, SkillLoader};

/// What the picker did with a key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerAction {
    /// The key moved the selection or edited the query.
    None,
    /// Esc: close and leave the composer untouched.
    Cancel,
    /// Enter/Tab: complete `/<name> ` and close.
    Select(String),
    /// Enter with no matches: close, keep `/query`, and show an error.
    Unknown(String),
}

/// The `/` skill picker state.
pub struct SkillPicker {
    pub open: bool,
    pub query: String,
    pub selected: usize,
    /// Skills matching the query, best first.
    pub matches: Vec<Skill>,
    /// Names whose user copy is overridden by a workspace copy.
    shadowed: HashSet<String>,
    all: Vec<Skill>,
    matcher: Matcher,
}

impl SkillPicker {
    pub fn new() -> Self {
        Self {
            open: false,
            query: String::new(),
            selected: 0,
            matches: Vec::new(),
            shadowed: HashSet::new(),
            all: Vec::new(),
            matcher: Matcher::new(Config::DEFAULT),
        }
    }

    /// Rescans `loader` and opens the picker over the fresh catalog.
    pub fn open(&mut self, loader: &mut SkillLoader) {
        loader.scan();
        self.all = loader.skills().to_vec();
        self.shadowed = loader
            .shadowed()
            .iter()
            .map(|skill| skill.name.clone())
            .collect();
        self.query.clear();
        self.selected = 0;
        self.matches = self.all.clone();
        self.open = true;
    }

    /// Whether `name` is a workspace skill overriding a user skill.
    pub fn is_shadowed(&self, name: &str) -> bool {
        self.shadowed.contains(name)
    }

    /// Closes the picker without changing the composer.
    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.matches.clear();
        self.selected = 0;
    }

    pub fn selected_skill(&self) -> Option<&Skill> {
        self.matches.get(self.selected)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PickerAction {
        if key.kind == KeyEventKind::Release {
            return PickerAction::None;
        }

        match key.code {
            KeyCode::Esc => PickerAction::Cancel,
            KeyCode::Up => {
                if self.selected > 0 {
                    self.selected -= 1;
                }
                PickerAction::None
            }
            KeyCode::Down => {
                if self.selected + 1 < self.matches.len() {
                    self.selected += 1;
                }
                PickerAction::None
            }
            KeyCode::Tab | KeyCode::Enter => match self.selected_skill() {
                Some(skill) => PickerAction::Select(skill.name.clone()),
                None => PickerAction::Unknown(self.query.clone()),
            },
            KeyCode::Backspace => {
                self.query.pop();
                self.refilter();
                PickerAction::None
            }
            KeyCode::Char(ch)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.query.push(ch);
                self.refilter();
                PickerAction::None
            }
            _ => PickerAction::None,
        }
    }

    fn refilter(&mut self) {
        if self.query.trim().is_empty() {
            self.matches = self.all.clone();
        } else {
            let pattern = Pattern::parse(&self.query, CaseMatching::Smart, Normalization::Smart);
            let mut scored: Vec<(u32, Skill)> = Vec::new();
            let mut buffer = Vec::new();
            for skill in &self.all {
                let haystack = format!("{} {}", skill.name, skill.description);
                let haystack = Utf32Str::new(&haystack, &mut buffer);
                if let Some(score) = pattern.score(haystack, &mut self.matcher) {
                    scored.push((score, skill.clone()));
                }
            }
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
            self.matches = scored.into_iter().map(|(_, skill)| skill).collect();
        }
        self.selected = 0;
    }
}

impl Default for SkillPicker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// A loader over scanned roots with the builtin layer removed, so picker
    /// tests assert the scanned-root contract alone.
    fn without_builtins(loader: &mut SkillLoader) {
        loader.set_builtins(Vec::new());
    }

    fn loader_with(names: &[(&str, &str)]) -> SkillLoader {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user");
        let workspace = tmp.path().join("workspace");
        for (name, description) in names {
            let dir = user.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(crate::skills::SKILL_FILE),
                format!("---\nname: {name}\ndescription: {description}\n---\nbody\n"),
            )
            .unwrap();
        }
        // Leak the temp dir for the duration of the test; the loader keeps only
        // paths, and the catalog is read immediately.
        std::mem::forget(tmp);
        let mut loader = SkillLoader::with_roots(&user, &workspace);
        without_builtins(&mut loader);
        loader
    }

    #[test]
    fn opening_rescans_and_lists_every_skill() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user");
        let workspace = tmp.path().join("workspace");
        let mut loader = SkillLoader::with_roots(&user, &workspace);
        without_builtins(&mut loader);
        let mut picker = SkillPicker::new();

        let dir = user.join("deploy");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(crate::skills::SKILL_FILE),
            "---\nname: deploy\ndescription: Deploy staging\n---\nbody\n",
        )
        .unwrap();
        picker.open(&mut loader);

        assert!(picker.open);
        assert_eq!(picker.matches.len(), 1);
        assert_eq!(picker.matches[0].name, "deploy");
    }

    #[test]
    fn workspace_overrides_are_recorded_for_the_picker_badge() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user");
        let workspace = tmp.path().join("workspace");
        for (root, description) in [(&user, "User deploy"), (&workspace, "Project deploy")] {
            let dir = root.join("deploy");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(crate::skills::SKILL_FILE),
                format!("---\nname: deploy\ndescription: {description}\n---\nbody\n"),
            )
            .unwrap();
        }
        let mut loader = SkillLoader::with_roots(&user, &workspace);
        without_builtins(&mut loader);
        let mut picker = SkillPicker::new();
        picker.open(&mut loader);

        assert_eq!(picker.matches.len(), 1);
        assert!(picker.is_shadowed("deploy"));
        assert!(!picker.is_shadowed("other"));
    }

    #[test]
    fn typing_filters_fuzzily_and_arrows_move_the_selection() {
        let mut loader = loader_with(&[("deploy", "Deploy staging"), ("review", "Review a diff")]);
        let mut picker = SkillPicker::new();
        picker.open(&mut loader);

        for ch in "dpl".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(picker.matches.len(), 1);
        assert_eq!(picker.matches[0].name, "deploy");

        picker.handle_key(key(KeyCode::Backspace));
        picker.handle_key(key(KeyCode::Backspace));
        picker.handle_key(key(KeyCode::Backspace));
        assert_eq!(picker.matches.len(), 2);
        picker.handle_key(key(KeyCode::Down));
        assert_eq!(picker.selected, 1);
        picker.handle_key(key(KeyCode::Up));
        assert_eq!(picker.selected, 0);
    }

    #[test]
    fn enter_and_tab_select_the_highlighted_skill() {
        let mut loader = loader_with(&[("deploy", "Deploy staging")]);
        let mut picker = SkillPicker::new();
        picker.open(&mut loader);

        assert_eq!(
            picker.handle_key(key(KeyCode::Enter)),
            PickerAction::Select("deploy".to_string())
        );
        assert_eq!(
            picker.handle_key(key(KeyCode::Tab)),
            PickerAction::Select("deploy".to_string())
        );
    }

    #[test]
    fn enter_with_no_match_reports_the_query_and_esc_cancels() {
        let mut loader = loader_with(&[("deploy", "Deploy staging")]);
        let mut picker = SkillPicker::new();
        picker.open(&mut loader);

        for ch in "zzz".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        assert!(picker.matches.is_empty());
        assert_eq!(
            picker.handle_key(key(KeyCode::Enter)),
            PickerAction::Unknown("zzz".to_string())
        );
        assert_eq!(picker.handle_key(key(KeyCode::Esc)), PickerAction::Cancel);
    }
}
