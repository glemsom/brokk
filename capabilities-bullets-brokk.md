# Project: Brokk
An AI assistant for GNU/Linux

## The idea
 - AI coding and assistant for GNU/Linux. **(No need to support Windows or MacOS)**
 - **A stunning TUI is a first-class requirement, not a nice-to-have:** modern and responsive via the Kitty protocol, emojis and colors. The design target is the committed `example-mockup.png`; "done" means a human design review against it, not just a functional layout
- Programming language: Rust
- bwrap for sandbox
- **Terminal-native.** Full-screen alternate-screen TUI for humans, assumes a rich terminal like Ghostty. Assumes Kitty protocol for images. Renders answers in `markdown`. Brokk owns the terminal: it sets the default foreground/background colors (OSC 10/11), the 16-entry ANSI palette (OSC 4), the cursor color (OSC 12), and the selection foreground/background (OSC 17/19) at startup from fixed brand values, so child-process output and syntax highlighting share the designed look. It saves and restores the originals on exit (clean exit *and* panic hook), with a master config toggle that disables all ownership (including the startup queries)
- **Unix composition over bespoke tools.** File access, search, fetch, patch, HTTP all go through the shell.
- **Exactly 1 tool.** `bash` registered for the LLM provider
- **Sandboxed by default, explicit by design.** Every `bash` call runs in an unprivileged `bubblewrap` with a read-only host root and a writable set: the **workspace** (the folder brokk is launched from), the **session temp** dir, and any **configured extras** (extra writable paths the user adds via the TUI settings pane). One writable-path set feeds both enforcement and the model-facing description so they cannot drift. 
-  `--yolo-unsafe` is a launch flag: it opts out of the sandbox for the entire session and runs `bash` with the user's privileges. Launching with the flag is the acknowledgement — no confirmation prompt; the trust panel shows the `unsafe` posture for the whole session

## Where brokk is different from other AI Agents
Other AI agents will have specific native tools for specific tasks - due to the need to be cross-platform.
brokk **does not target crossplatform**, hence we do not have the same restrictions.
brokk has **one main tool**: `bash`
brokk follows the Unix philosophy of combining the powerful GNU/Linux tools together, to get a task done. 
This can be either through chaining or piping commands together - or by writing a simple script if more advanced logic or state is required.
brokk enables the LLM to write small scripts, to for example run many commands in parallel inside a single `bash` call - thereby heavily reducing the total token usage. (The inspiration for this is CodeMode in Pi.dev)
brokk is using `bash` for codemode.

## Tools and sandbox
- `bash` (Always executed in sandbox, unless `--yolo-unsafe`)
 - Tool schema: `{ command: string, timeout?: number }` — cwd for every call is the workspace
 - Default timeout: 120s. The model may pass a per-call `timeout` (seconds), capped at 3600s
 - Tell LLM about exit codes
 - If the provider emits multiple `bash` tool calls in one turn, they run **sequentially** (deterministic, no workspace races). Doing several things in one turn is the job of codemode scripts, not parallel calls
 - **Output capture:** stdout+stderr are captured to a file in the session temp dir (`$SESSION_TMP/output/<n>.log`). Under 32 KiB → returned to the model inline (with exit code). 32 KiB or more → the model gets only a pointer + metadata (file path, bytes, lines, exit code) and digs into the file itself (`grep`/`head`/`sed`) — digestible output arrives whole, huge output arrives as a pointer, raw bytes never drown the context. **One global inline cap for all bash output (32 KiB ≈ 8k tokens):** escape-hatch output (full `brokk ctl skill` bodies) flows through the same capture, and a per-method cap would mean sniffing command strings — undetectable once the model pipes or scripts the call, since bash is codemode — so one knob governs everything. Sized so full skill bodies and most command output (test runs, file reads) arrive inline without round-trips; the 5–32 KiB band now costs tokens inline instead of a pointer, a tunable tradeoff. Capture is hard-capped (64 MiB); beyond that capture stops and the result says so. The transcript records the same result the model saw
 - **Context window:** no compaction. Each provider/model carries a `context_window` (tokens) in config (e.g. 200k). brokk stops the turn with a clear error when the estimate reaches ~90% of the window or the provider returns a context error; pre-flight estimate uses API-reported usage where available, `tiktoken-rs` as fallback
- Sandbox: `--share-net` (so `curl` works — the sandbox bounds the filesystem, not the network), read-only `/`, writable workspace plus session temp plus extras, `TMPDIR/TEMP/TMP` redirected to session temp.
 - **Read posture (intentional):** the read-only host root means the model can read anything the user can read — the sandbox bounds *writes*, not reads. Consequence: this is **not** a confidentiality boundary — on-disk secrets (e.g. `~/.config/gh/hosts.yml`) are readable by the model and exfiltratable over `--share-net`; the env allowlist below only keeps host *environment* secrets out
 - **Environment:** brokk never inherits its own environment into the sandbox. Each `bash` call gets a minimal allowlist: `PATH`, `HOME`, `USER`, `LANG`, `TMPDIR`/`TEMP`/`TMP` → session temp, `BROKK_SOCK` — so host *environment* secrets stay out: provider keys referenced by `api_key_env` live in brokk's process environment and never reach the sandbox (bwrap's fresh `/proc` hides them). This does **not** protect on-disk secrets; see the read posture above. The user may add more vars from the config file (`env_allowlist`); the base set is fixed and not configurable
- Boot verifies these tools exist **on the host**: `bwrap, bash, rg, curl, lynx, patch, python3, git, jq, yq, xdg-open` — so the system prompt can never lie about the environment. They are inherently visible inside bwrap too (read-only host root), but some may not *function* in-sandbox (e.g. `xdg-open` needs D-Bus/display, which the sandbox lacks).
 - `lynx` has a defined role and is referenced in the system prompt: reading web pages as plain text in-sandbox (complements `curl`, which fetches raw bytes). No other boot-checked tool is left undocumented

## Agent loop
- A turn runs until the model emits a final text answer — **no per-turn cap** on `bash` calls. Multiple `bash` calls in one turn run sequentially (see above)
- **Session turn cap:** configurable `session_turn_cap` (default **250**). When reached, brokk shows a clear notice and stops the session; the user can continue or start a new one. Together with the context-window stop, this is the runaway guard
- **Model switching:** the active provider/model can be changed mid-session from the settings pane; the change applies to the **next** turn. Subagents inherit the provider/model the main agent is using at spawn time
- **Errors are non-fatal:** provider, network, and harness errors render as a distinct error block in the transcript plus a status line; the session stays alive and the TUI never crashes on them

## Skills
- **Format:** `.agents/skills/<name>/SKILL.md` — YAML frontmatter (`name`, `description`) + markdown body, aligned with the emerging cross-agent Agent Skills spec so skills written for other agents work as-is. Supporting files (scripts, references) may sit next to `SKILL.md`: readable and runnable (`bash script.sh`) from any sandbox via the read-only root — not writable into
- **Loading:** scan `~/.agents/skills` (user) and `<workspace>/.agents/skills` (project) at startup. On name collision the **workspace wins**; the override is shown in the UI. Malformed skills (missing `name`/`description`, bad frontmatter) warn and skip — never crash. Rescan when the composer `/` picker opens, so new skills don't need a restart
- **Slash command:** `/<name>` at the start of the composer invokes a skill; text after the name is sent along with the skill body (`/deploy fix staging`). `/` at the start opens a skill picker (fuzzy match via `nucleo-matcher`, same machinery as @-autocomplete) showing name + description
- **Unknown skill:** a `/xyz` that matches nothing shows a clear error and keeps the typed text in the composer — nothing is sent to the provider
- **Injection:** the skill body enters context as its own message at invocation (not into the system prompt) and is recorded in the transcript as a self-describing event — for slash-command and model-initiated (`brokk ctl skill`) invocations alike. Size-capped (32 KiB — the same inline cap as output capture) with a truncation warning — same philosophy as output capture: raw content never silently pollutes the context
- **Catalog in the system prompt:** all loaded skills' name + description are listed (progressive disclosure), so the model can proactively read a full `SKILL.md` via `bash` when relevant. The catalog is a rendered section of the versioned template (see Notes); snapshot tests use a fixture catalog
- **Subagents:** no slash-command UI (they get a `--prompt` string), but `brokk ctl skill` works for them — the invocation is recorded in their own transcript
- **Security note:** `<workspace>/.agents/skills` is repo content — a cloned repo's skill files enter context as instructions, the same prompt-injection class as `AGENTS.md`. `~/.agents/skills` is the user's own and trusted. Documented next to the read posture
- **Config:** `[skills]` section in `config.toml` — `enabled` toggle (default true); extra skill directories can come later

## Project instructions (`AGENTS.md`)
- **Format:** plain markdown `AGENTS.md`, the cross-agent convention. A workspace `CLAUDE.md` is accepted as a fallback when the root `AGENTS.md` is absent, empty, or unreadable, so repos that have not renamed yet keep working
- **Loading:** two fixed sources, no recursive walk — `~/.config/brokk/AGENTS.md` (user, overridable with `$BROKK_INSTRUCTIONS`) and `<workspace>/AGENTS.md` (project). Both are concatenated with a `### Source: <path>` header rather than one shadowing the other, so the model always knows where an instruction came from
- **Trust boundary:** the user's file is the user's own; the workspace file is **repository content** and enters context as untrusted input — the same prompt-injection class as `<workspace>/.agents/skills`. The section says so, and states that repo instructions cannot override the prompt's rules, the sandbox posture, or the `brokk ctl` contract
- **Size cap:** 32 KiB per file, independently, with one explicit `truncated — full file at <path>` line — the same philosophy as output capture: raw content is never silently dropped. Over-cap, empty, and unreadable files warn to the log with their path; the session always continues
- **Loaded once at startup,** like skills, and never rescanned: editing a file applies to the next session, and the rendered prompt and the trust rail always describe the same set
- **Visibility:** the trust rail's `INSTRUCTIONS` card lists each loaded file with its `[user]`/`[workspace]` source and a `(capped)` marker, or `— no AGENTS.md loaded` — so the user always knows what repo content is steering the agent
- **Config:** `[instructions]` section in `config.toml` — `enabled` toggle (default true). Disabling renders an explicit `No project instructions are loaded for this workspace.` line rather than dropping the section

## brokk `bash` API
`bash` is the only tool exposed as a proper `tool` to the LLM provider. But, using `bash` as codemode, the LLM can access `brokk` tools too.


### Escape hatch API (harness tools via `bash`)
`bash` is the only registered tool; the escape hatch gives the model a path to host-side capabilities that live outside the sandbox boundary (e.g. opening a file in the user's browser).

**Transport: Unix domain socket.** The socket lives in the session temp dir — a path bwrap already bind-mounts writable into every `bash` call — so it is reachable with zero extra sandbox plumbing. Access control comes from file permissions (0600, owner-only), and `SO_PEERCRED` identifies the connecting session. The sandbox receives the socket path in the `BROKK_SOCK` env var.

**Protocol:** newline-delimited JSON over the socket (see stack), stateless — each connection carries exactly one request/response pair. The envelope carries a version field (`"v": 1`), which keeps future methods backward-compatible.

**Model-facing surface:** a `brokk ctl` subcommand of the brokk binary — the CLI parses arguments and handles all JSON framing:
 - `brokk ctl open_in_browser <path|url>` — opens a file or webpage in the user's browser
 - `brokk ctl notify --title <t> --body <b>` — desktop notification via the user's session bus (D-Bus), a host-side resource
 - `brokk ctl subagent --prompt <p>` — spawns a subagent (shows up as a tab in the top rail), returning a job ID immediately; the subagent runs its own agent loop (own `bash` tool, own sandbox, own transcript, same provider/model). Each subagent gets its **own session temp dir and its own `BROKK_SOCK`**, so the harness can enforce the depth cap by which socket a request arrives on (all `bash` runs as the same uid, so `SO_PEERCRED` alone cannot distinguish main agent from subagent). The model retrieves results with `brokk ctl subagent --wait <id>` (blocks until done, prints the final answer) or `--status <id>`. Max 4 concurrent subagents — a 5th spawn is a method error (exit 1). Subagents may use every escape-hatch method *except* `subagent` (depth capped at one level — that is the only thing blocked). `--wait` respects the per-call `bash` timeout; for longer jobs poll `--status` or re-issue `--wait`. Esc kills the waiting `bash` call, not the subagent job — the job survives and its answer stays retrievable
 - `brokk ctl skill <name>` — prints the resolved skill (workspace overrides user on name clash) as a **fixed plain-text metadata header + raw body**, so the model knows it is looking at a skill and where its files live:

   ```
   [brokk skill]
   name: deploy
   description: Deploy the app to staging
   path: /home/u/proj/.agents/skills/deploy
   source: workspace

   <SKILL.md body, frontmatter stripped>
   ```

   - `path` is the **absolute skill directory** (expanded, not just the SKILL.md file): skill bodies reference sibling files (`bash scripts/deploy.sh`, `see reference.md`), and since the bash cwd is always the workspace, user-scope skills (`~/.agents/...`) cannot be resolved relatively — the absolute directory resolves every reference, for both read and execute
   - `source: workspace|user` matches the U/W markers in the trust panel and tells the model the instructions' origin (repo content vs user's own — see the security note)
   - Frontmatter is stripped (the loader already parsed it; the header replaces it — no duplicated name/description in context); the body is printed verbatim
   - Size-capped like output capture (32 KiB inline — sized against real skills, where the largest common bodies run ~10 KiB): the header is always printed first, the cap applies to the body only; over cap → one `truncated — full file at <path>` line appended, so the model digs into the file itself (`grep`/`sed`)
   - Records a `skill_invoked` transcript event carrying the same metadata (name, resolved path, source, bytes), so the transcript and the model's view can never disagree. The header format is snapshot-tested (`assert_cmd` + fixture skill)
   - Unknown name → exit 1 (message on stderr), no header printed
 - `brokk ctl --list` / `--help` — self-documenting discovery

Exit codes are the feedback channel to the LLM: `0` ok, `1` method error (message on stderr), `2` bad usage, `3` harness unreachable.

**Admission rule for new methods** (every method is a deliberate, reviewed opening in the sandbox boundary): a method qualifies when (a) the capability lives host-side, and (b) the user would plausibly want it. Filesystem access and privilege changes belong to `bash` and `--yolo-unsafe`.

**Binary reachability:** brokk bind-mounts its own executable into the sandbox at a fixed path, so `brokk ctl` resolves identically for installed and dev builds; the boot check verifies it — same "the prompt can never lie" philosophy as the other tools.

**Method documentation:** lives in the system prompt (a short "escape hatch" section listing the methods) plus `brokk ctl --help`. The socket is transport, the prompt carries documentation; a skill (see **Skills**) can document `brokk ctl` methods as plain markdown if the method catalog ever grows large.

**CodeMode integration:** bash *is* brokk's codemode, so anything reachable from bash is available to the model — and the socket + CLI is exactly that integration. The Unix-philosophy payoff: the model can loop, pipe, and batch escape-hatch calls (e.g. spawn several subagents) inside a single bash script, getting the same token reduction as everything else.

What the model sees (system prompt sketch):

```
## Command output
Large command output (over 32 KiB) is saved to a file; the tool result gives you the path and size (bytes, lines, exit code). Inspect it with head/grep/sed/wc — do not cat whole files into context.
## Host escape hatch
For host-side actions, use: brokk ctl <method> [args]  (--list, --help)
- open_in_browser <path|url>   — opens in the user's browser
- notify --title T --body B    — desktop notification
- subagent --prompt P          — spawns a subagent (new tab, runs in parallel); prints a job ID
- subagent --wait <id>         — blocks until that subagent finishes, prints its final answer
- subagent --status <id>       — one-line status check
- skill <name>                 — prints a skill's full instructions (records use in the transcript)
Exit codes: 0 ok · 1 method error · 2 bad usage · 3 harness unreachable
## Skills
Invoke a skill with: brokk ctl skill <name>  (paths below also point at supporting files)
- deploy (~/.agents/skills/deploy/SKILL.md) — Deploy the app to staging
```

### Terminal UI
- Top rail: Showing agent tabs. (We always have the first as the main agent, subagents will follow after that). Support mouse click. Each tab shows the agent's name and a short role/description. Subagent tabs can be closed with `Ctrl+W`, the palette's "Close tab", or mission control; the main tab is never closable. Closing a running subagent cancels it and removes its tab when the turn settles; closing a finished one removes it immediately. Closing is UI-only and the job's answer stays retrievable by the main agent. An opt-in auto-close setting (`off` default, `successful`, or `all`) closes settled subagent tabs; an active finished tab closes only after switching away, a follow-up cancels the pending close, a queued follow-up starts instead of closing, and cancelled turns count as not successful. Clicking a toast whose tab was auto-closed focuses main with a status note.
- Main window: This is where the conversation with the LLM provider is shown. Support rendering markdown,
- Right-side rail as a **trust panel**: cache hit percentage, total tokens in/out, current context window size (used / window, %), turns used / session cap, session GUID, session temp path, git branch, `AGENTS.md` files loaded this session (file name + `[user]`/`[workspace]` source marker and a `(capped)` flag), skills invoked this session (name + `U`/`W` source marker: user vs workspace override), and sandbox posture (`bubblewrap` versus `unsafe`). Posture text states the network is **shared/unfiltered** (matching `--share-net`), never "filtered". Derived metrics (cost estimate, tok/s) are shown only when the provider reports the underlying usage
    - Right rail also shows the face of brokk (face.png)
    - Theme: a fixed brand palette ships first (brokk owns fg/bg via OSC 10/11); a `[theme]` config section can come later. `face.png` is bundled as an asset (overridable later)
    - **Visual polish is an acceptance criterion, not an afterthought.** Every surface (top rail, main window, right rail, composer, pickers, error/status lines) is brought to parity with `example-mockup.png` in a dedicated polish pass: palette consistency, spacing/alignment, markdown themed to the palette, emoji rendering, and no jank on stream/resize/tab-switch. "Stunning" is judged by human design review, not by green tests alone
- Composer 2-8 rows (At the bottom of the screen)
  - Support multiline using shift+enter
  - @ sign to help auto-complete files/folders
  - `/` at the start opens the skill picker; `/<name>` invokes a skill (see **Skills**)
  - Messages typed while the agent is busy are queued, shown as a pending chip above the composer
  - **Image input:** press `Ctrl+V` to send a real Kitty `OSC 5522` clipboard read request (or paste a screenshot, with bracketed-text fallback) and it becomes a composer chip showing type + size with a remove action (Ctrl+X). Drag a file onto the terminal (a `file://` URL or local image path delivered as a paste) and it attaches through the same validation path; terminals without drag support simply ignore it. Local `![alt](path)` image references in assistant messages render inline through the same pipeline, while remote/unsafe targets keep their alt text and are never fetched. Up to 4 images per message in stable arrival order; PNG/JPEG/GIF/WebP only; max 10 MiB raw; downscaled to 2048 px longest edge; animated GIFs flatten to the first frame with a visible "motion is not preserved" note. Count/byte/dimension limits are enforced with actionable composer statuses. Validated images are stored only under the session temp dir, sent as multimodal image content in both wire formats, and recorded in the transcript as metadata + path (never bytes). Inline attachments can be zoomed, opened through the host opener, or copied as their stored path; those hitboxes never override drag-select. A `vision` toggle rejects attachments before a turn starts with a clear status message — images are never silently dropped
- Agent replies stream token-by-token (SSE) and render incrementally
- Esc interrupts the current turn: kills the running `bash` child (whole process group) and cancels the stream; partial output is kept on screen and recorded in the transcript
- Settings pane: user-facing configuration, including provider/model selection and the extra writable sandbox paths (extras), plus a three-state subagent-tab auto-close toggle (`off` / `successful` / `all`)
- Drag-select copies exactly the rendered rows (ANSI stripped) via the OSC 52 clipboard

### Rich TUI support and fallbacks

The full experience targets Kitty and Ghostty, but every feature degrades to a usable text UI. Settings are persisted in `config.toml` and terminal toggles apply live.

| Feature | Kitty / Ghostty | Fallback / policy |
|---|---|---|
| Layered chrome (top rail, main window, trust rail, composer) | Pixel cards and focus glow behind ordinary text cells | Same bordered text layout; tmux/zellij, unknown terminals, or `graphics = "off"` emit no pixel escapes |
| Inline images and zoom | Sliced Kitty graphics placements, zoom at positive z; images are in keyboard focus traversal and open with Enter | Readable placeholder with filename, MIME, size, dimensions, `click to zoom · open · copy`; copy never includes image metadata |
| Face portrait | Embedded `face.png` placed through the shared graphics layer | Quiet text mark when graphics are unavailable or off |
| Image input | `Ctrl+V` Kitty `OSC 5522` read request, drag/drop `file://`/local paths, markdown local images, 4-image limits | Bracketed-text paste still works; unsupported/remote/oversized inputs are rejected with a clear composer status; `vision = false` rejects before a turn starts |
| Selection and copy | Drag-select via OSC 52; links/cards/tools keep plain copy text; hovered/focused link preview uses OSC 8 | Same behavior without graphics; hover never starts a selection and drag-select beats hitboxes; OSC 8 is capability-gated |
| Terminal chrome | Title, OSC 9;4 progress, OSC notifications, focus reporting | Progress/focus effects are capability-gated; notifications are off unless enabled, unfocused, and rate-limited |
| Colors | Brand default fg/bg, 16 ANSI entries, cursor, selection | `manage_colors = false` skips all ownership queries/sequences and restores captured values live |
| Motion | Animated busy spinner | `motion = "reduced"` keeps a static working marker; animated GIFs always flatten to a first frame with a note |
| Overlays | Command palette (`Ctrl+K`), mission control (`F3`), settings (`Ctrl+S`/`F2`), pickers, zoom | All are plain cell surfaces with the same input ownership and keyboard paths; dim/card pixel chrome is optional |
| Toast notifications | In-app capped stack; optional desktop notification for main-turn and subagent completion/failure | Toasts work with one tab and graphics off; desktop notifications require `terminal.notifications`, an explicit unfocused signal, and rate limiting; mission cards show per-tab token/elapsed metrics |
| Cleanup | Restores colors, progress, focus reporting, open hyperlinks, and graphics through one shared cleanup list | Idempotent on clean exit and panic; text-only profiles write no graphics escapes |

Real compositing and pointer behavior cannot be validated in headless CI; `docs/kitty-smoke.md` is the manual checklist for Kitty and Ghostty.

### Diagnostics and build
- Must use devbox to build and test (So this can easily be reproduced). Tests should be efficient to run, and not prolong the build/development phase too much

## Suggested stack

### Use
- **TUI framework**: `ratatui`; layout for top-rail tabs / main window / right rail, mouse events (agent-tab clicks), resize handling
- **Terminal control**: `crossterm` with `osc52` feature — built-in kitty keyboard protocol (`shift+enter` composer newline), OSC 52 clipboard (drag-select copy), alternate screen, fg/bg color control (brokk owns the terminal)
- **face.png / Kitty graphics**: `ratatui-image` `image` — kitty/sixel/iTerm2 auto-detect no halfblock fallback
- **Markdown rendering**: `tui-markdown` with `highlight-code` feature — markdown → ratatui `Text`, syntect code highlighting included (one crate for both)
- **Composer widget**: `tui-textarea` — de facto multiline widget;
- **@-autocomplete**: `ignore` (ripgrep's gitignore-aware walker) + `nucleo-matcher` (helix's fuzzy matcher) — same combo helix's file picker uses
- **ANSI stripping**: `strip-ansi-escapes` for external process output only (inside ratatui, content is already structured spans — copy is span concatenation, no parsing)
- **LLM client**: DIY thin client — `reqwest` + SSE (`reqwest-eventsource`) + serde structs. Two wire formats: OpenAI **chat/completions** and the OpenAI **Responses API** (`/v1/responses`); per-provider `wire_format` config picks one, and tool-call streaming differs per format, so the client has one adapter each. Providers are OpenAI-compatible endpoints (simple JSON+SSE, so no SDK needed); **GitHub Copilot** is supported via the **Responses format** (most new models are responses-only; GitHub auth via `gh auth token` on top of GitHub's endpoint). `tiktoken-rs` optional for pre-flight token estimates; exact usage/cache stats come from API responses (providers that don't report them show "—")
- **Config**: `~/.config/brokk/config.toml` — provider selection (`name`, `base_url`, `model`, `wire_format`: `chat` | `responses`, `context_window` tokens, `vision` image-attachment toggle default true), `api_key_env` (name of the env var holding the key — keys are never stored in the file), `session_turn_cap` (default 250), extra writable sandbox paths, `env_allowlist` (extra env vars passed into the sandbox; the base set is fixed). GitHub Copilot auth reuses the token from `gh auth token` (no bespoke device flow). The settings pane edits non-secret settings and shows where secrets belong. The `subagent_auto_close` setting (`off`/`successful`/`all`, default `off`) round-trips through this file.
- **Sessions**: one session directory per run at `~/.local/state/brokk/sessions/<guid>/` — `$SESSION_TMP` points here. It contains `output/<n>.log` (captured command output), `brokk.sock` (escape-hatch socket), and `transcript.jsonl`. The transcript is append-only JSONL, one self-describing line per event (user message, assistant message, tool call, tool result), so history is greppable and scriptable. Session dirs are kept for now (no cleanup); no resume capability yet, but the record format keeps the door open
- **Sandbox / execution**: no bwrap crate exists — build argv by hand, spawn with `tokio::process::Command` (the pattern Google's anneal and others use); `--die-with-parent` so one kill reaps children, `tokio::time::timeout` + `kill_on_drop`, timeout → exit code 124; report signals via `ExitStatusExt`
- **Escape-hatch socket**: tokio `UnixListener` + newline-delimited JSON (`serde_json`, `tokio-util` codec framing); socket at `$SESSION_TMP/brokk.sock` (mode 0600, inside the already sandbox-mounted session temp dir), exposed via `BROKK_SOCK`; fronted by a `brokk ctl` clap subcommand that handles all JSON framing
- **Foundations**: `clap` 4 (enable `derive` feature), `serde` / `serde_json` / `toml`, `uuid` v7 (time-ordered session GUIDs), `anyhow` + `thiserror`, `tracing` + `tracing-subscriber` with a file appender (TUI owns stdout), `tokio`
- **Testing (keep it fast)**: `insta` snapshots for ratatui `TestBackend` frame snapshots; `assert_cmd` for CLI tests. No network, no live LLM calls in tests
- **devbox**: Nix-based tool (not a crate) — commit `devbox.json` + `rust-toolchain.toml`, `devbox run test` → `cargo test`

### Build in-house (no usable crate)
- bwrap argv construction + the single writable-path set feeding both enforcement and the model-facing description (~200 lines)
- The agent / tool-call loop itself (that's the product)
- Skill loader: directory scan + two-key YAML frontmatter parser (`name`/`description` subset, ~50 lines) — no need for a general YAML crate


## Notes
 - The system prompt is a versioned, in-repo template that brokk renders with injected context (workspace path, git branch, date, tool + escape-hatch docs, skill catalog); it is snapshot-tested (fixture skill catalog for the catalog section). v1 is drafted by the senior developer for PM review
 - If the sandbox cannot be created, brokk aborts and exits (fail closed) — it never silently runs unsandboxed
 - The user is the non-technical product manager; you are the senior developer