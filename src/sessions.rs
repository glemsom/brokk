//! Session discovery, transcript inspection, and tool-call verification.
//!
//! See `docs/architecture.md` (`sessions.rs`) for the reader/verifier contract.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::error::{Error, Result};
use crate::session::{Session, SessionMeta, TranscriptEvent};

const TRANSCRIPT_FILE: &str = "transcript.jsonl";

/// Summary of one indexed session directory.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSummary {
    pub id: String,
    pub dir: PathBuf,
    pub meta: Option<SessionMeta>,
    pub event_count: usize,
    pub malformed_lines: usize,
    pub last_timestamp: Option<String>,
}

/// One unparseable transcript line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalformedLine {
    pub line: usize,
    pub error: String,
}

/// One verification finding from session metadata or tool-call pairing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyIssue {
    pub code: String,
    pub call_id: Option<String>,
    pub message: String,
}

/// Parsed transcript plus metadata and verification findings for one session.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionInspection {
    pub dir: PathBuf,
    pub meta: Option<SessionMeta>,
    pub events: Vec<TranscriptEvent>,
    pub malformed: Vec<MalformedLine>,
    pub issues: Vec<VerifyIssue>,
    pub event_count: usize,
}

impl SessionInspection {
    pub fn is_clean(&self) -> bool {
        self.malformed.is_empty() && self.issues.is_empty()
    }
}

/// Default sessions directory under the XDG state dir.
pub fn default_root() -> PathBuf {
    crate::session::sessions_root()
}

/// Lists session directories under `root`, newest first by UUID v7.
pub fn list_sessions(root: &Path) -> Result<Vec<SessionSummary>> {
    let mut dirs = scan_session_dirs(root)?;
    dirs.sort_by_key(|entry| std::cmp::Reverse(entry.0));

    let mut summaries = Vec::with_capacity(dirs.len());
    for (id, dir) in dirs {
        let meta = Session::read_meta_in(&dir).ok().flatten();
        let (events, malformed) = parse_transcript(&dir.join(TRANSCRIPT_FILE))?;
        let last_timestamp = events.last().map(|event| event_ts(event).to_string());
        summaries.push(SessionSummary {
            id: id.to_string(),
            dir,
            meta,
            event_count: events.len(),
            malformed_lines: malformed.len(),
            last_timestamp,
        });
    }
    Ok(summaries)
}

/// Resolves a session path, full UUID, or unique UUID prefix under `root`.
pub fn resolve_session(root: &Path, selector: &str) -> Result<PathBuf> {
    let path = Path::new(selector);
    if path.is_dir() && looks_like_session_dir(path) {
        return Ok(path.to_path_buf());
    }

    if let Ok(id) = Uuid::parse_str(selector) {
        for candidate in [root.join(selector), root.join(id.to_string())] {
            if candidate.is_dir() {
                return Ok(candidate);
            }
        }
        return Err(Error::other(format!(
            "session not found under {}: {selector}",
            root.display()
        )));
    }

    if selector.is_empty() {
        return Err(Error::other("session selector is empty"));
    }

    let prefix = selector.to_ascii_lowercase();
    let mut dirs = scan_session_dirs(root)?;
    dirs.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let matches: Vec<PathBuf> = dirs
        .into_iter()
        .filter(|(id, _)| id.to_string().starts_with(&prefix))
        .map(|(_, dir)| dir)
        .collect();

    match matches.len() {
        0 => Err(Error::other(format!(
            "session not found under {}: {selector}",
            root.display()
        ))),
        1 => Ok(matches.into_iter().next().expect("one match")),
        _ => {
            let names: Vec<String> = matches
                .iter()
                .filter_map(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_string)
                })
                .collect();
            Err(Error::other(format!(
                "ambiguous session selector `{selector}`: matches {}",
                names.join(", ")
            )))
        }
    }
}

/// Parses a session directory and verifies its metadata and tool pairing.
pub fn inspect_session(dir: &Path) -> Result<SessionInspection> {
    if !dir.is_dir() {
        return Err(Error::other(format!(
            "session directory does not exist: {}",
            dir.display()
        )));
    }

    let mut issues = Vec::new();
    let meta = match Session::read_meta_in(dir) {
        Ok(meta) => meta,
        Err(error) => {
            issues.push(VerifyIssue {
                code: "malformed_metadata".to_string(),
                call_id: None,
                message: format!("malformed session metadata: {error}"),
            });
            None
        }
    };

    let (events, malformed) = parse_transcript(&dir.join(TRANSCRIPT_FILE))?;
    let event_count = events.len();
    for line in &malformed {
        issues.push(VerifyIssue {
            code: "malformed_line".to_string(),
            call_id: None,
            message: format!("line {}: {}", line.line, line.error),
        });
    }
    verify_tool_pairing(&events, &mut issues);

    Ok(SessionInspection {
        dir: dir.to_path_buf(),
        meta,
        events,
        malformed,
        issues,
        event_count,
    })
}

/// Verifies a session directory; returns the inspection whether clean or not.
pub fn verify_session(dir: &Path) -> Result<SessionInspection> {
    inspect_session(dir)
}

fn scan_session_dirs(root: &Path) -> Result<Vec<(Uuid, PathBuf)>> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };

    let mut dirs = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Ok(id) = Uuid::parse_str(name) else {
            continue;
        };
        dirs.push((id, path));
    }
    Ok(dirs)
}

fn looks_like_session_dir(dir: &Path) -> bool {
    dir.join(TRANSCRIPT_FILE).exists()
        || dir.join(crate::session::SESSION_META_FILE).exists()
        || dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| Uuid::parse_str(name).is_ok())
}

fn parse_transcript(path: &Path) -> Result<(Vec<TranscriptEvent>, Vec<MalformedLine>)> {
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

fn verify_tool_pairing(events: &[TranscriptEvent], issues: &mut Vec<VerifyIssue>) {
    let mut requested = BTreeSet::new();
    let mut dispatched: BTreeMap<String, usize> = BTreeMap::new();
    let mut resulted: BTreeMap<String, usize> = BTreeMap::new();

    for event in events {
        match event {
            TranscriptEvent::AssistantMessage { tool_calls, .. } => {
                for call in tool_calls {
                    requested.insert(call.call_id.clone());
                }
            }
            TranscriptEvent::ToolCall { call_id, .. } => {
                *dispatched.entry(call_id.clone()).or_insert(0) += 1;
            }
            TranscriptEvent::ToolResult { call_id, .. } => {
                *resulted.entry(call_id.clone()).or_insert(0) += 1;
            }
            _ => {}
        }
    }

    for call_id in &requested {
        if !dispatched.contains_key(call_id) {
            issues.push(VerifyIssue {
                code: "requested_not_dispatched".to_string(),
                call_id: Some(call_id.clone()),
                message: format!("requested tool call `{call_id}` was never dispatched"),
            });
        }
    }
    for call_id in dispatched.keys() {
        if !resulted.contains_key(call_id) {
            issues.push(VerifyIssue {
                code: "dispatched_not_resulted".to_string(),
                call_id: Some(call_id.clone()),
                message: format!("tool call `{call_id}` was dispatched but has no result"),
            });
        }
    }
    for call_id in resulted.keys() {
        if !dispatched.contains_key(call_id) {
            issues.push(VerifyIssue {
                code: "orphan_result".to_string(),
                call_id: Some(call_id.clone()),
                message: format!("tool result `{call_id}` has no matching tool call dispatch"),
            });
        }
    }
    // Legacy transcripts have no AssistantMessage.tool_calls rows at all; only
    // compare against requests once the transcript actually records them.
    if !requested.is_empty() {
        for call_id in resulted.keys() {
            if !requested.contains(call_id) {
                issues.push(VerifyIssue {
                    code: "result_not_requested".to_string(),
                    call_id: Some(call_id.clone()),
                    message: format!(
                        "tool result `{call_id}` was not requested by an assistant message"
                    ),
                });
            }
        }
    }
    for (call_id, count) in &dispatched {
        if *count > 1 {
            issues.push(VerifyIssue {
                code: "duplicate_tool_call".to_string(),
                call_id: Some(call_id.clone()),
                message: format!("tool call `{call_id}` was dispatched {count} times"),
            });
        }
    }
    for (call_id, count) in &resulted {
        if *count > 1 {
            issues.push(VerifyIssue {
                code: "duplicate_tool_result".to_string(),
                call_id: Some(call_id.clone()),
                message: format!("tool result `{call_id}` was recorded {count} times"),
            });
        }
    }
}

fn event_ts(event: &TranscriptEvent) -> &str {
    match event {
        TranscriptEvent::UserMessage { ts, .. }
        | TranscriptEvent::AssistantMessage { ts, .. }
        | TranscriptEvent::Round { ts, .. }
        | TranscriptEvent::ToolCall { ts, .. }
        | TranscriptEvent::ToolResult { ts, .. }
        | TranscriptEvent::SkillInvoked { ts, .. }
        | TranscriptEvent::Attachment { ts, .. }
        | TranscriptEvent::Error { ts, .. }
        | TranscriptEvent::Notice { ts, .. }
        | TranscriptEvent::ContextEditLoaded { ts, .. }
        | TranscriptEvent::ContextEditRejected { ts, .. }
        | TranscriptEvent::ContextEditReverted { ts, .. }
        | TranscriptEvent::ContextRestored { ts, .. }
        | TranscriptEvent::ContextCompacted { ts, .. }
        | TranscriptEvent::ContextTrimmed { ts, .. }
        | TranscriptEvent::ContextMaintenanceSkipped { ts, .. }
        | TranscriptEvent::ContextMaintenanceFailed { ts, .. } => ts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WireFormat;
    use crate::session::TranscriptToolCall;

    fn write_lines(session: &Session, lines: &[String]) {
        let mut contents = String::new();
        for line in lines {
            contents.push_str(line);
            contents.push('\n');
        }
        std::fs::write(session.transcript_path(), contents).unwrap();
    }

    fn event_line(event: &TranscriptEvent) -> String {
        serde_json::to_string(event).unwrap()
    }

    fn issue_codes(inspection: &SessionInspection) -> Vec<&str> {
        inspection
            .issues
            .iter()
            .map(|issue| issue.code.as_str())
            .collect()
    }

    #[test]
    fn list_sessions_missing_root_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let summaries = list_sessions(&tmp.path().join("missing")).unwrap();
        assert!(summaries.is_empty());
    }

    #[test]
    fn list_sessions_sorts_newest_first_and_skips_non_sessions() {
        let root = tempfile::tempdir().unwrap();
        let first = Session::create_in(root.path()).unwrap();
        let second = Session::create_in(root.path()).unwrap();
        let third = Session::create_in(root.path()).unwrap();

        std::fs::create_dir(root.path().join("not-a-uuid")).unwrap();
        std::fs::write(root.path().join("stray-file"), "x").unwrap();

        let summaries = list_sessions(root.path()).unwrap();
        let mut expected = vec![
            first.id().to_string(),
            second.id().to_string(),
            third.id().to_string(),
        ];
        expected.sort_by(|a, b| b.cmp(a));
        let actual: Vec<String> = summaries.iter().map(|summary| summary.id.clone()).collect();
        assert_eq!(actual, expected);
        assert!(summaries.iter().all(|summary| summary.meta.is_some()));
    }

    #[test]
    fn list_sessions_tolerates_legacy_dirs_and_bad_transcript_lines() {
        let root = tempfile::tempdir().unwrap();
        let legacy_id = "01900000-0000-7000-8000-000000000001";
        let legacy_dir = root.path().join(legacy_id);
        std::fs::create_dir(&legacy_dir).unwrap();
        let session = Session::create_in(root.path()).unwrap();
        session
            .record(&TranscriptEvent::user_message("hi"))
            .unwrap();
        std::fs::write(
            legacy_dir.join(TRANSCRIPT_FILE),
            format!(
                "{}\nnot-json\n{}\n",
                event_line(&TranscriptEvent::user_message("a")),
                event_line(&TranscriptEvent::notice("b"))
            ),
        )
        .unwrap();

        let summaries = list_sessions(root.path()).unwrap();
        let legacy = summaries
            .iter()
            .find(|summary| summary.id == legacy_id)
            .expect("legacy session listed");
        assert!(legacy.meta.is_none());
        assert_eq!(legacy.event_count, 2);
        assert_eq!(legacy.malformed_lines, 1);
        assert!(legacy.last_timestamp.is_some());
    }

    #[test]
    fn resolve_session_by_path_id_and_unique_prefix() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        let id = session.id().to_string();

        let by_path = resolve_session(root.path(), session.dir().to_str().unwrap()).unwrap();
        assert_eq!(by_path, session.dir());

        let by_id = resolve_session(root.path(), &id).unwrap();
        assert_eq!(by_id, session.dir());

        let by_prefix = resolve_session(root.path(), &id[..8]).unwrap();
        assert_eq!(by_prefix, session.dir());
    }

    #[test]
    fn resolve_session_reports_ambiguous_and_missing_selectors() {
        let root = tempfile::tempdir().unwrap();
        for suffix in ["000000000001", "000000000002"] {
            let dir = root
                .path()
                .join(format!("01900000-0000-7000-8000-{suffix}"));
            std::fs::create_dir(&dir).unwrap();
        }
        let error = resolve_session(root.path(), "01900000").unwrap_err();
        assert!(error.to_string().contains("ambiguous"), "{error}");

        let error = resolve_session(root.path(), "ffffffff").unwrap_err();
        assert!(error.to_string().contains("not found"), "{error}");
    }

    #[test]
    fn inspect_parses_events_meta_and_handles_malformed_lines() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        session
            .update_meta(|meta| meta.workspace = Some("/work/project".to_string()))
            .unwrap();
        session
            .record(&TranscriptEvent::user_message("hello"))
            .unwrap();
        session
            .record(&TranscriptEvent::assistant_message("world"))
            .unwrap();

        let inspection = inspect_session(session.dir()).unwrap();
        assert_eq!(
            inspection.meta.as_ref().unwrap().workspace.as_deref(),
            Some("/work/project")
        );
        assert_eq!(inspection.event_count, 2);
        assert_eq!(inspection.events.len(), 2);
        assert!(inspection.malformed.is_empty());
        assert!(inspection.is_clean());

        // Blank lines are skipped, malformed lines do not abort valid lines.
        let mut contents = std::fs::read_to_string(session.transcript_path()).unwrap();
        contents.push_str("\n{bad json}\n");
        contents.push_str(&event_line(&TranscriptEvent::notice("after")));
        contents.push('\n');
        std::fs::write(session.transcript_path(), contents).unwrap();

        let inspection = inspect_session(session.dir()).unwrap();
        assert_eq!(inspection.event_count, 3);
        assert_eq!(inspection.malformed.len(), 1);
        assert_eq!(inspection.malformed[0].line, 4);
        assert_eq!(issue_codes(&inspection), vec!["malformed_line"]);
    }

    #[test]
    fn verify_clean_paired_session_has_no_issues() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        session
            .record(&TranscriptEvent::assistant_message_with_calls(
                "checking",
                vec![TranscriptToolCall {
                    call_id: "call_1".to_string(),
                    name: "bash".to_string(),
                    arguments: "{\"command\":\"pwd\"}".to_string(),
                }],
            ))
            .unwrap();
        session
            .record(&TranscriptEvent::tool_call(
                "call_1",
                "pwd",
                "print dir",
                30,
            ))
            .unwrap();
        session
            .record(&TranscriptEvent::tool_result(
                "call_1",
                Some(0),
                "/work",
                true,
                None,
                5,
                1,
                false,
                0.01,
            ))
            .unwrap();

        let inspection = verify_session(session.dir()).unwrap();
        assert!(inspection.is_clean(), "{:?}", inspection.issues);
    }

    #[test]
    fn verify_detects_requested_not_dispatched() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        session
            .record(&TranscriptEvent::assistant_message_with_calls(
                "",
                vec![TranscriptToolCall {
                    call_id: "call_missing".to_string(),
                    name: "bash".to_string(),
                    arguments: "{}".to_string(),
                }],
            ))
            .unwrap();

        let inspection = verify_session(session.dir()).unwrap();
        assert_eq!(issue_codes(&inspection), vec!["requested_not_dispatched"]);
        assert_eq!(
            inspection.issues[0].call_id.as_deref(),
            Some("call_missing")
        );
    }

    #[test]
    fn verify_detects_dispatched_not_resulted() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        session
            .record(&TranscriptEvent::assistant_message_with_calls(
                "",
                vec![TranscriptToolCall {
                    call_id: "call_crash".to_string(),
                    name: "bash".to_string(),
                    arguments: "{}".to_string(),
                }],
            ))
            .unwrap();
        session
            .record(&TranscriptEvent::tool_call(
                "call_crash",
                "sleep 100",
                "hang",
                5,
            ))
            .unwrap();

        let inspection = verify_session(session.dir()).unwrap();
        assert_eq!(issue_codes(&inspection), vec!["dispatched_not_resulted"]);
        assert_eq!(inspection.issues[0].call_id.as_deref(), Some("call_crash"));
    }

    #[test]
    fn verify_detects_orphan_result() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        session
            .record(&TranscriptEvent::tool_result(
                "call_orphan",
                Some(0),
                "out",
                true,
                None,
                3,
                1,
                false,
                0.1,
            ))
            .unwrap();

        let inspection = verify_session(session.dir()).unwrap();
        assert_eq!(issue_codes(&inspection), vec!["orphan_result"]);
        assert_eq!(inspection.issues[0].call_id.as_deref(), Some("call_orphan"));
    }

    #[test]
    fn verify_detects_result_not_requested_only_when_requests_exist() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        session
            .record(&TranscriptEvent::assistant_message_with_calls(
                "",
                vec![TranscriptToolCall {
                    call_id: "call_1".to_string(),
                    name: "bash".to_string(),
                    arguments: "{}".to_string(),
                }],
            ))
            .unwrap();
        session
            .record(&TranscriptEvent::tool_call("call_1", "true", "", 5))
            .unwrap();
        session
            .record(&TranscriptEvent::tool_result(
                "call_1",
                Some(0),
                "",
                true,
                None,
                0,
                0,
                false,
                0.0,
            ))
            .unwrap();
        session
            .record(&TranscriptEvent::tool_call("call_extra", "true", "", 5))
            .unwrap();
        session
            .record(&TranscriptEvent::tool_result(
                "call_extra",
                Some(0),
                "",
                true,
                None,
                0,
                0,
                false,
                0.0,
            ))
            .unwrap();

        let inspection = verify_session(session.dir()).unwrap();
        assert_eq!(issue_codes(&inspection), vec!["result_not_requested"]);
        assert_eq!(inspection.issues[0].call_id.as_deref(), Some("call_extra"));
    }

    #[test]
    fn verify_detects_malformed_metadata() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        std::fs::write(session.meta_path(), "{not-json").unwrap();

        let inspection = verify_session(session.dir()).unwrap();
        assert!(inspection.meta.is_none());
        assert_eq!(issue_codes(&inspection), vec!["malformed_metadata"]);
    }

    #[test]
    fn verify_detects_malformed_json_line() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        write_lines(
            &session,
            &[
                event_line(&TranscriptEvent::user_message("ok")),
                "{broken".to_string(),
            ],
        );

        let inspection = verify_session(session.dir()).unwrap();
        assert_eq!(inspection.event_count, 1);
        assert_eq!(inspection.malformed.len(), 1);
        assert_eq!(inspection.malformed[0].line, 2);
        assert_eq!(issue_codes(&inspection), vec!["malformed_line"]);
    }

    #[test]
    fn verify_legacy_transcript_without_tool_calls_is_clean() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        session
            .record(&TranscriptEvent::assistant_message("running"))
            .unwrap();
        session
            .record(&TranscriptEvent::tool_call("call_legacy", "pwd", "", 30))
            .unwrap();
        session
            .record(&TranscriptEvent::tool_result(
                "call_legacy",
                Some(0),
                "/work",
                true,
                None,
                5,
                1,
                false,
                0.01,
            ))
            .unwrap();

        // Ensure the serialized line really omits tool_calls.
        let contents = std::fs::read_to_string(session.transcript_path()).unwrap();
        assert!(!contents.contains("tool_calls"));

        let inspection = verify_session(session.dir()).unwrap();
        assert!(inspection.is_clean(), "{:?}", inspection.issues);
    }

    #[test]
    fn verify_reports_duplicate_dispatch_and_result_once() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        session
            .record(&TranscriptEvent::tool_call("call_dup", "pwd", "", 30))
            .unwrap();
        session
            .record(&TranscriptEvent::tool_call("call_dup", "pwd", "", 30))
            .unwrap();
        session
            .record(&TranscriptEvent::tool_result(
                "call_dup",
                Some(0),
                "out",
                true,
                None,
                3,
                1,
                false,
                0.1,
            ))
            .unwrap();
        session
            .record(&TranscriptEvent::tool_result(
                "call_dup",
                Some(0),
                "out",
                true,
                None,
                3,
                1,
                false,
                0.1,
            ))
            .unwrap();

        let inspection = verify_session(session.dir()).unwrap();
        assert_eq!(
            issue_codes(&inspection),
            vec!["duplicate_tool_call", "duplicate_tool_result"]
        );
    }

    #[test]
    fn verify_round_event_is_not_a_tool_issue() {
        let root = tempfile::tempdir().unwrap();
        let session = Session::create_in(root.path()).unwrap();
        session
            .record(&TranscriptEvent::round(
                "model",
                "provider",
                WireFormat::Chat,
                1,
                0,
                10,
                None,
                0,
                "completed",
                5,
            ))
            .unwrap();

        let inspection = verify_session(session.dir()).unwrap();
        assert!(inspection.is_clean(), "{:?}", inspection.issues);
    }
}
