//! Composer `/` skill picker.
//!
//! The picker lists the session's frozen [`SkillLoader`] catalog; only an
//! explicit refresh command rescans skill files. Typing filters the catalog through
//! `nucleo-matcher` (the same fuzzy engine as `@` autocomplete); the selected
//! skill is completed into the composer as `/<name> ` so trailing text can be
//! added before Enter.
//!
//! `BUILTIN_ROWS` are reserved built-in commands that are not skills: they lead
//! the list, are matched by name rather than description, and Enter runs their
//! command instead of completing a skill into the composer.
//!
//! The picker deliberately lives in its own module so the composer's
//! autocomplete and queue work can evolve independently.

use std::collections::HashSet;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::skills::{Skill, SkillLoader};
use crate::tui::input::Command;
use crate::tui::COMPACT_PICKER_NAME;

/// A reserved built-in row shown above the skill list.
///
/// Kept separate from `Skill` so the loader contract stays "scanned roots plus
/// embedded skill contracts"; a command has no `SKILL.md` body to activate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinRow {
    /// Text typed after `/`, without the leading slash.
    pub name: &'static str,
    pub description: &'static str,
    pub action: Command,
}

/// Reserved built-in commands, in display order.
pub const BUILTIN_ROWS: &[BuiltinRow] = &[
    BuiltinRow {
        name: COMPACT_PICKER_NAME,
        description: "trim and compact the working context now",
        action: Command::Compact,
    },
    BuiltinRow {
        name: crate::tui::REFRESH_SKILLS_PICKER_NAME,
        description: "rescan skill files and update the catalog",
        action: Command::RefreshSkills,
    },
];

/// What the picker did with a key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerAction {
    /// The key moved the selection or edited the query.
    None,
    /// Esc: close and leave the composer untouched.
    Cancel,
    /// Enter/Tab: complete `/<name> ` and close.
    Select(String),
    /// Enter on a reserved built-in row: run its command.
    Builtin(Command),
    /// Enter with no matches: close, keep `/query`, and show an error.
    Unknown(String),
}

/// The `/` skill picker state.
pub struct SkillPicker {
    pub open: bool,
    pub query: String,
    pub selected: usize,
    /// Reserved built-in rows, settable so tests can isolate the scanned-skill
    /// contract from the built-in command rows.
    builtins_all: &'static [BuiltinRow],
    /// Built-in rows matching the query; they lead the list.
    pub builtins: Vec<&'static BuiltinRow>,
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
            builtins_all: BUILTIN_ROWS,
            builtins: Vec::new(),
        }
    }

    /// Opens the picker over the loader's current frozen catalog.
    pub fn open(&mut self, loader: &SkillLoader) {
        self.all = loader
            .skills()
            .iter()
            .filter(|skill| skill.user_invocable)
            .cloned()
            .collect();
        self.shadowed = loader
            .shadowed()
            .iter()
            .map(|skill| skill.name.clone())
            .collect();
        self.query.clear();
        self.selected = 0;
        self.refilter();
        self.open = true;
    }

    /// Replaces the built-in row layer. Tests use an empty list to assert the
    /// scanned-skill contract alone.
    pub fn set_builtins(&mut self, rows: &'static [BuiltinRow]) {
        self.builtins_all = rows;
        self.refilter();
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
        self.builtins.clear();
        self.selected = 0;
    }

    pub fn selected_skill(&self) -> Option<&Skill> {
        self.matches
            .get(self.selected.checked_sub(self.builtins.len())?)
    }

    /// Whether the highlighted row is a built-in rather than a skill.
    ///
    /// Built-in rows lead the selection index, so callers can tell a command
    /// row from a skill row without inspecting `builtins`.
    pub fn selected_is_builtin(&self) -> bool {
        self.selected < self.builtins.len()
    }

    /// Rows the user can move between: built-ins first, then skills.
    pub fn row_count(&self) -> usize {
        self.builtins.len() + self.matches.len()
    }

    /// Tab: complete the highlighted row's name into the composer.
    fn complete(&self) -> PickerAction {
        if let Some(row) = self.builtins.get(self.selected) {
            return PickerAction::Select(row.name.to_string());
        }
        match self.matches.get(self.selected - self.builtins.len()) {
            Some(skill) => PickerAction::Select(skill.name.clone()),
            None => PickerAction::Unknown(self.query.clone()),
        }
    }

    /// The highlighted row's effect: a built-in command, a skill completion, or
    /// an unknown query.
    fn activate(&self) -> PickerAction {
        if let Some(row) = self.builtins.get(self.selected) {
            return PickerAction::Builtin(row.action.clone());
        }
        match self.matches.get(self.selected - self.builtins.len()) {
            Some(skill) => PickerAction::Select(skill.name.clone()),
            None => PickerAction::Unknown(self.query.clone()),
        }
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
                if self.selected + 1 < self.row_count() {
                    self.selected += 1;
                }
                PickerAction::None
            }
            // Enter runs the row; Tab only completes `/<name> ` into the
            // composer, even for a built-in row, so it never dispatches a
            // command behind the user's back.
            KeyCode::Enter => self.activate(),
            KeyCode::Tab => self.complete(),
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
        let pattern = if self.query.trim().is_empty() {
            None
        } else {
            Some(Pattern::parse(
                &self.query,
                CaseMatching::Smart,
                Normalization::Smart,
            ))
        };

        // Built-in rows are addressed by name, not by description: they are
        // commands, and fuzzy-matching their prose would let one row claim every
        // unrelated query.
        self.builtins = self
            .builtins_all
            .iter()
            .filter(|row| {
                let Some(pattern) = &pattern else { return true };
                let mut buffer = Vec::new();
                let haystack = Utf32Str::new(row.name, &mut buffer);
                pattern.score(haystack, &mut self.matcher).is_some()
            })
            .collect();

        match &pattern {
            None => self.matches = self.all.clone(),
            Some(pattern) => {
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

    /// A loader over scanned roots with both builtin layers removed, so picker
    /// tests assert the scanned-root contract alone.
    fn without_builtins(loader: &mut SkillLoader) {
        loader.set_builtins(Vec::new());
    }

    /// A picker with no built-in rows, so selection indices address skills.
    fn picker_without_builtins() -> SkillPicker {
        let mut picker = SkillPicker::new();
        picker.set_builtins(&[]);
        picker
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
    fn opening_lists_the_frozen_catalog_without_rescanning() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user");
        let workspace = tmp.path().join("workspace");
        let mut loader = SkillLoader::with_roots(&user, &workspace);
        without_builtins(&mut loader);
        let mut picker = picker_without_builtins();

        let dir = user.join("deploy");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(crate::skills::SKILL_FILE),
            "---\nname: deploy\ndescription: Deploy staging\n---\nbody\n",
        )
        .unwrap();
        picker.open(&loader);

        assert!(picker.open);
        assert!(
            picker.matches.is_empty(),
            "opening the picker must not scan skills created after startup"
        );

        loader.refresh();
        picker.open(&loader);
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
        let mut picker = picker_without_builtins();
        picker.open(&loader);

        assert_eq!(picker.matches.len(), 1);
        assert!(picker.is_shadowed("deploy"));
        assert!(!picker.is_shadowed("other"));
    }

    #[test]
    fn builtin_capability_contracts_are_not_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let loader = SkillLoader::with_roots(tmp.path().join("user"), tmp.path().join("workspace"));
        let mut picker = SkillPicker::new();
        picker.open(&loader);

        assert!(
            picker.matches.is_empty(),
            "model-only builtins must stay out of the picker: {:?}",
            picker.matches
        );
        assert!(picker.builtins.iter().all(|row| row.name != "mcp"));
    }

    #[test]
    fn user_invocable_false_hides_a_scanned_skill_from_the_picker() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user");
        for (name, extra) in [("visible", ""), ("model-only", "user-invocable: false\n")] {
            let dir = user.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(crate::skills::SKILL_FILE),
                format!("---\nname: {name}\ndescription: D\n{extra}---\nbody\n"),
            )
            .unwrap();
        }
        let mut loader = SkillLoader::with_roots(&user, tmp.path().join("workspace"));
        without_builtins(&mut loader);
        let mut picker = picker_without_builtins();
        picker.open(&loader);

        let names: Vec<&str> = picker
            .matches
            .iter()
            .map(|skill| skill.name.as_str())
            .collect();
        assert_eq!(names, ["visible"]);
    }

    #[test]
    fn typing_filters_fuzzily_and_arrows_move_the_selection() {
        let loader = loader_with(&[("deploy", "Deploy staging"), ("review", "Review a diff")]);
        let mut picker = picker_without_builtins();
        picker.open(&loader);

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
        let loader = loader_with(&[("deploy", "Deploy staging")]);
        let mut picker = picker_without_builtins();
        picker.open(&loader);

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
    fn typed_builtin_row_survives_and_activates() {
        let loader = loader_with(&[("deploy", "Deploy staging")]);
        let mut picker = SkillPicker::new();
        picker.open(&loader);
        for ch in "compact".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(picker.query, "compact");
        // Tab completes rather than dispatching.
        assert_eq!(
            picker.handle_key(key(KeyCode::Tab)),
            PickerAction::Select("compact".to_string())
        );
    }

    /// A built-in is a command, so an unrelated query must not keep it listed;
    /// otherwise `Enter` would compact while the list claims to match nothing.
    #[test]
    fn builtin_rows_are_matched_by_name_not_description() {
        let loader = loader_with(&[("deploy", "Deploy staging")]);
        let mut picker = SkillPicker::new();
        picker.open(&loader);
        assert_eq!(picker.builtins.len(), 2);

        for ch in "dpl".chars() {
            picker.handle_key(key(KeyCode::Char(ch)));
        }
        assert!(picker.builtins.is_empty(), "compact does not match 'dpl'");
        assert_eq!(picker.matches.len(), 1, "only deploy remains");
        assert_eq!(
            picker.handle_key(key(KeyCode::Enter)),
            PickerAction::Select("deploy".to_string())
        );
    }

    #[test]
    fn enter_with_no_match_reports_the_query_and_esc_cancels() {
        let loader = loader_with(&[("deploy", "Deploy staging")]);
        let mut picker = picker_without_builtins();
        picker.open(&loader);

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
