//! `brokk ctl`: the escape hatch from the sandbox to host-side capabilities.
//!
//! Contract: `docs/architecture/ctl-mcp-prompt.md` — ctl and subagents section. [`methods`]
//! documents how to extend the handler; no transport or CLI changes are
//! needed to add a product method.

pub mod approval;
pub mod cli;
pub mod client;
pub mod compact;
pub mod longpath;
pub mod methods;
pub mod peer;
pub mod proto;
pub mod server;
pub mod skill;

pub use approval::{ControlPlaneApprovalRequest, ControlPlaneDetail, ControlPlaneGate};
pub use cli::{CtlArgs, CtlMethod};
pub use client::{call, render_result, ClientError};
pub use compact::{CompactCtl, CompactRequest};
pub use longpath::{bind_socket, connect_socket, socket_is_live};
pub use methods::{CtlError, CtlErrorKind, CtlHandler, CtlResult, HostCtl};
pub use peer::{
    ControlPlaneCaller, ControlPlaneObserver, ControlPlanePosture, PeerIdentity, PeerOrigin,
};
pub use proto::{Method, Request, Response, PROTOCOL_VERSION};
pub use server::{CtlServer, CtlServerHandle};
pub use skill::SkillCtl;
