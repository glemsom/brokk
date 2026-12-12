//! Drag-selection over the main transcript and plain-text extraction.
//!
//! Brokk never parses ANSI to copy: the transcript is already a list of
//! structured spans, so the renderer keeps the exact plain rows it drew. A
//! selection is a pair of `(row, column)` positions in that rendered row
//! space, and [`selected_text`] joins the selected row segments with `\n`.

use unicode_width::UnicodeWidthChar;

/// A character position in the rendered transcript: row index plus terminal
/// column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    /// Zero-based row in the rendered transcript.
    pub row: usize,
    /// Zero-based terminal column.
    pub col: usize,
}

impl Position {
    /// Creates a position.
    pub const fn new(row: usize, col: usize) -> Self {
        Self { row, col }
    }
}

/// Drag-selection state, in absolute rendered-row coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Selection {
    /// Where the drag started.
    pub anchor: Option<Position>,
    /// The current drag point.
    pub head: Option<Position>,
    /// Whether the button is still held.
    pub dragging: bool,
}

impl Selection {
    /// Starts a new selection at `pos`.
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

    /// Clears the selection.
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
    for ch in line.chars() {
        let width = ch.width().unwrap_or(0);
        if col >= start_col && col < end_col {
            out.push(ch);
        }
        col += width;
        if col > end_col {
            break;
        }
    }
    out
}

/// Extracts the plain text for a selection from the rendered rows.
pub fn selected_text(rows: &[String], selection: &Selection) -> String {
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
        out.push(row_segment(line, start_col, end_col));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
