//! Secret-free MCP bridge errors and their CLI-facing classification.

/// Failure from an MCP bridge operation. [`Self::is_not_found`] maps to the
/// distinct `brokk mcp` exit code 4; all other variants are method/protocol
/// errors (exit 1).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum McpError {
    #[error(
        "unknown MCP server: {server}; run `brokk mcp list` to see configured servers, then `brokk mcp describe <server>` for its tools"
    )]
    UnknownServer { server: String },

    #[error(
        "unknown tool `{tool}` on MCP server `{server}`; run `brokk mcp describe {server}` or `brokk mcp list` to see available tools"
    )]
    UnknownTool { server: String, tool: String },

    #[error("MCP server `{server}` is unavailable: {reason}")]
    Unavailable { server: String, reason: String },

    #[error("MCP call to server `{server}` timed out after {timeout_ms} ms")]
    Timeout { server: String, timeout_ms: u64 },

    #[error("MCP server `{server}` request was cancelled")]
    Cancelled { server: String },

    #[error("MCP protocol error from server `{server}`: {message}")]
    Protocol {
        server: String,
        code: Option<i64>,
        message: String,
    },

    #[error("MCP tool `{tool}` on server `{server}` failed: {message}")]
    ToolError {
        server: String,
        tool: String,
        message: String,
    },

    #[error("MCP server `{server}` returned invalid {kind} content: {reason}")]
    InvalidContent {
        server: String,
        kind: String,
        reason: String,
    },

    #[error("failed to store MCP binary content for server `{server}`: {reason}")]
    Storage { server: String, reason: String },
}

impl McpError {
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::UnknownServer { .. } | Self::UnknownTool { .. })
    }
}
