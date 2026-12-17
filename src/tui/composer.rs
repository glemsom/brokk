//! Multiline composer.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::Style;
use tui_textarea::{CursorMove, CursorRenderMode, Input, TextArea, WrapMode};

use super::theme;

/// What the composer did with a key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerAction {
    /// The key moved the cursor / edited text.
    Handled,
    /// Enter (without Shift) submitted this text.
    Submit(String),
}

/// A 2–8 row composer around [`tui_textarea::TextArea`].
pub struct Composer {
    textarea: TextArea<'static>,
}

impl Composer {
    /// Smallest composer body, in rows.
    const MIN_ROWS: u16 = 2;
    /// Largest composer body, in rows. Past this the textarea scrolls.
    const MAX_ROWS: u16 = 8;

    /// Creates the composer with the brand style and placeholder.
    pub fn new() -> Self {
        let mut textarea = TextArea::default();
        textarea.set_placeholder_text(" Ask Brokk anything…");
        textarea.set_placeholder_style(theme::muted());
        textarea.set_style(Style::default().fg(theme::TEXT).bg(theme::PANEL));
        textarea.set_cursor_line_style(Style::default().bg(theme::CURSOR_LINE));
        textarea.set_cursor_render_mode(CursorRenderMode::Hidden);
        // Typing past the right edge wraps onto a new row instead of scrolling
        // the line sideways, so the text stays anchored at the left border.
        textarea.set_wrap_mode(WrapMode::WordOrGlyph);
        Self { textarea }
    }

    /// Creates a composer pre-filled with text (tests, history recall).
    pub fn with_text(text: &str) -> Self {
        let mut composer = Self::new();
        composer.textarea.insert_str(text);
        composer
    }

    /// Replaces the composer contents (skill picker completion).
    pub fn set_text(&mut self, text: &str) {
        self.textarea = Self::new().textarea;
        self.textarea.insert_str(text);
    }

    /// Handles one key event.
    ///
    /// Shift+Enter inserts a newline; Enter submits and clears the composer.
    pub fn handle_key(&mut self, key: KeyEvent) -> ComposerAction {
        if key.kind == KeyEventKind::Release {
            return ComposerAction::Handled;
        }

        if key.code == KeyCode::Enter {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                self.textarea.insert_newline();
                return ComposerAction::Handled;
            }
            return ComposerAction::Submit(self.take_text());
        }

        self.textarea.input(Input::from(key));
        ComposerAction::Handled
    }

    /// Inserts pasted text (bracketed paste).
    pub fn insert_text(&mut self, text: &str) {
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

    /// Takes the current text, resetting the composer.
    pub fn take_text(&mut self) -> String {
        let text = self.text();
        self.textarea = Self::new().textarea;
        text
    }

    /// The current plain text, without a trailing newline.
    pub fn text(&self) -> String {
        self.textarea.lines().join("\n")
    }

    /// Whether the composer is empty.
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

    /// The textarea widget for rendering.
    pub fn textarea(&self) -> &TextArea<'static> {
        &self.textarea
    }

    /// Mutable access to the underlying textarea.
    pub fn textarea_mut(&mut self) -> &mut TextArea<'static> {
        &mut self.textarea
    }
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
    fn replace_before_cursor_swaps_the_query_for_a_path() {
        let mut composer = Composer::with_text("see @src/ma");
        composer.replace_before_cursor("@src/ma".chars().count(), "@src/main.rs ");
        assert_eq!(composer.text(), "see @src/main.rs ");
        assert_eq!(composer.line_before_cursor(), "see @src/main.rs ");
    }
}
