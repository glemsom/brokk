//! Confirmation gate for host-privileged control-plane methods.
//! Contract: `docs/architecture/ctl-mcp-prompt.md` — ctl and subagents.

use std::fmt;
use std::sync::{Arc, RwLock};

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::config::{ApprovalConfig, Config};
use crate::ctl::methods::{CtlError, CtlResult};
use crate::ctl::peer::{PeerIdentity, PeerOrigin};
use crate::ctl::proto::Method;

/// Upper bound for caller-derived text shown in a confirmation dialog.
pub const MAX_DETAIL_CHARS: usize = 160;

/// Context shown to the user before approving a host-privileged call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlPlaneDetail {
    OpenInBrowser {
        target: String,
    },
    SubagentSpawn {
        name: Option<String>,
        prompt_preview: String,
    },
    McpCall {
        server: String,
        tool: String,
    },
    McpList {
        server: Option<String>,
    },
    McpDescribe {
        server: String,
        tool: Option<String>,
    },
}

impl ControlPlaneDetail {
    /// Display rows shown in the confirmation modal, in label/value order.
    pub fn fields(&self) -> Vec<(&'static str, String)> {
        match self {
            Self::OpenInBrowser { target } => vec![("Target", target.clone())],
            Self::SubagentSpawn {
                name,
                prompt_preview,
            } => vec![
                (
                    "Name",
                    name.clone().unwrap_or_else(|| "(from prompt)".to_string()),
                ),
                ("Prompt", prompt_preview.clone()),
            ],
            Self::McpCall { server, tool } => {
                vec![("Server", server.clone()), ("Tool", tool.clone())]
            }
            Self::McpList { server } => vec![(
                "Server",
                server
                    .clone()
                    .unwrap_or_else(|| "all configured".to_string()),
            )],
            Self::McpDescribe { server, tool } => vec![
                ("Server", server.clone()),
                (
                    "Tool",
                    tool.clone().unwrap_or_else(|| "all tools".to_string()),
                ),
            ],
        }
    }
}

/// A pending confirmation routed to the TUI.
pub struct ControlPlaneApprovalRequest {
    /// Session whose control-plane server received the call.
    pub session_id: String,
    /// Kernel-classified origin of the caller.
    pub origin: PeerOrigin,
    pub method: Method,
    pub detail: ControlPlaneDetail,
    /// `true` approves the call, `false` denies it.
    pub reply: oneshot::Sender<bool>,
}

impl fmt::Debug for ControlPlaneApprovalRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlPlaneApprovalRequest")
            .field("session_id", &self.session_id)
            .field("origin", &self.origin)
            .field("method", &self.method)
            .field("detail", &self.detail)
            .finish_non_exhaustive()
    }
}

/// Per-server gate that routes non-host confirmations to the shared TUI
/// channel. A gate without a sender still auto-approves methods enabled by the
/// live [`ApprovalConfig`] and refuses the rest.
#[derive(Debug, Clone, Default)]
pub struct ControlPlaneGate {
    interactive: Option<(mpsc::UnboundedSender<ControlPlaneApprovalRequest>, String)>,
    config: Option<Arc<RwLock<Config>>>,
}

impl ControlPlaneGate {
    /// Builds a gate that can prompt the interactive user.
    pub fn new(
        requests: mpsc::UnboundedSender<ControlPlaneApprovalRequest>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            interactive: Some((requests, session_id.into())),
            config: None,
        }
    }

    /// Shares the session config so settings toggles apply to gate decisions
    /// without restarting the ctl servers.
    pub fn with_config(mut self, config: Arc<RwLock<Config>>) -> Self {
        self.config = Some(config);
        self
    }

    /// Builds a gate with no interactive user; non-host calls are refused
    /// unless auto-approved by the approval settings.
    pub fn headless() -> Self {
        Self::default()
    }

    fn approval_config(&self) -> ApprovalConfig {
        match &self.config {
            Some(config) => config
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .approval
                .clone(),
            None => ApprovalConfig::default(),
        }
    }

    fn auto_approved(&self, method: Method) -> bool {
        let approval = self.approval_config();
        match method {
            Method::OpenInBrowser => approval.auto_approve_open_in_browser,
            Method::McpList | Method::McpDescribe => approval.auto_approve_mcp_metadata,
            Method::McpCall => approval.auto_approve_mcp_call,
            Method::SubagentSpawn => approval.auto_approve_subagent_spawn,
            Method::SubagentWait | Method::SubagentStatus | Method::Skill | Method::Compact => {
                false
            }
        }
    }

    /// Authorizes `method` for a peer. Host callers, routine in-sandbox
    /// methods, and methods enabled in [`ApprovalConfig`] pass immediately;
    /// everything else needs a user decision.
    pub async fn authorize(
        &self,
        identity: &PeerIdentity,
        method: Method,
        detail: ControlPlaneDetail,
    ) -> CtlResult<()> {
        if identity.origin == PeerOrigin::Host || !method.requires_confirmation_from_non_host() {
            return Ok(());
        }
        if self.auto_approved(method) {
            return Ok(());
        }
        let caller = match identity.origin {
            PeerOrigin::Sandbox => "sandbox-originated",
            PeerOrigin::Unknown => "unclassified",
            PeerOrigin::Host => "host-originated",
        };
        let Some((sender, session_id)) = &self.interactive else {
            return Err(CtlError::method(format!(
                "{caller} {method_name} requires user confirmation, but no interactive user is available",
                method_name = method.name()
            )));
        };
        let (reply, response) = oneshot::channel();
        sender
            .send(ControlPlaneApprovalRequest {
                session_id: session_id.clone(),
                origin: identity.origin,
                method,
                detail,
                reply,
            })
            .map_err(|_| {
                CtlError::method(format!(
                    "{caller} {method_name} requires user confirmation, but the interactive user is unavailable",
                    method_name = method.name()
                ))
            })?;
        match response.await {
            Ok(true) => Ok(()),
            Ok(false) => Err(CtlError::method(format!(
                "{caller} {method_name} was denied by the user",
                method_name = method.name()
            ))),
            Err(_) => Err(CtlError::method(format!(
                "{caller} {method_name} was not confirmed because the interactive prompt closed",
                method_name = method.name()
            ))),
        }
    }
}

/// Cleans caller-derived text for display: replaces control characters with
/// spaces, collapses whitespace, and truncates to [`MAX_DETAIL_CHARS`].
pub fn clean_detail(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_DETAIL_CHARS {
        return collapsed;
    }
    let prefix: String = collapsed
        .chars()
        .take(MAX_DETAIL_CHARS.saturating_sub(1))
        .collect();
    format!("{}…", prefix.trim_end())
}

/// Extracts and validates the display context for a gated method. Missing or
/// mistyped parameters fail here, before any confirmation prompt is shown.
pub fn approval_detail(method: Method, params: &Value) -> CtlResult<ControlPlaneDetail> {
    let string = |key: &str| -> CtlResult<String> {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(|value| value.to_string())
            .ok_or_else(|| CtlError::method(format!("missing string parameter: {key}")))
    };
    let optional_string = |key: &str| -> CtlResult<Option<String>> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(CtlError::method(format!(
                "parameter {key} must be a string"
            ))),
        }
    };
    match method {
        Method::OpenInBrowser => Ok(ControlPlaneDetail::OpenInBrowser {
            target: clean_detail(&string("target")?),
        }),
        Method::SubagentSpawn => {
            let prompt = string("prompt")?;
            let name = optional_string("name")?.map(|name| clean_detail(&name));
            Ok(ControlPlaneDetail::SubagentSpawn {
                name,
                prompt_preview: clean_detail(&prompt),
            })
        }
        Method::McpCall => {
            let server = clean_detail(&string("server")?);
            let tool = clean_detail(&string("tool")?);
            match params.get("arguments") {
                None | Some(Value::Null) | Some(Value::Object(_)) => {}
                Some(_) => {
                    return Err(CtlError::method(
                        "parameter arguments must be a JSON object",
                    ))
                }
            }
            Ok(ControlPlaneDetail::McpCall { server, tool })
        }
        Method::McpList => Ok(ControlPlaneDetail::McpList {
            server: optional_string("server")?.map(|server| clean_detail(&server)),
        }),
        Method::McpDescribe => Ok(ControlPlaneDetail::McpDescribe {
            server: clean_detail(&string("server")?),
            tool: optional_string("tool")?.map(|tool| clean_detail(&tool)),
        }),
        Method::SubagentWait | Method::SubagentStatus | Method::Skill | Method::Compact => Err(
            CtlError::method(format!("{} is not a host-privileged method", method.name())),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox() -> PeerIdentity {
        PeerIdentity {
            origin: PeerOrigin::Sandbox,
            pid: Some(1),
            uid: 1000,
        }
    }

    fn host() -> PeerIdentity {
        PeerIdentity {
            origin: PeerOrigin::Host,
            pid: Some(1),
            uid: 1000,
        }
    }

    fn unknown() -> PeerIdentity {
        PeerIdentity {
            origin: PeerOrigin::Unknown,
            pid: None,
            uid: 1000,
        }
    }

    fn detail() -> ControlPlaneDetail {
        ControlPlaneDetail::McpCall {
            server: "docs".to_string(),
            tool: "search".to_string(),
        }
    }

    #[tokio::test]
    async fn headless_gate_refuses_sandbox_callers_with_a_clear_reason() {
        let gate = ControlPlaneGate::headless();
        let error = gate
            .authorize(&sandbox(), Method::McpCall, detail())
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("sandbox-originated"), "{message}");
        assert!(message.contains("mcp_call"), "{message}");
        assert!(message.contains("requires user confirmation"), "{message}");
        assert!(message.contains("no interactive user"), "{message}");
    }

    #[tokio::test]
    async fn unknown_origin_is_gated_like_a_sandbox_caller() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let gate = ControlPlaneGate::new(tx, "session-1");
        let responder = tokio::spawn(async move {
            let request = rx.recv().await.expect("confirmation request");
            assert_eq!(request.method, Method::McpCall);
            request.reply.send(false).unwrap();
        });
        let error = gate
            .authorize(&unknown(), Method::McpCall, detail())
            .await
            .unwrap_err();
        responder.await.unwrap();
        let message = error.to_string();
        assert!(message.contains("unclassified"), "{message}");
        assert!(message.contains("denied by the user"), "{message}");
    }

    #[tokio::test]
    async fn host_callers_do_not_prompt_or_need_a_ui() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let gate = ControlPlaneGate::new(tx, "session-1");
        gate.authorize(&host(), Method::McpCall, detail())
            .await
            .unwrap();
        assert!(rx.try_recv().is_err(), "host callers must not prompt");
    }

    #[tokio::test]
    async fn sandbox_caller_gets_exactly_the_users_decision() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let gate = ControlPlaneGate::new(tx, "session-9");

        let approve = {
            let gate = gate.clone();
            tokio::spawn(async move { gate.authorize(&sandbox(), Method::McpCall, detail()).await })
        };
        let request = rx.recv().await.expect("confirmation request");
        assert_eq!(request.session_id, "session-9");
        assert_eq!(request.method, Method::McpCall);
        assert_eq!(request.detail, detail());
        request.reply.send(true).unwrap();
        approve.await.unwrap().unwrap();

        let deny = {
            let gate = gate.clone();
            tokio::spawn(async move { gate.authorize(&sandbox(), Method::McpCall, detail()).await })
        };
        let request = rx.recv().await.expect("confirmation request");
        request.reply.send(false).unwrap();
        let error = deny.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("denied by the user"));
    }

    #[tokio::test]
    async fn client_disconnect_cancels_the_wait_cleanly() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let gate = ControlPlaneGate::new(tx, "session-9");
        let waiting =
            tokio::spawn(
                async move { gate.authorize(&sandbox(), Method::McpCall, detail()).await },
            );
        let request = rx.recv().await.expect("confirmation request");
        waiting.abort();
        let _ = waiting.await;
        assert!(request.reply.is_closed());
        assert!(
            request.reply.send(true).is_err(),
            "a late decision must not panic or approve a disconnected caller"
        );
    }

    #[tokio::test]
    async fn default_auto_approves_mcp_metadata_and_subagent_spawn() {
        let gate = ControlPlaneGate::headless();
        let cases = [
            (
                Method::McpList,
                ControlPlaneDetail::McpList { server: None },
            ),
            (
                Method::McpDescribe,
                ControlPlaneDetail::McpDescribe {
                    server: "docs".to_string(),
                    tool: None,
                },
            ),
            (
                Method::SubagentSpawn,
                ControlPlaneDetail::SubagentSpawn {
                    name: None,
                    prompt_preview: "inspect".to_string(),
                },
            ),
        ];
        for (method, detail) in cases {
            gate.authorize(&sandbox(), method, detail)
                .await
                .unwrap_or_else(|error| panic!("{method:?} should be auto-approved: {error}"));
        }

        for (method, detail) in [
            (
                Method::OpenInBrowser,
                ControlPlaneDetail::OpenInBrowser {
                    target: "https://example.com".to_string(),
                },
            ),
            (Method::McpCall, detail()),
        ] {
            let error = gate
                .authorize(&sandbox(), method, detail)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("requires user confirmation"));
        }
    }

    #[tokio::test]
    async fn browser_and_mcp_call_auto_approve_toggles_are_independent_and_live() {
        let config = Arc::new(RwLock::new(Config::default()));
        let gate = ControlPlaneGate::headless().with_config(config.clone());
        let browser = || ControlPlaneDetail::OpenInBrowser {
            target: "https://example.com".to_string(),
        };

        let error = gate
            .authorize(&sandbox(), Method::OpenInBrowser, browser())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("requires user confirmation"));
        let error = gate
            .authorize(&sandbox(), Method::McpCall, detail())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("requires user confirmation"));

        config
            .write()
            .unwrap()
            .approval
            .auto_approve_open_in_browser = true;
        gate.authorize(&sandbox(), Method::OpenInBrowser, browser())
            .await
            .unwrap();
        let error = gate
            .authorize(&sandbox(), Method::McpCall, detail())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("requires user confirmation"));

        config.write().unwrap().approval.auto_approve_mcp_call = true;
        gate.authorize(&sandbox(), Method::McpCall, detail())
            .await
            .unwrap();

        config
            .write()
            .unwrap()
            .approval
            .auto_approve_open_in_browser = false;
        config.write().unwrap().approval.auto_approve_mcp_call = false;
        assert!(gate
            .authorize(&sandbox(), Method::OpenInBrowser, browser())
            .await
            .unwrap_err()
            .to_string()
            .contains("requires user confirmation"));
        assert!(gate
            .authorize(&sandbox(), Method::McpCall, detail())
            .await
            .unwrap_err()
            .to_string()
            .contains("requires user confirmation"));
    }

    #[tokio::test]
    async fn approval_settings_can_require_confirmation_again() {
        let config = Arc::new(RwLock::new(Config {
            approval: ApprovalConfig {
                auto_approve_open_in_browser: false,
                auto_approve_mcp_metadata: false,
                auto_approve_mcp_call: false,
                auto_approve_subagent_spawn: false,
            },
            ..Default::default()
        }));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let gate = ControlPlaneGate::new(tx, "session-1").with_config(config.clone());

        let waiting = {
            let gate = gate.clone();
            tokio::spawn(async move {
                gate.authorize(
                    &sandbox(),
                    Method::McpList,
                    ControlPlaneDetail::McpList { server: None },
                )
                .await
            })
        };
        let request = rx.recv().await.expect("confirmation request");
        assert_eq!(request.method, Method::McpList);
        request.reply.send(false).unwrap();
        assert!(waiting
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("denied by the user"));

        let headless = ControlPlaneGate::headless().with_config(config);
        let error = headless
            .authorize(
                &sandbox(),
                Method::SubagentSpawn,
                ControlPlaneDetail::SubagentSpawn {
                    name: None,
                    prompt_preview: "inspect".to_string(),
                },
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("requires user confirmation"));
    }

    #[tokio::test]
    async fn approval_setting_toggles_apply_live_to_gate() {
        let config = Arc::new(RwLock::new(Config::default()));
        let gate = ControlPlaneGate::headless().with_config(config.clone());

        gate.authorize(
            &sandbox(),
            Method::McpDescribe,
            ControlPlaneDetail::McpDescribe {
                server: "docs".to_string(),
                tool: None,
            },
        )
        .await
        .unwrap();

        config.write().unwrap().approval.auto_approve_mcp_metadata = false;
        let error = gate
            .authorize(
                &sandbox(),
                Method::McpDescribe,
                ControlPlaneDetail::McpDescribe {
                    server: "docs".to_string(),
                    tool: None,
                },
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("requires user confirmation"));

        // The subagent toggle is independent and still auto-approves.
        gate.authorize(
            &sandbox(),
            Method::SubagentSpawn,
            ControlPlaneDetail::SubagentSpawn {
                name: None,
                prompt_preview: "inspect".to_string(),
            },
        )
        .await
        .unwrap();
    }

    #[test]
    fn clean_detail_strips_controls_collapses_space_and_truncates() {
        assert_eq!(clean_detail(" a\n\tb\u{1b}c "), "a b c");
        let long = clean_detail(&"x".repeat(MAX_DETAIL_CHARS + 10));
        assert_eq!(long.chars().count(), MAX_DETAIL_CHARS);
        assert!(long.ends_with('…'));
    }
}
