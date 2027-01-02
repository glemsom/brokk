# Brokk

![Brokk running in a terminal](docs/images/screenshot.png)

Brokk is a terminal-native AI coding assistant for GNU/Linux. It runs a
tool-calling agent in a full-screen TUI, streams answers as Markdown, and lets
the model run `bash` commands in your workspace inside a Bubblewrap sandbox.

- **Terminal UI** with tabs, a trust/telemetry rail, a command palette, mission
  control, image attachments, and optional Kitty/Ghostty pixel chrome.
- **Sandboxed shell** with a fixed base environment, writable workspace and
  shared `/tmp` scratch (plus configured extras), harness-private session state
  masked from the sandbox, and opt-in SSH-agent and Secret Service keyring
  forwarding.
- **Harness-owned working context** written after each round, with validation,
  last-good recovery, archive snapshots, smart-zone deterministic trimming of
  old failed tool calls and oversized results, and task-focused compaction of
  older history when trimming is not enough; the model never edits its own
  transcript.
- **Escape hatch** (`brokk ctl`) for host-side actions such as opening a file,
  subagents, skill activation, and manual compaction.
- **MCP bridge** (`brokk mcp`) for calling configured stdio and streamable-HTTP MCP servers from the
  sandbox through the same session socket, with JSON in/out and binary content
  saved to the session's `mcp/` artifact directory (read-only inside the
  sandbox). Enabled servers and compact tool signatures are delivered in the
  initial context message without inlining JSON schemas.
- **Harness hardening**: host-owned session state writes refuse symlinks and
  non-regular targets and create owner-only files; untrusted text, including
  every tool-derived field of failed-tool trim stubs, is escaped through one
  shared marker-escaping primitive (with a structural edit-validator
  assertion that system messages cannot carry a forged reserved marker after
  their `[harness]` prefix, including in mid-session catalog notes), inline
  bash tool output is wrapped in an unclosable untrusted-data frame
  (covering fetched pages, MCP results, and subagent answers), and compaction
  summaries are budgeted, escaped, and framed as untrusted derived
  context; the prompt states explicit trust tiers; provider errors redact
  credentials; workspace `.mcp.json` and SSH key-hiding bypasses surface
  explicit warnings.
- **Project instructions and skills** via `AGENTS.md`, `CLAUDE.md`, and
  `.agents/skills/<name>/SKILL.md`.

## Documentation map

- **User guide** — this README.
- **Domain vocabulary** — [`GLOSSARY.md`](GLOSSARY.md).
- **Implementation contract** — [`docs/architecture.md`](docs/architecture.md)
  (area contracts under `docs/architecture/`, including trust framing).
- **Manual terminal acceptance** — [`docs/kitty-smoke.md`](docs/kitty-smoke.md).
- **Contributor workflow** — [`AGENTS.md`](AGENTS.md).

## Requirements

- GNU/Linux (Bubblewrap is required for the default sandbox posture).
- Rust 1.100, `cargo`, and the tools pinned in `devbox.json`; the repository is
  set up for [Devbox](https://www.jetify.com/devbox):
  `devbox run cargo build --release`.
- `bwrap` (Bubblewrap) and `xdg-open` (`xdg-utils`) on `PATH` for a sandboxed
  session.
- A terminal; Kitty or Ghostty unlocks pixel chrome and inline images, while any
  reasonable terminal gets the text UI.

Build and test with Devbox so the toolchain matches CI:

```sh
devbox run cargo build --release
devbox run test
```

Run from a workspace directory:

```sh
/path/to/brokk/target/release/brokk
```

Or from the repository:

```sh
devbox run cargo run -- [--config PATH]
```

## Configuration

Brokk reads `~/.config/brokk/config.toml` by default. Use `--config PATH` or set
`BROKK_CONFIG` to point at another file. A missing file uses the defaults below;
malformed TOML is a startup error. The settings pane writes the same file and
never stores API keys.

```toml
session_turn_cap = 250
subagent_auto_close = "off" # "off" | "successful" | "all"

[context_maintenance]
smart_zone_percent = 75     # 50–85; share of context_window that starts maintenance

[provider]
name = "openai"
base_url = "https://api.openai.com/v1"
model = "gpt-5"
wire_format = "chat"        # "chat" (OpenAI-compatible chat/completions) or "responses"
reasoning_effort = "auto"   # "auto" | "none" | "low" | "medium" | "high"
context_window = 200000
api_key_env = "OPENAI_API_KEY"
vision = true

[sandbox]
extra_writable_paths = []
env_allowlist = []
forward_ssh_agent = false
# ssh_agent_socket = "/path/to/dedicated-agent.sock"
forward_keyring = false
# keyring_bus_address = "unix:path=/run/user/1000/bus"
shadow_ssh_config = true
hide_ssh_keys = true      # shadow ~/.ssh so private keys are unreadable in the sandbox
# network = true           # false gives the sandbox a network namespace with no route

[terminal]
notifications = true

[skills]
enabled = true

[instructions]
enabled = true

[approval]
auto_approve_open_in_browser = false # sandbox open_in_browser asks (default)
auto_approve_mcp_metadata = true     # sandbox mcp list/describe skip confirmation
auto_approve_mcp_call = false        # sandbox mcp call asks (default)
auto_approve_subagent_spawn = true   # sandbox subagent --prompt skips confirmation

[mcp]
enabled = true
workspace_servers = false   # opt in to untrusted .mcp.json: runs repository host commands outside the sandbox

[mcp.servers.docs]
transport = "stdio"
command = "python3"
args = ["/path/to/docs-mcp-server.py"]
env_from = ["DOCS_TOKEN"]   # host env var names only; never literal values
# timeout_secs = 15         # optional positive per-server timeout override

[mcp.servers.remote]
transport = "http"
url = "https://mcp.example.com/mcp"
bearer_token_env = "REMOTE_MCP_TOKEN"   # env var name only; never a literal token
# timeout_secs = 15         # optional per-server timeout for connection and calls
```

Key points:

- **Secrets** are read only from the environment variable named by
  `provider.api_key_env`. Keys are never written to disk or passed to sandboxed
  commands.
- **GitHub Copilot** is selected when `provider.name` contains `copilot` or
  `api_key_env` is empty, `GH_TOKEN`, or `GITHUB_TOKEN`. It uses a custom secret
  variable when configured, otherwise `GH_TOKEN`, then `GITHUB_TOKEN`, then
  `gh auth token`.
- **`wire_format`** selects the provider adapter. Use `responses` for the
  Responses API; the Chat adapter speaks OpenAI-compatible
  `chat/completions`. OpenCode Go endpoints receive the Brokk session header.
- **`reasoning_effort`** sets `none`, `low`, `medium`, or `high`; `auto` (the
  default) omits the field from chat/completions requests. Missing values in
  existing configs mean `auto`, and invalid values fail config parsing. A saved
  change applies to the next turn (the next user prompt); compaction summary
  requests always omit reasoning effort.
- **`vision`** controls whether image attachments may be sent. With `vision =
  false`, an image-bearing turn is rejected before it starts; images are never
  silently dropped.
- **`context_window`** is the desired working budget (smart-zone budget) used
  for context gauges, the ~90% stop warning, automatic maintenance, and
  last-resort compaction, even when the model advertises a larger window.
- **`context_maintenance.smart_zone_percent`** sets when automatic context
  maintenance starts as a percentage of `context_window` (default `75`,
  allowed range `50–85`); invalid values fail config loading, and the settings
  overlay validates and persists it. Maintenance at the trigger runs one
  deterministic trim pass before the next provider request.
- **MCP servers** live under `[mcp.servers.<name>]`. Stdio servers use
  `transport = "stdio"`, `command`, optional `args`, and optional `env_from`
  (host environment variable names resolved into the child by the host process,
  never stored in config or logs). Streamable-HTTP servers use
  `transport = "http"`, `url` (`http` or `https`), and optional
  `bearer_token_env` (the host environment variable name holding a bearer token,
  resolved only on the host and never stored or passed to sandboxed commands).
  Both transports accept optional `timeout_secs` (a positive integer
  overriding the 30 s default per-server connection and call timeout; the
  startup probe is capped by it). `[mcp] enabled = false` disables all
  configured servers; the settings overlay's MCP master toggle writes the same
  field. Invalid entries fail config loading with an error naming the server;
  existing configs without `[mcp]` use defaults (including
  `workspace_servers = false`). URLs with embedded credentials are rejected,
  and errors do not echo URL secrets.
- **Workspace `.mcp.json`** is ignored unless both `mcp.enabled` and
  `mcp.workspace_servers` are on (the settings overlay has an MCP master
  toggle on by default and a `.mcp.json` toggle off by default; the `.mcp.json`
  row is inert while MCP is off). Enabling it is explicit informed consent:
  repository-controlled configuration can run host commands **outside the
  sandbox** as your user, so the settings overlay shows a warning and requires
  confirmation before saving an off-to-on change. When enabled, the workspace
  root's standard `mcpServers` map loads with literal values and untrusted
  semantics. See
  [Workspace `.mcp.json` trust boundary](#workspace-mcpjson-trust-boundary)
  for accepted entries, collision handling, and security rules.
- **`[approval]`** controls which sandbox-originated control-plane calls skip
  the TUI confirmation modal. Four independent toggles apply live to existing
  sessions and subagent sockets: `auto_approve_open_in_browser` (default
  `false`) covers `open_in_browser`; `auto_approve_mcp_metadata` (default
  `true`) covers `mcp list` and `mcp describe`; `auto_approve_mcp_call` (default
  `false`) covers `mcp call`; and `auto_approve_subagent_spawn` (default
  `true`) covers `subagent --prompt`. Turning one off requires confirmation for
  that category; host-terminal calls are never prompted. All four toggles are
  in the settings overlay under `Approval`.
- **`subagent_auto_close`** is UI-only: `successful` closes settled subagent
  tabs whose turn completed without error or interruption; `all` also closes
  failed/cancelled ones. Main is never closed, and subagent jobs/answers stay
  available to the manager.

## Command line

```text
brokk [--yolo-unsafe] [--config PATH] [--ssh-agent] [--resume [SELECTOR]]
brokk ctl <method> [args...]
brokk mcp list [--server <name>]
brokk mcp describe <server> [tool]
brokk mcp call <server> <tool>
brokk sessions list [--root DIR]
brokk sessions show <session>
brokk sessions verify <session>
```

- `--yolo-unsafe` opts out of Bubblewrap for the whole session and runs `bash`
  with your privileges. Launching with this flag is the acknowledgement.
- `--config PATH` uses an explicit config file.
- `--ssh-agent` forwards the host SSH agent into the sandbox for this session,
  in addition to `sandbox.forward_ssh_agent`.
- `brokk ctl --list` and `brokk ctl --help` document the escape-hatch methods.
- `brokk mcp --list` and `brokk mcp --help` document the MCP bridge commands
  and exit codes.
- `--resume` reopens a recorded session: bare `--resume` picks the most
  recent one, `--resume <selector>` resolves a session directory, full UUID,
  or unique prefix (ambiguous prefixes are an error). The TUI replays the
  session transcript (the last 200 events) so the conversation is visible
  before the next prompt, and the first turn continues the persisted working
  context (see [Working context and compaction](#working-context-and-compaction)).
  A session whose control socket is still live cannot be resumed.
- `brokk sessions` is read-only: it lists, shows, and verifies recorded
  sessions; `--resume` is the launch path that reopens one.

## Using the TUI

Run Brokk from the directory you want as the workspace. The main tab is the
orchestrator; subagents spawned through `brokk ctl subagent` appear as extra
tabs.

### Trust rail

The right-hand rail inspects the active tab: sandbox posture, telemetry,
session and VCS provenance, loaded instructions, MCP servers, and active
skills. Cards appear in reading order and drop from the bottom when the rail is
too short; the face image yields the same way. The `MCP SERVERS` card appears
only when at least one server is configured, and the `CONTROL PLANE` card
appears once a caller has connected to the session's control socket, naming
whether the latest caller is host- or sandbox-originated, its method, and the
recorded caller counts. A sandbox-originated host-privileged request opens a
modal confirmation with the calling session, method, and target/server/tool;
it stays queued until you approve (`Enter`/`y`) or deny (`Esc`/`n`), and drops
automatically if the caller disconnects.

Provenance tags keep the rail compact: `[U]` marks user-configured or trusted
content (for example `~/.config/brokk/AGENTS.md`, user skills, and user MCP
servers) in the healthy green accent, while `[W]` marks workspace/repository
content (`AGENTS.md`/`CLAUDE.md`, workspace skills, and workspace `.mcp.json`
servers) in the warning amber accent. Workspace content is untrusted
repository input. When SSH key hiding is requested but bypassed (a writable
path covers `~/.ssh` or lies inside it, or host `HOME` is unusable), an
`SSH KEY WARNING` card appears directly below the posture card. If a
sandboxed command changes the repository's git hook machinery — planting or
modifying hook files, or repointing `core.hooksPath` (including at a directory
outside the repository) — a `GIT HOOK WARNING` card appears in the same area,
and the change is also recorded as an in-session notice. Detection is
advisory: it does not block ordinary workspace writes or host hook editing.
CLI listings, JSON output, and the model-facing context keep the full-word
labels (`user`, `workspace, untrusted`).

### Keyboard shortcuts

| Key | Action |
|---|---|
| `Enter` | Send the prompt (queues it if the tab is busy) |
| `Shift+Enter` | Insert a newline in the composer |
| `↑` / `↓` at buffer start/end | Recall previous / next submitted prompt |
| `Esc` | Interrupt a running turn or compaction; close/dismiss overlays, hover, or transcript focus |
| `Ctrl+C` | Quit |
| `Ctrl+S` / `F2` | Open settings (`Ctrl+S` saves while open) |
| `Ctrl+K` | Open the command palette |
| `F3` | Open mission control |
| `F1` | Switch to the main tab |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | Next / previous tab |
| `Ctrl+W` | Close the active subagent tab (main is never closable) |
| `F6` / `Ctrl+Y` | Cycle trust-rail copy focus / copy the focused session value |
| `PgUp` / `PgDn` | Scroll the active transcript |
| `Home` / `End` | Scroll to top / bottom |
| `Alt+Left` / `Alt+Right` | Move keyboard focus across transcript controls (links, copy, expand/collapse, images) |
| `Ctrl+V` | Request an image from the terminal clipboard (Kitty `OSC 5522`) |
| `Ctrl+X` | Remove the most recently attached image |
| `/` (empty composer, main tab) | Open the skill picker (frozen catalog) |
| `/refresh-skills` (main tab) | Rescan skill files and broadcast the updated catalog |
| `@` | File/folder autocomplete in the composer |

Mouse wheel scrolls the active transcript even while an overlay is open.
Drag-select copies plain text through OSC 52; links, tool cards, tabs, and
copy affordances are clickable, and clicking a local image block opens zoom.
Brokk always captures the mouse while running and restores it on exit: use
`Shift`+drag (or your terminal's native selection modifier) to select text with
the terminal itself.

The command palette (`Ctrl+K`) offers two copy scopes: **Copy conversation**
copies the active tab's conversation rows with soft wraps joined back into
logical text and leading/trailing blank padding trimmed (it reports nothing to
copy on the welcome screen), while **Copy all rows** dumps every rendered row
verbatim with hard newlines, including landing-page and padding rows.

### Slash commands, skills, and instructions

- `/compact` is a reserved main-tab command that runs the same trim-then-compact
  maintenance pass on demand, below the smart-zone trigger and bypassing
  backoff. It is idle-only, emits the same trim/compaction notices and audit
  events, and reports failures or an edit-won race without changing the
  pre-attempt context. The `/` picker lists it as a built-in row (matched by
  name, not description), and Ctrl+K lists it as a `Compact context` command;
  Enter runs it from either.
- **Skills** live in `~/.agents/skills/<name>/SKILL.md` (user) and
  `<workspace>/.agents/skills/<name>/SKILL.md` (workspace). Workspace skills
  shadow same-named user skills. The catalog is scanned once at session start
  and stays frozen: opening `/` does not rescan, so a skill file written during
  the session does not enter the catalog or become activatable until you
  explicitly refresh skills with `/refresh-skills`, the `/` picker's
  `refresh-skills` built-in row, or the Ctrl+K `Refresh skills` command. Refresh
  rescans both roots, updates live runtimes at their next turn boundary, and
  keeps active skill contracts and their already-active bookkeeping intact. The
  first activation inserts the canonical skill payload as its own context
  message, and later activations return a short already-active note unless
  `brokk ctl skill --force <name>` is used. The embedded builtin capability
  contracts (`mcp`, `subagents`, `web-fetch`) are model-only: they carry
  `user-invocable: false`, stay out of the `/` picker, and `/mcp` (or a
  user-authored skill with `user-invocable: false`) is refused on submission;
  `disable-model-invocation: true` is the mirror-image model opt-out. Skill
  activation output from `brokk ctl skill` travels through bash and is framed
  like any other command output; the trust wording and framing convention live
  in the trust-framing section of [`docs/architecture/core-types.md`](docs/architecture/core-types.md).
- **Project instructions** are read once at startup from
  `~/.config/brokk/AGENTS.md` (or `$BROKK_INSTRUCTIONS`) and the workspace root
  `AGENTS.md`, falling back to `CLAUDE.md`. Each file is capped at 32 KiB with
  an explicit truncation line. Instructions are labelled advisory project
  configuration; workspace files also carry untrusted repository content
  provenance. Editing them applies to the next session.

### Settings overlay

`Ctrl+S` / `F2` opens the settings pane for non-secret configuration: provider
name, base URL, model, wire format, reasoning effort, context window, smart-zone
percent, turn cap, vision, extra writable paths, sandbox env var names (`sandbox.env_allowlist`:
names only, never values), SSH-agent forwarding, keyring forwarding, skills,
`AGENTS.md`, notifications, auto-approve toggles for sandbox browser opens,
MCP metadata, MCP tool calls, and subagent spawn, the MCP master toggle,
`.mcp.json` workspace servers (inert while MCP is off), and subagent
auto-close. `api_key_env` is
shown read-only because it is the name of an environment variable, not a
secret. Enabling `.mcp.json` workspace servers from off requires confirming an
explicit warning that the repository will be allowed to run host commands
outside the sandbox (`Enter`/`y` confirms, `Esc`/`n` cancels and reverts the
toggle); re-saving an already-enabled setting does not prompt again. Saving
applies provider/model settings to the next turn, applies notifications live,
reconfigures MCP catalog/resolution immediately, and persists to `config.toml`.
Saving rebuilds the main sandbox when construction-baked sandbox settings
change (writable paths, env allowlist names, forwarding, SSH-config shadowing,
key hiding, or keyring address); absent host variables named in the allowlist
are simply skipped. Existing subagent tabs keep their spawn-frozen sandbox and
system prompt. Terminal colors, mouse capture, and pixel graphics are always
managed by Brokk and gated by probed terminal capabilities rather than
settings.

## Working context and compaction

Each session keeps a harness-owned JSON working-context file at
`<session>/context.json` in the active wire format (a `messages` array in chat
format, `input` in responses). Brokk writes it after each round so it matches
the context sent to the provider. The model is not given its path and is not
asked to manage its transcript; the session's private state is not writable
from the sandbox, and editing `context.json` on disk while a runtime is active
does not change the model's context and is overwritten on the next sync.

**Session resume:** `brokk --resume [SELECTOR]` opens an existing session
directory (`Session::open`), replays its transcript into the TUI before the
first draw, and continues the persisted working context on the first turn.
`brokk sessions list|show|verify` remains read-only inspection. The runtime
resume loading/validation contract (`Session::open` +
`WorkingContext::load_initial_if_needed`):

- A valid persisted history is loaded and validated once while preserving the
  current prompt. User messages, harness-authored `[harness]` system notes,
  vision rules, and symmetric tool-call/result pairing are validated before
  adoption.
- If the working file is malformed or violates those rules, Brokk restores the
  last-good snapshot while preserving items appended during the current turn.
  Without a usable snapshot it resets to the current in-memory context and
  rewrites the files.
- Active-contract bookkeeping persists in its own sidecar and is verified
  against the persisted/last-good history, so active skill contracts survive
  programmatic resume and last-good recovery without treating text-shaped user
  messages as contracts.
- The maintenance state sidecar is also loaded when the runtime opens, so
  backoff survives reopening a session programmatically under the same provider
  identity; a provider, wire-format, model, or base-URL change resets the old
  token units and calibration.

**Prompt history:** submitted prompts are recorded in
`$XDG_STATE_HOME/brokk/prompt-history.jsonl` (JSON Lines, owner-only, capped
at the 50 newest entries, adjacent duplicates skipped). In the composer,
`↑` at the start of the buffer recalls the previous prompt and `↓` steps
forward, restoring the edited draft when you step past the newest entry;
`↑`/`↓` elsewhere move the cursor through multiline text. Recalled entries
are editable before resubmission.

At each provider-round boundary, when the projected next request reaches the
configured smart-zone percentage of `context_window` (default 75%), Brokk runs
a deterministic trim pass before the next provider request. It only looks
outside the recent verbatim tail (roughly the last 15% of the window, clamped
to 8,000–32,000 tokens) and outside the current turn. Old failed, aborted, or
interrupted tool call/result pairs collapse into one short `[harness]` stub
retaining the tool name, command/argument summary, failure classification, and
one-line error; every tool-derived field is escaped through the shared
untrusted-text primitive (marker table and escaped forms:
[`docs/architecture/core-types.md`](docs/architecture/core-types.md)) so output cannot forge a
second harness marker; oversized old tool results become a bounded head/tail excerpt
plus a pointer to the archived full history. User messages, assistant final
replies, harness notes, active skill contract messages (tracked by harness
bookkeeping, not inferred from text shape), tool-call/result pairing, and the
recent tail are never rewritten. The pre-trim history is archived as
`context.archive-<id>.json` before adoption, the working file is rewritten,
and a user notice plus `context_trimmed` audit event report before/after token
estimates and saved tokens. Tiny windows where compaction is ineligible skip
maintenance and keep the existing stop warning.

If trimming alone does not bring the projected request below the smart-zone
trigger, the same pass runs task-focused compaction over the trimmed snapshot
while keeping a recent verbatim tail derived from the configured window (15%
clamped to 8,000–32,000 tokens, always leaving a summarizable prefix). The
isolated tool-free summarizer request treats transcript content as data and
asks for the current task and user constraints, decisions and rejected
alternatives, findings with exact paths/symbols/commands/identifiers,
workspace/artifact state and verification status, failed attempts with
one-line reasons, active skill and capability contracts verbatim, and next
steps/open questions.

The summarizer input has a total token budget derived from the effective
window (reserving the summary system prompt and a quarter of the window for
expected output). When the prefix is too large, messages are allocated
deterministically by priority — recent user constraints and decisions first,
then other user/assistant context, then old tool details — with per-block
truncation and an explicit truncation/omission notice; every maintenance
trigger uses the same budget. The single replacement summary message is a
`[harness]` system message that explicitly labels the model-generated body as
untrusted derived context for continuity only and not instructions; summary
text is escaped through the shared untrusted-text primitive so forged
`[harness]` markers, summary prefixes/suffixes, message delimiters, and
untrusted-data frame markers cannot pass through (marker table and escaped
forms: [`docs/architecture/core-types.md`](docs/architecture/core-types.md)); framed tool results
in the recent verbatim tail are kept unchanged.
The harness system-role check additionally rejects any system message carrying
a raw reserved marker (including `[harness]`, untrusted-data frame markers, the
untrusted notice, the summary sentinel, and line-leading `--- message `) after
its leading prefix, as a named validator violation; only a canonical compaction
summary's trailing frame terminator is exempt. Refusal-like summaries are rejected
even when they contain Markdown headings. Active skill/capability contract
messages from the summarized prefix are carried through structurally and
verbatim using harness-owned working-context bookkeeping. Compaction output
passes the harness replacement validator (tail exactness, tool pairing,
harness-note rules, and contract preservation) plus the empty, non-shrinking,
over-budget, and tool-calling checks; any failed, refused, interrupted, or
non-shrinking result rolls the whole pass back to the pre-attempt context and
files (including any tentative trim). Successful compaction archives the
replaced history, rewrites the working and last-good files, emits a compaction
notice plus `context_compacted` audit event with before/after token estimates,
saved tokens, and summary usage, and reports that usage with the compaction
purpose without consuming a turn slot or moving the task context gauge. If
trimming already lowers context below the trigger, no summarizer call is made,
and the last-resort threshold does not re-summon the summarizer for that
trimmed remainder after a maintenance pass has been recorded. Manual `/compact`
or last-resort compaction in a window too small to hold the summary prompt,
minimum input, and minimum result returns a clear "context window ... too
small for compaction" error instead of an opaque over-budget failure.

Every trim, compaction, failure, and skip record uses one consistent
calibrated `ContextSize` token estimate. The unanchored estimator is
calibrated from each reported provider round usage against the raw local
estimate (ignoring tiny samples, clamped to a conservative range, defaulting
to identity until calibrated, and reset on provider, wire-format, model, or
base-URL change, which also clears the usage anchor and old-provider
maintenance estimates). Pass
savings compare the before/after unanchored calibrated measurement, and backoff
persists that pass's calibrated after size as the post-pass estimate. After
each pass Brokk persists that estimate and outcome in
`context.maintenance.json`. If
the combined trim and compaction savings are below the meaningful-savings
floor the pass is treated as diminishing, and any failed or non-adopted pass
also backs off from the recorded estimate. Another automatic pass becomes
eligible only after the projected request both reaches the smart-zone trigger
and grows by the configured growth delta (10% of the window, at least 8,000
tokens) from that recorded estimate. Backed-off rounds, even while still below
the trigger, send no summarizer call and no repeated user notice; entering a
backed-off episode records a single `context_maintenance_skipped` audit event
with the reason and token sizes rather than repeating it every round. Failed
passes record `context_maintenance_failed` and keep the pre-attempt context
and files intact. Before/after savings, eligibility/backoff arithmetic,
persisted post-pass estimates, summary budgets, and audit/notice sizes all use
the calibrated estimate. A successful pass resets eligibility to the normal
smart-zone trigger. The state survives reopening the session programmatically
under the same provider/wire/model/base-URL identity, and each runtime (main or
subagent) has its own session-scoped state.

A last-good snapshot is kept beside the working file, and a codec identity
sidecar tracks the provider/model/wire format/base URL so switching providers
or reopening after a crash re-serializes the working file safely. Host-owned
session files reject symlink and non-regular targets and are created
owner-only; a refused write warns without following the target. If a provider
rejects an adopted maintenance result with a context-validation error, Brokk
restores the pre-maintenance context (preserving anything appended since) and
records the failure without a retry loop; context-overflow errors still take
precedence and reach last-resort compaction. Last-resort compaction remains the
safety net near the context limit or after a provider context-overflow error,
reuses the same trim-then-compact maintenance pass, and still attempts once
after maintenance has backed off. Manual `/compact` or `brokk ctl compact`
first loads any persisted working context for the session, then runs the same
trim-then-compact maintenance path below the smart-zone trigger and bypasses
backoff; it is idle-only, cancelable, never counts as a turn, and uses the
maintenance compaction notice (`context compacted: ...`). If trim succeeds and
leaves nothing summarizable, manual maintenance reports the successful trim
instead of a compaction failure or backoff; cancellation or failure after trim
rolls back to the pre-attempt context and files. Compaction summary requests
always omit reasoning effort, even when the configured provider level is
explicit.

## Sandbox and host capabilities

By default Brokk runs `bash` through Bubblewrap. Only the workspace, the shared
`/tmp` scratch tree (backed by the main session's `tmp/` directory), and
configured extra writable paths are writable. The session's harness-private
directory — transcript, working context and sidecars, skill state, metadata,
and the original socket parent — is masked from the sandbox rather than bound
writable; only `output/`, `attachments/`, and `mcp/` are exposed read-only at
their documented paths, and `brokk.sock` is exposed as a read-only file bind
so it is connectable but cannot be unlinked or replaced. The sandbox receives a
fixed base environment plus explicitly allowlisted names
(`sandbox.env_allowlist`, editable as names only in the settings overlay;
values stay on the host and absent host variables are skipped); Brokk's
provider API keys and arbitrary host environment variables are not inherited.
Network access is shared/unfiltered (`--share-net`) unless
`sandbox.network = false`, which omits `--share-net` and leaves the sandbox in a
fresh network namespace with no route. That is a kill switch, not an egress
policy: it permits or denies all traffic, with no allowlist, because the sandbox
holds no `CAP_NET_ADMIN` and cannot run netfilter rules of its own. `devbox`,
cargo, and `git fetch` need outbound access, so the default is on.

Bubblewrap mounts one shared scratch tree at `/tmp` backed by the main session's
`tmp/` directory. It persists across turns, rebuilds, and subagents, so `/tmp`
is available for explicit handoff. Each agent — the main session and every
subagent — gets its own eagerly created `/tmp/<agent-session-id>` subdirectory
(the UUID basename of that agent's session directory), with `TMPDIR`, `TEMP`,
and `TMP` pointing at it. That per-agent `TMPDIR` split is a convention, not a
security boundary: `/tmp` itself remains shared. The unsafe posture uses the
host `/tmp` directly; its temp variables point at a host `/tmp/<agent-session-id>`
directory and the rest of the host environment is inherited unchanged.

Because `$HOME` is read-only, Bubblewrap sessions point `XDG_DATA_HOME`,
`XDG_CACHE_HOME`, and `XDG_STATE_HOME` at writable directories under
`/tmp/.brokk/xdg`, created under the shared scratch root. This keeps tools such
as devbox working without widening host write access. The XDG directories are
shared across the main session and subagents. If you add a host path covering
one of those XDG directories to `sandbox.extra_writable_paths` — for example
`~/.cache` to keep Cargo builds — Brokk honors it instead and leaves that
variable pointing at the host path. The unsafe posture does not redirect XDG
variables; it inherits the host XDG environment unchanged.

### Workspace git hooks

The workspace is writable, including `.git`, so Brokk checks hook machinery
around every sandboxed command. If a command plants or modifies a hook in the
effective hooks directory, or changes effective `core.hooksPath` — including
local, worktree, global, or system config, config includes, or pointing it at a
directory outside the repository — Brokk records a warning, reports it
in-session, and shows a `GIT HOOK WARNING` card in the trust rail. The warning
state is shared across the main agent, subagents, and sandbox rebuilds, so a
hook planted by a subagent still reaches the main trust rail. Config is parsed
as text only; no untrusted config or hook is executed. Writes are not blocked:
legitimate host hook editing and normal repository tooling keep working, and
the warning tells you to review hooks before running git outside the sandbox.

### Resource limits

Every sandboxed `bash` call runs with resource ceilings applied in the child
setup path before exec:

- at most 4,096 processes (`RLIMIT_NPROC`),
- at most 256 MiB per written file (`RLIMIT_FSIZE`),
- no core dumps (`RLIMIT_CORE`, so a crash cannot spill memory into the
  writable workspace), and
- at most 512 MiB total in the session scratch directory — the host directory
  behind the sandbox's shared `/tmp` (enforced by the host while the command
  runs and checked again after it exits, independent of the per-command
  limits).

The limits are documented in the `bash` tool description and shown in the
command status line when they bite. A file-size limit kill is reported as
`file size limit exceeded`, and a fork failure from the process ceiling is
reported as `process limit exceeded`. An over-cap scratch directory stops the
command and removes only command-created or command-modified regular files,
largest-first without following symlinks, until it is back under the 512 MiB
cap; unchanged pre-existing shared scratch files are preserved (and logged if
they alone exceed the cap). Logs record the removed bytes and the status line
reports `scratch directory limit exceeded`. A limit that cannot be applied
fails closed: the command does not run, the failure is logged, and the model
sees a command error rather than an unhardened or crashing harness. Because
`RLIMIT_NPROC` is per user, a host account already above 4,096 tasks will fail
this setup closed rather than raising the limit.

### SSH agent

`bash` commands do not reach your SSH agent unless you opt in:

- Set `sandbox.forward_ssh_agent = true` or launch with `--ssh-agent`.
- Or set `sandbox.ssh_agent_socket` to a dedicated agent socket; this enables
  forwarding and takes precedence over the host `SSH_AUTH_SOCK`, which is never
  consulted in that case.

When forwarded, the agent is mounted at the fixed path
`/run/brokk/ssh_agent.sock` and `SSH_AUTH_SOCK` inside the sandbox points there.
A missing, relative, or non-socket path fails startup with an actionable error.

### SSH client config shadow

OpenSSH rejects config files not owned by the calling user; inside the
Bubblewrap user namespace host-root-owned files appear as `nobody`. Brokk
therefore copies the client-side `/etc/ssh` config at sandbox construction into
a user-owned snapshot under the private session directory and mounts it
read-only over `/etc/ssh`. Symlinks are materialized and host key files are
skipped. Set `sandbox.shadow_ssh_config = false` to disable the copy.

### SSH key hiding

`sandbox.hide_ssh_keys` is on by default (see the SSH key hiding section of
[`docs/architecture/sandbox.md`](docs/architecture/sandbox.md)). Bubblewrap mounts a
tmpfs over `$HOME/.ssh` so private keys do not exist inside the sandbox, then
shadows only the non-secret regular files ssh needs — `config`,
`known_hosts`, and `*.pub` public keys — read-only over it. Symlinked and other
non-regular `~/.ssh` entries are skipped, never copied through. Creating or
copying keys must happen outside the sandbox. Hiding can be disabled with `sandbox.hide_ssh_keys =
false`. If hiding is requested but cannot apply because a configured writable
path covers `~/.ssh` or lies inside it, or host `HOME` is unusable, Brokk logs
a warning at startup and shows an `SSH KEY WARNING` card in the trust rail
instead of silently exposing private keys.

### Keyring forwarding

`sandbox.forward_keyring = true` exposes the host session bus's Secret Service
to sandboxed commands through a scoped D-Bus proxy at `/run/brokk/dbus.sock`.
This is a broad grant — keyring secrets readable by your user — and is off by
default. An optional `sandbox.keyring_bus_address` selects an explicit host
`unix:path=/...` bus address and is the sole source when forwarding is on.

This matters for tools such as `gh`: in a sandboxed session without keyring
forwarding, `gh` may report `The token in default is invalid / HTTP 401` even
when your token is fine, because it cannot reach the session bus. Re-running
`gh auth login` will not fix that; enable keyring forwarding or provide a token
through environment/config instead.

## Escape hatch: `brokk ctl`

Inside a session, `BROKK_SOCK` points at the session's Unix socket. `brokk ctl`
is a stateless client that loads no config and creates no sandbox, so it works
inside Bubblewrap. Each connection handles one newline-delimited JSON request.
The server accepts only peers with the same effective uid and classifies every
accepted caller as host- or sandbox-originated from kernel evidence
(`SO_PEERCRED` pid plus `/proc/<pid>/ns/user` compared with the server's user
namespace), not from environment or working directory; each accepted caller is
logged with its origin and recorded for the trust rail.

Host-privileged methods are gated for callers from inside the sandbox:
`open_in_browser`, `mcp call`, `mcp list`, `mcp describe`, and
`subagent --prompt` skip the TUI confirmation modal only when their category's
toggle under `[approval]` / the settings overlay is on. `open_in_browser` and
`mcp call` require confirmation by default; `mcp list`, `mcp describe`, and
`subagent --prompt` are auto-approved by default. When a call requires
confirmation, the modal shows the calling session, method, and affected
server/tool or target before it runs. Denying the prompt, running
without an interactive UI, or closing the prompt refuses a gated call with exit
1 and an explanatory message. Routine in-sandbox methods (`skill`, `compact`,
`subagent --wait`/`--status`) remain ungated, and calls from the host terminal
are unchanged with no prompt. Origin is determined from kernel peer evidence
only, so environment variables, working directory, or request fields cannot
claim host origin.

Methods:

```text
brokk ctl open_in_browser <path|url>
brokk ctl subagent --prompt <p> [--name <title>] | --wait <id> | --status <id>
brokk ctl skill [--force] <name>
brokk ctl compact
```

`brokk ctl open_in_browser` only opens an `http`/`https` URL or a local HTML
document (a `.html`/`.htm` file under the workspace, session, or temp
directory); other paths and `file://` URLs are rejected.

Exit codes: `0` ok, `1` method error (message on stderr), `2` bad usage, `3`
harness unreachable (missing/nonexistent `BROKK_SOCK` or transport failure).

`brokk ctl subagent` jobs run at most `subagent_max_concurrent_jobs` (config, default four) at a time, get their own
session, socket, config snapshot, prompt, and sandbox, and cannot spawn further
subagents. `--name` sets the short title shown in the tab rail, mission cards,
notifications, and status output; without it the name falls back to the
prompt's opening words, and a supplied title is fixed at spawn. `--wait` blocks
up to the bash call timeout; Esc cancels the wait, not the job. A failed job's
wait exits 1 with its failure message. `brokk ctl skill` and `brokk ctl compact`
operate on the calling session (main or subagent) and its own tab.

Desktop notifications are not a `brokk ctl` method: they are emitted by the
harness itself (turn/subagent completion and failure, gated by
`terminal.notifications`) and are never model-invoked.

## MCP bridge: `brokk mcp`

`brokk mcp` is the host-side bridge to configured MCP servers. Like `brokk ctl`
it is stateless: it loads no config, creates no session or sandbox, and works
inside Bubblewrap with only `BROKK_SOCK` pointing at the running session.
Sandbox-originated calls to `list`, `describe`, and `call` are host-privileged:
`list` and `describe` are auto-approved by default, while `call` requires user
confirmation in the TUI by default; each category can be toggled under
`[approval]` / the settings overlay, and host-terminal calls run directly.

### Commands

```text
brokk mcp list [--server <name>]      # servers, provenance, availability, tool summaries
brokk mcp describe <server> [tool]    # full JSON schemas on demand
brokk mcp call <server> <tool>        # JSON args on stdin, normalized JSON out
```

- `list` prints JSON with each configured server's name, transport, provenance,
  availability, and tools (names plus one-line descriptions); full input schemas
  are never included. `--server <name>` restricts the listing to one server.
  Unavailable servers (failed spawn, crash, timeout, or listing error) appear
  with `"available": false` and an `"error"` reason while the command still
  exits 0.
- `describe <server>` prints every tool's description and full input schema;
  `describe <server> <tool>` prints one tool. Describing an unavailable server
  is a method error (exit 1) without panicking.
- `call` reads one JSON object from stdin (empty stdin means `{}`), sends one
  request over the session socket, and prints exactly one normalized JSON value.
  Text content and `structuredContent` stay JSON. Image/audio/resource binary
  blocks are decoded by the host into the session's `mcp/` artifact directory
  (read-only inside the sandbox) and replaced in the JSON with a `"path"`
  reference; raw base64 is never printed.
  `tools/list` is paginated; server failures/timeouts mark a server unavailable
  or return an error instead of crashing the session.
- Connections spawn lazily through the host session's shared MCP manager on the
  first `list`, `describe`, or `call` that needs them. Subagents share that
  manager over their own sockets, so calls from main and a subagent reuse one
  live connection instead of spawning a duplicate, while binary results land in
  the calling session's own `mcp/` artifact directory. An unavailable or failing
  shared server reports a normal method error on either socket without
  affecting unrelated sessions or servers.

Exit codes extend `brokk ctl` by one: `0` ok; `1` MCP protocol error, timeout,
unavailable server, or tool `isError` (secret-free message on stderr); `2` bad
usage (including invalid/non-object stdin JSON); `3` harness unreachable
(missing/nonexistent `BROKK_SOCK` or transport failure); `4` unknown server or
tool (stderr points at `brokk mcp list` / `describe`).

### Catalog and live updates

At startup Brokk probes every enabled server in parallel with a short per-server
timeout and includes a bounded `MCP servers` catalog in the harness-generated
initial context message alongside project instructions and the skills catalog.
Each server line shows its name, provenance (`user`, or `workspace, untrusted`
for workspace-provided servers), and availability (or a short reason when
unavailable). Available servers list their tools compactly as
`tool_name(arg1, arg2?) — description`, with optional arguments marked `?`,
descriptions single-lined and truncated, bounded tool/argument signatures, and
no JSON schemas. The section is capped at 4 KiB, allocates tool lines
round-robin across servers (skipping an oversized line without stopping other
servers), and points at `brokk mcp list <server>` when entries are omitted. Its
guidance also points at the untrusted-data frame convention
([`docs/architecture/core-types.md`](docs/architecture/core-types.md)) for tool results. A
shadowed workspace collision lists the marked user server and an explicit
unavailable `workspace, untrusted` line. When no servers are enabled it says so
explicitly without emitting MCP command guidance, and the static system prompt
stays byte-stable.

Mid-session MCP catalog changes are delivered as harness notes at the next turn
boundary rather than rewriting the initial context or system prompt:

- A server sending `notifications/tools/list_changed` refreshes that server's
  live tool list; the host re-renders the bounded catalog and delivers it to
  the TUI, which queues an independent compact note of the form
  `[harness] MCP catalog updated:` followed by the same rendered section (empty
  servers still say so explicitly). Catalog text is escaped through the shared
  untrusted-text primitive so workspace skill or MCP descriptions cannot forge
  reserved markers in a harness note.
- Saving settings that change MCP resolution (for example flipping the MCP
  master toggle or the workspace `.mcp.json` toggle, or adding/removing
  servers) rebuilds server resolution, tears down stale connections safely,
  refreshes the catalog, and queues the same note for the next turn.

Each subagent's initial context contains the current main-session MCP catalog
snapshot (provenance, availability, compact tool signatures, caps, and explicit
empty/unavailable notes) rendered through the same path as main, including
workspace `.mcp.json` and toggle changes saved before the spawn. Probe failures
during a refresh render as unavailable servers and never panic the session.

### Workspace `.mcp.json` trust boundary

MCP tool results travel through `bash` and arrive inside the untrusted-data
frame; the canonical framing convention is in the trust-framing section of
[`docs/architecture/core-types.md`](docs/architecture/core-types.md).

Security caveats: user config is the trust boundary for configured servers.
The host resolves only the host environment variable names listed in `env_from`
into the child (alongside a fixed base environment) and closes a server
connection when the host exits. For HTTP servers, the bearer token is resolved
only on the host from `bearer_token_env` and attached to host-side requests; it
never enters sandbox env, stdout, stderr, errors, logs, or transcripts.
Credentials are never written to config, and server stderr is drained without
being logged or treated as protocol. Calling or timing out a client cancels the
in-flight MCP request on the host with `notifications/cancelled` (over HTTP this
POST runs independently so it is not blocked behind a hung request) while
keeping the server connection reusable; a failed cancellation-notification POST
is contained so it never kills the connection or unrelated pending calls.

Workspace-provided `.mcp.json` servers are untrusted repository content and are
off by default. **Enabling them allows repository-controlled configuration to
run host commands outside the sandbox as your user**, so it requires explicit
informed consent: turning the `.mcp.json` row on in the settings overlay and
saving shows a warning that workspace servers run host commands outside the
sandbox and requires confirmation (`Enter`/`y` to confirm, `Esc`/`n` to cancel
and revert the toggle). Setting `[mcp] workspace_servers = true` directly in
your trusted `config.toml` is the same opt-in. Only enable this for a
repository you trust. While off — or while the MCP master toggle is off — the
file is not read for the catalog or resolution, not spawned, and not callable.
When enabled, the workspace root's standard `mcpServers` map loads:

- stdio entries: `command`, optional string `args`, optional literal `env` map,
  optional `type = "stdio"`;
- streamable-HTTP entries: `url`, optional `type = "http"`.

The strict standard `.mcp.json` shape rejects unknown fields including timeouts.
Workspace values are literal: `${VAR}` is not expanded, host environment
variables are not inherited, and workspace HTTP servers never use host auth
variables. Only the literal `env` values in the file reach a workspace server.
Invalid workspace entries and malformed `.mcp.json` files do not abort session
startup: invalid entries appear as unavailable servers with a server-named
error, and a malformed file is logged (saving the toggle on surfaces the error
and keeps the settings pane open).

On a name collision the user-config server wins and stays the target for
`describe`/`call`. The shadowed workspace entry is logged (name only) and stays
visible as `shadowed_workspace` metadata plus
`shadows workspace, untrusted entry` on the user entry, and as an explicit
unavailable `workspace, untrusted` entry in `brokk mcp list`, the catalog, and
the trust rail rather than silently disappearing. Toggling the setting on save
rebuilds the shared manager, closes old connections, refreshes the catalog, and
queues an MCP catalog-update harness note for the next turn.

### Trust rail

The trust rail's `MCP SERVERS` card lists configured/active servers at a
glance with their provenance tags (`[U]` healthy/neutral for user servers,
`[W]` warning accent for workspace/untrusted servers) and availability
(`available`, `unavailable — <reason>`, or `unknown` before the first probe).
It reflects settings toggles and the refreshed catalog without a restart and
adds no card when MCP is unconfigured. Shadowed workspace collisions show both
the marker under the winning user server and the explicit unavailable `[W]`
workspace server row.

## Files and logs

- Session directory: `~/.local/state/brokk/sessions/<guid>` (respecting
  `XDG_STATE_HOME`). It is harness-private state, not writable from the sandbox
  and not exported as an environment variable; `output/`, `attachments/`, and
  `mcp/` are exposed read-only inside the sandbox, and `brokk.sock` is exposed
  without a writable parent. Host writes to private state reject symlinks and
  non-regular targets and create owner-only files.
  - `tmp/` — host-side backing directory for the sandbox's shared `/tmp`
    scratch tree (subagents share the main session's tree); this is the only
    session subdirectory mounted writable, and it is capped at 512 MiB (files
    may be removed when a command exceeds the ceiling).
  - `transcript.jsonl` — append-only audit transcript; every event carries a
    `turn` index, so one user message and everything it triggered (tool calls,
    results, assistant text) group under the same index: `jq 'select(.turn==N)'`.
  - `context.json` — harness-owned working context (not model-editable).
  - `context.last-good.json`, `context.codec.json`, `context.contracts.json`,
    `context.maintenance.json`, `context.archive-<id>.json` — recovery, codec,
    active-contract bookkeeping, maintenance backoff state, and
    pre-trim/pre-compaction archive artifacts.
  - `attachments/` — normalized uploaded images (read-only in sandbox).
  - `mcp/` — normalized binary content blocks returned by MCP tools (read-only
    in sandbox).
  - `output/` — captured tool output files (read-only in sandbox).
  - `brokk.sock` — per-session escape-hatch socket (connectable from sandbox;
    cannot be unlinked or replaced from inside it).
  - `skills.json` — per-session skill activation state.
  - `session.json` — session metadata sidecar.
- Log file: `~/.local/state/brokk/brokk.log` (non-ANSI, no secrets). Malformed
  skills and transcript write failures are logged here because the TUI owns
  stdout.

## Terminal support and degradation

- **Kitty / Ghostty with graphics detected**: pixel chrome behind the text,
  inline transcript images with sliced scrolling and zoom, and the trust-rail
  face image. Text, selection, and copy remain ordinary cells.
- **tmux / zellij, unknown terminals, or no Kitty graphics**: Brokk shows a
  startup warning (tmux/zellij and unsupported terminals disable pixel
  graphics), logs it, and runs in text-only fallback with degraded visuals.
  Full text UI, links, palette, mission control, toasts, and readable image
  placeholders still work.
- **`terminal.notifications = false`**: suppresses desktop completion/failure
  notifications while keeping in-app status and toasts.
- **Colors and mouse are always owned**: Brokk queries and restores default,
  palette, cursor, and selection colors and captures/restores the mouse on
  every run. Old `manage_colors`, `graphics`, and `mouse_capture` keys in an
  existing `config.toml` are ignored on load and dropped on the next save.

Images can be attached by clipboard (`Ctrl+V`), drag-and-drop or pasted local
image paths/`file://` URLs, or Markdown image references in assistant messages.
Markdown image references resolve only to safe local files (or `file://` URLs)
whose canonical target stays inside the workspace, session, or attachment
roots; remote URLs, remote-host or outside-root `file://` targets, other URL
schemes, parent-directory traversal, symlink escapes, and outside-root host
paths fall back to alt text and are never fetched or opened. Limits: up to 4 images per
message, 10 MiB each, 2048 px longest edge. PNG/JPEG/GIF/WebP are accepted;
oversized images are downscaled, and animated GIFs are flattened to their
first frame with a visible note.

## Development

See [`AGENTS.md`](AGENTS.md) for build/test commands and repository conventions.
Manual real-terminal acceptance for the rich TUI lives in
[`docs/kitty-smoke.md`](docs/kitty-smoke.md).
