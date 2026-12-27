//! Session-bound escape-hatch wrapper for MCP methods. The manager is shared
//! across sessions; the wrapper supplies the calling session's temp directory
//! for normalized binary artifacts.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::ctl::methods::{delegate_ctl, CtlError, CtlHandler, CtlResult};
use crate::mcp::error::McpError;
use crate::mcp::manager::McpManager;
use crate::session::Session;

pub struct McpCtl<H: CtlHandler> {
    inner: H,
    manager: Arc<McpManager>,
    session: Session,
}

impl<H: CtlHandler> McpCtl<H> {
    pub fn new(inner: H, manager: Arc<McpManager>, session: Session) -> Self {
        Self {
            inner,
            manager,
            session,
        }
    }

    pub fn inner(&self) -> &H {
        &self.inner
    }
}

fn ctl_error(error: McpError) -> CtlError {
    if error.is_not_found() {
        CtlError::not_found(error.to_string())
    } else {
        CtlError::method(error.to_string())
    }
}

#[async_trait]
impl<H: CtlHandler> CtlHandler for McpCtl<H> {
    delegate_ctl!(inner;
        open_in_browser(target: String),
        notify(title: String, body: String),
        subagent_spawn(prompt: String, name: Option<String>),
        subagent_wait(id: String),
        subagent_status(id: String),
        skill(name: String, force: bool),
        compact(),
    );

    async fn mcp_call(&self, server: String, tool: String, arguments: Value) -> CtlResult<Value> {
        self.manager
            .call(&server, &tool, arguments, self.session.dir())
            .await
            .map_err(ctl_error)
    }

    async fn mcp_list(&self, server: Option<String>) -> CtlResult<Value> {
        self.manager
            .list(server.as_deref())
            .await
            .map_err(ctl_error)
    }

    async fn mcp_describe(&self, server: String, tool: Option<String>) -> CtlResult<Value> {
        self.manager
            .describe(&server, tool.as_deref())
            .await
            .map_err(ctl_error)
    }
}
