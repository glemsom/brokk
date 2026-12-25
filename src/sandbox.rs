//! Bubblewrap sandbox argv, writable-path set, and boot check.
//!
//! Contract: `docs/architecture.md` — sandbox, SSH agent forwarding, SSH
//! config shadow, and keyring forwarding sections.
//!
//! [`WritablePaths`] is the single source of truth: the same paths feed the
//! bwrap argv and [`Sandbox::describe_paths`], so the model-facing
//! description cannot drift from enforcement.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::process::Command;

use crate::config::{Config, SandboxConfig};
use crate::dbus_proxy::{validate_host_bus_address, DbusProxy, DbusProxyHandle};
use crate::error::{Error, Result};

pub const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Hard cap for a model-supplied per-call timeout, in seconds (24 hours).
pub const MAX_TIMEOUT_SECS: u64 = 86_400;

/// Fixed in-sandbox directory holding Brokk's own executable.
///
/// `/run` exists on GNU/Linux hosts and can be replaced by a read-only tmpfs,
/// giving us a stable directory without having to create a path in the
/// read-only host root. The directory is prepended to the sandbox `PATH` so
/// `brokk ctl` resolves by name.
pub const SANDBOX_BROKK_BIN_DIR: &str = "/run/brokk/bin";

/// Fixed in-sandbox path where Brokk's own executable is bound.
pub const SANDBOX_BROKK_EXE: &str = "/run/brokk/bin/brokk";

/// Fixed in-sandbox path where the host SSH agent socket is bound read-only.
///
/// `/run` is a read-only tmpfs inside the sandbox; the socket gets its own
/// subdirectory (created with `--dir` before the read-only remount) and a
/// fixed short path, so `SSH_AUTH_SOCK` is stable regardless of where the
/// host agent lives.
pub const SANDBOX_SSH_AGENT: &str = "/run/brokk/ssh_agent.sock";

/// Fixed in-sandbox path where the scoped Secret Service D-Bus proxy is bound.
///
/// Bound read-only on the `/run` tmpfs before the read-only remount; when
/// keyring forwarding is on, `DBUS_SESSION_BUS_ADDRESS` names this path.
pub const SANDBOX_KEYRING: &str = "/run/brokk/dbus.sock";

/// In-sandbox directory holding the shadow copy of the host `/etc/ssh`.
///
/// Inside the user namespace, host-root-owned files appear owned by nobody,
/// and OpenSSH refuses config files it does not own -- every ssh invocation
/// fails. A user-owned copy of the host configs, materialized under the
/// session temp dir at sandbox construction and bound read-only here, is the
/// accepted trade: the copy is a construction-time snapshot (drift during a
/// session is ignored), and the user's `~/.ssh` remains bound as-is, so
/// `~/.ssh/config`, keys, and `known_hosts` still apply.
pub const SANDBOX_SSH_CONFIG_DIR: &str = "/etc/ssh";

/// Host directory the SSH config shadow is copied from.
pub const HOST_ETC_SSH_DIR: &str = "/etc/ssh";

/// Basename of the shadow copy under the session temp dir.
pub const SHADOW_ETC_SSH_DIR: &str = "shadow-etc-ssh";

/// Host tools verified at startup, in the order the system prompt lists them.
pub const REQUIRED_HOST_TOOLS: &[&str] = &[
    "bwrap", "bash", "rg", "curl", "lynx", "patch", "python3", "git", "jq", "yq", "xdg-open",
];

/// Environment variables always exposed to sandboxed commands, when set on the
/// host. The set is fixed; `env_allowlist` only adds to it.
const BASE_ENV: &[&str] = &["PATH", "HOME", "USER", "LANG", "BROKK_SOCK"];

/// Session-temp variables redirected into the sandbox.
const TEMP_ENV: &[&str] = &["TMPDIR", "TEMP", "TMP"];

/// Which execution posture the whole session uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Posture {
    /// Unprivileged bubblewrap with a read-only host root.
    Bubblewrap,
    /// `--yolo-unsafe`: plain bash as the user.
    Unsafe,
}

impl Posture {
    /// Lower-case label used in the trust panel and CLI output.
    pub fn label(self) -> &'static str {
        match self {
            Self::Bubblewrap => "bubblewrap",
            Self::Unsafe => "unsafe",
        }
    }
}

impl std::fmt::Display for Posture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// The one writable-path set: workspace, session temp dir, and configured
/// extras. Both bwrap argv and the model-facing description derive from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WritablePaths {
    /// Folder Brokk was launched from; every `bash` call uses it as cwd.
    pub workspace: PathBuf,
    /// Session temp dir (`$SESSION_TMP`): output logs, socket, transcript.
    pub session_tmp: PathBuf,
    /// Extra paths the user configured as writable.
    pub extras: Vec<PathBuf>,
}

impl WritablePaths {
    /// All writable paths, workspace and session temp first, then extras.
    pub fn all(&self) -> Vec<&Path> {
        let mut paths = vec![self.workspace.as_path(), self.session_tmp.as_path()];
        paths.extend(self.extras.iter().map(PathBuf::as_path));
        paths
    }

    /// Human- and model-readable description of the writable set.
    ///
    /// This is the *only* model-facing description; argv construction uses
    /// [`WritablePaths::all`] so enforcement and prose share one source.
    pub fn describe(&self) -> String {
        let mut lines = vec![
            "Writable paths:".to_string(),
            format!("- workspace: {}", self.workspace.display()),
            format!("- session temp: {}", self.session_tmp.display()),
        ];
        for extra in &self.extras {
            lines.push(format!("- extra: {}", extra.display()));
        }
        lines.join("\n")
    }
}

/// Result of checking the host for tools Brokk's prompt promises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootReport {
    /// Tool names found on the host `PATH` (plus `brokk`).
    pub found: Vec<String>,
    pub missing: Vec<String>,
}

impl BootReport {
    /// Whether every required tool was found.
    pub fn is_ok(&self) -> bool {
        self.missing.is_empty()
    }
}

/// A validated sandbox: posture, writable set, and a prebuilt bwrap argv prefix.
#[derive(Debug, Clone)]
pub struct Sandbox {
    posture: Posture,
    writable: WritablePaths,
    share_net: bool,
    brokk_exe: PathBuf,
    bash: PathBuf,
    bwrap: Option<PathBuf>,
    /// Arguments before the per-call command, excluding the program itself.
    prefix: Vec<OsString>,
    /// Host `PATH` snapshot used for the boot check.
    host_path: Option<OsString>,
    /// Environment passed into the bubblewrap child (`--setenv` entries).
    env: Vec<(OsString, OsString)>,
    /// Per-sandbox `BROKK_SOCK` override, if any.
    socket_override: Option<PathBuf>,
    /// Host SSH agent to expose inside the sandbox, when forwarding is enabled.
    ssh_forward: Option<SshForward>,
    /// Host session bus to expose through the scoped proxy, when enabled.
    keyring_forward: Option<KeyringForward>,
    /// Host `/etc/ssh` shadow copy bound at [`SANDBOX_SSH_CONFIG_DIR`], when
    /// shadowing is enabled. The directory on disk outlives any single bash
    /// call: it is the bind source for the sandbox's whole lifetime.
    ssh_config_shadow: Option<PathBuf>,
    /// Running D-Bus proxy shared by clones for the sandbox's lifetime.
    keyring_proxy: Option<Arc<DbusProxyHandle>>,
}

impl Sandbox {
    /// Builds a bubblewrap sandbox, failing closed if bwrap or the argv is
    /// invalid.
    pub fn new(config: &Config, workspace: &Path, session_tmp: &Path) -> Result<Self> {
        Self::with_posture(config, workspace, session_tmp, Posture::Bubblewrap)
    }

    /// Builds a sandbox with an explicit posture.
    ///
    /// `Posture::Unsafe` is selected by `--yolo-unsafe`; it does not require
    /// bwrap, but the startup boot check still verifies the host tools.
    pub fn with_posture(
        config: &Config,
        workspace: &Path,
        session_tmp: &Path,
        posture: Posture,
    ) -> Result<Self> {
        let brokk_exe = std::env::current_exe()
            .map_err(|source| Error::other(format!("cannot locate brokk executable: {source}")))?;
        let host = std::env::vars_os().collect();
        Self::build(config, workspace, session_tmp, posture, &brokk_exe, &host)
    }

    /// Builds a sandbox with an injected Brokk executable path.
    ///
    /// Exposed so tests (and embedders) can bind a deterministic executable
    /// instead of `std::env::current_exe()`.
    pub fn with_brokk_exe(
        config: &Config,
        workspace: &Path,
        session_tmp: &Path,
        posture: Posture,
        brokk_exe: &Path,
    ) -> Result<Self> {
        let host = std::env::vars_os().collect();
        Self::build(config, workspace, session_tmp, posture, brokk_exe, &host)
    }

    fn build(
        config: &Config,
        workspace: &Path,
        session_tmp: &Path,
        posture: Posture,
        brokk_exe: &Path,
        host: &HashMap<OsString, OsString>,
    ) -> Result<Self> {
        Self::build_with_etc_ssh(
            config,
            workspace,
            session_tmp,
            posture,
            brokk_exe,
            host,
            Path::new(HOST_ETC_SSH_DIR),
        )
    }

    /// [`Self::build`] with an injectable host `/etc/ssh` source, so tests
    /// never read the machine's real SSH configs.
    #[allow(clippy::too_many_arguments)]
    fn build_with_etc_ssh(
        config: &Config,
        workspace: &Path,
        session_tmp: &Path,
        posture: Posture,
        brokk_exe: &Path,
        host: &HashMap<OsString, OsString>,
        host_etc_ssh: &Path,
    ) -> Result<Self> {
        validate_path(workspace, "workspace")?;
        validate_path(session_tmp, "session temp directory")?;
        if !workspace.is_dir() {
            return Err(Error::other(format!(
                "workspace is not a directory: {}",
                workspace.display()
            )));
        }
        std::fs::create_dir_all(session_tmp).map_err(|source| {
            Error::other(format!(
                "failed to create session temp directory {}: {source}",
                session_tmp.display()
            ))
        })?;

        let mut extras = Vec::with_capacity(config.sandbox.extra_writable_paths.len());
        for extra in &config.sandbox.extra_writable_paths {
            validate_path(extra, "extra writable path")?;
            std::fs::create_dir_all(extra).map_err(|source| {
                Error::other(format!(
                    "failed to create extra writable path {}: {source}",
                    extra.display()
                ))
            })?;
            extras.push(extra.clone());
        }

        if !brokk_exe.is_file() {
            return Err(Error::other(format!(
                "brokk executable does not exist: {}",
                brokk_exe.display()
            )));
        }

        let host_path = host.get(OsStr::new("PATH")).cloned();
        let bash = find_in_path("bash", host_path.as_deref())
            .ok_or_else(|| Error::other("bash was not found on PATH"))?;
        let bwrap = match posture {
            Posture::Bubblewrap => {
                Some(find_in_path("bwrap", host_path.as_deref()).ok_or_else(|| {
                    Error::other(
                        "bwrap was not found on PATH; install bubblewrap or launch with \
                         --yolo-unsafe (Brokk refuses to run unsandboxed by accident)",
                    )
                })?)
            }
            Posture::Unsafe => None,
        };

        let writable = WritablePaths {
            workspace: workspace.to_path_buf(),
            session_tmp: session_tmp.to_path_buf(),
            extras,
        };
        // The unsafe posture inherits the host environment naturally; agent
        // and keyring forwarding are sandbox features and never apply there.
        let ssh_forward = match posture {
            Posture::Bubblewrap => resolve_ssh_forward(&config.sandbox, host)?,
            Posture::Unsafe => None,
        };
        let keyring_forward = match posture {
            Posture::Bubblewrap => resolve_keyring_forward(&config.sandbox, host)?,
            Posture::Unsafe => None,
        };
        let keyring_proxy = match &keyring_forward {
            Some(forward) => {
                let socket_path = next_proxy_socket_path(session_tmp);
                let handle = DbusProxy::start(&forward.host_bus_address, &socket_path)?;
                Some(Arc::new(handle))
            }
            None => None,
        };
        let env = sandbox_env(
            &config.sandbox.env_allowlist,
            &writable,
            host,
            ssh_forward.as_ref(),
            keyring_forward.as_ref(),
        );
        let share_net = true;

        // Fail-closed: an unreadable /etc/ssh must abort the build, not
        // silently ship a sandbox where ssh is broken again.
        let ssh_config_shadow = match posture {
            Posture::Bubblewrap if config.sandbox.shadow_ssh_config => {
                Some(create_shadow_etc_ssh(session_tmp, host_etc_ssh)?)
            }
            _ => None,
        };
        let mounts = SandboxMounts {
            ssh: ssh_forward.as_ref(),
            keyring: keyring_proxy.as_deref(),
            ssh_config: ssh_config_shadow.as_deref(),
        };
        let prefix = match posture {
            Posture::Bubblewrap => {
                bubblewrap_prefix(&writable, &bash, brokk_exe, share_net, &env, &mounts)?
            }
            Posture::Unsafe => vec!["-lc".into()],
        };

        Ok(Self {
            posture,
            writable,
            share_net,
            brokk_exe: brokk_exe.to_path_buf(),
            bash,
            bwrap,
            prefix,
            host_path,
            env,
            socket_override: None,
            ssh_forward,
            keyring_forward,
            keyring_proxy,
            ssh_config_shadow,
        })
    }

    /// Returns a copy of this sandbox whose `bash` calls see `socket` as
    /// `BROKK_SOCK`.
    ///
    /// This is how subagents get their own escape-hatch socket: the main
    /// process environment may still point at the main session's socket, so the
    /// override is applied per sandbox rather than by mutating the host env.
    /// Confinement, writable paths, and posture are unchanged.
    pub fn with_socket_override(&self, socket: &Path) -> Result<Self> {
        validate_path(socket, "BROKK_SOCK")?;
        let mut sandbox = self.clone();
        sandbox.socket_override = Some(socket.to_path_buf());

        let key = OsStr::new("BROKK_SOCK");
        sandbox.env.retain(|(name, _)| name != key);
        sandbox
            .env
            .push((key.to_os_string(), socket.as_os_str().to_os_string()));

        if sandbox.posture == Posture::Bubblewrap {
            let mounts = SandboxMounts {
                ssh: sandbox.ssh_forward.as_ref(),
                keyring: sandbox.keyring_proxy.as_deref(),
                ssh_config: sandbox.ssh_config_shadow.as_deref(),
            };
            sandbox.prefix = bubblewrap_prefix(
                &sandbox.writable,
                &sandbox.bash,
                &sandbox.brokk_exe,
                sandbox.share_net,
                &sandbox.env,
                &mounts,
            )?;
        }
        Ok(sandbox)
    }

    /// Whether the sandbox exposes a host SSH agent at [`SANDBOX_SSH_AGENT`].
    pub fn forwards_ssh_agent(&self) -> bool {
        self.ssh_forward.is_some()
    }

    /// Whether the sandbox exposes a scoped host keyring proxy at
    /// [`SANDBOX_KEYRING`].
    pub fn forwards_keyring(&self) -> bool {
        self.keyring_forward.is_some()
    }

    /// Whether the sandbox binds a shadow copy of the host `/etc/ssh` at
    /// [`SANDBOX_SSH_CONFIG_DIR`].
    pub fn shadows_ssh_config(&self) -> bool {
        self.ssh_config_shadow.is_some()
    }

    pub fn posture(&self) -> Posture {
        self.posture
    }

    pub fn writable(&self) -> &WritablePaths {
        &self.writable
    }

    /// Model-facing description of the writable set.
    pub fn describe_paths(&self) -> String {
        self.writable.describe()
    }

    /// Whether the sandbox shares the host network.
    pub fn share_net(&self) -> bool {
        self.share_net
    }

    /// The Brokk executable bound into the sandbox at [`SANDBOX_BROKK_EXE`].
    pub fn brokk_exe(&self) -> &Path {
        &self.brokk_exe
    }

    /// Full argv (including the per-call command) for tests and diagnostics.
    ///
    /// For bubblewrap this starts with `bwrap` and its mount/unshare flags; for
    /// the unsafe posture it is `[bash, "-lc", command]`.
    pub fn argv(&self, command: &str) -> Vec<String> {
        let program = match self.posture {
            Posture::Bubblewrap => self
                .bwrap
                .as_ref()
                .expect("bubblewrap posture always resolves bwrap"),
            Posture::Unsafe => &self.bash,
        };
        let mut argv = vec![program.to_string_lossy().into_owned()];
        argv.extend(
            self.prefix
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned()),
        );
        argv.push(command.to_string());
        argv
    }

    /// Builds a command ready to spawn for one `bash` call.
    ///
    /// The returned command is intentionally not executed here. `bash.rs` owns
    /// output capture, process-group kills, and mapping a timeout to exit 124.
    pub fn command(&self, command: &str) -> Command {
        match self.posture {
            Posture::Bubblewrap => {
                let mut cmd = Command::new(
                    self.bwrap
                        .as_ref()
                        .expect("bubblewrap posture always resolves bwrap"),
                );
                cmd.args(&self.prefix);
                cmd.arg(command);
                // bwrap's child env is set by `--clearenv`/`--setenv`; keep the
                // bwrap process itself from inheriting Brokk's secrets too.
                cmd.env_clear();
                cmd
            }
            Posture::Unsafe => {
                let mut cmd = Command::new(&self.bash);
                cmd.args(&self.prefix);
                cmd.arg(command);
                cmd.current_dir(&self.writable.workspace);
                for key in TEMP_ENV {
                    cmd.env(key, &self.writable.session_tmp);
                }
                if let Some(socket) = &self.socket_override {
                    cmd.env("BROKK_SOCK", socket);
                }
                cmd
            }
        }
    }

    /// Checks the host for required tools without executing them.
    ///
    /// Returns an error listing every missing tool so startup can fail closed
    /// with a clear message.
    pub fn boot_check(&self) -> Result<BootReport> {
        let report = self.boot_report();
        if report.is_ok() {
            return Ok(report);
        }
        Err(Error::other(format!(
            "sandbox boot check failed: missing required host tools: {} \
             (Brokk refuses to start with an incomplete environment)",
            report.missing.join(", ")
        )))
    }

    /// Pure lookup version of [`Sandbox::boot_check`] for diagnostics and tests.
    pub fn boot_report(&self) -> BootReport {
        let mut found = Vec::with_capacity(REQUIRED_HOST_TOOLS.len() + 1);
        let mut missing = Vec::new();
        for tool in REQUIRED_HOST_TOOLS {
            if find_in_path(tool, self.host_path.as_deref()).is_some() {
                found.push((*tool).to_string());
            } else {
                missing.push((*tool).to_string());
            }
        }
        if self.brokk_exe.is_file() {
            found.push("brokk".to_string());
        } else {
            missing.push("brokk".to_string());
        }
        BootReport { found, missing }
    }
}

fn validate_path(path: &Path, what: &str) -> Result<()> {
    if !path.is_absolute() {
        return Err(Error::other(format!(
            "{what} must be an absolute path: {}",
            path.display()
        )));
    }
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Error::other(format!(
            "{what} contains a NUL byte: {}",
            path.display()
        )));
    }
    Ok(())
}

/// A validated host SSH agent to forward into the bubblewrap sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SshForward {
    host_socket: PathBuf,
}

/// A validated host session bus to expose through the scoped keyring proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyringForward {
    host_bus_address: String,
}

static NEXT_PROXY_SOCKET: AtomicU64 = AtomicU64::new(1);

/// Unique host-side proxy path under the session temp dir.
///
/// Rebuilds can overlap with a previous proxy whose task is still unwinding,
/// so each proxy gets its own path; a stale cleanup can never unlink its
/// replacement.
fn next_proxy_socket_path(session_tmp: &Path) -> PathBuf {
    let id = NEXT_PROXY_SOCKET.fetch_add(1, Ordering::Relaxed);
    session_tmp.join(format!("keyring-{id}.sock"))
}

/// Resolves the host session bus to proxy into the sandbox.
///
/// Forwarding requires [`SandboxConfig::forward_keyring`]. When it is on, an
/// explicit [`SandboxConfig::keyring_bus_address`] is the only source
/// considered and is never allowed to fall back to the host environment;
/// otherwise the host `DBUS_SESSION_BUS_ADDRESS` is validated fail-closed with
/// errors naming the config key and remedies. When the toggle is off,
/// forwarding is off regardless of the explicit address.
fn resolve_keyring_forward(
    sandbox: &SandboxConfig,
    host: &HashMap<OsString, OsString>,
) -> Result<Option<KeyringForward>> {
    if !sandbox.forward_keyring {
        return Ok(None);
    }
    if let Some(explicit) = &sandbox.keyring_bus_address {
        validate_host_bus_address(explicit).map_err(|reason| {
            Error::other(format!(
                "sandbox.keyring_bus_address is unusable: {reason}; set \
                 sandbox.keyring_bus_address to a reachable Unix session bus address \
                 (unix:path=/path/to/bus) or unset it"
            ))
        })?;
        return Ok(Some(KeyringForward {
            host_bus_address: explicit.clone(),
        }));
    }
    let value = match host.get(OsStr::new("DBUS_SESSION_BUS_ADDRESS")) {
        Some(value) => value.to_str().ok_or_else(|| {
            Error::other(
                "sandbox.forward_keyring is enabled but host DBUS_SESSION_BUS_ADDRESS \
                 is not valid UTF-8; set sandbox.keyring_bus_address, export a valid \
                 DBUS_SESSION_BUS_ADDRESS on the host, or disable sandbox.forward_keyring",
            )
        })?,
        None => {
            return Err(Error::other(
                "sandbox.forward_keyring is enabled but DBUS_SESSION_BUS_ADDRESS is not \
                 set on the host; set sandbox.keyring_bus_address, export \
                 DBUS_SESSION_BUS_ADDRESS, or disable sandbox.forward_keyring",
            ));
        }
    };
    validate_host_bus_address(value).map_err(|reason| {
        Error::other(format!(
            "sandbox.forward_keyring is enabled but the host DBUS_SESSION_BUS_ADDRESS \
             is unusable: {reason}; set sandbox.keyring_bus_address, export a valid \
             DBUS_SESSION_BUS_ADDRESS on the host, or disable sandbox.forward_keyring"
        ))
    })?;
    Ok(Some(KeyringForward {
        host_bus_address: value.to_string(),
    }))
}

/// Resolves the host SSH agent to forward into the sandbox.
///
/// Returns `None` when forwarding is off: no `ssh_agent_socket` and no
/// `forward_ssh_agent`, so no mount, no forced variable. An explicit
/// [`SandboxConfig::ssh_agent_socket`] takes precedence and wins outright —
/// it is the only socket considered, so a host `SSH_AUTH_SOCK` is never a
/// source or fallback for it. When unset, behavior is exactly the automatic
/// `SSH_AUTH_SOCK` path: validated, with fail-closed errors that name
/// `sandbox.forward_ssh_agent`.
fn resolve_ssh_forward(
    sandbox: &SandboxConfig,
    host: &HashMap<OsString, OsString>,
) -> Result<Option<SshForward>> {
    // Explicit socket: always validated; never falls back to the host env.
    if let Some(explicit) = &sandbox.ssh_agent_socket {
        validate_explicit_agent_socket(explicit)?;
        return Ok(Some(SshForward {
            host_socket: explicit.clone(),
        }));
    }
    if !sandbox.forward_ssh_agent {
        return Ok(None);
    }
    let key = OsStr::new("SSH_AUTH_SOCK");
    let value = host.get(key).cloned().ok_or_else(|| {
        Error::other(
            "SSH agent forwarding is enabled but SSH_AUTH_SOCK is not set on the host; \
             start an agent (e.g. ssh-add or your desktop keychain), unset \
             sandbox.forward_ssh_agent, or launch with the --yolo-unsafe posture",
        )
    })?;
    let path = PathBuf::from(&value);
    validate_path(&path, "host SSH_AUTH_SOCK")?;
    let metadata = std::fs::metadata(&path).map_err(|source| {
        Error::other(format!(
            "SSH agent forwarding is enabled but the SSH_AUTH_SOCK path does not exist: {} ({source}); \
             start your agent or disable sandbox.forward_ssh_agent",
            path.display()
        ))
    })?;
    use std::os::unix::fs::FileTypeExt;
    if !metadata.file_type().is_socket() {
        return Err(Error::other(format!(
            "SSH agent forwarding is enabled but SSH_AUTH_SOCK is not a Unix socket: {} ({})",
            path.display(),
            value.to_string_lossy()
        )));
    }
    Ok(Some(SshForward { host_socket: path }))
}

/// Validates an explicit [`SandboxConfig::ssh_agent_socket`] path. Every
/// failure mode names the setting so the user knows exactly what to fix; no
/// failure falls back to the host `SSH_AUTH_SOCK`.
fn validate_explicit_agent_socket(path: &Path) -> Result<()> {
    validate_path(path, "sandbox.ssh_agent_socket")?;
    let metadata = std::fs::metadata(path).map_err(|source| {
        Error::other(format!(
            "sandbox.ssh_agent_socket does not exist: {} ({source}); \
             start the agent that owns the socket or unset sandbox.ssh_agent_socket",
            path.display()
        ))
    })?;
    use std::os::unix::fs::FileTypeExt;
    if !metadata.file_type().is_socket() {
        return Err(Error::other(format!(
            "sandbox.ssh_agent_socket is not a Unix socket: {} (forwarding requires a \
             live agent socket, not a regular file)",
            path.display()
        )));
    }
    Ok(())
}

fn sandbox_env(
    allowlist: &[String],
    writable: &WritablePaths,
    host: &HashMap<OsString, OsString>,
    ssh_forward: Option<&SshForward>,
    keyring_forward: Option<&KeyringForward>,
) -> Vec<(OsString, OsString)> {
    let mut env = Vec::new();
    let mut seen: Vec<OsString> = Vec::new();

    for name in BASE_ENV {
        let key = OsStr::new(name);
        if let Some(value) = host.get(key) {
            // Make the bound brokk executable resolvable as `brokk ctl`.
            let value = if *name == "PATH" {
                let mut path = OsString::from(SANDBOX_BROKK_BIN_DIR);
                path.push(":");
                path.push(value);
                path
            } else {
                value.clone()
            };
            env.push((key.to_os_string(), value));
            seen.push(key.to_os_string());
        }
    }
    for name in TEMP_ENV {
        let key = OsStr::new(name);
        env.push((
            key.to_os_string(),
            writable.session_tmp.as_os_str().to_os_string(),
        ));
        seen.push(key.to_os_string());
    }
    // Forwarding pins SSH_AUTH_SOCK to the fixed sandbox path, ahead of the
    // allowlist so an allowlisted host value can never override it.
    if ssh_forward.is_some() {
        let key = OsStr::new("SSH_AUTH_SOCK");
        env.push((key.to_os_string(), OsString::from(SANDBOX_SSH_AGENT)));
        seen.push(key.to_os_string());
    }
    // Forwarding pins the session bus address to the in-sandbox proxy path,
    // ahead of the allowlist so a host value can never override or leak.
    if keyring_forward.is_some() {
        let key = OsStr::new("DBUS_SESSION_BUS_ADDRESS");
        env.push((
            key.to_os_string(),
            OsString::from(format!("unix:path={SANDBOX_KEYRING}")),
        ));
        seen.push(key.to_os_string());
    }
    for name in allowlist {
        if name.is_empty() || name.contains('\0') {
            continue;
        }
        let key = OsStr::new(name);
        if seen.iter().any(|existing| existing == key) {
            continue;
        }
        // Forwarded host endpoints are never overridden by an allowlisted
        // host value: the fixed sandbox paths win, and the host paths must
        // not leak into the sandbox.
        if ssh_forward.is_some() && *name == "SSH_AUTH_SOCK" {
            continue;
        }
        if keyring_forward.is_some() && *name == "DBUS_SESSION_BUS_ADDRESS" {
            continue;
        }
        if let Some(value) = host.get(key) {
            env.push((key.to_os_string(), value.clone()));
            seen.push(key.to_os_string());
        }
    }
    env
}

/// Creates (or refreshes) the user-owned shadow copy of `/etc/ssh` under the
/// session temp dir and returns its path.
///
/// Only client-side config is copied: host keys (`ssh_host_*key`) are
/// unreadable and unused by a client. Symlinks are materialized as regular
/// files: OpenSSH `lstat`s config files and rejects ones it does not own,
/// and the stock `ssh_config.d` entries are symlinks into read-only `/usr`.
fn create_shadow_etc_ssh(session_tmp: &Path, host: &Path) -> Result<PathBuf> {
    let dest = session_tmp.join(SHADOW_ETC_SSH_DIR);
    // A stale copy is fully replaced: the mount source must match the host
    // at construction time, and a partial refresh could leave removed files.
    if dest.exists() {
        std::fs::remove_dir_all(&dest).map_err(|source| {
            Error::other(format!(
                "cannot refresh the SSH config shadow at {}: {source}",
                dest.display()
            ))
        })?;
    }
    if !host.is_dir() {
        // No host config to shadow; ssh then uses its built-in defaults plus
        // the user's ~/.ssh, which is already bound as the user.
        return Ok(dest);
    }

    std::fs::create_dir_all(&dest).map_err(|source| {
        Error::other(format!(
            "cannot create SSH config shadow at {}: {source}",
            dest.display()
        ))
    })?;

    let mut stack = vec![host.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|source| {
            Error::other(format!(
                "cannot read {} for the SSH config shadow: {source}; disable \
                 sandbox.shadow_ssh_config or fix the host directory",
                dir.display()
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(|source| {
                Error::other(format!(
                    "cannot list {} for the SSH config shadow: {source}",
                    dir.display()
                ))
            })?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let path = entry.path();
            // Metadata follows symlinks, which is also the host-key filter.
            let metadata = match std::fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            let relative = dest.join(strip_prefix(&dir, host).join(&name));
            // Directory-ness is judged by the link itself, not the target:
            // a symlink to a directory must become a regular file here.
            if path.is_dir() {
                std::fs::create_dir_all(&relative).map_err(|source| {
                    Error::other(format!(
                        "cannot create {} for the SSH config shadow: {source}",
                        relative.display()
                    ))
                })?;
                stack.push(path);
            } else if metadata.is_file()
                && !(name_str.starts_with("ssh_host_") && name_str.contains("key"))
            {
                std::fs::copy(&path, &relative).map_err(|source| {
                    Error::other(format!(
                        "cannot copy {} into the SSH config shadow: {source}",
                        path.display()
                    ))
                })?;
            }
        }
    }
    Ok(dest)
}

/// `dir` minus the `root` prefix, so shadow paths stay relative to the root.
fn strip_prefix(dir: &Path, root: &Path) -> PathBuf {
    dir.strip_prefix(root)
        .unwrap_or(Path::new(""))
        .to_path_buf()
}

/// Host endpoints mounted into the sandbox: agent socket, keyring proxy, and
/// the `/etc/ssh` shadow copy. A field being `None` means no mount.
struct SandboxMounts<'a> {
    ssh: Option<&'a SshForward>,
    keyring: Option<&'a DbusProxyHandle>,
    ssh_config: Option<&'a Path>,
}

fn bubblewrap_prefix(
    writable: &WritablePaths,
    bash: &Path,
    brokk_exe: &Path,
    share_net: bool,
    env: &[(OsString, OsString)],
    mounts: &SandboxMounts<'_>,
) -> Result<Vec<OsString>> {
    let mut args: Vec<OsString> = Vec::new();

    // Read-only host root first. Writables and the Brokk mount below shadow it.
    push(&mut args, "--ro-bind");
    push(&mut args, "/");
    push(&mut args, "/");

    // User-owned /etc/ssh over the nobody-owned host one: OpenSSH refuses
    // configs it does not own (root or self), and the user namespace maps
    // host root to nobody, so stock host configs make every ssh call fail.
    // Binds nest over the read-only root; no tmpfs is involved.
    if let Some(shadow) = mounts.ssh_config {
        push(&mut args, "--ro-bind");
        push(&mut args, shadow);
        push(&mut args, SANDBOX_SSH_CONFIG_DIR);
    }

    // Bind Brokk's own executable at a fixed path so `brokk ctl` works for both
    // installed and dev builds. `/` is read-only, so replace `/run` with a
    // small tmpfs, create the parent with `--dir`, then remount it read-only so
    // the tmpfs cannot become an extra writable hole.
    push(&mut args, "--tmpfs");
    push(&mut args, "/run");
    push(&mut args, "--dir");
    push(&mut args, "/run/brokk");
    push(&mut args, "--dir");
    push(&mut args, "/run/brokk/bin");
    push(&mut args, "--ro-bind");
    push(&mut args, brokk_exe);
    push(&mut args, SANDBOX_BROKK_EXE);
    // The host agent socket is bound read-only onto the tmpfs inside
    // /run/brokk (already created above), before the read-only remount, so
    // SSH_AUTH_SOCK can point at a real Unix socket regardless of where the
    // host agent lives.
    if let Some(forward) = mounts.ssh {
        push(&mut args, "--ro-bind");
        push(&mut args, &forward.host_socket);
        push(&mut args, SANDBOX_SSH_AGENT);
    }
    if let Some(proxy) = mounts.keyring {
        push(&mut args, "--ro-bind");
        push(&mut args, proxy.socket_path());
        push(&mut args, SANDBOX_KEYRING);
    }
    push(&mut args, "--remount-ro");
    push(&mut args, "/run");

    for path in writable.all() {
        push(&mut args, "--bind");
        push(&mut args, path);
        push(&mut args, path);
    }

    push(&mut args, "--unshare-all");
    if share_net {
        push(&mut args, "--share-net");
    }
    push(&mut args, "--die-with-parent");
    push(&mut args, "--dev-bind");
    push(&mut args, "/dev");
    push(&mut args, "/dev");
    push(&mut args, "--proc");
    push(&mut args, "/proc");
    push(&mut args, "--chdir");
    push(&mut args, writable.workspace.as_os_str());

    push(&mut args, "--clearenv");
    for (key, value) in env {
        if key.as_encoded_bytes().contains(&0) || value.as_encoded_bytes().contains(&0) {
            return Err(Error::other(
                "sandbox environment contains a NUL byte".to_string(),
            ));
        }
        push(&mut args, "--setenv");
        args.push(key.clone());
        args.push(value.clone());
    }

    push(&mut args, "--");
    push(&mut args, bash.as_os_str());
    push(&mut args, "-lc");

    Ok(args)
}

fn push(args: &mut Vec<OsString>, value: impl AsRef<OsStr>) {
    args.push(value.as_ref().to_os_string());
}

fn find_in_path(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    let path = path?;
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    match path.metadata() {
        Ok(metadata) => metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests;
