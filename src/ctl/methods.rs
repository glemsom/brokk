//! Escape-hatch methods: open_in_browser, subagent, skill.
//!
//! [`CtlHandler`] is the seam between the transport ([`super::server`]) and the
//! product. [`HostCtl`] serves the host-side methods (`open_in_browser`); the
//! skill and subagent wrappers implement the rest:
//!
//! - [`crate::ctl::CompactCtl`] forwards [`CtlHandler::compact`] to the TUI;
//! - [`crate::ctl::SkillCtl`] resolves [`CtlHandler::skill`] to the skill body;
//! - [`crate::subagent::SubagentCtl`] implements [`CtlHandler::subagent_spawn`],
//!   [`CtlHandler::subagent_wait`], and [`CtlHandler::subagent_status`].
//!
//! The usual composition is a small wrapper that holds a [`HostCtl`] (or an
//! `Arc<dyn CtlHandler>`) and delegates the methods it does not own:
//!
//! ```ignore
//! struct AppCtl { host: HostCtl, skills: SkillLoader, subagents: SubagentManager }
//!
//! #[async_trait::async_trait]
//! impl CtlHandler for AppCtl {
//!     async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
//!         self.host.open_in_browser(target).await
//!     }
//! }
//! ```
//!
//! Every default method is a *method error* (`exit 1` at the CLI), never a
//! silent success, so a model that calls a method the running build has not
//! wired up gets actionable feedback.
//!
//! Host-privileged methods (`open_in_browser`, `subagent_spawn`, `mcp_call`,
//! `mcp_list`, `mcp_describe`) require user confirmation when the caller is
//! sandbox-originated or unclassified; see [`crate::ctl::approval`]. Routine
//! in-sandbox methods (`skill`, `compact`, `subagent_wait`, `subagent_status`)
//! remain ungated.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

/// Classification of an escape-hatch method error. `NotFound` is surfaced
/// additively on the wire so `brokk mcp` can distinguish unknown server/tool
/// (exit 4) from other method/protocol errors (exit 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CtlErrorKind {
    Method,
    NotFound,
}

/// Error returned by an escape-hatch method.
///
/// The message is what the model sees on stderr (CLI exit code 1), so write it
/// as a complete, actionable sentence.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct CtlError {
    message: String,
    kind: CtlErrorKind,
}

impl CtlError {
    pub fn method(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: CtlErrorKind::Method,
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: CtlErrorKind::NotFound,
        }
    }

    pub fn kind(&self) -> CtlErrorKind {
        self.kind
    }
}

/// Result alias for escape-hatch methods.
pub type CtlResult<T> = std::result::Result<T, CtlError>;

/// Generates pass-through `CtlHandler` methods for a wrapper's inner handler.
///
/// The three handler wrappers (`SkillCtl`, `DepthLimited`, `SubagentCtl`) each
/// own a small subset of methods and forward the rest. Listing the forwarded
/// methods here means a new trait method only has to be added in one place (and
/// explicitly overridden by the wrappers that own it).
macro_rules! delegate_ctl {
    ($inner:ident; $($method:ident($($arg:ident : $ty:ty),*)),* $(,)?) => {
        $(
            fn $method<'life0, 'async_trait>(
                &'life0 self,
                $($arg: $ty),*
            ) -> ::core::pin::Pin<Box<dyn ::core::future::Future<
                Output = $crate::ctl::methods::CtlResult<serde_json::Value>,
            > + Send + 'async_trait>>
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async move { self.$inner.$method($($arg),*).await })
            }
        )*
    };
}

pub(crate) use delegate_ctl;

/// Host-side product surface exposed over the escape-hatch socket.
///
/// All methods are `&self` so the server can share one handler across
/// connections. Implementations use interior mutability for any state they
/// need. The default implementations deliberately return a method error rather
/// than a fake success, so an unwired method is always visible to the model.
#[async_trait]
pub trait CtlHandler: Send + Sync {
    /// Opens an `http`/`https` URL or a local HTML document under the
    /// workspace, session directory, or session temp directory in the user's
    /// browser. Returns `{"opened": <target>}`.
    async fn open_in_browser(&self, target: String) -> CtlResult<Value>;

    /// Spawns a background subagent. `name` is an optional short user-facing
    /// title; when absent or blank the manager derives one from the prompt.
    async fn subagent_spawn(&self, _prompt: String, _name: Option<String>) -> CtlResult<Value> {
        Err(CtlError::method(
            "subagent spawning is not available in this context",
        ))
    }

    /// Blocks until a subagent job finishes and returns its answer.
    async fn subagent_wait(&self, _id: String) -> CtlResult<Value> {
        Err(CtlError::method(
            "subagent waiting is not available in this context",
        ))
    }

    async fn subagent_status(&self, _id: String) -> CtlResult<Value> {
        Err(CtlError::method(
            "subagent status is not available in this context",
        ))
    }

    /// Returns a resolved skill's canonical activation payload, or the short
    /// already-active note when it was already delivered this session.
    ///
    /// `force` re-renders the full canonical payload even when already active.
    async fn skill(&self, _name: String, _force: bool) -> CtlResult<Value> {
        Err(CtlError::method(
            "skill invocation is not available in this context",
        ))
    }

    /// Runs manual working-context compaction now and reports the outcome.
    async fn compact(&self) -> CtlResult<Value> {
        Err(CtlError::method(
            "context compaction is not available in this context",
        ))
    }

    /// Calls one MCP tool with a JSON object of arguments.
    async fn mcp_call(
        &self,
        _server: String,
        _tool: String,
        _arguments: Value,
    ) -> CtlResult<Value> {
        Err(CtlError::method(
            "MCP tool calls are not available in this context",
        ))
    }

    /// Lists configured MCP servers and compact tool summaries.
    async fn mcp_list(&self, _server: Option<String>) -> CtlResult<Value> {
        Err(CtlError::method(
            "MCP listing is not available in this context",
        ))
    }

    /// Returns full MCP tool definitions for a server or one tool.
    async fn mcp_describe(&self, _server: String, _tool: Option<String>) -> CtlResult<Value> {
        Err(CtlError::method(
            "MCP description is not available in this context",
        ))
    }
}

/// Opens a target on the host. Injectable so tests never launch a real app.
pub trait Opener: Send + Sync {
    /// Starts the host opener for `target` without waiting for it to exit.
    fn open(&self, target: &str) -> io::Result<()>;
}

/// Default opener: `xdg-open` spawned directly (no shell interpolation),
/// detached from Brokk's stdio.
#[derive(Debug, Default, Clone, Copy)]
pub struct XdgOpen;

impl Opener for XdgOpen {
    fn open(&self, target: &str) -> io::Result<()> {
        Command::new("xdg-open")
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_child| ())
    }
}

/// The default handler: host-side browser method.
///
/// Subagent and skill methods keep the trait defaults; wrappers compose them
/// around this handler.
pub struct HostCtl {
    opener: Arc<dyn Opener>,
    roots: Vec<PathBuf>,
}

impl HostCtl {
    /// Builds the production handler (`xdg-open`) for the given allowed roots.
    pub fn new(
        workspace: impl Into<PathBuf>,
        session_dir: impl Into<PathBuf>,
        temp_dir: impl Into<PathBuf>,
    ) -> Self {
        Self::with_opener(Arc::new(XdgOpen), workspace, session_dir, temp_dir)
    }

    pub fn with_opener(
        opener: Arc<dyn Opener>,
        workspace: impl Into<PathBuf>,
        session_dir: impl Into<PathBuf>,
        temp_dir: impl Into<PathBuf>,
    ) -> Self {
        let roots = [workspace.into(), session_dir.into(), temp_dir.into()]
            .into_iter()
            .filter_map(|root| std::fs::canonicalize(root).ok())
            .collect();
        Self { opener, roots }
    }
}

#[async_trait]
impl CtlHandler for HostCtl {
    async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
        let target = validate_open_target(&target, &self.roots)?;
        self.opener
            .open(&target)
            .map_err(|source| CtlError::method(format!("failed to open {target}: {source}")))?;
        Ok(json!({ "opened": target }))
    }
}

/// Returns the validated target when it is safe to hand to the host opener for
/// TUI transcript links.
///
/// TUI links accept `http`, `https`, or `file` URLs, or an existing local path.
/// The model-initiated `open_in_browser` method uses a stricter policy; see
/// [`validate_open_target`].
pub fn safe_target(target: &str) -> Option<String> {
    validate_target(target).ok()
}

/// Rejects empty/control-character targets and non-browser URL schemes.
///
/// A plain path must exist on the host; a URL must use `http`, `https`, or
/// `file`. This keeps `xdg-open` away from arbitrary schemes and makes typos a
/// method error instead of a silently broken browser tab.
fn validate_target(target: &str) -> CtlResult<String> {
    let target = target.trim();
    if target.is_empty() {
        return Err(CtlError::method("target must not be empty"));
    }
    if target.chars().any(char::is_control) {
        return Err(CtlError::method(
            "target must not contain control characters",
        ));
    }
    if let Ok(url) = url::Url::parse(target) {
        return match url.scheme() {
            "http" | "https" | "file" => Ok(target.to_string()),
            other => Err(CtlError::method(format!(
                "unsupported URL scheme: {other} (use http, https, or file)"
            ))),
        };
    }
    if Path::new(target).exists() {
        Ok(target.to_string())
    } else {
        Err(CtlError::method(format!("no such file: {target}")))
    }
}

/// Validates a model-initiated `open_in_browser` target.
///
/// Accepts `http`/`https` URLs unchanged, or a local HTML document (`.html` /
/// `.htm`, content starting with `<` after an optional BOM and whitespace)
/// whose canonical path resolves to a regular file under one of `roots`.
/// Returns the canonical path for local files so the opener sees a normalized
/// target.
fn validate_open_target(target: &str, roots: &[PathBuf]) -> CtlResult<String> {
    let target = target.trim();
    if target.is_empty() {
        return Err(CtlError::method("target must not be empty"));
    }
    if target.chars().any(char::is_control) {
        return Err(CtlError::method(
            "target must not contain control characters",
        ));
    }

    let local = if let Ok(url) = url::Url::parse(target) {
        match url.scheme() {
            "http" | "https" => return Ok(target.to_string()),
            "file" => url.to_file_path().map_err(|_| {
                CtlError::method(format!("file URL must refer to a local path: {target}"))
            })?,
            other => {
                return Err(CtlError::method(format!(
                    "unsupported URL scheme: {other} (use http, https, or file)"
                )))
            }
        }
    } else {
        PathBuf::from(target)
    };

    let canonical = std::fs::canonicalize(&local).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            CtlError::method(format!("no such file: {target}"))
        } else {
            CtlError::method(format!("cannot access {target}: {error}"))
        }
    })?;

    let policy_error = || {
        CtlError::method(format!(
            "file must be an HTML document under the workspace or session directory or temp directory: {target}"
        ))
    };

    if !canonical.is_file()
        || !roots.iter().any(|root| canonical.starts_with(root))
        || !has_html_extension(&canonical)
        || !looks_like_html(&canonical)
    {
        return Err(policy_error());
    }

    Ok(canonical.to_string_lossy().into_owned())
}

fn has_html_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
        })
}

fn looks_like_html(path: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buffer = Vec::with_capacity(512);
    if file.take(512).read_to_end(&mut buffer).is_err() {
        return false;
    }
    let bytes = buffer.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&buffer);
    bytes
        .iter()
        .find(|byte| !byte.is_ascii_whitespace())
        .is_some_and(|byte| *byte == b'<')
}

/// Human-readable label used by `brokk ctl --list`.
pub fn method_documentation() -> Vec<(String, String)> {
    vec![
        (
            "open_in_browser <path|url>".to_string(),
            "Open an http/https URL or an HTML file under the workspace, session, or temp directory in the user's browser. Host-privileged: sandbox callers need user confirmation.".to_string(),
        ),
        (
            "subagent --prompt <p> [--name <title>] | --wait <id> | --status <id>".to_string(),
            "Spawn, wait for, or inspect a subagent job. Spawning is host-privileged and needs user confirmation from the sandbox; wait/status stay ungated.".to_string(),
        ),
        (
            "skill [--force] <name>".to_string(),
            "Print a resolved skill (already-active skills return a short note; --force re-renders).".to_string(),
        ),
        (
            "compact".to_string(),
            "Run context maintenance now (trim then compaction), below the smart-zone trigger and bypassing backoff."
                .to_string(),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FakeOpener {
        targets: Mutex<Vec<String>>,
        fail: bool,
    }

    impl FakeOpener {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                targets: Mutex::new(Vec::new()),
                fail: false,
            })
        }

        fn failing() -> Arc<Self> {
            Arc::new(Self {
                targets: Mutex::new(Vec::new()),
                fail: true,
            })
        }

        fn targets(&self) -> Vec<String> {
            self.targets.lock().unwrap().clone()
        }
    }

    impl Opener for FakeOpener {
        fn open(&self, target: &str) -> io::Result<()> {
            self.targets.lock().unwrap().push(target.to_string());
            if self.fail {
                Err(io::Error::other("opener unavailable"))
            } else {
                Ok(())
            }
        }
    }

    struct Roots {
        _dir: tempfile::TempDir,
        workspace: PathBuf,
        session: PathBuf,
        temp: PathBuf,
    }

    fn roots() -> Roots {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let session = dir.path().join("session");
        let temp = dir.path().join("temp");
        for path in [&workspace, &session, &temp] {
            std::fs::create_dir_all(path).unwrap();
        }
        Roots {
            _dir: dir,
            workspace,
            session,
            temp,
        }
    }

    impl Roots {
        fn host(&self, opener: Arc<FakeOpener>) -> HostCtl {
            HostCtl::with_opener(
                opener,
                self.workspace.clone(),
                self.session.clone(),
                self.temp.clone(),
            )
        }
    }

    fn write_html(path: &Path) {
        std::fs::write(path, b"<!doctype html><title>x</title>").unwrap();
    }

    #[tokio::test]
    async fn open_in_browser_opens_html_files_under_each_allowed_root() {
        let roots = roots();
        let opener = FakeOpener::new();
        let ctl = roots.host(opener.clone());

        for (dir, name) in [
            (&roots.workspace, "workspace.html"),
            (&roots.session, "session.htm"),
            (&roots.temp, "temp.HTML"),
        ] {
            let file = dir.join(name);
            write_html(&file);
            let canonical = std::fs::canonicalize(&file).unwrap();
            let expected = canonical.to_string_lossy().into_owned();
            let raw = file.to_string_lossy().into_owned();

            let result = ctl.open_in_browser(raw).await.unwrap();
            assert_eq!(result, json!({ "opened": expected }));
        }

        assert_eq!(opener.targets().len(), 3);
    }

    #[tokio::test]
    async fn open_in_browser_accepts_browser_urls_without_touching_disk() {
        let roots = roots();
        let opener = FakeOpener::new();
        let ctl = roots.host(opener.clone());

        for url in [
            "https://example.com",
            "http://localhost:8080/a?b=c",
            "  https://example.com/trimmed  ",
        ] {
            ctl.open_in_browser(url.to_string()).await.unwrap();
        }

        assert_eq!(
            opener.targets(),
            vec![
                "https://example.com",
                "http://localhost:8080/a?b=c",
                "https://example.com/trimmed"
            ]
        );
    }

    #[tokio::test]
    async fn open_in_browser_accepts_file_url_for_allowed_html() {
        let roots = roots();
        let opener = FakeOpener::new();
        let ctl = roots.host(opener.clone());
        let file = roots.workspace.join("with space.html");
        write_html(&file);
        let canonical = std::fs::canonicalize(&file).unwrap();
        let expected = canonical.to_string_lossy().into_owned();
        let file_url = url::Url::from_file_path(&canonical).unwrap().to_string();
        assert!(file_url.contains("%20"), "{file_url}");

        let result = ctl.open_in_browser(file_url).await.unwrap();
        assert_eq!(result, json!({ "opened": expected }));
        assert_eq!(opener.targets(), vec![expected]);
    }

    #[tokio::test]
    async fn open_in_browser_rejects_local_files_outside_policy_without_calling_opener() {
        let roots = roots();
        let opener = FakeOpener::new();
        let ctl = roots.host(opener.clone());

        let png = roots.workspace.join("image.png");
        std::fs::write(&png, b"<html>").unwrap();
        let markdown = roots.workspace.join("notes.md");
        std::fs::write(&markdown, b"<html>").unwrap();
        let text = roots.workspace.join("notes.txt");
        std::fs::write(&text, b"<html>").unwrap();
        let html_dir = roots.workspace.join("dir.html");
        std::fs::create_dir_all(&html_dir).unwrap();
        let script_html = roots.workspace.join("script.html");
        std::fs::write(&script_html, b"#!/bin/sh\necho hi\n").unwrap();
        let plain_text_html = roots.workspace.join("plain.html");
        std::fs::write(&plain_text_html, b"just text").unwrap();
        let outside = roots._dir.path().join("outside.html");
        write_html(&outside);
        let link = roots.workspace.join("escape.html");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let cases = vec![
            png.to_string_lossy().into_owned(),
            markdown.to_string_lossy().into_owned(),
            text.to_string_lossy().into_owned(),
            html_dir.to_string_lossy().into_owned(),
            script_html.to_string_lossy().into_owned(),
            plain_text_html.to_string_lossy().into_owned(),
            outside.to_string_lossy().into_owned(),
            link.to_string_lossy().into_owned(),
            roots
                .workspace
                .join("missing.html")
                .to_string_lossy()
                .into_owned(),
            "/etc/passwd".to_string(),
            "file:///etc/passwd".to_string(),
            format!("file://{}", outside.to_string_lossy()),
            format!(
                "file://{}",
                roots.workspace.join("missing.html").to_string_lossy()
            ),
        ];

        for target in cases {
            let error = ctl.open_in_browser(target.clone()).await.unwrap_err();
            let message = error.to_string();
            assert!(!message.is_empty(), "target {target:?}");
            if target == "file:///etc/passwd"
                || target == "/etc/passwd"
                || target.contains("missing.html")
            {
                assert!(
                    message.contains("no such file")
                        || message.contains("file must be an HTML document"),
                    "target {target:?}: {message}"
                );
            }
        }
        assert!(opener.targets().is_empty());
    }

    #[tokio::test]
    async fn open_in_browser_policy_failures_use_clear_message() {
        let roots = roots();
        let opener = FakeOpener::new();
        let ctl = roots.host(opener.clone());
        let outside = roots._dir.path().join("outside.html");
        write_html(&outside);
        let link = roots.workspace.join("escape.html");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let script = roots.workspace.join("script.html");
        std::fs::write(&script, b"#!/bin/sh\n").unwrap();
        let dir = roots.workspace.join("dir.html");
        std::fs::create_dir_all(&dir).unwrap();

        for target in [
            outside.to_string_lossy().into_owned(),
            link.to_string_lossy().into_owned(),
            script.to_string_lossy().into_owned(),
            dir.to_string_lossy().into_owned(),
        ] {
            let error = ctl.open_in_browser(target.clone()).await.unwrap_err();
            assert!(
                error.to_string().contains(
                    "file must be an HTML document under the workspace or session directory or temp directory"
                ),
                "target {target:?}: {error}"
            );
            assert!(error.to_string().contains(&target), "{error}");
        }
        assert!(opener.targets().is_empty());
    }

    #[tokio::test]
    async fn open_in_browser_accepts_bom_and_whitespace_before_html_tag() {
        let roots = roots();
        let opener = FakeOpener::new();
        let ctl = roots.host(opener.clone());
        let file = roots.workspace.join("bom.html");
        std::fs::write(&file, b"\xEF\xBB\xBF  \n\t<html>").unwrap();

        let canonical = std::fs::canonicalize(&file).unwrap();
        let expected = canonical.to_string_lossy().into_owned();
        let result = ctl
            .open_in_browser(file.to_string_lossy().into_owned())
            .await
            .unwrap();
        assert_eq!(result, json!({ "opened": expected }));
    }

    #[tokio::test]
    async fn open_in_browser_rejects_bad_targets_without_calling_the_opener() {
        let roots = roots();
        let opener = FakeOpener::new();
        let ctl = roots.host(opener.clone());

        for target in [
            "",
            "   ",
            "/definitely/not/here",
            "javascript:alert(1)",
            "ftp://example.com/file.html",
            "data:text/html,<html></html>",
            "https://example.com\nnext",
            "file://remote-host/share/a.html",
        ] {
            let error = ctl.open_in_browser(target.to_string()).await.unwrap_err();
            let message = error.to_string();
            assert!(!message.is_empty(), "target {target:?}");
            assert_eq!(error.kind(), CtlErrorKind::Method, "target {target:?}");
            if target.starts_with("file://remote") {
                assert!(message.contains("local path"), "{message}");
            }
        }
        assert!(opener.targets().is_empty());
    }

    #[test]
    fn safe_target_accepts_browser_urls_and_existing_paths_only() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.md");
        std::fs::write(&file, b"notes").unwrap();

        assert_eq!(
            safe_target("https://example.com/a?b=c"),
            Some("https://example.com/a?b=c".to_string())
        );
        assert_eq!(
            safe_target("file:///tmp/x"),
            Some("file:///tmp/x".to_string())
        );
        assert_eq!(
            safe_target(&file.to_string_lossy()),
            Some(file.to_string_lossy().into_owned())
        );
        assert_eq!(safe_target("/definitely/not/here"), None);
        assert_eq!(safe_target("javascript:alert(1)"), None);
        assert_eq!(safe_target("https://example.com\nnext"), None);
    }

    #[tokio::test]
    async fn open_in_browser_reports_opener_failures_as_method_errors() {
        let roots = roots();
        let ctl = roots.host(FakeOpener::failing());
        let file = roots.workspace.join("a.html");
        write_html(&file);

        let error = ctl
            .open_in_browser(file.to_string_lossy().into_owned())
            .await
            .unwrap_err();

        assert!(error.to_string().contains("opener unavailable"));
    }

    #[tokio::test]
    async fn unwired_methods_return_method_errors() {
        struct Bare;
        #[async_trait]
        impl CtlHandler for Bare {
            async fn open_in_browser(&self, _target: String) -> CtlResult<Value> {
                Err(CtlError::method("nope"))
            }
        }

        let bare = Bare;
        assert!(bare.subagent_spawn("p".into(), None).await.is_err());
        assert!(bare.subagent_wait("id".into()).await.is_err());
        assert!(bare.subagent_status("id".into()).await.is_err());
        assert!(bare.skill("deploy".into(), false).await.is_err());
        assert!(bare.compact().await.is_err());
        assert!(bare
            .mcp_call("s".into(), "t".into(), json!({}))
            .await
            .is_err());
        assert!(bare.mcp_list(None).await.is_err());
        assert!(bare.mcp_describe("s".into(), None).await.is_err());
    }
}
