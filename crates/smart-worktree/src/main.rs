use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Parser, Debug)]
#[command(
    name = "smart-worktree",
    version,
    about = "Opt-in git worktree manager for AI coding agents"
)]
struct Cli {
    /// Repository path (defaults to current working directory)
    #[arg(long, global = true)]
    repo: Option<PathBuf>,

    /// Output machine-readable JSON
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Decide whether to work in-place or spin up an isolated worktree
    Acquire {
        /// Short task name / slug (e.g. fix-auth)
        #[arg(long)]
        task: String,

        /// PID of the long-lived process that owns the lock; the lock is stale once it exits.
        /// Without it the lock lasts until release or --stale-hours
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        pid: Option<u32>,

        /// Force creating a worktree even if repo is clean and idle
        #[arg(long)]
        force_worktree: bool,

        /// Base directory for worktrees relative to repo root
        #[arg(long, default_value = ".worktrees")]
        worktree_dir: String,

        /// Auto-reap locks older than this many hours (or whose owner PID is dead)
        #[arg(long, default_value_t = 24)]
        stale_hours: u64,
    },
    /// Release an active agent lock for a task
    Release {
        /// Short task name / slug to release
        #[arg(long)]
        task: String,
    },
    /// Show repository cleanliness, active locks, and worktrees
    Status {
        /// Hours after which a lock is considered stale even if its owner PID is alive or unknown
        #[arg(long, default_value_t = 24)]
        stale_hours: u64,
    },
    /// Remove merged agent worktrees and stale locks
    Cleanup {
        /// Base directory for worktrees relative to repo root
        #[arg(long, default_value = ".worktrees")]
        worktree_dir: String,

        /// Base branch to check merge status against (defaults to main/master/HEAD)
        #[arg(long)]
        base: Option<String>,

        /// Preview removals without deleting anything
        #[arg(long)]
        dry_run: bool,

        /// Also remove clean unmerged worktrees under worktree_dir
        #[arg(long)]
        all: bool,

        /// Auto-reap locks older than this many hours (or whose owner PID is dead)
        #[arg(long, default_value_t = 24)]
        stale_hours: u64,
    },
    /// Prune stale git worktree metadata and dead agent locks
    Prune {
        /// Auto-reap locks older than this many hours (or whose owner PID is dead)
        #[arg(long, default_value_t = 24)]
        stale_hours: u64,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct AgentLock {
    task: String,
    mode: String,
    path: String,
    /// Long-lived owner; `None` means the lock lasts until release or expiry.
    pid: Option<u32>,
    created_at_unix: u64,
}

#[derive(Serialize, Debug)]
struct LockStatus {
    #[serde(flatten)]
    lock: AgentLock,
    pid_alive: Option<bool>,
    stale: bool,
}

#[derive(Serialize, Debug)]
struct AcquireResult {
    mode: String,
    reason: String,
    path: String,
    branch: Option<String>,
    lock_file: String,
    reaped_stale_locks: Vec<String>,
}

#[derive(Serialize, Debug)]
struct StatusResult {
    repo_root: String,
    is_dirty: bool,
    dirty_files: usize,
    active_locks: Vec<LockStatus>,
    worktrees: Vec<String>,
}

#[derive(Serialize, Debug)]
struct CleanupItem {
    path: String,
    branch: Option<String>,
    action: String,
    reason: String,
}

#[derive(Serialize, Debug)]
struct CleanupResult {
    base_branch: String,
    dry_run: bool,
    reaped_stale_locks: Vec<String>,
    items: Vec<CleanupItem>,
}

fn sanitize_slug(raw: &str) -> String {
    let slug: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "agent-task".to_string()
    } else {
        trimmed
    }
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to execute git: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("git {} failed: {stderr}", args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn git_root(start: &Path) -> Result<PathBuf, String> {
    let out = run_git(start, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(out))
}

fn git_common_dir(root: &Path) -> Result<PathBuf, String> {
    let out = run_git(root, &["rev-parse", "--git-common-dir"])?;
    let p = PathBuf::from(out);
    if p.is_absolute() {
        Ok(p)
    } else {
        Ok(root.join(p))
    }
}

fn locks_path(root: &Path) -> Result<PathBuf, String> {
    Ok(git_common_dir(root)?.join("agent-locks"))
}

fn locks_dir(root: &Path) -> Result<PathBuf, String> {
    let dir = locks_path(root)?;
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create lock dir: {e}"))?;
    Ok(dir)
}

/// Serializes lock changes between processes until the returned file is dropped.
/// The OS frees it if the process dies. The file itself must never be deleted:
/// a waiter could then hold a lock on the old file while another locks a new one.
fn guard_locks(lock_dir: &Path) -> Result<File, String> {
    let path = lock_dir.join("guard.lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    fs4::FileExt::lock(&file).map_err(|e| format!("failed to lock {}: {e}", path.display()))?;
    Ok(file)
}

fn read_locks(lock_dir: &Path) -> Vec<(PathBuf, AgentLock)> {
    let mut locks = Vec::new();
    if let Ok(entries) = fs::read_dir(lock_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Ok(content) = fs::read_to_string(&path) {
                    if let Ok(lock) = serde_json::from_str::<AgentLock>(&content) {
                        locks.push((path, lock));
                    }
                }
            }
        }
    }
    locks
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .map(|o| {
                let s = String::from_utf8_lossy(&o.stdout);
                s.contains(&format!("\"{pid}\""))
            })
            .unwrap_or(false)
    }
}

fn is_lock_stale(lock: &AgentLock, now: u64, max_age_secs: u64) -> (Option<bool>, bool) {
    let alive = lock.pid.map(is_pid_alive);
    let expired = max_age_secs > 0 && now.saturating_sub(lock.created_at_unix) > max_age_secs;
    (alive, alive == Some(false) || expired)
}

fn reap_stale_locks(lock_dir: &Path, stale_hours: u64, dry_run: bool) -> Vec<String> {
    let now = now_unix();
    let max_age_secs = stale_hours.saturating_mul(3600);
    let mut reaped = Vec::new();

    for (path, lock) in read_locks(lock_dir) {
        let (_alive, stale) = is_lock_stale(&lock, now, max_age_secs);
        if stale {
            if !dry_run {
                let _ = fs::remove_file(&path);
            }
            reaped.push(lock.task);
        }
    }
    reaped
}

fn detect_base_branch(root: &Path, explicit: Option<&str>) -> String {
    if let Some(b) = explicit {
        return b.to_string();
    }
    for candidate in ["main", "master"] {
        if run_git(root, &["rev-parse", "--verify", candidate]).is_ok() {
            return candidate.to_string();
        }
    }
    "HEAD".to_string()
}

#[derive(Debug)]
struct WorktreeEntry {
    path: PathBuf,
    branch: Option<String>,
}

fn parse_porcelain_worktrees(porcelain: &str) -> Vec<WorktreeEntry> {
    let mut entries = Vec::new();
    let mut cur_path: Option<PathBuf> = None;
    let mut cur_branch: Option<String> = None;

    for line in porcelain.lines() {
        let line = line.trim();
        if line.is_empty() {
            if let Some(p) = cur_path.take() {
                entries.push(WorktreeEntry {
                    path: p,
                    branch: cur_branch.take(),
                });
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            cur_path = Some(PathBuf::from(rest));
        } else if let Some(rest) = line.strip_prefix("branch refs/heads/") {
            cur_branch = Some(rest.to_string());
        }
    }
    if let Some(p) = cur_path.take() {
        entries.push(WorktreeEntry {
            path: p,
            branch: cur_branch.take(),
        });
    }
    entries
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let start_dir = match cli.repo {
        Some(p) => p,
        None => match std::env::current_dir() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("Error determining current directory: {e}");
                return ExitCode::FAILURE;
            }
        },
    };

    let root = match git_root(&start_dir) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Error: not a git repository ({e})");
            return ExitCode::FAILURE;
        }
    };

    let res = match cli.command {
        Commands::Acquire {
            task,
            pid,
            force_worktree,
            worktree_dir,
            stale_hours,
        } => handle_acquire(
            &root,
            &task,
            pid,
            force_worktree,
            &worktree_dir,
            stale_hours,
            cli.json,
        ),
        Commands::Release { task } => handle_release(&root, &task, cli.json),
        Commands::Status { stale_hours } => handle_status(&root, stale_hours, cli.json),
        Commands::Cleanup {
            worktree_dir,
            base,
            dry_run,
            all,
            stale_hours,
        } => handle_cleanup(
            &root,
            &worktree_dir,
            base.as_deref(),
            dry_run,
            all,
            stale_hours,
            cli.json,
        ),
        Commands::Prune { stale_hours } => handle_prune(&root, stale_hours, cli.json),
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_acquire(
    root: &Path,
    task: &str,
    pid: Option<u32>,
    force_worktree: bool,
    worktree_dir: &str,
    stale_hours: u64,
    as_json: bool,
) -> Result<(), String> {
    let slug = sanitize_slug(task);
    let ldir = locks_dir(root)?;
    let _guard = guard_locks(&ldir)?;
    let reaped_stale_locks = reap_stale_locks(&ldir, stale_hours, false);
    let existing_locks = read_locks(&ldir);
    let other_active = existing_locks.iter().any(|(_, l)| l.task != slug);

    let porcelain = run_git(root, &["status", "--porcelain"])?;
    let is_dirty = !porcelain.is_empty();

    let (use_worktree, reason) = if force_worktree {
        (true, "force_worktree flag requested".to_string())
    } else if other_active {
        (
            true,
            "another active agent lock exists in this repository".to_string(),
        )
    } else if is_dirty {
        (true, "working tree has uncommitted changes".to_string())
    } else {
        (
            false,
            "working tree is clean and no other agent lock is active".to_string(),
        )
    };

    let (target_path, branch, mode) = if use_worktree {
        let wt_base = root.join(worktree_dir);
        fs::create_dir_all(&wt_base).map_err(|e| format!("failed to create worktree base: {e}"))?;
        let wt_path = wt_base.join(&slug);
        let branch_name = format!("agent/{slug}");

        if !wt_path.exists() {
            let wt_str = wt_path.to_string_lossy().to_string();
            let add_new = run_git(root, &["worktree", "add", "-b", &branch_name, &wt_str]);
            if add_new.is_err() {
                run_git(root, &["worktree", "add", &wt_str, &branch_name])?;
            }
        }
        (wt_path, Some(branch_name), "worktree".to_string())
    } else {
        (root.to_path_buf(), None, "in-place".to_string())
    };

    let lock_path = ldir.join(format!("{slug}.json"));
    let lock = AgentLock {
        task: slug,
        mode: mode.clone(),
        path: target_path.to_string_lossy().to_string(),
        pid,
        created_at_unix: now_unix(),
    };
    let lock_json = serde_json::to_string_pretty(&lock).map_err(|e| e.to_string())?;
    fs::write(&lock_path, lock_json).map_err(|e| format!("failed to write lock file: {e}"))?;

    let result = AcquireResult {
        mode,
        reason,
        path: target_path.to_string_lossy().to_string(),
        branch,
        lock_file: lock_path.to_string_lossy().to_string(),
        reaped_stale_locks,
    };

    if as_json {
        println!("{}", serde_json::to_string_pretty(&result).unwrap());
    } else {
        if !result.reaped_stale_locks.is_empty() {
            println!(
                "Reaped stale locks: {}",
                result.reaped_stale_locks.join(", ")
            );
        }
        println!("Mode:   {}", result.mode);
        println!("Reason: {}", result.reason);
        println!("Path:   {}", result.path);
        if let Some(b) = result.branch {
            println!("Branch: {b}");
        }
    }
    Ok(())
}

fn handle_release(root: &Path, task: &str, as_json: bool) -> Result<(), String> {
    let slug = sanitize_slug(task);
    let ldir = locks_dir(root)?;
    let _guard = guard_locks(&ldir)?;
    let lock_path = ldir.join(format!("{slug}.json"));
    let existed = lock_path.exists();
    if existed {
        fs::remove_file(&lock_path).map_err(|e| format!("failed to remove lock: {e}"))?;
    }
    if as_json {
        println!(
            "{}",
            serde_json::json!({ "task": slug, "released": existed })
        );
    } else if existed {
        println!("Released lock for task '{slug}'.");
    } else {
        println!("No active lock found for task '{slug}'.");
    }
    Ok(())
}

fn handle_status(root: &Path, stale_hours: u64, as_json: bool) -> Result<(), String> {
    let porcelain = run_git(root, &["status", "--porcelain"])?;
    let dirty_files = if porcelain.is_empty() {
        0
    } else {
        porcelain.lines().count()
    };
    let ldir = locks_dir(root)?;
    let now = now_unix();
    let max_age_secs = stale_hours.saturating_mul(3600);
    let active_locks: Vec<LockStatus> = read_locks(&ldir)
        .into_iter()
        .map(|(_, lock)| {
            let (pid_alive, stale) = is_lock_stale(&lock, now, max_age_secs);
            LockStatus {
                lock,
                pid_alive,
                stale,
            }
        })
        .collect();
    let wt_out = run_git(root, &["worktree", "list"])?;
    let worktrees: Vec<String> = wt_out.lines().map(|l| l.to_string()).collect();

    let status = StatusResult {
        repo_root: root.to_string_lossy().to_string(),
        is_dirty: dirty_files > 0,
        dirty_files,
        active_locks,
        worktrees,
    };

    if as_json {
        println!("{}", serde_json::to_string_pretty(&status).unwrap());
    } else {
        println!("Repo:         {}", status.repo_root);
        println!("Dirty files:  {}", status.dirty_files);
        println!("Active locks: {}", status.active_locks.len());
        for l in &status.active_locks {
            let tag = match (l.stale, l.pid_alive) {
                (true, _) => "STALE",
                (false, Some(_)) => "alive",
                (false, None) => "held",
            };
            let owner = l
                .lock
                .pid
                .map_or_else(|| "no pid".to_string(), |p| format!("pid {p}"));
            println!(
                "  - [{}|{}] {} ({owner}) -> {}",
                l.lock.mode, tag, l.lock.task, l.lock.path
            );
        }
        println!("Worktrees:");
        for w in &status.worktrees {
            println!("  - {w}");
        }
    }
    Ok(())
}

fn handle_cleanup(
    root: &Path,
    worktree_dir: &str,
    base: Option<&str>,
    dry_run: bool,
    all: bool,
    stale_hours: u64,
    as_json: bool,
) -> Result<(), String> {
    // A dry run must not create the lock folder or the guard file.
    let (ldir, _guard) = if dry_run {
        (locks_path(root)?, None)
    } else {
        let ldir = locks_dir(root)?;
        let guard = guard_locks(&ldir)?;
        (ldir, Some(guard))
    };
    let reaped_stale_locks = reap_stale_locks(&ldir, stale_hours, dry_run);
    let base_branch = detect_base_branch(root, base);

    let merged_out = run_git(root, &["branch", "--merged", &base_branch]).unwrap_or_default();
    let merged_branches: Vec<String> = merged_out
        .lines()
        .map(|l| {
            l.trim()
                .trim_start_matches("* ")
                .trim_start_matches("+ ")
                .to_string()
        })
        .collect();

    let wt_porcelain = run_git(root, &["worktree", "list", "--porcelain"])?;
    let wt_base = root.join(worktree_dir);
    let wt_base_norm = wt_base.canonicalize().unwrap_or_else(|_| wt_base.clone());

    let mut items = Vec::new();
    for wt in parse_porcelain_worktrees(&wt_porcelain) {
        let wt_norm = wt.path.canonicalize().unwrap_or_else(|_| wt.path.clone());
        if !wt_norm.starts_with(&wt_base_norm) {
            continue;
        }
        let dirty = run_git(&wt.path, &["status", "--porcelain"])
            .map(|s| !s.is_empty())
            .unwrap_or(true);
        if dirty {
            items.push(CleanupItem {
                path: wt.path.to_string_lossy().to_string(),
                branch: wt.branch,
                action: "skipped".to_string(),
                reason: "worktree has uncommitted changes".to_string(),
            });
            continue;
        }

        let is_merged = wt
            .branch
            .as_deref()
            .map(|b| merged_branches.iter().any(|m| m == b))
            .unwrap_or(false);

        if !is_merged && !all {
            items.push(CleanupItem {
                path: wt.path.to_string_lossy().to_string(),
                branch: wt.branch,
                action: "skipped".to_string(),
                reason: format!("branch is not merged into {base_branch} (use --all to remove)"),
            });
            continue;
        }

        let wt_str = wt.path.to_string_lossy().to_string();
        if !dry_run {
            run_git(root, &["worktree", "remove", &wt_str])?;
            if let Some(ref b) = wt.branch {
                if b.starts_with("agent/") {
                    let flag = if is_merged { "-d" } else { "-D" };
                    let _ = run_git(root, &["branch", flag, b]);
                }
            }
            if let Some(slug) = wt.path.file_name().and_then(|s| s.to_str()) {
                let _ = fs::remove_file(ldir.join(format!("{slug}.json")));
            }
        }

        items.push(CleanupItem {
            path: wt_str,
            branch: wt.branch,
            action: if dry_run { "would-remove" } else { "removed" }.to_string(),
            reason: if is_merged {
                format!("merged into {base_branch}")
            } else {
                "clean worktree removed via --all".to_string()
            },
        });
    }

    if !dry_run {
        let _ = run_git(root, &["worktree", "prune"]);
    }

    let res = CleanupResult {
        base_branch,
        dry_run,
        reaped_stale_locks,
        items,
    };

    if as_json {
        println!("{}", serde_json::to_string_pretty(&res).unwrap());
    } else {
        if !res.reaped_stale_locks.is_empty() {
            println!("Reaped stale locks: {}", res.reaped_stale_locks.join(", "));
        }
        if res.items.is_empty() {
            println!("No worktrees found under {worktree_dir}.");
        } else {
            for item in &res.items {
                println!(
                    "  - [{}] {} ({}) — {}",
                    item.action,
                    item.path,
                    item.branch.as_deref().unwrap_or("detached"),
                    item.reason
                );
            }
        }
    }
    Ok(())
}

fn handle_prune(root: &Path, stale_hours: u64, as_json: bool) -> Result<(), String> {
    let ldir = locks_dir(root)?;
    let _guard = guard_locks(&ldir)?;
    let reaped = reap_stale_locks(&ldir, stale_hours, false);
    run_git(root, &["worktree", "prune"])?;
    if as_json {
        println!(
            "{}",
            serde_json::json!({ "pruned": true, "reaped_stale_locks": reaped })
        );
    } else {
        println!("Pruned stale git worktrees.");
        if !reaped.is_empty() {
            println!("Reaped stale locks: {}", reaped.join(", "));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_task_slugs() {
        assert_eq!(sanitize_slug("Fix Auth / Bug!"), "fix-auth---bug");
        assert_eq!(sanitize_slug("   "), "agent-task");
        assert_eq!(sanitize_slug("refactor_api-2"), "refactor_api-2");
    }

    #[test]
    fn detects_dead_and_expired_locks() {
        let dead = AgentLock {
            task: "old".into(),
            mode: "in-place".into(),
            path: "/tmp".into(),
            pid: Some(0),
            created_at_unix: now_unix(),
        };
        let (alive, stale) = is_lock_stale(&dead, now_unix(), 3600);
        assert_eq!(alive, Some(false));
        assert!(stale);

        let expired = AgentLock {
            task: "expired".into(),
            mode: "in-place".into(),
            path: "/tmp".into(),
            pid: Some(std::process::id()),
            created_at_unix: 100,
        };
        let (alive2, stale2) = is_lock_stale(&expired, now_unix(), 3600);
        assert_eq!(alive2, Some(true));
        assert!(stale2);
    }

    #[test]
    fn parses_porcelain_worktree_list() {
        let sample = "worktree /repo\nHEAD abc\nbranch refs/heads/main\n\nworktree /repo/.worktrees/fix-auth\nHEAD def\nbranch refs/heads/agent/fix-auth\n";
        let entries = parse_porcelain_worktrees(sample);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].branch.as_deref(), Some("agent/fix-auth"));
    }
}
