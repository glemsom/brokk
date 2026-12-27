//! Escape-hatch methods: open_in_browser, notify, subagent, skill.
//!
//! [`CtlHandler`] is the seam between the transport ([`super::server`]) and the
//! product. [`HostCtl`] serves the host-side methods (`open_in_browser`,
//! `notify`); the skill and subagent wrappers implement the rest:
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
//!     // notify likewise delegates; skill/subagent_* are implemented here.
//! }
//! ```
//!
//! Every default method is a *method error* (`exit 1` at the CLI), never a
//! silent success, so a model that calls a method the running build has not
//! wired up gets actionable feedback.

use std::io;
use std::path::Path;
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
    /// Opens a local file or an `http`/`https`/`file` URL in the user's
    /// browser. Returns `{"opened": <target>}`.
    async fn open_in_browser(&self, target: String) -> CtlResult<Value>;

    /// Shows a desktop notification through the user's session bus. Returns
    /// `{"notified": true}`.
    async fn notify(&self, title: String, body: String) -> CtlResult<Value>;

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

/// Shows a desktop notification. Injectable so tests never touch D-Bus.
#[async_trait]
pub trait Notifier: Send + Sync {
    /// Shows one notification, waiting only until the bus accepts it.
    async fn notify(&self, title: &str, body: &str) -> CtlResult<()>;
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

/// Default notifier: `notify-rust` over the session D-Bus.
#[derive(Debug, Default, Clone, Copy)]
pub struct DesktopNotifier;

#[async_trait]
impl Notifier for DesktopNotifier {
    async fn notify(&self, title: &str, body: &str) -> CtlResult<()> {
        notify_rust::Notification::new()
            .appname("brokk")
            .summary(title)
            .body(body)
            .show_async()
            .await
            .map(|_handle| ())
            .map_err(|source| CtlError::method(format!("notification failed: {source}")))
    }
}

/// The default handler: host-side browser and notification methods.
///
/// Subagent and skill methods keep the trait defaults; wrappers compose them
/// around this handler.
pub struct HostCtl {
    opener: Arc<dyn Opener>,
    notifier: Arc<dyn Notifier>,
}

impl HostCtl {
    /// Builds the production handler (`xdg-open` + session D-Bus).
    pub fn new() -> Self {
        Self {
            opener: Arc::new(XdgOpen),
            notifier: Arc::new(DesktopNotifier),
        }
    }

    pub fn with_parts(opener: Arc<dyn Opener>, notifier: Arc<dyn Notifier>) -> Self {
        Self { opener, notifier }
    }
}

impl Default for HostCtl {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl CtlHandler for HostCtl {
    async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
        let target = validate_target(&target)?;
        self.opener
            .open(&target)
            .map_err(|source| CtlError::method(format!("failed to open {target}: {source}")))?;
        Ok(json!({ "opened": target }))
    }

    async fn notify(&self, title: String, body: String) -> CtlResult<Value> {
        let title = title.trim();
        if title.is_empty() {
            return Err(CtlError::method("notification title must not be empty"));
        }
        self.notifier.notify(title, &body).await?;
        Ok(json!({ "notified": true }))
    }
}

/// Returns the validated target when it is safe to hand to the host opener.
///
/// Shared by the escape-hatch handler and the TUI transcript links so both
/// accept exactly the same targets: `http`, `https`, or `file` URLs, or an
/// existing local path. Unsafe schemes and control characters are rejected.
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

/// Human-readable label used by `brokk ctl --list`.
pub fn method_documentation() -> Vec<(String, String)> {
    vec![
        (
            "open_in_browser <path|url>".to_string(),
            "Open a file (must exist) or an http/https/file URL in the user's browser.".to_string(),
        ),
        (
            "notify --title <t> --body <b>".to_string(),
            "Show a desktop notification via the user's session bus.".to_string(),
        ),
        (
            "subagent --prompt <p> [--name <title>] | --wait <id> | --status <id>".to_string(),
            "Spawn, wait for, or inspect a subagent job.".to_string(),
        ),
        (
            "skill [--force] <name>".to_string(),
            "Print a resolved skill (already-active skills return a short note; --force re-renders)."
                .to_string(),
        ),
        (
            "compact".to_string(),
            "Compact the working context now through the guarded last-resort path."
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

    struct FakeNotifier {
        calls: Mutex<Vec<(String, String)>>,
    }

    impl FakeNotifier {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> Vec<(String, String)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Notifier for FakeNotifier {
        async fn notify(&self, title: &str, body: &str) -> CtlResult<()> {
            self.calls
                .lock()
                .unwrap()
                .push((title.to_string(), body.to_string()));
            Ok(())
        }
    }

    fn host(opener: Arc<FakeOpener>, notifier: Arc<FakeNotifier>) -> HostCtl {
        HostCtl::with_parts(opener, notifier)
    }

    #[tokio::test]
    async fn open_in_browser_opens_an_existing_path() {
        let opener = FakeOpener::new();
        let notifier = FakeNotifier::new();
        let ctl = host(opener.clone(), notifier);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("image.png");
        std::fs::write(&file, b"png").unwrap();
        let target = file.to_string_lossy().into_owned();

        let result = ctl.open_in_browser(target.clone()).await.unwrap();

        assert_eq!(result, json!({ "opened": target }));
        assert_eq!(opener.targets(), vec![target]);
    }

    #[tokio::test]
    async fn open_in_browser_accepts_browser_urls_without_touching_disk() {
        let opener = FakeOpener::new();
        let ctl = host(opener.clone(), FakeNotifier::new());

        for url in [
            "https://example.com",
            "http://localhost:8080/a?b=c",
            "file:///tmp/x",
        ] {
            ctl.open_in_browser(url.to_string()).await.unwrap();
        }

        assert_eq!(
            opener.targets(),
            vec![
                "https://example.com",
                "http://localhost:8080/a?b=c",
                "file:///tmp/x"
            ]
        );
    }

    #[tokio::test]
    async fn open_in_browser_rejects_bad_targets_without_calling_the_opener() {
        let opener = FakeOpener::new();
        let ctl = host(opener.clone(), FakeNotifier::new());

        for target in [
            "",
            "   ",
            "/definitely/not/here",
            "javascript:alert(1)",
            "https://example.com\nnext",
        ] {
            let error = ctl.open_in_browser(target.to_string()).await.unwrap_err();
            assert!(!error.to_string().is_empty(), "target {target:?}");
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
        let ctl = host(FakeOpener::failing(), FakeNotifier::new());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"a").unwrap();

        let error = ctl
            .open_in_browser(file.to_string_lossy().into_owned())
            .await
            .unwrap_err();

        assert!(error.to_string().contains("opener unavailable"));
    }

    #[tokio::test]
    async fn notify_uses_the_injected_notifier() {
        let notifier = FakeNotifier::new();
        let ctl = host(FakeOpener::new(), notifier.clone());

        let result = ctl
            .notify("Build".to_string(), "all green".to_string())
            .await
            .unwrap();

        assert_eq!(result, json!({ "notified": true }));
        assert_eq!(
            notifier.calls(),
            vec![("Build".to_string(), "all green".to_string())]
        );
    }

    #[tokio::test]
    async fn notify_rejects_an_empty_title() {
        let notifier = FakeNotifier::new();
        let ctl = host(FakeOpener::new(), notifier.clone());

        let error = ctl
            .notify("  ".to_string(), "body".to_string())
            .await
            .unwrap_err();

        assert!(error.to_string().contains("title"));
        assert!(notifier.calls().is_empty());
    }

    #[tokio::test]
    async fn unwired_methods_return_method_errors() {
        struct Bare;
        #[async_trait]
        impl CtlHandler for Bare {
            async fn open_in_browser(&self, _target: String) -> CtlResult<Value> {
                Err(CtlError::method("nope"))
            }
            async fn notify(&self, _title: String, _body: String) -> CtlResult<Value> {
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
