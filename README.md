# agent-tools

Lightweight, cross-platform Rust glue for a multi-agent AI coding workflow (**OpenCode**, **Herdr**, **Claude Code**, **Codex CLI**, **Gemini CLI**, and **Grok CLI**).

Designed to pair with a [`chezmoi`](https://www.chezmoi.io/) dotfiles repo: tagging a release (`v*`) triggers GitHub Actions to publish static binaries for Linux (`musl`), macOS (`arm64`), and Windows (`amd64`).

## Included Binaries

### 1. `smart-worktree`
Deterministic opt-in git worktree manager (**in-place by default, `.worktrees/<slug>` on conflict**) with stale-lock reaping and merged-worktree cleanup:

```sh
smart-worktree acquire --task fix-auth --json
smart-worktree status
smart-worktree release --task fix-auth
smart-worktree cleanup --dry-run
smart-worktree prune
```

`acquire` takes a lock that lasts until `release`, or until it is older than `--stale-hours` (24 by default). A long-lived caller can also pass its own process id with `--pid <PID>`, and the lock is then freed as soon as that process exits. `acp-router` and `agent-overnight` do this. Don't pass the id of a short-lived shell: the lock would be stale as soon as the shell exits. An agent that crashes without having given a `--pid` keeps its lock until you release it or it expires.

### 2. `acp-router`
Lightweight **Agent Client Protocol (ACP)** JSON-RPC 2.0 stdio proxy/router with optional `smart-worktree` dispatch and automatic Graphiti MCP injection into `session/new`.

```sh
acp-router --agent opencode --mcp-url http://127.0.0.1:8000/mcp/ --auto-worktree --task refactor-api
```

### 3. `agent-mem`
CLI for inspecting, searching, and recording cross-agent/cross-machine handoffs in Graphiti MCP (auto-reads `graphiti_url` from `~/.config/chezmoi/chezmoi.toml` or `GRAPHITI_URL`, and defaults `--group` to the current git repo name):

```sh
agent-mem status
agent-mem list
agent-mem search "why did we choose FalkorDB"
agent-mem handoff --summary "Finished API refactor; next step is running integration tests on agent-vm"
```

### 4. `agent-doctor`
2-second health check across installed CLIs (including `grok` and `rtk`), Tailscale status, Graphiti `/health`, `chezmoi` drift and upstream staleness, `~/.config/agent-rules/` + repo `docs/agents/project-goals.md`, active `gh` account vs. repo remote owner, and leftover `.worktrees/` or agent locks:

```sh
agent-doctor
agent-doctor --scan-dir C:\dev --json
```

### 5. `agent-overnight`
Unattended run wrapper that acquires an opt-in `smart-worktree`, executes `claude`, `opencode`, `codex`, `gemini`, or `grok` headlessly (with configurable `--sandbox` profiles and repeatable `--extra-arg` passthrough, locally or detached inside `tmux` on a remote host like `dnhess@agent-vm`), writes a structured Markdown morning report, and optionally records a milestone in Graphiti:

```sh
agent-overnight --task refactor-auth --prompt-file prompt.md --agent claude --record-memory
agent-overnight --task fix-lint --prompt-file prompt.md --agent grok --sandbox strict --extra-arg --model --extra-arg grok-4
agent-overnight --task nightly-audit --prompt-file prompt.md --remote dnhess@agent-vm --remote-dir ~/my-repo
```

## Checks

One command runs everything a pull request has to pass. CI runs the same script, so you don't need hosted runners to check your work:

```sh
cargo install --locked cargo-mutants --version 27.1.0   # once
scripts/check.sh
```

It checks formatting, runs clippy with warnings as errors, runs the tests, then uses [cargo-mutants](https://mutants.rs/) to plant small bugs in the lines you changed since `origin/main`. If the tests still pass with a bug planted, the check fails and names the line that needs a test.

Run one part with `scripts/check.sh lint`, `test` or `mutants`. `scripts/check.sh full` plants bugs in the whole workspace; it still fails today because older code has gaps. On Windows, use Git Bash.

## Building & Releasing

```sh
cargo test --workspace
cargo build --release --workspace
git tag v0.2.0 && git push origin v0.2.0
```
