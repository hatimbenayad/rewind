# `rewind` — Architecture & MVP Specification

> **Time-travel flight recorder for coding agents** — silently snapshot uncommitted edits into a local content-addressed timeline and scrub back to any working state in one keystroke.

---

## 1. Non-Negotiable Core Principles

1. **Zero Git Pollution**
   - `rewind` never creates temporary git commits, stashes, refs, index entries, or branches.
   - All data lives in `<git-common-dir>/rewind/` when inside a Git repository (supporting standard repos, submodules, and `git worktree` via `.git` file + `commondir` resolution), or `<workspace>/.rewind/` outside a Git repository.
2. **Undoable Rewinds**
   - Every restore operation (full working tree or `--file <path>`) **always** captures a `pre-rewind` safety snapshot of the current working tree *before* mutating any file on disk.
   - Users can never permanently lose dirty uncommitted edits by rewinding.
3. **Native Anti-Bloat Speed**
   - Single static-feeling Rust binary with sub-20ms CLI startup.
   - Debounced filesystem watching (`notify`) and `.gitignore`-aware directory traversal (`ignore` crate) ensure `node_modules/`, `target/`, `.git/`, and `.rewind/` are never scanned or stored.
   - Identical file contents across snapshots are stored only once via SHA-256 content addressing + zlib (`flate2`) compression.
4. **Cross-Platform First**
   - First-class support for **Windows**, **Linux**, and **macOS**.
   - Relative paths inside manifests are always normalized to POSIX `/` separators; executable permissions (`0o755` vs `0o644`) are preserved on Unix.
5. **Minimalist Aesthetic**
   - High-contrast dark monochrome TUI with restrained steel-blue and warm-gold accents.
   - Respects the `NO_COLOR` environment variable; zero visual clutter.

---

## 2. CLI Interface (`clap` derive)

Global option available on all commands:
- `--dir <PATH>`: Target workspace directory (defaults to current working directory).

### Commands

| Command | Description |
| :--- | :--- |
| `rewind` / `rewind ui` | Launch the interactive **TUI Timeline Scrubber** (`ratatui` + `crossterm`). |
| `rewind run [--debounce-ms <ms>] [--label <text>] -- <cmd> [args...]` | Capture baseline snapshot, run `<cmd> [args...]` with transparent stdio passthrough while recording debounced file bursts, flush on exit, print 1-line summary, and propagate child exit code. |
| `rewind watch [--debounce-ms <ms>]` | Standalone background watcher for agents running in another terminal or IDE. Flushes and prints summary on `Ctrl+C`. |
| `rewind log [--limit <n>] [--json]` | Non-interactive timeline printout (human-readable table or JSON array for scripting). |
| `rewind restore <step-id> [--file <path>] [--yes]` | Capture `pre-rewind` safety snapshot, then restore the entire working tree (or a single `--file`) to `<step-id>`. Prompts unless `--yes` (`-y`) is given. |
| `rewind clean [--keep <n>] [--all]` | Prune old snapshots (`--keep <n>` keeps newest `n`; `--all` clears the timeline) and garbage-collect unreferenced blobs from the content-addressed store. |

### `rewind run` Exit Summary Format
```text
[rewind] recorded 14 steps (1.2 MB). Run 'rewind' to scrub timeline.
```

---

## 3. Interactive TUI Design (`src/tui.rs`)

### Layout
- **Header bar:** Workspace name, git branch / HEAD short SHA, total steps & store size, active diff mode (`Diff: vs parent` or `Diff: vs working tree`).
- **Left pane (36% width) — Timeline:**
  - Reverse-chronological list of snapshots (newest at top, selected by default) showing:
    - Step ID (`#14`), relative/local timestamp (`HH:MM:SS`), optional badge (`[pre-rewind]`, `[baseline]`, or user label)
    - Changed file count, `+insertions/-deletions`, and concise changed-file summary.
- **Right pane (64% width) — Live Diff Preview:**
  - Unified diff generated on the fly by `similar` between selected step `N` and `N.parent_id` (or between `N` and current working tree when toggled with `d`).
  - Clean monochrome chrome with subtle muted red/green/cyan diff lines (or plain ASCII prefixes when `NO_COLOR` is set).
  - Binary files display size metadata (`Binary file differs: 14.2 KB -> 15.1 KB`) instead of garbled bytes.
- **Footer bar:** Keybinding legend and transient status toast messages.

### Keybindings
| Key | Action |
| :--- | :--- |
| `Up` / `k`, `Down` / `j` | Scrub snapshots (left pane) or scroll diff (right pane) |
| `PgUp` / `PgDn`, `g` / `G` | Jump page / jump to newest or oldest |
| `Tab` | Switch focus between Timeline and Diff panes |
| `d` | Toggle diff target (`vs parent` <-> `vs working tree`) |
| `Enter` | Open confirmation modal to restore working tree to selected step |
| `s` | Open input modal to capture a manual named checkpoint |
| `r` | Reload timeline from disk |
| `q` / `Ctrl+C` | Quit TUI |

---

## 4. Content-Addressed Storage Engine (`src/store.rs`)

### On-Disk Layout
```text
<git-common-dir>/rewind/          # or <workspace>/.rewind/ outside git
├── blobs/
│   └── <2-char-hex>/<sha256-hex> # zlib-compressed raw file contents
├── steps/
│   └── <id>.json                 # immutable snapshot manifest
└── store.lock                    # cross-process lock file for atomic step allocation
```

### Snapshot Manifest (`steps/<id>.json`)
```json
{
  "id": 14,
  "parent_id": 13,
  "timestamp": "2026-12-29T13:55:00.123456Z",
  "label": null,
  "git_head": "37d9ace1234567890abcdef1234567890abcdef1",
  "git_branch": "feat/mvp-core",
  "tree": {
    "src/main.rs": {
      "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
      "size": 1240,
      "mode": 33188
    }
  },
  "changes": [
    {
      "path": "src/main.rs",
      "kind": "Modified",
      "insertions": 12,
      "deletions": 4
    }
  ]
}
```

### Integrity & Concurrency
- **Atomic writes:** Both blobs and step manifests are written to temp files in their destination directory and atomically renamed into place.
- **File size safety limit:** Regular files exceeding `50 MiB` are skipped with a warning so massive artifacts never stall the watcher. Symlinks are skipped to avoid escaping the workspace root.
- **Garbage collection (`clean`):** Computes the set of SHA-256 hashes referenced by all surviving `steps/*.json` manifests and removes any blob files outside that reachable set, plus empty prefix directories.

### Restore Semantics
When restoring the working tree to target step `N`:
1. Capture a `pre-rewind` safety snapshot of the current working tree (labeled `pre-rewind`).
2. Compute the set of timeline-tracked paths to delete:
   - Every path present in the current `pre-rewind` tree (or any step with `id > N`) that is absent from `N.tree`.
   - Because snapshots only scan `.gitignore`-filtered files, untracked gitignored files (`target/`, `node_modules/`, ignored `.env`, etc.) are **never** deleted.
3. Delete those post-`N` files and prune any empty directories created beneath the workspace root.
4. Write or update each file in `N.tree` from the blob store (skipping files already matching both SHA-256 and Unix mode to minimize disk churn), recreating parent directories as needed.
5. On Unix platforms, restore the executable mode bit (`0o111`) recorded in `entry.mode`.

When restoring a single file (`--file <path>`):
1. Capture the `pre-rewind` safety snapshot first.
2. If `<path>` exists in `N.tree`, write its blob contents and Unix mode back to disk.
3. If `<path>` does not exist in `N.tree` but exists on disk as a tracked file, remove it; otherwise return a clear error.

---

## 5. Module Layout

```text
src/
├── main.rs         # CLI entry, error formatting, command dispatch
├── cli.rs          # clap derive CLI definitions
├── repo.rs         # repo root & <git-common-dir>/rewind/ resolver, git metadata, .gitignore walker
├── store.rs        # content-addressed blob store, snapshot manifest, GC, safe restore
├── diff.rs         # unified diff generator & line-stat calculator (similar)
├── watcher.rs      # debounced filesystem watcher (notify) + burst grouper
├── runner.rs       # `rewind run -- <cmd>` transparent child process wrapper
└── tui.rs          # ratatui timeline scrubber + diff viewer + restore & checkpoint modals
```

---

## 6. Crate Stack

| Concern | Crate |
| :--- | :--- |
| CLI parsing | `clap` (derive) |
| Error handling | `anyhow` |
| Serialization | `serde`, `serde_json` |
| Hashing & compression | `sha2`, `hex`, `flate2` |
| `.gitignore` traversal | `ignore` |
| Filesystem watching | `notify` |
| Unified diffs | `similar` |
| Interactive TUI | `ratatui`, `crossterm` |
| Timestamps | `chrono` |
| Cross-platform signals | `ctrlc` |
| File locking | `fs2` |
| Testing | `tempfile` (dev-dependency) |
