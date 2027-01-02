//! Wire protocol for the escape hatch: one newline-delimited JSON
//! request/response pair per connection.
//!
//! The envelope carries a version (`"v": 1`); peers reject any other version.
//! Requests are
//! `{"v":1,"method":"...","params":{...}}`; replies are either
//! `{"v":1,"ok":true,"result":...}` or `{"v":1,"ok":false,"error":"..."}`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ctl::methods::CtlErrorKind;

/// Protocol version understood by this build.
pub const PROTOCOL_VERSION: u32 = 1;

/// One escape-hatch request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// Protocol version. A server rejects anything but [`PROTOCOL_VERSION`].
    pub v: u32,
    pub method: String,
    /// Method-specific parameters; defaults to JSON null.
    #[serde(default)]
    pub params: Value,
}

impl Request {
    /// Builds a version-1 request.
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            method: method.into(),
            params,
        }
    }
}

/// One escape-hatch reply: exactly one of `result` or `error` is set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    /// Protocol version of the responder.
    pub v: u32,
    /// `true` when `result` is meaningful.
    pub ok: bool,
    /// Successful payload; omitted on errors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Human-readable method error; omitted on success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Additive error classification; omitted for ordinary method errors so
    /// old peers and snapshots stay unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<CtlErrorKind>,
}

impl Response {
    pub fn ok(result: Value) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            ok: true,
            result: Some(result),
            error: None,
            error_kind: None,
        }
    }

    /// Failed reply carrying a method error message.
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some(message.into()),
            error_kind: None,
        }
    }

    /// Failed reply with an explicit error classification.
    pub fn error_with_kind(message: impl Into<String>, kind: CtlErrorKind) -> Self {
        match kind {
            CtlErrorKind::Method => Self::error(message),
            other => Self {
                v: PROTOCOL_VERSION,
                ok: false,
                result: None,
                error: Some(message.into()),
                error_kind: Some(other),
            },
        }
    }
}

/// A method the escape hatch can dispatch.
///
/// The wire names are stable; the CLI maps its ergonomic argument shape onto
/// them. New methods should live host-side and be something the user would
/// plausibly want from the escape hatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    OpenInBrowser,
    SubagentSpawn,
    SubagentWait,
    SubagentStatus,
    /// Print a resolved skill, or its short already-active note.
    Skill,
    /// Run manual working-context compaction now.
    Compact,
    /// Call one MCP tool with JSON arguments.
    McpCall,
    /// List configured MCP servers and tools.
    McpList,
    /// Describe MCP tool schemas.
    McpDescribe,
}

impl Method {
    /// Every method, in documentation order.
    pub const ALL: [Method; 9] = [
        Method::OpenInBrowser,
        Method::SubagentSpawn,
        Method::SubagentWait,
        Method::SubagentStatus,
        Method::Skill,
        Method::Compact,
        Method::McpCall,
        Method::McpList,
        Method::McpDescribe,
    ];

    /// Parses a wire method name.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "open_in_browser" => Some(Self::OpenInBrowser),
            "subagent_spawn" => Some(Self::SubagentSpawn),
            "subagent_wait" => Some(Self::SubagentWait),
            "subagent_status" => Some(Self::SubagentStatus),
            "skill" => Some(Self::Skill),
            "compact" => Some(Self::Compact),
            "mcp_call" => Some(Self::McpCall),
            "mcp_list" => Some(Self::McpList),
            "mcp_describe" => Some(Self::McpDescribe),
            _ => None,
        }
    }

    /// Stable wire name for this method.
    pub fn name(self) -> &'static str {
        match self {
            Self::OpenInBrowser => "open_in_browser",
            Self::SubagentSpawn => "subagent_spawn",
            Self::SubagentWait => "subagent_wait",
            Self::SubagentStatus => "subagent_status",
            Self::Skill => "skill",
            Self::Compact => "compact",
            Self::McpCall => "mcp_call",
            Self::McpList => "mcp_list",
            Self::McpDescribe => "mcp_describe",
        }
    }

    /// Whether a non-host caller needs explicit user confirmation for this
    /// method.
    ///
    /// Host-privileged effects — launching the host browser, spending provider
    /// budget on a subagent, and spawning/connecting host MCP servers or
    /// calling their tools — are gated for sandbox-originated and unclassified
    /// peers. Routine in-sandbox tooling (`skill`, `compact`, and reading an
    /// existing subagent job) stays ungated.
    pub fn requires_confirmation_from_sandbox(self) -> bool {
        match self {
            Self::OpenInBrowser
            | Self::SubagentSpawn
            | Self::McpCall
            | Self::McpList
            | Self::McpDescribe => true,
            Self::SubagentWait | Self::SubagentStatus | Self::Skill | Self::Compact => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_round_trips_with_version_and_params() {
        let request = Request::new("open_in_browser", json!({ "target": "/tmp/a.png" }));
        let line = serde_json::to_string(&request).unwrap();
        assert_eq!(
            line,
            r#"{"v":1,"method":"open_in_browser","params":{"target":"/tmp/a.png"}}"#
        );

        let parsed: Request = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, request);
    }

    #[test]
    fn request_params_default_to_null() {
        let parsed: Request = serde_json::from_str(r#"{"v":1,"method":"compact"}"#).unwrap();
        assert_eq!(parsed.params, Value::Null);
    }

    #[test]
    fn success_response_omits_error() {
        let response = Response::ok(json!({ "opened": "/tmp/a.png" }));
        let line = serde_json::to_string(&response).unwrap();
        assert_eq!(
            line,
            r#"{"v":1,"ok":true,"result":{"opened":"/tmp/a.png"}}"#
        );

        let parsed: Response = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, response);
    }

    #[test]
    fn error_response_omits_result() {
        let response = Response::error("unknown method: nope");
        let line = serde_json::to_string(&response).unwrap();
        assert_eq!(line, r#"{"v":1,"ok":false,"error":"unknown method: nope"}"#);

        let parsed: Response = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, response);
    }

    #[test]
    fn every_method_parses_from_its_wire_name() {
        for method in Method::ALL {
            assert_eq!(Method::parse(method.name()), Some(method));
        }
    }

    #[test]
    fn unknown_methods_do_not_parse() {
        assert_eq!(Method::parse("exec"), None);
        assert_eq!(Method::parse("OpenInBrowser"), None);
        assert_eq!(Method::parse(""), None);
    }

    #[test]
    fn host_privileged_methods_require_sandbox_confirmation() {
        for method in [
            Method::OpenInBrowser,
            Method::SubagentSpawn,
            Method::McpCall,
            Method::McpList,
            Method::McpDescribe,
        ] {
            assert!(
                method.requires_confirmation_from_sandbox(),
                "{} must be gated for sandbox callers",
                method.name()
            );
        }
        for method in [
            Method::SubagentWait,
            Method::SubagentStatus,
            Method::Skill,
            Method::Compact,
        ] {
            assert!(
                !method.requires_confirmation_from_sandbox(),
                "routine {} must stay ungated",
                method.name()
            );
        }
        let classified = Method::ALL
            .iter()
            .filter(|method| method.requires_confirmation_from_sandbox())
            .count();
        assert_eq!(classified, 5, "classification must cover every method");
    }
}
