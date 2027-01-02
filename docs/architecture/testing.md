# Testing seams

Automated testing seams and what CI covers.

- `brokk` CLI startup/help/non-TTY/malformed-config paths via `assert_cmd`.
- `brokk ctl` CLI via `assert_cmd` (exit codes, method list, skill activation
  payload snapshot).
- `brokk mcp` CLI via `assert_cmd` against the real `CtlServer` + shared
  `McpManager` + fixture stdio MCP server script (`tests/fixtures/mcp_server.py`):
  call/list/describe (including per-server list, one-line summaries with no
  full schema in `list`, full schemas in `describe`, lazy spawn and connection
  reuse, unavailable server listing/describe), JSON stdin and empty stdin,
  exit codes 0–4, binary block normalization under the session `mcp/`
  artifact directory, client-kill
  and timeout cancellation
  observed by the fixture, server crash/respawn and failed spawn containment,
  `isError`, `env_from` resolution without secret leakage, sampling decline,
  stateless operation with a broken config, and workspace `.mcp.json` tests
  (`tests/mcp_workspace.rs`): toggle off ignores even malformed files and
  never spawns, toggle on provenance in list/initial context, user collision
  precedence with visible/logged shadowing, literal-env/no-host-inheritance/
  no-`${VAR}` hardening, invalid entry statuses, and settings-save
  reconfiguration.
- Streamable HTTP transport via `tests/mcp_http.rs` against a loopback stub
  bound to `127.0.0.1:0` (no external network): call/list/describe over JSON
  and SSE responses, session-id and protocol-header propagation, bearer header
  presence without token leakage, missing-token/401 secret-free failures, HTTP
  refusal containment, timeout and client-kill cancellation, SSE
  `tools/list_changed` delivery, server-request decline, and HTTP config
  validation naming the offending server.
- bash execution/output capture (inline boundary, pointer, 64 MiB cap), git-hook
  detection for planted hooks and external `core.hooksPath` repointing
  (including real bwrap smoke where user namespaces are available and
  non-warning checks for ordinary writes and host hook edits), shared
  subagent-to-main hook warning state, global/system config resolution and
  includes, plus resource limits: child-setup rejects an unappliable
  `setrlimit` and reports it as a model-visible command error, process/file-size
  ceilings apply in the child, process-storm fork failures are reported as a
  process-limit bite (including real-bwrap attack coverage where namespaces are
  available), scratch ceiling is monitored, stopped, trimmed to command-created
  files with pre-existing shared files preserved, reported, and covered by
  real-bwrap smoke tests.
- sandbox argv and real bwrap runs where available, including session-layout
  containment (private session root masked, artifact roots read-only, socket
  inaccessible for unlink/replace, `/tmp` scratch ordered before paths under
  `/tmp` while ordinary writable order stays workspace/extras then `/tmp`),
  SSH key-hiding bypass warnings for writable `~/.ssh` coverage or
  descendants (checked in both directions) or unusable `HOME`, with the trust
  rail's live warning agreeing with the sandbox's hiding posture, and refusal
  of symlinked or non-regular entries in the `~/.ssh` shadow (both shadow
  contents and a real-sandbox read probe).
- hardened host state writes (`tests/state_writes.rs` plus working-context,
  session, bash, attachment, and MCP tests): owner-only `0600` creation, no
  temp artifacts, symlink and non-regular target refusal without touching
  victims, symlinked artifact-root refusal, atomic rename, and transcript
  append refusal.
- compaction and maintenance seams: summary-input total budget and priority
  truncation across triggers, marker escaping/untrusted summary framing,
  refusal detection with Markdown headings, harness-owned contract bookkeeping
  through trim/compaction/resume/last-good recovery/rollback, small-window
  actionable errors before cut planning, coalesced backoff skip events, and
  calibrated estimate effects on triggers/savings/backoff and persisted state
  plus reset on provider/wire/model/base-URL change.
- provider error credential redaction across HTTP snippets, chat/responses
  errors, stream collector turn/summary failures, and maintenance failure
  reasons.
- markdown image root restriction (workspace/session/attachment acceptance,
  including in-root `file://`; outside paths, traversal, symlink escapes,
  remote-host `file://`, other URL schemes, and remote rejection).
- prompt single-pass rendering/sanitisation and trust-tier snapshots; settings
  workspace `.mcp.json` confirmation warning snapshots and cancel/confirm
  behavior; trust-rail SSH key-hiding warning rendering/snapshot; `.mcp.json`
  consent warning in README/architecture docs.
- D-Bus proxy behavior against an in-process fake host bus
  (`src/dbus_proxy.rs` tests): auth/Hello/AddMatch handling, Secret Service
  confinement and denial of out-of-scope calls or bus plumbing, no secret
  leakage in errors, and socket cleanup.
- keyring sandbox construction and clone behavior (`src/sandbox.rs` tests):
  default-off adds no mount/env/proxy, explicit vs. host bus resolution and
  fail-closed validation/reachability errors naming config keys, fixed
  in-sandbox path/ro-bind ordering/forced env, allowlist non-override,
  unsafe-posture ignore, and clone/mount/argv retention across
  `with_socket_override` (including proxy lifetime across clones).
- keyring settings rebuild and failure cleanup (`src/tui/controller_tests.rs` tests):
  rebuilding the sandbox when either keyring field changes, old-proxy lifetime
  for a frozen clone, socket cleanup when disabled, and failed resolution
  reporting without persisting.
- provider adapters against fixture SSE events.
- prompt renderer snapshots and hostile dynamic-value tests.
- skill loader (collision, malformed, explicit refresh, frozen picker catalog,
  mid-session skill exclusion, active-contract survival, trust labels,
  activation kind).
- TUI frames via `ratatui::backend::TestBackend` + insta.
- Tab closing through every surface: `Ctrl+W`, the palette, mission-control
  `x`/`Delete`, card close affordances, and close-all-finished; running-tab
  settle/cancel lifecycle, left-neighbour activation, and main-tab protection.
  Auto-close covers all three config modes, inactive and deferred active tabs,
  follow-up cancellation, queued turns, failed/cancelled turns, and toast
  fallback to main.
- Degradation regressions: resolved `PixelMode` gate across controller, inline
  image, and effects surfaces, capability-driven pixel resolution and panic-state
  sync, always-on color/mouse setup and restore, startup graphics-fallback
  warning, notification gating/rate limiting, image culling/cache reuse, overlay
  chrome replacement/restore, and cleanup idempotence (including no graphics
  escape on a text-only profile).
- devbox configuration and toolchain pinning.

Manual real-terminal acceptance lives in `docs/kitty-smoke.md`; CI cannot verify
actual Kitty/Ghostty compositing.
