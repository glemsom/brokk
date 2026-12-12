# Project: Brokk
An AI assistant for GNU/Linux

## The idea
 - AI coding and assistant for GNU/Linux. **(No need to support Windows or MacOS)**
 - A stunning terminal application, making use of Kitty protocol, emojis and colors to make a stunning TUI feel modern and responsive
- Programming language: Rust
- bwrap for sandbox
- **Terminal-native.** Full-screen alternate-screen TUI for humans, assumes a rich terminal like Ghostty. Assumes Kitty protocol for images. Renders answers in `markdown`. Brokk owns the terminal (including setting background/foreground colors)
- **Unix composition over bespoke tools.** File access, search, fetch, patch, HTTP all go through the shell.
- **Exactly 1 tool.** `bash` registered for the LLM provider
- **Sandboxed by default, explicit by design.** Every `bash` call runs in an unprivileged `bubblewrap` with a read-only host root and a writable set: the **workspace** (the folder brokk is launched from), the **session temp** dir, and any **configured extras** (extra writable paths the user adds via the TUI settings pane). One writable-path set feeds both enforcement and the model-facing description so they cannot drift. 
-  `--yolo-unsafe` is a launch flag: it opts out of the sandbox for the entire session and runs `bash` with the user's privileges

## Where brokk is different from other AI Agents
Other AI agents will have specific native tools for specific tasks - due to the need to be cross-platform.
brokk **does not target crossplatform**, hence we do not have the same restrictions.
brokk has **one main tool**: `bash`
brokk follows the Unix philosophy of combining the powerful GNU/Linux tools together, to get a task done. 
This can be either through chaining or piping commands together - or by writing a simple script if more advanced logic or state is required.
brokk enables the LLM to write small scripts, to for example spawn multiple tool calls in one turn - and thereby heavily reducing the total token usage. (The inspiration for this is CodeMode in Pi.dev - https://pi.dev/docs/latest/codemode)
brokk is using `bash` for codemode.

## Tools and sandbox
- `bash` (Always executed in sandbox, unless `--yolo-unsafe`)
 - Default timeout: 120s
 - Tell LLM about exit codes
- Sandbox: `--share-net` (so `curl` works — the sandbox bounds the filesystem, not the network), read-only `/`, writable workspace plus session temp plus extras, `TMPDIR/TEMP/TMP` redirected to session temp.
- Boot verifies these tools exist **on the host**: `bwrap, bash, rg, curl, lynx, patch, python3, git, jq, yq, xdg-open` — so the system prompt can never lie about the environment. They are inherently visible inside bwrap too (read-only host root), but some may not *function* in-sandbox (e.g. `xdg-open` needs D-Bus/display, which the sandbox lacks).

## brokk `bash` API
`bash` is the only tool exposed as a proper `tool` to the LLM provider. But, using `bash` as codemode, the LLM can access `brokk` tools too.


### Escape hatch API (harness tools via `bash`)
`bash` is the only registered tool; the escape hatch gives the model a path to host-side capabilities that live outside the sandbox boundary (e.g. opening a file in the user's browser).

**Transport: Unix domain socket.** The socket lives in the session temp dir — a path bwrap already bind-mounts writable into every `bash` call — so it is reachable with zero extra sandbox plumbing. Access control comes from file permissions (0600, owner-only), and `SO_PEERCRED` identifies the connecting session. The sandbox receives the socket path in the `BROKK_SOCK` env var.

**Protocol:** newline-delimited JSON over the socket (see stack), stateless — each connection carries exactly one request/response pair. The envelope carries a version field (`"v": 1`), which keeps future methods backward-compatible.

**Model-facing surface:** a `brokk ctl` subcommand of the brokk binary — the CLI parses arguments and handles all JSON framing:
 - `brokk ctl open_in_browser <path|url>` — opens a file or webpage in the user's browser
 - `brokk ctl notify --title <t> --body <b>` — desktop notification via the user's session bus (D-Bus), a host-side resource
 - `brokk ctl subagent --prompt <p>` — spawns a subagent (shows up as a tab in the top rail), enabling the model to fan out work from within a single bash script. Subagents cannot spawn further subagents (depth capped at one level)
 - `brokk ctl --list` / `--help` — self-documenting discovery

Exit codes are the feedback channel to the LLM: `0` ok, `1` method error (message on stderr), `2` bad usage, `3` harness unreachable. Complex payloads (rare): `jq -n '{...}' | brokk ctl call <method> -`.

**Admission rule for new methods** (every method is a deliberate, reviewed opening in the sandbox boundary): a method qualifies when (a) the capability lives host-side, and (b) the user would plausibly want it. Filesystem access and privilege changes belong to `bash` and `--yolo-unsafe`.

**Binary reachability:** brokk bind-mounts its own executable into the sandbox at a fixed path, so `brokk ctl` resolves identically for installed and dev builds; the boot check verifies it — same "the prompt can never lie" philosophy as the other tools.

**Method documentation:** lives in the system prompt (a short "escape hatch" section listing the methods) plus `brokk ctl --help`. The socket is transport, the prompt carries documentation; a skills layer can be added later as plain markdown pointing at `brokk ctl`, if the method catalog ever grows large.

**CodeMode integration:** bash *is* brokk's codemode, so anything reachable from bash is available to the model — and the socket + CLI is exactly that integration. The Unix-philosophy payoff: the model can loop, pipe, and batch escape-hatch calls (e.g. spawn several subagents) inside a single bash script, getting the same token reduction as everything else.

What the model sees (system prompt sketch):

```
## Host escape hatch
For host-side actions, use: brokk ctl <method> [args]  (--list, --help)
- open_in_browser <path|url>   — opens in the user's browser
- notify --title T --body B    — desktop notification
- subagent --prompt P          — spawns a subagent (new tab, runs in parallel)
Exit codes: 0 ok · 1 method error · 2 bad usage · 3 harness unreachable
```

### Terminal UI
- Top rail: Showing agent tabs. (We always have the first as the main agent, subagents will follow after that). Support mouse click
- Main window: This is where the conversation with the LLM provider is shown. Support rendering markdown,
- Right-side rail as a **trust panel**: cache hit percentage, total tokens in/out, current context window size, session GUID, session temp path, git branch, and sandbox posture (`bubblewrap` versus `unsafe`).
    - Right rail also shows the face of brokk (face.png)
- Composer 2-8 rows (At the bottom of the screen)
  - Support multiline using shift+enter
  - @ sign to help auto-complete files/folders
- Settings pane: user-facing configuration, including the extra writable sandbox paths (extras)
- Drag-select copies exactly the rendered rows (ANSI stripped) (Could be through clipboard via OSC 52 - other suggestions welcome)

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
- **LLM client**: DIY thin client — `reqwest` + SSE (`reqwest-eventsource`) + serde structs. Providers are **OpenAI-compatible** chat/completions endpoints (simple JSON+SSE, so no SDK needed); **GitHub Copilot** is also supported as a provider (GitHub auth on top of the OpenAI-compatible wire format). `tiktoken-rs` optional for pre-flight token estimates; exact usage/cache stats come from API responses
- **Sandbox / execution**: no bwrap crate exists — build argv by hand, spawn with `tokio::process::Command` (the pattern Google's anneal and others use); `--die-with-parent` so one kill reaps children, `tokio::time::timeout` + `kill_on_drop`, timeout → exit code 124; report signals via `ExitStatusExt`
- **Escape-hatch socket**: tokio `UnixListener` + newline-delimited JSON (`serde_json`, `tokio-util` codec framing); socket at `$SESSION_TMP/brokk.sock` (mode 0600, inside the already sandbox-mounted session temp dir), exposed via `BROKK_SOCK`; fronted by a `brokk ctl` clap subcommand that handles all JSON framing
- **Foundations**: `clap` 4 (enable `derive` feature), `serde` / `serde_json` / `toml` (serde guarantees the fixed field order for `--format json`), `uuid` v7 (time-ordered session GUIDs), `anyhow` + `thiserror`, `tracing` + `tracing-subscriber` with a file appender (TUI/JSON owns stdout), `tokio`
- **Testing (keep it fast)**: `insta` snapshots for the batch JSON contract and ratatui `TestBackend` frame snapshots; `assert_cmd` for CLI + piped-stdin tests. No network, no live LLM calls in tests
- **devbox**: Nix-based tool (not a crate) — commit `devbox.json` + `rust-toolchain.toml`, `devbox run test` → `cargo test`

### Build in-house (no usable crate)
- bwrap argv construction + the single writable-path set feeding both enforcement and the model-facing description (~200 lines)
- The agent / tool-call loop itself (that's the product)


## Notes
 - If sandbox cannot be created, we about exit
 - The user is the non-technical product manager; you are the senior developer