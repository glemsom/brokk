# Brokk architecture

This document is the shared contract for all implementers. It describes the
architecture as implemented. `GLOSSARY.md` owns the domain vocabulary; the
area contracts live under `docs/architecture/`, and the visual target is
`docs/architecture/visual-contract.md`.

## Ground rules

- Single Rust crate `brokk`, library + binary. GNU/Linux only. Rust edition 2021.
- `devbox run test` must run `cargo test` and pass. `devbox.json` and
  `rust-toolchain.toml` are committed.
- Async runtime: tokio (multi-thread). TUI event loop is async.
- No live network, no live LLM calls in tests. Provider tests use fixture SSE.
- Errors never panic the TUI. Provider/network/harness failures become an
  `AgentEvent::Error` plus a status line; the session stays alive.
- Brokk's own provider API keys come only from environment variables named by
  config; never write keys to disk. Sandboxed processes inherit neither those
  keys nor arbitrary host environment: they receive only the fixed base
  environment, explicitly allowlisted env names, and host capabilities Brokk
  deliberately exposes — SSH-agent forwarding and, when opted in, a scoped
  proxy for the host Secret Service keyring (off by default; see
  `docs/architecture/sandbox.md`).
- Logging: `main` installs a non-ANSI file subscriber under
  `$XDG_STATE_HOME/brokk/brokk.log` (`src/logging.rs`) because the TUI owns
  stdout. Malformed-skill warnings and transcript write failures go there; no
  secrets are logged.
- `src/main.rs`, `src/lib.rs`, `Cargo.toml`, and the contract documents are
  shared integration points: change them as additively as possible.
- Every module owns its tests. Prefer behavior-level tests and `insta`
  snapshots. Add `cargo fmt` before committing.
- When a shared type or public seam changes, update the owning contract
  document under `docs/architecture/` in the same change.
- Navigating: the table below is the map from module to responsibility. `src/`
  module docs are one or two lines that point here; read them for orientation,
  not for the contract.

## Module ownership

| Module | Responsibility |
|---|---|
| `src/config.rs` | typed `Config`, defaults, load/save |
| `src/transcript.rs` | append-only transcript file contract: hardened event append, tolerant typed reading with malformed-line reporting, and turn-resume scanning |
| `src/session.rs` | session directory, `SessionLayout` separating harness-private state from sandbox-visible artifact roots/scratch/socket, metadata and skill-activation persistence through hardened state writes; delegates transcript file IO to `src/transcript.rs` |
| `src/state_file.rs` | private hardened writer for host-owned session state and artifacts: no-follow/regular/current-owner validation, owner-only `0600` creation, atomic temp-file-and-rename, append, create-new, and private-directory helpers |
| `src/sessions.rs` | session discovery/index and metadata/tool-pairing verifier backing the `brokk sessions` CLI and the `--resume` selector; consumes the transcript reader |
| `src/prompt_history.rs` | owner-only JSON Lines store of submitted prompts (`$XDG_STATE_HOME/brokk/prompt-history.jsonl`): tolerant load, 50-entry cap, adjacent dedup, hardened atomic rewrite |
| `src/working_context.rs` | harness-owned working-context files and owned `Session`/conversation: bound provider codec (`bind_provider`/`bind_codec`), initial-load/resume validation and last-good recovery, archive snapshots, sync bookkeeping, codec (`context.codec.json`), active-contract (`context.contracts.json`), and maintenance/backoff (`context.maintenance.json`) sidecars, crash-safe reserialization ordering, `ContextSize` measurements, provider-usage calibration, harness-owned active-contract bookkeeping, pending provider-acceptance state, trim/compaction state transitions/file effects, and the sealed maintenance-pass lifecycle inherited from the smart-zone plan through transaction settlement, outcome/backoff persistence, failure audit, and provider-rejection revert, with no per-call session or codec arguments |
| `src/context_maintenance.rs` | pure smart-zone maintenance policy and arithmetic: trigger/eligibility with diminishing-returns backoff, post-trim compaction decision, summary-input/result and small-window budgets, relative recent verbatim tail boundary, deterministic trim planning (escaped failed-tool stubs, oversized-result excerpts) over calibrated `ContextSize`, growth/savings/outcome arithmetic, persisted maintenance state, and pass-trigger/outcome classification with credential-redacted failure reasons; no IO or runtime orchestration |
| `src/maintenance.rs` | single orchestration interface for context-maintenance passes across automatic, manual, and last-resort triggers: passes the policy/trigger/system into the working-context pass lifecycle, drives trim-then-compact, performs the isolated compaction summary call, accounts and emits compaction usage, emits settled notices, and shapes the classified `PassReport` |
| `src/sandbox.rs` | confinement contract: session-layout consumption (private-root masking, read-only artifact roots, connect-only socket exposure), writable-path set, mount list (`Mount`), env allowlist, boot check, opt-in SSH-agent and keyring forwarding, SSH key-hiding bypass warning, and shared git-hook warning state; argv and the child `Command` are projections of it |
| `src/git_hooks.rs` | before/after snapshots of workspace git hook machinery (effective `core.hooksPath` from system/global/local/worktree config and includes, default and configured hook directories), warning diff, and shared session warning state used by `bash`/turn/trust rail |
| `src/dbus_proxy.rs` | scoped D-Bus proxy exposing only `org.freedesktop.secrets` to sandboxed commands |
| `src/bash.rs` | `bash` tool schema, execution, owner-only no-follow output capture, and git-hook change detection around each command |
| `src/provider/{mod,chat,auth}.rs` | provider trait, chat/completions SSE, auth, shared provider-error snippet formatting and credential redaction |
| `src/provider/responses.rs` | Responses API SSE, Copilot |
| `src/provider/sse.rs` | shared provider SSE request/event driver, cancellation and stream termination policy |
| `src/conversation.rs` | live conversation history and its internal change counter; the only owner of message mutations |
| `src/untrusted.rs` | shared untrusted-text escaping primitive: canonical marker table/escaped forms (see `docs/architecture/core-types.md`), whitespace-collapsing inline form, line-preserving block form, untrusted-data frame formatter and line parser, and raw reserved-marker detection for validation |
| `src/edit_validation.rs` | harness validation policy over decoded messages: injected-system, forged-harness-prefix, vision-gate, provenance checks, and harness-owned replacement validation |
| `src/stream_collector.rs` | shared provider-stream collector: channel setup, cancellation, post-cancel join timeout, and round-end classification for ordinary turns and compaction summaries |
| `src/agent.rs` | public agent runtime interface, events, and handles; delegates to the turn engine. Public surface ends before `mod tests` (~line 213); the rest of the file is tests |
| `src/tool_record.rs` | per-call tool bookkeeping seam: announces a tool call (started event + transcript), allocates its capture sequence, and finishes it (transcript result, working-context append, finished event) exactly once, in one order |
| `src/turn.rs` | turn engine: runtime core and shared state handles, turn driving, post-round bookkeeping, tool execution, malformed tool-argument repair, retry disposition, and the `MaintenanceHost` adapter over runtime state; maintenance orchestration is delegated to `src/maintenance.rs` |
| `src/compaction.rs` | pure compaction planner over harness-owned active-contract indices, task-focused summary contract, budgeted/prioritised summary input builder, untrusted-context summary formatter (escaped through `src/untrusted.rs`), refusal/size validation |
| `src/estimator.rs` | token estimates, provider-usage `TokenCalibration` factor (bounded/default-identity), calibrated context estimate, shared `ContextSize` measurement/savings, stop/compaction thresholds, and shared context percentage math |
| `src/meter.rs` | model-facing per-turn status meter formatting |
| `src/pricing.rs` | optional per-model token price table and cost estimate |
| `src/provider/retry.rs` | transient-failure classifier and bounded backoff policy |
| `src/provider/failure.rs` | pure failed-round recovery rule table (overflow compaction, tool-call repair, bounded backoff) consumed by the turn loop; async recovery actions are driven by `src/turn.rs` through `src/maintenance.rs` |
| `src/prompt.rs`, `templates/` | versioned system prompt template, single-pass sanitising renderer, trust-tier contract, initial-context renderer |
| `templates/builtin-skills/` | embedded `SKILL.md` capability contracts (non-overwritable) |
| `src/skills.rs` | skill loader frozen at session start with explicit refresh, frontmatter, catalog, trust-labelled activation payload, delivery-kind bookkeeping, embedded builtin skills |
| `src/instructions.rs` | `AGENTS.md` discovery, capping, advisory/untrusted provenance rendering |
| `src/ctl/` | `brokk ctl` CLI, UDS server, methods |
| `src/ctl/compact.rs` | `brokk ctl compact` bridge from a session-bound ctl handler to the TUI event loop |
| `src/ctl/approval.rs` | host-privileged control-plane confirmation details, gate, config-backed auto-approve policy, and approval request shapes |
| `src/ctl/peer.rs` | kernel-backed control-plane caller origin identification and shared caller observer for the trust rail |
| `src/mcp/` | host-side MCP bridge: config resolution, session-lived server manager, stdio and streamable-HTTP transports, JSON-RPC connection/cancellation, result normalization, startup parallel catalog probe and bounded model-facing catalog model/renderer (`catalog.rs`), list/describe projections, `McpCtl` handler, and `brokk mcp` CLI framing |
| `src/subagent.rs` | subagent manager/jobs |
| `src/tui/mod.rs` | TUI shell: top rail, main window, trust rail, composer, terminal ownership, and shell-local state transitions (settings application/persistence, subagent bridge routing, queued-message dispatch, and executing the event applier's `EventEffects`). `mod tests` starts at ~line 3456; read the code above it |
| `src/tui/frame.rs` | per-frame render output (`FrameOutput`): layout, hitboxes, copy rows, inline image blocks, chrome hints, zoom geometry, and the composed interaction registry; `render` replaces it atomically each frame |
| `src/tui/event_application.rs` | tab-level event applier: orders session mutation, compaction-reply settlement, closing-tab removal, queued dispatch, and auto-close for one agent event or job state; returns `EventEffects` for the shell to execute |
| `src/tui/tabs.rs` | owned tab registry: tab identity/order, active selection, subagent job and session routing, per-tab pending dispatches and compact replies, close arbitration and settle-driven removal, subagent auto-close policy and deferral state, finished-subagent close batching, and complete removal outcomes including whether completion toasts survive |
| `src/tui/attachments.rs` | pending composer attachment draft: order, capacity policy, and hand-off/restore to a turn |
| `src/tui/composer.rs` | multiline composer widget, text/cursor state, and prompt-history recall (Up/Down at buffer boundaries, draft restore, edited-recall refusal) |
| `src/tui/replay.rs` | resume transcript replay: persisted transcript events converted to agent events and applied to the main tab before the first draw, with a resume notice and a 200-event cap |
| `src/tui/theme.rs` | fixed brand palette and style constructors shared by every surface |
| `src/tui/palette.rs` | `Ctrl+K` command palette |
| `src/tui/skill_picker.rs` | composer `/` skill picker over the frozen catalog, with the explicit refresh built-in row |
| `src/tui/autocomplete.rs` | `@` file/folder autocomplete for the composer |
| `src/tui/selection.rs` | drag-selection over the transcript and plain-text extraction |
| `src/tui/settings.rs` | settings overlay for non-secret configuration, including explicit workspace `.mcp.json` confirmation warning |
| `src/tui/trust_panel.rs` | right-rail trust panel: telemetry, posture, control-plane caller posture, provenance, instructions, MCP servers, skills, face image |
| `src/tui/approval.rs` | modal confirmation queue for host-privileged control-plane requests from non-host peers |
| `src/tui/effects.rs` | terminal capability profile + the single non-cell escape seam |
| `src/tui/pixel.rs` | pixel-chrome choreography: capabilities, resolved pixel mode, chrome and inline controllers, and the per-frame plan/revalidate/flush ordering |
| `src/tui/graphics.rs` | pixel identities/placements/z-order/cache + declarative chrome PNG plan. `mod tests` starts at ~line 1968 |
| `src/tui/inline_images.rs` | inline transcript image layout, sliced placement controller, and zoom overlay |
| `src/tui/input.rs` | input owner: modal/overlay state plus key/mouse/paste dispatch, modal ownership decision, and the single `Command` seam for keyboard, palette, and hitbox intents |
| `src/tui/terminal.rs` | alternate screen, raw mode, brand color ownership, mouse/bracketed-paste setup, panic/exit guard |
| `src/tui/tab_session.rs` | per-tab transcript session state (identity, transcript, turn/usage/job lifecycle, queues, dispatch marker), mutation interface, render snapshot, and render-cache revision |
| `src/tui/transcript.rs` | structured transcript artifact (rows, copy text, hitboxes) and interaction registry |
| `src/tui/markdown.rs` | brand markdown styling, code/diff cards, width-aware tables, and safe local image references |
| `src/tui/mission.rs` | `F3` mission-control overlay and capped, hover-aware agent toasts |
| `src/assets.rs` | embedded `assets/face.png` |
| `src/attachment.rs` | image attachment validation/normalization/owner-only storage, root-restricted markdown image resolution (including in-root `file://`), and Kitty clipboard packets |
| `src/logging.rs` | non-ANSI file logging |
| `src/error.rs` | shared error type |
| `tests/` | binary-level CLI and devbox integration tests |

## Contract documents

The full contract is split by area so each file stays navigable. Each section
below owns its contract; update the owning file when the seam changes.

| File | Covers |
|---|---|
| [`architecture/core-types.md`](architecture/core-types.md) | shared shapes and their contracts: conversation, config, transcript, session, working context, edit validation, trust framing (`untrusted.rs`), attachments, and context maintenance/maintenance |
| [`architecture/sandbox.md`](architecture/sandbox.md) | sandbox confinement: session layout, mounts, env allowlist, SSH agent/config/key handling, git-hook protection, keyring forwarding, and the `bash` tool |
| [`architecture/runtime.md`](architecture/runtime.md) | provider layer, agent runtime, turn engine, stream collector, retry/failure recovery, and the tab-session lifecycle |
| [`architecture/tui.md`](architecture/tui.md) | TUI shell, terminal profile and effects seam, graphics/chrome, inline images and zoom, transcript artifact, markdown, tool cards, retry UI, and mission control/toasts |
| [`architecture/ctl-mcp-prompt.md`](architecture/ctl-mcp-prompt.md) | `brokk ctl` control plane and subagents, the MCP bridge, the system prompt and skills, and project-instruction loading |
| [`architecture/visual-contract.md`](architecture/visual-contract.md) | the visual target: brand palette, layout, chrome, and the degradation matrix |
| [`architecture/testing.md`](architecture/testing.md) | automated testing seams and what CI covers |

Manual real-terminal acceptance lives in [`docs/kitty-smoke.md`](kitty-smoke.md).
