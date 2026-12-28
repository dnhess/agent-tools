# agent-tools

Lightweight, cross-platform Rust glue for a multi-agent AI coding workflow (**OpenCode**, **Herdr**, **Claude Code**, **Codex CLI**, and **Gemini CLI**).

Designed to pair with a [`chezmoi`](https://www.chezmoi.io/) dotfiles repo: tagging a release (`v*`) triggers GitHub Actions to publish static binaries for Linux, macOS, and Windows.

## Included Binaries

### 1. `smart-worktree`
Deterministic opt-in git worktree manager. Enforces an **in-place by default, worktree on conflict** policy:
* Checks `git status --porcelain`, active worktrees, and active agent locks (`.git/agent-locks/`).
* If the repo is clean and no other agent holds a lock, it stays **in-place**.
* If the repo has unrelated dirty changes or another active agent is editing it, it creates an isolated worktree at `.worktrees/<slug>` on branch `agent/<slug>`.

```sh
# Decide whether to run in-place or spin up a worktree (machine-readable JSON)
smart-worktree acquire --task fix-auth --json

# Check current locks and worktrees
smart-worktree status

# Release an agent lock when done
smart-worktree release --task fix-auth

# Clean up stale worktrees
smart-worktree prune
```

### 2. `acp-router`
Lightweight **Agent Client Protocol (ACP)** JSON-RPC 2.0 stdio proxy/router. Sits between any ACP-compatible client (Zed, OpenCode, custom UI) and an underlying ACP agent (`claude-agent-acp`, `codex-acp`, `gemini --experimental-acp`, `opencode acp`):
* Optionally runs `smart-worktree acquire` before starting the agent session so conflicting threads automatically land in `.worktrees/<slug>`.
* Automatically injects a configured remote MCP server (such as Graphiti at `http://127.0.0.1:8000/mcp/`) into `session/new` requests so every agent shares the same memory layer.
* Forwards all JSON-RPC 2.0 frames cleanly over `stdio` without PTY scraping.

```sh
# Route to Claude Code via claude-agent-acp with Graphiti MCP injected
acp-router --agent claude --mcp-url http://127.0.0.1:8000/mcp/ --auto-worktree --task refactor-api

# Route to Codex or Gemini CLI
acp-router --agent codex
acp-router --agent gemini
acp-router --agent opencode
```

*(For advanced typed ACP proxy chains and conductor orchestration, see the official `agent-client-protocol` and `agent-client-protocol-conductor` Rust crates.)*

## Experimental Sidecars (`experimental/`)
* `experimental/blood-worktree/`: Notes and starter structure for experimenting with [Blood](https://blood-lang.org/) as a local sidecar without affecting Rust release CI.

## Building & Releasing

```sh
cargo test --workspace
cargo build --release --workspace
```

To publish a cross-platform GitHub Release:
```sh
git tag v0.1.0
git push origin v0.1.0
```
