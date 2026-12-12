# Project: Brokk
An AI assistant for GNU/Linux

## The idea
 - AI coding and assistant for GNU/Linux. **(No need to support Windows or MacOS)**
 - A stunning terminal application, making use of Kitty protocol, emojies amd colors to make a stunning TUI fell modern and responsive
- Programming language: Rust
- bwrap for sandbox
- **Terminal-native.** Full-screen alternate-screen TUI for humans, assumes a rich terminal like Ghostty. Assumes Kitty protocol for images. Renders answers in `markdown`. Brokk owns the terminal (including setting background/foreground colors)
- **Unix composition over bespoke tools.** File access, search, fetch, patch, HTTP all go through the shell.
- **Exactly 1 tool.** `bash` registered for the LLM provider
- **Sandboxed by default, explicit by design.** Every `bash` call runs in an unprivileged `bubblewrap` with a read-only host root and a writable set (workspace, session temp, configured extras). One writable-path set feeds both enforcement and the model-facing description so they cannot drift. 
-  `--yolo-unsafe` opts out of sandbox, and runs with user priviledges

## Where brokk is different from other AI Agents
Other AI agents will have specific native tools for specific tasks - due to the need to be cross-platform.
brokk **does not target crossplatform**, hence we do not have the same restrictions.
brokk has **one main tool**: `bash`
brokk follows the Unix philosofy of combining the powerfull GNU/Linux tools together, to get a task done. 
This can be either through chaining or piping commands together - or by writing a simple script if more advanced logic or state is required.
brokk enables the LLM to write small scripts, to for example spawn mutible tool calls in one turn - and thereby heavily reducing the total token usage. (The inspiration for this is CodeMode in Pi.dev - https://pi.dev/docs/latest/codemode)
brokk is using `bash` for codemode.


### Tools and sandbox
- `bash` (Always executed in sandbox, unless `--yolo-unsafe`)
 - Default timeout: 120s
 - Tell LLM about exit codes
- Sandbox: `--share-net` (so `curl` works — the sandbox bounds the filesystem, not the network), read-only `/`, writable workspace plus session temp plus extras, `TMPDIR/TEMP/TMP` redirected to session temp.
- Boot verifies `bwrap, bash, rg, curl, lynx, patch, python3, git, jq, yq, xdg-open` — so the system prompt can never lie about the environment.

### bash escape hatch
To use other harness specific tools, brokk offers an unix socket that has an API. This can be used to for example open a HTML file in the users browser (As this would else be restrictive in bwrap). This can also be used to interact with MCP servers.

### Terminal UI
- Top rail: Showing agent tabs. (We always have the first as the main agent, subagents will follow after that). Support mouse click
- Main window: This is where the conversation with the LLM provider is shown. Support rendering markdown,
- Right-side rail as a **trust panel**: cache hit percentage, turns against cap, total tokens in/out, currect context window size, session GUID, session temp path, git branch, and sandbox posture (`bubblewrap` versus `unsafe`).
    - Right rail also shows the face of brokk (face.png)
- Composer 2-8 rows (At the bottom of the screen)
  - Support multiline using shift+enter
  - @ sign to help auto-complete files/folders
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
- **LLM client**: DIY thin client — `reqwest` + SSE (`reqwest-eventsource`) + serde structs. There is no official Anthropic Rust SDK yet (crates.io `anthropic` is archived, name reserved); both target APIs are simple JSON+SSE. `tiktoken-rs` optional for pre-flight token estimates; exact usage/cache stats come from API responses
- **MCP**: `rmcp` 3.13 — official Model Context Protocol Rust SDK (client+server) for the escape hatch
- **Sandbox / execution**: no bwrap crate exists — build argv by hand, spawn with `tokio::process::Command` (the pattern Google's anneal and others use); `--die-with-parent` so one kill reaps children, `tokio::time::timeout` + `kill_on_drop`, timeout → exit code 124; report signals via `ExitStatusExt`
- **Escape-hatch socket**: tokio `UnixListener` + newline-delimited JSON (`serde_json`, `tokio-util` codec framing)
- **Foundations**: `clap` 4 (enable `derive` feature), `serde` / `serde_json` / `toml` (serde guarantees the fixed field order for `--format json`), `uuid` v7 (time-ordered session GUIDs), `anyhow` + `thiserror`, `tracing` + `tracing-subscriber` with a file appender (TUI/JSON owns stdout), `tokio`
- **Testing (keep it fast)**: `insta` snapshots for the batch JSON contract and ratatui `TestBackend` frame snapshots; `assert_cmd` for CLI + piped-stdin tests. No network, no live LLM calls in tests
- **devbox**: Nix-based tool (not a crate) — commit `devbox.json` + `rust-toolchain.toml`, `devbox run test` → `cargo test`

### Build in-house (no usable crate)
- bwrap argv construction + the single writable-path set feeding both enforcement and the model-facing description (~200 lines)
- The agent / tool-call loop itself (that's the product)


## Notes
 - If sandbox cannot be created, we about exit
 - The user is the non-technical product manager; you are the senior developer