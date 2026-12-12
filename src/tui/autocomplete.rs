//! `@` file/folder autocomplete for the composer.
//!
//! The picker walks the workspace with [`ignore::WalkBuilder`] — gitignore
//! aware, hidden files excluded, symlinks not followed — and fuzzy-matches the
//! relative paths with [`nucleo_matcher`], the same machinery Helix uses. The
//! walk happens once when the popup opens; typing afterwards only re-ranks the
//! cached entry list, so keystrokes never touch the filesystem.
//!
//! `/` skill matching lives in its own module and can reuse
//! [`FileIndex`]/[`Autocomplete`] only as a reference — this module owns the
//! `@` picker.

use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as MatcherConfig, Matcher, Utf32Str};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, HighlightSpacing, List, ListItem, ListState};
use ratatui::Frame;

use super::theme;

/// Maximum number of ranked results shown at once.
pub const RESULT_LIMIT: usize = 50;
/// Maximum number of popup rows (the list scrolls above this).
pub const MAX_POPUP_ROWS: usize = 10;
/// Safety cap for very large workspaces; the walk stops adding entries here.
pub const MAX_ENTRIES: usize = 50_000;

/// One file or directory discovered in the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Path relative to the workspace root, always `/`-separated.
    pub path: String,
    /// Whether this entry is a directory.
    pub is_dir: bool,
}

/// One fuzzy match returned by [`FileIndex::rank`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Relative path.
    pub path: String,
    /// Whether the match is a directory.
    pub is_dir: bool,
    /// Nucleo score (higher is better).
    pub score: u32,
}

/// The query found in the current composer line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    /// Character offset of the `@` on its line.
    pub start: usize,
    /// Text typed after the `@` (no whitespace).
    pub text: String,
}

/// Extracts an `@` query ending at the cursor from the current line.
///
/// The `@` must sit at a word boundary (start of line or after whitespace) and
/// the query must not contain whitespace — typing a space dismisses the popup.
pub fn extract_query(line_before_cursor: &str) -> Option<Query> {
    let line = line_before_cursor.rsplit('\n').next().unwrap_or_default();
    let at = line.rfind('@')?;
    if let Some(previous) = line[..at].chars().last() {
        if !previous.is_whitespace() {
            return None;
        }
    }
    let text = &line[at + 1..];
    if text.chars().any(char::is_whitespace) {
        return None;
    }
    Some(Query {
        start: line[..at].chars().count(),
        text: text.to_string(),
    })
}

/// A cached, gitignore-aware snapshot of workspace paths.
#[derive(Debug, Clone, Default)]
pub struct FileIndex {
    entries: Vec<FileEntry>,
}

impl FileIndex {
    /// Walks `root`, honoring `.gitignore`/global excludes and skipping hidden
    /// files. Walk errors are ignored entry-by-entry so one unreadable
    /// directory never breaks the picker.
    pub fn scan(root: &Path) -> Self {
        Self::scan_limited(root, MAX_ENTRIES)
    }

    /// Like [`scan`](Self::scan) with an explicit entry cap (tests, huge
    /// repositories).
    pub fn scan_limited(root: &Path, limit: usize) -> Self {
        let mut builder = WalkBuilder::new(root);
        builder
            .hidden(true)
            .follow_links(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .parents(true)
            .require_git(false);
        // A single thread keeps ordering deterministic and avoids spawning a
        // pool for a background-free UI action.
        builder.threads(1);

        let mut entries = Vec::new();
        for result in builder.build() {
            if entries.len() >= limit {
                break;
            }
            let Ok(entry) = result else { continue };
            if entry.depth() == 0 {
                continue;
            }
            let Ok(relative) = entry.path().strip_prefix(root) else {
                continue;
            };
            let Some(path) = relative.to_str().map(str::to_string) else {
                continue;
            };
            if path.is_empty() {
                continue;
            }
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            entries.push(FileEntry { path, is_dir });
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        entries.dedup_by(|a, b| a.path == b.path);
        Self { entries }
    }

    /// Builds an index directly (tests and future in-memory sources).
    pub fn from_entries(mut entries: Vec<FileEntry>) -> Self {
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Self { entries }
    }

    /// All cached entries.
    pub fn entries(&self) -> &[FileEntry] {
        &self.entries
    }

    /// Number of cached entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the workspace yielded no paths.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Ranks entries against `query` and returns at most `limit` matches.
    ///
    /// Scores come from nucleo with path separators treated as word
    /// boundaries. Ties break on shorter paths, then alphabetically, so
    /// results are stable for snapshots.
    pub fn rank(&self, query: &str, limit: usize) -> Vec<Match> {
        let query = query.trim();
        if query.is_empty() {
            return self
                .entries
                .iter()
                .take(limit)
                .map(|entry| Match {
                    path: entry.path.clone(),
                    is_dir: entry.is_dir,
                    score: 0,
                })
                .collect();
        }

        let mut matcher = Matcher::new(MatcherConfig::DEFAULT.match_paths());
        let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
        let mut buffer = Vec::new();
        let mut matches = Vec::new();
        for entry in &self.entries {
            let haystack = Utf32Str::new(&entry.path, &mut buffer);
            if let Some(score) = pattern.score(haystack, &mut matcher) {
                matches.push(Match {
                    path: entry.path.clone(),
                    is_dir: entry.is_dir,
                    score,
                });
            }
        }
        matches.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.path.len().cmp(&b.path.len()))
                .then_with(|| a.path.cmp(&b.path))
        });
        matches.truncate(limit);
        matches
    }
}

/// The live `@` picker state for one composer.
#[derive(Debug)]
pub struct Autocomplete {
    root: PathBuf,
    index: Option<FileIndex>,
    open: bool,
    query: String,
    start_col: usize,
    matches: Vec<Match>,
    selected: usize,
    scans: usize,
}

impl Autocomplete {
    /// Creates a closed picker rooted at the workspace.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            index: None,
            open: false,
            query: String::new(),
            start_col: 0,
            matches: Vec::new(),
            selected: 0,
            scans: 0,
        }
    }

    /// Workspace root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether the popup is showing.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Current query text (without the `@`).
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Character column of the `@` on the current line.
    pub fn start_col(&self) -> usize {
        self.start_col
    }

    /// Ranked matches, best first.
    pub fn matches_slice(&self) -> &[Match] {
        &self.matches
    }

    /// Index of the highlighted match.
    pub fn selected_index(&self) -> usize {
        self.selected
    }

    /// The highlighted match, if any.
    pub fn selected_match(&self) -> Option<&Match> {
        self.matches.get(self.selected)
    }

    /// How many workspace scans this picker has performed (cache/rescan
    /// tests and diagnostics).
    pub fn scan_count(&self) -> usize {
        self.scans
    }

    /// Hides the popup and drops the query.
    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.matches.clear();
        self.selected = 0;
        self.start_col = 0;
    }

    /// Recomputes the popup from the current line before the cursor.
    ///
    /// The first call after the popup opens scans the workspace; subsequent
    /// keystrokes reuse the cached index. Returns whether the popup is open.
    pub fn refresh(&mut self, line_before_cursor: &str) -> bool {
        let Some(query) = extract_query(line_before_cursor) else {
            self.close();
            return false;
        };

        if !self.open {
            self.index = Some(FileIndex::scan(&self.root));
            self.scans += 1;
            self.open = true;
            self.selected = 0;
        }
        if query.text != self.query {
            self.selected = 0;
        }
        self.query = query.text;
        self.start_col = query.start;
        self.matches = self
            .index
            .as_ref()
            .map(|index| index.rank(&self.query, RESULT_LIMIT))
            .unwrap_or_default();
        true
    }

    /// Moves the highlight by `delta`, wrapping around the match list.
    pub fn move_selection(&mut self, delta: isize) {
        if self.matches.is_empty() {
            return;
        }
        let len = self.matches.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
    }

    /// Accepts the highlighted match, returning `(start_col, path)`.
    ///
    /// The caller replaces the `@query` ending at the cursor with the path.
    pub fn accept(&mut self) -> Option<(usize, String)> {
        let chosen = self.selected_match()?.path.clone();
        let start = self.start_col;
        self.close();
        Some((start, chosen))
    }

    /// Area for the popup, anchored above `anchor` (the composer input).
    pub fn popup_area(&self, anchor: Rect) -> Rect {
        let rows = self.matches.len().clamp(1, MAX_POPUP_ROWS) as u16;
        let height = (rows + 2).min(anchor.y);
        let width = anchor.width.min(72);
        Rect::new(anchor.x, anchor.y.saturating_sub(height), width, height)
    }

    /// Draws the popup above the composer, if open.
    ///
    /// `highlight` is chosen by the caller because the popup can sit over pixel
    /// chrome. Kitty draws a negative-z card above cell backgrounds but below
    /// glyphs, so a selected-row fill is invisible there; the caller passes a
    /// foreground-only style in that case so the highlighted file stays legible.
    pub fn render(&self, frame: &mut Frame<'_>, anchor: Rect, highlight: Style) {
        if !self.open {
            return;
        }
        let area = self.popup_area(anchor);
        if area.width < 12 || area.height < 3 {
            return;
        }
        frame.render_widget(Clear, area);

        let title = Line::from(vec![
            Span::styled(" @ files ", theme::accent_bold()),
            Span::styled(
                format!("{} · {} matches ", self.query, self.matches.len()),
                theme::muted(),
            ),
        ]);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::border())
            .style(theme::elevated())
            .title(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let items: Vec<ListItem<'static>> = if self.matches.is_empty() {
            vec![ListItem::new(Line::from(Span::styled(
                "  no matches — keep typing or Esc to close",
                theme::muted(),
            )))]
        } else {
            self.matches
                .iter()
                .map(|entry| {
                    let icon = if entry.is_dir { "📁" } else { "📄" };
                    let name = if entry.is_dir {
                        format!("{}/", entry.path)
                    } else {
                        entry.path.clone()
                    };
                    // Surface-free styles: the list paints the row's surface,
                    // and a background carried by a span would override it.
                    let name_style = if entry.is_dir {
                        theme::accent()
                    } else {
                        theme::body()
                    };
                    ListItem::new(Line::from(vec![
                        Span::styled(format!("  {icon} "), theme::muted()),
                        Span::styled(name, name_style),
                    ]))
                })
                .collect()
        };

        let list = List::new(items)
            .style(theme::elevated())
            // `Always` reserves the highlight symbol's width on every row, so
            // unselected rows line up with the selected one instead of sitting
            // one cell to the right of it.
            .highlight_spacing(HighlightSpacing::Always)
            .highlight_style(highlight)
            .highlight_symbol("▸ ");
        let mut state = ListState::default();
        state.select(Some(
            self.selected.min(self.matches.len().saturating_sub(1)),
        ));
        frame.render_stateful_widget(list, inner, &mut state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join(".gitignore"), "ignored.txt\nbuild/\n").unwrap();
        fs::create_dir_all(dir.path().join("src/tui")).unwrap();
        fs::create_dir_all(dir.path().join("build")).unwrap();
        fs::create_dir_all(dir.path().join(".hidden")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(dir.path().join("src/tui/mod.rs"), "").unwrap();
        fs::write(dir.path().join("README.md"), "# repo").unwrap();
        fs::write(dir.path().join("ignored.txt"), "nope").unwrap();
        fs::write(dir.path().join("build/artifact.rs"), "nope").unwrap();
        fs::write(dir.path().join(".hidden/secret.rs"), "nope").unwrap();
        dir
    }

    fn paths(index: &FileIndex) -> Vec<String> {
        index.entries().iter().map(|e| e.path.clone()).collect()
    }

    #[test]
    fn query_is_detected_at_a_word_boundary() {
        let query = extract_query("look at @src/tu").unwrap();
        assert_eq!(query.text, "src/tu");
        assert_eq!(query.start, 8);

        let query = extract_query("@src").unwrap();
        assert_eq!(query.text, "src");
        assert_eq!(query.start, 0);

        let query = extract_query("one\n@src/ma").unwrap();
        assert_eq!(query.text, "src/ma");
        assert_eq!(query.start, 0);
    }

    #[test]
    fn query_dismisses_on_whitespace_escape_and_mid_word_at() {
        assert!(extract_query("email a@b").is_none());
        assert!(extract_query("hello @foo bar").is_none());
        assert!(extract_query("hello @foo-bar").is_some());
        assert!(extract_query("no marker").is_none());
    }

    #[test]
    fn walk_is_gitignore_aware_and_keeps_nested_entries() {
        let dir = repo();
        let index = FileIndex::scan(dir.path());
        let paths = paths(&index);

        assert!(paths.contains(&"src/main.rs".to_string()), "{paths:?}");
        assert!(paths.contains(&"src/tui/mod.rs".to_string()), "{paths:?}");
        assert!(paths.contains(&"src/tui".to_string()), "{paths:?}");
        assert!(paths.contains(&"README.md".to_string()), "{paths:?}");
        assert!(!paths.contains(&"ignored.txt".to_string()), "{paths:?}");
        assert!(!paths.iter().any(|p| p.starts_with("build/")), "{paths:?}");
        assert!(!paths.iter().any(|p| p.starts_with(".hidden")), "{paths:?}");
        assert!(
            !paths.iter().any(|p| p == ".git" || p.starts_with(".git/")),
            "{paths:?}"
        );
    }

    #[test]
    fn rank_puts_the_best_fuzzy_match_first() {
        let dir = repo();
        let index = FileIndex::scan(dir.path());

        let ranked = index.rank("main", RESULT_LIMIT);
        assert_eq!(ranked.first().map(|m| m.path.as_str()), Some("src/main.rs"));

        let ranked = index.rank("tui", RESULT_LIMIT);
        assert!(
            ranked.iter().any(|m| m.path == "src/tui" && m.is_dir),
            "{ranked:?}"
        );
        assert!(
            ranked.iter().any(|m| m.path == "src/tui/mod.rs"),
            "{ranked:?}"
        );

        let ranked = index.rank("readme", RESULT_LIMIT);
        assert_eq!(ranked.first().map(|m| m.path.as_str()), Some("README.md"));
        assert!(ranked.len() <= RESULT_LIMIT);
    }

    #[test]
    fn rank_ties_are_stable_and_empty_query_lists_entries() {
        let index = FileIndex::from_entries(vec![
            FileEntry {
                path: "b.rs".to_string(),
                is_dir: false,
            },
            FileEntry {
                path: "a.rs".to_string(),
                is_dir: false,
            },
        ]);
        let ranked = index.rank("", RESULT_LIMIT);
        assert_eq!(
            ranked.iter().map(|m| m.path.as_str()).collect::<Vec<_>>(),
            vec!["a.rs", "b.rs"]
        );
    }

    #[test]
    fn popup_scan_is_cached_until_reopened() {
        let dir = repo();
        let mut picker = Autocomplete::new(dir.path());

        assert!(picker.refresh("see @src/ma"));
        assert_eq!(picker.scan_count(), 1);
        assert!(picker
            .matches_slice()
            .iter()
            .any(|m| m.path == "src/main.rs"));

        // Typing more re-ranks the cached list without touching the disk.
        assert!(picker.refresh("see @src/mai"));
        assert_eq!(picker.scan_count(), 1);

        // A new file appears while the popup is open: not visible yet.
        fs::write(dir.path().join("src/magic.rs"), "").unwrap();
        assert!(picker.refresh("see @magic"));
        assert_eq!(picker.scan_count(), 1);
        assert!(!picker
            .matches_slice()
            .iter()
            .any(|m| m.path == "src/magic.rs"));

        // Reopening rescans.
        picker.close();
        assert!(picker.refresh("see @magic"));
        assert_eq!(picker.scan_count(), 2);
        assert!(picker
            .matches_slice()
            .iter()
            .any(|m| m.path == "src/magic.rs"));
    }

    #[test]
    fn selection_wraps_and_accept_returns_the_query_start() {
        let dir = repo();
        let mut picker = Autocomplete::new(dir.path());
        assert!(picker.refresh("@src"));
        assert!(picker.matches_slice().len() >= 2);

        picker.move_selection(-1);
        assert_eq!(picker.selected_index(), picker.matches_slice().len() - 1);
        picker.move_selection(1);
        assert_eq!(picker.selected_index(), 0);

        let expected = picker.matches_slice()[0].path.clone();
        let (start, path) = picker.accept().unwrap();
        assert_eq!(start, 0);
        assert_eq!(path, expected);
        assert!(!picker.is_open());
    }
}
