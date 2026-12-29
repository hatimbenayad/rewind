# rewind

**Time-travel flight recorder for coding agents** — silently snapshot uncommitted edits and scrub back to any working state in one keystroke.

> Pure Rust · 100% local · Zero git pollution · Cross-platform (Windows, Linux, macOS)

## Why `rewind`?

When autonomous coding agents (Claude Code, Codex, OpenCode, Cursor) run multi-step loops, they often make 10–30 uncommitted file edits in a single session—and frequently break a working feature on step 14 of 20. Native `git` doesn't capture intermediate uncommitted turns.

`rewind` quietly records every debounced file mutation into a compact, content-addressed blob store under `<git-common-dir>/rewind/` (never touching your git commit history, branches, or stashes), and gives you a fast TUI timeline scrubber to inspect diffs and restore any prior state safely.

## Status

MVP under active development on `develop`. See [SPEC.md](SPEC.md) for the architecture and CLI specification.

## License

MIT — see [LICENSE](LICENSE).
