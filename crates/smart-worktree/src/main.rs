use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Parser, Debug)]
#[command(name = "smart-worktree", version, about = "Opt-in git worktree manager for AI coding agents")]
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

        /// Force creating a worktree even if repo is clean and idle
        #[arg(long)]
        force_worktree: bool,

        /// Base directory for worktrees relative to repo root
        #[arg(long, default_value = ".worktrees")]
        worktree_dir: String,
    },
    /// Release an active agent lock for a task
    Release {
        /// Short task name / slug to release
        #[arg(long)]
        task: String,
    },
    /// Show repository cleanliness, active locks, and worktrees
    Status,
    /// Prune stale git worktree metadata
    Prune,
}

#[derive(Serialize, Deserialize, Debug)]
struct AgentLock {
    task: String,
    mode: String,
    path: String,
    pid: u32,
    created_at_unix: u64,
}

#[derive(Serialize, Debug)]
struct AcquireResult {
    mode: String,
    reason: String,
    path: String,
    branch: Option<String>,
    lock_file: String,
}

#[derive(Serialize, Debug)]
struct StatusResult {
    repo_root: String,
    is_dirty: bool,
    dirty_files: usize,
    active_locks: Vec<AgentLock>,
    worktrees: Vec<String>,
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

fn locks_dir(root: &Path) -> Result<PathBuf, String> {
    let dir = git_common_dir(root)?.join("agent-locks");
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create lock dir: {e}"))?;
    Ok(dir)
}

fn read_locks(lock_dir: &Path) -> Vec<AgentLock> {
    let mut locks = Vec::new();
    if let Ok(entries) = fs::read_dir(lock_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Ok(content) = fs::read_to_string(&path) {
                    if let Ok(lock) = serde_json::from_str::<AgentLock>(&content) {
                        locks.push(lock);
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
            force_worktree,
            worktree_dir,
        } => handle_acquire(&root, &task, force_worktree, &worktree_dir, cli.json),
        Commands::Release { task } => handle_release(&root, &task, cli.json),
        Commands::Status => handle_status(&root, cli.json),
        Commands::Prune => handle_prune(&root, cli.json),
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
    force_worktree: bool,
    worktree_dir: &str,
    as_json: bool,
) -> Result<(), String> {
    let slug = sanitize_slug(task);
    let ldir = locks_dir(root)?;
    let existing_locks = read_locks(&ldir);
    let other_active = existing_locks.iter().any(|l| l.task != slug);

    let porcelain = run_git(root, &["status", "--porcelain"])?;
    let is_dirty = !porcelain.is_empty();

    let (use_worktree, reason) = if force_worktree {
        (true, "force_worktree flag requested".to_string())
    } else if other_active {
        (true, "another active agent lock exists in this repository".to_string())
    } else if is_dirty {
        (true, "working tree has uncommitted changes".to_string())
    } else {
        (false, "working tree is clean and no other agent lock is active".to_string())
    };

    let (target_path, branch, mode) = if use_worktree {
        let wt_base = root.join(worktree_dir);
        fs::create_dir_all(&wt_base).map_err(|e| format!("failed to create worktree base: {e}"))?;
        let wt_path = wt_base.join(&slug);
        let branch_name = format!("agent/{slug}");

        if !wt_path.exists() {
            let wt_str = wt_path.to_string_lossy().to_string();
            // Create branch if it doesn't exist, otherwise attach existing branch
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
        pid: std::process::id(),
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
    };

    if as_json {
        println!("{}", serde_json::to_string_pretty(&result).unwrap());
    } else {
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
    let lock_path = locks_dir(root)?.join(format!("{slug}.json"));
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

fn handle_status(root: &Path, as_json: bool) -> Result<(), String> {
    let porcelain = run_git(root, &["status", "--porcelain"])?;
    let dirty_files = if porcelain.is_empty() {
        0
    } else {
        porcelain.lines().count()
    };
    let ldir = locks_dir(root)?;
    let active_locks = read_locks(&ldir);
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
            println!("  - [{}] {} -> {}", l.mode, l.task, l.path);
        }
        println!("Worktrees:");
        for w in &status.worktrees {
            println!("  - {w}");
        }
    }
    Ok(())
}

fn handle_prune(root: &Path, as_json: bool) -> Result<(), String> {
    run_git(root, &["worktree", "prune"])?;
    if as_json {
        println!("{}", serde_json::json!({ "pruned": true }));
    } else {
        println!("Pruned stale git worktrees.");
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
}
