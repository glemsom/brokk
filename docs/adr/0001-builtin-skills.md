# 1. Builtin skills for undiscoverable capabilities

Date: 2025-06-12
Status: accepted

## Context

The system prompt is deliberately minimal: one native tool (`bash`) and a
pointer to `brokk ctl --help` for host capabilities. Nothing told the model that
`open_in_browser`, `notify`, subagents, or MCP tools existed as concepts.

Measured over 86 recorded sessions, counting actual tool-call arguments rather
than help text that merely mentions a method:

| capability | sessions reached |
| --- | --- |
| `subagent` (named in the prompt via `/tmp`) | 15 |
| `skill` (named in Harness notes) | 14 |
| `open_in_browser` (unmentioned) | 4 |
| `notify` (unmentioned) | 2 |

Two failure modes, both traceable to the missing cue:

- Capabilities nobody named were reached roughly four times less often.
- The model invented method names — `ctl contract`, `ctl surface`, `ctl
  reachable` — probing for an inventory the prompt asserted existed without
  listing it.

The gap was never knowledge: `ctl --list` documents everything. It was the
absence of any cue connecting a user-facing intent ("open this report") to the
capability that serves it.

## Decision

Three mechanisms, deliberately kept separate.

**1. Intent, not inventory, in the system prompt.** The prompt maps intent to
capability: showing something on the user's screen — a report, image, or URL in a
browser, or a desktop notification — is a Brokk capability rather than a shell
command. It names `brokk ctl --list` as the only inventory and states that
inventing method names does not work. No argument signatures, so there is no
second inventory to drift.

**2. Builtin skills for contract depth.** `mcp`, `subagents`, and `web-fetch`
become embedded `SKILL.md` files. The catalog line is the trigger; the body is
loaded on demand. This suits subagents in particular — a capability invisible in
the prompt whose contract has real surface (depth limit, blocking `--wait`,
concurrency cap, shared `/tmp`) that previously lived only in
`docs/architecture.md`.

Builtins are non-overwritable, lead the catalog, are exempt from its byte cap,
and survive the `[skills] enabled` toggle. See `docs/architecture.md` for the
rationale on each.

**3. The skill mechanism is in the system prompt; skill content is not.** The
prompt teaches `brokk ctl skill <name>`; names and bodies stay in the catalog and
the activation payload.

## Why not a fourth `host-capabilities` skill

Because a skill is itself pull-based. The failure being fixed is that the model
does not know to go looking, so moving the inventory behind one more
`brokk ctl skill` call adds an indirection to the exact problem being solved.
`ctl --list` already is that inventory, generated from the same code that serves
it, and cannot drift. The prompt's job is the intent cue; the CLI's job is the
signatures.

## Why not the full inventory in the system prompt

The system prompt is byte-stable across a runtime by design (`PromptContext`).
Listing capabilities there would make it session-conditional — subagent handlers
cannot spawn, MCP servers come and go — and would create a second inventory
maintained by hand next to `ctl --list`.

## Consequences

- Capability docs can grow without touching the prompt.
- The prompt gains ~4 stable lines; the catalog gains 3 lines.
- `brokk ctl --help` is no longer referenced by the prompt; `--list` is, and
  `ctl subagent` gained the help description it was missing.
- A loaded skill body can be compacted away, so the summarizer prompt instructs
  it to preserve capability contracts.
