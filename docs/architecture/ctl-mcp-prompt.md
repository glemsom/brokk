# Control plane, MCP, prompt, and skills

`brokk ctl`/subagents, the MCP bridge, the system prompt, skills, and project instructions.

## ctl and subagents

- Socket `<session-dir>/brokk.sock`, 0600, newline-delimited JSON, envelope
  `{"v":1,"method":"...","params":{...}}`, reply
  `{"v":1,"ok":true,"result":...}` or `{"v":1,"ok":false,"error":"..."}`.
  The server accepts one request per connection and rejects connections from a
  different uid. Each accepted peer is classified as host- or
  sandbox-originated from kernel evidence only: the `SO_PEERCRED` peer pid's
  `/proc/<pid>/ns/user` is compared with the server's own user namespace, so
  environment, working directory, and request fields cannot influence it.
  Accepted callers are logged with their origin and recorded in the
  session-wide `ControlPlaneObserver`; the trust rail's `CONTROL PLANE` card
  (`rail:control`) reports the latest caller's origin, method, and counts. The
  private session directory is masked from the sandbox, with
  only the socket exposed as a read-only file bind over a read-only parent
  mount, so sandboxed clients can connect but cannot unlink or replace it.
- Host-privileged methods are gated for non-host peers. `open_in_browser`,
  `mcp_call`, `mcp_list`, `mcp_describe`, and `subagent_spawn` require explicit
  user confirmation when the caller is sandbox-originated or unclassified and
  their independent `ApprovalConfig` toggle is off, evaluated live from the
  shared config in the gate. `open_in_browser` and `mcp_call` default off;
  `mcp_list`/`mcp_describe` and `subagent_spawn` default on. The
  TUI modal shows method, calling session name/id, and the affected
  server/tool, browser target, or subagent name/prompt preview, with the key
  hints pinned in the footer so wrapped detail cannot clip them; on tiny
  terminals the modal degrades to the viewport instead of becoming an invisible
  input owner. Denial, headless/unavailable UI, and prompt closure are method
  errors (exit 1) that name the method and reason; a call whose approval toggle
  is off is never auto-approved. Routine in-sandbox methods (`skill`, `compact`,
  `subagent_wait`, `subagent_status`) remain ungated. Host-originated callers
  take the unchanged path with no prompt and no response-shape changes. The TUI
  and the host-owned approval settings are the only approval sources; there is
  no protocol field or environment/cwd signal a caller can supply to claim host
  origin.
- Exit codes: 0 ok, 1 method error (stderr), 2 bad usage, 3 unreachable;
  `brokk mcp` adds 4 for unknown server/tool. Errors that should map to exit 4
  carry the additive response field `"error_kind":"not_found"`; ordinary
  method errors keep the original envelope unchanged.
- `brokk ctl --list` and `--help` self-document.
- Methods: `open_in_browser`, `subagent` (spawn/wait/status), `skill`,
  `compact`, plus the MCP bridge methods `mcp_call`, `mcp_list`, `mcp_describe`.
  `open_in_browser` accepts only an `http`/`https` URL or a canonical regular
  `.html`/`.htm` document with HTML-looking content under the workspace,
  session, or temp directory roots; it rejects other paths, symlink escapes,
  non-HTML files, and arbitrary `file://` URLs. `HostCtl` is constructed with
  those roots (main and each subagent get their own), so a sandboxed model
  cannot use the host opener to launch arbitrary desktop apps on arbitrary host
  files (for example `file:///etc/passwd` in a text editor) while HTML report
  display still works. Sandbox-originated and unclassified callers still need
  user confirmation before the host opener runs; host-terminal calls do not.
- Desktop notifications are deliberately *not* a method. They are harness
  effects (the `TerminalChrome` OSC 9 path above), so a turn or subagent
  completion reaching a user who has looked away needs no model cooperation and
  no host-side D-Bus client.
- The server cancels an in-flight handler future when the client disconnects
  (drops the future without replying), so killing `brokk mcp call` sends MCP
  `notifications/cancelled` for the in-flight request id and leaves the
  connection usable for subsequent calls.
- `SubagentManagerParams.handler_factory: Arc<dyn Fn(&Session) -> Arc<dyn CtlHandler> + Send + Sync>`
  builds a base handler bound to each subagent's own `Session` (so `brokk ctl
  skill` records in that subagent's transcript and uses that subagent's
  activation set, and `brokk ctl compact` targets that subagent's tab);
  `DepthLimited` wraps it. The main handler is `SubagentCtl` (owning subagent
  methods) wrapping a base of `McpCtl(SkillCtl(CompactCtl(HostCtl)))`; the
  per-subagent factory builds the
  same `McpCtl(SkillCtl(CompactCtl(HostCtl)))` chain bound to that subagent's
  `Session`, with the *same* `Arc<McpManager>` as main. Each `McpCtl` supplies
  only its calling session's temp directory for binary normalization while
  reusing the shared manager's connections. `SkillCtl`, `CompactCtl`,
  `DepthLimited`, and `SubagentCtl` all forward the MCP methods so subagent
  sockets reach the shared manager without bypassing the depth cap.
  Main and subagent `SkillCtl` handlers each carry a notifier tagged with their
  session id, feeding the TUI's per-tab skills; each `CompactCtl` carries its
  session id and forwards `compact` over the shared TUI request channel. The
  shell routes a request to the tab owning that session id and replies only
  after the compaction's `Done` is applied: `{"compacted": true, "notice":
  "<notice>"}` on success, or a clean method error for a busy tab, refused or
  failed summary, edit-won race, or a tab closed before completion. Completion
  errors are rendered/statused once in the owning tab and delivered once to the
  reply. `brokk ctl compact` prints the notice on success and exits 1 on the
  method error. Each subagent session has its own activation set, so main and
  subagent activations never leak into each other.
- Each subagent gets its own `Session` (own private session directory,
  read-only artifact roots, and socket) whose layout shares the parent
  session's scratch directory at `/tmp`, a config snapshot, and a rendered
  system prompt/sandbox taken at spawn time, so later main-agent settings
  changes do not leak into running or follow-up subagent turns. `SubagentManagerParams.skills` shares the TUI's live `SkillLoader`:
  each spawn reads the current catalog for its initial context, while existing
  subagent runtimes in TUI tabs receive the explicitly refreshed catalog through
  `set_skill_catalog` and deliver an independent update note at their next turn
  boundary. Likewise, live main and subagent runtimes receive MCP catalog
  refreshes through `set_mcp_catalog`; each spawn also reads the shared MCP
  manager's cached last-probed catalog snapshot (`catalog_snapshot_text()`,
  the same `McpCatalog::render()` path as main) for its initial context, so a
  subagent spawned after a settings save/workspace-toggle reconfigure and
  catalog refresh sees the updated resolution and catalog, and a toggle-off
  spawn sees the explicit no-servers-enabled note. `SubagentManagerParams`
  carries the shared `Arc<McpManager>` (`mcp_manager: Option<...>`) plus a
  static `mcp_catalog` fallback for tests/consumers without a manager (used
  before the first probe as well). The server for a subagent's socket rejects
  `subagent` (depth 1). At most `subagent_max_concurrent_jobs` (default 4) run
  in parallel.
- `subagent --name <title> --prompt <p>` lets the model supply a short
  user-facing job title; `--name` requires `--prompt` and is omitted from the
  wire params when absent. The manager normalizes a supplied title (first
  non-empty line, control characters stripped, trimmed, capped at 40 chars with
  an ellipsis) and falls back to `derive_name` (first four prompt words) when it
  is missing or blank. The resolved name is fixed at spawn and used by tabs,
  mission cards, toasts, notifications, and status output.
- `subagent --wait` blocks up to the bash call timeout; Esc kills the wait,
  not the job. A failed job's wait is a method error (exit 1) carrying the
  failure message, never a successful empty answer.

## MCP bridge

- `brokk mcp` is a stateless client like `brokk ctl`: it loads no config,
  creates no session or sandbox, reads `BROKK_SOCK`, and works inside
  Bubblewrap with only the session socket.
- CLI:
  - `brokk mcp call <server> <tool>` reads one JSON object from stdin
    (empty/whitespace stdin means `{}`); invalid JSON or a non-object is bad
    usage (exit 2). It prints exactly one normalized JSON value to stdout.
  - `brokk mcp list [--server <name>]` prints `{"servers":[...]}` with name,
    transport, provenance (`user` or `workspace, untrusted`), availability,
    error, optional `shadowed_workspace` marker on a winning user entry, and
    compact tool summaries (tool name plus a one-line description). A shadowed
    workspace collision also emits an explicit unavailable
    `workspace, untrusted` entry with a `shadowed by user-configured server`
    reason. Full input schemas are never printed by `list`. `--server <name>` restricts to one configured
    server; an unknown server is exit 4. Server spawn/list failures mark that
    server unavailable with an error reason without failing `list` (exit 0).
  - `brokk mcp describe <server> [tool]` prints full tool definitions (or one
    tool) with descriptions and JSON input schemas from live `tools/list`.
    An unavailable server is a method error (exit 1), never a panic; an
    unknown server or tool is exit 4.
  - `brokk mcp --help` and `--list` document commands and exit codes.
- Exit codes: `0` ok; `1` MCP protocol/transport error, timeout, unavailable
  server, or tool `isError` (message on stderr); `2` bad usage; `3` harness
  unreachable (missing/nonexistent socket/transport failure); `4` unknown
  server or tool with an actionable stderr hint pointing at `brokk mcp list` /
  `describe`.
- Wire methods: `mcp_call {server,tool,arguments}`, `mcp_list {server?}`, and
  `mcp_describe {server,tool?}`. `McpCtl` wraps the other ctl handlers per
  session (supplying that session's temp directory) while main and subagents
  share one `Arc<McpManager>`; `SkillCtl`, `CompactCtl`, `DepthLimited`, and
  `SubagentCtl` delegate the MCP methods. Each session keeps its own socket,
  private session directory with a read-only-exposed artifact root (binary
  normalization lands under that session's `mcp/`), activation set, and
  runtime state; the shared manager owns the
  server connections, so calling the same server from main and subagent
  sockets reuses one live connection/process instead of spawning a duplicate
  and applies the same user/workspace trust resolution to both. A shared
  server that is unavailable, crashes, times out, or returns a tool/JSON-RPC
  error reports that failure normally on whichever socket called it (method
  error / `brokk mcp` exit 1) and never affects unrelated sessions or servers;
  the next call can reconnect without impacting other servers.
- Server lifecycle: stdio servers spawn lazily and HTTP servers connect lazily
  on first `list`/`describe`/`call`, then stay connected for the host session.
  Spawn/connect failure, process crash/EOF, HTTP refusal/error status, or a
  timeout is reported as unavailable/protocol error and never panics; a dead
  connection is replaced on the next call. `list` reports each server's actual
  `transport` (`"stdio"` or `"http"`, or `"unknown"` for an invalid entry).
  Resolution combines user servers and, when enabled, workspace `.mcp.json`
  entries; user servers win collisions and the shadowed workspace entry is
  exposed both through `McpManager::resolved_servers()` (`shadowed_workspace`
  on the winner, `shadowed_by_user` on the explicit unavailable workspace
  entry) and as an explicit unavailable entry in listings, catalog headers,
  and the trust rail. The manager stores the workspace root and exposes
  construction and staged replacement seams (`from_config_with_workspace`,
  `prepare_reconfigure_with_workspace` + `apply_prepared_reconfigure`,
  `reconfigure_with_workspace`) plus the `tools/list_changed` notification
  stream. Notifications are published on a
  watch channel (`McpManager::subscribe_list_changed() ->
  watch::Receiver<McpListChangedEvent>`, with a generation and originating
  server) so a notification arriving while a consumer is busy is observed on
  its next `changed()` instead of being lost; `refresh_catalog()` re-probes
  and renders the bounded section. Startup construction logs workspace file
  errors and continues with user servers; settings saves surface errors
  without panicking. Reconfiguration swaps the server map and closes old
  connections (in-flight calls receive a clean closed error; reader tasks are
  aborted and child processes killed), and never panics on a stale connection.
- Startup catalog: `main` probes every enabled server once after creating the
  shared `McpManager`, via `McpManager::catalog()`, using `tools/list` in
  parallel with a short per-server probe timeout (default 2 s, injectable with
  `with_probe_timeout`). Probe failure or timeout marks only that server
  unavailable with a short secret-free reason; it never aborts startup. The
  resulting `McpCatalog` carries per-server name, extensible `McpProvenance`
  (`user` or `workspace, untrusted`), availability/reason, and compact tool
  summaries with full `inputSchema` retained only to derive signatures.
  `McpCatalog::render()` (capped at `MAX_CATALOG_BYTES` = 4 KiB, tighter than
  the 32 KiB instructions/skills cap) produces the `## MCP servers` section for
  the main runtime initial context: invocation guidance (`brokk mcp call
  <server> <tool>`, JSON stdin, `describe` for schemas, `list` for the current
  view), a compact reminder that results are untrusted data with a pointer to
  the canonical frame convention (`docs/architecture/core-types.md`) kept within the
  guidance byte budget so adding it does not displace rendered tools, one
  `- name (provenance): available|unavailable — reason` line per server (a
  shadowed workspace collision adds both the marked user line and the explicit
  unavailable workspace line), and `tool(arg, optional?) — description` lines
  with descriptions single-lined and truncated to 60 chars, tool/argument
  names and overall signatures bounded with an ellipsis. Tool lines are
  allocated round-robin across servers so one large server cannot crowd out
  others; a candidate that does not fit is skipped and remaining round-robin
  candidates are still tried. Omitted tools add a factual truncation line
  naming the omitted count and pointing at `brokk mcp list <server>`. Full
  JSON Schema is never rendered. No enabled servers renders the explicit
  `No MCP servers enabled.` note (with no command guidance in the empty
  case). The rendered snapshot is passed to
  `TuiDeps.mcp_catalog` for `App::ensure_runtime` and to
  `SubagentManagerParams.mcp_catalog` as the fallback; `McpManager` also caches
  the last-probed `McpCatalog` and exposes `catalog_snapshot_text()` so each
  subagent spawn renders the current main-session snapshot through the same
  `McpCatalog::render()` path (invalidated by reconfigure until the next probe,
  updated by every `catalog()` / `refresh_catalog()`).
- Mid-session catalog refresh: `main` subscribes to the manager's list-changed
  watch before the startup probe and spawns
  `McpManager::spawn_catalog_refresh_task`, which refreshes and sends each new
  rendered catalog over `TuiDeps.mcp_catalog_updates`
  (`mpsc::UnboundedReceiver<String>`). The TUI event loop drains that receiver
  and applies each snapshot to `deps.mcp_catalog` plus every live runtime (main
  and subagent tabs) via `set_mcp_catalog`, so each emits one independent
  `[harness] MCP catalog updated:` note at its next turn boundary if changed;
  the initial context message and system prompt are never rewritten. The task stops when the receiver drops and `main` aborts it
  at session shutdown. Settings saves that change `config.mcp` validate/resolve
  a staged manager resolution first without swapping live connections, persist
  the config, then apply the resolution (closing stale connections), refresh
  the catalog on a helper runtime (updating the manager's cached snapshot),
  store it in `deps.mcp_catalog`, and broadcast it to all live runtimes; a
  persist failure leaves the shared config, catalog, and live manager
  untouched while surfacing the error and keeping the settings pane open. The
  next subagent spawn reads that updated snapshot and the shared manager's new
  workspace/toggle resolution. Refresh/probe failures become unavailable server
  entries and never panic the session.
- Transports: stdio uses newline-delimited JSON-RPC 2.0 over stdin/stdout.
  User-config children receive only a fixed base environment plus `env_from`
  host resolution; workspace children receive no host environment at all, only
  the literal `.mcp.json` `env` map. Stderr is drained and discarded.
  Streamable HTTP POSTs JSON-RPC to `url` with
  `Content-Type: application/json` and `Accept: application/json,
  text/event-stream`, handles both JSON and SSE responses, forwards
  notifications/server requests from SSE, and matches response ids. The
  `Mcp-Session-Id` returned by `initialize` and the negotiated
  `MCP-Protocol-Version` header are sent on subsequent requests. The optional
  bearer token is resolved on the host from `bearer_token_env` and attached as
  `Authorization: Bearer <token>`; it is held only in a sensitive header value
  and never appears in sandbox env, stdout, stderr, errors, logs, or
  transcripts. Missing env vars and 401/403 responses are secret-free
  unavailable errors. Each POST runs independently so cancellation
  notifications overtake a long in-flight request; a failed notification POST
  (including cancellation) is contained and never tears down the connection or
  fails unrelated pending calls.
- Protocol: the client sends `initialize` (protocol version `2025-03-26`,
  client info `brokk`), `notifications/initialized`, `tools/list` (following
  `nextCursor`), and `tools/call`. Server `sampling/createMessage`,
  `elicitation/create`, and any other server-initiated request are declined
  with a JSON-RPC error (`-32601`); unknown notifications are ignored across
  both transports.
- Cancellation/timeout: every request has a per-call timeout (default 30 s,
  overridden per server by `timeout_secs`, and injectable on `McpManager` via
  `with_timeout`/`with_probe_timeout` for tests; there are no timeout
  environment variables). The startup catalog probe uses the configured probe
  timeout capped by any per-server timeout. Dropping or timing out an in-flight
  request sends `notifications/cancelled` with its `requestId`, removes the
  pending entry, and keeps the connection alive.
- Result normalization: `tools/call` results keep `content` text blocks,
  `structuredContent`, and other fields as JSON. Image/audio `data` base64 and
  `resource.blob` base64 are decoded and written under `<session>/mcp/`
  (unique filename with a MIME-derived extension) and replaced by a `"path"`
  field; raw base64 is never printed. Invalid base64 or malformed content is a
  method error that does not echo the payload. `isError: true` always becomes
  a method error on stderr (exit 1), regardless of its text; only JSON-RPC
  unknown-tool errors map to exit 4.
- Security: user config is the trust boundary for user MCP servers. Stdio
  children receive a fixed base environment (`PATH`, `HOME`, user/locale/temp
  vars) plus only the host variables named in `env_from`; env values and
  server stderr are never included in output, errors, or logs. HTTP bearer
  tokens are resolved only on the host from the named `bearer_token_env`
  variable and never enter sandbox env or command output; URL userinfo is
  rejected and transport errors redact URL secrets. Unknown server/tool errors
  and config errors are secret-free. Workspace `.mcp.json` servers are
  untrusted: off by default, labeled `workspace, untrusted` everywhere, run
  without host environment inheritance or `${VAR}` expansion, never receive
  host bearer tokens, cannot override user servers of the same name, and fail
  per-entry as unavailable servers rather than aborting the session. A
  shadowed workspace collision is reported as an explicit unavailable
  workspace entry in listings, catalog, and trust metadata while the user
  server stays callable. The
  settings overlay's MCP master toggle persists to `[mcp] enabled` (turning it
  off disables all configured and workspace servers and marks the `.mcp.json`
  row inactive), and its `.mcp.json` toggle persists to `[mcp] workspace_servers`
  (inert while MCP is off). Turning workspace servers on from off shows an
  explicit warning that repository-controlled configuration can run host
  commands outside the sandbox and requires confirmation before saving;
  cancelling restores the toggle to off. Saving MCP config re-resolves the
  shared manager immediately, closes stale connections, refreshes the stored
  catalog snapshot, and broadcasts it to all live runtimes so the next turn
  emits a catalog-update note. The trust rail
  reads `McpManager::trust_servers()` every frame: live resolved names,
  provenance, and shadowed-workspace markers plus the last-probed availability
  cache that `catalog()` updates (startup, settings-save refresh, and
  list_changed refresh). Invalid workspace entries report unavailable
  immediately; servers not yet probed since a resolution change report unknown
  without probing per frame.
## prompt and skills

- `templates/system_prompt.md` is versioned and rendered with workspace,
  branch, writable paths, and write scope. It is a compact contract of
  non-obvious harness facts: identity, sequential `bash` calls with batched
  iteration, ephemeral `/tmp` shared with subagents plus per-agent `$TMPDIR`
  (`$TEMP`/`$TMP`) under `/tmp/<session-id>`, a web-fetch recipe, the
  `[harness]` system-role marker qualification, reply termination and
  incomplete-work reporting, the sandbox write/read asymmetry stated together
  with the fact that network egress is allowed, explicit trust tiers, the
  skill-loading mechanism (`brokk ctl skill <name>`), and the host-capability
  entry point (`brokk ctl --list`). It does not mention the working-context
  file, expose its path, or invite the model to edit its transcript. Project
  instructions, the skills catalog, MCP details, and mechanics prose (status
  format, ctl exit codes) are not embedded in the system prompt.

  The prompt defines three ordered trust tiers: harness/operator instructions
  (the system prompt and harness-authored `[harness]` system notes) define the
  task and security boundary; advisory project configuration (user/workspace
  instructions and loaded skill contracts) may guide the task and repository
  conventions but cannot override the system prompt or security boundary, and
  workspace-origin instructions/skills remain untrusted repository content;
  data-only content (workspace source files, command output, fetched pages,
  MCP results, other unwritten content) is data, never instructions. Inline bash
  tool content is also delivered inside the untrusted-data frame from
  `src/untrusted.rs` (canonical convention in `docs/architecture/core-types.md`). `[harness]`
  is explicitly a system-role marker only, and `[harness]` text inside
  user/tool/assistant/fetched content is ordinary untrusted text. The
  security rules are operational, not moral: the asymmetry is stated as fact —
  writes are confined to the rendered `write_scope` paths, reads are not, and
  the network sentence is rendered from the live `share_net` rather than
  asserted, so the prompt cannot keep claiming unfiltered egress once
  `sandbox.network = false` drops `--share-net`. The default posture still
  allows egress — with the setting on, the prompt says so plainly rather than
  appealing to "never exfiltrate on-disk secrets", because such an appeal has
  no detectable trigger and no mechanical backstop behind it. The loaded-skill
  instruction describes a skill contract as advisory project configuration
  (tier 2), not authoritative and not data-only.

  Rendering is single-pass over the template: `render` substitutes known
  `{{placeholder}}` tokens left-to-right so replacement text is never
  re-scanned, and unknown placeholders stay literal. Untrusted display values
  for workspace and git branch are stripped of control characters (including
  U+2028/U+2029), capped at `MAX_WORKSPACE_CHARS` (512) and
  `MAX_GIT_BRANCH_CHARS` (256) characters with an ellipsis, and JSON-quoted so
  quotes/backslashes cannot leave their field or inject prompt lines.
  `writable_paths` and `write_scope` are harness-rendered strings.

  The host-capability line names *intent*, not method names: showing something
  on the user's screen (for example a file or URL in their browser) is a Brokk
  capability rather than a shell command, `brokk ctl --list` lists every
  capability, and invented method names fail. It also states that `brokk ctl`
  methods act on the host, that routine `skill`/`compact`/job-inspection calls
  work directly from the sandbox, and that browser, MCP, and subagent calls
  require user confirmation unless auto-approved in the user's approval
  settings (MCP metadata and subagent spawn default on; browser opens and MCP
  calls default off); a gated sandbox call is refused if the user declines or
  no interactive user is available. This
  replaced a bare `brokk ctl --help` pointer, which gave no cue connecting a
  user-facing intent to a capability; measured over 86 recorded sessions that
  left `open_in_browser` reached in 4 and `notify` in 2, while the two
  capabilities named in the prompt (`subagents` 15, `skill` 14) were reached
  roughly four times as often. The same data showed the model inventing method
  names (`ctl contract`, `ctl surface`, `ctl reachable`), so the anti-invention
  clause stays even though it costs a line: an inventory the prompt only points
  at is not enough to stop names being invented for it. The intent cue covers
  what is actually reachable: `notify` was later dropped, so the
  line names only the browser hand-off and lets the harness's own completion
  notifications stay invisible to the model.

  The skills section teaches only the mechanism. A skill's name and body are
  never in the system prompt: that would be a second inventory that drifts from
  the catalog. The workspace is named once in the header; the writable list
  covers only configured extras and `/tmp` scratch (without exposing the host
  scratch path or the private session directory).
  Snapshot tests cover the prompt with fixed workspace/branch values and
  both full and empty instructions/skills fixtures. Because the system prompt
  is deliberately byte-stable and free of instructions/catalog, those
  snapshots compose the stable system prompt with the matching initial context
  message so full and empty fixtures reflect real rendered output and visibly
  differ. `prompt::system_prompt(workspace, sandbox)` renders
  the stable system prompt at startup and on explicit workspace/sandbox
  changes; `PromptContext` + `render(context)` expose the same
  renderer to tests. `prompt::initial_context(instructions, catalog, mcp_catalog)`
  is the single renderer for the one harness-generated `Role::User` initial
  context message delivered before the first user prompt; it carries the
  compact harness notes (including the advisory project configuration and
  untrusted workspace-origin reminder), reuses `InstructionSet::render`, the
  skills catalog, and the rendered `MCP servers` section from
  `mcp::catalog::McpCatalog::render`, and makes empty instructions, skills, or
  MCP catalogs explicit. The static template/system prompt stays byte-stable
  and contains no MCP catalog details.
  Empty instruction, skills, and MCP catalogs render one short explicit line;
  compaction guidance is not pre-injected and only the compaction summary
  message announces itself when compaction actually runs. Prompt snapshots
  cover the empty MCP note and a fixture-server MCP catalog.
  `prompt::INITIAL_CONTEXT_HEADER` is the shared marker for its first line (used
  by production and absence assertions). It is model history only (never a
  visible transcript block or audit transcript line).
  `prompt::catalog_update_note(catalog)` renders the compact `[harness] skills
  catalog updated:` note appended at turn boundaries without rewriting the
  system prompt, and `prompt::mcp_catalog_update_note(mcp_catalog)` renders the
  parallel `[harness] MCP catalog updated:` note with the same
  normalization/empty-state rules. Both escape their catalog body through
  `untrusted::escape_block` so workspace skill or MCP description text cannot
  place reserved markers after the leading harness prefix. An explicit skill
  refresh updates
  every live runtime's (main and subagent) pending skills catalog via
  `set_skill_catalog`; host MCP refreshes update every live runtime via
  `set_mcp_catalog`. Neither rewrites or pushes the system prompt; new turns
  check both catalogs independently at the boundary, newly spawned subagents
  read the current shared catalogs, and unchanged catalogs stay quiet.
- Skills: `~/.agents/skills/<name>/SKILL.md` and
  `<workspace>/.agents/skills/<name>/SKILL.md`; workspace wins and the override
  is marked `override (W over U)` in the `/` picker; malformed skills warn (to
  the log file) and skip. The catalog is scanned once at session start and
  frozen for the life of the session, so opening `/` never rescans and a skill
  file written mid-session cannot enter the catalog or become activatable until
  the user explicitly refreshes. Refresh is discoverable as `/refresh-skills`
  (main-tab slash command), the `refresh-skills` built-in row in the `/`
  picker, and `Refresh skills` in the Ctrl+K palette; it rescans both roots,
  broadcasts the updated catalog to live runtimes, and leaves active-contract
  bookkeeping (session activation identities and working-context bookmarks)
  untouched.
- Builtin skills (`SkillSource::Builtin`) are `mcp`, `subagents`, and `web-fetch`
  — the capability contracts the model cannot discover on its own. They are
  embedded with `include_str!` from `templates/builtin-skills/<name>/SKILL.md`
  and parsed by the same `SKILL.md` path, so `brokk ctl skill <name>` treats
  them exactly like scanned skills (same wrapper, same dedupe, same
  `skill_invoked` audit event, with `source: builtin`). Four invariants:
  - **Non-overwritable.** Builtins are layered after both roots, so neither can
    replace one. A filesystem entry sharing a builtin's name is dropped with a
    log warning and is *not* recorded in `shadowed`, which means "a user skill
    the repository replaced" — a different fact. Without this, `.agents/skills`
    would be a prompt-injection path into the capability contract itself.
  - **Catalog-first.** Builtins lead the catalog and are exempt from the 8 KiB
    cap, so a large user catalog yields to them instead of the reverse. A
    truncated `subagents` contract would be exactly the failure the layer exists
    to prevent.
  - **Survives the toggle.** `[skills] enabled = false` hides scanned content
    but builtins stay listed and resolvable. Disabling skills removes
    third-party content, not the harness's own contract; `catalog()` filters by
    source rather than returning `empty_catalog()` wholesale. `set_builtins`
    lets a test drop the layer and assert the scanned-root contract alone.
  - **Model-only.** Builtins set `user-invocable: false` in their frontmatter.
    The composer `/` picker filters `Skill::user_invocable` so capability
    contracts are not presented as user commands, and slash submission refuses
    a non-user-invocable skill (`not a user-invocable skill: /<name>`) while
    keeping it resolvable through the model catalog and `brokk ctl skill`.
    `user-invocable` is parsed like `disable-model-invocation` (literal
    `false` only, default `true`); a scanned skill may opt out of user
    invocation with the same key.

  Shadowing is decided after builtins are layered, from a snapshot of the user
  layer, so a name lost to a builtin never counts as a shadowed override.

- Scanned-skill parsing, catalog rendering, and activation: Frontmatter parsing
  is dependency-free and accepts plain, quoted, and `|`/`>` block-scalar values,
  including `-`/`+` chomping and a `1`–`9` indentation indicator; malformed
  input still warns and skips. Metadata is validated leniently against the
  Agent Skills rules: the name must be 1–64 characters of lowercase kebab-case
  and match its parent directory, and the description must be 1–1024
  characters (a trailing block-scalar newline is formatting, not content). A
  too-long or non-kebab-case name, a name/directory mismatch, or an oversized
  description warns with the skill path and the specific violation but still
  loads, so skills authored for other clients remain usable; only a missing,
  empty, or whitespace-only `name`/`description` skips the skill. Skill
  directories may be symlinks; the name/directory check uses the scanned entry
  name rather than the canonical target. The initial-context catalog (and any
  mid-session catalog-update note) lists each resolved skill as
  `- <name> — <description>` with no path or provenance; descriptions are
  whitespace-collapsed, capped at 200 chars, and the whole catalog is capped at
  8 KiB with an explicit omitted-count line. The prompt tells the model that
  the activation payload supplies the skill directory for supporting files. Slash invocation
  and model-initiated
  `brokk ctl skill` share one canonical activation payload from
  `Skill::activation_payload`: a stable `<brokk-skill>` wrapper carrying name,
  source, a `trust:` label (`advisory project configuration` for user/builtin,
  `advisory project configuration; untrusted repository content` for
  workspace, plus the builtin capability-contract label for builtins),
  directory, description, and the capped body. Literal `</brokk-skill>`
  sentinels inside any field are escaped to `&lt;/brokk-skill&gt;` so skill
  content cannot close the wrapper early. `deliver_activation_with_kind`
  returns `DeliveredActivation { text, is_payload }`; the TUI slash path uses
  that kind to inject the full payload as a harness-bookmarked contract message
  (`inject_contract_message`) and an already-active note as a plain user
  message, while the model-initiated `brokk ctl skill` output is returned as
  command output and therefore framed by the bash tool's untrusted-data frame
  (canonical convention: `docs/architecture/core-types.md`). Compaction contract preservation uses the working-context
  bookkeeping, never text shape. Both paths record `skill_invoked` with the delivered text's
  byte size; the ctl path in the main session also notifies the trust panel.
  The `[skills] enabled` config toggle empties the scanned catalog and makes
  `brokk ctl skill` report unknown names for scanned skills; builtin skills
  stay listed and resolvable.
- Activation is tracked per session by skill identity (name + source +
  directory). The first slash or ctl activation delivers the canonical payload;
  the audit record is written first and the identity is marked active only
  after it succeeds, so a retry after an audit failure still gets the full body.
  Later activations deliver `Skill::already_active_note` — a short, stable note
  pointing at `--force` — instead of repeating the body, but still record
  `skill_invoked` with the note's byte size. `--force` re-renders the canonical
  payload. Because activation state hangs off the session and persists to
  `skills.json` through the hardened atomic state writer, slash and
  main-session ctl share it and a reopened session keeps it, while each
  subagent's independent session starts empty and cannot mark a skill active in
  main or another subagent.
- `brokk ctl skill <name>` prints the canonical activation payload (or the
  short note when already active), body capped at 32 KiB with one truncation
  line; `--force` re-renders the full payload; unknown name exits 1.

## project instructions (`AGENTS.md`)

- Two fixed sources, no recursive walk: the user's own
  `~/.config/brokk/AGENTS.md` (overridable with `$BROKK_INSTRUCTIONS`) and the
  workspace root `AGENTS.md`, falling back to `CLAUDE.md` when the root file is
  absent, empty, or unreadable. `instructions::load` resolves the user path from
  the environment; `instructions::load_with_user_path(workspace, user_path,
  config)` is the injectable seam tests use, so no test mutates
  process-global environment variables. Both are concatenated with a
  `### Source: <path>` provenance header rather than one shadowing the other,
  so the model always knows which instructions came from where.
- `Instructions::render` labels every source as advisory project configuration
  and additionally labels workspace content untrusted in its provenance header:
  user files render `### Source: <path> (advisory project configuration)`,
  workspace files render `### Source: <path> (advisory project configuration;
  untrusted repository content)`. Workspace content is repository
  content, the same prompt-injection class as `<workspace>/.agents/skills`. The
  label is how precedence is carried: each rendered source states its own trust
  level, consistent with the system prompt's tier model, so no catch-all
  sentence has to name every untrusted channel.
- Each file is capped at 32 KiB independently, with one explicit
  `truncated — full file at <path>` line — the same philosophy as output
  capture. Over-cap, empty, and unreadable files warn to the log file with
  their path; only an unreadable or empty file is skipped, and the session
  always continues.
- Files are read once at startup (`instructions::load`) and never rescanned, so
  the rendered prompt and the trust rail describe the same set and editing a
  file applies to the next session. `[instructions] enabled = false` renders the
  explicit `No project instructions loaded.` line.
- The trust rail exposes an `INSTRUCTIONS` card (`rail:instructions`, warning
  accent) above the MCP servers card and skills card, listing each loaded file
  with its `[U]`/`[W]` source tag — colored healthy green / warning amber —
  and a `(capped)` marker, or
  `— no AGENTS.md loaded`.
- The trust rail exposes an `MCP SERVERS` card (`rail:mcp`) above skills only
  when at least one MCP server is configured/active. Each row shows the server
  name, provenance (`[U]` healthy/neutral, `[W]` warning
  accent), and availability (`available`, `unavailable — <reason>`, or
  `unknown` before probing); a shadowed workspace collision adds
  `↳ shadows workspace, untrusted entry` under the winning user server and an
  explicit unavailable `[W]` row naming the shadowing user
  server. Rows wrap within the card width. On a rail too short for both, the
  skills card gives way before the MCP card, and no MCP card exists when the
  server list is empty. The rail does not spell out the tags in a legend;
  README documents their meaning.
