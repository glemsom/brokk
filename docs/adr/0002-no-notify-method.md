# 2. No `notify` escape-hatch method

Date: 2026-12-30
Status: accepted

## Context

ADR-0001 established that a capability the prompt never names gets used roughly
four times less often than one it does, and it named desktop notification as
part of the "showing something on the user's screen" intent cue. That cue
described two unrelated things: a browser hand-off the model has to make on the
user's behalf, and a notification the harness can raise on its own.

Desktop notifications reach a user for one reason: they have stopped looking at
Brokk. Every genuinely valuable case is a lifecycle event — a turn finished, a
turn failed, a subagent job ended — and all of those are known to the harness,
not to the model. `TerminalChrome` already raises them over OSC 9, gated on the
terminal having explicitly reported itself unfocused, on `terminal.notifications`,
and on a shared rate limit.

The `notify` method covered only the residual case: the model deciding,
mid-turn, to interrupt the user itself ("I am blocked on a choice", "the build
is green"). Measured over the same 86 recorded sessions that produced ADR-0001's
table, `notify` was reached in 2 and `open_in_browser` in 4, and both of
`notify`'s hits were this residual case. It was the least-used capability in the
escape hatch and the only one whose main value case did not require a model.

What the method cost: a `Notifier` seam plus a `notify-rust` dependency on the
host side, a D-Bus client in a process whose other host actions are
`xdg-open`-shaped, a wire method and CLI subcommand to document, a pass-through
in every handler wrapper (`CompactCtl`, `SkillCtl`, `DepthLimited`,
`SubagentCtl`, `McpCtl`), and the second noun in the system prompt's capability
cue.

## Decision

Remove `notify` from the escape hatch entirely: the trait method, `Notifier`,
`DesktopNotifier`, the `Method` variant and wire name, the CLI subcommand, the
result rendering, the `notify-rust` dependency, and the wrapper pass-throughs.
`HostCtl` keeps only its opener seam.

Desktop notifications remain a harness effect and stay where they are. The
system prompt's capability cue now names only the browser hand-off.

The escape hatch is for actions the model takes on the user's behalf. Something
that exists to reach a user who is not looking is a lifecycle event, and
lifecycle events belong to the component that owns the lifecycle.

## Why not keep it and just not name it

An unnamed method is still surface: it is documented by `brokk ctl --list`, it
is still reachable, and ADR-0001 measured exactly this shape. The data showed
that leaving a capability unnamed reduced its use to 2 of 86 sessions rather
than making it self-evident. A capability with that little demand and a real
maintenance tail is better removed than left discoverable-but-unpromoted.

## Why not let the harness notify on the model's behalf

It already does, for the events that matter. Wiring "model wants to say
something" onto the existing gated path would need a decision rule for when a
mid-turn ping is worth the user's attention — the rule the model is supposed to
make, made by the model, with none of the model's reasoning available to the
harness. That is a worse version of the removed method, and the escape hatch
already has a path for reporting a blocked decision: the turn ends.

## Consequences

- The escape hatch has one host-side method, `open_in_browser`.
- `HostCtl::with_parts` becomes `HostCtl::with_opener`; there is no notifier
  injection point, so nothing in the crate depends on `notify-rust`.
- `brokk ctl notify` exits 2 as an unknown subcommand. Sessions scripted against
  it break loudly rather than silently succeeding.
- The system prompt's capability cue is accurate about what is reachable, and
  the prompt snapshots change accordingly.
- A future case for model-initiated pings should be argued against this ADR
  with usage data, not added back for symmetry with `open_in_browser`.
