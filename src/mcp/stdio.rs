//! Stdio MCP transport: a child process speaking newline-delimited JSON-RPC on
//! stdin/stdout. Stderr is drained and discarded so diagnostics never become
//! protocol output and server noise cannot leak secrets into logs.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::mcp::transport::{McpTransport, TransportError};

/// Standard host environment names passed through to user-configured MCP
/// servers. Secrets and arbitrary host variables require `env_from`.
const BASE_CHILD_ENV: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR", "TZ",
];

/// A spawned stdio MCP server process.
pub struct StdioTransport {
    out_tx: mpsc::UnboundedSender<Value>,
    recv_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Result<Option<Value>, TransportError>>>,
    child: Mutex<Option<tokio::process::Child>>,
    closed: AtomicBool,
}

/// Resolves a bare command name against the host `PATH` without passing that
/// `PATH` into the child environment.
fn resolve_host_command(command: &str) -> String {
    if command.contains('/') {
        return command.to_string();
    }
    let Some(path) = std::env::var_os("PATH") else {
        return command.to_string();
    };
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(command);
        if is_executable(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    command.to_string()
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

impl StdioTransport {
    /// Spawns the server lazily on first use. `env_from` entries are resolved
    /// from the host environment into the child; missing variables fail spawn
    /// without naming values.
    pub fn spawn(command: &str, args: &[String], env_from: &[String]) -> Result<Arc<Self>, String> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd.env_clear();
        for name in BASE_CHILD_ENV {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        for name in env_from {
            let value = std::env::var_os(name).ok_or_else(|| {
                format!("environment variable `{name}` listed in env_from is not set")
            })?;
            cmd.env(name, value);
        }
        Self::finish_spawn(cmd, command)
    }

    /// Spawns an untrusted workspace server with no inherited host
    /// environment: only the literal `env` values from `.mcp.json` reach the
    /// child. The executable is still looked up on the host PATH before the
    /// clear so a bare command such as `python3` resolves without leaking the
    /// host PATH into the process environment.
    pub fn spawn_workspace(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Arc<Self>, String> {
        let resolved = resolve_host_command(command);
        let mut cmd = Command::new(&resolved);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd.env_clear();
        for (name, value) in env {
            cmd.env(name, value);
        }
        Self::finish_spawn(cmd, command)
    }

    fn finish_spawn(mut cmd: Command, display_command: &str) -> Result<Arc<Self>, String> {
        let mut child = cmd
            .spawn()
            .map_err(|source| format!("failed to spawn command `{display_command}`: {source}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "spawned MCP server has no stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "spawned MCP server has no stdout".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "spawned MCP server has no stderr".to_string())?;

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
        let (recv_tx, recv_rx) = mpsc::unbounded_channel::<Result<Option<Value>, TransportError>>();

        tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(message) = out_rx.recv().await {
                let Ok(mut line) = serde_json::to_string(&message) else {
                    continue;
                };
                line.push('\n');
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(_line)) = lines.next_line().await {}
        });

        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                            if recv_tx.send(Ok(Some(value))).is_err() {
                                break;
                            }
                        }
                    }
                    Ok(None) => {
                        let _ = recv_tx.send(Ok(None));
                        break;
                    }
                    Err(source) => {
                        let _ = recv_tx.send(Err(TransportError::new(format!(
                            "failed to read MCP server stdout: {source}"
                        ))));
                        break;
                    }
                }
            }
        });

        Ok(Arc::new(Self {
            out_tx,
            recv_rx: tokio::sync::Mutex::new(recv_rx),
            child: Mutex::new(Some(child)),
            closed: AtomicBool::new(false),
        }))
    }
}

#[async_trait]
impl McpTransport for StdioTransport {
    fn send(&self, message: Value) -> Result<(), TransportError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TransportError::new("MCP transport is closed"));
        }
        self.out_tx
            .send(message)
            .map_err(|_| TransportError::new("MCP server stdin is closed"))
    }

    async fn recv(&self) -> Result<Option<Value>, TransportError> {
        let mut rx = self.recv_rx.lock().await;
        match rx.recv().await {
            Some(Ok(Some(value))) => Ok(Some(value)),
            Some(Ok(None)) | None => Ok(None),
            Some(Err(error)) => Err(error),
        }
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.start_kill();
            }
        }
    }
}
