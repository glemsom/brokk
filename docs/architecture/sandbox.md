# Sandbox and bash

Sandbox confinement, host-capability forwarding, and the `bash` tool.

## sandbox.rs

```rust
pub enum Posture { Bubblewrap, Unsafe }

pub struct WritablePaths {
    pub workspace: PathBuf,
    pub extras: Vec<PathBuf>,
    pub scratch: PathBuf,                             // host source bound at /tmp
}
impl WritablePaths {
    pub fn all(&self) -> Vec<&Path>;                 // workspace, extras, scratch
    pub fn writable_mounts(&self) -> Vec<Mount>;     // workspace/extras then /tmp; /tmp first only for paths under it
    pub fn describe(&self) -> String; // one source for model-facing docs
}

pub enum SshKeyHidingWarning { WritablePath(PathBuf), UnusableHome }
// Display names the bypassed hiding and that private keys are exposed.

/// One host path bound into the sandbox; `read_only` is the only difference
/// between bwrap's `--ro-bind` and `--bind`.
pub struct Mount { pub source: PathBuf, pub target: PathBuf, pub read_only: bool }

pub struct Sandbox { /* posture, session layout, writable set, share_net, exe path, mounts, env, ssh warning */ }

impl Sandbox {
    pub fn new(config: &Config, workspace: &Path, layout: &SessionLayout) -> Result<Self>;
    pub fn with_posture(
        config: &Config, workspace: &Path, layout: &SessionLayout, posture: Posture,
    ) -> Result<Self>;
    pub fn with_brokk_exe(
        config: &Config, workspace: &Path, layout: &SessionLayout, posture: Posture,
        brokk_exe: &Path,
    ) -> Result<Self>;
    pub fn with_socket_override(&self, socket: &Path) -> Result<Self>;
    pub fn forwards_ssh_agent(&self) -> bool;
    pub fn forwards_keyring(&self) -> bool;
    pub fn shadows_ssh_config(&self) -> bool;
    pub fn hides_ssh_keys(&self) -> bool;
    pub fn ssh_key_hiding_warning(&self) -> Option<&SshKeyHidingWarning>;
    pub fn posture(&self) -> Posture;
    pub fn layout(&self) -> &SessionLayout;
    pub fn writable(&self) -> &WritablePaths;
    pub fn tmp_source(&self) -> &Path;                  // host source bound at /tmp
    pub fn tmp_env(&self) -> &Path;                     // /tmp/<session-dir-basename>
    pub fn resource_limits(&self) -> &ResourceLimits;
    pub fn child_limits(&self) -> &[ResourceLimit];
    pub fn with_resource_limits(&self, limits: ResourceLimits) -> Self;
    pub fn describe_paths(&self) -> String;
    pub fn share_net(&self) -> bool;                 // currently always true
    pub fn brokk_exe(&self) -> &Path;
    pub fn mounts(&self) -> Vec<Mount>;                 // structure; argv binds are emitted from it
    pub fn argv(&self, command: &str) -> Vec<String>;   // projection of the launch
    pub fn command(&self, command: &str) -> tokio::process::Command; // launch + stdio wiring
    pub fn boot_check(&self) -> Result<BootReport>; // verifies host tools
    pub fn boot_report(&self) -> BootReport;        // pure lookup for diagnostics
}

pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const MAX_TIMEOUT_SECS: u64 = 86_400;
pub const SANDBOX_BROKK_BIN_DIR: &str = "/run/brokk/bin";
pub const SANDBOX_BROKK_EXE: &str = "/run/brokk/bin/brokk";
pub const SANDBOX_SSH_AGENT: &str = "/run/brokk/ssh_agent.sock";
pub const SANDBOX_SSH_CONFIG_DIR: &str = "/etc/ssh"; // shadow copy of host /etc/ssh
pub const HOST_ETC_SSH_DIR: &str = "/etc/ssh";
pub const SHADOW_ETC_SSH_DIR: &str = "shadow-etc-ssh";
pub const SANDBOX_KEYRING: &str = "/run/brokk/dbus.sock";

pub const DEFAULT_MAX_PROCESSES: u64 = 4_096;          // RLIMIT_NPROC
pub const DEFAULT_MAX_FILE_SIZE_BYTES: u64 = 256 * 1024 * 1024; // RLIMIT_FSIZE
pub const DEFAULT_SCRATCH_LIMIT_BYTES: u64 = 512 * 1024 * 1024; // session scratch

pub struct ResourceLimit { pub resource: libc::__rlimit_resource_t, pub soft: u64, pub hard: u64 }
pub struct ResourceLimits {
    pub max_processes: u64,
    pub max_file_size_bytes: u64,
    pub scratch_bytes: u64,
}
impl ResourceLimits {
    pub fn child_limits(&self) -> Vec<ResourceLimit>;
}
```

Sandbox construction consumes the session's `SessionLayout` as its single
source of truth. The layout's private session root is masked after the writable
mounts with a `--tmpfs`, then its artifact directories (`output/`,
`attachments/`, `mcp/`) and the control socket (if it exists at launch) are
bound read-only; the private root is remounted read-only, so the socket's
parent is non-writable and sandboxed processes can connect to the socket but
cannot unlink or replace it. A configured workspace/extra path covering the
session directory cannot expose private state because the mask is emitted after
the writable group. The layout's scratch directory is the host source for the
shared `/tmp` bind; artifact directories are created eagerly at construction.
`with_socket_override` gives each subagent its own read-only socket exposure
while preserving the same confinement and writable set.

The writable-path set is constructed once and feeds both bwrap argv and the
model-facing description. It includes the workspace, configured extras, and the
host directory behind the sandbox's `/tmp` scratch bind; the private session
directory is never writable. `WritablePaths::writable_mounts()` preserves the
ordinary order (workspace, extras, then `/tmp`), emitting the `/tmp` bind before
path-identical mounts only when a workspace or extra lies under `/tmp` so it is
not shadowed; a writable path that already is `/tmp` keeps its own single bind.
`writable_cwd` still selects the workspace rather than `/tmp`. `Sandbox::mounts()` is the same seam for
confinement: one mount list is the source, the argv bind flags are emitted from
it, and callers that care about a mount rather than a string read it
structurally. Posture is session-wide.

Bubblewrap mounts one shared scratch tree at `/tmp` whose host source is the
main session's `tmp/` directory (or the layout's explicit scratch, such as the
parent session's scratch for a subagent). The main session and all subagents
share it across turns and sandbox rebuilds, so `/tmp` is the explicit handoff
area. Each
agent (the main session and every subagent) eagerly creates its own
`/tmp/<agent-session-id>` subdirectory — using the UUID basename of that
agent's own session directory — and has `TMPDIR`, `TEMP`, and `TMP` set to it.
The device tree is bwrap's own minimal tmpfs (`--dev /dev`), not a bind of the
host's: the host set is a kernel-log side channel via `/dev/kmsg`, and its
`/dev/shm` is a host tmpfs a sandboxed process can write to and the host can read
back, which is a path out of the documented write scope. `--dev` is emitted after
every bind, and the position is load-bearing: mounted earlier, the read-only root
bind covers the new tree again, so `/dev/null` comes back owned by an unmapped id
and every write to it fails, while `/dev/kmsg` reappears.

This per-agent `TMPDIR` separation is a convention, not a security boundary:
`/tmp` itself remains shared. The unsafe posture uses the host `/tmp` directly;
its temp variables point at a host `/tmp/<agent-session-id>` directory and the
rest of the host environment is inherited unchanged.

Because `$HOME` is read-only in Bubblewrap, `prepare_xdg_env` forces
`XDG_DATA_HOME`, `XDG_CACHE_HOME`, and `XDG_STATE_HOME` to directories under
`/tmp/.brokk/xdg` (created under the shared scratch source at construction), so
XDG-aware tools like devbox write inside the existing `/tmp` bind instead of
failing on `$HOME`. The XDG directories remain shared across the main session
and subagents. The redirect is forced ahead of the allowlist so host values
cannot override it. A host XDG target that is covered by a writable path
(workspace, `/tmp` scratch, or `extra_writable_paths`) is honored
instead: that variable is not redirected, and an explicit host value is
forwarded to the sandbox so tools use the path the user made writable (for
example `~/.cache` for persistent Cargo builds). The unsafe posture does not
redirect XDG variables; it inherits the host XDG environment naturally.

Resource limits are sandbox-owned structure (`ResourceLimits` on `Sandbox`),
with defaults applied to every posture and a `with_resource_limits` seam for
tests and embedders. `bash::execute` applies the derived `ResourceLimit` list
in the existing child-setup `pre_exec` hook, setting soft and hard equal so the
child cannot raise a limit back up. `RLIMIT_CORE` is fixed at zero so a crash
cannot spill readable memory or secrets into the writable workspace. A
`setrlimit` failure aborts the spawn (fail closed) and is returned as a
model-visible command-error `BashOutcome` with exit code 1, not a harness
error; a dedicated child-setup status pipe distinguishes this limit-application
failure from other spawn/exec/setup failures, which retain the harness-error
path. The failure is logged. The file-size limit is reported in the status line
as `file size limit exceeded` whether the parent sees `SIGXFSZ` or the shell
converts it to exit code 153. Process-limit bites are detected from fork
failure output, reported as `process limit exceeded` in the status line with
exit code 1, and logged; the status line and `bash` tool description carry the
active limits so the model and user see them at the point they bite. On hosts
whose account already exceeds `RLIMIT_NPROC`, child setup fails closed rather
than raising the limit.

The session scratch ceiling is enforced independently of per-command limits
because the fillable resource is the directory, not any one process: before a
call the host snapshots pre-existing regular files under the layout's scratch
directory, samples total regular-file bytes every 10 ms while the command runs,
checks again after execution, and on breach kills the process group. Cleanup
removes only command-created or command-modified files, largest-first (using
`symlink_metadata`, never following symlinks), until the total is back under
the cap; unchanged pre-existing shared scratch files are preserved, with the
remaining total logged if they alone exceed the cap. Residual overshoot is
bounded by what the command writes between samples and is reclaimed by the
final trim, so the command cannot leave the host volume filled. The logs record
removed bytes and the command status reports `scratch directory limit exceeded`
with exit code 1.

Keyring forwarding starts a scoped D-Bus proxy at sandbox construction; see the
Keyring forwarding section below for the runtime and lifetime contract.

## SSH agent forwarding (opt-in)

- `sandbox.forward_ssh_agent` (default `false`) or the session's `--ssh-agent`
  CLI flag opts in. The flag is a per-session alternative to the config key;
  forwarding is on when either is set. Both surface as build errors when the
  host agent is unusable.
- `sandbox.ssh_agent_socket` (default `none`) selects a dedicated agent socket
  instead of the host `SSH_AUTH_SOCK`. Setting it enables forwarding even when
  `forward_ssh_agent` is false: the explicit socket takes precedence and the
  host environment variable is never consulted, so an explicit path can never
  silently fall back to the host agent. This is the least-privilege lever:
  point it at a dedicated (or filtered) agent that holds only the keys Brokk
  should be able to use, leaving the user's full desktop agent untouched.
- When opted in for the bubblewrap posture, the host `SSH_AUTH_SOCK` is
  validated, then bound read-only into the sandbox at the fixed path
  `/run/brokk/ssh_agent.sock` — a shadow mount on the `/run` tmpfs inside the
  existing `/run/brokk` directory, created before the read-only remount — and
  `SSH_AUTH_SOCK` is set to that path inside the sandbox. The host socket path
  is never exposed as an env value, regardless of where the host agent lives.
- Validation is fail-closed: a missing host `SSH_AUTH_SOCK`, a relative
  resolved path, or a path that exists but is not a Unix socket each abort
  with an actionable error naming the config key and remedies. The same
  checks apply to `sandbox.ssh_agent_socket`; its errors additionally name
  `sandbox.ssh_agent_socket` itself, so an invalid, missing, or non-socket
  explicit path never degrades to automatic `SSH_AUTH_SOCK` forwarding.
- `SSH_AUTH_SOCK` rule: when forwarding is on, an allowlisted host
  `SSH_AUTH_SOCK` cannot override the forwarded fixed path — the allowlist
  entry is dropped before the base environment is assembled. When forwarding
  is off, no `SSH_AUTH_SOCK` is forced in either direction, so the allowlist
  may carry it as it carries any other allowlisted name.
- The unsafe posture ignores the setting: host environment, including any host
  `SSH_AUTH_SOCK`, is inherited naturally.
- Settings saves rebuild the sandbox when `env_allowlist`, `forward_ssh_agent`,
  `ssh_agent_socket`, `forward_keyring`, `keyring_bus_address`,
  `shadow_ssh_config`, `hide_ssh_keys`, or the writable-path set changes —
  each is baked in at construction — so a live config reload can never leave an
  obsolete sandbox behind. Existing subagent tabs keep their spawn-frozen
  sandbox; only the
  main runtime picks up the rebuilt one. The settings pane edits allowlist
  names only, never values; absent host variables are skipped.

## SSH client config shadow (on by default)

OpenSSH refuses config files it does not own (root or the calling user), and
inside the user namespace host-root-owned files appear owned by `nobody` — so
the stock host `/etc/ssh` makes every `ssh`/`git push` in the sandbox fail
with "Bad owner or permissions". The fix is a shadow copy, not an env var:

- At sandbox construction, `create_shadow_etc_ssh` copies `/etc/ssh` into
  `shadow-etc-ssh` under the private session directory as the user, then the
  copy is bound read-only over `/etc/ssh` inside bwrap. The user's `~/.ssh` is
  not bound as-is: it is covered by a tmpfs with regular non-symlinked
  `config`, `known_hosts`, and `*.pub` files shadowed read-only over it (SSH
  key hiding below), so ssh works as if the user were running it.
- Only client-side config is copied; `ssh_host_*key` files are skipped
  (unreadable and unused by a client). Symlinks are materialized as regular
  files — ssh `lstat`s config files and rejects ones it does not own, and the
  stock `ssh_config.d` entries are symlinks into read-only `/usr`.
- The copy is a construction-time snapshot: drift on the host during a
  session is deliberately ignored, and every sandbox rebuild (settings save,
  subagent spawn) refreshes it.
- `sandbox.shadow_ssh_config` (default `true`) disables the copy; ssh then
  fails again inside the sandbox. The unsafe posture ignores the setting —
  the host `/etc/ssh` is already usable there.
- A missing or unreadable `/etc/ssh` aborts the sandbox build fail-closed; a
  missing host `/etc/ssh` directory is a no-op (ssh falls back to built-in
  defaults plus `~/.ssh`).

## SSH key hiding (on by default)

A private key is a credential: possession is identity. Because the bubblewrap
posture binds the host root read-only, sandboxed commands could otherwise read
`~/.ssh/id_*` and exfiltrate it — the top threat for an agent reading untrusted
content. `sandbox.hide_ssh_keys` (default `true`) closes that path:

- Inside the bubblewrap sandbox, a `--tmpfs` is mounted over `$HOME/.ssh`:
  private keys do not exist there at all.
- The non-secret files ssh needs are shadowed read-only over the tmpfs, using
  the same private session-directory shadow area and construction-time copy as
  `shadow-etc-ssh`: `~/.ssh/config`, `~/.ssh/known_hosts`, and `*.pub` public
  keys. Only genuine regular files are copied: entry safety is decided with
  `lstat` and the copy opens the source with `O_NOFOLLOW`, so symlinked and
  other non-regular entries are skipped even when named like a safe SSH file.
  (This differs from `/etc/ssh`, where symlinks are deliberately materialized.)
  Public keys are kept deliberately: they are public by definition and needed
  for commit signing.
- The rationale is the division of labor with SSH-agent forwarding: the agent
  provides authentication as a signing oracle that never exposes key bytes.
  With hiding on, an injected or prompt-compromised agent can still USE the
  forwarded agent to authenticate, but cannot exfiltrate key material.
- Creating keys (`ssh-keygen`) must happen outside the sandbox.
- `sandbox.hide_ssh_keys = false` restores the old behavior — `~/.ssh` bound
  as before, private keys readable — as an escape hatch. Hiding also steps
  aside when a configured writable path covers `~/.ssh` or lies inside it (a
  covering bind shadows the tmpfs; a bind inside it lands over the tmpfs and
  re-exposes the keys), or when the host `HOME` is missing, relative, or
  otherwise unusable, so there is no path a tmpfs could cover.
- A bypass of requested hiding is reported as an `SshKeyHidingWarning`
  (`WritablePath(path)` or `UnusableHome`): sandbox construction logs
  `tracing::warn!`, `Sandbox::ssh_key_hiding_warning()` exposes it, and the
  trust rail renders an `SSH KEY WARNING` card. Disabling hiding explicitly or
  using the unsafe posture is not a bypass warning.
- The covered path is the child's own `$HOME/.ssh`, and `HOME` is pinned to the
  host value it was resolved from, so the tmpfs and the re-binds name one
  directory.
- The unsafe posture is unaffected: no binds, host environment inherited.

## Workspace git hook protection

The workspace is writable by design, including `.git`. A sandboxed command
could otherwise plant an executable hook or repoint `core.hooksPath` at a
directory outside the repository, and that code would run on the next
host-side git operation outside the sandbox. Brokk uses detection rather than
blocking writes: it never changes mounts for this and does not interfere with
legitimate host hook editing or repository tooling.

- Around every `bash` call, `src/git_hooks.rs` snapshots the workspace
  repository's hook machinery: the resolved git directory (including `.git`
  files/`gitdir:` links and linked-worktree `commondir`), the effective
  `core.hooksPath` resolved with git precedence from system config
  (`/etc/gitconfig` or `GIT_CONFIG_SYSTEM`, skipped by
  `GIT_CONFIG_NOSYSTEM`), global config (`GIT_CONFIG_GLOBAL`, or
  `$XDG_CONFIG_HOME/git/config` and `~/.gitconfig`), local
  `config`/`config.worktree`, and `include.path` entries, plus the default
  `hooks/` directory and any directory named by `core.hooksPath` (including
  pre-existing external or workspace-writable directories). Config files are
  read as bounded regular files and parsed as text only; no git command,
  config, FIFO, or hook is executed. Hook
  entries record type, executable bit, size, and content fingerprint; `.sample`
  files are ignored because git never executes them.
- A change to either the hooks directory contents or `core.hooksPath` yields a
  `GitHookWarning` detailing the affected path(s)/config value. The snapshot is
  taken before and after each command, so host edits between commands are not
  attributed to the agent.
- Detection covers both planting/modifying hook code in the repository and
  repointing `core.hooksPath` at an external directory (or planting a hook
  there). It is deliberately advisory: the host files are not blocked, and
  ordinary workspace writes and host hook edits are unaffected.
- The warning is stored in a session-wide `GitHookWarningState` shared across
  `Sandbox` clones, subagents, and settings-driven sandbox rebuilds, returned
  on `BashOutcome::git_hook_warning`, logged with `tracing::warn!`, recorded as
  a session transcript notice plus `AgentEvent::Notice` by the turn engine, and
  rendered on the trust rail as `GIT HOOK WARNING`. A hook planted by a
  subagent therefore reaches the main trust rail.
- `git_hooks.rs` owns unit tests for config parsing, includes, `.git`
  file/gitdir resolution, linked-worktree `commondir`, hooks-path resolution,
  global/system config precedence, and detection of a hook planted in an
  effective global hooks directory.

## Keyring forwarding (opt-in)

- `sandbox.forward_keyring` (default `false`) opts into exposing the host
  session bus's Secret Service to sandboxed commands. This is a broader grant
  than SSH-agent forwarding: it forwards Secret Service access (keyring secrets
  readable by the user), not a single-signing-oracle capability. `gh` and
  other keyring-backed CLIs can use it, but the grant is the Secret Service,
  not "gh support".
- `sandbox.keyring_bus_address` (default `none`) optionally names an explicit
  host `DBUS_SESSION_BUS_ADDRESS` (a reachable `unix:path=/...` Unix socket)
  to proxy. When forwarding is enabled, an explicit address is the sole source
  and is never allowed to fall back to the host environment; an invalid
  override fails sandbox construction rather than silently using
  `DBUS_SESSION_BUS_ADDRESS`. When forwarding is off, this key has no effect
  and adds nothing.
- Scoped-proxy design: the host session bus and its address are never exposed
  directly. Brokk starts a D-Bus proxy listening on a Unix socket under the
  private session directory (`keyring-<n>.sock`, mode `0600`) and
  read-only-binds it at the fixed in-sandbox path `/run/brokk/dbus.sock`
  (`SANDBOX_KEYRING`). The
  bind is created on the `/run` tmpfs before `--remount-ro`, and inside the
  sandbox the environment forces
  `DBUS_SESSION_BUS_ADDRESS=unix:path=/run/brokk/dbus.sock`. The proxy handles
  D-Bus authentication/`Hello`/`AddMatch`/`RemoveMatch` itself and forwards
  only `org.freedesktop.secrets` traffic under `/org/freedesktop/secrets`
  (Secret Service interfaces plus `org.freedesktop.DBus.Properties`,
  `Introspectable`, and `Peer`); other calls get `AccessDenied`. Relayed
  signals must pass Secret Service path/interface scoping and sender
  verification against the Secret Service owner's unique bus name. Message
  arguments, secrets, and credentials are never logged or included in errors.
- `DBUS_SESSION_BUS_ADDRESS` rule: when forwarding is on, an allowlisted host
  `DBUS_SESSION_BUS_ADDRESS` cannot override or leak past the forwarded fixed
  path — the allowlist entry is dropped before the base environment is
  assembled. When forwarding is off, no proxy, mount, or
  `DBUS_SESSION_BUS_ADDRESS` is added; an allowlisted value is handled like
  any other allowlisted name.
- Validation is fail-closed, including a reachability probe: the address must
  use a supported `unix:path` form, be absolute, name an existing Unix socket,
  and accept a connection. Host-environment source errors name
  `sandbox.forward_keyring` and list remedies (set `sandbox.keyring_bus_address`,
  export a valid `DBUS_SESSION_BUS_ADDRESS` on the host, or disable
  forwarding). Explicit-override errors name `sandbox.keyring_bus_address`
  with fix-or-unset remedies, and never fall back to the host environment. The
  unsafe posture ignores the setting: host environment is inherited naturally,
  so forwarding is never claimed there.
- Forwarding is baked in at sandbox construction. Constructing a sandbox with
  forwarding on starts the proxy task and therefore requires an entered tokio
  runtime (`src/main.rs` enters its runtime before building the sandbox). The
  sandbox owns a refcounted handle to the proxy: clones of that one sandbox
  (for example via `with_socket_override`, or a spawn-frozen clone retained by
  a tab) share the proxy's lifetime, and it shuts down and removes its socket
  when the last clone drops. Separately constructed sandboxes — including each
  subagent's own `Sandbox::with_posture` — start their own proxy. Settings
  saves rebuild the main sandbox when `forward_keyring`,
  `keyring_bus_address`, or the other construction-baked sandbox fields change,
  so an obsolete proxy is shut down once no clone still holds it.
- Trust rail and settings: the trust rail's `TrustInfo` is derived from live
  sources on every read. `keyring_forwarding`, `ssh_forwarding`,
  `ssh_key_warning`, and `git_hook_warning` come from the live sandbox
  (`forwards_keyring()`, `forwards_ssh_agent()`,
  `ssh_key_hiding_warning()`, `git_hook_warning()`) and `writable_paths` from
  `sandbox.writable().all()`, so after a settings save rebuilds the sandbox
  the rail cannot disagree with the mounts, warnings, or writable paths. The
  posture line names `KEYRING` only when active (`BUBBLEWRAP + KEYRING`,
  `BUBBLEWRAP + SSH/KEYRING`), the description adds
  `Keyring: Secret Service proxied.`, and the unsafe posture never claims it.
  The settings pane has a keyring toggle whose value describes the grant as
  Secret Service secrets readable, not `gh` support.
- Diagnostic note (the motivating case): in a sandboxed session without
  keyring forwarding, `gh` cannot reach the session bus and reports
  `The token in default is invalid / HTTP 401 — re-authenticate` even when the
  token is fine. An empty credential surfaces as GitHub's auth error, not as a
  keyring error. In sandboxed sessions, `gh` auth failures usually mean the
  session bus is not reachable; re-running `gh auth login` will not help and is
  not the fix. Enable keyring forwarding for the session, or provide a token
  through environment/config as appropriate.

## bash.rs

```rust
pub fn tool_definition() -> serde_json::Value; // { command: string, description: string, timeout?: integer }
pub fn tool() -> &'static ToolDefinition;      // static definition built once

pub struct BashCall {
    pub command: String,
    pub description: String,
    pub timeout: Option<u64>,
}
impl BashCall {
    pub fn new(
        command: impl Into<String>,
        description: impl Into<String>,
        timeout: Option<u64>,
    ) -> Self;
    pub fn effective_timeout_secs(&self) -> u64; // default 120, clamp 1..=86_400
}

pub struct BashOutcome {
    pub exit_code: Option<i32>,   // None when killed by a signal Brokk did not send
    pub signal: Option<i32>,
    pub output: String,           // inline text or pointer text shown to model
    pub inline: bool,
    pub path: Option<PathBuf>,    // capture file (written for every call)
    pub bytes: u64,               // bytes written to the capture file (<= 64 MiB)
    pub lines: u64,               // newline count; a trailing partial line is not counted
    pub truncated: bool,          // 64 MiB capture cap hit
    pub timed_out: bool,          // killed at its timeout; exit_code is Some(124)
    pub interrupted: bool,        // killed by Esc; exit_code is Some(124)
    pub elapsed: Duration,        // wall-clock spawn-to-status/capture duration
    pub git_hook_warning: Option<GitHookWarning>, // hook machinery changed during this call
}

pub async fn execute(
    sandbox: &Sandbox,
    session: &Session,
    call: &BashCall,
    seq: usize,
    cancel: tokio_util::sync::CancellationToken,
) -> crate::error::Result<BashOutcome>;

/// Formats a wall-clock duration for model-facing results, e.g. "0.25s".
pub fn format_elapsed(elapsed: Duration) -> String;

pub const INLINE_CAP_BYTES: usize = 32 * 1024;
pub const CAPTURE_CAP_BYTES: u64 = 64 * 1024 * 1024;
pub const TIMEOUT_EXIT_CODE: i32 = 124;
pub const LIMIT_EXIT_CODE: i32 = 1;

pub fn apply_child_limits(limits: &[ResourceLimit]) -> std::io::Result<()>;
```

The `bash` tool schema requires `description` and carries the writing guidance:
one plain-language sentence in the user's language and active voice, ~5-10
words, saying what the command does without echoing flags, paths, or command
text, with worked examples. Its tool description also states the resource
limits (4,096 processes, 256 MiB per file, 512 MiB shared scratch) so the model
knows the ceilings before a command hits them. Missing model descriptions are
tolerated as `""`; `TranscriptEvent::ToolCall.description` also defaults to
`""` so pre-description transcripts deserialize.

Child setup applies the sandbox's resource limits after process-group setup
and `PR_SET_NO_NEW_PRIVS`: `apply_child_limits` issues each `setrlimit` with
soft equal to hard and returns an error if any fails, which makes the spawn
fail closed. Only a limit-application failure is converted into an inline
command-error `BashOutcome` (exit code `LIMIT_EXIT_CODE`, `error:` text,
logged) so the model sees a failed tool call rather than a harness crash;
other spawn/exec/setup failures retain the pre-existing `Err` path. The session
scratch ceiling is host-monitored during execution (10 ms polling) and checked
after each call against a pre-call snapshot; exceeding it kills the process
group, trims only command-created or command-modified regular files
largest-first without following symlinks (preserving unchanged pre-existing
shared files), logs a warning, and reports `scratch directory limit exceeded`
in the status line. Fork-failure output from the child is reported as
`process limit exceeded`.

Output capture lands at `<session>/output/<seq>.log` through hardened host
state writes: the output root is validated as a real owner-owned directory
(refusing a symlinked root), and the capture file is created new with
`O_NOFOLLOW` and mode `0600` so a planted symlink cannot redirect writes or
overwrite another file.

Inline output keeps the harness-rendered status line first and wraps the
captured content in the canonical untrusted-data frame from
`src/untrusted.rs` (opening marker, explicit not-instruction notice, escaped
body, closing marker; convention and marker table in
`docs/architecture/core-types.md`). Because bash is the model's only tool, this frames
fetched pages, MCP results, and subagent answers at the single interception
point. Pointer text for oversized output carries no untrusted content and stays
unframed.

The child is spawned with `setpgid(0, 0)` and `PR_SET_NO_NEW_PRIVS`; a failure
of either aborts the spawn rather than running an unhardened child. Both postures
set no-new-privs, since it refuses only privilege *elevation* and cannot reduce
privileges the user already holds, and it survives every later `execve`, so one
call covers the whole spawned tree.

Multiple calls in one model response (one agent turn) are executed
sequentially by the turn engine (`src/turn.rs`). The transcript records the exact `BashOutcome`
content returned to the model.
