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
listings, the catalog, and the trust rail.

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
exposes key bytes. `sandbox.hide_ssh_keys` (default `true`) disables it.

## Working context

The harness-owned, derived view of the conversation sent to the provider for
one runtime, persisted as `context.json` in the session directory in the active
wire format. Brokk writes and reserializes it and recovers it from last-good on
corruption; the model never edits it, and the append-only audit transcript
remains the record of the actual conversation.

## Smart zone

The configured `provider.context_window` treated as the budget within which the
agent is expected to work at full quality, independent of the model's physical
maximum. `context_maintenance.smart_zone_percent` (default 75%, range 50–85)
sets the projected-request threshold that triggers automatic context
maintenance inside this zone.

## Context maintenance

Harness-owned upkeep of a runtime's working context: a deterministic trim of
old failed tool calls and oversized tool results into bounded stubs/excerpts,
followed by guarded task-focused compaction when needed, with notices and
append-only audit events. The model never edits its own working context, and
the append-only conversation transcript remains the truthful record. After a
pass that saves less than the meaningful-savings floor, or that fails, the
runtime backs off and persists its post-pass estimate until the context grows
enough to retry (`context.maintenance.json`).
