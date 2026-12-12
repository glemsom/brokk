//! File logging for warnings and diagnostics.
//!
//! The TUI owns stdout, so `tracing` output cannot go there. The binary installs
//! a plain (non-ANSI) file writer under the Brokk state directory once at
//! startup; malformed skill files and failed transcript writes then become
//! visible in `~/.local/state/brokk/brokk.log` (or `$XDG_STATE_HOME`).

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The log file name inside the Brokk state directory.
pub const LOG_FILE: &str = "brokk.log";

/// A shared append-only file writer usable by `tracing-subscriber`.
///
/// Cloning shares the same file handle, so the guard returned by [`init`] keeps
/// the log open for the process lifetime.
#[derive(Clone)]
pub struct LogWriter {
    file: Arc<Mutex<File>>,
}

impl LogWriter {
    /// Opens (creating if needed) `<dir>/brokk.log` in append mode.
    pub fn open(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(LOG_FILE))?;
        Ok(Self {
            file: Arc::new(Mutex::new(file)),
        })
    }
}

impl Write for LogWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .flush()
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogWriter {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// The Brokk state directory (`$XDG_STATE_HOME/brokk`).
pub fn state_dir() -> PathBuf {
    dirs::state_dir()
        .unwrap_or_else(|| PathBuf::from(".local/state"))
        .join("brokk")
}

/// Installs the process-wide file subscriber.
///
/// Returns a guard that keeps the file handle alive. If another subscriber is
/// already installed (tests, embedding) or the file cannot be opened, logging
/// stays uninstalled rather than panicking: logging must never break startup.
pub fn init() -> Option<LogWriter> {
    let writer = LogWriter::open(&state_dir()).ok()?;
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(writer.clone())
        .try_init()
        .ok()?;
    Some(writer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warnings_are_appended_to_a_plain_file() {
        let dir = tempfile::tempdir().unwrap();
        let writer = LogWriter::open(dir.path()).unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(writer.clone())
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(
                path = "/tmp/project/.agents/skills/broken/SKILL.md",
                "malformed skill; skipping it"
            );
        });

        let text = std::fs::read_to_string(dir.path().join(LOG_FILE)).unwrap();
        assert!(text.contains("malformed skill; skipping it"), "{text}");
        assert!(text.contains("broken/SKILL.md"), "{text}");
        assert!(!text.contains('\u{1b}'), "ANSI escapes must be disabled");
    }
}
