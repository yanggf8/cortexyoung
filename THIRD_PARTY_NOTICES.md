# Third-Party Notices

This repository bundles or references the following third-party projects.
Only their licenses and attributions are listed here; their source is not
vendored.

## better-sqlite3

- **Project:** https://github.com/WiseLibs/better-sqlite3
- **License:** MIT
- **Usage:** The only runtime npm dependency of `cort` (`"better-sqlite3": "^11.10.0"` in `package.json`). Provides the SQLite binding for the per-project index. Installed via `npm ci --omit=dev` into `~/.local/share/cortexyoung/cort` by `install.sh`.

## ripgrep (rg)

- **Project:** https://github.com/BurntSushi/ripgrep
- **License:** MIT OR Unlicense
- **Usage:** Companion tool referenced in README and `skills/cort/SKILL.md`; not installed by this repo. Expected to be present on the host or embedded in Claude Code.

## Archived Cortex V6 dependencies (tag `v6-final` only)

The following were dependencies of the archived `cortex` CLI (preserved at `v6-final` and no longer installed by this repo):

- `@xenova/transformers` (BGE-small-en-v1.5) — Apache-2.0
- `@libsql/client` / Turso — MIT
- `web-tree-sitter` + `tree-sitter-*` grammars — MIT
