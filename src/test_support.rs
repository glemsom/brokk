//! Shared test fixtures for token-sized history and archive assertions.

use std::path::PathBuf;

use crate::estimator::estimate_text_tokens;
use crate::session::Session;

/// Deterministic text estimated to contain at least `tokens` tokens.
pub(crate) fn text_with_tokens(tokens: usize) -> String {
    let line = "alpha beta gamma delta epsilon zeta eta theta iota kappa\n";
    let per_line = estimate_text_tokens(line).max(1);
    line.repeat(tokens.div_ceil(per_line))
}

/// A minimal valid task-focused compaction summary.
pub(crate) fn summary_text() -> String {
    "## Task state\nContinue the long task.\n\n## Findings\nEarlier work is summarized.\n\n## Artifacts and checkpoints\nNo new artifacts.\n\n## Next steps\nFinish the task.".to_string()
}

/// Session archive files in deterministic order.
pub(crate) fn archive_files(session: &Session) -> Vec<PathBuf> {
    let mut files = std::fs::read_dir(session.dir())
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("context.archive-"))
        })
        .collect::<Vec<_>>();
    files.sort();
    files
}
