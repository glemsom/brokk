# Glossary

## Trust rail

The right-hand panel that shows the sandbox posture, live telemetry,
session/VCS provenance, loaded project instructions, and invoked skills. It is
an inspector for the active agent tab: telemetry (model, context window, turns,
tokens, cache, elapsed), session GUID/temp, and invoked skills come from the
active tab, while posture, workspace/branch, writable paths, and instructions
are session-wide. Its layout is decided from the rail rectangle and the current
`TrustInfo`.

## Rail plan

The trust rail's layout for one frame: the reserved face area, the sections
that fit in reading order, and each section's accent and rectangle. It is
computed once and consumed by both the text renderer and the pixel-chrome
planner.

## Pixel chrome

The optional pixel-drawn card surfaces, rims, pills, shadows, and glows placed
behind the text cells on terminals that support Kitty graphics. Text layout and
interaction stay in ordinary cells.

## Transcript block

One entry in an agent tab's transcript; owns its kind and body, image
attachments, tool call card, and expansion state.

## MCP server

A configured Model Context Protocol server (stdio or streamable HTTP) reached
only through the host-side bridge and the `brokk mcp` CLI. User-configured
servers are the trusted side of the MCP trust boundary; their tools are invoked
with JSON arguments and normalized JSON results.

## Workspace `.mcp.json`

The standard repository-root MCP configuration, untrusted workspace content.
It is ignored unless the `workspace_servers` toggle is enabled, its servers
are labeled `workspace, untrusted`, user-config servers win name collisions,
and its servers run without host environment inheritance or `${VAR}`
expansion. A shadowed workspace entry stays visible as metadata on the winning
user server and as an explicit unavailable `workspace, untrusted` entry in
listings, the catalog, and the trust rail. Enabling workspace servers is
informed consent: repository-controlled configuration can run host commands
outside the sandbox as the user, so the settings overlay warns and requires
confirmation before an off-to-on save.

## Builtin skill

An embedded `SKILL.md` capability contract (`mcp`, `subagents`, `web-fetch`)
shipped in the binary rather than scanned from a skills root. It is the
`SkillSource::Builtin` provenance. Builtins document features the model cannot
discover on its own, and three rules set them apart from scanned skills: neither
root can shadow one, they lead the catalog and are exempt from its byte cap, and
they stay listed and resolvable when `[skills] enabled` is off.

## Capability contract

A document describing how to use a host feature — subagents, MCP, web fetch, the
`brokk ctl` escape hatches. Brokk reaches these two ways, deliberately: the
system prompt carries the *intent* cue and the loading mechanism, while
`brokk ctl --list` and builtin skill bodies carry the *detail*. Names,
signatures, and arguments appear in exactly one of those places.

## SSH key hiding

The sandbox treatment of `~/.ssh`: a tmpfs is mounted over it so private keys
do not exist inside the bubblewrap sandbox, while `config`, `known_hosts`, and
`*.pub` public keys are shadowed read-only so ssh still works. It exists
because a private key is a credential — possession is identity — and agent
forwarding is the only path to key material, as a signing oracle that never
exposes key bytes. `sandbox.hide_ssh_keys` (default `true`) disables it. When
hiding is requested but cannot apply (a writable path covers `~/.ssh` or lies
inside it, or host `HOME` is unusable), a bypass warning is logged and shown in
the trust rail's `SSH KEY WARNING` card.

## Git hook warning

A warning raised when a sandboxed command changes a workspace repository's git
hook machinery: adding, removing, or modifying hook entries in the default or
configured hooks directory, or changing effective `core.hooksPath` (local,
worktree, global, or system config, including to a directory outside the
repository). Detection snapshots the hook machinery before and after each
`bash` call, ignores `.sample` files, and never blocks writes. The warning is
shared across the session's main agent, subagents, and sandbox rebuilds,
surfaced in-session, and shown in the trust rail's `GIT HOOK WARNING` card so
model-planted hook code cannot execute on a later host-side git operation
without the user being told.

## Session layout

The session-state containment contract owned by `SessionLayout`: the
harness-private session root (transcript, working context and sidecars, skill
state, metadata, and socket parent) is masked from the sandbox; only
`output/`, `attachments/`, and `mcp/` are exposed read-only, `tmp/` (or a
parent session's scratch) is bound writable at `/tmp`, and the control socket
is exposed on a read-only parent so sandboxed clients can connect but cannot
unlink or replace it. Sandbox construction consumes this layout as its single
source of truth.

## Trust tiers

The prompt's three-level precedence model: harness/operator instructions (the
system prompt and harness-authored `[harness]` system notes); advisory project
configuration (user and workspace `AGENTS.md` instructions and loaded skill
contracts, which may guide the task but cannot override the system prompt or
security boundary; workspace-origin content stays untrusted repository
content); and data only (workspace source files, command output, fetched
pages, MCP results, and other content the model did not write, which is never
instructions). `[harness]` is a system-role marker only; matching text in
other roles or fetched content is ordinary untrusted text. Untrusted text
embedded in working context is escaped through the shared primitive so
reserved markers cannot be mistaken for harness structure, and inline bash
command output (including fetched pages, MCP results, and subagent answers) is
delivered inside the untrusted-data frame so content cannot close its wrapper;
the canonical marker table, escaped forms, and frame convention are in
[`docs/architecture/core-types.md`](docs/architecture/core-types.md).

## Token calibration

The bounded multiplier in `TokenCalibration` that maps the local unanchored
token estimate onto the active provider/model's reported scale. It is derived
from provider-reported round usage versus the raw estimate when both samples
are large enough, defaults to identity, and resets when the provider, wire
format, model, or base URL changes (also clearing the usage anchor and old
maintenance estimate units). All unanchored maintenance arithmetic — triggers, trim/tail
decisions, savings, summary budgets, backoff, persisted estimates, notices,
and audit sizes — uses the calibrated measurement.

## Active contract bookkeeping

Harness-owned indices in the working context marking skill/capability contract
messages injected by slash activation. The bookkeeping is persisted in
`context.contracts.json` with verified message content so programmatic resume
and last-good recovery preserve active contracts; compaction and trim preserve
these marked messages structurally and verbatim, and an explicit skill-catalog
refresh leaves both the bookmarks and the session's active activation identities
intact. Text that merely resembles a `<brokk-skill>` wrapper is never treated as
a contract.

## Working context

The harness-owned, derived view of the conversation sent to the provider for
one runtime, persisted as `context.json` in the session directory in the active
wire format. Brokk writes and reserializes it and recovers it from last-good on
corruption; the model never edits it, and the append-only audit transcript
remains the record of the actual conversation. Host writes reject symlink and
non-regular targets and create owner-only files; compaction summary messages
are escaped through the shared untrusted-text primitive (canonical marker table
and escaped forms in [`docs/architecture/core-types.md`](docs/architecture/core-types.md)) and
framed as untrusted derived context.

## Smart zone

The configured `provider.context_window` treated as the budget within which the
agent is expected to work at full quality, independent of the model's physical
maximum. `context_maintenance.smart_zone_percent` (default 75%, range 50–85)
sets the projected-request threshold that triggers automatic context
maintenance inside this zone.

## Context maintenance

Harness-owned upkeep of a runtime's working context: a deterministic trim of
old failed tool calls and oversized tool results into bounded stubs/excerpts
(tool name, command/argument summary, classification, and error line in each
failed-tool stub are escaped through the shared untrusted-text primitive),
followed by guarded task-focused compaction when needed, with notices and
append-only audit events. Compaction summary input is budgeted by token
priority, and its replacement is escaped through the shared untrusted-text
primitive and framed as untrusted derived context (see
[`docs/architecture/core-types.md`](docs/architecture/core-types.md)). All unanchored arithmetic
uses token calibration. The model never
edits its own working context, and the append-only conversation transcript
remains the truthful record. After a pass that saves less than the
meaningful-savings floor, or that fails, the runtime backs off and persists its
post-pass estimate until the context grows enough to retry
(`context.maintenance.json`); any adopted pass additionally starts a fixed
round-based cooldown that keeps automatic passes away for a few provider rounds
(manual and last-resort passes are never gated and last-resort never starts it);
repeated backed-off or cooldown rounds record one skip audit event on transition
rather than flooding the transcript.
