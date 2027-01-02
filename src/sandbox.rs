//! Bubblewrap sandbox argv, writable-path set, and boot check.
//!
//! Contract: `docs/architecture.md` — sandbox, SSH agent forwarding, SSH
//! config shadow, and keyring forwarding sections.
//!
//! [`WritablePaths`] is the single source of truth for writable roots: the
//! same paths feed the bwrap argv and [`Sandbox::describe_paths`], so the
//! model-facing description cannot drift from enforcement. The session's
//! [`SessionLayout`] supplies the private root that is masked, the read-only
//! artifact roots exposed at their documented paths, and the control socket
//! exposed on a non-writable parent.
//!
//! Private SSH key material is hidden from the sandbox by a tmpfs over
//! `$HOME/.ssh` with the non-secret regular files re-bound over it, because a
//! readable key is exfiltratable while an agent is only a signing oracle.
//! Symlinked and other non-regular `~/.ssh` entries are skipped, never copied
//! through.
//!
//! Resource limits (`ResourceLimits`) are part of the confinement contract:
//! process count, per-file size, core dumps, and the session scratch ceiling
//! are applied by `bash.rs` alongside process-group setup, with the scratch
//! ceiling enforced host-side across the shared `/tmp` backing directory.
//!
//! Writable binds normally shadow a host path with itself; `/tmp` is the one
//! whose source is elsewhere, the parent session's scratch dir, so short
//! hardcoded paths and a shared scratch tree work regardless of where the
//! session dir lives on the host. The shared `/tmp` mount lets agents hand
//! files to each other, while each agent's temp variables point at its own
//! `/tmp/<session-dir-basename>` subdirectory; that separation is a convention,
//! not isolation, because agents can still reach sibling paths under `/tmp`.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::process::Command;

use crate::config::{Config, SandboxConfig};
use crate::dbus_proxy::{validate_host_bus_address, DbusProxy, DbusProxyHandle};
use crate::error::{Error, Result};
use crate::git_hooks::GitHookWarning;
use crate::session::SessionLayout;

pub const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Hard cap for a model-supplied per-call timeout, in seconds (24 hours).
pub const MAX_TIMEOUT_SECS: u64 = 86_400;

/// Maximum number of processes (more precisely, tasks) a sandboxed command's
/// user may have. Set via `RLIMIT_NPROC` in the child before exec.
pub const DEFAULT_MAX_PROCESSES: u64 = 4_096;

/// Maximum size of any single file a sandboxed command may write, in bytes.
/// Set via `RLIMIT_FSIZE` in the child before exec.
pub const DEFAULT_MAX_FILE_SIZE_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum total size of the session scratch directory (the host backing for
/// the sandbox's shared `/tmp`), in bytes. Enforced by the host while commands
/// run because the fillable resource is the directory, not one process.
pub const DEFAULT_SCRATCH_LIMIT_BYTES: u64 = 512 * 1024 * 1024;

/// One `setrlimit` call applied to a sandboxed child before exec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceLimit {
    pub resource: libc::__rlimit_resource_t,
    pub soft: u64,
    pub hard: u64,
}

/// Per-command and session-scratch ceilings applied to sandboxed commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceLimits {
    pub max_processes: u64,
    pub max_file_size_bytes: u64,
    pub scratch_bytes: u64,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_processes: DEFAULT_MAX_PROCESSES,
            max_file_size_bytes: DEFAULT_MAX_FILE_SIZE_BYTES,
            scratch_bytes: DEFAULT_SCRATCH_LIMIT_BYTES,
        }
    }
}

impl ResourceLimits {
    /// The child `setrlimit` calls, with hard equal to soft so the child cannot
    /// raise a limit back up after exec.
    pub fn child_limits(&self) -> Vec<ResourceLimit> {
        vec![
            ResourceLimit {
                resource: libc::RLIMIT_NPROC,
                soft: self.max_processes,
                hard: self.max_processes,
            },
            ResourceLimit {
                resource: libc::RLIMIT_FSIZE,
                soft: self.max_file_size_bytes,
                hard: self.max_file_size_bytes,
            },
            ResourceLimit {
                resource: libc::RLIMIT_CORE,
                soft: 0,
                hard: 0,
            },
        ]
    }
}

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

/// Short in-sandbox scratch directory, bound writable onto a host directory.
///
/// Tools that hardcode `/tmp` are the point: the long UUID-named session path
/// breaks tools with `sun_path` and path-length limits, so `/tmp` is the shared
/// mount. The temp environment variables point at the per-agent
/// `/tmp/<session-dir-basename>` subdirectory instead.
pub const SANDBOX_TMP: &str = "/tmp";

/// In-sandbox directory holding the shadow copy of the host `/etc/ssh`.
///
/// Inside the user namespace, host-root-owned files appear owned by nobody,
/// and OpenSSH refuses config files it does not own -- every ssh invocation
/// fails. A user-owned copy of the host configs, materialized under the
/// session directory at sandbox construction and bound read-only here, is the
/// accepted trade: the copy is a construction-time snapshot (drift during a
/// session is ignored), and the non-secret files under `~/.ssh` are shadowed
/// the same way, so `config`, `known_hosts`, and public keys still apply.
pub const SANDBOX_SSH_CONFIG_DIR: &str = "/etc/ssh";

/// Host directory the SSH config shadow is copied from.
pub const HOST_ETC_SSH_DIR: &str = "/etc/ssh";

/// The read-only host root every sandbox bind shadows.
const ROOT: &str = "/";

/// Host home directory, the path whose `.ssh` the sandbox covers.
fn host_home(host: &HashMap<OsString, OsString>) -> Option<PathBuf> {
    let value = host.get(OsStr::new("HOME"))?;
    // A NUL byte has no argv encoding and would reach `--tmpfs` truncated.
    if value.as_encoded_bytes().contains(&0) {
        return None;
    }
    Some(PathBuf::from(value))
}

/// In-sandbox directory holding every forwarded endpoint; created before the
/// read-only remount so the sockets land on Brokk's own tmpfs.
const RUN_BROKK_DIR: &str = "/run/brokk";

/// Basename of the shadow copy under the session directory.
pub const SHADOW_ETC_SSH_DIR: &str = "shadow-etc-ssh";

/// Basename of the shadow copy of the user's non-secret `~/.ssh` files.
pub const SHADOW_SSH_DIR: &str = "shadow-ssh";

/// Host-relative name of the directory the sandbox covers with a tmpfs.
pub const HOST_SSH_DIR: &str = ".ssh";

/// In-sandbox path of the covered SSH directory: `$HOME` from the host
/// environment, which the sandbox receives unchanged. `{home}` is replaced
/// with that home path.
const SANDBOX_SSH_DIR_TEMPLATE: &str = "{home}/.ssh";

/// Model-facing note carried while SSH key hiding is active: the prompt must
/// not promise key material it cannot see.
const SANDBOX_SSH_KEYS_NOTE: &str = "- SSH: private keys are not visible in this sandbox; \
authentication uses the forwarded SSH agent (SSH_AUTH_SOCK) when forwarding is enabled";

/// Host tools the sandbox provides and `boot_check` verifies; these are
/// what the system prompt is allowed to promise.
pub const REQUIRED_HOST_TOOLS: &[&str] = &[
    "bwrap", "bash", "rg", "curl", "lynx", "patch", "python3", "git", "jq", "yq", "xdg-open",
];

/// Environment variables always exposed to sandboxed commands, when set on the
/// host. The set is fixed; `env_allowlist` only adds to it.
const BASE_ENV: &[&str] = &["PATH", "HOME", "USER", "LANG", "BROKK_SOCK"];

/// Session-temp variables forced to the per-agent in-sandbox temp directory.
const TEMP_ENV: &[&str] = &["TMPDIR", "TEMP", "TMP"];

/// In-sandbox root for the XDG state directories redirected into `/tmp`.
///
/// Tools following the XDG base-directory spec write under `$HOME/.local/*`
/// and `$HOME/.cache`; the read-only home makes those writes fail. Redirecting
/// the variables into the session scratch keeps the writes inside the existing
/// writable `/tmp` without widening the host write scope.
pub const SANDBOX_XDG_ROOT: &str = "/tmp/.brokk/xdg";

/// Host path under [`SANDBOX_XDG_ROOT`] for the same subdirectory.
const HOST_XDG_ROOT: &str = ".brokk/xdg";

/// XDG state variables redirected to scratch when their host target is not
/// explicitly writable: `(variable, scratch subdir, default relative to $HOME)`.
const XDG_ENV: &[(&str, &str, &str)] = &[
    ("XDG_DATA_HOME", "data", ".local/share"),
    ("XDG_CACHE_HOME", "cache", ".cache"),
    ("XDG_STATE_HOME", "state", ".local/state"),
];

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

/// Why requested SSH key hiding could not be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshKeyHidingWarning {
    /// A configured writable path covers `~/.ssh` or lies inside it, so the
    /// writable bind would shadow the tmpfs or land over it and hand the
    /// private keys back.
    WritablePath(PathBuf),
    /// The host `HOME` is missing, relative, or otherwise unusable, so no
    /// `~/.ssh` directory could be named for a tmpfs.
    UnusableHome,
}

impl std::fmt::Display for SshKeyHidingWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WritablePath(path) => write!(
                f,
                "SSH key hiding bypassed: writable path {} covers or lies inside ~/.ssh; private keys are exposed to the sandbox",
                path.display()
            ),
            Self::UnusableHome => f.write_str(
                "SSH key hiding bypassed: host HOME is unusable; private keys are exposed to the sandbox",
            ),
        }
    }
}

/// The one writable-path set: workspace, configured extras, and the host
/// directory behind the sandbox's `/tmp`. Both bwrap argv and the model-facing
/// description derive from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WritablePaths {
    /// Folder Brokk was launched from; every `bash` call uses it as cwd.
    pub workspace: PathBuf,
    /// Extra paths the user configured as writable.
    pub extras: Vec<PathBuf>,
    /// Host directory bound writable at [`SANDBOX_TMP`], shared across agents.
    pub scratch: PathBuf,
}

impl WritablePaths {
    /// Every writable path: workspace first, then extras, then the shared
    /// scratch root.
    pub fn all(&self) -> Vec<&Path> {
        let mut paths = vec![self.workspace.as_path()];
        paths.extend(self.extras.iter().map(PathBuf::as_path));
        paths.push(self.scratch.as_path());
        paths
    }

    /// The writable bind list: workspace and extras shadowed with themselves,
    /// plus the [`SANDBOX_TMP`] bind. For ordinary paths `/tmp` stays last,
    /// preserving the pre-containment mount order.
    ///
    /// A configured writable path under `/tmp` needs the `/tmp` bind emitted
    /// before it so the scratch mount does not hide it. A configured path that
    /// already *is* `/tmp` keeps its own bind, so the scratch dir never shadows
    /// a directory the user asked for, and the target is never bound twice.
    pub fn writable_mounts(&self) -> Vec<Mount> {
        let paths: Vec<&Path> = std::iter::once(self.workspace.as_path())
            .chain(self.extras.iter().map(PathBuf::as_path))
            .collect();
        let explicit_tmp = paths
            .iter()
            .copied()
            .find(|path| *path == Path::new(SANDBOX_TMP));
        let tmp_mount = || {
            explicit_tmp.map_or_else(
                || Mount {
                    source: self.scratch.clone(),
                    target: PathBuf::from(SANDBOX_TMP),
                    read_only: false,
                },
                |path| Mount {
                    source: path.to_path_buf(),
                    target: path.to_path_buf(),
                    read_only: false,
                },
            )
        };
        let needs_tmp_first = paths
            .iter()
            .any(|path| *path != Path::new(SANDBOX_TMP) && path.starts_with(SANDBOX_TMP));
        let mut mounts = Vec::new();
        let mut tmp_emitted = false;
        if needs_tmp_first {
            mounts.push(tmp_mount());
            tmp_emitted = true;
        }
        for path in paths {
            if path == Path::new(SANDBOX_TMP) {
                if !tmp_emitted {
                    mounts.push(tmp_mount());
                    tmp_emitted = true;
                }
                continue;
            }
            mounts.push(Mount {
                source: path.to_path_buf(),
                target: path.to_path_buf(),
                read_only: false,
            });
        }
        if !tmp_emitted {
            mounts.push(tmp_mount());
        }
        mounts
    }

    /// Human- and model-readable description of the non-workspace writable
    /// paths (the prompt header names the workspace, and `/tmp` is listed by
    /// its in-sandbox path only).
    ///
    /// This is the *only* model-facing description; argv construction uses
    /// [`WritablePaths::writable_mounts`] so enforcement and prose share one
    /// source.
    pub fn describe(&self) -> String {
        let mut lines = vec!["Writable paths:".to_string()];
        for extra in &self.extras {
            lines.push(format!("- extra: {}", extra.display()));
        }
        lines.push(format!("- scratch: {SANDBOX_TMP}"));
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

/// A validated sandbox: posture, writable set, mounts, and child environment.
///
/// Confinement is owned here as structure (writable set, mounts, env policy);
/// argv and `Command` are projections of it, so nothing else re-derives them.
#[derive(Debug, Clone)]
pub struct Sandbox {
    posture: Posture,
    layout: SessionLayout,
    writable: WritablePaths,
    share_net: bool,
    brokk_exe: PathBuf,
    bash: PathBuf,
    bwrap: Option<PathBuf>,
    /// Host `PATH` snapshot used for the boot check.
    host_path: Option<OsString>,
    /// Environment passed into the bubblewrap child (`--setenv` entries).
    env: Vec<(OsString, OsString)>,
    /// Per-agent in-sandbox temp directory exported as the temp variables.
    tmp_env: PathBuf,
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
    /// In-sandbox `$HOME/.ssh` covered by a tmpfs, when key hiding is on.
    ssh_dir: Option<PathBuf>,
    /// Why requested SSH key hiding did not apply, when it was bypassed.
    ssh_key_warning: Option<SshKeyHidingWarning>,
    /// Latest hook-machinery change observed during a sandboxed command.
    /// Shared across clones so subagents and the live trust rail see the same
    /// warning.
    git_hook_warning: Arc<Mutex<Option<GitHookWarning>>>,
    /// Host files re-bound read-only over the tmpfs, in emitted order.
    ssh_shadow_files: Vec<PathBuf>,
    /// Resource ceilings applied to sandboxed commands and shared scratch.
    resource_limits: ResourceLimits,
    /// Concrete `setrlimit` calls for the child setup hook.
    child_limits: Vec<ResourceLimit>,
    /// Running D-Bus proxy shared by clones for the sandbox's lifetime.
    keyring_proxy: Option<Arc<DbusProxyHandle>>,
}

impl Sandbox {
    /// Builds a bubblewrap sandbox from a session layout, failing closed if
    /// bwrap or the argv is invalid.
    pub fn new(config: &Config, workspace: &Path, layout: &SessionLayout) -> Result<Self> {
        Self::with_posture(config, workspace, layout, Posture::Bubblewrap)
    }

    /// Builds a sandbox with an explicit posture from the session layout.
    ///
    /// `Posture::Unsafe` is selected by `--yolo-unsafe`; it does not require
    /// bwrap, but the startup boot check still verifies the host tools.
    pub fn with_posture(
        config: &Config,
        workspace: &Path,
        layout: &SessionLayout,
        posture: Posture,
    ) -> Result<Self> {
        let brokk_exe = std::env::current_exe()
            .map_err(|source| Error::other(format!("cannot locate brokk executable: {source}")))?;
        let host = std::env::vars_os().collect();
        Self::build(config, workspace, layout, posture, &brokk_exe, &host)
    }

    /// Builds a sandbox with an injected Brokk executable path.
    ///
    /// Exposed so tests (and embedders) can bind a deterministic executable
    /// instead of `std::env::current_exe()`.
    pub fn with_brokk_exe(
        config: &Config,
        workspace: &Path,
        layout: &SessionLayout,
        posture: Posture,
        brokk_exe: &Path,
    ) -> Result<Self> {
        let host = std::env::vars_os().collect();
        Self::build(config, workspace, layout, posture, brokk_exe, &host)
    }

    fn build(
        config: &Config,
        workspace: &Path,
        layout: &SessionLayout,
        posture: Posture,
        brokk_exe: &Path,
        host: &HashMap<OsString, OsString>,
    ) -> Result<Self> {
        let host_ssh_dir = host_home(host).map(|home| home.join(HOST_SSH_DIR));
        Self::build_with_etc_ssh(
            config,
            workspace,
            layout,
            posture,
            brokk_exe,
            host,
            Path::new(HOST_ETC_SSH_DIR),
            host_ssh_dir.as_deref(),
        )
    }

    /// Builds a sandbox with an injected host environment and SSH sources for
    /// tests outside this module that need a controlled `HOME`.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_with_test_host(
        config: &Config,
        workspace: &Path,
        layout: &SessionLayout,
        posture: Posture,
        brokk_exe: &Path,
        host: &HashMap<OsString, OsString>,
        host_etc_ssh: &Path,
        host_ssh_dir: Option<&Path>,
    ) -> Result<Self> {
        Self::build_with_etc_ssh(
            config,
            workspace,
            layout,
            posture,
            brokk_exe,
            host,
            host_etc_ssh,
            host_ssh_dir,
        )
    }

    /// [`Self::build`] with an injectable host `/etc/ssh` and `~/.ssh` source,
    /// so tests never read the machine's real SSH configs or key material.
    #[allow(clippy::too_many_arguments)]
    fn build_with_etc_ssh(
        config: &Config,
        workspace: &Path,
        layout: &SessionLayout,
        posture: Posture,
        brokk_exe: &Path,
        host: &HashMap<OsString, OsString>,
        host_etc_ssh: &Path,
        host_ssh_dir: Option<&Path>,
    ) -> Result<Self> {
        validate_path(workspace, "workspace")?;
        validate_path(layout.private_dir(), "session directory")?;
        validate_path(layout.scratch(), "sandbox tmp source directory")?;
        if layout
            .private_dir()
            .file_name()
            .filter(|name| !name.is_empty())
            .is_none()
        {
            return Err(Error::other(format!(
                "session directory has no basename for the per-agent temp directory: {}",
                layout.private_dir().display()
            )));
        }
        if !workspace.is_dir() {
            return Err(Error::other(format!(
                "workspace is not a directory: {}",
                workspace.display()
            )));
        }
        for dir in std::iter::once(layout.private_dir())
            .chain(std::iter::once(layout.scratch()))
            .chain(layout.artifact_dirs().iter().map(PathBuf::as_path))
        {
            std::fs::create_dir_all(dir).map_err(|source| {
                Error::other(format!(
                    "failed to create session layout directory {}: {source}",
                    dir.display()
                ))
            })?;
        }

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
            extras,
            scratch: layout.scratch().to_path_buf(),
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
                let socket_path = next_proxy_socket_path(layout.private_dir());
                let handle = DbusProxy::start(&forward.host_bus_address, &socket_path)?;
                Some(Arc::new(handle))
            }
            None => None,
        };
        let tmp_env = prepare_agent_tmp(layout, posture, &writable)?;
        let xdg_env = match posture {
            Posture::Bubblewrap => prepare_xdg_env(&writable, host)?,
            Posture::Unsafe => Vec::new(),
        };
        let (ssh_dir, ssh_shadow_files, ssh_key_warning) =
            match ssh_hiding_decision(posture, config, host, &writable) {
                SshHidingDecision::Hidden(target) => match host_ssh_dir {
                    Some(host_ssh_dir) => {
                        let shadow = create_shadow_ssh(layout.private_dir(), host_ssh_dir)?;
                        (Some(target), shadow_files_in(&shadow), None)
                    }
                    None => (Some(target), Vec::new(), None),
                },
                SshHidingDecision::Bypassed(warning) => {
                    tracing::warn!(%warning, "SSH key hiding bypassed");
                    (None, Vec::new(), Some(warning))
                }
                SshHidingDecision::NotRequested => (None, Vec::new(), None),
            };
        let env = sandbox_env(
            &config.sandbox.env_allowlist,
            host,
            ssh_forward.as_ref(),
            keyring_forward.as_ref(),
            &tmp_env,
            &xdg_env,
            ssh_dir.as_deref(),
        );
        let share_net = true;

        // Fail-closed: a NUL byte has no argv encoding, so bwrap would stop
        // reading at it and the child would silently lose the rest of the
        // value. Only paths are validated above; host environment values are
        // not, so the assembled child env is checked here rather than at each
        // launch.
        validate_child_env(&env)?;

        // Fail-closed: an unreadable /etc/ssh must abort the build, not
        // silently ship a sandbox where ssh is broken again.
        let ssh_config_shadow = match posture {
            Posture::Bubblewrap if config.sandbox.shadow_ssh_config => {
                Some(create_shadow_etc_ssh(layout.private_dir(), host_etc_ssh)?)
            }
            _ => None,
        };
        let resource_limits = ResourceLimits::default();
        let child_limits = resource_limits.child_limits();
        Ok(Self {
            posture,
            layout: layout.clone(),
            writable,
            share_net,
            brokk_exe: brokk_exe.to_path_buf(),
            bash,
            bwrap,
            host_path,
            env,
            tmp_env,
            socket_override: None,
            ssh_forward,
            keyring_forward,
            keyring_proxy,
            ssh_config_shadow,
            ssh_dir,
            ssh_key_warning,
            git_hook_warning: Arc::new(Mutex::new(None)),
            ssh_shadow_files,
            resource_limits,
            child_limits,
        })
    }

    /// Returns a copy of this sandbox whose `bash` calls see `socket` as
    /// `BROKK_SOCK`.
    ///
    /// This is how subagents get their own escape-hatch socket: the main
    /// process environment may still point at the main session's socket, so the
    /// override is applied per sandbox rather than by mutating the host env.
    /// Confinement, writable set, `/tmp` source, and posture are unchanged; a
    /// clone of a live sandbox keeps that sandbox's `/tmp` source.
    pub fn with_socket_override(&self, socket: &Path) -> Result<Self> {
        validate_path(socket, "BROKK_SOCK")?;
        let mut sandbox = self.clone();
        sandbox.socket_override = Some(socket.to_path_buf());

        let key = OsStr::new("BROKK_SOCK");
        sandbox.env.retain(|(name, _)| name != key);
        sandbox
            .env
            .push((key.to_os_string(), socket.as_os_str().to_os_string()));
        validate_child_env(&sandbox.env)?;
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

    /// Resource ceilings applied to commands launched through this sandbox.
    pub fn resource_limits(&self) -> &ResourceLimits {
        &self.resource_limits
    }

    /// The concrete child `setrlimit` calls applied before exec.
    pub fn child_limits(&self) -> &[ResourceLimit] {
        &self.child_limits
    }

    /// Returns a copy of this sandbox with different resource ceilings.
    pub fn with_resource_limits(&self, limits: ResourceLimits) -> Self {
        let mut sandbox = self.clone();
        sandbox.child_limits = limits.child_limits();
        sandbox.resource_limits = limits;
        sandbox
    }

    #[cfg(test)]
    pub(crate) fn with_raw_child_limits(&self, limits: Vec<ResourceLimit>) -> Self {
        let mut sandbox = self.clone();
        sandbox.child_limits = limits;
        sandbox
    }

    pub fn writable(&self) -> &WritablePaths {
        &self.writable
    }

    /// The session layout the sandbox was built from.
    pub fn layout(&self) -> &SessionLayout {
        &self.layout
    }

    /// The control socket exposed to the sandbox: the layout's default, or an
    /// explicit [`Sandbox::with_socket_override`] target.
    fn exposed_socket(&self) -> PathBuf {
        self.socket_override
            .clone()
            .unwrap_or_else(|| self.layout.socket_path())
    }

    /// Read-only artifact roots and the control socket exposed from the
    /// otherwise masked private session directory.
    fn layout_mounts(&self) -> Vec<Mount> {
        let mut mounts: Vec<Mount> = self
            .layout
            .artifact_dirs()
            .into_iter()
            .map(|dir| Mount {
                source: dir.clone(),
                target: dir,
                read_only: true,
            })
            .collect();
        let socket = self.exposed_socket();
        // The socket may be created after sandbox construction (main starts
        // its ctl server later); each launch derives argv from the live path.
        if socket.exists() {
            mounts.push(Mount {
                source: socket.clone(),
                target: socket,
                read_only: true,
            });
        }
        mounts
    }

    /// Host directory behind [`SANDBOX_TMP`], for callers that need to read or
    /// write the same shared tree sandboxed commands use.
    pub fn tmp_source(&self) -> &Path {
        &self.writable.scratch
    }

    /// Per-agent in-sandbox temp directory (`/tmp/<session-dir-basename>`)
    /// exported as `TMPDIR`, `TEMP`, and `TMP`.
    pub fn tmp_env(&self) -> &Path {
        &self.tmp_env
    }

    /// Model-facing description of the writable set.
    pub fn describe_paths(&self) -> String {
        let description = self.writable.describe();
        match self.ssh_dir {
            Some(_) => format!("{description}\n{SANDBOX_SSH_KEYS_NOTE}"),
            None => description,
        }
    }

    /// Whether the sandbox covers `$HOME/.ssh` with a tmpfs so private keys
    /// are not reachable, re-binding only the non-secret files over it.
    pub fn hides_ssh_keys(&self) -> bool {
        self.ssh_dir.is_some()
    }

    /// Why requested SSH key hiding was bypassed, or `None` when hiding
    /// applied, was disabled, or does not apply to the posture.
    pub fn ssh_key_hiding_warning(&self) -> Option<&SshKeyHidingWarning> {
        self.ssh_key_warning.as_ref()
    }

    /// Records a hook-machinery change detected after a sandboxed command.
    pub(crate) fn record_git_hook_warning(&self, warning: GitHookWarning) {
        let mut guard = self
            .git_hook_warning
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(warning);
    }

    /// The most recent hook-machinery change detected for this sandbox.
    pub fn git_hook_warning(&self) -> Option<GitHookWarning> {
        self.git_hook_warning
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Whether the sandbox shares the host network.
    pub fn share_net(&self) -> bool {
        self.share_net
    }

    /// The Brokk executable bound into the sandbox at [`SANDBOX_BROKK_EXE`].
    pub fn brokk_exe(&self) -> &Path {
        &self.brokk_exe
    }

    /// Every host path bound into the sandbox, in emitted order.
    ///
    /// Structure, not argv strings: callers that care about confinement read
    /// the mounts themselves instead of scanning an argv for windows.
    pub fn mounts(&self) -> Vec<Mount> {
        self.bind_mounts()
    }

    /// Full argv (including the per-call command) for tests and diagnostics.
    ///
    /// For bubblewrap this starts with `bwrap` and its mount/unshare flags; for
    /// the unsafe posture it is `[bash, "-lc", command]`.
    pub fn argv(&self, command: &str) -> Vec<String> {
        let launch = self.launch(command);
        launch
            .argv()
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    /// Builds a command ready to spawn for one `bash` call.
    ///
    /// The returned command is intentionally not executed here. `bash.rs` owns
    /// output capture, process-group kills, and mapping a timeout to exit 124.
    pub fn command(&self, command: &str) -> Command {
        let launch = self.launch(command);
        let mut cmd = Command::new(&launch.program);
        cmd.args(&launch.args);
        launch.env.apply(&mut cmd);
        cmd
    }

    /// The confinement contract for one call: program, full argument list, and
    /// child-environment policy. Everything else about spawning is projected
    /// from here.
    fn launch(&self, command: &str) -> Launch {
        let program = match self.posture {
            Posture::Bubblewrap => self
                .bwrap
                .as_ref()
                .expect("bubblewrap posture always resolves bwrap")
                .clone(),
            Posture::Unsafe => self.bash.clone(),
        };
        let mut args = self.launch_args();
        args.push(OsString::from(command));
        Launch {
            program,
            args,
            env: self.child_env(),
        }
    }

    /// Arguments between the program and the per-call command. The caller
    /// appends the per-call command itself; nothing here reads it.
    fn launch_args(&self) -> Vec<OsString> {
        match self.posture {
            Posture::Bubblewrap => {
                let mounts = self.bind_mounts();
                let layout_mounts = self.layout_mounts();
                bubblewrap_prefix(
                    &self.bash,
                    self.share_net,
                    &self.env,
                    &mounts,
                    self.ssh_dir.as_deref(),
                    Some((self.layout.private_dir(), &layout_mounts)),
                )
            }
            Posture::Unsafe => vec!["-lc".into()],
        }
    }

    /// The mounts the sandbox actually applies, in emitted order.
    fn bind_mounts(&self) -> Vec<Mount> {
        let mut mounts = vec![Mount {
            source: PathBuf::from(ROOT),
            target: PathBuf::from(ROOT),
            read_only: true,
        }];
        if let Some(shadow) = &self.ssh_config_shadow {
            mounts.push(Mount {
                source: shadow.clone(),
                target: PathBuf::from(SANDBOX_SSH_CONFIG_DIR),
                read_only: true,
            });
        }
        for file in &self.ssh_shadow_files {
            mounts.push(Mount {
                source: file.clone(),
                target: sandbox_ssh_path(&self.env).join(file_name(file)),
                read_only: true,
            });
        }
        mounts.push(Mount {
            source: self.brokk_exe.clone(),
            target: PathBuf::from(SANDBOX_BROKK_EXE),
            read_only: true,
        });
        if let Some(forward) = &self.ssh_forward {
            mounts.push(Mount {
                source: forward.host_socket.clone(),
                target: PathBuf::from(SANDBOX_SSH_AGENT),
                read_only: true,
            });
        }
        if let Some(proxy) = &self.keyring_proxy {
            mounts.push(Mount {
                source: proxy.socket_path().to_path_buf(),
                target: PathBuf::from(SANDBOX_KEYRING),
                read_only: true,
            });
        }
        mounts.extend(self.writable.writable_mounts());
        mounts.extend(self.layout_mounts());
        mounts
    }

    /// What the child process sees, derived once from the posture.
    fn child_env(&self) -> ChildEnv {
        match self.posture {
            // bwrap clears the child env itself and applies `self.env` through
            // `--setenv`; the bwrap process is cleared too so Brokk's own keys
            // never reach it.
            Posture::Bubblewrap => ChildEnv {
                clear: true,
                force: Vec::new(),
                cwd: None,
            },
            // No allowlist here: the host environment is inherited, so only the
            // private session directory and a per-sandbox socket override are forced.
            Posture::Unsafe => ChildEnv {
                clear: false,
                force: self.forced_env(),
                cwd: Some(self.writable.workspace.clone()),
            },
        }
    }

    /// Variables the child gets regardless of the host environment.
    fn forced_env(&self) -> Vec<(OsString, OsString)> {
        // The unsafe posture applies no bind, so `/tmp` is the host's real
        // `/tmp`; the per-agent temp directory was created there eagerly.
        let mut forced: Vec<(OsString, OsString)> = TEMP_ENV
            .iter()
            .map(|name| {
                (
                    OsString::from(*name),
                    self.tmp_env.as_os_str().to_os_string(),
                )
            })
            .collect();
        if let Some(socket) = &self.socket_override {
            forced.push((
                OsString::from("BROKK_SOCK"),
                socket.as_os_str().to_os_string(),
            ));
        }
        forced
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

fn validate_child_env(env: &[(OsString, OsString)]) -> Result<()> {
    for (key, value) in env {
        if key.as_encoded_bytes().contains(&0) || value.as_encoded_bytes().contains(&0) {
            return Err(Error::other(
                "sandbox environment contains a NUL byte".to_string(),
            ));
        }
    }
    Ok(())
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

/// Unique host-side proxy path under the private session directory.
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

/// Derives the per-agent in-sandbox temp directory from the session root's
/// basename and creates its host directory eagerly.
///
/// Bubblewrap's per-agent directory lives under the layout's shared scratch
/// unless a writable path is exactly `/tmp`, in which case
/// `writable_mounts()` binds host `/tmp` to itself. Unsafe always uses host
/// `/tmp`.
fn prepare_agent_tmp(
    layout: &SessionLayout,
    posture: Posture,
    writable: &WritablePaths,
) -> Result<PathBuf> {
    let name = layout
        .private_dir()
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            Error::other(format!(
                "session directory has no basename for the per-agent temp directory: {}",
                layout.private_dir().display()
            ))
        })?;
    let in_sandbox = Path::new(SANDBOX_TMP).join(name);
    let host = match posture {
        Posture::Unsafe => Path::new(SANDBOX_TMP).join(name),
        Posture::Bubblewrap => {
            let tmp_writable = writable.workspace == Path::new(SANDBOX_TMP)
                || writable
                    .extras
                    .iter()
                    .any(|path| path == Path::new(SANDBOX_TMP));
            if tmp_writable {
                Path::new(SANDBOX_TMP).join(name)
            } else {
                layout.scratch().join(name)
            }
        }
    };
    std::fs::create_dir_all(&host).map_err(|source| {
        Error::other(format!(
            "failed to create per-agent temp directory {}: {source}",
            host.display()
        ))
    })?;
    Ok(in_sandbox)
}

/// Forces XDG state variables into session scratch unless the host target is
/// explicitly writable.
///
/// A user-configured writable path covering the host XDG directory (for
/// example `~/.cache` for persistent Cargo builds) wins: that variable is not
/// redirected, and an explicit host value is forwarded so the tool uses the
/// path the user made writable.
fn prepare_xdg_env(
    writable: &WritablePaths,
    host: &HashMap<OsString, OsString>,
) -> Result<Vec<(OsString, OsString)>> {
    let mut env = Vec::with_capacity(XDG_ENV.len());
    let home = host
        .get(OsStr::new("HOME"))
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());

    for (name, subdir, default_rel) in XDG_ENV {
        let configured = host
            .get(OsStr::new(name))
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let target = configured
            .clone()
            .or_else(|| home.as_ref().map(|home| home.join(default_rel)));

        if let Some(target) = target.as_deref() {
            if writable
                .all()
                .iter()
                .any(|path| target == *path || target.starts_with(path))
            {
                if configured.is_some() {
                    env.push((
                        OsString::from(name),
                        host.get(OsStr::new(name)).unwrap().clone(),
                    ));
                }
                continue;
            }
        }

        let host_dir = writable.scratch.join(HOST_XDG_ROOT).join(subdir);
        std::fs::create_dir_all(&host_dir).map_err(|source| {
            Error::other(format!(
                "failed to create the sandbox XDG directory {}: {source}",
                host_dir.display()
            ))
        })?;
        env.push((
            OsString::from(name),
            OsString::from(format!("{SANDBOX_XDG_ROOT}/{subdir}")),
        ));
    }
    Ok(env)
}

fn sandbox_env(
    allowlist: &[String],
    host: &HashMap<OsString, OsString>,
    ssh_forward: Option<&SshForward>,
    keyring_forward: Option<&KeyringForward>,
    tmp_env: &Path,
    xdg_env: &[(OsString, OsString)],
    ssh_dir: Option<&Path>,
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
            // The tmpfs over `$HOME/.ssh` is mounted at the host home path, so
            // the child's `HOME` must name that path too; a host home that
            // resolves elsewhere would hide nothing.
            let value = match (ssh_dir, *name == "HOME") {
                (Some(dir), true) => dir.parent().unwrap_or(dir).as_os_str().to_os_string(),
                (_, _) => value,
            };
            env.push((key.to_os_string(), value));
            seen.push(key.to_os_string());
        }
    }
    for name in TEMP_ENV {
        let key = OsStr::new(name);
        env.push((key.to_os_string(), tmp_env.as_os_str().to_os_string()));
        seen.push(key.to_os_string());
    }
    for (key, value) in xdg_env {
        env.push((key.clone(), value.clone()));
        seen.push(key.clone());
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

enum SshHidingDecision {
    NotRequested,
    Hidden(PathBuf),
    Bypassed(SshKeyHidingWarning),
}

/// Resolves whether SSH key hiding applies to the sandbox.
///
/// Hiding applies to the bubblewrap posture only, needs an absolute host `HOME`
/// (a relative one names no directory a tmpfs can cover), and yields to a
/// configured writable path that overlaps `~/.ssh` in either direction: a
/// covering bind shadows the tmpfs, and a bind inside it lands over the tmpfs
/// and re-exposes the material. Only an explicit hiding request that cannot
/// apply is a bypass; the unsafe posture and `hide_ssh_keys = false` are not.
fn ssh_hiding_decision(
    posture: Posture,
    config: &Config,
    host: &HashMap<OsString, OsString>,
    writable: &WritablePaths,
) -> SshHidingDecision {
    if !matches!(posture, Posture::Bubblewrap) || !config.sandbox.hide_ssh_keys {
        return SshHidingDecision::NotRequested;
    }
    let Some(home) = host_home(host).filter(|home| home.is_absolute()) else {
        return SshHidingDecision::Bypassed(SshKeyHidingWarning::UnusableHome);
    };
    let target = ssh_dir_under(&home);
    if let Some(path) = writable
        .all()
        .into_iter()
        .find(|path| target.starts_with(path) || path.starts_with(&target))
    {
        return SshHidingDecision::Bypassed(SshKeyHidingWarning::WritablePath(path.to_path_buf()));
    }
    SshHidingDecision::Hidden(target)
}

/// In-sandbox path of the covered `~/.ssh` directory: `$HOME` from the host
/// environment, which the sandbox receives unchanged.
fn ssh_dir_under(home: &Path) -> PathBuf {
    let mut path = PathBuf::from(&SANDBOX_SSH_DIR_TEMPLATE);
    path.set_file_name(HOST_SSH_DIR);
    Path::new(
        &path
            .to_string_lossy()
            .replace("{home}", &home.to_string_lossy()),
    )
    .to_path_buf()
}

/// `path`'s final component, so a shadow file's in-sandbox name follows it.
fn file_name(path: &Path) -> OsString {
    path.file_name()
        .map_or_else(|| path.as_os_str().to_os_string(), OsString::from)
}

/// Creates (or refreshes) the user-owned shadow copy of the non-secret files
/// under the user's `~/.ssh` and returns its path.
///
/// Only genuine regular files are copied: `config`, `known_hosts`, and
/// `*.pub`, never through symlinks; symlinked and other non-regular entries
/// are skipped. Private keys stay on the host because anything a sandboxed
/// command can read it can send out; the forwarded agent is the signing
/// oracle. A missing `~/.ssh` yields an empty copy, since the tmpfs covers the
/// target either way.
fn create_shadow_ssh(session_tmp: &Path, host: &Path) -> Result<PathBuf> {
    let dest = session_tmp.join(SHADOW_SSH_DIR);
    // A stale copy is fully replaced: the tmpfs hides whatever the copy does
    // not carry, so leftover private keys from an earlier build would be
    // re-bound over it and read again.
    if dest.exists() {
        std::fs::remove_dir_all(&dest).map_err(|source| {
            Error::other(format!(
                "cannot refresh the SSH key-hiding shadow at {}: {source}",
                dest.display()
            ))
        })?;
    }
    std::fs::create_dir_all(&dest).map_err(|source| {
        Error::other(format!(
            "cannot create the SSH key-hiding shadow at {}: {source}",
            dest.display()
        ))
    })?;
    if !host.is_dir() {
        return Ok(dest);
    }

    let entries = std::fs::read_dir(host).map_err(|source| {
        Error::other(format!(
            "cannot read {} for the SSH key-hiding shadow: {source}; disable \
             sandbox.hide_ssh_keys or fix the host directory",
            host.display()
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| {
            Error::other(format!(
                "cannot list {} for the SSH key-hiding shadow: {source}",
                host.display()
            ))
        })?;
        let path = entry.path();
        if !is_non_secret_ssh_file(&entry.file_name(), &path) {
            continue;
        }
        copy_regular_file_no_follow(&path, &dest.join(file_name(&path))).map_err(|source| {
            Error::other(format!(
                "cannot copy {} into the SSH key-hiding shadow: {source}",
                path.display()
            ))
        })?;
    }
    Ok(dest)
}

/// Copies `src` to `dst` only if `src` is a regular file, opening it with
/// `O_NOFOLLOW` so a symlink swapped in after the metadata check is not
/// dereferenced. The opened descriptor is re-checked as a regular file so a
/// FIFO or device cannot block or leak.
fn copy_regular_file_no_follow(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut source = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(src)?;
    if !source.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut destination = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dst)?;
    std::io::copy(&mut source, &mut destination)?;
    Ok(())
}

/// Whether an `~/.ssh` entry is safe and useful to re-bind inside the
/// sandbox: a regular file named `config`, `known_hosts`, or ending in `.pub`.
/// Symlinks, directories, and other non-regular entries are skipped; the
/// check uses `lstat` and never follows a symlink.
fn is_non_secret_ssh_file(name: &OsStr, path: &Path) -> bool {
    let name = name.to_string_lossy();
    let known = name == "config" || name == "known_hosts";
    if !(known || name.ends_with(".pub")) {
        return false;
    }
    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false)
}

/// Flat list of the shadow's regular files, in directory order.
fn shadow_files_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            std::fs::symlink_metadata(path)
                .map(|metadata| metadata.file_type().is_file())
                .unwrap_or(false)
        })
        .collect();
    files.sort();
    files
}

/// Creates (or refreshes) the user-owned shadow copy of `/etc/ssh` under the
/// private session directory and returns its path.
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

/// One host path bound into the sandbox.
///
/// `read_only` selects between bwrap's `--ro-bind` and `--bind`; it is the only
/// difference, so a single view can emit both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// Host-side path.
    pub source: PathBuf,
    /// In-sandbox path. Equal to [`Self::source`] for every writable bind but
    /// [`SANDBOX_TMP`], which carries a short fixed path.
    pub target: PathBuf,
    /// Whether the bind is read-only.
    pub read_only: bool,
}

/// Child-environment policy for one launch. Both postures inherit the host
/// environment; `clear` additionally removes it, `force` pins specific
/// variables, and `cwd` pins the working directory.
#[derive(Debug, Clone)]
struct ChildEnv {
    clear: bool,
    force: Vec<(OsString, OsString)>,
    cwd: Option<PathBuf>,
}

impl ChildEnv {
    fn apply(&self, cmd: &mut Command) {
        if self.clear {
            cmd.env_clear();
        }
        for (key, value) in &self.force {
            cmd.env(key, value);
        }
        if let Some(cwd) = &self.cwd {
            cmd.current_dir(cwd);
        }
    }
}

/// Everything a spawn needs for one call.
#[derive(Debug, Clone)]
struct Launch {
    program: PathBuf,
    /// Full argument list, including the per-call command.
    args: Vec<OsString>,
    env: ChildEnv,
}

impl Launch {
    /// The launch as shell-visible arguments.
    fn argv(&self) -> Vec<&OsStr> {
        std::iter::once(self.program.as_os_str())
            .chain(self.args.iter().map(OsStr::new))
            .collect()
    }
}

fn bubblewrap_prefix(
    bash: &Path,
    share_net: bool,
    env: &[(OsString, OsString)],
    mounts: &[Mount],
    hidden_ssh_dir: Option<&Path>,
    session_exposure: Option<(&Path, &[Mount])>,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();

    // Read-only host root first: every other bind below shadows it. It is
    // always the `/`-targeted root bind, never a positional pick, so the
    // emitter cannot depend on where `bind_mounts` happens to put it.
    push_mount(&mut args, host_root(mounts));

    // User-owned /etc/ssh over the nobody-owned host one: OpenSSH refuses
    // configs it does not own (root or self), and the user namespace maps
    // host root to nobody, so stock host configs make every ssh call fail.
    // Binds nest over the read-only root; no tmpfs is involved.
    if let Some(shadow) = ssh_config_shadow_mount(mounts) {
        push_mount(&mut args, shadow);
    }

    // Private key material must not be readable: a tmpfs over `$HOME/.ssh`
    // covers it, and the non-secret files bound above land on that tmpfs. An
    // empty tmpfs is a working state (ssh falls back to the agent), so the
    // covered path is chosen by mount shape, not by whether anything copied.
    if let Some(dir) = hidden_ssh_dir {
        push(&mut args, "--tmpfs");
        push(&mut args, dir);
        push_mounts(&mut args, ssh_shadow_mounts(mounts, dir));
    }

    // The `/run` tmpfs is Brokk's own scratch space inside the sandbox: `--dir`
    // creates the fixed paths, the binds below land on it, and the read-only
    // remount closes it so the tmpfs is never an extra writable hole. Bind
    // order is emission order, so the choreography cannot drift from the
    // mounts it carries.
    push(&mut args, "--tmpfs");
    push(&mut args, "/run");
    push(&mut args, "--dir");
    push(&mut args, RUN_BROKK_DIR);
    push(&mut args, "--dir");
    push(&mut args, SANDBOX_BROKK_BIN_DIR);
    // The Brokk executable and the forwarded host sockets are bound read-only
    // onto that tmpfs, before the remount, so their fixed in-sandbox paths name
    // real files wherever the host endpoints live.
    push_mounts(&mut args, on_run_tmpfs(mounts));
    push(&mut args, "--remount-ro");
    push(&mut args, "/run");

    // The writable group comes after the `/run` remount: `/tmp` is a plain
    // bind onto the read-only root, so binding it inside the now-closed tmpfs
    // would land in the wrong filesystem.
    push_mounts(&mut args, writable_mounts(mounts));

    // The private session root is masked after the writable group so a
    // configured workspace/extra covering the session path cannot expose it.
    // Artifact roots and the control socket are re-bound read-only on the
    // mask, then the mask parent is remounted read-only: the socket stays
    // connectable but cannot be unlinked or replaced.
    if let Some((private_root, layout_mounts)) = session_exposure {
        push(&mut args, "--tmpfs");
        push(&mut args, private_root);
        push_mounts(&mut args, layout_mounts);
        push(&mut args, "--remount-ro");
        push(&mut args, private_root);
    }

    push(&mut args, "--unshare-all");
    if share_net {
        push(&mut args, "--share-net");
    }
    push(&mut args, "--die-with-parent");
    // A minimal private device tree, ordered after every bind above so nothing
    // shadows it. Mounting it earlier lets the read-only root bind cover it
    // again: `/dev/null` then comes back owned by an unmapped id, so every write
    // to it fails, and the host's own `/dev/kmsg` reappears. The host set is a
    // kernel-log side channel, and its `/dev/shm` is a host tmpfs a sandboxed
    // process can write to and the host can read back.
    push(&mut args, "--dev");
    push(&mut args, "/dev");
    push(&mut args, "--proc");
    push(&mut args, "/proc");
    push(&mut args, "--chdir");
    push(&mut args, writable_cwd(mounts).as_os_str());

    push(&mut args, "--clearenv");
    for (key, value) in env {
        push(&mut args, "--setenv");
        args.push(key.clone());
        args.push(value.clone());
    }

    push(&mut args, "--");
    push(&mut args, bash.as_os_str());
    push(&mut args, "-lc");

    args
}

/// The read-only host root every other bind shadows.
fn host_root(mounts: &[Mount]) -> &Mount {
    mounts
        .iter()
        .find(|mount| mount.target == Path::new(ROOT) && mount.source == Path::new(ROOT))
        .expect("the mount list always carries the read-only host root")
}

/// The user-owned `/etc/ssh` shadow. Its target is the one fixed in-sandbox
/// directory that is not under `/run`, so it is the only mount emitted before
/// the tmpfs choreography.
fn ssh_config_shadow_mount(mounts: &[Mount]) -> Option<&Mount> {
    mounts
        .iter()
        .find(|mount| mount.target == Path::new(SANDBOX_SSH_CONFIG_DIR))
}

/// The non-secret files re-bound over the covered `~/.ssh`, in emitted order.
/// Read-only binds only, so this group is disjoint from [`writable_mounts`].
fn ssh_shadow_mounts<'a>(mounts: &'a [Mount], dir: &Path) -> Vec<&'a Mount> {
    mounts
        .iter()
        .filter(|mount| mount.read_only && mount.target.starts_with(dir))
        .collect()
}

/// In-sandbox `$HOME` from the child environment: the tmpfs and the
/// re-bound files must name the same directory the child's `HOME` names.
fn sandbox_ssh_path(env: &[(OsString, OsString)]) -> PathBuf {
    let home = env
        .iter()
        .find(|(name, _)| name == OsStr::new("HOME"))
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    ssh_dir_under(Path::new(&home))
}

/// Mounts living on the `/run` tmpfs, in emitted order: the Brokk executable,
/// then the forwarded host sockets. Restricting to read-only keeps this group
/// disjoint from [`writable_mounts`], so no mount is emitted twice even if a
/// writable path happens to sit under `/run/brokk`.
fn on_run_tmpfs(mounts: &[Mount]) -> impl Iterator<Item = &Mount> {
    mounts
        .iter()
        .filter(|mount| mount.read_only && mount.target.starts_with(RUN_BROKK_DIR))
}

/// Writable binds, in emitted order: the path-identical ones first, then the
/// `/tmp` bind, whose source is not its target.
fn writable_mounts(mounts: &[Mount]) -> impl Iterator<Item = &Mount> {
    mounts.iter().filter(|mount| !mount.read_only)
}

/// Every `bash` call runs in the workspace; no other mount is a cwd.
fn writable_cwd(mounts: &[Mount]) -> &Path {
    let mut writable = writable_mounts(mounts);
    let first = writable.next().expect(
        "the writable set always contains the workspace; a sandbox without it would not launch",
    );
    if first.target != Path::new(SANDBOX_TMP) {
        return &first.target;
    }
    writable
        .find(|mount| mount.target != Path::new(SANDBOX_TMP))
        .map(|mount| mount.target.as_path())
        .unwrap_or(&first.target)
}

fn push_mount(args: &mut Vec<OsString>, mount: &Mount) {
    push(
        args,
        if mount.read_only {
            "--ro-bind"
        } else {
            "--bind"
        },
    );
    args.push(mount.source.as_os_str().to_os_string());
    args.push(mount.target.as_os_str().to_os_string());
}

fn push_mounts<'a, I: IntoIterator<Item = &'a Mount>>(args: &mut Vec<OsString>, mounts: I) {
    for mount in mounts {
        push_mount(args, mount);
    }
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
