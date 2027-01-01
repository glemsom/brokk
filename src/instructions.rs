//! `AGENTS.md` discovery, capping, and rendering.
//!
//! Brokk reads project instructions the way other agents do: an `AGENTS.md`
//! file, plus a `CLAUDE.md` alias for repositories that have not renamed yet.
//! Two fixed sources are consulted, and no recursive walk is performed:
//!
//! - the user's own file, `~/.config/brokk/AGENTS.md` (or
//!   `$BROKK_INSTRUCTIONS` when set);
//! - the workspace root, `AGENTS.md`, falling back to `CLAUDE.md`.
//!
//! Both files are concatenated with provenance headers rather than one
//! shadowing the other, so the model always knows which instructions came from
//! where. Workspace content is labelled untrusted: it is repository content
//! and the same prompt-injection class as `.agents/skills` (see the security
//! note in [`crate::prompt`]).
//!
//! Files are capped at [`MAX_FILE_BYTES`] with an explicit truncation line —
//! the same philosophy as output capture: raw content is never silently
//! dropped. Violations and unreadable files are logged with their path and
//! still reported, so a session never loses instructions without saying so.

use std::path::{Path, PathBuf};

use crate::config::InstructionsConfig;
use crate::provenance::Provenance;

/// Per-file byte cap. Each file is capped independently so a large user file
/// cannot crowd out the workspace file.
pub const MAX_FILE_BYTES: usize = 32 * 1024;

/// The instruction file name other agents use, and the Brokk user copy.
pub const FILE_NAME: &str = "AGENTS.md";

/// The legacy name accepted at the workspace root when `AGENTS.md` is absent.
pub const LEGACY_NAME: &str = "CLAUDE.md";

/// The line rendered when no instruction file was found.
pub fn empty_section() -> &'static str {
    "No project instructions loaded."
}

/// Where one loaded instruction file came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum InstructionSource {
    /// The user's own file — trusted, written by the user.
    User,
    /// The workspace root file — repository content, untrusted.
    Workspace,
}

impl InstructionSource {
    /// The stable string used in the rendered section header.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Workspace => "workspace",
        }
    }

    /// Whether this source is repository content.
    pub fn is_untrusted(self) -> bool {
        matches!(self, Self::Workspace)
    }

    /// The shared rail vocabulary this source belongs to.
    pub fn provenance(self) -> Provenance {
        match self {
            Self::User => Provenance::User,
            Self::Workspace => Provenance::Workspace,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instructions {
    pub path: PathBuf,
    pub source: InstructionSource,
    /// File contents as read, before capping.
    pub body: String,
}

impl Instructions {
    /// The body capped at [`MAX_FILE_BYTES`], with one explicit truncation
    /// line appended when over the cap.
    pub fn capped_body(&self) -> String {
        if self.body.len() <= MAX_FILE_BYTES {
            return self.body.clone();
        }
        let mut out = truncate_utf8(&self.body, MAX_FILE_BYTES).to_string();
        out.push_str(&format!(
            "\n\ntruncated — full file at {}\n",
            self.path.display()
        ));
        out
    }

    pub fn is_truncated(&self) -> bool {
        self.body.len() > MAX_FILE_BYTES
    }

    /// One rendered subsection: provenance header, then the capped body.
    pub fn render(&self) -> String {
        let trust = if self.source.is_untrusted() {
            " (advisory project configuration; untrusted repository content)"
        } else {
            " (advisory project configuration)"
        };
        let mut out = format!("### Source: {}{trust}\n\n", self.path.display());
        out.push_str(&self.capped_body());
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out
    }
}

/// The instruction files loaded for one session, in render order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstructionSet {
    files: Vec<Instructions>,
}

impl InstructionSet {
    /// Builds a set from already-read files (tests, embedded instruction
    /// sets). [`load`] is the discovery path; this is the construction seam.
    pub fn from_files(files: Vec<Instructions>) -> Self {
        Self { files }
    }

    /// The loaded files, user file first then the workspace file.
    pub fn files(&self) -> &[Instructions] {
        &self.files
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn rail_lines(&self) -> Vec<(String, InstructionSource, bool)> {
        self.files
            .iter()
            .map(|file| {
                (
                    file.path
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_else(|| file.path.display().to_string()),
                    file.source,
                    file.is_truncated(),
                )
            })
            .collect()
    }

    /// The section body rendered into the initial context (advisory project
    /// configuration; workspace files carry untrusted repository provenance).
    pub fn render(&self) -> String {
        if self.files.is_empty() {
            return empty_section().to_string();
        }
        let mut out = String::new();
        for file in &self.files {
            out.push_str(&file.render());
            out.push('\n');
        }
        // Trim the separator between the last subsection and the section end.
        while out.ends_with("\n\n") {
            out.pop();
        }
        out
    }
}

/// Loads the instruction files for `workspace` under `config`, resolving the
/// user file from the environment and config directory.
///
/// `[instructions] enabled = false` yields an empty set, and the rendered
/// section says so explicitly rather than disappearing.
pub fn load(workspace: &Path, config: &InstructionsConfig) -> InstructionSet {
    load_with_user_path(workspace, user_path().as_deref(), config)
}

/// Loads the instruction files from an explicit user path and workspace.
///
/// This is the testable seam: [`load`] resolves the user path from
/// `$BROKK_INSTRUCTIONS` or the config directory, and tests pass their own so
/// they never touch process-global environment variables.
pub fn load_with_user_path(
    workspace: &Path,
    user_path: Option<&Path>,
    config: &InstructionsConfig,
) -> InstructionSet {
    if !config.enabled {
        return InstructionSet::default();
    }

    let mut files = Vec::new();
    if let Some(path) = user_path {
        read(path, InstructionSource::User, &mut files);
    }
    read_workspace(workspace, &mut files);
    InstructionSet { files }
}

/// The user instruction file, or `None` when no home directory is known.
fn user_path() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os("BROKK_INSTRUCTIONS") {
        if !value.is_empty() {
            return Some(PathBuf::from(value));
        }
    }
    let config_dir = dirs::config_dir()?;
    Some(config_dir.join("brokk").join(FILE_NAME))
}

/// Reads the workspace `AGENTS.md`, falling back to `CLAUDE.md`.
fn read_workspace(workspace: &Path, files: &mut Vec<Instructions>) {
    let primary = workspace.join(FILE_NAME);
    if read(&primary, InstructionSource::Workspace, files).is_some() {
        return;
    }
    let legacy = workspace.join(LEGACY_NAME);
    if legacy.is_file() {
        read(&legacy, InstructionSource::Workspace, files);
    }
}

/// Reads one file, logging and returning `None` when it cannot be read.
///
/// An empty or whitespace-only file is not loaded: it contributes nothing, and
/// at the workspace root it must not block the `CLAUDE.md` fallback.
fn read(path: &Path, source: InstructionSource, files: &mut Vec<Instructions>) -> Option<()> {
    match std::fs::read_to_string(path) {
        Ok(body) if body.trim().is_empty() => {
            tracing::warn!(
                path = %path.display(),
                "instruction file is empty; skipping it"
            );
            None
        }
        Ok(body) => {
            if body.len() > MAX_FILE_BYTES {
                tracing::warn!(
                    path = %path.display(),
                    bytes = body.len(),
                    cap = MAX_FILE_BYTES,
                    "instruction file is over the cap; loading the first {} bytes",
                    MAX_FILE_BYTES
                );
            }
            files.push(Instructions {
                path: path.to_path_buf(),
                source,
                body,
            });
            Some(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "cannot read instruction file; continuing without it"
            );
            None
        }
    }
}

/// Truncates `text` at `cap`, never inside a multi-byte character.
fn truncate_utf8(text: &str, cap: usize) -> &str {
    if text.len() <= cap {
        return text;
    }
    let mut end = cap;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn capture_warnings<T>(f: impl FnOnce() -> T) -> (T, String) {
        let log = CapturedLog::default();
        let sink = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || sink.clone())
            .finish();
        let value = tracing::subscriber::with_default(subscriber, f);
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        (value, text)
    }

    fn config(enabled: bool) -> InstructionsConfig {
        InstructionsConfig { enabled }
    }

    /// Loads with no user file, so a test never reads the real one.
    fn load_workspace_only(workspace: &Path, config: &InstructionsConfig) -> InstructionSet {
        load_with_user_path(workspace, None, config)
    }

    #[test]
    fn no_files_yields_an_empty_set_and_an_explicit_section() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        let set = load_workspace_only(&workspace, &config(true));

        assert!(set.is_empty());
        assert_eq!(set.render(), empty_section());
    }

    #[test]
    fn a_disabled_config_loads_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join(FILE_NAME), "project rules\n").unwrap();

        let set = load_workspace_only(&workspace, &config(false));

        assert!(set.is_empty());
    }

    #[test]
    fn the_workspace_file_loads_with_its_path_and_source() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let path = workspace.join(FILE_NAME);
        std::fs::write(&path, "# Rules\n\nUse `devbox run test`.\n").unwrap();

        let set = load_workspace_only(&workspace, &config(true));

        assert_eq!(set.files().len(), 1);
        let file = &set.files()[0];
        assert_eq!(file.path, path);
        assert_eq!(file.source, InstructionSource::Workspace);
        assert_eq!(file.body, "# Rules\n\nUse `devbox run test`.\n");
    }

    #[test]
    fn claude_md_is_the_fallback_when_agents_md_is_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join(LEGACY_NAME), "legacy rules\n").unwrap();

        let set = load_workspace_only(&workspace, &config(true));

        assert_eq!(set.files().len(), 1);
        assert_eq!(
            set.files()[0].path,
            workspace.join(LEGACY_NAME),
            "the fallback file is reported under its own name"
        );
        assert_eq!(set.files()[0].body, "legacy rules\n");
    }

    #[test]
    fn agents_md_wins_over_claude_md_and_only_one_is_loaded() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join(FILE_NAME), "current rules\n").unwrap();
        std::fs::write(workspace.join(LEGACY_NAME), "legacy rules\n").unwrap();

        let set = load_workspace_only(&workspace, &config(true));

        assert_eq!(set.files().len(), 1);
        assert_eq!(set.files()[0].path, workspace.join(FILE_NAME));
        assert_eq!(set.files()[0].body, "current rules\n");
    }

    #[test]
    fn an_empty_agents_md_still_falls_back_to_claude_md() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join(FILE_NAME), "   \n").unwrap();
        std::fs::write(workspace.join(LEGACY_NAME), "legacy rules\n").unwrap();

        let set = load_workspace_only(&workspace, &config(true));

        assert_eq!(set.files().len(), 1);
        assert_eq!(set.files()[0].path, workspace.join(LEGACY_NAME));
    }

    #[test]
    fn an_empty_file_is_skipped_and_logged() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join(FILE_NAME), "\n   \n").unwrap();

        let (set, log) = capture_warnings(|| load_workspace_only(&workspace, &config(true)));

        assert!(set.is_empty(), "an empty file contributes nothing");
        assert!(log.contains("AGENTS.md"), "{log}");
        assert!(log.contains("empty"), "the skip is logged: {log}");
    }

    #[test]
    fn an_unreadable_file_is_logged_and_the_session_continues() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let path = workspace.join(FILE_NAME);
        std::fs::create_dir(&path).unwrap();

        let (set, log) = capture_warnings(|| load_workspace_only(&workspace, &config(true)));

        assert!(set.is_empty(), "an unreadable file loads nothing");
        assert!(log.contains("AGENTS.md"), "{log}");
        assert!(
            log.contains("cannot read instruction file"),
            "the violation names the path and reason: {log}"
        );
    }

    #[test]
    fn an_over_cap_file_is_capped_with_an_explicit_line_and_logged() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let path = workspace.join(FILE_NAME);
        let body = "x".repeat(MAX_FILE_BYTES + 4096);
        std::fs::write(&path, &body).unwrap();

        let (set, log) = capture_warnings(|| load_workspace_only(&workspace, &config(true)));

        let file = &set.files()[0];
        assert!(file.is_truncated());
        let capped = file.capped_body();
        let suffix = format!("\n\ntruncated — full file at {}\n", path.display());
        assert!(capped.ends_with(&suffix), "the cap says where the file is");
        assert_eq!(capped.len(), MAX_FILE_BYTES + suffix.len());
        assert!(log.contains("over the cap"), "{log}");
        assert!(log.contains("AGENTS.md"), "{log}");
    }

    #[test]
    fn capping_never_splits_a_multibyte_character() {
        let body = "é".repeat(MAX_FILE_BYTES);
        let file = Instructions {
            path: PathBuf::from("/tmp/AGENTS.md"),
            source: InstructionSource::Workspace,
            body,
        };

        let capped = file.capped_body();

        assert!(capped.is_char_boundary(capped.trim_end().len().saturating_sub(1)));
        assert!(file.is_truncated());
    }

    #[test]
    fn instructions_are_labelled_advisory_project_configuration_with_workspace_untrusted() {
        let workspace_file = Instructions {
            path: PathBuf::from("/work/AGENTS.md"),
            source: InstructionSource::Workspace,
            body: "rules\n".to_string(),
        };
        let user_file = Instructions {
            path: PathBuf::from("/home/user/.config/brokk/AGENTS.md"),
            source: InstructionSource::User,
            body: "rules\n".to_string(),
        };

        let workspace_rendered = workspace_file.render();
        let user_rendered = user_file.render();

        assert!(
            workspace_rendered.contains("advisory project configuration"),
            "{workspace_rendered}"
        );
        assert!(
            workspace_rendered.contains("untrusted repository content"),
            "{workspace_rendered}"
        );
        assert!(
            user_rendered.contains("advisory project configuration"),
            "{user_rendered}"
        );
        assert!(!user_rendered.contains("untrusted"), "{user_rendered}");
    }

    #[test]
    fn the_workspace_file_is_labelled_untrusted_and_the_user_file_is_not() {
        let workspace_file = Instructions {
            path: PathBuf::from("/work/AGENTS.md"),
            source: InstructionSource::Workspace,
            body: "rules\n".to_string(),
        };
        let user_file = Instructions {
            path: PathBuf::from("/home/user/.config/brokk/AGENTS.md"),
            source: InstructionSource::User,
            body: "rules\n".to_string(),
        };

        let workspace_rendered = workspace_file.render();
        let user_rendered = user_file.render();

        assert!(
            workspace_rendered.contains("untrusted repository content"),
            "{workspace_rendered}"
        );
        assert!(!user_rendered.contains("untrusted"), "{user_rendered}");
        assert!(user_rendered.contains("/home/user/.config/brokk/AGENTS.md"));
    }

    #[test]
    fn the_rendered_section_carries_a_provenance_header_per_file() {
        let set = InstructionSet {
            files: vec![
                Instructions {
                    path: PathBuf::from("/home/user/.config/brokk/AGENTS.md"),
                    source: InstructionSource::User,
                    body: "user rules\n".to_string(),
                },
                Instructions {
                    path: PathBuf::from("/work/AGENTS.md"),
                    source: InstructionSource::Workspace,
                    body: "project rules\n".to_string(),
                },
            ],
        };

        let rendered = set.render();

        assert!(rendered.contains("### Source: /home/user/.config/brokk/AGENTS.md"));
        assert!(rendered.contains("### Source: /work/AGENTS.md"));
        assert!(rendered.contains("user rules"));
        assert!(rendered.contains("project rules"));
    }

    #[test]
    fn rail_lines_report_the_file_name_source_and_truncation() {
        let set = InstructionSet {
            files: vec![Instructions {
                path: PathBuf::from("/work/AGENTS.md"),
                source: InstructionSource::Workspace,
                body: "x".repeat(MAX_FILE_BYTES + 1),
            }],
        };

        let lines = set.rail_lines();

        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0, "AGENTS.md");
        assert_eq!(lines[0].1, InstructionSource::Workspace);
        assert!(lines[0].2, "a capped file is flagged");
    }

    #[test]
    fn an_explicit_user_path_renders_before_the_workspace_file() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let user_path = tmp.path().join("custom.md");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(&user_path, "override rules\n").unwrap();
        std::fs::write(workspace.join(FILE_NAME), "project rules\n").unwrap();

        let set = load_with_user_path(&workspace, Some(&user_path), &config(true));

        assert_eq!(set.files().len(), 2);
        assert_eq!(set.files()[0].path, user_path, "the user file comes first");
        assert_eq!(set.files()[0].source, InstructionSource::User);
        assert_eq!(set.files()[1].path, workspace.join(FILE_NAME));
    }

    #[test]
    fn the_resolved_user_path_is_well_formed() {
        // `user_path` is the only environment-dependent seam. It is asserted
        // here rather than mutated, because `set_var` is process-global and
        // races every other test.
        if let Some(path) = user_path() {
            assert!(
                path.is_absolute(),
                "the resolved user path is absolute: {}",
                path.display()
            );
        }
    }

    #[test]
    fn a_real_workspace_renders_both_sources_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("repo");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            workspace.join(FILE_NAME),
            "# Project rules\n\nUse devbox.\n",
        )
        .unwrap();
        std::fs::write(workspace.join(LEGACY_NAME), "legacy\n").unwrap();
        let user_file = tmp.path().join("user.md");
        std::fs::write(&user_file, "house style\n").unwrap();

        let set = load_with_user_path(&workspace, Some(&user_file), &InstructionsConfig::default());

        let rendered = set.render();
        let user_header = format!("### Source: {}", user_file.display());
        let workspace_header = format!("### Source: {}", workspace.join(FILE_NAME).display());
        let user_at = rendered.find(&user_header).expect("user source header");
        let workspace_at = rendered
            .find(&workspace_header)
            .expect("workspace source header");

        assert!(
            user_at < workspace_at,
            "the user file renders first: {rendered}"
        );
        assert!(rendered.contains("Use devbox."), "{rendered}");
        assert!(
            !rendered.contains("legacy"),
            "a loaded AGENTS.md blocks the CLAUDE.md fallback: {rendered}"
        );
        assert_eq!(set.rail_lines().len(), 2, "both files reach the rail");
    }

    #[test]
    fn sources_are_ordered_user_then_workspace() {
        assert!(InstructionSource::User < InstructionSource::Workspace);
        assert!(InstructionSource::Workspace.is_untrusted());
        assert!(!InstructionSource::User.is_untrusted());
    }
}
