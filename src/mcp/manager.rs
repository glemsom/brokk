//! Session-lived MCP server manager: resolution, lazy connections, catalog
//! probing, and list/describe/call projections. Contract: `docs/architecture/ctl-mcp-prompt.md` — MCP bridge.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures::future::join_all;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use crate::config::{Config, McpConfig, McpServerConfig, McpServerTransport};
use crate::mcp::catalog::{
    one_line, server_listing_with_metadata, McpCatalog, McpProvenance, McpServerCatalogEntry,
};
use crate::mcp::connection::{Connection, RequestError};
use crate::mcp::error::McpError;
use crate::mcp::http::HttpTransport;
use crate::mcp::normalize::normalize_call_result;
use crate::mcp::stdio::StdioTransport;
use crate::mcp::transport::McpTransport;
use crate::mcp::workspace::load_workspace_mcp;

/// Default per-call timeout when no timeout is configured.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Short per-server timeout for the startup catalog probe.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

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

#[derive(Debug, Clone, Copy)]
struct ShadowedWorkspace {
    transport: Option<McpServerTransport>,
}

struct ServerEntry {
    name: String,
    /// `Err` holds a secret-free validation reason for an invalid workspace
    /// entry. Invalid entries stay in resolution as unavailable servers.
    config: Result<McpServerConfig, String>,
    provenance: McpProvenance,
    /// Literal environment from `.mcp.json`; only used for workspace servers.
    literal_env: BTreeMap<String, String>,
    /// Present on a winning user entry when it shadows a workspace entry.
    shadowed_workspace: Option<ShadowedWorkspace>,
    connection: tokio::sync::Mutex<Option<Arc<Connection>>>,
}

impl ServerEntry {
    fn new(
        name: String,
        config: McpServerConfig,
        provenance: McpProvenance,
        literal_env: BTreeMap<String, String>,
        shadowed_workspace: Option<ShadowedWorkspace>,
    ) -> Self {
        Self {
            name,
            config: Ok(config),
            provenance,
            literal_env,
            shadowed_workspace,
            connection: tokio::sync::Mutex::new(None),
        }
    }

    fn invalid(name: String, reason: String) -> Self {
        Self {
            name,
            config: Err(reason),
            provenance: McpProvenance::Workspace,
            literal_env: BTreeMap::new(),
            shadowed_workspace: None,
            connection: tokio::sync::Mutex::new(None),
        }
    }

    fn shadows_workspace(&self) -> bool {
        self.shadowed_workspace.is_some()
    }

    fn transport_label(&self) -> &'static str {
        self.config
            .as_ref()
            .map(|config| config.transport.as_str())
            .unwrap_or("unknown")
    }
}

/// Resolved metadata for one server as exposed to the catalog and trust rail.
/// A shadowed workspace collision yields both the winning user entry
/// (`shadowed_workspace`) and the explicit shadowed workspace entry
/// (`shadowed_by_user`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpResolvedServer {
    pub name: String,
    pub provenance: McpProvenance,
    pub transport: Option<McpServerTransport>,
    pub invalid_reason: Option<String>,
    pub shadowed_workspace: bool,
    pub shadowed_by_user: bool,
}

/// Availability of a configured MCP server for synchronous trust-rail reads.
/// `Unknown` means resolution exists but the catalog has not been probed since
/// the last configuration change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAvailability {
    Available,
    Unavailable(String),
    Unknown,
}

/// One configured MCP server as shown by the trust rail: live resolution
/// metadata plus the cached last-probed availability, without probing on read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpTrustEntry {
    pub name: String,
    pub provenance: McpProvenance,
    pub availability: McpAvailability,
    pub shadowed_workspace: bool,
}

/// One server's `notifications/tools/list_changed` event.
///
/// `generation` increases globally across all servers; watchers retain the
/// latest event so a notification arriving while a consumer is not actively
/// awaiting is observed on its next `changed()` rather than lost.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct McpListChangedEvent {
    pub server: String,
    pub generation: u64,
}

/// Staged workspace-aware resolution produced without touching live servers.
pub struct PreparedMcpResolution {
    entries: BTreeMap<String, Arc<ServerEntry>>,
    workspace: PathBuf,
}

/// Shared MCP server connection manager.
pub struct McpManager {
    servers: RwLock<BTreeMap<String, Arc<ServerEntry>>>,
    workspace: RwLock<Option<PathBuf>>,
    timeout: Duration,
    probe_timeout: Duration,
    list_changed: watch::Sender<McpListChangedEvent>,
    /// Last completed catalog probe, keyed implicitly by server name within
    /// the current resolution generation. Cleared on resolution changes.
    catalog_snapshot: RwLock<Option<McpCatalog>>,
    resolution_generation: AtomicU64,
}

impl Default for McpManager {
    fn default() -> Self {
        Self::new(BTreeMap::new())
    }
}

impl McpManager {
    /// Builds a manager from a config/server map using the default timeout.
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
                    Arc::new(ServerEntry::new(
                        name,
                        config,
                        provenance,
                        BTreeMap::new(),
                        None,
                    )),
                )
            })
            .collect();
        Self::with_entries(servers, None)
    }

    /// Builds a manager from the loaded configuration and workspace root,
    /// resolving workspace `.mcp.json` when the toggle is on. File-level
    /// workspace errors are logged and never abort startup; user servers still
    /// load normally.
    pub fn from_config_with_workspace(config: &Config, workspace: &Path) -> Self {
        let workspace_option = (!workspace.as_os_str().is_empty()).then(|| workspace.to_path_buf());
        let resolved = match resolve_entries(&config.mcp, workspace_option.as_deref()) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(%error, "workspace MCP configuration could not be loaded; using user servers only");
                user_entries_with_shadowed(&config.mcp, &BTreeMap::new())
            }
        };
        Self::with_entries(resolved, workspace_option)
    }

    fn with_entries(
        servers: BTreeMap<String, Arc<ServerEntry>>,
        workspace: Option<PathBuf>,
    ) -> Self {
        Self {
            servers: RwLock::new(servers),
            workspace: RwLock::new(workspace),
            timeout: DEFAULT_CALL_TIMEOUT,
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            list_changed: watch::channel(McpListChangedEvent::default()).0,
            catalog_snapshot: RwLock::new(None),
            resolution_generation: AtomicU64::new(0),
        }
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

    /// Subscribes to server `notifications/tools/list_changed` events.
    ///
    /// The watch channel retains the latest event generation: a subscriber
    /// that is busy when a notification arrives still observes the change on
    /// its next `changed()` call. Use [`McpManager::refresh_catalog`] to fetch
    /// the updated rendered catalog for a calling session.
    pub fn subscribe_list_changed(&self) -> watch::Receiver<McpListChangedEvent> {
        self.list_changed.subscribe()
    }

    /// Current global list-changed generation (0 before any notification).
    pub fn list_changed_generation(&self) -> u64 {
        self.list_changed.borrow().generation
    }

    /// Renders the cached last-probed catalog snapshot synchronously. `None`
    /// before the first probe and after a resolution change invalidates the
    /// cache, until the next `catalog()` / `refresh_catalog()` probe.
    pub fn catalog_snapshot_text(&self) -> Option<String> {
        self.catalog_snapshot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(McpCatalog::render)
    }

    /// Probes every enabled server and returns the bounded rendered catalog
    /// section. Notification handling uses this to deliver a refreshed
    /// snapshot after a server changes its tool list; probe failures stay
    /// contained as unavailable server entries.
    pub async fn refresh_catalog(&self) -> String {
        self.catalog().await.render()
    }

    /// Spawns a listener task that refreshes and sends the rendered MCP
    /// catalog on every `tools/list_changed` notification until the update
    /// receiver is dropped. The caller owns the returned handle and may abort
    /// it on session shutdown.
    pub fn spawn_catalog_refresh_task(
        self: &Arc<Self>,
        mut changes: watch::Receiver<McpListChangedEvent>,
        updates: mpsc::UnboundedSender<String>,
    ) -> tokio::task::JoinHandle<()> {
        let manager = self.clone();
        tokio::spawn(async move {
            loop {
                if changes.changed().await.is_err() {
                    break;
                }
                let _ = changes.borrow_and_update();
                let catalog = manager.refresh_catalog().await;
                if updates.send(catalog).is_err() {
                    break;
                }
            }
        })
    }

    /// Workspace root currently stored for resolution, if any.
    pub fn workspace_root(&self) -> Option<PathBuf> {
        self.workspace
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Resolved server metadata in name order, including invalid workspace
    /// entries, shadowed-workspace markers on winning user entries, and an
    /// explicit shadowed workspace entry for each collision.
    pub fn resolved_servers(&self) -> Vec<McpResolvedServer> {
        self.servers
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .flat_map(|entry| {
                let mut resolved = vec![McpResolvedServer {
                    name: entry.name.clone(),
                    provenance: entry.provenance,
                    transport: entry.config.as_ref().ok().map(|config| config.transport),
                    invalid_reason: entry.config.as_ref().err().cloned(),
                    shadowed_workspace: entry.shadows_workspace(),
                    shadowed_by_user: false,
                }];
                if let Some(shadowed) = entry.shadowed_workspace {
                    resolved.push(McpResolvedServer {
                        name: entry.name.clone(),
                        provenance: McpProvenance::Workspace,
                        transport: shadowed.transport,
                        invalid_reason: None,
                        shadowed_workspace: false,
                        shadowed_by_user: true,
                    });
                }
                resolved
            })
            .collect()
    }

    /// Live resolved server metadata combined with the last-probed catalog
    /// availability, for synchronous trust-rail rendering. Invalid workspace
    /// entries are unavailable immediately; servers not yet probed since the
    /// last configuration change report [`McpAvailability::Unknown`].
    pub fn trust_servers(&self) -> Vec<McpTrustEntry> {
        let snapshot = self
            .catalog_snapshot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        self.resolved_servers()
            .into_iter()
            .map(|server| {
                let availability = if server.shadowed_by_user {
                    McpAvailability::Unavailable(shadowed_by_user_reason(&server.name))
                } else if let Some(reason) = server.invalid_reason {
                    McpAvailability::Unavailable(format!(
                        "invalid workspace .mcp.json entry: {reason}"
                    ))
                } else if let Some(entry) = snapshot.as_ref().and_then(|catalog| {
                    catalog.servers.iter().find(|entry| {
                        entry.name == server.name
                            && entry.provenance == server.provenance
                            && entry.shadowed_workspace == server.shadowed_workspace
                    })
                }) {
                    if entry.available {
                        McpAvailability::Available
                    } else {
                        McpAvailability::Unavailable(
                            entry
                                .unavailable_reason
                                .clone()
                                .unwrap_or_else(|| "unavailable".to_string()),
                        )
                    }
                } else {
                    McpAvailability::Unknown
                };
                McpTrustEntry {
                    name: server.name,
                    provenance: server.provenance,
                    availability,
                    shadowed_workspace: server.shadowed_workspace,
                }
            })
            .collect()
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

    /// Resolves and validates a new workspace-aware configuration without
    /// swapping the live server map or closing existing connections. Persist
    /// first, then apply with [`Self::apply_prepared_reconfigure`] so a failed
    /// save leaves the running session untouched.
    pub fn prepare_reconfigure_with_workspace(
        &self,
        config: &Config,
        workspace: &Path,
    ) -> Result<PreparedMcpResolution, String> {
        let entries = resolve_entries(&config.mcp, Some(workspace))?;
        Ok(PreparedMcpResolution {
            entries,
            workspace: workspace.to_path_buf(),
        })
    }

    /// Applies a resolution prepared by
    /// [`Self::prepare_reconfigure_with_workspace`], closing old connections.
    pub fn apply_prepared_reconfigure(&self, prepared: PreparedMcpResolution) {
        let PreparedMcpResolution { entries, workspace } = prepared;
        self.swap_entries(entries, Some(&workspace));
    }

    /// Synchronous workspace-aware reconfiguration for the settings-save path.
    /// Resolution is synchronous; old connections are closed without blocking
    /// on a possibly in-flight call, and a file-level `.mcp.json` error returns
    /// without changing the current resolution.
    pub fn reconfigure_with_workspace(
        &self,
        config: &Config,
        workspace: &Path,
    ) -> Result<(), String> {
        let prepared = self.prepare_reconfigure_with_workspace(config, workspace)?;
        self.apply_prepared_reconfigure(prepared);
        Ok(())
    }

    fn swap_entries(&self, entries: BTreeMap<String, Arc<ServerEntry>>, workspace: Option<&Path>) {
        let old = {
            let mut guard = self
                .servers
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::replace(&mut *guard, entries)
        };
        *self
            .workspace
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = workspace.map(Path::to_path_buf);
        self.invalidate_catalog_snapshot();
        close_entries(old);
    }

    fn invalidate_catalog_snapshot(&self) {
        self.resolution_generation.fetch_add(1, Ordering::SeqCst);
        *self
            .catalog_snapshot
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// Renders the catalog from synchronous code (settings save) using a
    /// short-lived runtime on a helper thread, closing the probe connections
    /// before returning so they never outlive that runtime.
    pub fn rendered_catalog_blocking(self: &Arc<Self>) -> Result<String, String> {
        let manager = self.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("cannot start MCP catalog probe runtime: {error}"))?;
            let rendered = runtime.block_on(async {
                let rendered = manager.catalog().await.render();
                manager.shutdown().await;
                rendered
            });
            Ok(rendered)
        })
        .join()
        .map_err(|_| "MCP catalog probe thread panicked".to_string())?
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
        let config = match &entry.config {
            Ok(config) => config,
            Err(reason) => {
                return Err(McpError::Unavailable {
                    server: entry.name.clone(),
                    reason: format!("invalid workspace .mcp.json entry: {reason}"),
                });
            }
        };
        let mut guard = entry.connection.lock().await;
        if let Some(connection) = guard.as_ref() {
            if connection.is_alive() {
                return Ok(connection.clone());
            }
        }
        if let Some(old) = guard.take() {
            old.close();
        }
        let transport: Arc<dyn McpTransport> = match config {
            McpServerConfig {
                transport: McpServerTransport::Stdio,
                command,
                args,
                env_from,
                ..
            } => {
                let spawned = if entry.provenance == McpProvenance::Workspace {
                    StdioTransport::spawn_workspace(command, args, &entry.literal_env)
                } else {
                    StdioTransport::spawn(command, args, env_from)
                };
                let transport = spawned.map_err(|reason| McpError::Unavailable {
                    server: entry.name.clone(),
                    reason,
                })?;
                transport as Arc<dyn McpTransport>
            }
            McpServerConfig {
                transport: McpServerTransport::Http,
                url,
                bearer_token_env,
                ..
            } => {
                // Workspace HTTP servers never consult host auth variables.
                let bearer = if entry.provenance == McpProvenance::Workspace {
                    None
                } else {
                    bearer_token_env.as_deref()
                };
                let transport = HttpTransport::new(url.as_deref().unwrap_or_default(), bearer)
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
            self.server_timeout(config),
        )
        .await?;
        *guard = Some(connection.clone());
        Ok(connection)
    }

    fn server_timeout(&self, config: &McpServerConfig) -> Duration {
        config
            .timeout_secs
            .filter(|secs| *secs > 0)
            .map(Duration::from_secs)
            .unwrap_or(self.timeout)
    }

    async fn list_tools_for(&self, entry: &Arc<ServerEntry>) -> Result<Vec<Value>, McpError> {
        let connection = self.ensure_connection(entry).await?;
        connection
            .list_tools()
            .await
            .map_err(|error| connection.rpc_to_mcp(error))
    }

    /// Lists configured servers and their compact tool summaries, including
    /// explicit unavailable entries for workspace servers shadowed by user
    /// configuration. A spawn or list failure marks that server unavailable
    /// without failing the listing.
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
            let transport = entry.transport_label();
            let mut listings = Vec::new();
            listings.push(match self.list_tools_for(&entry).await {
                Ok(tools) => server_listing_with_metadata(
                    &entry.name,
                    transport,
                    entry.provenance,
                    Some(&tools),
                    None,
                    entry.shadows_workspace(),
                ),
                Err(error) => server_listing_with_metadata(
                    &entry.name,
                    transport,
                    entry.provenance,
                    None,
                    Some(&error.to_string()),
                    entry.shadows_workspace(),
                ),
            });
            if let Some(shadowed) = entry.shadowed_workspace {
                let shadowed_transport = shadowed
                    .transport
                    .map(McpServerTransport::as_str)
                    .unwrap_or("unknown");
                listings.push(server_listing_with_metadata(
                    &entry.name,
                    shadowed_transport,
                    McpProvenance::Workspace,
                    None,
                    Some(&shadowed_by_user_reason(&entry.name)),
                    false,
                ));
            }
            listings
        }))
        .await;
        Ok(json!({ "servers": listings.into_iter().flatten().collect::<Vec<_>>() }))
    }

    /// Probes every enabled server in parallel with a short per-server
    /// timeout (capped by any configured per-server timeout) and builds the
    /// model-facing catalog. Probe failures mark that server unavailable; this
    /// never fails or blocks session startup for long.
    pub async fn catalog(&self) -> McpCatalog {
        let generation = self.resolution_generation.load(Ordering::SeqCst);
        let entries: Vec<Arc<ServerEntry>> = self
            .servers
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        let probe_timeout = self.probe_timeout;
        let servers = join_all(entries.into_iter().map(|entry| async move {
            let effective_probe_timeout = match &entry.config {
                Ok(config) => config
                    .timeout_secs
                    .filter(|secs| *secs > 0)
                    .map(|secs| probe_timeout.min(Duration::from_secs(secs)))
                    .unwrap_or(probe_timeout),
                Err(_) => probe_timeout,
            };
            let mut catalog_entries = Vec::new();
            let mut catalog_entry =
                match tokio::time::timeout(effective_probe_timeout, self.list_tools_for(&entry))
                    .await
                {
                    Ok(Ok(tools)) => McpServerCatalogEntry::available(
                        entry.name.clone(),
                        entry.provenance,
                        &tools,
                    ),
                    Ok(Err(error)) => McpServerCatalogEntry::unavailable(
                        entry.name.clone(),
                        entry.provenance,
                        one_line(&error.to_string()),
                    ),
                    Err(_) => McpServerCatalogEntry::unavailable(
                        entry.name.clone(),
                        entry.provenance,
                        format!(
                            "probe timed out after {} ms",
                            effective_probe_timeout.as_millis()
                        ),
                    ),
                };
            if entry.shadows_workspace() {
                catalog_entry = catalog_entry.with_shadowed_workspace();
            }
            catalog_entries.push(catalog_entry);
            if entry.shadowed_workspace.is_some() {
                catalog_entries.push(McpServerCatalogEntry::unavailable(
                    entry.name.clone(),
                    McpProvenance::Workspace,
                    shadowed_by_user_reason(&entry.name),
                ));
            }
            catalog_entries
        }))
        .await;
        let catalog = McpCatalog {
            servers: servers.into_iter().flatten().collect(),
        };
        if self.resolution_generation.load(Ordering::SeqCst) == generation {
            *self
                .catalog_snapshot
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(catalog.clone());
        }
        catalog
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

fn resolve_entries(
    config: &McpConfig,
    workspace: Option<&Path>,
) -> Result<BTreeMap<String, Arc<ServerEntry>>, String> {
    if !config.enabled {
        return Ok(BTreeMap::new());
    }
    let workspace_entries: BTreeMap<String, crate::mcp::workspace::WorkspaceMcpEntry> =
        match (workspace, config.workspace_servers) {
            (Some(workspace), true) => load_workspace_mcp(workspace)?
                .unwrap_or_default()
                .into_iter()
                .map(|entry| (entry.name.clone(), entry))
                .collect(),
            _ => BTreeMap::new(),
        };
    let shadowed_lookup: BTreeMap<String, Option<McpServerTransport>> = workspace_entries
        .iter()
        .map(|(name, entry)| {
            (
                name.clone(),
                entry
                    .server
                    .as_ref()
                    .ok()
                    .map(|server| server.config.transport),
            )
        })
        .collect();
    let mut entries = user_entries_with_shadowed(config, &shadowed_lookup);
    for (name, workspace_entry) in workspace_entries {
        if entries.contains_key(&name) {
            continue;
        }
        let server = match workspace_entry.server {
            Ok(server) => Arc::new(ServerEntry::new(
                name.clone(),
                server.config,
                McpProvenance::Workspace,
                server.env,
                None,
            )),
            Err(reason) => Arc::new(ServerEntry::invalid(name.clone(), reason)),
        };
        entries.insert(name, server);
    }
    Ok(entries)
}

fn user_entries_with_shadowed(
    config: &McpConfig,
    shadowed_lookup: &BTreeMap<String, Option<McpServerTransport>>,
) -> BTreeMap<String, Arc<ServerEntry>> {
    let mut entries = BTreeMap::new();
    for (name, server) in &config.servers {
        let shadowed = shadowed_lookup.get(name).map(|transport| {
            tracing::warn!(
                server = %name,
                "workspace MCP server shadowed by user-configured server"
            );
            ShadowedWorkspace {
                transport: *transport,
            }
        });
        entries.insert(
            name.clone(),
            Arc::new(ServerEntry::new(
                name.clone(),
                server.clone(),
                McpProvenance::User,
                BTreeMap::new(),
                shadowed,
            )),
        );
    }
    entries
}

fn shadowed_by_user_reason(name: &str) -> String {
    format!("shadowed by user-configured server `{name}`")
}

fn close_entries(entries: BTreeMap<String, Arc<ServerEntry>>) {
    for entry in entries.into_values() {
        match entry.connection.try_lock() {
            Ok(mut guard) => {
                if let Some(connection) = guard.take() {
                    connection.close();
                }
            }
            Err(_) => {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let entry = entry.clone();
                    handle.spawn(async move {
                        let mut guard = entry.connection.lock().await;
                        if let Some(connection) = guard.take() {
                            connection.close();
                        }
                    });
                }
                // Without a runtime there can be no live in-flight call; dropping
                // the map's Arc lets Connection::drop close the transport.
            }
        }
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
        return Err(McpError::ToolError {
            server: server.to_string(),
            tool: tool.to_string(),
            message: error_text(result),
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
