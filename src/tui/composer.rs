//! Multiline composer.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::Style;
use tui_textarea::{CursorMove, CursorRenderMode, Input, TextArea, WrapMode};

use crate::prompt_history::PromptHistory;

use super::theme;

/// What the composer did with a key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerAction {
    /// The key moved the cursor / edited text.
    Handled,
    /// Enter (without Shift) submitted this text.
    Submit(String),
}

pub struct Composer {
    textarea: TextArea<'static>,
    /// Persisted prompt history, oldest first; recorded on every submit.
    history: PromptHistory,
    /// Recall cursor: `0` is the fresh draft, negative values walk entries
    /// toward the oldest (`-1` is the newest entry).
    recall_index: isize,
    /// Composer text captured when a recall began, restored on the way back.
    recall_draft: Option<String>,
    /// Set once the displayed entry is edited; a dirty recall stops paging
    /// until the buffer is swapped for another entry or cleared.
    recall_dirty: bool,
}

impl Composer {
    const MIN_ROWS: u16 = 2;
    /// Largest composer body, in rows. Past this the textarea scrolls.
    const MAX_ROWS: u16 = 8;

    /// Creates the composer with the brand style and placeholder.
    pub fn new() -> Self {
        Self::with_history(PromptHistory::default())
    }

    /// Creates the composer against a loaded history (App startup).
    pub fn with_history(history: PromptHistory) -> Self {
        let mut composer = Self::blank();
        composer.history = history;
        composer
    }

    /// A fresh, styled textarea: cursor at offset 0, empty buffer.
    fn blank_textarea() -> TextArea<'static> {
        let mut textarea = TextArea::default();
        textarea.set_placeholder_text(" Ask Brokk anything…");
        textarea.set_placeholder_style(theme::muted());
        textarea.set_style(Style::default().fg(theme::TEXT).bg(theme::PANEL));
        textarea.set_cursor_line_style(Style::default().bg(theme::CURSOR_LINE));
        textarea.set_cursor_render_mode(CursorRenderMode::Hidden);
        // Typing past the right edge wraps onto a new row instead of scrolling
        // the line sideways, so the text stays anchored at the left border.
        textarea.set_wrap_mode(WrapMode::WordOrGlyph);
        textarea
    }

    fn blank() -> Self {
        let mut textarea = Self::blank_textarea();
        textarea.move_cursor(CursorMove::Top);
        textarea.move_cursor(CursorMove::Head);
        Self {
            textarea,
            history: PromptHistory::default(),
            recall_index: 0,
            recall_draft: None,
            recall_dirty: false,
        }
    }

    /// Creates a composer pre-filled with text (tests, history recall).
    ///
    /// The cursor lands at the buffer start; tests that need it elsewhere move
    /// it explicitly, since `insert_str` leaves a freshly built textarea alone.
    pub fn with_text(text: &str) -> Self {
        let mut composer = Self::new();
        composer.textarea.insert_str(text);
        composer
    }

    /// Creates a composer pre-filled with text against `entries` as history
    /// (tests that exercise recall without touching the file).
    #[cfg(test)]
    pub fn for_recall_test(text: &str, entries: Vec<String>) -> Self {
        let mut composer = Self::with_text(text);
        composer.recall_index = 0;
        composer.recall_draft = None;
        composer.recall_dirty = false;
        composer.history = PromptHistory::for_test(entries);
        composer
    }

    /// Replaces the composer contents (skill picker completion).
    pub fn set_text(&mut self, text: &str) {
        self.leave_recall();
        self.textarea = Self::blank_textarea();
        self.textarea.insert_str(text);
    }

    /// Handles one key event.
    ///
    /// Shift+Enter inserts a newline; Enter submits and clears the composer.
    /// Up/Down walk prompt history whenever a clean recall is displayed, or from
    /// a fresh draft whose caret sits at either end of the buffer; mid-buffer
    /// they move the textarea cursor line-wise instead.
    pub fn handle_key(&mut self, key: KeyEvent) -> ComposerAction {
        if key.kind == KeyEventKind::Release {
            return ComposerAction::Handled;
        }

        if key.code == KeyCode::Enter {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                self.mark_recall_dirty();
                self.textarea.insert_newline();
                return ComposerAction::Handled;
            }
            return ComposerAction::Submit(self.take_text());
        }

        let recalling = self.recall_index < 0 && !self.recall_dirty;
        match key.code {
            KeyCode::Up if recalling || self.can_start_recall() => {
                self.recall_older();
                return ComposerAction::Handled;
            }
            KeyCode::Down if recalling || self.can_start_recall() => {
                self.recall_newer();
                return ComposerAction::Handled;
            }
            _ => {}
        }

        if self.textarea_will_edit(&key) {
            self.mark_recall_dirty();
        }
        self.textarea.input(Input::from(key));
        ComposerAction::Handled
    }

    /// Whether the textarea would change its buffer for `key`.
    ///
    /// Caret-only keys (arrows, Home/End, PageUp/Down, Esc) must not dirty the
    /// displayed entry, or paging history would stop the moment the user walks
    /// the recalled text. Everything else is treated as an edit: the exact
    /// binding table is the textarea's business, and a shortcut misjudged as an
    /// edit only costs one extra Up press.
    fn textarea_will_edit(&self, key: &KeyEvent) -> bool {
        !matches!(
            key.code,
            KeyCode::Up
                | KeyCode::Down
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::Home
                | KeyCode::End
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Esc
                | KeyCode::BackTab
        )
    }

    /// Whether a fresh draft may begin a recall: the caret is at one of the two
    /// buffer boundaries and there is an entry to show, so the key is not a
    /// silent no-op for an empty history.
    fn can_start_recall(&self) -> bool {
        self.recall_index == 0
            && !self.history.entries().is_empty()
            && (self.at_buffer_start() || self.at_buffer_end())
    }

    /// Whether the cursor sits at buffer offset 0 (first line, column 0).
    fn at_buffer_start(&self) -> bool {
        let (row, column) = self.textarea.cursor();
        row == 0 && column == 0
    }

    /// Whether the cursor sits at the end of the last line.
    fn at_buffer_end(&self) -> bool {
        let (row, column) = self.textarea.cursor();
        let last_row = self.textarea.lines().len().saturating_sub(1);
        let last_column = self
            .textarea
            .lines()
            .last()
            .map(|line| line.chars().count())
            .unwrap_or(0);
        row == last_row && column == last_column
    }

    /// A recalled entry that differs from the buffer can no longer page.
    fn mark_recall_dirty(&mut self) {
        if self.recall_index < 0 {
            self.recall_dirty = true;
        }
    }

    /// Steps toward the oldest entry; paging stops at the oldest one.
    fn recall_older(&mut self) {
        let Some(oldest_index) = self.oldest_index() else {
            return;
        };
        if self.recall_index <= oldest_index {
            return;
        }
        if self.recall_index == 0 {
            self.recall_draft = Some(self.text());
        }
        self.recall_index -= 1;
        let picked = self.entry_at(self.recall_index).map(str::to_string);
        if let Some(entry) = picked {
            self.set_recall_text(&entry);
        }
    }

    /// Steps toward the newest entry / draft; from `-1` the draft returns
    /// verbatim and is cleared.
    fn recall_newer(&mut self) {
        if self.recall_index >= 0 {
            return;
        }
        self.recall_index += 1;
        if self.recall_index < 0 {
            if let Some(entry) = self.entry_at(self.recall_index).map(str::to_string) {
                self.set_recall_text(&entry);
            }
            return;
        }
        if let Some(draft) = self.recall_draft.take() {
            self.set_recall_text(&draft);
        }
    }

    /// The index of the oldest entry (`-(len)`), or `None` when empty.
    fn oldest_index(&self) -> Option<isize> {
        if self.history.entries().is_empty() {
            None
        } else {
            Some(-(self.history.entries().len() as isize))
        }
    }

    /// The entry at recall `index`: `-1` is the newest, `-len` the oldest.
    fn entry_at(&self, index: isize) -> Option<&str> {
        // index -1 is the newest entry, -len the oldest.
        let offset = index.checked_neg()?;
        let start = self.history.entries().len().checked_sub(offset as usize)?;
        let entry = self.history.entries().get(start)?;
        Some(entry)
    }

    fn set_recall_text(&mut self, text: &str) {
        self.recall_dirty = false;
        self.textarea = Self::blank_textarea();
        self.textarea.insert_str(text);
    }

    /// Drops recall state, leaving the current text in place as the draft.
    fn leave_recall(&mut self) {
        self.recall_index = 0;
        self.recall_draft = None;
        self.recall_dirty = false;
    }

    /// Records `text` in history and resets the recall cursor, called by the
    /// owner after every submit (queued prompts bypass `handle_key`).
    pub fn record_submit(&mut self, text: &str) {
        self.leave_recall();
        if text.is_empty() {
            return;
        }
        if let Err(error) = self.history.record(text) {
            tracing::warn!(%error, "prompt history write failed");
        }
    }

    /// Inserts pasted text (bracketed paste and clipboard actions bypass keys).
    pub fn insert_text(&mut self, text: &str) {
        if !text.is_empty() {
            self.mark_recall_dirty();
        }
        self.textarea.insert_str(text);
    }

    /// The cursor as `(row, column)`, both zero-based and character-wise.
    pub fn cursor(&self) -> (usize, usize) {
        self.textarea.cursor()
    }

    /// The current line's text from its start up to the cursor.
    ///
    /// This is what `@` autocomplete inspects: only the current line can open a
    /// query, and only text before the cursor is considered.
    pub fn line_before_cursor(&self) -> String {
        let (row, column) = self.textarea.cursor();
        let line = self
            .textarea
            .lines()
            .get(row)
            .map(String::as_str)
            .unwrap_or_default();
        line.chars().take(column).collect()
    }

    /// Replaces the `chars` characters before the cursor with `text`.
    ///
    /// Used when accepting an autocomplete entry: `@query` is replaced with
    /// `@path ` while the cursor stays at the end of the inserted text.
    pub fn replace_before_cursor(&mut self, chars: usize, text: &str) {
        for _ in 0..chars {
            self.textarea.move_cursor(CursorMove::Back);
        }
        if chars > 0 {
            self.textarea.delete_str(chars);
        }
        self.textarea.insert_str(text);
    }

    pub fn take_text(&mut self) -> String {
        let text = self.text();
        self.textarea = Self::blank_textarea();
        self.leave_recall();
        text
    }

    pub fn text(&self) -> String {
        self.textarea.lines().join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.textarea.is_empty()
    }

    /// Number of terminal rows the textarea wants at `width`, clamped to
    /// [`Composer::MIN_ROWS`]..=`Composer::MAX_ROWS`.
    ///
    /// Counts soft-wrapped rows, not logical lines: without wrapping, one long
    /// line would render past the bottom border and lose its tail. Past the cap
    /// the panel stops growing and the textarea scrolls vertically, following
    /// the cursor.
    ///
    /// `measure` takes `&mut self` to cache the measurement against `width`, so
    /// callers must have a mutable composer.
    pub fn rows(&mut self, width: u16) -> u16 {
        self.textarea
            .measure(width)
            .content_rows
            .clamp(Self::MIN_ROWS, Self::MAX_ROWS)
    }

    pub fn textarea(&self) -> &TextArea<'static> {
        &self.textarea
    }
}

/// The composer used by the shell: recall walks the process-global history.
///
/// `App::new` builds the shell composer through this function; tests build
/// composers with `for_recall_test` so the user's history file stays out of
/// assertions.
pub(crate) fn for_app() -> Composer {
    Composer::with_history(PromptHistory::load())
}

impl Default for Composer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn type_text(composer: &mut Composer, text: &str) {
        for ch in text.chars() {
            let action = composer.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
            assert_eq!(action, ComposerAction::Handled);
        }
    }

    #[test]
    fn shift_enter_inserts_a_newline_without_submitting() {
        let mut composer = Composer::new();
        type_text(&mut composer, "first");
        let action = composer.handle_key(key(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(action, ComposerAction::Handled);
        type_text(&mut composer, "second");

        assert_eq!(composer.text(), "first\nsecond");
    }

    #[test]
    fn enter_submits_and_clears_the_composer() {
        let mut composer = Composer::new();
        type_text(&mut composer, "hello");

        let action = composer.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(action, ComposerAction::Submit("hello".to_string()));
        assert!(composer.is_empty());
        assert_eq!(composer.text(), "");
    }

    #[test]
    fn enter_on_empty_composer_submits_nothing_useful_but_is_handled() {
        let mut composer = Composer::new();
        let action = composer.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, ComposerAction::Submit(String::new()));
    }

    #[test]
    fn rows_grow_with_content_and_clamp_at_eight() {
        let mut composer = Composer::new();
        assert_eq!(composer.rows(100), 2);

        type_text(&mut composer, "one");
        assert_eq!(composer.rows(100), 2);

        for _ in 0..10 {
            composer.handle_key(key(KeyCode::Enter, KeyModifiers::SHIFT));
        }
        assert_eq!(composer.rows(100), 8);
    }

    #[test]
    fn one_long_line_wraps_to_more_rows_without_adding_a_newline() {
        let mut composer = Composer::new();
        type_text(&mut composer, &"x".repeat(50));

        // 50 characters at 20 columns is three rows, all from one logical line.
        assert_eq!(composer.rows(20), 3);
        assert_eq!(composer.text(), "x".repeat(50));
        assert_eq!(composer.textarea().lines().len(), 1);
    }

    #[test]
    fn a_wrapping_line_shorter_than_the_width_does_not_grow_the_panel() {
        let mut composer = Composer::new();
        type_text(&mut composer, "short");
        assert_eq!(composer.rows(40), 2);
    }

    #[test]
    fn wrap_mode_is_on_so_typing_past_the_edge_wraps() {
        assert_eq!(
            Composer::new().textarea().wrap_mode(),
            WrapMode::WordOrGlyph
        );
    }

    #[test]
    fn cursor_line_is_not_underlined() {
        let composer = Composer::new();
        assert!(
            !composer
                .textarea()
                .cursor_line_style()
                .add_modifier
                .contains(ratatui::style::Modifier::UNDERLINED),
            "the active line must use a subtle tint, not an underline"
        );
        assert_eq!(
            composer.textarea().cursor_line_style().bg,
            Some(theme::CURSOR_LINE)
        );
    }

    #[test]
    fn composer_does_not_draw_its_own_cursor() {
        let composer = Composer::new();
        assert_eq!(
            composer.textarea().cursor_render_mode(),
            CursorRenderMode::Hidden
        );
    }

    #[test]
    fn paste_is_inserted_verbatim() {
        let mut composer = Composer::new();
        composer.insert_text("multi\nline");
        assert_eq!(composer.text(), "multi\nline");
    }

    #[test]
    fn line_before_cursor_only_includes_the_current_line() {
        let mut composer = Composer::with_text("first\nsecond");
        assert_eq!(composer.line_before_cursor(), "second");

        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        composer.handle_key(key(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(composer.line_before_cursor(), "first");
    }

    #[test]
    fn up_at_offset_zero_recalls_the_newest_entry() {
        let mut composer = Composer::for_recall_test("", vec!["older".into(), "newest".into()]);

        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));

        assert_eq!(composer.text(), "newest");
    }

    #[test]
    fn up_mid_buffer_moves_the_cursor_instead_of_recalling() {
        let mut composer = Composer::with_text("first line");
        composer.history = PromptHistory::for_test(vec!["older".into(), "newest".into()]);
        composer.textarea.move_cursor(CursorMove::Head);
        composer.textarea.move_cursor(CursorMove::Forward);

        let action = composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));

        assert_eq!(action, ComposerAction::Handled);
        assert_eq!(composer.text(), "first line");
        assert_eq!(composer.cursor(), (0, 1));
    }

    #[test]
    fn an_edited_recall_refuses_the_next_up_step() {
        let mut composer = Composer::for_recall_test("", vec!["older".into(), "newest".into()]);
        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        composer.textarea.insert_char(' ');
        type_text(&mut composer, "edited");
        assert_eq!(composer.text(), "newest edited");

        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));

        assert_eq!(composer.text(), "newest edited");
    }

    #[test]
    fn up_twice_pages_from_the_newest_to_the_older_entry() {
        let mut composer = Composer::for_recall_test("", vec!["older".into(), "newest".into()]);

        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));

        assert_eq!(composer.text(), "older");
    }

    #[test]
    fn a_clean_recall_pages_even_when_the_caret_left_the_end_of_the_buffer() {
        let mut composer = Composer::for_recall_test("", vec!["older".into(), "newest".into()]);
        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        composer.textarea.move_cursor(CursorMove::Head);

        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));

        assert_eq!(composer.text(), "older");
    }

    #[test]
    fn the_caret_sits_at_the_end_of_a_recalled_entry() {
        let mut composer = Composer::for_recall_test("", vec!["newest".into()]);

        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));

        assert_eq!(composer.cursor(), (0, 6));
    }

    #[test]
    fn up_from_a_typed_draft_recalls_and_down_restores_it() {
        let mut composer =
            Composer::for_recall_test("draft", vec!["older".into(), "newest".into()]);

        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(composer.text(), "newest");

        composer.handle_key(key(KeyCode::Down, KeyModifiers::NONE));

        assert_eq!(composer.text(), "draft");
    }

    #[test]
    fn down_restores_a_multiline_draft_with_trailing_whitespace() {
        let draft = "first line\nsecond line  ";
        let mut composer = Composer::for_recall_test(draft, vec!["newest".into()]);

        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(composer.text(), "newest");

        composer.handle_key(key(KeyCode::Down, KeyModifiers::NONE));

        assert_eq!(composer.text(), draft);
    }

    #[test]
    fn up_at_the_oldest_entry_is_a_no_op() {
        let mut composer = Composer::for_recall_test("", vec!["older".into(), "newest".into()]);
        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));

        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));

        assert_eq!(composer.text(), "older");
    }

    #[test]
    fn up_pages_past_a_multiline_recall_without_moving_the_caret() {
        let mut composer =
            Composer::for_recall_test("", vec!["first\nsecond".into(), "newest".into()]);

        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));

        assert_eq!(composer.text(), "first\nsecond");
        assert_eq!(composer.cursor(), (1, 6));
    }

    #[test]
    fn editing_a_recall_stops_paging_in_both_directions() {
        let mut composer = Composer::for_recall_test("", vec!["older".into(), "newest".into()]);
        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        composer.textarea.insert_char(' ');
        type_text(&mut composer, "edited");

        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        composer.handle_key(key(KeyCode::Down, KeyModifiers::NONE));

        assert_eq!(composer.text(), "newest edited");
    }

    #[test]
    fn a_shortcut_edit_of_a_recall_stops_paging() {
        let mut composer = Composer::for_recall_test("", vec!["older".into(), "newest".into()]);
        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        // Ctrl+K kills to end of line through the textarea binding table, which
        // `textarea_will_edit` classifies as an edit without knowing the keymap.
        composer.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL));

        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));

        assert_eq!(composer.text(), "newest");
    }

    #[test]
    fn a_pasted_edit_of_a_recall_stops_paging() {
        let mut composer = Composer::for_recall_test("", vec!["older".into(), "newest".into()]);
        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        composer.insert_text("!");

        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));

        assert_eq!(composer.text(), "newest!");
    }

    #[test]
    fn down_from_the_newest_entry_restores_the_draft_verbatim() {
        let mut composer = Composer::for_recall_test("my draft", vec!["newest".into()]);
        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        composer.handle_key(key(KeyCode::Down, KeyModifiers::NONE));

        assert_eq!(composer.text(), "my draft");
    }

    #[test]
    fn down_mid_buffer_moves_the_cursor_instead_of_recalling() {
        let mut composer = Composer::with_text("my draft");
        composer.history = PromptHistory::for_test(vec!["newest".into()]);
        composer.textarea.move_cursor(CursorMove::Head);
        composer.textarea.move_cursor(CursorMove::Forward);

        let action = composer.handle_key(key(KeyCode::Down, KeyModifiers::NONE));

        assert_eq!(action, ComposerAction::Handled);
        assert_eq!(composer.text(), "my draft");
    }

    #[test]
    fn up_and_down_walk_multiline_text_between_boundaries() {
        let mut composer = Composer::for_recall_test("one\ntwo\nthree", vec![]);
        composer.handle_key(key(KeyCode::End, KeyModifiers::NONE));
        composer.handle_key(key(KeyCode::Up, KeyModifiers::NONE));

        assert_eq!(composer.text(), "one\ntwo\nthree");
        assert_eq!(composer.cursor(), (1, 3));
    }

    #[test]
    fn replace_before_cursor_swaps_the_query_for_a_path() {
        let mut composer = Composer::with_text("see @src/ma");
        composer.replace_before_cursor("@src/ma".chars().count(), "@src/main.rs ");
        assert_eq!(composer.text(), "see @src/main.rs ");
        assert_eq!(composer.line_before_cursor(), "see @src/main.rs ");
    }
}
