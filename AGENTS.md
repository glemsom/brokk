## Build and test

Everything runs through devbox so the toolchain matches CI. Do not call `cargo`
directly; prefix it with `devbox run`.

- Test: `devbox run test` (wraps `cargo test`; unit, CLI, and `insta` snapshots).
- Single test or filter: `devbox run cargo test trust_panel`.
- Build: `devbox run cargo build`; release: `devbox run cargo build --release`.
- Lint: `devbox run cargo clippy --all-targets -- -D warnings`.
- Format before committing: `devbox run cargo fmt`.
- Run the TUI: `devbox run cargo run -- <args>`.

Snapshots: `cargo-insta` is not in the devbox, so review `.snap` diffs in git
after a failing run rather than using `cargo insta review`. To accept the
current output, rewrite them with
`INSTA_UPDATE=always devbox run cargo test <filter>`, then commit the updated
`.snap` files with the code change that caused them.

## Comments

Comment only what the code cannot show: invariants, safety/security
constraints, non-obvious "why", ordering/failure modes, and external protocol
details. Do not restate field/method names, write ticket history or "for
now"/"future" notes, or duplicate another module's contract. Prefer one
canonical place (`docs/`, module docs) and link to it.

## Agent skills

### Issue tracker

Issues are tracked in GitHub Issues on `glemsom/brokk` via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

Default five-role vocabulary: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: one `GLOSSARY.md` at the repo root; architecture contracts live
under `docs/architecture/`. See `docs/agents/domain.md`.