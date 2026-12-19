//! `brokk ctl`: the escape hatch from the sandbox to host-side capabilities.
//!
//! The transport is a Unix domain socket in the session temp dir, fronted by
//! the `brokk ctl` subcommand. The model calls `brokk ctl ...` from `bash`; the
//! CLI frames newline-delimited JSON and the host-side [`server::CtlServer`]
//! dispatches to a [`methods::CtlHandler`].
//!
//! Modules:
//!
//! - [`proto`] — the versioned request/response envelope and method names.
//! - [`server`] — the `0600`, same-uid Unix socket server.
//! - [`methods`] — the handler trait, [`methods::HostCtl`], and the
//!   `open_in_browser`/`notify` implementations.
//! - [`client`] — the client transport used by the CLI.
//! - [`cli`] — clap argument parsing and `--list` documentation.
//!
//! # Extending the handler
//!
//! `CtlHandler` owns every product method. [`methods::HostCtl`] implements the
//! host-side pair and leaves `skill`/`subagent_*` on the trait's default
//! method-error implementations. Wrappers compose around it, delegating the
//! host methods and overriding the methods they own; see [`methods`] for an
//! example. No transport or CLI changes are needed.

pub mod cli;
pub mod client;
pub mod compact;
pub mod methods;
pub mod proto;
pub mod server;
pub mod skill;

pub use cli::{CtlArgs, CtlMethod};
pub use client::{call, render_result, ClientError};
pub use compact::{CompactCtl, CompactRequest};
pub use methods::{CtlError, CtlHandler, CtlResult, HostCtl};
pub use proto::{Method, Request, Response, PROTOCOL_VERSION};
pub use server::{CtlServer, CtlServerHandle};
pub use skill::SkillCtl;
