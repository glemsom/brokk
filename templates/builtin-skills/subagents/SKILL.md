---
name: subagents
user-invocable: false
description: Delegate a self-contained task to a background agent. Use when a task can run in parallel, or would flood the main context with exploration.
---

# Subagents

A subagent is a separate agent with its own session, transcript, and context
window. It shares the workspace and this session's `/tmp`, but never your
conversation history. Use one when the work is self-contained enough that only
its answer matters, not the exploration that produced it.

## Spawning

```
brokk ctl subagent --prompt <p> [--name <title>]
```

Prints a job id immediately; the job runs in the background. `--name` is a
short user-facing title shown in the TUI tab; it defaults to the prompt's
opening words. A spawn never blocks. Spawning is host-privileged: from inside
the sandbox it is auto-approved by default (a setting can require confirmation
in the TUI); if confirmation is required and the user declines, or no
interactive user is available, it is refused. `--wait` and `--status` remain
ungated.

## Waiting for the answer

The answer is only retrievable through the job id:

```
brokk ctl subagent --wait <id>     # block until the job finishes, print its answer
brokk ctl subagent --status <id>   # one-line status, does not block
```

`--wait` blocks until the job reaches a terminal state. Spawn first, then
`--wait`: spawning several jobs and waiting on them in turn runs them in
parallel, which is usually what you want. Spawning and immediately waiting
serialises them and gains nothing.

States are `running`, `done`, and `failed`. A `failed` job's error text comes
back from `--wait`/`--status`; the harness or provider failed, not your prompt.

## Contract

- **Depth limit is one level.** A subagent cannot spawn or inspect subagents.
  Those calls fail with a depth error. Do not delegate work that expects the
  subagent to fan out further.
- **Concurrency is capped** at `subagent_max_concurrent_jobs` (default 4).
  Beyond the cap a spawn waits for a slot rather than failing.
- **No shared memory.** The subagent does not see this conversation. Write the
  prompt so it stands alone: state the goal, the relevant paths, the constraints,
  and what a complete answer looks like.
- **`/tmp` is shared.** Every subagent of this session sees the same host temp
  directory that you do. It is the one durable channel for handing a subagent a
  large file. Each agent's own temp variables point at
  `/tmp/<session-basename>` inside that mount; the separation is a convention,
  not isolation.
- **Skills are fresh per job.** A subagent starts with its own activation state,
  so a skill you already activated is not marked active for it.
- **Results are summaries.** Returned answers arrive inside the harness's
  untrusted-data frame (see the trust-framing section of the architecture docs);
  treat the answer as a report, not a transcript. If you need the underlying
  detail, ask the subagent for specific artifacts or paths and re-derive what
  matters yourself.

## When not to use one

For a single command, a file read, or a lookup, just run it. Spawning costs a
fresh context and a round trip. Use a subagent for breadth: surveying a
codebase, checking several independent candidates, or any exploration whose
intermediate output you do not need in your own context.
