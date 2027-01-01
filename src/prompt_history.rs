//! Persisted prompt history: JSON Lines at
//! `$XDG_STATE_HOME/brokk/prompt-history.jsonl` (fallback
//! `~/.local/state/brokk/prompt-history.jsonl`).
//!
//! One `{"text":"..."}` object per line, oldest first. Appends deduplicate
//! against the newest entry and every write rewrites the file capped, so a
//! single-process history never grows past [`MAX_ENTRIES`].

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Owner-only permissions for the history file; prompts are user content.
const FILE_MODE: u32 = 0o600;

/// Entries kept after every load or write; the newest survive.
const MAX_ENTRIES: usize = 50;
/// Load yields an empty history for files past this size, bounding a
/// corrupted or abandoned file.
const MAX_LOAD_BYTES: u64 = 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Entry {
    text: String,
}

/// Prompt history, oldest first, backed by a JSON Lines file.
#[derive(Default)]
pub struct PromptHistory {
    entries: Vec<String>,
}

impl PromptHistory {
    /// Loads the default process history (missing file = empty).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn load() -> Self {
        Self::load_from(&Self::history_path())
    }
}

impl PromptHistory {
    #[cfg_attr(not(test), allow(dead_code))]
    fn load_from(path: &Path) -> Self {
        let Ok(metadata) = std::fs::metadata(path) else {
            return Self::default();
        };
        if metadata.len() > MAX_LOAD_BYTES {
            return Self::default();
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let entries = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str::<Entry>(line).ok())
            .map(|entry| entry.text)
            .collect();
        Self { entries }
    }

    fn history_path() -> PathBuf {
        let state = dirs::state_dir()
            .or_else(|| dirs::home_dir().map(|home| home.join(".local/state")))
            .unwrap_or_else(|| PathBuf::from(".local/state"));
        state.join("brokk").join("prompt-history.jsonl")
    }

    /// Builds a history from entries without touching the file (composer
    /// recall tests inject entries directly).
    #[cfg(test)]
    pub(crate) fn for_test(entries: Vec<String>) -> Self {
        Self { entries }
    }

    /// The entries, oldest first.
    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    /// Appends `text`, skipping when it repeats the newest entry, then
    /// persists the capped history. Write failures surface through the result;
    /// callers must log and keep running rather than abort.
    pub fn record(&mut self, text: &str) -> std::io::Result<()> {
        self.record_to(text, &Self::history_path())
    }

    fn record_to(&mut self, text: &str, path: &Path) -> std::io::Result<()> {
        if text.is_empty() || self.entries.last().is_some_and(|last| last == text) {
            return Ok(());
        }
        self.entries.push(text.to_string());
        if self.entries.len() > MAX_ENTRIES {
            let excess = self.entries.len() - MAX_ENTRIES;
            self.entries.drain(0..excess);
        }
        self.save_to(path)
    }

    fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut bytes = String::new();
        for text in &self.entries {
            let entry = Entry { text: text.clone() };
            // A String always serializes to valid JSON; fall back to an
            // escaped shell of the value if serialization ever fails.
            bytes.push_str(
                &serde_json::to_string(&entry).unwrap_or_else(|_| "{\"text\":\"\"}".to_string()),
            );
            bytes.push('\n');
        }
        atomic_write(path, bytes.as_bytes())
    }
}

/// Writes `bytes` to `path` as owner-only 0600 through a sibling temp file and
/// atomic rename, refusing a target that is a symlink, not a regular file, or
/// owned by someone else (same hardening as the session state files).
fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    validate_target(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no parent"))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("prompt-history");
    let temp = parent.join(format!(".{name}.tmp-{}", Uuid::now_v7()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp)?;
        file.write_all(bytes)?;
        drop(file);
        validate_target(path)?;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Refuses an existing target that is a symlink, non-regular, or not ours.
fn validate_target(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            let file_type = metadata.file_type();
            if file_type.is_symlink() || !file_type.is_file() {
                return Err(refuse(path, "target is not a regular file"));
            }
            if metadata.uid() != current_uid() {
                return Err(refuse(path, "target is not owned by the current user"));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn refuse(path: &Path, reason: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "refusing to write prompt history {}: {reason}",
            path.display()
        ),
    )
}

fn current_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_from_a_missing_file_yields_an_empty_history() {
        let dir = tempfile::tempdir().unwrap();
        let history = PromptHistory::load_from(&dir.path().join("prompt-history.jsonl"));
        assert!(history.entries().is_empty());
    }

    #[test]
    fn load_skips_malformed_lines_and_keeps_the_valid_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prompt-history.jsonl");
        std::fs::write(
            &path,
            "{\"text\":\"first\"}\nnot json\n{\"text\":\"second\"}\n{\"nope\":1}\n",
        )
        .unwrap();

        let history = PromptHistory::load_from(&path);

        assert_eq!(history.entries(), ["first", "second"]);
    }

    #[test]
    fn record_caps_the_stored_file_at_fifty_entries_keeping_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prompt-history.jsonl");
        let mut history = PromptHistory {
            entries: (0..50).map(|index| format!("p{index}")).collect(),
        };

        let _ = history.record_to("newest", &path);

        assert_eq!(history.entries().len(), MAX_ENTRIES);
        assert_eq!(history.entries().first().unwrap(), "p1");
        assert_eq!(history.entries().last().unwrap(), "newest");
        assert_eq!(PromptHistory::load_from(&path).entries(), history.entries());
    }

    #[test]
    fn record_skips_a_prompt_identical_to_the_newest_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prompt-history.jsonl");
        let mut history = PromptHistory {
            entries: vec!["same".to_string()],
        };

        // The file does not exist yet; the dedup skip must not create one.
        let _ = history.record_to("same", &path);

        assert_eq!(history.entries(), ["same"]);
        assert!(!path.exists());
    }

    #[test]
    fn record_writes_json_lines_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prompt-history.jsonl");
        let mut history = PromptHistory::default();

        let _ = history.record_to("first", &path);
        let _ = history.record_to("second", &path);

        let stored = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = stored.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "{\"text\":\"first\"}");
        assert_eq!(lines[1], "{\"text\":\"second\"}");
        assert_eq!(
            PromptHistory::load_from(&path).entries(),
            ["first", "second"]
        );
    }

    #[test]
    fn load_yields_an_empty_history_when_the_file_exceeds_the_size_bound() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prompt-history.jsonl");
        let big = "x".repeat((MAX_LOAD_BYTES + 1) as usize);
        std::fs::write(&path, big).unwrap();

        let history = PromptHistory::load_from(&path);

        assert!(history.entries().is_empty());
    }

    #[test]
    fn a_recorded_history_file_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prompt-history.jsonl");
        let mut history = PromptHistory::default();

        history.record_to("secret", &path).unwrap();

        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
