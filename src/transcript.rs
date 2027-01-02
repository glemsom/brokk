//! Append-only transcript file: writer, tolerant reader, and turn-resume scan.
//!
//! See `docs/architecture/core-types.md` (`transcript.rs`) for the contract.

use std::path::Path;

use crate::error::{Error, Result};
use crate::session::TranscriptEvent;
use crate::state_file::append_owner_only;

pub const TRANSCRIPT_FILE: &str = "transcript.jsonl";

/// One unparseable transcript line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalformedLine {
    pub line: usize,
    pub error: String,
}

/// Appends one event as a single JSON line through the hardened state writer.
pub fn append(path: &Path, event: &TranscriptEvent) -> Result<()> {
    let mut line = serde_json::to_string(event).map_err(|source| {
        Error::other(format!("failed to serialize transcript event: {source}"))
    })?;
    line.push('\n');
    append_owner_only(path, line.as_bytes())?;
    Ok(())
}

/// Reads parseable events and malformed lines from a transcript file.
///
/// A missing file is an empty transcript; blank lines are skipped and
/// malformed lines are reported with their 1-based line number.
pub fn read(path: &Path) -> Result<(Vec<TranscriptEvent>, Vec<MalformedLine>)> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Vec::new()));
        }
        Err(error) => return Err(error.into()),
    };

    let mut events = Vec::new();
    let mut malformed = Vec::new();
    for (index, line) in contents.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<TranscriptEvent>(line) {
            Ok(event) => events.push(event),
            Err(error) => malformed.push(MalformedLine {
                line: index + 1,
                error: error.to_string(),
            }),
        }
    }
    Ok((events, malformed))
}

/// The next turn index after the highest recorded turn in a transcript.
///
/// Unreadable or empty transcripts resume at `0`; legacy lines without a
/// `turn` field parse as turn `0`, and malformed lines are skipped.
pub fn next_turn(path: &Path) -> u64 {
    let Ok((events, _)) = read(path) else {
        return 0;
    };
    let Some(max) = events.iter().map(TranscriptEvent::turn).max() else {
        return 0;
    };
    max + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_and_read_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(TRANSCRIPT_FILE);
        let user = TranscriptEvent::user_message("hello");
        let notice = TranscriptEvent::notice("note");

        append(&path, &user).unwrap();
        append(&path, &notice).unwrap();

        let (events, malformed) = read(&path).unwrap();
        assert_eq!(events, vec![user, notice]);
        assert!(malformed.is_empty());
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents.lines().count(), 2);
        assert!(contents.ends_with('\n'));
    }

    #[test]
    fn read_missing_file_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let (events, malformed) = read(&tmp.path().join(TRANSCRIPT_FILE)).unwrap();
        assert!(events.is_empty());
        assert!(malformed.is_empty());
    }

    #[test]
    fn read_skips_blank_lines_and_numbers_malformed_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(TRANSCRIPT_FILE);
        let event = TranscriptEvent::user_message("ok");
        let bad = "{bad json}";
        let contents = format!(
            "\n{}\n   \n{}\n",
            serde_json::to_string(&event).unwrap(),
            bad
        );
        std::fs::write(&path, contents).unwrap();

        let (events, malformed) = read(&path).unwrap();
        assert_eq!(events, vec![event]);
        assert_eq!(malformed.len(), 1);
        assert_eq!(malformed[0].line, 4);
        let expected = serde_json::from_str::<TranscriptEvent>(bad)
            .unwrap_err()
            .to_string();
        assert_eq!(malformed[0].error, expected);
    }

    #[test]
    fn next_turn_handles_missing_malformed_and_legacy_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(TRANSCRIPT_FILE);

        assert_eq!(next_turn(&path), 0);

        let legacy = r#"{"type":"user_message","ts":"2026-12-12T10:00:00.000Z","content":"old"}"#;
        std::fs::write(&path, format!("{legacy}\n")).unwrap();
        assert_eq!(next_turn(&path), 1);

        let turn_five =
            r#"{"type":"notice","ts":"2026-12-12T10:01:00.000Z","turn":5,"message":"five"}"#;
        std::fs::write(&path, format!("{legacy}\n{{not json\n{turn_five}\n")).unwrap();
        assert_eq!(next_turn(&path), 6);

        std::fs::write(&path, "\n{not json\n").unwrap();
        assert_eq!(next_turn(&path), 0);
    }
}
