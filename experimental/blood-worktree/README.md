# Experimental Blood Sidecar

Keep [Blood](https://blood-lang.org/) experiments isolated here so pre-alpha compiler changes never break the Rust GitHub Actions release pipeline.

## Quick Start
```sh
curl -fsSL https://blood-lang.org/install.sh | sh
export PATH="$HOME/.blood/bin:$PATH"
blood guide
blood new blood-worktree
```

Great sidecar ideas for Blood's built-in `jsonrpc`, `bsqlite`, and algebraic effects:
1. A mock-free testable port of `smart-worktree` using typed filesystem/process effects.
2. A tiny SQLite temporal-memory MCP server (`remember` / `recall` with `valid_from` / `valid_to`).
