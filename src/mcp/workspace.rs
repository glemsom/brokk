//! Untrusted workspace `.mcp.json` loading and validation.
//! Contract: `docs/architecture/ctl-mcp-prompt.md` — MCP bridge; `docs/architecture/core-types.md` (config.rs).

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value};

use crate::config::{validate_env_name, McpServerConfig};

/// Filename of the standard workspace MCP configuration at the workspace root.
pub const WORKSPACE_MCP_FILE: &str = ".mcp.json";

/// One valid workspace server and the literal environment from the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceMcpServer {
    pub config: McpServerConfig,
    pub env: BTreeMap<String, String>,
}

/// One named entry from `.mcp.json`; invalid entries carry a secret-free reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceMcpEntry {
    pub name: String,
    pub server: Result<WorkspaceMcpServer, String>,
}

/// Loads `<workspace>/.mcp.json`. `Ok(None)` means no file is present.
///
/// A malformed file, wrong top-level shape, or read failure returns `Err`; a
/// malformed entry inside a valid file returns `Ok(Some(..))` with that entry
/// marked `Err` so other servers still load.
pub fn load_workspace_mcp(workspace: &Path) -> Result<Option<Vec<WorkspaceMcpEntry>>, String> {
    let path = workspace.join(WORKSPACE_MCP_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!("cannot read workspace {}: {error}", path.display()));
        }
    };
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("workspace {} is not valid JSON: {error}", path.display()))?;
    let object = value.as_object().ok_or_else(|| {
        format!(
            "workspace {} must contain a JSON object with `mcpServers`",
            path.display()
        )
    })?;
    let servers = match object.get("mcpServers") {
        Some(Value::Object(servers)) => servers,
        Some(_) => {
            return Err(format!(
                "workspace {}: `mcpServers` must be an object",
                path.display()
            ));
        }
        None => {
            return Err(format!(
                "workspace {}: missing `mcpServers` object",
                path.display()
            ));
        }
    };
    let entries = servers
        .iter()
        .map(|(name, raw)| WorkspaceMcpEntry {
            name: name.clone(),
            server: parse_entry(name, raw),
        })
        .collect();
    Ok(Some(entries))
}

fn parse_entry(name: &str, raw: &Value) -> Result<WorkspaceMcpServer, String> {
    if name.trim().is_empty() {
        return Err("server name must not be empty".to_string());
    }
    let object = raw
        .as_object()
        .ok_or_else(|| "entry must be a JSON object".to_string())?;
    let declared_type = match object.get("type") {
        None => None,
        Some(Value::String(kind)) => Some(kind.as_str()),
        Some(_) => return Err("`type` must be a string".to_string()),
    };
    let transport = match declared_type {
        Some("stdio") => TransportKind::Stdio,
        Some("http" | "streamable-http") => TransportKind::Http,
        Some(other) => {
            return Err(format!(
                "unsupported server type `{other}`; expected `stdio` or `http`"
            ));
        }
        None => {
            let has_command = object.contains_key("command");
            let has_url = object.contains_key("url");
            match (has_command, has_url) {
                (true, false) => TransportKind::Stdio,
                (false, true) => TransportKind::Http,
                (true, true) => {
                    return Err(
                        "entry defines both `command` and `url`; set `type` or one transport"
                            .to_string(),
                    );
                }
                (false, false) => {
                    return Err("entry must define `command` (stdio) or `url` (http)".to_string());
                }
            }
        }
    };
    match transport {
        TransportKind::Stdio => parse_stdio(object),
        TransportKind::Http => parse_http(object),
    }
}

enum TransportKind {
    Stdio,
    Http,
}

fn check_fields(object: &Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("unsupported field `{key}`"));
        }
    }
    Ok(())
}

fn parse_stdio(object: &Map<String, Value>) -> Result<WorkspaceMcpServer, String> {
    check_fields(object, &["type", "command", "args", "env"])?;
    let command = match object.get("command") {
        Some(Value::String(command)) => command.clone(),
        Some(_) => return Err("`command` must be a string".to_string()),
        None => return Err("stdio server requires `command`".to_string()),
    };
    let args = match object.get("args") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| "`args` must be an array of strings".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err("`args` must be an array of strings".to_string()),
    };
    let mut env = BTreeMap::new();
    match object.get("env") {
        None => {}
        Some(Value::Object(values)) => {
            for (key, value) in values {
                let value = value
                    .as_str()
                    .ok_or_else(|| format!("env value for `{key}` must be a string"))?;
                validate_env_name(key)
                    .map_err(|_| format!("env entry {key:?} is not a valid variable name"))?;
                if value.contains('\0') {
                    return Err(format!("env value for `{key}` must not contain NUL bytes"));
                }
                env.insert(key.clone(), value.to_string());
            }
        }
        Some(_) => return Err("`env` must be an object of string values".to_string()),
    }
    let config = McpServerConfig::stdio(command, args, Vec::new());
    config.validate()?;
    Ok(WorkspaceMcpServer { config, env })
}

fn parse_http(object: &Map<String, Value>) -> Result<WorkspaceMcpServer, String> {
    check_fields(object, &["type", "url"])?;
    let url = match object.get("url") {
        Some(Value::String(url)) => url.clone(),
        Some(_) => return Err("`url` must be a string".to_string()),
        None => return Err("http server requires `url`".to_string()),
    };
    let config = McpServerConfig::http(url, None);
    config.validate()?;
    Ok(WorkspaceMcpServer {
        config,
        env: BTreeMap::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_text(text: &str) -> Result<Option<Vec<WorkspaceMcpEntry>>, String> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(WORKSPACE_MCP_FILE), text).unwrap();
        load_workspace_mcp(dir.path())
    }

    #[test]
    fn missing_file_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_workspace_mcp(dir.path()), Ok(None));
    }

    #[test]
    fn parses_stdio_http_and_literal_env_without_expansion() {
        let entries = load_text(
            r#"{
                "mcpServers": {
                    "local": {
                        "command": "python3",
                        "args": ["server.py", "${HOME}"],
                        "env": {"LITERAL": "${HOME}", "TOKEN": "fixed"}
                    },
                    "remote": {"type": "http", "url": "http://127.0.0.1:9000/mcp"}
                }
            }"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(entries.len(), 2);
        let local = entries
            .iter()
            .find(|entry| entry.name == "local")
            .unwrap()
            .server
            .as_ref()
            .unwrap();
        assert_eq!(local.config.command, "python3");
        assert_eq!(local.config.args, vec!["server.py", "${HOME}"]);
        assert_eq!(local.env.get("LITERAL").unwrap(), "${HOME}");
        assert_eq!(local.env.get("TOKEN").unwrap(), "fixed");
        let remote = entries
            .iter()
            .find(|entry| entry.name == "remote")
            .unwrap()
            .server
            .as_ref()
            .unwrap();
        assert_eq!(
            remote.config.url.as_deref(),
            Some("http://127.0.0.1:9000/mcp")
        );
        assert!(remote.config.bearer_token_env.is_none());
    }

    #[test]
    fn standard_workspace_shape_rejects_timeout_fields() {
        for field in [r#""timeout_secs": 5"#, r#""timeout": 5"#] {
            let entries = load_text(&format!(
                r#"{{"mcpServers":{{"local":{{"command":"python3",{field}}}}}}}"#
            ))
            .unwrap()
            .unwrap();
            assert!(
                entries[0].server.is_err(),
                "unknown workspace field must be rejected: {field}"
            );
        }
    }

    #[test]
    fn invalid_entries_keep_their_name_and_file_errors_are_distinct() {
        let entries = load_text(
            r#"{
                "mcpServers": {
                    "good": {"command": "python3"},
                    "no_command": {"args": ["x"]},
                    "bad_url": {"type": "http", "url": "ftp://example.com"},
                    "auth": {"type": "http", "url": "http://127.0.0.1/mcp", "headers": {"X": "y"}},
                    "sse": {"type": "sse", "url": "http://127.0.0.1/mcp"}
                }
            }"#,
        )
        .unwrap()
        .unwrap();
        let by_name: BTreeMap<_, _> = entries
            .into_iter()
            .map(|entry| (entry.name, entry.server))
            .collect();
        assert!(by_name["good"].is_ok());
        for broken in ["no_command", "bad_url", "auth", "sse"] {
            let error = by_name[broken].as_ref().unwrap_err();
            assert!(!error.is_empty(), "{broken}");
        }
        assert!(load_text("not json").is_err());
        assert!(load_text(r#"{"other": {}}"#).is_err());
    }
}
