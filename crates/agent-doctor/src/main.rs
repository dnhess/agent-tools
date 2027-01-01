use clap::Parser;
use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "agent-doctor",
    version,
    about = "2-second health check across multi-agent CLIs, Tailscale, Graphiti MCP, chezmoi, GitHub auth, and git worktrees"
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

fn check_tools(checks: &mut Vec<CheckItem>) {
    let tools: &[(&str, &[&str], bool)] = &[
        ("chezmoi", &["chezmoi"], true),
        ("opencode", &["opencode.cmd", "opencode"], true),
        ("herdr", &["herdr"], false),
        ("claude", &["claude"], false),
        ("codex", &["codex"], false),
        ("gemini", &["gemini.cmd", "gemini"], false),
        ("rtk", &["rtk"], false),
        ("smart-worktree", &["smart-worktree"], true),
        ("acp-router", &["acp-router"], true),
        ("agent-mem", &["agent-mem"], false),
        ("agent-overnight", &["agent-overnight"], false),
        ("tailscale", &["tailscale"], false),
        ("gh", &["gh"], false),
    ];

    for (label, variants, required) in tools {
        match run_cmd_variants(variants, &["--version"]) {
            Some((true, out)) => checks.push(CheckItem {
                name: format!("tool:{label}"),
                status: "OK".into(),
                detail: first_line(&out),
            }),
            _ => checks.push(CheckItem {
                name: format!("tool:{label}"),
                status: if *required { "FAIL" } else { "WARN" }.into(),
                detail: "not found on PATH".into(),
            }),
        }
    }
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

fn check_chezmoi(checks: &mut Vec<CheckItem>) {
    match run_cmd("chezmoi", &["status"]) {
        Some((true, out)) if out.is_empty() => checks.push(CheckItem {
            name: "chezmoi".into(),
            status: "OK".into(),
            detail: "clean (0 drifted files)".into(),
        }),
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

fn inspect_repo_locks(root: &Path, checks: &mut Vec<CheckItem>) {
    let lock_dir = root.join(".git").join("agent-locks");
    let mut lock_count = 0usize;
    if let Ok(entries) = fs::read_dir(&lock_dir) {
        lock_count = entries
            .flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
            .count();
    }
    let wt_dir = root.join(".worktrees");
    let mut wt_count = 0usize;
    if let Ok(entries) = fs::read_dir(&wt_dir) {
        wt_count = entries.flatten().filter(|e| e.path().is_dir()).count();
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
    let mut scanned = 0usize;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() && p.join(".git").exists() {
            scanned += 1;
            inspect_repo_locks(&p, checks);
        }
    }
    checks.push(CheckItem {
        name: "workspace:scan".into(),
        status: "OK".into(),
        detail: format!("scanned {scanned} git repo(s) under {}", scan_dir.display()),
    });
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let repo_dir = cli
        .repo
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let mut checks = Vec::new();
    check_tools(&mut checks);
    check_tailscale(&mut checks);
    check_graphiti(&mut checks);
    check_chezmoi(&mut checks);
    check_github_and_repo(&repo_dir, &mut checks);
    if let Some(ref sd) = cli.scan_dir {
        scan_workspace(sd, &mut checks);
    }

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
}
