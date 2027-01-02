use clap::Parser;
use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "agent-doctor",
    version,
    about = "Health check across multi-agent CLIs, Tailscale, Graphiti MCP, chezmoi, GitHub auth, and git worktrees"
)]
struct Cli {
    /// Repository directory to inspect for git/GitHub identity & worktrees (defaults to cwd)
    #[arg(long)]
    repo: Option<PathBuf>,

    /// Optional parent directory of repos to scan for stale agent locks or .worktrees (e.g. C:\dev)
    #[arg(long)]
    scan_dir: Option<PathBuf>,

    /// Output machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Serialize, Debug)]
struct CheckItem {
    name: String,
    status: String, // OK | WARN | FAIL
    detail: String,
}

#[derive(Serialize, Debug)]
struct DoctorReport {
    ok: bool,
    checks: Vec<CheckItem>,
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn run_cmd(prog: &str, args: &[&str]) -> Option<(bool, String)> {
    let out = Command::new(prog).args(args).output().ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let combined = if stdout.is_empty() { stderr } else { stdout };
    Some((out.status.success(), combined))
}

/// The output of a command that succeeds. One that waits for the network is stopped after
/// about four seconds.
fn output_soon(command: &mut Command) -> Option<String> {
    let quiet = command.stdin(Stdio::null()).stderr(Stdio::null());
    let mut child = quiet.stdout(Stdio::piped()).spawn().ok()?;
    for _ in 0..160 {
        if let Some(status) = child.try_wait().ok()? {
            let out = child.wait_with_output().ok().filter(|_| status.success())?;
            return Some(String::from_utf8_lossy(&out.stdout).trim().to_string());
        }
        thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

fn run_cmd_variants(variants: &[&str], args: &[&str]) -> Option<(bool, String)> {
    for prog in variants {
        if let Some(res) = run_cmd(prog, args) {
            return Some(res);
        }
    }
    None
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_string()
}

fn read_chezmoi_graphiti_url() -> Option<String> {
    let path = home_dir()?
        .join(".config")
        .join("chezmoi")
        .join("chezmoi.toml");
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("graphiti_url") {
            let rest = rest.trim().strip_prefix('=')?.trim();
            let unquoted = rest.trim_matches('"').trim_matches('\'');
            if !unquoted.is_empty() {
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

fn parse_github_owner(remote_url: &str) -> Option<String> {
    let trimmed = remote_url.trim().trim_end_matches(".git");
    if let Some(rest) = trimmed.strip_prefix("git@github.com:") {
        return rest.split('/').next().map(|s| s.to_string());
    }
    if let Some(idx) = trimmed.find("github.com/") {
        let rest = &trimmed[idx + "github.com/".len()..];
        return rest.split('/').next().map(|s| s.to_string());
    }
    None
}

/// Runs a check on every item at the same time, and lists what they found in order.
fn side_by_side<T: Sync>(
    items: &[T],
    check: impl Fn(&T, &mut Vec<CheckItem>) + Sync,
) -> Vec<CheckItem> {
    let check = &check;
    thread::scope(|scope| {
        let start = |item| {
            scope.spawn(move || {
                let mut found = Vec::new();
                check(item, &mut found);
                found
            })
        };
        let running: Vec<_> = items.iter().map(start).collect();
        let finish = |check: thread::ScopedJoinHandle<_>| check.join().unwrap();
        running.into_iter().flat_map(finish).collect()
    })
}

/// The tools of this workspace, which are released together.
const OUR_TOOLS: [&str; 5] = [
    "smart-worktree",
    "acp-router",
    "agent-mem",
    "agent-overnight",
    "agent-hook",
];

fn check_tools(checks: &mut Vec<CheckItem>) {
    let tools: &[(&str, &[&str], bool)] = &[
        ("chezmoi", &["chezmoi"], true),
        ("opencode", &["opencode.cmd", "opencode"], true),
        ("herdr", &["herdr"], false),
        ("claude", &["claude"], false),
        ("codex", &["codex"], false),
        ("gemini", &["gemini.cmd", "gemini"], false),
        ("grok", &["grok.cmd", "grok"], false),
        ("rtk", &["rtk"], false),
        ("smart-worktree", &["smart-worktree"], true),
        ("acp-router", &["acp-router"], true),
        ("agent-mem", &["agent-mem"], false),
        ("agent-overnight", &["agent-overnight"], false),
        ("agent-hook", &["agent-hook"], false),
        ("tailscale", &["tailscale"], false),
        ("gh", &["gh"], false),
    ];

    let mine = env!("CARGO_PKG_VERSION");
    checks.extend(side_by_side(tools, |(label, variants, required), found| {
        let (status, detail) = match run_cmd_variants(variants, &["--version"]) {
            Some((true, out)) => {
                let version = first_line(&out);
                if OUR_TOOLS.contains(label) && version != format!("{label} {mine}") {
                    let hint = "reinstall agent-tools";
                    let detail = format!("{version}, but agent-doctor is {mine} — {hint}");
                    ("WARN", detail)
                } else {
                    ("OK", version)
                }
            }
            _ => {
                let status = if *required { "FAIL" } else { "WARN" };
                (status, "not found on PATH".to_string())
            }
        };
        found.push(CheckItem {
            name: format!("tool:{label}"),
            status: status.into(),
            detail,
        });
    }));
}

fn check_tailscale(checks: &mut Vec<CheckItem>) {
    match run_cmd("tailscale", &["status", "--json"]) {
        Some((true, out)) => {
            if let Ok(v) = serde_json::from_str::<Value>(&out) {
                let state = v
                    .get("BackendState")
                    .and_then(|x| x.as_str())
                    .unwrap_or("Unknown");
                let self_name = v
                    .pointer("/Self/HostName")
                    .and_then(|x| x.as_str())
                    .unwrap_or("unknown");
                let online_peers: Vec<String> = v
                    .get("Peer")
                    .and_then(|p| p.as_object())
                    .map(|map| {
                        map.values()
                            .filter(|p| p.get("Online").and_then(|b| b.as_bool()) == Some(true))
                            .filter_map(|p| p.get("HostName").and_then(|h| h.as_str()))
                            .map(|s| s.to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                let status = if state == "Running" { "OK" } else { "WARN" };
                checks.push(CheckItem {
                    name: "tailscale".into(),
                    status: status.into(),
                    detail: format!(
                        "{state} as '{self_name}'; online peers: {}",
                        if online_peers.is_empty() {
                            "none".to_string()
                        } else {
                            online_peers.join(", ")
                        }
                    ),
                });
            } else {
                checks.push(CheckItem {
                    name: "tailscale".into(),
                    status: "WARN".into(),
                    detail: "could not parse tailscale status JSON".into(),
                });
            }
        }
        _ => checks.push(CheckItem {
            name: "tailscale".into(),
            status: "WARN".into(),
            detail: "tailscale CLI unavailable or not running".into(),
        }),
    }
}

fn check_graphiti(checks: &mut Vec<CheckItem>) {
    let Some(mcp_url) = read_chezmoi_graphiti_url() else {
        checks.push(CheckItem {
            name: "graphiti".into(),
            status: "WARN".into(),
            detail: "graphiti_url not set in ~/.config/chezmoi/chezmoi.toml".into(),
        });
        return;
    };
    let trimmed = mcp_url.trim_end_matches('/');
    let health_url = if let Some(base) = trimmed.strip_suffix("/mcp") {
        format!("{base}/health")
    } else {
        format!("{trimmed}/health")
    };

    match ureq::get(&health_url)
        .timeout(Duration::from_secs(4))
        .call()
    {
        Ok(resp) => {
            let body = resp.into_string().unwrap_or_default();
            let healthy = body.contains("healthy");
            checks.push(CheckItem {
                name: "graphiti".into(),
                status: if healthy { "OK" } else { "WARN" }.into(),
                detail: format!("{health_url} -> {body}"),
            });
        }
        Err(e) => checks.push(CheckItem {
            name: "graphiti".into(),
            status: "FAIL".into(),
            detail: format!("unreachable at {health_url}: {e}"),
        }),
    }
}

fn chezmoi_upstream_warning() -> Option<String> {
    let Some((true, src_dir)) = run_cmd("chezmoi", &["source-path"]) else {
        return None;
    };
    if src_dir.is_empty() {
        return None;
    }
    if let Some((true, count_str)) = run_cmd(
        "git",
        &["-C", &src_dir, "rev-list", "--count", "HEAD..@{u}"],
    ) {
        if let Ok(behind) = count_str.parse::<usize>() {
            if behind > 0 {
                return Some(format!(
                    "{behind} commit(s) behind upstream — run `chezmoi update`"
                ));
            }
        }
    }
    // The branch it follows, which may not be the default one of its origin.
    let branch = run_cmd("git", &["-C", &src_dir, "symbolic-ref", "HEAD"]);
    let upstream = branch.and_then(|(_, branch)| {
        let format = "--format=%(upstream:remotename) %(upstream:remoteref)";
        run_cmd("git", &["-C", &src_dir, "for-each-ref", format, &branch])
    });
    let upstream = upstream
        .as_ref()
        .and_then(|(_, names)| names.split_once(' '));
    let (remote, name) = upstream.unwrap_or(("origin", "HEAD"));
    let remote_head = output_soon(
        Command::new("git")
            .args(["-C", &src_dir, "ls-remote", remote, name])
            .env("GIT_TERMINAL_PROMPT", "0"),
    );
    if let (Some((true, local)), Some(remote_out)) = (
        run_cmd("git", &["-C", &src_dir, "rev-parse", "HEAD"]),
        remote_head,
    ) {
        if let Some(remote) = remote_out.split_whitespace().next() {
            if local != remote {
                return Some("source repo differs from origin — run `chezmoi update`".into());
            }
        }
    }
    None
}

fn check_chezmoi(checks: &mut Vec<CheckItem>) {
    match run_cmd("chezmoi", &["status"]) {
        Some((true, out)) if out.is_empty() => match chezmoi_upstream_warning() {
            Some(detail) => checks.push(CheckItem {
                name: "chezmoi".into(),
                status: "WARN".into(),
                detail,
            }),
            None => checks.push(CheckItem {
                name: "chezmoi".into(),
                status: "OK".into(),
                detail: "clean (0 drifted files)".into(),
            }),
        },
        Some((true, out)) => {
            let count = out.lines().count();
            checks.push(CheckItem {
                name: "chezmoi".into(),
                status: "WARN".into(),
                detail: format!("{count} file(s) differ from source — run `chezmoi diff`"),
            });
        }
        _ => checks.push(CheckItem {
            name: "chezmoi".into(),
            status: "WARN".into(),
            detail: "chezmoi not initialized or unavailable".into(),
        }),
    }
}

fn check_github_and_repo(repo_dir: &Path, checks: &mut Vec<CheckItem>) {
    let gh_user = run_cmd("gh", &["api", "user", "-q", ".login"])
        .filter(|(ok, _)| *ok)
        .map(|(_, u)| first_line(&u));

    let in_repo = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(repo_dir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()));

    if let Some(root) = in_repo {
        let remote = Command::new("git")
            .args(["remote", "get-url", "origin"])
            .current_dir(&root)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let email = Command::new("git")
            .args(["config", "user.email"])
            .current_dir(&root)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|| "unset".into());

        if let (Some(rem), Some(user)) = (remote.as_deref(), gh_user.as_deref()) {
            if let Some(owner) = parse_github_owner(rem) {
                if owner.eq_ignore_ascii_case(user) {
                    checks.push(CheckItem {
                        name: "github:identity".into(),
                        status: "OK".into(),
                        detail: format!(
                            "gh account '{user}' matches origin owner '{owner}' (git email: {email})"
                        ),
                    });
                } else {
                    checks.push(CheckItem {
                        name: "github:identity".into(),
                        status: "WARN".into(),
                        detail: format!(
                            "active gh account is '{user}' but repo origin owner is '{owner}' (git email: {email})"
                        ),
                    });
                }
            }
        } else if let Some(user) = gh_user {
            checks.push(CheckItem {
                name: "github:identity".into(),
                status: "OK".into(),
                detail: format!("active gh account: {user} (git email: {email})"),
            });
        }

        inspect_repo_locks(&root, checks);
    } else if let Some(user) = gh_user {
        checks.push(CheckItem {
            name: "github:identity".into(),
            status: "OK".into(),
            detail: format!("active gh account: {user}"),
        });
    }
}

fn git_output(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The folder all worktrees of a repository share, where smart-worktree keeps its locks.
fn git_common_dir(root: &Path) -> PathBuf {
    git_output(root, &["rev-parse", "--git-common-dir"])
        .map_or_else(|| root.join(".git"), |dir| root.join(dir))
}

/// The main checkout, which holds `.worktrees`.
fn main_worktree(root: &Path) -> PathBuf {
    let git_dir = git_output(root, &["rev-parse", "--git-dir"]).map(|dir| root.join(dir));
    let is_main =
        git_dir.and_then(|dir| dir.canonicalize().ok()) == git_common_dir(root).canonicalize().ok();
    let listed = git_output(root, &["worktree", "list", "--porcelain"]);
    let first = listed
        .as_deref()
        .and_then(|list| list.lines().next()?.strip_prefix("worktree "));
    let Some(first) = first.map(Path::new).filter(|_| !is_main) else {
        return root.to_path_buf();
    };
    // Git lists the main checkout first, but a submodule by its folder under .git/modules,
    // so ask for the checkout.
    git_output(first, &["rev-parse", "--show-toplevel"]).map_or(first.into(), PathBuf::from)
}

/// The folders of the locks that are still held, or `None` if `smart-worktree` can't say.
fn held_folders(root: &Path) -> Option<Vec<PathBuf>> {
    let root = root.to_str()?;
    let (_, status) = run_cmd("smart-worktree", &["--repo", root, "status", "--json"])?;
    let status: Value = serde_json::from_str(&status).ok()?;
    let locks = status["active_locks"].as_array()?.iter();
    let held = locks.filter(|lock| lock["stale"] == false);
    held.map(|lock| Some(PathBuf::from(lock["path"].as_str()?)))
        .collect()
}

/// Warns about locks and worktrees that are left over. Those of a task in progress are not.
fn inspect_repo_locks(root: &Path, checks: &mut Vec<CheckItem>) {
    let lock_dir = git_common_dir(root).join("agent-locks");
    let mut lock_count = 0usize;
    if let Ok(entries) = fs::read_dir(&lock_dir) {
        lock_count = entries
            .flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
            .count();
    }
    let mut held = Vec::new();
    if lock_count != 0 {
        held = held_folders(root).unwrap_or_default();
        lock_count = lock_count.saturating_sub(held.len());
    }
    let held: Vec<_> = held.iter().flat_map(|path| path.canonicalize()).collect();
    // With `--worktree-dir`, a folder here can hold the worktrees of several tasks.
    let is_held = |dir: &Path| {
        let dir = dir.canonicalize();
        dir.is_ok_and(|dir| held.iter().any(|path| path.starts_with(&dir)))
    };
    let wt_dir = main_worktree(root).join(".worktrees");
    let mut wt_count = 0usize;
    if let Ok(entries) = fs::read_dir(&wt_dir) {
        let dirs = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir());
        wt_count = dirs.filter(|dir| !is_held(dir)).count();
    }
    if lock_count > 0 || wt_count > 0 {
        let name = root.file_name().and_then(|s| s.to_str()).unwrap_or("repo");
        checks.push(CheckItem {
            name: format!("worktrees:{name}"),
            status: "WARN".into(),
            detail: format!(
                "{lock_count} agent lock(s), {wt_count} .worktrees/ dir(s) — run `smart-worktree --repo {} status`",
                root.display()
            ),
        });
    }
}

fn scan_workspace(scan_dir: &Path, checks: &mut Vec<CheckItem>) {
    let Ok(entries) = fs::read_dir(scan_dir) else {
        return;
    };
    let dirs = entries.flatten().map(|entry| entry.path());
    let repos: Vec<PathBuf> = dirs.filter(|p| p.join(".git").exists()).collect();
    // Each one starts a few programs, so don't start them all at once.
    for some in repos.chunks(8) {
        checks.extend(side_by_side(some, |repo, found| {
            inspect_repo_locks(repo, found)
        }));
    }
    checks.push(CheckItem {
        name: "workspace:scan".into(),
        status: "OK".into(),
        detail: format!(
            "scanned {} git repo(s) under {}",
            repos.len(),
            scan_dir.display()
        ),
    });
}

fn check_agent_rules(repo_dir: &Path, checks: &mut Vec<CheckItem>) {
    const REQUIRED_RULES: [&str; 2] = ["design-principles.md", "empirical-research.md"];
    let rules_dir = home_dir().map(|h| h.join(".config").join("agent-rules"));
    let missing: Vec<&str> = match rules_dir {
        Some(dir) => REQUIRED_RULES
            .into_iter()
            .filter(|f| !dir.join(f).is_file())
            .collect(),
        None => REQUIRED_RULES.to_vec(),
    };

    if !missing.is_empty() {
        checks.push(CheckItem {
            name: "agent-rules".into(),
            status: "WARN".into(),
            detail: format!(
                "missing {} in ~/.config/agent-rules/ — run interview-me",
                missing.join(", ")
            ),
        });
        return;
    }

    let repo_root = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(repo_dir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()));

    let detail = match repo_root {
        Some(root)
            if root
                .join("docs")
                .join("agents")
                .join("project-goals.md")
                .is_file() =>
        {
            "global rules present; repo docs/agents/project-goals.md present"
        }
        Some(_) => "global rules present; repo docs/agents/project-goals.md missing",
        None => "global rules present",
    };
    checks.push(CheckItem {
        name: "agent-rules".into(),
        status: "OK".into(),
        detail: detail.into(),
    });
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let repo_dir = cli
        .repo
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    type Check<'a> = &'a (dyn Fn(&mut Vec<CheckItem>) + Sync);
    let all: [Check; 7] = [
        &check_tools,
        &check_tailscale,
        &check_graphiti,
        &check_chezmoi,
        &|found| check_github_and_repo(&repo_dir, found),
        &|found| check_agent_rules(&repo_dir, found),
        &|found| {
            if let Some(dir) = &cli.scan_dir {
                scan_workspace(dir, found);
            }
        },
    ];
    let checks = side_by_side(&all, |check, found| check(found));

    let ok = !checks.iter().any(|c| c.status == "FAIL");
    let report = DoctorReport { ok, checks };

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
    } else {
        for c in &report.checks {
            println!("[{:4}] {:20} {}", c.status, c.name, c.detail);
        }
        println!(
            "\nOverall: {}",
            if report.ok { "HEALTHY" } else { "ISSUES FOUND" }
        );
    }

    if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn parses_github_owners() {
        assert_eq!(
            parse_github_owner("git@github.com:dnhess/agent-tools.git").as_deref(),
            Some("dnhess")
        );
        assert_eq!(
            parse_github_owner("https://github.com/dnhess/dotfiles").as_deref(),
            Some("dnhess")
        );
    }

    #[test]
    fn remotes_outside_github_have_no_github_owner() {
        assert_eq!(parse_github_owner("git@gitlab.com:dnhess/x.git"), None);
    }

    /// A workspace directory of repositories, removed again when dropped.
    struct Workspace(PathBuf);

    impl Workspace {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "agent-doctor-unit-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            Workspace(dir)
        }

        fn repo(&self, name: &str, locks: usize, worktrees: usize) -> PathBuf {
            let root = self.0.join(name);
            fs::create_dir_all(root.join(".git")).unwrap();
            for i in 0..locks {
                add_lock_file(&root, &format!("lock-{i}.json"));
            }
            for i in 0..worktrees {
                fs::create_dir_all(root.join(".worktrees").join(format!("task-{i}"))).unwrap();
            }
            root
        }
    }

    impl Drop for Workspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The only place these tests say where smart-worktree keeps its locks.
    fn add_lock_file(root: &Path, file_name: &str) {
        let dir = root.join(".git").join("agent-locks");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(file_name), "{}").unwrap();
    }

    fn worktree_warnings(root: &Path) -> Vec<CheckItem> {
        let mut checks = Vec::new();
        inspect_repo_locks(root, &mut checks);
        checks
    }

    #[test]
    fn repo_without_locks_or_worktrees_is_not_mentioned() {
        let ws = Workspace::new();
        assert!(worktree_warnings(&ws.repo("idle", 0, 0)).is_empty());
    }

    #[test]
    fn leftover_locks_and_worktrees_are_counted_in_a_warning() {
        let ws = Workspace::new();
        for (name, locks, worktrees) in [("locks", 2, 0), ("trees", 0, 1), ("both", 1, 3)] {
            let checks = worktree_warnings(&ws.repo(name, locks, worktrees));
            assert_eq!(checks.len(), 1, "{name}");
            assert_eq!(checks[0].name, format!("worktrees:{name}"));
            assert_eq!(checks[0].status, "WARN");
            let counts = format!("{locks} agent lock(s), {worktrees} .worktrees/ dir(s)");
            assert!(checks[0].detail.starts_with(&counts), "{checks:?}");
        }
    }

    #[test]
    fn stray_files_are_not_counted_as_locks_or_worktrees() {
        let ws = Workspace::new();
        let root = ws.repo("stray", 0, 0);
        add_lock_file(&root, "lock.tmp");
        fs::create_dir(root.join(".worktrees")).unwrap();
        fs::write(root.join(".worktrees").join("notes.txt"), "").unwrap();
        assert!(worktree_warnings(&root).is_empty());
    }

    #[test]
    fn workspace_scan_inspects_each_git_repo_and_nothing_else() {
        let ws = Workspace::new();
        ws.repo("busy", 1, 0);
        ws.repo("idle", 0, 0);
        fs::create_dir_all(ws.0.join("not-a-repo").join(".worktrees").join("x")).unwrap();
        fs::write(ws.0.join("file.txt"), "").unwrap();

        let mut checks = Vec::new();
        scan_workspace(&ws.0, &mut checks);

        let names: Vec<_> = checks.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["worktrees:busy", "workspace:scan"]);
        assert_eq!(checks[1].status, "OK");
        assert!(checks[1].detail.starts_with("scanned 2 git repo(s)"));
    }
}
