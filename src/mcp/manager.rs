//! Session-lived MCP server manager: lazy stdio/HTTP connect, connection reuse,
//! `tools/list`/`tools/call`, cancellation, and list/describe projections.
//! One manager is shared by the main session and every subagent; each call
//! carries the calling session's temp directory for binary normalization.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures::future::join_all;
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::config::{Config, McpConfig, McpServerConfig, McpServerTransport};
use crate::mcp::catalog::{
    server_listing_with_provenance, McpCatalog, McpProvenance, McpServerCatalogEntry,
};
use crate::mcp::connection::{Connection, RequestError};
use crate::mcp::error::McpError;
use crate::mcp::http::HttpTransport;
use crate::mcp::normalize::normalize_call_result;
use crate::mcp::stdio::StdioTransport;
use crate::mcp::transport::McpTransport;

/// Default per-call timeout when no timeout is configured.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Short per-server timeout for the startup catalog probe.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Optional test/development override for the default timeout, in milliseconds.
pub const TIMEOUT_MS_ENV: &str = "BROKK_MCP_TIMEOUT_MS";
/// Optional test/development override for the default timeout, in seconds.
pub const TIMEOUT_SECS_ENV: &str = "BROKK_MCP_TIMEOUT_SECS";

/// Converts config shapes into a server map. `McpConfig` honors its master
/// `enabled` switch; a bare map is used as-is.
pub trait IntoMcpServers {
    fn into_servers(self) -> BTreeMap<String, McpServerConfig>;
}

impl IntoMcpServers for McpConfig {
    fn into_servers(self) -> BTreeMap<String, McpServerConfig> {
        if self.enabled {
            self.servers
        } else {
            BTreeMap::new()
        }
    }
}

impl IntoMcpServers for &McpConfig {
    fn into_servers(self) -> BTreeMap<String, McpServerConfig> {
        self.clone().into_servers()
    }
}

impl IntoMcpServers for BTreeMap<String, McpServerConfig> {
    fn into_servers(self) -> BTreeMap<String, McpServerConfig> {
        self
    }
}

impl IntoMcpServers for &Config {
    fn into_servers(self) -> BTreeMap<String, McpServerConfig> {
        self.mcp.clone().into_servers()
    }
}

struct ServerEntry {
    name: String,
    config: McpServerConfig,
    provenance: McpProvenance,
    connection: tokio::sync::Mutex<Option<Arc<Connection>>>,
}

/// Shared MCP server connection manager.
pub struct McpManager {
    servers: RwLock<BTreeMap<String, Arc<ServerEntry>>>,
    timeout: Duration,
    probe_timeout: Duration,
    list_changed: Arc<Notify>,
}

impl Default for McpManager {
    fn default() -> Self {
        Self::new(BTreeMap::new())
    }
}

impl McpManager {
    /// Builds a manager from a config/server map. Reads the optional timeout
    /// environment override once; use [`Self::with_timeout`] to override it
    /// explicitly (tests).
    pub fn new(config: impl IntoMcpServers) -> Self {
        Self::new_with_provenance(
            config
                .into_servers()
                .into_iter()
                .map(|(name, config)| (name, config, McpProvenance::User)),
        )
    }

    /// Builds a manager with explicit per-server provenance, used for
    /// workspace-provided servers and catalog provenance tests.
    pub fn new_with_provenance(
        servers: impl IntoIterator<Item = (String, McpServerConfig, McpProvenance)>,
    ) -> Self {
        let servers = servers
            .into_iter()
            .map(|(name, config, provenance)| {
                (
                    name.clone(),
                    Arc::new(ServerEntry {
                        name,
                        config,
                        provenance,
                        connection: tokio::sync::Mutex::new(None),
                    }),
                )
            })
            .collect();
        Self {
            servers: RwLock::new(servers),
            timeout: timeout_from_env(),
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            list_changed: Arc::new(Notify::new()),
        }
    }

    /// Builds a manager from the loaded user configuration.
    pub fn from_config(config: &Config) -> Self {
        Self::new(config)
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout;
        self
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn probe_timeout(&self) -> Duration {
        self.probe_timeout
    }

    /// Hook notified when any server announces `notifications/tools/list_changed`.
    pub fn subscribe_list_changed(&self) -> Arc<Notify> {
        self.list_changed.clone()
    }

    /// Closes every live connection and kills child processes.
    pub async fn shutdown(&self) {
        let entries: Vec<Arc<ServerEntry>> = self
            .servers
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        for entry in entries {
            let mut guard = entry.connection.lock().await;
            if let Some(connection) = guard.take() {
                connection.close();
            }
        }
    }

    /// Replaces the configured server set, closing existing connections. Used
    /// when settings change (extension point for catalog refresh).
    pub async fn replace_config(&self, config: impl IntoMcpServers) {
        self.shutdown().await;
        let servers = config
            .into_servers()
            .into_iter()
            .map(|(name, config)| {
                (
                    name.clone(),
                    Arc::new(ServerEntry {
                        name,
                        config,
                        provenance: McpProvenance::User,
                        connection: tokio::sync::Mutex::new(None),
                    }),
                )
            })
            .collect();
        *self
            .servers
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = servers;
    }

    fn entry(&self, server: &str) -> Result<Arc<ServerEntry>, McpError> {
        self.servers
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(server)
            .cloned()
            .ok_or_else(|| McpError::UnknownServer {
                server: server.to_string(),
            })
    }

    async fn ensure_connection(
        &self,
        entry: &Arc<ServerEntry>,
    ) -> Result<Arc<Connection>, McpError> {
        let mut guard = entry.connection.lock().await;
        if let Some(connection) = guard.as_ref() {
            if connection.is_alive() {
                return Ok(connection.clone());
            }
        }
        if let Some(old) = guard.take() {
            old.close();
        }
        let transport: Arc<dyn McpTransport> = match &entry.config {
            McpServerConfig {
                transport: McpServerTransport::Stdio,
                command,
                args,
                env_from,
                ..
            } => {
                let transport =
                    StdioTransport::spawn(command, args, env_from).map_err(|reason| {
                        McpError::Unavailable {
                            server: entry.name.clone(),
                            reason,
                        }
                    })?;
                transport as Arc<dyn McpTransport>
            }
            McpServerConfig {
                transport: McpServerTransport::Http,
                url,
                bearer_token_env,
                ..
            } => {
                let transport = HttpTransport::new(
                    url.as_deref().unwrap_or_default(),
                    bearer_token_env.as_deref(),
                )
                .map_err(|reason| McpError::Unavailable {
                    server: entry.name.clone(),
                    reason,
                })?;
                transport as Arc<dyn McpTransport>
            }
        };
        let connection = Connection::connect(
            entry.name.clone(),
            transport,
            self.list_changed.clone(),
            self.timeout,
        )
        .await?;
        *guard = Some(connection.clone());
        Ok(connection)
    }

    async fn list_tools_for(&self, entry: &Arc<ServerEntry>) -> Result<Vec<Value>, McpError> {
        let connection = self.ensure_connection(entry).await?;
        connection
            .list_tools()
            .await
            .map_err(|error| connection.rpc_to_mcp(error))
    }

    /// Lists configured servers and their compact tool summaries. A spawn or
    /// list failure marks that server unavailable without failing the listing.
    pub async fn list(&self, only_server: Option<&str>) -> Result<Value, McpError> {
        let entries: Vec<Arc<ServerEntry>> = match only_server {
            Some(server) => vec![self.entry(server)?],
            None => self
                .servers
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .values()
                .cloned()
                .collect(),
        };
        let listings = join_all(entries.into_iter().map(|entry| async move {
            let transport = entry.config.transport.as_str();
            match self.list_tools_for(&entry).await {
                Ok(tools) => server_listing_with_provenance(
                    &entry.name,
                    transport,
                    entry.provenance,
                    Some(&tools),
                    None,
                ),
                Err(error) => server_listing_with_provenance(
                    &entry.name,
                    transport,
                    entry.provenance,
                    None,
                    Some(&error.to_string()),
                ),
            }
        }))
        .await;
        Ok(json!({ "servers": listings }))
    }

    /// Probes every enabled server in parallel with a short per-server
    /// timeout and builds the model-facing catalog. Probe failures mark that
    /// server unavailable; this never fails or blocks session startup for long.
    pub async fn catalog(&self) -> McpCatalog {
        let entries: Vec<Arc<ServerEntry>> = self
            .servers
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        let probe_timeout = self.probe_timeout;
        let servers = join_all(entries.into_iter().map(|entry| async move {
            match tokio::time::timeout(probe_timeout, self.list_tools_for(&entry)).await {
                Ok(Ok(tools)) => {
                    McpServerCatalogEntry::available(entry.name.clone(), entry.provenance, &tools)
                }
                Ok(Err(error)) => McpServerCatalogEntry::unavailable(
                    entry.name.clone(),
                    entry.provenance,
                    probe_reason(error.to_string()),
                ),
                Err(_) => McpServerCatalogEntry::unavailable(
                    entry.name.clone(),
                    entry.provenance,
                    format!("probe timed out after {} ms", probe_timeout.as_millis()),
                ),
            }
        }))
        .await;
        McpCatalog { servers }
    }

    /// Returns full tool definitions for a server, or one tool definition.
    pub async fn describe(&self, server: &str, tool: Option<&str>) -> Result<Value, McpError> {
        let entry = self.entry(server)?;
        let tools = self.list_tools_for(&entry).await?;
        if let Some(tool) = tool {
            let definition = tools
                .into_iter()
                .find(|candidate| candidate.get("name").and_then(Value::as_str) == Some(tool))
                .ok_or_else(|| McpError::UnknownTool {
                    server: server.to_string(),
                    tool: tool.to_string(),
                })?;
            Ok(json!({ "server": server, "tool": definition }))
        } else {
            Ok(json!({ "server": server, "tools": tools }))
        }
    }

    /// Calls one tool and returns its normalized JSON result. Binary content
    /// blocks are stored under `<session_dir>/mcp/`.
    pub async fn call(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
        session_dir: &Path,
    ) -> Result<Value, McpError> {
        if !arguments.is_object() {
            return Err(McpError::Protocol {
                server: server.to_string(),
                code: None,
                message: "tool arguments must be a JSON object".to_string(),
            });
        }
        let entry = self.entry(server)?;
        let connection = self.ensure_connection(&entry).await?;
        let result = match connection.call_tool(tool, arguments).await {
            Ok(result) => result,
            Err(RequestError::Rpc(rpc)) => {
                if is_unknown_tool_error(rpc.code, &rpc.message) {
                    return Err(McpError::UnknownTool {
                        server: server.to_string(),
                        tool: tool.to_string(),
                    });
                }
                if rpc.code == -32602 {
                    if let Ok(tools) = connection.list_tools().await {
                        let exists = tools.iter().any(|candidate| {
                            candidate.get("name").and_then(Value::as_str) == Some(tool)
                        });
                        if !exists {
                            return Err(McpError::UnknownTool {
                                server: server.to_string(),
                                tool: tool.to_string(),
                            });
                        }
                    }
                }
                return Err(connection.rpc_to_mcp(RequestError::Rpc(rpc)));
            }
            Err(error) => return Err(connection.rpc_to_mcp(error)),
        };
        finish_call_result(server, tool, &result, session_dir)
    }
}

fn is_unknown_tool_error(code: i64, message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("unknown tool")
        || lower.contains("tool not found")
        || lower.contains("no such tool")
        || (code == -32602 && lower.contains("tool"))
}

fn finish_call_result(
    server: &str,
    tool: &str,
    result: &Value,
    session_dir: &Path,
) -> Result<Value, McpError> {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if is_error {
        let message = error_text(result);
        if is_unknown_tool_error(-32000, &message) {
            return Err(McpError::UnknownTool {
                server: server.to_string(),
                tool: tool.to_string(),
            });
        }
        return Err(McpError::ToolError {
            server: server.to_string(),
            tool: tool.to_string(),
            message,
        });
    }
    normalize_call_result(result, server, session_dir)
}

fn error_text(result: &Value) -> String {
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    if text.trim().is_empty() {
        "tool reported an error".to_string()
    } else {
        text
    }
}

fn probe_reason(reason: String) -> String {
    reason
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn timeout_from_env() -> Duration {
    if let Ok(value) = std::env::var(TIMEOUT_MS_ENV) {
        if let Ok(ms) = value.trim().parse::<u64>() {
            if ms > 0 {
                return Duration::from_millis(ms);
            }
        }
    }
    if let Ok(value) = std::env::var(TIMEOUT_SECS_ENV) {
        if let Ok(secs) = value.trim().parse::<u64>() {
            if secs > 0 {
                return Duration::from_secs(secs);
            }
        }
    }
    if let Ok(value) = std::env::var("BROKK_MCP_TIMEOUT") {
        if let Ok(secs) = value.trim().parse::<f64>() {
            if secs.is_finite() && secs > 0.0 {
                return Duration::from_secs_f64(secs);
            }
        }
    }
    DEFAULT_CALL_TIMEOUT
}
