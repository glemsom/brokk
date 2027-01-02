# Domain Docs

How the engineering skills should consume this repo's domain documentation when exploring the codebase.

## Before exploring, read these

- **`GLOSSARY.md`** at the repo root: the domain vocabulary. Read the entries
  relevant to the topic.
- **`docs/architecture.md`** and the area contracts under `docs/architecture/`:
  the implementation contract for the area you're about to work in.

If a file doesn't exist, **proceed silently**. Don't flag its absence; don't
suggest creating it upfront. The `/domain-modeling` skill creates and refines
domain docs lazily when terms or decisions actually get resolved.

## Use the glossary's vocabulary

When your output names a domain concept (in an issue title, a refactor proposal, a hypothesis, a test name), use the term as defined in `GLOSSARY.md`. Don't drift to synonyms the glossary explicitly avoids.

If the concept you need isn't in the glossary yet, that's a signal: either you're inventing language the project doesn't use (reconsider) or there's a real gap (note it for `/domain-modeling`).
