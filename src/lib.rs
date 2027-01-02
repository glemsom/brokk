//! Brokk library: a terminal-native AI assistant for GNU/Linux.

pub mod agent;
pub mod assets;
pub mod attachment;
pub mod bash;
pub mod compaction;
pub mod config;
pub mod context_maintenance;
pub mod conversation;
pub mod ctl;
pub mod dbus_proxy;
pub mod edit_validation;
pub mod error;
pub mod estimator;
pub mod git_hooks;
pub mod instructions;
pub mod logging;
mod maintenance;
pub mod mcp;
pub mod meter;
pub mod pricing;
pub mod prompt;
pub mod prompt_history;
pub mod provenance;
pub mod provider;
pub mod sandbox;
pub mod session;
pub mod sessions;
pub mod skills;
mod state_file;
mod stream_collector;
pub mod subagent;
#[cfg(test)]
mod test_support;
mod tool_record;
pub mod transcript;
pub mod tui;
mod turn;
pub mod untrusted;
pub mod working_context;

pub use config::Config;
pub use error::{Error, Result};
