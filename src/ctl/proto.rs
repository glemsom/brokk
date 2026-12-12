//! Wire protocol for the escape hatch: one newline-delimited JSON
//! request/response pair per connection.
//!
//! The envelope carries a version (`"v": 1`) so future methods stay
//! backward-compatible. Requests are
//! `{"v":1,"method":"...","params":{...}}`; replies are either
//! `{"v":1,"ok":true,"result":...}` or `{"v":1,"ok":false,"error":"..."}`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Protocol version understood by this build.
pub const PROTOCOL_VERSION: u32 = 1;

/// One escape-hatch request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// Protocol version. A server rejects anything but [`PROTOCOL_VERSION`].
    pub v: u32,
    /// Method name, see [`Method`].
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
}

impl Response {
    /// Successful reply carrying `result`.
    pub fn ok(result: Value) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    /// Failed reply carrying a method error message.
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some(message.into()),
        }
    }
}

/// A method the escape hatch can dispatch.
///
/// The wire names are stable; the CLI maps its ergonomic argument shape onto
/// them. The admission rule for new methods is in
/// `capabilities-bullets-brokk.md`: the capability must live host-side and be
/// something the user would plausibly want.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// Open a file or URL in the user's browser.
    OpenInBrowser,
    /// Show a desktop notification on the user's session bus.
    Notify,
    /// Spawn a subagent job (ticket #12).
    SubagentSpawn,
    /// Block until a subagent job finishes (ticket #12).
    SubagentWait,
    /// Report one subagent job's status (ticket #12).
    SubagentStatus,
    /// Print a resolved skill (ticket #11).
    Skill,
}

impl Method {
    /// Every method, in documentation order.
    pub const ALL: [Method; 6] = [
        Method::OpenInBrowser,
        Method::Notify,
        Method::SubagentSpawn,
        Method::SubagentWait,
        Method::SubagentStatus,
        Method::Skill,
    ];

    /// Parses a wire method name.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "open_in_browser" => Some(Self::OpenInBrowser),
            "notify" => Some(Self::Notify),
            "subagent_spawn" => Some(Self::SubagentSpawn),
            "subagent_wait" => Some(Self::SubagentWait),
            "subagent_status" => Some(Self::SubagentStatus),
            "skill" => Some(Self::Skill),
            _ => None,
        }
    }

    /// Stable wire name for this method.
    pub fn name(self) -> &'static str {
        match self {
            Self::OpenInBrowser => "open_in_browser",
            Self::Notify => "notify",
            Self::SubagentSpawn => "subagent_spawn",
            Self::SubagentWait => "subagent_wait",
            Self::SubagentStatus => "subagent_status",
            Self::Skill => "skill",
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
        let parsed: Request = serde_json::from_str(r#"{"v":1,"method":"notify"}"#).unwrap();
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
}
