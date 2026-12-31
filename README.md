# rewind

[![CI](https://github.com/hatimbenayad/rewind/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/hatimbenayad/rewind/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/hatimbenayad/rewind?color=2563eb)](https://github.com/hatimbenayad/rewind/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

**Time-travel flight recorder for coding agents** — silently snapshot uncommitted edits and scrub back to any working state in one keystroke.

![rewind snapshot timeline and live diff scrubber TUI](docs/demo.png)

> Pure Rust · 100% local · Zero git pollution · Cross-platform (Windows, Linux, macOS)

---

## Why `rewind`?

Autonomous coding agents (**Claude Code**, **Codex**, **OpenCode**, **Cursor**) often make 10–30 uncommitted file edits in a single session—and frequently break a working feature on step 14 of 20. Native `git` doesn't track intermediate uncommitted turns.

`rewind` quietly records every debounced file mutation into a compact, content-addressed blob store inside `<git-common-dir>/rewind/` (or `.rewind/` outside a Git repository) without ever touching your Git commit history, index, stashes, or branches. Scrub through every step in a fast TUI with live unified diffs, and restore any prior state safely.

### Key Guarantees
- **Zero Git Pollution:** Never creates temporary commits, branches, refs, or stashes.
- **Undoable Rewinds:** Every restore automatically saves a `pre-rewind` safety snapshot of your current working tree first, so you can never lose uncommitted work.
- **Fast & Bloat-Free:** Single native Rust binary with SHA-256 deduplicated zlib blobs, `.gitignore`-aware scanning (`node_modules/`, `target/`, `.git/` are never walked), and debounced burst grouping.
- **Cross-Platform & Accessible:** Works on Windows, Linux, and macOS; respects `NO_COLOR`.

---

## Installation

### Install Prebuilt Binary (No Rust Toolchain Needed)

**macOS (Apple Silicon):**
```sh
curl -fsSL https://github.com/hatimbenayad/rewind/releases/latest/download/rewind-v0.1.0-aarch64-apple-darwin.tar.gz | tar -xz
sudo mv rewind /usr/local/bin/rewind
```

**Linux (x86_64):**
```sh
curl -fsSL https://github.com/hatimbenayad/rewind/releases/latest/download/rewind-v0.1.0-x86_64-unknown-linux-gnu.tar.gz | tar -xz
sudo mv rewind /usr/local/bin/rewind
```

**Windows (PowerShell x64):**
```powershell
irm https://github.com/hatimbenayad/rewind/releases/latest/download/rewind-v0.1.0-x86_64-pc-windows-msvc.zip -OutFile rewind.zip
Expand-Archive rewind.zip -DestinationPath "$env:LOCALAPPDATA\rewind" -Force
```


### From Source (Cargo)
```bash
cargo install --path .
```

Or build a release binary directly:
```bash
cargo build --release
```

---

## Quick Start

### 1. Wrap any coding agent (or shell command)
```bash
rewind run -- claude
# or
rewind run --debounce-ms 300 -- codex
```
`rewind run` captures baseline step `#0`, runs your agent with full interactive terminal passthrough, groups rapid file-write bursts into clean steps, and prints a 1-line summary when the agent exits:
```text
[rewind] recorded 14 steps (1.2 MB). Run 'rewind' to scrub timeline.
```

### 2. Or watch an agent running in another terminal / IDE
```bash
rewind watch
```

### 3. Scrub timeline & restore in one keystroke
```bash
rewind
```
This launches the interactive **TUI Timeline Scrubber** (alias `rewind ui`).

---

## TUI Keybindings

| Key | Action |
| :--- | :--- |
| `↑` / `k`, `↓` / `j` | Scrub timeline steps (left pane) or scroll diff (right pane) |
| `PgUp` / `PgDn`, `g` / `G` | Jump by page or jump to newest / oldest step |
| `Tab` | Switch focus between Timeline and Diff Preview panes |
| `d` | Toggle diff target (`vs parent` ↔ `vs working tree`) |
| `Enter` | Restore working tree to selected step (with confirmation modal) |
| `s` | Capture a manual named checkpoint |
| `r` | Reload timeline from disk |
| `q` / `Ctrl+C` | Quit |

---

## CLI Reference

```text
rewind [--dir <PATH>] [COMMAND]
```

| Command | Description |
| :--- | :--- |
| `rewind` / `rewind ui` | Launch the interactive TUI timeline scrubber |
| `rewind run [--debounce-ms <ms>] [--label <text>] -- <cmd> [args...]` | Run `<cmd>` with interactive passthrough while recording debounced steps |
| `rewind watch [--debounce-ms <ms>]` | Foreground filesystem watcher for agents running elsewhere |
| `rewind log [--limit <n>] [--json]` | Print non-interactive timeline summary or structured JSON |
| `rewind restore <step-id> [--file <path>] [--yes]` | Safely restore full working tree or single file to `<step-id>` |
| `rewind clean [--keep <n>] [--all]` | Prune old snapshots and garbage-collect unreferenced blobs |

### Examples
```bash
# Inspect last 10 steps as JSON for scripting
rewind log --limit 10 --json

# Restore only a single file from step #7 without touching other files
rewind restore 7 --file src/main.rs

# Restore the entire working tree to step #5 without prompting
rewind restore 5 --yes

# Keep the latest 20 steps and reclaim unreferenced blob storage
rewind clean --keep 20
```

---

## Architecture

See [SPEC.md](SPEC.md) for the full architecture, on-disk content-addressed storage schema, restore semantics, and module layout.

```text
src/
├── main.rs         # CLI entry & command dispatch
├── cli.rs          # clap definitions
├── repo.rs         # repo root & <git-common-dir>/rewind/ resolver + .gitignore walker
├── store.rs        # content-addressed blob store, snapshot manifest, GC & safe restore
├── diff.rs         # fast unified diff generator & line-stat calculator (similar)
├── watcher.rs      # debounced filesystem watcher (notify) + burst grouper
├── runner.rs       # `rewind run -- <cmd>` transparent child process wrapper
└── tui.rs          # ratatui timeline scrubber + diff viewer + restore modal
```

## Development & GitFlow

- `main`: Tagged releases only.
- `develop`: Default integration branch.
- `feat/*`, `fix/*`: Feature and fix branches created off `develop`, merged via PR using Conventional Commits.

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

MIT — see [LICENSE](LICENSE).
