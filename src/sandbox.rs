//! Bubblewrap sandbox argv, writable-path set, and boot check.
//!
//! Every `bash` call runs in an unprivileged `bubblewrap` with a read-only host
//! root and a writable set made of the workspace, the session temp dir, and any
//! configured extras. [`WritablePaths`] is the single source of truth: the same
//! paths feed both the bwrap argv and [`Sandbox::describe_paths`], so the
//! model-facing description cannot drift from enforcement.
//!
//! Brokk never inherits its environment into the sandbox. The base environment
//! is fixed (`PATH`, `HOME`, `USER`, `LANG`, `TMPDIR`/`TEMP`/`TMP`,
//! `BROKK_SOCK`); `config.sandbox.env_allowlist` may add named variables that
//! exist on the host, but it cannot remove or override the base set. Provider
//! keys therefore stay out of the sandbox.
//!
//! SSH agent forwarding is opt-in (`config.sandbox.forward_ssh_agent` or the
//! session's `--ssh-agent` flag). When enabled for the bubblewrap posture,
//! Brokk validates the host `SSH_AUTH_SOCK` (absolute, existing Unix socket),
//! read-only-binds it at the fixed path [`SANDBOX_SSH_AGENT`], and sets
//! `SSH_AUTH_SOCK` to that path inside the sandbox. The host socket path is
//! never exposed: a host value allowlisted via `env_allowlist` cannot
//! override the forwarded fixed path. When forwarding is off, no mount is
//! added and `SSH_AUTH_SOCK` is not forced in either direction. The
//! [`Posture::Unsafe`] posture ignores the setting: the host environment,
//! including any host `SSH_AUTH_SOCK`, is inherited naturally.
//!
//! Client-side SSH config is always fixed up for the bubblewrap posture
//! (`config.sandbox.shadow_ssh_config`, on by default): OpenSSH refuses
//! host-root-owned configs under the user namespace, so a user-owned copy of
//! `/etc/ssh` is bound read-only at [`SANDBOX_SSH_CONFIG_DIR`].
//!
//! Keyring forwarding is opt-in (`config.sandbox.forward_keyring`). When
//! enabled for the bubblewrap posture, Brokk starts a scoped D-Bus proxy on a
//! host socket under the session temp dir, read-only-binds it at the fixed
//! path [`SANDBOX_KEYRING`] on the `/run` tmpfs before the read-only remount,
//! and forces `DBUS_SESSION_BUS_ADDRESS=unix:path=/run/brokk/dbus.sock` inside
//! the sandbox. The refcounted proxy handle is shared across clones of this
//! sandbox and stays alive until the last clone drops. See the Keyring
//! forwarding section of `docs/architecture.md` for the scope, config and
//! validation contract, and the diagnostic note that sandboxed `gh` auth
//! failures/401s usually mean the session bus is unreachable (re-running
//! `gh auth login` will not fix it).
//!
//! `--yolo-unsafe` selects [`Posture::Unsafe`] for the whole session: commands
//! run as the user with the user's environment, still with `TMPDIR`/`TEMP`/`TMP`
//! pointed at the session temp dir. Only the *sandbox* environment is
//! allowlisted; the unsafe posture intentionally inherits the host environment.
//!
//! Timeouts are executed by `bash.rs`: it wraps [`Sandbox::command`]
//! in `tokio::time::timeout`, kills the process group, and reports exit code
//! `124`. This module only defines [`DEFAULT_TIMEOUT_SECS`] and
//! [`MAX_TIMEOUT_SECS`].

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::process::Command;

use crate::config::{Config, SandboxConfig};
use crate::dbus_proxy::{validate_host_bus_address, DbusProxy, DbusProxyHandle};
use crate::error::{Error, Result};

/// Default per-`bash`-call timeout, in seconds.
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
    /// Tool names that are missing.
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

    /// Session-wide posture.
    pub fn posture(&self) -> Posture {
        self.posture
    }

    /// The single writable-path set.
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
mod tests {
    use super::*;
    use crate::config::SandboxConfig;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    struct Fixture {
        _tmp: tempfile::TempDir,
        workspace: PathBuf,
        session_tmp: PathBuf,
        extras: PathBuf,
        brokk_exe: PathBuf,
        bin: PathBuf,
        config: Config,
        /// Fake host `/etc/ssh` source for the shadow copy; never the real
        /// machine's configs.
        host_etc_ssh: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let workspace = tmp.path().join("workspace");
            let session_tmp = tmp.path().join("session");
            let extras = tmp.path().join("extras");
            let bin = tmp.path().join("bin");
            fs::create_dir_all(&workspace).unwrap();
            fs::create_dir_all(&session_tmp).unwrap();
            fs::create_dir_all(&bin).unwrap();

            for tool in ["bwrap", "bash"] {
                fake_executable(&bin.join(tool));
            }
            let brokk_exe = tmp.path().join("brokk");
            fake_executable(&brokk_exe);

            // Fake host /etc/ssh: a config, a symlinked config.d entry (the
            // stock systemd shape), and a host key that must never be copied.
            let host_etc_ssh = tmp.path().join("host-etc-ssh");
            fs::create_dir_all(host_etc_ssh.join("ssh_config.d")).unwrap();
            fs::write(host_etc_ssh.join("ssh_config"), "Host *.test\n").unwrap();
            fs::write(tmp.path().join("proxy.conf"), "ProxyCommand true\n").unwrap();
            std::os::unix::fs::symlink(
                tmp.path().join("proxy.conf"),
                host_etc_ssh.join("ssh_config.d/10-proxy.conf"),
            )
            .unwrap();
            fs::write(host_etc_ssh.join("ssh_host_ed25519_key"), "SECRET\n").unwrap();

            let config = Config {
                sandbox: SandboxConfig {
                    extra_writable_paths: vec![extras.clone()],
                    env_allowlist: vec!["ALLOWED_ENV".to_string(), "ABSENT_ENV".to_string()],
                    ..Default::default()
                },
                ..Default::default()
            };

            Self {
                _tmp: tmp,
                workspace,
                session_tmp,
                extras,
                brokk_exe,
                bin,
                config,
                host_etc_ssh,
            }
        }

        fn host(&self) -> HashMap<OsString, OsString> {
            [
                ("PATH", self.bin.as_os_str()),
                ("HOME", OsStr::new("/home/tester")),
                ("USER", OsStr::new("tester")),
                ("LANG", OsStr::new("C.UTF-8")),
                ("BROKK_SOCK", OsStr::new("/run/brokk.sock")),
                ("ALLOWED_ENV", OsStr::new("allowed-value")),
                ("OPENAI_API_KEY", OsStr::new("sk-secret-never-in-sandbox")),
            ]
            .into_iter()
            .map(|(key, value)| (OsString::from(key), value.to_os_string()))
            .collect()
        }

        fn sandbox(&self, posture: Posture) -> Sandbox {
            Sandbox::build_with_etc_ssh(
                &self.config,
                &self.workspace,
                &self.session_tmp,
                posture,
                &self.brokk_exe,
                &self.host(),
                &self.host_etc_ssh,
            )
            .unwrap()
        }
    }

    fn fake_executable(path: &Path) {
        fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    fn window_contains(argv: &[String], window: &[&str]) -> bool {
        argv.windows(window.len()).any(|candidate| {
            candidate
                .iter()
                .map(String::as_str)
                .eq(window.iter().copied())
        })
    }

    fn env_value<'a>(argv: &'a [String], name: &str) -> Option<&'a str> {
        argv.windows(3)
            .find(|window| window[0] == "--setenv" && window[1] == name)
            .map(|window| window[2].as_str())
    }

    #[test]
    fn bubblewrap_binds_the_ssh_config_shadow_read_only() {
        let fixture = Fixture::new();
        let sandbox = fixture.sandbox(Posture::Bubblewrap);
        let argv = sandbox.argv("true");

        assert!(sandbox.shadows_ssh_config());
        let shadow = fixture.session_tmp.join(SHADOW_ETC_SSH_DIR);
        assert!(
            window_contains(
                &argv,
                &[
                    "--ro-bind",
                    shadow.to_str().unwrap(),
                    SANDBOX_SSH_CONFIG_DIR
                ]
            ),
            "argv: {argv:?}"
        );
        // The shadow dir is a user-owned copy: configs present, the symlink
        // materialized as a regular file, host keys never copied.
        assert!(shadow.join("ssh_config").is_file());
        let materialized = shadow.join("ssh_config.d/10-proxy.conf");
        assert!(materialized.is_file());
        assert!(!materialized
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!shadow.join("ssh_host_ed25519_key").exists());
    }

    #[test]
    fn shadow_ssh_config_can_be_disabled() {
        let mut fixture = Fixture::new();
        fixture.config.sandbox.shadow_ssh_config = false;
        let sandbox = fixture.sandbox(Posture::Bubblewrap);
        let argv = sandbox.argv("true");

        assert!(!sandbox.shadows_ssh_config());
        assert!(
            !argv.iter().any(|arg| arg == SANDBOX_SSH_CONFIG_DIR),
            "argv: {argv:?}"
        );
        assert!(!fixture.session_tmp.join(SHADOW_ETC_SSH_DIR).exists());
    }

    #[test]
    fn unsafe_posture_never_builds_the_ssh_config_shadow() {
        let fixture = Fixture::new();
        let sandbox = fixture.sandbox(Posture::Unsafe);

        assert!(!sandbox.shadows_ssh_config());
    }

    #[test]
    fn writable_paths_are_the_single_source_for_argv_and_description() {
        let fixture = Fixture::new();
        let sandbox = fixture.sandbox(Posture::Bubblewrap);
        let description = sandbox.describe_paths();
        let argv = sandbox.argv("true");

        for path in sandbox.writable().all() {
            let path = path.to_string_lossy();
            assert!(
                description.contains(path.as_ref()),
                "describe_paths missing {path}: {description}"
            );
            assert!(
                window_contains(&argv, &["--bind", &path, &path]),
                "argv missing writable mount {path}: {argv:?}"
            );
        }
        assert_eq!(description, sandbox.writable().describe());
    }

    #[test]
    fn bubblewrap_argv_has_read_only_root_and_required_isolation_flags() {
        let fixture = Fixture::new();
        let sandbox = fixture.sandbox(Posture::Bubblewrap);
        let argv = sandbox.argv("echo hi");

        assert_eq!(argv[0], fixture.bin.join("bwrap").to_string_lossy());
        assert!(window_contains(&argv, &["--ro-bind", "/", "/"]));
        assert!(window_contains(&argv, &["--unshare-all"]));
        assert!(window_contains(&argv, &["--share-net"]));
        assert!(window_contains(&argv, &["--die-with-parent"]));
        assert!(window_contains(&argv, &["--dev-bind", "/dev", "/dev"]));
        assert!(window_contains(&argv, &["--proc", "/proc"]));
        assert!(window_contains(
            &argv,
            &["--chdir", &fixture.workspace.to_string_lossy()]
        ));
        assert!(argv.ends_with(&[
            fixture.bin.join("bash").to_string_lossy().into_owned(),
            "-lc".to_string(),
            "echo hi".to_string(),
        ]));
    }

    #[test]
    fn writable_mounts_include_workspace_session_temp_and_extras() {
        let fixture = Fixture::new();
        let sandbox = fixture.sandbox(Posture::Bubblewrap);
        let argv = sandbox.argv("true");

        for path in [&fixture.workspace, &fixture.session_tmp, &fixture.extras] {
            let path = path.to_string_lossy().into_owned();
            assert!(
                window_contains(&argv, &["--bind", &path, &path]),
                "missing bind for {path}: {argv:?}"
            );
        }
    }

    #[test]
    fn socket_override_replaces_brokk_sock_without_changing_the_writable_set() {
        let fixture = Fixture::new();
        let sandbox = fixture.sandbox(Posture::Bubblewrap);
        let socket = fixture.session_tmp.join("nested.sock");

        let overridden = sandbox.with_socket_override(&socket).unwrap();
        let argv = overridden.argv("true");
        assert_eq!(
            env_value(&argv, "BROKK_SOCK"),
            Some(socket.to_string_lossy().as_ref())
        );
        assert_eq!(overridden.writable(), sandbox.writable());
        assert_eq!(overridden.posture(), sandbox.posture());
    }

    #[test]
    fn socket_override_requires_an_absolute_path() {
        let fixture = Fixture::new();
        let sandbox = fixture.sandbox(Posture::Unsafe);
        assert!(sandbox
            .with_socket_override(Path::new("relative.sock"))
            .is_err());
    }

    #[test]
    fn brokk_executable_is_bound_at_the_fixed_path() {
        let fixture = Fixture::new();
        let sandbox = fixture.sandbox(Posture::Bubblewrap);
        let argv = sandbox.argv("true");

        assert!(window_contains(&argv, &["--tmpfs", "/run"]));
        assert!(window_contains(&argv, &["--dir", "/run/brokk"]));
        assert!(window_contains(&argv, &["--dir", "/run/brokk/bin"]));
        assert!(window_contains(
            &argv,
            &[
                "--ro-bind",
                &fixture.brokk_exe.to_string_lossy(),
                SANDBOX_BROKK_EXE,
            ]
        ));
        assert!(window_contains(&argv, &["--remount-ro", "/run"]));
    }

    #[test]
    fn env_is_cleared_and_only_the_allowlist_reaches_the_sandbox() {
        let fixture = Fixture::new();
        let sandbox = fixture.sandbox(Posture::Bubblewrap);
        let argv = sandbox.argv("true");

        let clear_index = argv.iter().position(|arg| arg == "--clearenv").unwrap();
        let setenv_index = argv.iter().position(|arg| arg == "--setenv").unwrap();
        assert!(
            clear_index < setenv_index,
            "--clearenv must precede --setenv"
        );

        let expected_path = format!("{SANDBOX_BROKK_BIN_DIR}:{}", fixture.bin.display());
        assert_eq!(env_value(&argv, "PATH"), Some(expected_path.as_str()));
        assert_eq!(env_value(&argv, "HOME"), Some("/home/tester"));
        assert_eq!(env_value(&argv, "USER"), Some("tester"));
        assert_eq!(env_value(&argv, "LANG"), Some("C.UTF-8"));
        assert_eq!(env_value(&argv, "BROKK_SOCK"), Some("/run/brokk.sock"));
        assert_eq!(env_value(&argv, "ALLOWED_ENV"), Some("allowed-value"));
        assert_eq!(env_value(&argv, "ABSENT_ENV"), None);

        let joined = argv.join("\0");
        assert!(
            !joined.contains("sk-secret-never-in-sandbox"),
            "provider key leaked into sandbox argv: {argv:?}"
        );
        assert!(
            !joined.contains("OPENAI_API_KEY"),
            "non-allowlisted key name leaked into sandbox argv: {argv:?}"
        );
    }

    #[test]
    fn temp_variables_are_redirected_to_the_session_temp_dir() {
        let fixture = Fixture::new();
        let sandbox = fixture.sandbox(Posture::Bubblewrap);
        let argv = sandbox.argv("true");
        let session_tmp = fixture.session_tmp.to_string_lossy().into_owned();

        for name in TEMP_ENV {
            assert_eq!(
                env_value(&argv, name),
                Some(session_tmp.as_str()),
                "{name} must point at the session temp dir"
            );
        }
    }

    #[test]
    fn empty_allowlist_name_and_missing_host_vars_add_nothing() {
        let fixture = Fixture::new();
        let mut config = fixture.config.clone();
        config.sandbox.env_allowlist = vec!["".to_string(), "ABSENT_ENV".to_string()];
        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap();
        let argv = sandbox.argv("true");

        assert_eq!(env_value(&argv, ""), None);
        assert_eq!(env_value(&argv, "ABSENT_ENV"), None);
    }

    #[test]
    fn unsafe_posture_runs_plain_bash_in_the_workspace_and_redirects_temp() {
        let fixture = Fixture::new();
        let sandbox = fixture.sandbox(Posture::Unsafe);
        assert_eq!(sandbox.posture(), Posture::Unsafe);
        assert_eq!(
            sandbox.argv("echo hi"),
            vec![
                fixture.bin.join("bash").to_string_lossy().into_owned(),
                "-lc".to_string(),
                "echo hi".to_string(),
            ]
        );

        let command = sandbox.command("echo hi");
        let std_command = command.as_std();
        assert_eq!(
            std_command.get_current_dir(),
            Some(fixture.workspace.as_path())
        );
        let env: HashMap<_, _> = std_command.get_envs().collect();
        for name in TEMP_ENV {
            assert_eq!(
                env.get(OsStr::new(name)).and_then(|value| *value),
                Some(fixture.session_tmp.as_os_str()),
                "{name} must point at the session temp dir in unsafe mode"
            );
        }
    }

    #[test]
    fn fail_closed_when_bwrap_is_missing() {
        let fixture = Fixture::new();
        fs::remove_file(fixture.bin.join("bwrap")).unwrap();

        let error = Sandbox::build(
            &fixture.config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap_err();

        assert!(error.to_string().contains("bwrap"), "{error}");
    }

    #[test]
    fn unsafe_posture_does_not_require_bwrap() {
        let fixture = Fixture::new();
        fs::remove_file(fixture.bin.join("bwrap")).unwrap();

        let sandbox = Sandbox::build(
            &fixture.config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Unsafe,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap();

        assert_eq!(sandbox.posture(), Posture::Unsafe);
    }

    #[test]
    fn socket_override_retains_ssh_agent_forwarding() {
        let fixture = Fixture::new();
        let host_sock = fixture._tmp.path().join("agent.sock");
        let listener = unix_listener_at(&host_sock);

        let mut config = fixture.config.clone();
        config.sandbox.forward_ssh_agent = true;
        let mut host = fixture.host();
        host.insert(
            OsString::from("SSH_AUTH_SOCK"),
            host_sock.as_os_str().to_os_string(),
        );
        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap();
        assert!(sandbox.forwards_ssh_agent());

        let overridden = sandbox
            .with_socket_override(&fixture.session_tmp.join("sub.sock"))
            .unwrap();
        let argv = overridden.argv("true");

        assert_eq!(env_value(&argv, "SSH_AUTH_SOCK"), Some(SANDBOX_SSH_AGENT));
        assert!(
            window_contains(
                &argv,
                &["--ro-bind", &host_sock.to_string_lossy(), SANDBOX_SSH_AGENT]
            ),
            "socket override lost the ssh bind: {argv:?}"
        );
        assert_eq!(
            env_value(&argv, "BROKK_SOCK"),
            Some(
                fixture
                    .session_tmp
                    .join("sub.sock")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        drop(listener);
    }

    #[test]
    fn unsafe_posture_ignores_forwarding_and_inherits_the_host_agent() {
        let fixture = Fixture::new();
        let mut config = fixture.config.clone();
        config.sandbox.forward_ssh_agent = true;
        // No SSH_AUTH_SOCK on the host: unsafe must not fail on it.
        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Unsafe,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap();

        assert!(!sandbox.forwards_ssh_agent());
        let command = sandbox.command("env");
        // Unsafe inherits the host environment; nothing is forced.
        let env: HashMap<_, _> = command.as_std().get_envs().collect();
        assert_eq!(
            env.get(OsStr::new("SSH_AUTH_SOCK"))
                .and_then(|value| *value),
            None
        );
        let std_command = command.as_std();
        assert_eq!(
            std_command.get_current_dir(),
            Some(fixture.workspace.as_path())
        );
    }

    #[test]
    fn non_absolute_extras_are_rejected() {
        let fixture = Fixture::new();
        let mut config = fixture.config.clone();
        config.sandbox.extra_writable_paths = vec![PathBuf::from("relative/extra")];

        let error = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap_err();

        assert!(error.to_string().contains("absolute"), "{error}");
    }

    #[test]
    fn missing_extras_are_created_so_they_can_be_bound() {
        let fixture = Fixture::new();
        let extra = fixture._tmp.path().join("not-yet-there");
        let mut config = fixture.config.clone();
        config.sandbox.extra_writable_paths = vec![extra.clone()];

        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap();

        assert!(extra.is_dir());
        assert!(sandbox.writable().extras.contains(&extra));
    }

    #[test]
    fn boot_check_finds_all_tools_on_a_fake_path() {
        let fixture = Fixture::new();
        for tool in REQUIRED_HOST_TOOLS {
            fake_executable(&fixture.bin.join(tool));
        }
        let sandbox = fixture.sandbox(Posture::Bubblewrap);

        let report = sandbox.boot_check().unwrap();

        for tool in REQUIRED_HOST_TOOLS {
            assert!(report.found.contains(&tool.to_string()), "missing {tool}");
        }
        assert!(report.found.contains(&"brokk".to_string()));
        assert!(report.missing.is_empty());
    }

    #[test]
    fn boot_check_reports_missing_tools() {
        let fixture = Fixture::new();
        for tool in REQUIRED_HOST_TOOLS {
            if *tool != "lynx" && *tool != "yq" {
                fake_executable(&fixture.bin.join(tool));
            }
        }
        let sandbox = fixture.sandbox(Posture::Bubblewrap);

        let error = sandbox.boot_check().unwrap_err();
        let message = error.to_string();

        assert!(message.contains("lynx"), "{message}");
        assert!(message.contains("yq"), "{message}");
        assert!(!message.contains("bwrap"), "{message}");
    }

    #[test]
    fn boot_check_reports_a_missing_brokk_executable() {
        let fixture = Fixture::new();
        for tool in REQUIRED_HOST_TOOLS {
            fake_executable(&fixture.bin.join(tool));
        }
        let sandbox = fixture.sandbox(Posture::Bubblewrap);
        fs::remove_file(&fixture.brokk_exe).unwrap();

        let error = sandbox.boot_check().unwrap_err();

        assert!(error.to_string().contains("brokk"), "{error}");
    }

    /// Creates a real listening Unix socket at `path` and returns the listener.
    fn unix_listener_at(path: &Path) -> std::os::unix::net::UnixListener {
        std::os::unix::net::UnixListener::bind(path).unwrap()
    }

    #[test]
    fn ssh_forwarding_without_a_host_agent_fails_actionably() {
        let fixture = Fixture::new();
        let mut config = fixture.config.clone();
        config.sandbox.forward_ssh_agent = true;
        // fixture.host() carries no SSH_AUTH_SOCK.
        let error = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap_err();

        let message = error.to_string();
        assert!(message.contains("SSH_AUTH_SOCK"), "{message}");
        assert!(message.contains("forward_ssh_agent"), "{message}");
    }

    #[test]
    fn ssh_forwarding_rejects_a_relative_host_socket() {
        let fixture = Fixture::new();
        let mut config = fixture.config.clone();
        config.sandbox.forward_ssh_agent = true;
        let mut host = fixture.host();
        host.insert(
            OsString::from("SSH_AUTH_SOCK"),
            OsString::from("relative/agent.sock"),
        );

        let error = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap_err();

        assert!(error.to_string().contains("absolute"), "{error}");
    }

    #[test]
    fn ssh_forwarding_rejects_a_missing_socket() {
        let fixture = Fixture::new();
        let mut config = fixture.config.clone();
        config.sandbox.forward_ssh_agent = true;
        let missing = fixture._tmp.path().join("gone.sock");
        let mut host = fixture.host();
        host.insert(
            OsString::from("SSH_AUTH_SOCK"),
            missing.as_os_str().to_os_string(),
        );

        let error = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap_err();

        let message = error.to_string();
        assert!(message.contains("does not exist"), "{message}");
    }

    #[test]
    fn ssh_forwarding_rejects_a_non_socket_file() {
        let fixture = Fixture::new();
        let plain = fixture._tmp.path().join("plain.txt");
        fs::write(&plain, b"not an agent").unwrap();
        let mut config = fixture.config.clone();
        config.sandbox.forward_ssh_agent = true;
        let mut host = fixture.host();
        host.insert(
            OsString::from("SSH_AUTH_SOCK"),
            plain.as_os_str().to_os_string(),
        );

        let error = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap_err();

        assert!(error.to_string().contains("not a Unix socket"), "{error}");
    }

    #[test]
    fn ssh_forwarding_prevents_an_allowlisted_host_sock_from_leaking() {
        let fixture = Fixture::new();
        let host_sock = fixture._tmp.path().join("agent.sock");
        let listener = unix_listener_at(&host_sock);

        let mut config = fixture.config.clone();
        config.sandbox.forward_ssh_agent = true;
        config
            .sandbox
            .env_allowlist
            .push("SSH_AUTH_SOCK".to_string());
        let mut host = fixture.host();
        host.insert(
            OsString::from("SSH_AUTH_SOCK"),
            host_sock.as_os_str().to_os_string(),
        );

        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap();
        let argv = sandbox.argv("true");

        assert_eq!(
            env_value(&argv, "SSH_AUTH_SOCK"),
            Some(SANDBOX_SSH_AGENT),
            "the allowlisted host path must not override the forwarded fixed path"
        );
        // The host socket path may appear only as the ro-bind source, never
        // as a value; exactly one occurrence in the whole argv.
        let host_str = host_sock.to_string_lossy().into_owned();
        assert_eq!(
            argv.iter().filter(|arg| *arg == &host_str).count(),
            1,
            "host socket path leaked into an env value: {argv:?}"
        );
        drop(listener);
    }

    #[test]
    fn ssh_forwarding_off_by_default_adds_no_mount_and_no_ssh_auth_sock() {
        let fixture = Fixture::new();
        let sandbox = fixture.sandbox(Posture::Bubblewrap);
        let argv = sandbox.argv("true");

        assert_eq!(env_value(&argv, "SSH_AUTH_SOCK"), None);
        assert!(
            !argv.iter().any(|arg| arg == SANDBOX_SSH_AGENT),
            "default-off run still mentions the ssh agent path: {argv:?}"
        );
        assert!(
            !argv.iter().any(|arg| arg.contains("ssh_agent")),
            "default-off run still mentions a ssh agent mount: {argv:?}"
        );
    }

    #[test]
    fn ssh_forwarding_opt_in_binds_the_host_socket_at_the_fixed_path() {
        let fixture = Fixture::new();
        let host_sock = fixture._tmp.path().join("agent.sock");
        let listener = unix_listener_at(&host_sock);

        let mut config = fixture.config.clone();
        config.sandbox.forward_ssh_agent = true;
        let mut host = fixture.host();
        host.insert(
            OsString::from("SSH_AUTH_SOCK"),
            host_sock.as_os_str().to_os_string(),
        );

        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap();
        let argv = sandbox.argv("true");

        // The fixed sandbox path, independent of where the host socket lives.
        assert_eq!(
            env_value(&argv, "SSH_AUTH_SOCK"),
            Some(SANDBOX_SSH_AGENT),
            "{argv:?}"
        );
        assert!(
            window_contains(
                &argv,
                &["--ro-bind", &host_sock.to_string_lossy(), SANDBOX_SSH_AGENT]
            ),
            "host socket is not ro-bound at the fixed path: {argv:?}"
        );
        // The host socket path must not itself appear as an env value.
        assert_eq!(
            env_value(&argv, "SSH_AUTH_SOCK").unwrap(),
            SANDBOX_SSH_AGENT
        );
        drop(listener);
    }

    #[test]
    fn ssh_agent_socket_selects_an_explicit_agent_socket() {
        let fixture = Fixture::new();
        let explicit = fixture.workspace.join("d.sock");
        let listener = unix_listener_at(&explicit);
        // No SSH_AUTH_SOCK on the host: the explicit socket alone opts in.
        let mut config = fixture.config.clone();
        config.sandbox.ssh_agent_socket = Some(explicit.clone());

        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap();
        assert!(sandbox.forwards_ssh_agent());
        let argv = sandbox.argv("true");

        assert_eq!(
            env_value(&argv, "SSH_AUTH_SOCK"),
            Some(SANDBOX_SSH_AGENT),
            "{argv:?}"
        );
        assert!(
            window_contains(
                &argv,
                &["--ro-bind", &explicit.to_string_lossy(), SANDBOX_SSH_AGENT]
            ),
            "explicit socket is not ro-bound at the fixed path: {argv:?}"
        );
        drop(listener);
    }

    #[test]
    fn ssh_agent_socket_rejects_a_missing_path_naming_the_setting() {
        let fixture = Fixture::new();
        let missing = fixture.workspace.join("gone.sock");
        let mut config = fixture.config.clone();
        config.sandbox.ssh_agent_socket = Some(missing);

        let error = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap_err();

        let message = error.to_string();
        assert!(
            message.contains("sandbox.ssh_agent_socket"),
            "error must name the setting: {message}"
        );
        assert!(
            message.contains("does not exist"),
            "error must explain the problem: {message}"
        );
    }

    #[test]
    fn ssh_agent_socket_rejects_a_non_socket_path_naming_the_setting() {
        let fixture = Fixture::new();
        let plain = fixture.workspace.join("plain.txt");
        fs::write(&plain, b"not an agent").unwrap();
        let mut config = fixture.config.clone();
        config.sandbox.ssh_agent_socket = Some(plain);

        let error = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap_err();

        let message = error.to_string();
        assert!(
            message.contains("sandbox.ssh_agent_socket"),
            "error must name the setting: {message}"
        );
        assert!(
            message.contains("not a Unix socket"),
            "error must explain the problem: {message}"
        );
    }

    #[test]
    fn ssh_agent_socket_rejects_a_relative_path_naming_the_setting() {
        let fixture = Fixture::new();
        let mut config = fixture.config.clone();
        config.sandbox.ssh_agent_socket = Some(PathBuf::from("relative/agent.sock"));

        let error = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap_err();

        let message = error.to_string();
        assert!(
            message.contains("sandbox.ssh_agent_socket"),
            "error must name the setting: {message}"
        );
        assert!(
            message.contains("absolute"),
            "error must explain the problem: {message}"
        );
    }

    #[test]
    fn ssh_agent_socket_takes_precedence_over_the_host_env() {
        let fixture = Fixture::new();
        let explicit = fixture.workspace.join("e.sock");
        let listener = unix_listener_at(&explicit);
        // A perfectly healthy host agent exists — it must lose to the explicit
        // socket without being consulted.
        let host_sock = fixture._tmp.path().join("agent.sock");
        let host_listener = unix_listener_at(&host_sock);

        let mut config = fixture.config.clone();
        config.sandbox.ssh_agent_socket = Some(explicit.clone());
        let mut host = fixture.host();
        host.insert(
            OsString::from("SSH_AUTH_SOCK"),
            host_sock.as_os_str().to_os_string(),
        );

        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap();
        let argv = sandbox.argv("true");

        assert_eq!(
            env_value(&argv, "SSH_AUTH_SOCK"),
            Some(SANDBOX_SSH_AGENT),
            "{argv:?}"
        );
        assert!(
            window_contains(
                &argv,
                &["--ro-bind", &explicit.to_string_lossy(), SANDBOX_SSH_AGENT]
            ),
            "the explicit socket must be the bound source: {argv:?}"
        );
        // The host agent path is never the mount source and never leaks.
        assert!(
            !argv.iter().any(|arg| *arg == *host_sock.to_string_lossy()),
            "the host SSH_AUTH_SOCK path leaked into argv: {argv:?}"
        );
        drop(listener);
        drop(host_listener);
    }

    #[tokio::test]
    async fn keyring_forwarding_off_by_default_adds_no_mount_env_or_proxy() {
        let fixture = Fixture::new();
        let sandbox = fixture.sandbox(Posture::Bubblewrap);
        let argv = sandbox.argv("true");

        assert!(!sandbox.forwards_keyring());
        assert_eq!(env_value(&argv, "DBUS_SESSION_BUS_ADDRESS"), None);
        assert!(
            !argv.iter().any(|arg| arg == SANDBOX_KEYRING),
            "default-off run still mentions the keyring path: {argv:?}"
        );
        assert!(
            !argv
                .iter()
                .any(|arg| arg.contains("dbus") || arg.contains("keyring")),
            "default-off run still mentions a keyring proxy: {argv:?}"
        );
        let entries: Vec<_> = fs::read_dir(&fixture.session_tmp)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        // The SSH config shadow is the one intentional default-on session
        // artifact; no forwarding feature may leave anything else behind.
        assert!(
            entries.iter().all(|name| name == SHADOW_ETC_SSH_DIR),
            "default-off created session files: {entries:?}"
        );
    }

    #[tokio::test]
    async fn keyring_forwarding_opt_in_binds_the_proxy_at_the_fixed_path_and_forces_env() {
        let fixture = Fixture::new();
        let host_bus = fixture._tmp.path().join("session-bus");
        let _host_listener = unix_listener_at(&host_bus);
        let mut config = fixture.config.clone();
        config.sandbox.forward_keyring = true;
        let mut host = fixture.host();
        host.insert(
            OsString::from("DBUS_SESSION_BUS_ADDRESS"),
            OsString::from(format!("unix:path={}", host_bus.display())),
        );

        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap();
        assert!(sandbox.forwards_keyring());
        let argv = sandbox.argv("true");

        assert_eq!(
            env_value(&argv, "DBUS_SESSION_BUS_ADDRESS"),
            Some(format!("unix:path={SANDBOX_KEYRING}").as_str()),
            "{argv:?}"
        );
        let mount_index = argv
            .windows(3)
            .position(|window| {
                window[0] == "--ro-bind"
                    && window[2] == SANDBOX_KEYRING
                    && Path::new(&window[1]).starts_with(&fixture.session_tmp)
            })
            .unwrap_or_else(|| panic!("missing fixed keyring proxy mount: {argv:?}"));
        let remount_index = argv
            .windows(2)
            .position(|window| window == ["--remount-ro", "/run"])
            .expect("remount-ro /run");
        assert!(
            mount_index < remount_index,
            "keyring mount must precede --remount-ro /run: {argv:?}"
        );
        let proxy_socket = PathBuf::from(&argv[mount_index + 1]);
        assert!(
            proxy_socket.exists(),
            "proxy socket not created: {proxy_socket:?}"
        );

        drop(sandbox);
        assert!(
            !proxy_socket.exists(),
            "proxy socket survived its last sandbox holder: {proxy_socket:?}"
        );
    }

    #[tokio::test]
    async fn explicit_keyring_bus_address_wins_and_never_falls_back_to_host_env() {
        let fixture = Fixture::new();
        let explicit_bus = fixture._tmp.path().join("explicit-bus");
        let _explicit_listener = unix_listener_at(&explicit_bus);
        let host_bus = fixture._tmp.path().join("host-bus");
        let _host_listener = unix_listener_at(&host_bus);
        // The host env points at a different live bus: it must be ignored.
        let mut config = fixture.config.clone();
        config.sandbox.forward_keyring = true;
        config.sandbox.keyring_bus_address = Some(format!("unix:path={}", explicit_bus.display()));
        let mut host = fixture.host();
        host.insert(
            OsString::from("DBUS_SESSION_BUS_ADDRESS"),
            OsString::from(format!("unix:path={}", host_bus.display())),
        );

        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap();
        let argv = sandbox.argv("true");
        assert!(sandbox.forwards_keyring());
        assert_eq!(
            env_value(&argv, "DBUS_SESSION_BUS_ADDRESS"),
            Some(format!("unix:path={SANDBOX_KEYRING}").as_str())
        );
        let host_path = host_bus.to_string_lossy().into_owned();
        assert!(
            !argv.contains(&host_path),
            "host bus path leaked despite explicit override: {argv:?}"
        );

        // An unusable explicit address errors naming the setting and does not
        // silently use the healthy host bus.
        config.sandbox.keyring_bus_address = Some("tcp:host=127.0.0.1,port=1234".to_string());
        let error = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("sandbox.keyring_bus_address"),
            "error must name the override setting: {message}"
        );
        assert!(
            message.to_ascii_lowercase().contains("unsupported"),
            "error should explain the unsupported address: {message}"
        );
    }

    #[test]
    fn keyring_forwarding_without_a_usable_host_bus_fails_actionably() {
        let fixture = Fixture::new();
        let mut config = fixture.config.clone();
        config.sandbox.forward_keyring = true;
        let error = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("sandbox.forward_keyring"), "{message}");
        assert!(message.contains("DBUS_SESSION_BUS_ADDRESS"), "{message}");
        assert!(message.contains("sandbox.keyring_bus_address"), "{message}");

        let plain = fixture._tmp.path().join("plain.txt");
        fs::write(&plain, b"not a socket").unwrap();
        let missing = fixture._tmp.path().join("missing-bus");
        for (address, needle) in [
            ("tcp:host=127.0.0.1,port=1234".to_string(), "unsupported"),
            ("unix:abstract=/tmp/bus".to_string(), "abstract"),
            ("unix:path=%ZZ".to_string(), "percent"),
            (format!("unix:path={}", missing.display()), "does not exist"),
            (
                format!("unix:path={}", plain.display()),
                "not a Unix socket",
            ),
        ] {
            let mut host = fixture.host();
            host.insert(
                OsString::from("DBUS_SESSION_BUS_ADDRESS"),
                OsString::from(address),
            );
            let error = Sandbox::build(
                &config,
                &fixture.workspace,
                &fixture.session_tmp,
                Posture::Bubblewrap,
                &fixture.brokk_exe,
                &host,
            )
            .unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains("sandbox.forward_keyring"),
                "error must name the config key: {message}"
            );
            assert!(
                message.contains(needle),
                "error should mention {needle:?}: {message}"
            );
        }
    }

    #[test]
    fn keyring_forwarding_toggle_off_ignores_explicit_bus_address() {
        let fixture = Fixture::new();
        let explicit_bus = fixture._tmp.path().join("explicit-bus");
        let _explicit_listener = unix_listener_at(&explicit_bus);
        let mut config = fixture.config.clone();
        config.sandbox.keyring_bus_address = Some(format!("unix:path={}", explicit_bus.display()));

        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap();
        let argv = sandbox.argv("true");

        assert!(!sandbox.forwards_keyring());
        assert_eq!(env_value(&argv, "DBUS_SESSION_BUS_ADDRESS"), None);
        assert!(!argv.iter().any(|arg| arg == SANDBOX_KEYRING));
        // The SSH config shadow is the one default-on session artifact.
        assert!(fs::read_dir(&fixture.session_tmp)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .all(|name| name == SHADOW_ETC_SSH_DIR));

        // Even an invalid explicit address is inert while the toggle is off.
        let mut config = fixture.config.clone();
        config.sandbox.keyring_bus_address = Some("not even an address".to_string());
        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap();
        assert!(!sandbox.forwards_keyring());
    }

    #[test]
    fn keyring_forwarding_rejects_a_stale_bus_socket_naming_the_config_key() {
        let fixture = Fixture::new();
        let stale = fixture._tmp.path().join("stale-bus");
        {
            let listener = unix_listener_at(&stale);
            drop(listener);
        }
        assert!(
            stale.exists(),
            "stale socket file should remain after listener drop"
        );
        let stale_path = stale.to_string_lossy().into_owned();
        let stale_address = format!("unix:path={stale_path}");

        let mut config = fixture.config.clone();
        config.sandbox.forward_keyring = true;
        config.sandbox.keyring_bus_address = Some(stale_address.clone());
        let error = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("sandbox.keyring_bus_address"),
            "stale override error must name the setting: {message}"
        );
        assert!(
            message.to_ascii_lowercase().contains("not reachable")
                || message.to_ascii_lowercase().contains("connection"),
            "stale override error should explain unreachability: {message}"
        );
        assert!(
            !message.contains(&stale_address),
            "stale override error must not leak the raw address: {message}"
        );

        let mut config = fixture.config.clone();
        config.sandbox.forward_keyring = true;
        let mut host = fixture.host();
        host.insert(
            OsString::from("DBUS_SESSION_BUS_ADDRESS"),
            OsString::from(stale_address.clone()),
        );
        let error = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("sandbox.forward_keyring"),
            "stale host bus error must name the config key: {message}"
        );
        assert!(
            !message.contains(&stale_address),
            "stale host bus error must not leak the raw address: {message}"
        );
    }

    #[test]
    fn keyring_bus_address_rejects_a_non_socket_naming_the_setting() {
        let fixture = Fixture::new();
        let plain = fixture._tmp.path().join("plain-bus");
        fs::write(&plain, b"not a socket").unwrap();
        let mut config = fixture.config.clone();
        config.sandbox.forward_keyring = true;
        config.sandbox.keyring_bus_address = Some(format!("unix:path={}", plain.display()));

        let error = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap_err();

        let message = error.to_string();
        assert!(message.contains("sandbox.keyring_bus_address"), "{message}");
        assert!(message.contains("not a Unix socket"), "{message}");
    }

    #[tokio::test]
    async fn keyring_forwarding_prevents_an_allowlisted_host_bus_from_leaking() {
        let fixture = Fixture::new();
        let host_bus = fixture._tmp.path().join("session-bus");
        let _host_listener = unix_listener_at(&host_bus);
        let mut config = fixture.config.clone();
        config.sandbox.forward_keyring = true;
        config
            .sandbox
            .env_allowlist
            .push("DBUS_SESSION_BUS_ADDRESS".to_string());
        let mut host = fixture.host();
        host.insert(
            OsString::from("DBUS_SESSION_BUS_ADDRESS"),
            OsString::from(format!("unix:path={}", host_bus.display())),
        );

        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap();
        let argv = sandbox.argv("true");

        assert_eq!(
            env_value(&argv, "DBUS_SESSION_BUS_ADDRESS"),
            Some(format!("unix:path={SANDBOX_KEYRING}").as_str()),
            "the allowlisted host bus must not override the forced proxy path"
        );
        let host_path = host_bus.to_string_lossy().into_owned();
        assert!(
            !argv.contains(&host_path),
            "host bus path leaked into argv: {argv:?}"
        );
    }

    #[test]
    fn keyring_forwarding_off_still_honors_allowlist_unchanged() {
        let fixture = Fixture::new();
        let host_bus = fixture._tmp.path().join("session-bus");
        let _host_listener = unix_listener_at(&host_bus);
        let mut config = fixture.config.clone();
        config
            .sandbox
            .env_allowlist
            .push("DBUS_SESSION_BUS_ADDRESS".to_string());
        let mut host = fixture.host();
        let host_address = format!("unix:path={}", host_bus.display());
        host.insert(
            OsString::from("DBUS_SESSION_BUS_ADDRESS"),
            OsString::from(&host_address),
        );

        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap();
        let argv = sandbox.argv("true");

        assert!(!sandbox.forwards_keyring());
        assert_eq!(
            env_value(&argv, "DBUS_SESSION_BUS_ADDRESS"),
            Some(host_address.as_str()),
            "off forwarding must leave allowlist behavior unchanged"
        );
        assert!(!argv.iter().any(|arg| arg == SANDBOX_KEYRING));
    }

    #[tokio::test]
    async fn socket_override_retains_keyring_proxy_and_mount() {
        let fixture = Fixture::new();
        let host_bus = fixture._tmp.path().join("session-bus");
        let _host_listener = unix_listener_at(&host_bus);
        let mut config = fixture.config.clone();
        config.sandbox.forward_keyring = true;
        let mut host = fixture.host();
        host.insert(
            OsString::from("DBUS_SESSION_BUS_ADDRESS"),
            OsString::from(format!("unix:path={}", host_bus.display())),
        );
        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap();
        let proxy_socket = sandbox
            .argv("true")
            .windows(3)
            .find(|window| {
                window[0] == "--ro-bind"
                    && window[2] == SANDBOX_KEYRING
                    && Path::new(&window[1]).starts_with(&fixture.session_tmp)
            })
            .map(|window| PathBuf::from(&window[1]))
            .expect("keyring proxy mount");

        let overridden = sandbox
            .with_socket_override(&fixture.session_tmp.join("sub.sock"))
            .unwrap();
        let argv = overridden.argv("true");
        assert!(overridden.forwards_keyring());
        assert_eq!(
            env_value(&argv, "DBUS_SESSION_BUS_ADDRESS"),
            Some(format!("unix:path={SANDBOX_KEYRING}").as_str())
        );
        assert!(window_contains(
            &argv,
            &[
                "--ro-bind",
                proxy_socket.to_string_lossy().as_ref(),
                SANDBOX_KEYRING,
            ]
        ));

        drop(sandbox);
        assert!(
            proxy_socket.exists(),
            "override must keep the proxy alive after the original drops"
        );
        drop(overridden);
        assert!(
            !proxy_socket.exists(),
            "last holder drop must remove socket"
        );
    }

    #[test]
    fn unsafe_posture_ignores_keyring_forwarding() {
        let fixture = Fixture::new();
        let mut config = fixture.config.clone();
        config.sandbox.forward_keyring = true;
        config.sandbox.keyring_bus_address = Some("not even an address".to_string());
        let sandbox = Sandbox::build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            Posture::Unsafe,
            &fixture.brokk_exe,
            &fixture.host(),
        )
        .unwrap();

        assert!(!sandbox.forwards_keyring());
        let argv = sandbox.argv("true");
        assert!(!argv.iter().any(|arg| arg == SANDBOX_KEYRING));
    }

    fn userns_unavailable(stderr: &str) -> bool {
        let stderr = stderr.to_ascii_lowercase();
        stderr.contains("namespace")
            || stderr.contains("permission denied")
            || stderr.contains("operation not permitted")
    }

    #[tokio::test]
    async fn real_bwrap_confines_writes_and_allows_stdout() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let session_tmp = tmp.path().join("session");
        let extras = tmp.path().join("extras");
        let outside = tmp.path().join("outside.txt");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&session_tmp).unwrap();

        let config = Config {
            sandbox: SandboxConfig {
                extra_writable_paths: vec![extras.clone()],
                env_allowlist: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        };
        let brokk_exe = std::env::current_exe().unwrap();
        let sandbox = Sandbox::with_brokk_exe(
            &config,
            &workspace,
            &session_tmp,
            Posture::Bubblewrap,
            &brokk_exe,
        )
        .unwrap();

        let outside_quoted = outside.to_string_lossy().replace('\'', "'\\''");
        let extras_quoted = extras.to_string_lossy().replace('\'', "'\\''");
        let script = format!(
            "echo stdout-works\n\
             test -x '{SANDBOX_BROKK_EXE}' && command -v brokk && echo brokk-reachable\n\
             echo inside > inside.txt\n\
             echo extra > '{extras_quoted}/extra.txt'\n\
             if echo nope > '{outside_quoted}' 2>/dev/null; then\n\
               echo outside-write-allowed; exit 7;\n\
             else\n\
               echo outside-write-denied;\n\
             fi\n\
             if echo nope > /run/brokk/evil 2>/dev/null; then\n\
               echo run-write-allowed; exit 8;\n\
             else\n\
               echo run-write-denied;\n\
             fi"
        );

        let output = match tokio::time::timeout(
            std::time::Duration::from_secs(30),
            sandbox.command(&script).output(),
        )
        .await
        {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => panic!("failed to spawn bwrap: {error}"),
            Err(_) => panic!("bwrap smoke test timed out"),
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() && userns_unavailable(&stderr) {
            eprintln!(
                "skipping real bwrap smoke test: user namespaces unavailable on this host: {stderr}"
            );
            return;
        }

        assert!(
            output.status.success(),
            "bwrap smoke failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
            output.status
        );
        assert!(stdout.contains("stdout-works"), "stdout missing: {stdout}");
        assert!(
            stdout.contains("brokk-reachable"),
            "brokk executable not reachable: {stdout}"
        );
        assert!(
            stdout.contains("outside-write-denied"),
            "outside write was not denied: {stdout}"
        );
        assert!(
            stdout.contains("run-write-denied"),
            "the /run brokk tmpfs was writable: {stdout}"
        );
        assert!(workspace.join("inside.txt").is_file());
        assert!(extras.join("extra.txt").is_file());
        assert!(!outside.exists(), "outside path was writable: {outside:?}");
    }

    #[tokio::test]
    async fn real_bwrap_forwarded_ssh_agent_socket_accepts_a_connection() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let session_tmp = tmp.path().join("session");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&session_tmp).unwrap();

        let host_sock = tmp.path().join("agent.sock");
        let listener = unix_listener_at(&host_sock);
        // Tiny listener: the first accepted connection proves the forwarded
        // socket really reaches the host agent. Accepts once, then exits.
        let accepted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accept_flag = accepted.clone();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1];
                let _ = std::io::Read::read(&mut stream, &mut buf);
                accept_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });

        let mut host = HashMap::new();
        host.insert(OsString::from("PATH"), OsString::from("/usr/bin:/bin"));
        host.insert(
            OsString::from("SSH_AUTH_SOCK"),
            host_sock.as_os_str().to_os_string(),
        );

        let config = Config {
            sandbox: SandboxConfig {
                forward_ssh_agent: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let brokk_exe = std::env::current_exe().unwrap();
        let sandbox = Sandbox::build(
            &config,
            &workspace,
            &session_tmp,
            Posture::Bubblewrap,
            &brokk_exe,
            &host,
        )
        .unwrap();
        assert!(sandbox.forwards_ssh_agent());

        // Inside the sandbox: open SSH_AUTH_SOCK (fixed path), verify it is
        // the in-sandbox path, then connect through it to the host listener.
        let script = format!(
            "test \"$SSH_AUTH_SOCK\" = '{SANDBOX_SSH_AGENT}' && echo fixed-path;\n\
             python3 -c \"import socket, os; s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.connect(os.environ['SSH_AUTH_SOCK']); s.sendall(b'x'); s.close(); print('connected')\"\n"
        );

        let output = match tokio::time::timeout(
            std::time::Duration::from_secs(30),
            sandbox.command(&script).output(),
        )
        .await
        {
            Ok(output) => output.unwrap_or_else(|error| panic!("failed to spawn bwrap: {error}")),
            Err(_) => panic!("bwrap ssh-forward smoke test timed out"),
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() && userns_unavailable(&stderr) {
            eprintln!("skipping real bwrap ssh test: user namespaces unavailable: {stderr}");
            return;
        }

        assert!(
            output.status.success(),
            "ssh forward smoke failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
            output.status
        );
        assert!(stdout.contains("fixed-path"), "{stdout}");
        assert!(
            stdout.contains("fixed-path") && stdout.contains("connected"),
            "sandboxed connect did not run: {stdout}"
        );
        assert!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            "the host listener never accepted the forwarded connection"
        );
    }
}
