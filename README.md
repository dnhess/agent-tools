# agent-tools

Lightweight, cross-platform Rust glue for a multi-agent AI coding workflow (**OpenCode**, **Herdr**, **Claude Code**, **Codex CLI**, **Gemini CLI**, and **Grok CLI**).

Designed to pair with a [`chezmoi`](https://www.chezmoi.io/) dotfiles repo: tagging a release (`v*`) triggers GitHub Actions to publish static binaries for Linux (`musl`), macOS (`arm64`), and Windows (`amd64`).

## Included Binaries

### 1. `smart-worktree`
Deterministic opt-in git worktree manager (**in-place by default, `.worktrees/<slug>` on conflict**) with stale-lock reaping and merged-worktree cleanup:

```sh
smart-worktree acquire --task fix-auth --json
smart-worktree acquire --task fix-auth --branch fix/auth --from origin/main
smart-worktree acquire --task review-42 --detach --from <commit>
smart-worktree status
smart-worktree release --task fix-auth
smart-worktree cleanup --dry-run
smart-worktree prune
```

`acquire` takes a lock that lasts until `release`, or until it is older than `--stale-hours` (24 by default, 0 for never). A long-lived caller can also pass its own process id with `--pid <PID>`, and the lock is then freed as soon as that process exits. `acp-router` and `agent-overnight` do this. Don't pass the id of a short-lived shell: the lock would be stale as soon as the shell exits. An agent that crashes without having given a `--pid` keeps its lock until you release it or it expires.

- **`--branch`, `--detach` and `--from`** always make a worktree. `--branch` names its branch (`agent/<task>` if left out), `--detach` leaves it without one, for reviews and tests, and `--from` sets the commit it starts from. If the task already has a folder or branch that doesn't match, `acquire` fails instead of handing it over.
- **The main checkout stays clean.** If git doesn't ignore the folder of worktrees yet, `acquire` adds it to `.git/info/exclude`.
- **Acquiring again** with the same task name and the same `--pid` (or none both times) returns the same folder and renews the lock. After a release, the task gets its old folder back on whatever branch it was left.
- **`acquire` fails instead of sharing a folder** if the task is already active under another owner or agent session, if another active task has the same short name ("Fix Auth" and "fix/auth" are both `fix-auth`), or if `.worktrees/<slug>` is not a worktree of this repo. Stop there; don't carry on in the main folder.
- **`acquire` also fails if git no longer recognises the task's folder**, for example because its `.git` file is gone. Git commands there would act on another checkout. The files stay as they are, and the error says how to repair the folder.
- **`claim`** is for hooks: it takes the checkout a file is in for an agent session that is about to edit it, and exits with code 3 if another session is editing there. A claim ends with `release --session <id>`, when its `--pid` exits, or 30 minutes after the last edit. An edit under a task's own lock renews that lock instead. A claim never sends its own session to a worktree, and agents started by that session can share the folder. Given several `--path`s, it claims all of their checkouts or none. Under a lock that names no session, such as one taken by `acp-router`, the first session to edit gets a claim too, which ends when that lock is released.
- **Every task and claim leaves a small record** in `~/.local/share/agent-runs/` (or `AGENT_RUNS_DIR`, which should be outside your repositories): the repo, folder and task, the sessions that worked on it and their agents, and the commit and branch at the start and end, with whether uncommitted work was left. It holds no prompts, output or code. A lock that expired says so. Repositories in the temporary folder have no record. Delete the files whenever you like.
- **`release`** needs the task's name (or its short name) and the `--pid` it was acquired with, if any. Otherwise it fails and the lock stays. `release --force` frees any lock; use it only when the agent is gone.
- **`cleanup`** never removes a worktree that is locked, contains another worktree, or is the one you are in. It removes those whose work is merged into `main` (or `master`, or `--base`), also by a squash merge, or only on the server as of your last fetch. `--all` also removes those with unmerged work, but keeps their branches. A worktree with uncommitted changes is skipped, and so is one whose commit is on no branch, tag or remote. With `--save`, that work is first saved in a commit under `refs/agent-saved/`, and the output says how to get it back. Only locks show that someone is still working in a worktree, so look at `--dry-run` first. A worktree with files that git ignores, such as `.env`, is always skipped, because git would delete them without asking. Folders that tools can fill again don't count: `node_modules`, `__pycache__`, and any with a [`CACHEDIR.TAG`](https://bford.info/cachedir/), such as Cargo's `target`.
- **`prune`** clears git's record of a worktree whose folder is gone, but only if the record holds no work. It keeps one that is locked, has staged changes or an unfinished merge or rebase, or has a commit that is on no branch, tag or remote. For each one it keeps, it prints the reason and the command that clears it anyway. `cleanup` leaves missing folders alone.

Upgrade all the binaries together. `acp-router` and `agent-overnight` now stop with an error if `smart-worktree` is missing or too old to understand them.

### 2. `agent-hook`
Makes coding agents use `smart-worktree`, by checking what they are about to do:

- The first file an agent edits claims that checkout for its session. Another session that tries to edit there is refused, and told how to get a folder of its own.
- `git worktree add` is refused, with the `smart-worktree acquire` command to use instead. In a throwaway test repository, `AGENT_HOOK=off git worktree add ...` still works.

It needs `smart-worktree` on the `PATH`. For Claude Code, add this to `hooks` in `~/.claude/settings.json`:

```json
"PreToolUse": [
  { "matcher": "Bash|PowerShell|Edit|Write|NotebookEdit",
    "hooks": [{ "type": "command", "command": "agent-hook", "timeout": 10 }] }
],
"SessionEnd": [
  { "hooks": [{ "type": "command", "command": "agent-hook" }] }
]
```

Grok reads that file too, in folders you've trusted. For Codex, put the same two entries under `hooks` in `~/.codex/hooks.json`, with the matcher `Bash|apply_patch`, and approve them with `/hooks`.

This is a guardrail, not a lock. A command inside a script or a quoted `"$(...)"` isn't seen, and neither are files changed from the shell. If the hook itself fails, the agent carries on and the error is shown. Ending a session frees what it claimed in the repository it's in; its claims elsewhere end with its process, or after 30 minutes without an edit. Set `AGENT_HOOK=off` to turn the hook off.

### 3. `acp-router`
Lightweight **Agent Client Protocol (ACP)** JSON-RPC 2.0 stdio proxy/router with optional `smart-worktree` dispatch (the agent runs in the chosen folder, and sessions inside your checkout move to the same subfolder there) and automatic Graphiti MCP injection into `session/new`.

```sh
acp-router --agent opencode --mcp-url http://127.0.0.1:8000/mcp/ --auto-worktree --task refactor-api
```

### 4. `agent-mem`
CLI for inspecting, searching, and recording cross-agent/cross-machine handoffs in Graphiti MCP (auto-reads `graphiti_url` from `~/.config/chezmoi/chezmoi.toml` or `GRAPHITI_URL`, and defaults `--group` to the current git repo name):

```sh
agent-mem status
agent-mem list
agent-mem search "why did we choose FalkorDB"
agent-mem handoff --summary "Finished API refactor; next step is running integration tests on agent-vm"
```

### 5. `agent-doctor`
Health check across installed CLIs (including `grok` and `rtk`), whether all agent-tools are from the same release, Tailscale status, Graphiti `/health`, `chezmoi` drift and upstream staleness, `~/.config/agent-rules/` + repo `docs/agents/project-goals.md`, active `gh` account vs. repo remote owner, and leftover `.worktrees/` or agent locks. It runs everything side by side, and leaves out locks and worktrees that are in use:

```sh
agent-doctor
agent-doctor --scan-dir C:\dev --json
```

### 6. `agent-overnight`
Unattended run wrapper that acquires an opt-in `smart-worktree`, executes `claude`, `opencode`, `codex`, or `gemini` headlessly (locally or detached inside `tmux` on a remote host like `dnhess@agent-vm`), writes a structured Markdown morning report, and optionally records a milestone in Graphiti:

```sh
agent-overnight --task refactor-auth --prompt-file prompt.md --agent claude --record-memory
agent-overnight --task nightly-audit --prompt-file prompt.md --remote dnhess@agent-vm --remote-dir /home/you/my-repo
```

Give `--remote-dir` as an absolute path on the remote machine, because `~` is expanded by your local shell or passed through quoted, never expanded to the remote home directory.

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
git tag v0.3.0 && git push origin v0.3.0
```
