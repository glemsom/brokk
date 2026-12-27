//! Host-side MCP bridge exposed through `brokk mcp` and the escape-hatch
//! socket. Contract: `docs/architecture.md` — MCP bridge section.
//!
//! [`McpManager`] owns lazy stdio/HTTP connections shared by main and subagents;
//! [`McpCtl`] binds the wire methods to a calling session; [`normalize`]
//! stores binary content blocks under the session temp directory.

pub mod catalog;
pub mod cli;
pub mod connection;
pub mod ctl;
pub mod error;
pub mod http;
pub mod manager;
pub mod normalize;
pub mod protocol;
pub mod stdio;
pub mod transport;
pub mod workspace;

pub use catalog::{
    McpArgument, McpCatalog, McpProvenance, McpServerCatalogEntry, McpToolSummary,
    MAX_CATALOG_BYTES,
};
pub use cli::McpArgs;
pub use ctl::McpCtl;
pub use error::McpError;
pub use manager::{
    IntoMcpServers, McpAvailability, McpListChangedEvent, McpManager, McpResolvedServer,
    McpTrustEntry, DEFAULT_CALL_TIMEOUT, DEFAULT_PROBE_TIMEOUT,
};
pub use workspace::{
    load_workspace_mcp, WorkspaceMcpEntry, WorkspaceMcpServer, WORKSPACE_MCP_FILE,
};
