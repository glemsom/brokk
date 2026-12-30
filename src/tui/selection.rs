//! Drag-selection over the main transcript and plain-text extraction.
//!
//! Brokk never parses ANSI to copy: the transcript is already a list of
//! structured spans, so the renderer keeps the exact plain rows it drew. A
//! selection is a pair of `(row, column)` positions in that rendered row
//! space, and [`selected_text`] joins the selected row segments according to
//! each row's [`WrapJoin`] metadata so soft wraps are reconstructed without
//! inserting hard newlines.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// How a rendered row joins the row immediately before it when both rows are
/// selected for copy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WrapJoin {
    /// A real line break: separate logical lines (paragraphs, code, prompts,
    /// separate tool output lines).
    #[default]
    Hard,
    /// A soft word wrap where the breaking space was dropped.
    Space,
    /// A soft wrap with no separator: a split inside a rendered markdown line
    /// or an overlong word.
    None,
}

/// A character position in the rendered transcript: row index plus terminal
/// column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    pub row: usize,
    pub col: usize,
}

impl Position {
    pub const fn new(row: usize, col: usize) -> Self {
        Self { row, col }
    }
}

/// Drag-selection state, in absolute rendered-row coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Selection {
    pub anchor: Option<Position>,
    pub head: Option<Position>,
    pub dragging: bool,
}

impl Selection {
    pub fn start(&mut self, pos: Position) {
        self.anchor = Some(pos);
        self.head = Some(pos);
        self.dragging = true;
    }

    /// Moves the head while dragging.
    pub fn drag_to(&mut self, pos: Position) {
        if self.dragging {
            self.head = Some(pos);
        }
    }

    /// Finishes the drag and clears the "held" flag.
    pub fn finish(&mut self) {
        self.dragging = false;
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// The ordered `(start, end)` pair, if a selection exists.
    pub fn bounds(&self) -> Option<(Position, Position)> {
        let (anchor, head) = (self.anchor?, self.head?);
        Some(if anchor <= head {
            (anchor, head)
        } else {
            (head, anchor)
        })
    }

    /// Whether the selection covers at least one cell.
    pub fn is_empty(&self) -> bool {
        match self.bounds() {
            Some((start, end)) => start == end,
            None => true,
        }
    }

    /// Whether the cell at `row`/`col` is inside the selection.
    ///
    /// The end position is exclusive in the column dimension, matching
    /// [`selected_text`].
    pub fn contains(&self, row: usize, col: usize) -> bool {
        let Some((start, end)) = self.bounds() else {
            return false;
        };
        if row < start.row || row > end.row {
            return false;
        }
        if row == start.row && col < start.col {
            return false;
        }
        if row == end.row && col >= end.col {
            return false;
        }
        true
    }
}

/// Returns the text of a rendered row between two terminal columns.
///
/// Columns are display columns (emoji and wide characters count as two), so a
/// selection copies exactly what the user sees.
fn row_segment(line: &str, start_col: usize, end_col: usize) -> String {
    let mut out = String::new();
    let mut col = 0usize;
    for grapheme in line.graphemes(true) {
        let width = grapheme.width();
        if col >= start_col && col < end_col {
            out.push_str(grapheme);
        }
        col += width;
    }
    out
}

fn join_separator(join: WrapJoin) -> &'static str {
    match join {
        WrapJoin::Hard => "\n",
        WrapJoin::Space => " ",
        WrapJoin::None => "",
    }
}

fn row_join(joins: &[WrapJoin], row_index: usize) -> WrapJoin {
    joins.get(row_index).copied().unwrap_or_default()
}

/// Joins every rendered row using its wrap metadata.
pub fn joined_text(rows: &[String], joins: &[WrapJoin]) -> String {
    let mut out = String::new();
    for (row_index, line) in rows.iter().enumerate() {
        if row_index > 0 {
            out.push_str(join_separator(row_join(joins, row_index)));
        }
        out.push_str(line);
    }
    out
}

/// Joins the non-blank span of rendered rows with their wrap metadata,
/// returning the text and the number of rendered rows it covers. Leading and
/// trailing whitespace-only rows are dropped; interior blank rows stay.
pub fn trimmed_joined_text(rows: &[String], joins: &[WrapJoin]) -> Option<(String, usize)> {
    let first = rows.iter().position(|row| !row.trim().is_empty())?;
    let last = rows.iter().rposition(|row| !row.trim().is_empty())?;
    let end = last + 1;
    let row_joins = joins.get(first..end).unwrap_or(&[]);
    Some((joined_text(&rows[first..end], row_joins), end - first))
}

pub fn selected_text(rows: &[String], joins: &[WrapJoin], selection: &Selection) -> String {
    let Some((start, end)) = selection.bounds() else {
        return String::new();
    };
    if rows.is_empty() || start.row >= rows.len() {
        return String::new();
    }

    let last_row = end.row.min(rows.len() - 1);
    let mut out = Vec::new();
    for (row_index, line) in rows.iter().enumerate().take(last_row + 1).skip(start.row) {
        let start_col = if row_index == start.row { start.col } else { 0 };
        let end_col = if row_index == end.row {
            end.col
        } else {
            usize::MAX
        };
        out.push((row_index, row_segment(line, start_col, end_col)));
    }
    let Some(first) = out.iter().position(|(_, line)| !line.trim().is_empty()) else {
        return String::new();
    };
    let last = out
        .iter()
        .rposition(|(_, line)| !line.trim().is_empty())
        .unwrap_or(first);
    let mut text = String::new();
    for (position, (row_index, segment)) in out[first..=last].iter().enumerate() {
        if position > 0 {
            text.push_str(join_separator(row_join(joins, *row_index)));
        }
        text.push_str(segment);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected_text(rows: &[String], selection: &Selection) -> String {
        let joins = vec![WrapJoin::Hard; rows.len()];
        super::selected_text(rows, &joins, selection)
    }

    fn rows() -> Vec<String> {
        vec![
            "alpha beta".to_string(),
            "second row".to_string(),
            "third".to_string(),
        ]
    }

    fn selection(anchor: (usize, usize), head: (usize, usize)) -> Selection {
        Selection {
            anchor: Some(Position::new(anchor.0, anchor.1)),
            head: Some(Position::new(head.0, head.1)),
            dragging: false,
        }
    }

    #[test]
    fn copies_a_partial_single_row() {
        let text = selected_text(&rows(), &selection((0, 6), (0, 10)));
        assert_eq!(text, "beta");
    }

    #[test]
    fn copies_multiple_rows_including_partial_edges() {
        let text = selected_text(&rows(), &selection((0, 6), (1, 6)));
        assert_eq!(text, "beta\nsecond");
    }

    #[test]
    fn handles_a_backwards_drag() {
        let text = selected_text(&rows(), &selection((1, 6), (0, 6)));
        assert_eq!(text, "beta\nsecond");
    }

    #[test]
    fn full_row_selection_has_no_trailing_padding() {
        let text = selected_text(&rows(), &selection((2, 0), (2, 5)));
        assert_eq!(text, "third");
    }

    #[test]
    fn wide_characters_use_display_columns() {
        let rows = vec!["a🦀b".to_string()];
        // 🦀 occupies columns 1..3.
        let text = selected_text(&rows, &selection((0, 1), (0, 3)));
        assert_eq!(text, "🦀");
    }

    #[test]
    fn combining_marks_stay_attached_to_their_base() {
        let rows = vec!["ae\u{301}b".to_string()];
        // e + combining acute starts at column 1 and occupies one cell.
        assert_eq!(selected_text(&rows, &selection((0, 1), (0, 2))), "e\u{301}");
        assert_eq!(selected_text(&rows, &selection((0, 0), (0, 1))), "a");
    }

    #[test]
    fn zwj_emoji_is_never_split() {
        let family = "👨‍👩‍👧‍👦";
        let rows = vec![format!("a{family}b")];
        // The whole family cluster starts at column 1 and occupies two cells.
        assert_eq!(selected_text(&rows, &selection((0, 1), (0, 3))), family);
        assert_eq!(
            selected_text(&rows, &selection((0, 0), (0, 3))),
            format!("a{family}")
        );
    }

    #[test]
    fn trims_leading_and_trailing_blank_rows_but_keeps_interior_and_indentation() {
        let rows = vec![
            "".to_string(),
            "  ".to_string(),
            "  alpha  ".to_string(),
            "".to_string(),
            "beta".to_string(),
            " ".to_string(),
        ];
        let text = selected_text(&rows, &selection((0, 0), (5, 1)));
        assert_eq!(text, "  alpha  \n\nbeta");
        assert_eq!(selected_text(&rows, &selection((1, 0), (1, 2))), "");
    }

    #[test]
    fn empty_selection_yields_no_text() {
        assert_eq!(selected_text(&rows(), &Selection::default()), "");
        assert_eq!(selected_text(&rows(), &selection((1, 2), (1, 2))), "");
    }

    #[test]
    fn out_of_range_rows_are_clamped_without_panicking() {
        let text = selected_text(&rows(), &selection((2, 0), (99, 0)));
        assert_eq!(text, "third");
    }

    #[test]
    fn contains_tracks_the_selection_rectangle() {
        let sel = selection((0, 6), (1, 6));
        assert!(sel.contains(0, 8));
        assert!(sel.contains(1, 0));
        assert!(!sel.contains(0, 2));
        assert!(!sel.contains(2, 0));
    }

    #[test]
    fn joins_soft_wrapped_rows_with_space_or_nothing() {
        let rows = vec!["hello".to_string(), "world".to_string(), "!".to_string()];
        let joins = vec![WrapJoin::Hard, WrapJoin::Space, WrapJoin::None];
        let text = super::selected_text(&rows, &joins, &selection((0, 0), (2, 1)));
        assert_eq!(text, "hello world!");

        let rows = vec!["abc".to_string(), "def".to_string()];
        let joins = vec![WrapJoin::Hard, WrapJoin::None];
        assert_eq!(
            super::selected_text(&rows, &joins, &selection((0, 0), (1, 3))),
            "abcdef"
        );
    }

    #[test]
    fn hard_joins_and_interior_blank_rows_are_preserved() {
        let rows = vec![
            "alpha".to_string(),
            "".to_string(),
            "beta".to_string(),
            "gamma".to_string(),
        ];
        let joins = vec![
            WrapJoin::Hard,
            WrapJoin::Hard,
            WrapJoin::Hard,
            WrapJoin::Hard,
        ];
        let text = super::selected_text(&rows, &joins, &selection((0, 0), (3, 5)));
        assert_eq!(text, "alpha\n\nbeta\ngamma");
    }

    #[test]
    fn partial_first_and_last_rows_keep_join_rules_for_interior_breaks() {
        let rows = vec![
            "abcdef".to_string(),
            "ghijkl".to_string(),
            "mnopqr".to_string(),
        ];
        let joins = vec![WrapJoin::Hard, WrapJoin::Space, WrapJoin::None];
        let text = super::selected_text(&rows, &joins, &selection((0, 2), (2, 3)));
        assert_eq!(text, "cdef ghijklmno");

        // A selection that starts on a continuation row never gains a leading
        // separator from that row's join to the unselected row above it.
        assert_eq!(
            super::selected_text(&rows, &joins, &selection((1, 0), (1, 6))),
            "ghijkl"
        );
    }

    #[test]
    fn trimmed_joined_text_drops_outer_blanks_and_keeps_interior_wraps() {
        let rows = vec![
            "".to_string(),
            "  ".to_string(),
            "hello".to_string(),
            "world".to_string(),
            "".to_string(),
            "next".to_string(),
            " ".to_string(),
        ];
        let joins = vec![
            WrapJoin::Hard,
            WrapJoin::Hard,
            WrapJoin::Hard,
            WrapJoin::Space,
            WrapJoin::Hard,
            WrapJoin::Hard,
            WrapJoin::Hard,
        ];
        assert_eq!(
            trimmed_joined_text(&rows, &joins),
            Some(("hello world\n\nnext".to_string(), 4))
        );
        assert_eq!(
            trimmed_joined_text(&["".to_string(), " ".to_string()], &[]),
            None
        );
    }

    #[test]
    fn hard_rows_default_when_join_metadata_is_missing() {
        let rows = vec!["one".to_string(), "two".to_string()];
        assert_eq!(
            super::selected_text(&rows, &[], &selection((0, 0), (1, 3))),
            "one\ntwo"
        );
        assert_eq!(joined_text(&rows, &[]), "one\ntwo");
    }
}
