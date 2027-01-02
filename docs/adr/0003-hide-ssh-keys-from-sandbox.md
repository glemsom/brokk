# 3. Hide SSH keys from the sandbox

Date: 2026-12-31
Status: accepted

## Context

The bubblewrap posture binds the host root read-only into the sandbox so
system libraries and tools stay usable. That bind also made `~/.ssh/id_*`
readable by any sandboxed command. For an autonomous agent reading untrusted
content, exfiltration is the top threat: a prompt-injected instruction in a
fetched page, a dependency's README, or a tool's output can direct the agent
to read a private key and send it somewhere. A private key is not ordinary
data — it is a credential, and possession is identity. Reading one does not
merely leak information; it hands over the identity itself, permanently, with
no revocation path short of replacing the key.

The sandbox already had the right authentication mechanism: SSH-agent
forwarding (opt-in, `sandbox.forward_ssh_agent` / `--ssh-agent`) exposes the
host agent at a fixed socket path. An agent forward lets a sandboxed ssh or
`git push` authenticate as a *signing oracle* — the agent performs the
signature and the key bytes never leave it. With a private key readable from
the read-only root bind, though, that capability was strictly weaker than what
it replaced: an injected agent could simply `cat ~/.ssh/id_ed25519` and never
need the oracle.

## Decision

Hide the keys by default: `sandbox.hide_ssh_keys` (default `true`).

- Inside the sandbox, a `--tmpfs` is mounted over `$HOME/.ssh`, so private keys
  do not exist there at all.
- The non-secret files ssh needs to work are shadowed read-only over the
  tmpfs, mirroring the existing `shadow-etc-ssh` pattern: `~/.ssh/config`,
  `~/.ssh/known_hosts`, and `*.pub` public keys are copied into the
  harness-private session-directory shadow area (not writable from the
  sandbox) at construction and bound read-only. Only genuine regular files
  are copied: entry safety is decided without following symlinks and the
  source is opened with `O_NOFOLLOW`, so symlinked and other non-regular
  entries are skipped even when named like a safe SSH file. Public keys
  are kept deliberately — they are public by definition and needed for commit
  signing.
- With hiding on, authentication proceeds through the forwarded agent, the
  only path to key material; an injected or prompt-compromised agent can still
  USE the forwarded agent to authenticate, but cannot exfiltrate key bytes.
- Creating keys (`ssh-keygen`) must happen outside the sandbox.
- `sandbox.hide_ssh_keys = false` restores the old behavior — `~/.ssh` bound
  as before — as an escape hatch.
- The unsafe posture (`--yolo-unsafe`) is unaffected: it makes no binds and
  inherits the host environment, so hiding has nothing to hide.

## Why not bind `~/.ssh` read-only and only skip private keys

File-level filtering of a user-owned directory is a denylist: new key files,
backups, `*.bak`, editor swap files, and anything else under `~/.ssh` fall
through. A tmpfs over the directory is an allowlist by construction — nothing
exists except what the shadow deliberately copies in.

## Why not require opt-in agent forwarding for ssh in the sandbox

Hiding the keys and forcing agent use would make `ssh`/`git push` fail for
every user who has never enabled forwarding, for a capability most sessions do
not need. The default only removes the exfiltration path; users who want
in-sandbox authentication turn forwarding on. The two settings compose without
either being mandatory.

## Consequences

- Key-creating and key-copying workflows (`ssh-keygen`, copying keys into the
  sandbox, tools that materialize key files under `$HOME/.ssh`) must run
  outside the sandbox.
- Public keys remain visible inside the sandbox by design; only private key
  material is hidden.
- `sandbox.hide_ssh_keys = false` restores the pre-change behavior for users
  who depend on the old layout.
- When hiding is requested but bypassed (a writable path covers `~/.ssh` or
  lies inside it, or host `HOME` is unusable), Brokk logs a warning at startup
  and surfaces it in the trust rail's `SSH KEY WARNING` card, naming the
  offending path, without changing the on-by-default requirement. A path inside
  `~/.ssh` is a bypass too: its bind would land over the covering tmpfs and
  re-expose the keys.
- The unsafe posture is unchanged: no binds, host environment inherited.
- SSH-agent forwarding remains the sole in-sandbox path to key material, and
  its fail-closed validation contract now carries the exfiltration guarantee,
  not just availability.
