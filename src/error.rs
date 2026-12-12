//! Shared error type for Brokk.

use std::path::PathBuf;

/// Errors surfaced across Brokk's modules.
///
/// Modules generally return [`crate::error::Result`]; the TUI converts these
/// into non-fatal error blocks instead of panicking.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The configuration file could not be read.
    #[error("failed to read config at {path}: {source}")]
    ConfigRead {
        /// Path that was being read.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// The configuration file is not valid TOML or has the wrong shape.
    #[error("invalid config at {path}: {source}")]
    ConfigParse {
        /// Path that was being parsed.
        path: PathBuf,
        /// Underlying TOML error.
        #[source]
        source: toml::de::Error,
    },

    /// The configuration could not be serialized for saving.
    #[error("failed to serialize config: {0}")]
    ConfigSerialize(#[from] toml::ser::Error),

    /// Writing the configuration file failed.
    #[error("failed to write config at {path}: {source}")]
    ConfigWrite {
        /// Path that was being written.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// A generic I/O failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// A catch-all for module-specific failures.
    #[error("{0}")]
    Other(String),
}

impl Error {
    /// Convenience constructor for [`Error::Other`].
    pub fn other(message: impl Into<String>) -> Self {
        Self::Other(message.into())
    }
}

/// Result alias used throughout Brokk.
pub type Result<T> = std::result::Result<T, Error>;
