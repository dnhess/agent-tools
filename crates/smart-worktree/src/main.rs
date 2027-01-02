mod record;
mod save;

use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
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

        /// Make a worktree on this branch instead of agent/<task>
        #[arg(long, conflicts_with = "detach")]
        branch: Option<String>,

        /// Make a worktree without a branch, for reviews, tests and comparisons
        #[arg(long)]
        detach: bool,

        /// Make a worktree that starts from this commit, branch or tag [default: HEAD]
        #[arg(long, value_name = "COMMIT")]
        from: Option<String>,

        /// Base directory for worktrees, relative to the main worktree
        #[arg(long, default_value = ".worktrees")]
        worktree_dir: String,

        /// Auto-reap locks older than this many hours (or whose owner PID is dead)
        #[arg(long, default_value_t = 24)]
        stale_hours: u64,
    },
    /// Claim the checkout a file is in for an agent session, before the session edits it.
    /// Exits with code 3 if another session is editing there
    Claim {
        /// Id of the session; give it again for each session that started this one
        #[arg(long, required = true)]
        session: Vec<String>,

        /// The file or folder about to be edited. It doesn't have to exist yet. If it's given
        /// more than once, either all of their checkouts are claimed or none
        #[arg(long, required = true)]
        path: Vec<PathBuf>,

        /// PID of the agent's process; the claim ends when it exits
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        pid: Option<u32>,
    },
    /// Release an active agent lock for a task
    Release {
        /// Short task name / slug to release
        #[arg(long, required_unless_present = "session")]
        task: Option<String>,

        /// Release what this session claimed by editing, but not the tasks it acquired
        #[arg(long, conflicts_with_all = ["task", "pid", "force"])]
        session: Option<String>,

        /// PID that owns the lock, if it was acquired with one
        #[arg(long)]
        pid: Option<u32>,

        /// Release the lock whoever owns it. Only for a lock whose agent is gone
        #[arg(long)]
        force: bool,
    },
    /// Show repository cleanliness, active locks, and worktrees
    Status {
        /// Hours after which a lock is considered stale even if its owner PID is alive or unknown
        #[arg(long, default_value_t = 24)]
        stale_hours: u64,
    },
    /// Remove merged agent worktrees and stale locks
    Cleanup {
        /// Base directory for worktrees, relative to the main worktree
        #[arg(long, default_value = ".worktrees")]
        worktree_dir: String,

        /// Base branch to check merge status against (defaults to main/master/HEAD)
        #[arg(long)]
        base: Option<String>,

        /// Preview removals without deleting anything
        #[arg(long)]
        dry_run: bool,

        /// Also remove clean unmerged worktrees under worktree_dir; their branches are kept, and
        /// so are worktrees whose commit is on no branch, tag or remote
        #[arg(long)]
        all: bool,

        /// Also remove worktrees with work that is only there, after saving it in a commit under
        /// refs/agent-saved/
        #[arg(long)]
        save: bool,

        /// Auto-reap locks older than this many hours (or whose owner PID is dead)
        #[arg(long, default_value_t = 24)]
        stale_hours: u64,
    },
    /// Remove dead agent locks, and git's records of deleted worktrees that hold no work
    Prune {
        /// Auto-reap locks older than this many hours (or whose owner PID is dead)
        #[arg(long, default_value_t = 24)]
        stale_hours: u64,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct AgentLock {
    task: String,
    /// Task name as given, before it was turned into a slug. Older locks lack it.
    name: Option<String>,
    mode: String,
    path: String,
    /// Long-lived owner; `None` means the lock lasts until release or expiry.
    pid: Option<u32>,
    /// When the lock was taken or last renewed.
    created_at_unix: u64,
    /// The agent session that holds the lock, then any that started it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sessions: Vec<String>,
    /// Taken by `claim` because the session edited a file, not for a named task.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    claimed: bool,
    /// The file that records this piece of work, if there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    record: Option<String>,
}

impl AgentLock {
    fn belongs_to(&self, sessions: &[String]) -> bool {
        self.sessions.iter().any(|id| sessions.contains(id))
    }

    /// The lock after an edit by the first of `sessions`, which the others started.
    fn renewed(self, sessions: &[String], pid: Option<u32>) -> Self {
        if !self.claimed {
            return AgentLock {
                created_at_unix: now_unix(),
                ..self
            };
        }
        // A claim goes to the first session that both edits have in common, so that it doesn't
        // end with one of the agents which that session started.
        let shared = |id: &String| sessions.contains(id);
        let at = self.sessions.iter().position(shared).unwrap_or(0);
        let old_pid = self.pid.filter(|_| at == 0);
        let is_holder = self.sessions[at] == sessions[0];
        // The process only matters if it may have to be replaced.
        let is_checked = !is_holder || pid.is_none();
        let running = old_pid.filter(|pid| is_checked && is_pid_alive(*pid));
        let (sessions, pid) = if is_holder || running != old_pid {
            // A resumed session has a new process and maybe another parent. And an agent can
            // outlive the session that started it.
            (sessions.to_vec(), pid.or(running))
        } else {
            (self.sessions[at..].to_vec(), old_pid)
        };
        AgentLock {
            sessions,
            pid,
            created_at_unix: now_unix(),
            ..self
        }
    }

    fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.task)
    }
}

#[derive(Serialize, Debug)]
struct LockStatus {
    #[serde(flatten)]
    lock: AgentLock,
    pid_alive: Option<bool>,
    stale: bool,
}

/// What kind of worktree was asked for. Without any of these, one is made only if needed.
struct Start {
    force: bool,
    branch: Option<String>,
    detach: bool,
    from: Option<String>,
}

impl Start {
    fn needs_worktree(&self) -> bool {
        self.force || self.branch.is_some() || self.detach || self.from.is_some()
    }

    /// Checks the branch name and turns `from` into a commit id.
    fn resolve(mut self, root: &Path) -> Result<Self, String> {
        if let Some(name) = &self.branch {
            self.branch = Some(run_git(root, &["check-ref-format", "--branch", name])?);
        }
        // Without a branch there is only the commit to go by, so settle on one.
        let head = self.detach.then(|| "HEAD".to_string());
        if let Some(from) = self.from.take().or(head) {
            let commit = format!("{from}^{{commit}}");
            let args = ["rev-parse", "--verify", "--quiet", "--end-of-options"];
            let id = run_git(root, &[&args[..], &[&commit]].concat())
                .map_err(|_| format!("no commit '{from}' in this repository"))?;
            self.from = Some(id);
        }
        Ok(self)
    }

    /// Refuses the folder a task already has if it isn't what was asked for.
    fn check_folder(&self, root: &Path, wt: &WorktreeEntry) -> Result<(), String> {
        let head = wt.head.as_deref().unwrap_or_default();
        let contains = |from: &str| run_git(root, &["merge-base", "--is-ancestor", from, head]);
        let problem = match (&wt.branch, &self.branch, &self.from) {
            (Some(has), _, _) if self.detach => format!("is on branch '{has}'"),
            (has, Some(wanted), _) if has.as_ref() != Some(wanted) => {
                format!("is not on branch '{wanted}'")
            }
            (None, _, Some(_)) if !self.detach => "has no branch".to_string(),
            (None, _, Some(from)) if from != head => format!("is at commit {head}, not {from}"),
            // The task may have added commits of its own since.
            (Some(_), _, Some(from)) if contains(from).is_err() => {
                format!("does not contain commit {from}")
            }
            _ => return Ok(()),
        };
        Err(format!(
            "this task already has the folder {}, but it {problem}; choose another name",
            wt.path.display()
        ))
    }
}

#[derive(Serialize, Debug)]
struct AcquireResult {
    mode: String,
    reason: String,
    path: String,
    branch: Option<String>,
    commit: Option<String>,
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
    output_of(Command::new("git").args(args).current_dir(cwd))
}

fn output_of(git: &mut Command) -> Result<String, String> {
    let output = git
        .output()
        .map_err(|e| format!("failed to execute git: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let args: Vec<_> = git.get_args().map(OsStr::to_string_lossy).collect();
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

/// An unreadable lock is an error: skipping it would hand its folder to another task.
fn read_lock(path: &Path) -> Result<Option<AgentLock>, String> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("failed to read lock {}: {e}", path.display())),
    };
    serde_json::from_str(&content).map(Some).map_err(|e| {
        format!(
            "unreadable lock {}: {e} (delete it if no agent is using it)",
            path.display()
        )
    })
}

fn read_locks(lock_dir: &Path) -> Result<Vec<(PathBuf, AgentLock)>, String> {
    let fail = |e| format!("failed to read {}: {e}", lock_dir.display());
    let entries = match fs::read_dir(lock_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(fail(e)),
    };
    let mut locks = Vec::new();
    for entry in entries {
        let path = entry.map_err(fail)?.path();
        if path.extension().and_then(|s| s.to_str()) == Some("json") {
            if let Some(lock) = read_lock(&path)? {
                locks.push((path, lock));
            }
        }
    }
    Ok(locks)
}

/// Replaces the lock in one step, so a crash or a reader never sees half a file.
fn write_lock(path: &Path, lock: &AgentLock) -> Result<(), String> {
    let json = serde_json::to_string_pretty(lock).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, json)
        .and_then(|()| fs::rename(&tmp, path))
        .map_err(|e| format!("failed to write lock {}: {e}", path.display()))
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
            .ok()
            .filter(|o| o.status.success())
            // A sandbox may not let us look. That doesn't mean the process has ended.
            .is_none_or(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
    }
}

/// How long a session keeps a checkout after its last edit there.
const CLAIM_SECS: u64 = 30 * 60;

/// Exit code of `claim` when another session is editing. An error exits with 1, and an older
/// version that doesn't know the command with 2.
const CLAIM_REFUSED: u8 = 3;

/// The agent sessions this command was run from, by the ids agents give their shells.
fn own_sessions() -> Vec<String> {
    record::SESSION_VARIABLES
        .iter()
        .filter_map(|(_, name)| std::env::var(name).ok())
        .filter(|id| !id.is_empty())
        .collect()
}

fn is_lock_stale(lock: &AgentLock, now: u64, max_age_secs: u64) -> (Option<bool>, bool) {
    let alive = lock.pid.map(is_pid_alive);
    let max_age_secs = if lock.claimed {
        CLAIM_SECS
    } else {
        max_age_secs
    };
    let expired = max_age_secs > 0 && now.saturating_sub(lock.created_at_unix) > max_age_secs;
    (alive, alive == Some(false) || expired)
}

/// Deletes a lock, and records how the work under it was left.
fn remove_lock(file: &Path, lock: &AgentLock, expired: bool) -> Result<(), String> {
    fs::remove_file(file).map_err(|e| format!("failed to remove lock {}: {e}", file.display()))?;
    record::end(lock, expired);
    Ok(())
}

/// Splits off the stale locks and deletes them, unless this is a dry run.
/// Returns the tasks they belonged to and the locks that are still active.
fn reap_stale_locks(
    lock_dir: &Path,
    stale_hours: u64,
    dry_run: bool,
) -> Result<(Vec<String>, Vec<AgentLock>), String> {
    let now = now_unix();
    let max_age_secs = stale_hours.saturating_mul(3600);
    let mut reaped = Vec::new();
    let mut active = Vec::new();

    for (path, lock) in read_locks(lock_dir)? {
        let (_alive, stale) = is_lock_stale(&lock, now, max_age_secs);
        if !stale {
            active.push(lock);
            continue;
        }
        if !dry_run {
            remove_lock(&path, &lock, true)?;
        }
        reaped.push(lock.task);
    }
    Ok((reaped, active))
}

/// Resolves links and case so two spellings of one folder compare equal, even if the
/// end of the path does not exist.
fn canonical(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    path.ancestors()
        .find_map(|dir| {
            let rest = path.strip_prefix(dir).ok()?;
            Some(dir.canonicalize().ok()?.join(rest))
        })
        .unwrap_or_else(|| path.to_path_buf())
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

/// The first of these branches that has the commit, or all of its changes.
fn merged_into<'a>(root: &Path, commit: &str, bases: &'a [String]) -> Option<&'a String> {
    bases.iter().find(|base| {
        let is_ancestor = ["merge-base", "--is-ancestor", commit, base];
        run_git(root, &is_ancestor).is_ok() || is_squashed(root, commit, base).unwrap_or(false)
    })
}

/// Whether one commit of this branch makes all the changes up to `commit`, as a squash merge does.
fn is_squashed(root: &Path, commit: &str, base: &str) -> Result<bool, String> {
    let fork = run_git(root, &["merge-base", base, commit])?;
    let tree = format!("{commit}^{{tree}}");
    let name = ["-c", "user.name=smart-worktree"];
    let email = ["-c", "user.email=smart-worktree"];
    let squash = ["commit-tree", &tree, "-p", &fork, "-m", "squashed"];
    let squashed = run_git(root, &[&name[..], &email, &squash].concat())?;
    // Git marks a commit with a minus if the branch has one that makes the same changes.
    Ok(run_git(root, &["cherry", base, &squashed])?.starts_with('-'))
}

#[derive(Debug)]
struct WorktreeEntry {
    path: PathBuf,
    head: Option<String>,
    branch: Option<String>,
    /// The reason given to `git worktree lock`, if it is locked.
    locked: Option<String>,
}

fn parse_porcelain_worktrees(porcelain: &str) -> Vec<WorktreeEntry> {
    let mut entries: Vec<WorktreeEntry> = Vec::new();
    for line in porcelain.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            entries.push(WorktreeEntry {
                path: PathBuf::from(path),
                head: None,
                branch: None,
                locked: None,
            });
        } else if let Some(entry) = entries.last_mut() {
            if let Some(head) = line.strip_prefix("HEAD ") {
                entry.head = Some(head.to_string());
            } else if let Some(branch) = line.strip_prefix("branch refs/heads/") {
                entry.branch = Some(branch.to_string());
            } else if let Some(reason) = line.strip_prefix("locked") {
                entry.locked = Some(reason.trim().to_string());
            }
        }
    }
    entries
}

fn list_worktrees(root: &Path) -> Result<Vec<WorktreeEntry>, String> {
    run_git(root, &["worktree", "list", "--porcelain"]).map(|out| parse_porcelain_worktrees(&out))
}

/// Says why removing the worktree would lose its commit, if no branch, tag or remote has it.
fn unsaved_commit(root: &Path, wt: &WorktreeEntry) -> Result<Option<String>, String> {
    let head = wt.head.as_deref().ok_or("git did not list its commit")?;
    let refs = ["refs/heads", "refs/tags", "refs/remotes"];
    let args = ["for-each-ref", "--count=1", "--contains", head];
    let found = run_git(root, &[&args[..], &refs].concat())?;
    Ok(found.is_empty().then(|| {
        format!(
            "its commit {head} is on no branch, tag or remote; \
             to keep it, run: git branch <name> {head}"
        )
    }))
}

/// Whether a worktree has uncommitted changes, and which files in it git ignores.
fn local_files(path: &Path) -> Result<(bool, Vec<String>), String> {
    // Untracked files are asked for by name, because git's settings can hide them.
    let args = "status --porcelain -z --untracked-files=normal --ignored=matching";
    let out = run_git(path, &args.split(' ').collect::<Vec<_>>())?;
    let (ignored, changed): (Vec<&str>, Vec<&str>) = out
        .split_terminator('\0')
        .partition(|entry| entry.starts_with("!! "));
    let ignored = ignored.iter().map(|entry| entry[3..].to_string());
    Ok((!changed.is_empty(), ignored.collect()))
}

/// Whether tools fill this folder and can fill it again.
fn is_cache(folder: &Path) -> bool {
    let named = |name: &OsStr| name == "node_modules" || name == "__pycache__";
    // Cargo, pytest, uv and others mark their folders this way: https://bford.info/cachedir/
    // A link doesn't count, so it can't speak for a folder it was not made for.
    let tag = folder.join("CACHEDIR.TAG");
    let signature = b"Signature: 8a477f597d28d172789f06886806bc55";
    folder.file_name().is_some_and(named)
        || (fs::symlink_metadata(&tag).is_ok_and(|tag| tag.is_file())
            && fs::read(&tag).is_ok_and(|text| text.starts_with(signature)))
}

/// Whether a folder holds anything but folders. One that can't be read counts as if it does.
fn holds_files(folder: &Path) -> bool {
    let Ok(mut entries) = fs::read_dir(folder) else {
        return true;
    };
    entries.any(|entry| {
        let subfolder = entry
            .ok()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()));
        subfolder.is_none_or(|folder| holds_files(&folder.path()))
    })
}

/// Whether deleting an ignored entry would lose something that tools can't make again.
fn is_worth_keeping(worktree: &Path, entry: &str) -> bool {
    let path = Path::new(entry);
    // Git ends folders with a slash.
    let is_folder = entry.ends_with('/');
    // Git may list the files in a cache one by one, so look at the folders around them too.
    let in_cache = path
        .ancestors()
        .skip(usize::from(!is_folder))
        .take_while(|folder| !folder.as_os_str().is_empty())
        .any(|folder| is_cache(&worktree.join(folder)));
    !in_cache && (!is_folder || holds_files(&worktree.join(path)))
}

/// Says which ignored files would be lost with the worktree. Git deletes them without asking.
fn ignored_files_lost(path: &Path, ignored: &[String]) -> Option<String> {
    let lost: Vec<&str> = ignored
        .iter()
        .map(String::as_str)
        .filter(|entry| is_worth_keeping(path, entry))
        .collect();
    let (shown, more) = lost.split_at(lost.len().min(3));
    let more = match more.len() {
        0 if shown.is_empty() => return None,
        0 => String::new(),
        count => format!(" and {count} more"),
    };
    Some(format!(
        "removing it would delete files that git ignores: {}{more}; copy what you need, \
         then run: git worktree remove \"{}\"",
        shown.join(", "),
        path.display()
    ))
}

/// The folder where git keeps its record of a worktree: index, HEAD and so on.
fn worktree_record(root: &Path, wt: &WorktreeEntry) -> Result<PathBuf, String> {
    let wanted = canonical(wt.path.join(".git"));
    let records = git_common_dir(root)?.join("worktrees");
    fs::read_dir(&records)
        .map_err(|e| format!("failed to read {}: {e}", records.display()))?
        .flatten()
        .map(|entry| entry.path())
        .find(|record| {
            // The link may be relative to the record.
            fs::read_to_string(record.join("gitdir"))
                .is_ok_and(|link| canonical(record.join(link.trim_end())) == wanted)
        })
        .ok_or_else(|| "its record was not found".to_string())
}

/// Names the merge, rebase or the like that isn't finished yet in a worktree with this record.
fn unfinished_operation(record: &Path) -> Result<Option<String>, String> {
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
    ] {
        if record
            .join(marker)
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            return Ok(Some(format!("it has an unfinished operation ({marker})")));
        }
    }
    Ok(None)
}

/// Says why git's record of a missing worktree must stay, or `None` if it holds no work.
fn work_in_record(root: &Path, wt: &WorktreeEntry) -> Result<Option<String>, String> {
    let record = worktree_record(root, wt)?;
    if let Some(reason) = unfinished_operation(&record)? {
        return Ok(Some(reason));
    }
    let git_dir = format!("--git-dir={}", record.display());
    let staged = ["diff-index", "--cached", "--name-only", "HEAD"];
    if !run_git(root, &[&[git_dir.as_str()], &staged[..]].concat())?.is_empty() {
        return Ok(Some("it has staged changes".to_string()));
    }
    unsaved_commit(root, wt)
}

/// The main checkout, where `.worktrees` belongs.
fn main_worktree(root: &Path, worktrees: &[WorktreeEntry]) -> Result<PathBuf, String> {
    let git_dir = root.join(run_git(root, &["rev-parse", "--git-dir"])?);
    if canonical(git_dir) == canonical(git_common_dir(root)?) {
        return Ok(root.to_path_buf());
    }
    let Some(first) = worktrees.first() else {
        return Ok(root.to_path_buf());
    };
    // Git lists the main checkout first, but by its git folder if that is kept elsewhere.
    // Git can find a submodule's checkout from there. A bare repository has no checkout,
    // so its own folder is used. Otherwise the checkout is unknown: stay in this one.
    let bare = run_git(&first.path, &["rev-parse", "--is-bare-repository"]);
    Ok(git_root(&first.path).unwrap_or_else(|_| {
        if bare.as_deref() == Ok("true") {
            first.path.clone()
        } else {
            root.to_path_buf()
        }
    }))
}

/// The linked worktree that belongs to a task: the one at its usual path, or else one on
/// its `agent/` branch, which older versions could create elsewhere.
fn find_task_worktree<'a>(
    worktrees: &'a [WorktreeEntry],
    path: &Path,
    branch: &str,
) -> Option<&'a WorktreeEntry> {
    let path = canonical(path);
    // The first entry is the main checkout.
    let linked = || worktrees.iter().skip(1);
    linked().find(|wt| canonical(&wt.path) == path).or_else(|| {
        // Next to the usual path are the folders of other tasks, whatever their branch.
        linked().find(|wt| {
            wt.branch.as_deref() == Some(branch)
                && wt.path.exists()
                && canonical(&wt.path).parent() != path.parent()
        })
    })
}

/// Refuses a folder in which git would work on another checkout than the folder itself, as it
/// does when a worktree has lost its `.git` file. `wt` is git's entry for the folder, if it has one.
fn check_folder(root: &Path, path: &Path, wt: Option<&WorktreeEntry>) -> Result<(), String> {
    // The main checkout has no record of its own; it uses the common folder.
    let record = wt.and_then(|wt| worktree_record(root, wt).ok());
    let git_dir = match &record {
        Some(record) => record.clone(),
        None => git_common_dir(root)?,
    };
    let works = git_root(path).is_ok_and(|top| canonical(top) == canonical(path))
        && run_git(path, &["rev-parse", "--absolute-git-dir"])
            .is_ok_and(|dir| canonical(dir) == canonical(git_dir));
    if works {
        return Ok(());
    }
    // `git worktree repair <path>` would trust a wrong .git file and could take over the
    // record of another repository's worktree. Without a path, git only uses its own records.
    let repair = format!("git -C \"{}\" worktree repair", root.display());
    let advice = if record.is_none() {
        "git has no record of it either: restore its .git, or move it elsewhere, acquire again \
         and copy back what you need"
            .to_string()
    } else if path.join(".git").is_dir() {
        format!("move its .git folder out of it, then run: {repair}")
    } else {
        format!("to repair it, run: {repair}")
    };
    Err(format!(
        "{} exists but is not a worktree of this repository: git no longer recognises it. \
         Its files were left alone; {advice}",
        path.display()
    ))
}

/// Creates the task's worktree at `path`, or reuses the one it has. Returns its branch.
fn prepare_worktree(
    root: &Path,
    path: &Path,
    existing: Option<&WorktreeEntry>,
    task_branch: &str,
    start: &Start,
) -> Result<Option<String>, String> {
    let path_arg = path.to_string_lossy();
    if let Some(wt) = existing {
        match wt.locked.as_deref() {
            Some("initializing") => {
                return Err(format!(
                    "git was interrupted while creating {path_arg}; if no git command is still \
                     running there, recover with: git worktree remove -f -f \"{path_arg}\""
                ))
            }
            Some(_) => return Err(format!("worktree {path_arg} is locked in git")),
            None => {}
        }
        if path.exists() {
            check_folder(root, path, existing)?;
            start.check_folder(root, wt)?;
            return Ok(wt.branch.clone());
        }
        // Git still has a record of the missing folder. Remove only that one:
        // `git worktree prune` would also drop those of other tasks.
        if let Some(reason) = work_in_record(root, wt)? {
            return Err(format!(
                "the folder {path_arg} is missing, and {reason}; put the folder back, or to \
                 drop what git still has of it, run: git worktree remove \"{path_arg}\""
            ));
        }
        if wt.branch.is_some() {
            start.check_folder(root, wt)?;
        }
        run_git(root, &["worktree", "remove", &path_arg])?;
    }
    if path.exists() {
        return Err(format!(
            "{path_arg} exists but is not a worktree of this repository"
        ));
    }

    let from = start.from.as_deref().unwrap_or("HEAD");
    if start.detach {
        run_git(root, &["worktree", "add", "--detach", &path_arg, from])?;
        return Ok(None);
    }
    // A folder that was missing comes back on the branch it had, with the task's commits.
    let had = existing.and_then(|wt| wt.branch.as_deref());
    let branch = had.or(start.branch.as_deref()).unwrap_or(task_branch);
    let branch_ref = format!("refs/heads/{branch}");
    if let Ok(head) = run_git(root, &["rev-parse", "--verify", "--quiet", &branch_ref]) {
        if had.is_none() && start.from.as_ref().is_some_and(|from| *from != head) {
            return Err(format!(
                "branch '{branch}' already exists and is at commit {head}, not {from}; \
                 leave out --from to continue on it, or choose another name"
            ));
        }
        run_git(root, &["worktree", "add", &path_arg, branch])?;
    } else {
        run_git(root, &["worktree", "add", "-b", branch, &path_arg, from])?;
    }
    Ok(Some(branch.to_string()))
}

/// Adds a new worktree to git's local exclude file, unless git ignores it already.
/// Otherwise the main checkout would look dirty from then on.
fn exclude_worktree(main_root: &Path, path: &Path) -> Result<(), String> {
    let (main_root, path) = (canonical(main_root), canonical(path));
    let Ok(inside) = path.strip_prefix(&main_root) else {
        return Ok(());
    };
    let names: Vec<_> = inside.iter().map(|name| name.to_string_lossy()).collect();
    let checked = Command::new("git")
        .args(["check-ignore", "--quiet", "--", &names.join("/")])
        .current_dir(&main_root)
        .output()
        .map_err(|e| format!("failed to execute git: {e}"))?;
    // 0 means ignored, 1 not ignored, and anything else that there is no checkout to keep clean.
    if checked.status.code() != Some(1) {
        return Ok(());
    }
    // `.worktrees` holds nothing else. Another folder may have files of the user's in it.
    let hidden = match names.first() {
        Some(first) if first == ".worktrees" => first.to_string(),
        _ => names.join("/"),
    };
    let mut rule = String::from("/");
    for c in hidden.chars() {
        if matches!(c, '\\' | '*' | '?' | '[') {
            rule.push('\\');
        }
        rule.push(c);
    }

    let file = run_git(&main_root, &["rev-parse", "--git-path", "info/exclude"])?;
    let file = main_root.join(file);
    let fail = |e: std::io::Error| format!("failed to change {}: {e}", file.display());
    fs::create_dir_all(file.parent().unwrap_or(&main_root)).map_err(fail)?;
    let mut options = File::options();
    let mut open = options
        .create(true)
        .read(true)
        .append(true)
        .open(&file)
        .map_err(fail)?;
    let mut old = Vec::new();
    open.read_to_end(&mut old).map_err(fail)?;
    let gap = match old.last() {
        None | Some(b'\n') => "",
        Some(_) => "\n",
    };
    open.write_all(format!("{gap}{rule}/\n").as_bytes())
        .map_err(fail)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Commands::Claim { session, path, pid } = cli.command {
        let base = cli.repo.unwrap_or_default();
        let paths = path.iter().map(|path| base.join(path)).collect();
        return match handle_claim(session, paths, pid) {
            Ok(None) => ExitCode::SUCCESS,
            Ok(Some(refusal)) => {
                eprintln!("{refusal}");
                ExitCode::from(CLAIM_REFUSED)
            }
            Err(e) => {
                eprintln!("Error: {e}");
                ExitCode::FAILURE
            }
        };
    }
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
            branch,
            detach,
            from,
            worktree_dir,
            stale_hours,
        } => handle_acquire(
            &root,
            &task,
            pid,
            Start {
                force: force_worktree,
                branch,
                detach,
                from,
            },
            &worktree_dir,
            stale_hours,
            cli.json,
        ),
        Commands::Claim { .. } => unreachable!("handled before the repository is looked up"),
        Commands::Release {
            session: Some(session),
            ..
        } => handle_release_session(&root, &session, cli.json),
        Commands::Release {
            task, pid, force, ..
        } => handle_release(&root, &task.unwrap_or_default(), pid, force, cli.json),
        Commands::Status { stale_hours } => handle_status(&root, stale_hours, cli.json),
        Commands::Cleanup {
            worktree_dir,
            base,
            dry_run,
            all,
            save,
            stale_hours,
        } => handle_cleanup(
            &root,
            &worktree_dir,
            base.as_deref(),
            dry_run,
            (all, save),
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

/// Finds the checkout a path is in. Git's own files and those outside any repository have none.
fn checkout_of(path: &Path) -> Option<PathBuf> {
    let real = canonical(path);
    if real.iter().any(|name| name == ".git") {
        return None;
    }
    let mut folders = real.ancestors();
    folders
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

/// Claims the checkouts these paths are in, or says why another session has one of them.
fn handle_claim(
    sessions: Vec<String>,
    paths: Vec<PathBuf>,
    pid: Option<u32>,
) -> Result<Option<String>, String> {
    // This runs before every edit, so it asks git once for each checkout and not for each file.
    let mut folders = BTreeMap::new();
    for path in paths {
        let path = std::path::absolute(path).map_err(|e| e.to_string())?;
        if let Some(checkout) = checkout_of(&path) {
            let dir = path.ancestors().find(|dir| dir.is_dir()).unwrap_or(&path);
            folders.entry(checkout).or_insert(dir.to_path_buf());
        }
    }
    let mut checkouts = Vec::new();
    for dir in folders.values() {
        let args = ["rev-parse", "--show-toplevel", "--git-common-dir"];
        let found = run_git(dir, &args)?;
        let Some((root, common)) = found.split_once('\n') else {
            return Err(format!("unexpected answer from git: {found}"));
        };
        let ldir = canonical(dir.join(common)).join("agent-locks");
        fs::create_dir_all(&ldir).map_err(|e| format!("failed to create lock dir: {e}"))?;
        checkouts.push((PathBuf::from(root.trim_end()), ldir));
    }
    // Everyone takes these in the same order, so that no two sessions wait for each other.
    let lock_dirs: BTreeSet<_> = checkouts.iter().map(|(_, ldir)| ldir).collect();
    let _guards: Vec<File> = lock_dirs
        .into_iter()
        .map(|ldir| guard_locks(ldir))
        .collect::<Result<_, _>>()?;

    let mut claims = Vec::new();
    for (root, ldir) in &checkouts {
        match claim_checkout(root, ldir, &sessions, pid, &claims)? {
            Claim::Granted(file, lock) => claims.push((file, lock)),
            Claim::Refused(reason) => return Ok(Some(reason)),
        }
    }
    for (file, mut lock) in claims {
        // The first session is the one that edits. It may not be the one that holds the lock.
        if file.exists() {
            record::join(&lock, &sessions[..1]);
        } else {
            record::start(&mut lock, file.parent().unwrap_or(&file), &sessions[..1]);
        }
        write_lock(&file, &lock)?;
    }
    Ok(None)
}

enum Claim {
    /// The lock to write, and its file.
    Granted(PathBuf, AgentLock),
    Refused(String),
}

/// Decides whether these sessions can have a checkout. `claims` are about to be written.
fn claim_checkout(
    root: &Path,
    ldir: &Path,
    sessions: &[String],
    pid: Option<u32>,
    claims: &[(PathBuf, AgentLock)],
) -> Result<Claim, String> {
    let checkout = canonical(root);
    // A lock without a session was taken for an agent that is started later. The first
    // session to edit there gets a claim beside it.
    let holds = |lock: &AgentLock| !lock.sessions.is_empty() && canonical(&lock.path) == checkout;

    // Most edits are by the session that already has the checkout. Looking up whether other
    // owners are still running is slow on Windows, so that waits until it matters.
    let is_quick = |lock: &AgentLock| lock.claimed || lock.pid.is_none();
    let mine = read_locks(ldir)?
        .into_iter()
        .find(|(_, lock)| holds(lock) && is_quick(lock) && lock.belongs_to(sessions));
    if let Some((file, lock)) = mine {
        return Ok(Claim::Granted(file, lock.renewed(sessions, pid)));
    }

    let (_, active) = reap_stale_locks(ldir, 24, false)?;
    if let Some(holder) = active.into_iter().find(holds) {
        if holder.belongs_to(sessions) {
            let file = ldir.join(format!("{}.json", holder.task));
            return Ok(Claim::Granted(file, holder.renewed(sessions, pid)));
        }
        let minutes = now_unix().saturating_sub(holder.created_at_unix) / 60;
        return Ok(Claim::Refused(format!(
            "another agent session is editing in {} (lock '{}', renewed {minutes} min ago). \
             Don't change files there. Get a folder of your own with: smart-worktree acquire \
             --task <short-name>, and work in the folder it prints. It starts from the last \
             commit, without the other session's unfinished changes. Only if the user says that \
             session is done, free this folder with: smart-worktree release --task {}",
            root.display(),
            holder.display_name(),
            holder.task
        )));
    }

    let id: String = sessions[0].chars().take(8).collect();
    let name = sanitize_slug(&format!("session-{id}"));
    let mut task = name.clone();
    let mut file = ldir.join(format!("{task}.json"));
    for n in 2.. {
        if !file.exists() && claims.iter().all(|(taken, _)| *taken != file) {
            break;
        }
        task = format!("{name}-{n}");
        file = ldir.join(format!("{task}.json"));
    }
    let lock = AgentLock {
        name: Some(task.clone()),
        task,
        mode: "in-place".to_string(),
        path: root.to_string_lossy().to_string(),
        pid,
        created_at_unix: now_unix(),
        sessions: sessions.to_vec(),
        claimed: true,
        record: None,
    };
    Ok(Claim::Granted(file, lock))
}

fn handle_release_session(root: &Path, session: &str, as_json: bool) -> Result<(), String> {
    let ldir = locks_dir(root)?;
    let _guard = guard_locks(&ldir)?;
    let mut released = Vec::new();
    for (file, lock) in read_locks(&ldir)? {
        // The first id is the holder's; a session that it started may end earlier.
        if lock.claimed && lock.sessions.first().is_some_and(|id| id == session) {
            remove_lock(&file, &lock, false)?;
            released.push(lock.task);
        }
    }
    if as_json {
        println!("{}", serde_json::json!({ "released": released }));
    } else {
        println!("Released {} claimed folder(s).", released.len());
    }
    Ok(())
}

/// Refuses to let a second task, session or live owner take over an active lock.
fn check_same_task(
    lock: &AgentLock,
    task: &str,
    sessions: &[String],
    pid: Option<u32>,
) -> Result<(), String> {
    if lock.name.as_deref().is_some_and(|name| name != task) {
        return Err(format!(
            "task '{task}' has the same short name as active task '{}'; choose another name",
            lock.display_name()
        ));
    }
    let names_sessions = !lock.sessions.is_empty() && !sessions.is_empty();
    if names_sessions && !lock.belongs_to(sessions) {
        return Err(format!(
            "task '{task}' belongs to another agent session; choose another name. Only if the \
             user says that session is done, run: smart-worktree release --task \"{task}\", and \
             then acquire it again"
        ));
    }
    // The lock is active, so an owner it names is still running.
    match (lock.pid, pid) {
        (Some(owner), _) if pid != Some(owner) => {
            Err(format!("task '{task}' is already running (pid {owner})"))
        }
        (None, Some(_)) => Err(format!(
            "task '{task}' is already active and its lock has no pid; if it is finished, \
             run: smart-worktree release --task \"{task}\""
        )),
        _ => Ok(()),
    }
}

fn handle_acquire(
    root: &Path,
    task: &str,
    pid: Option<u32>,
    start: Start,
    worktree_dir: &str,
    stale_hours: u64,
    as_json: bool,
) -> Result<(), String> {
    let slug = sanitize_slug(task);
    let start = start.resolve(root)?;
    let ldir = locks_dir(root)?;
    let _guard = guard_locks(&ldir)?;
    let (reaped_stale_locks, active) = reap_stale_locks(&ldir, stale_hours, false)?;
    if active.iter().any(|lock| lock.claimed && lock.task == slug) {
        return Err(format!(
            "'{task}' is the name of a claim by an agent session; choose another name"
        ));
    }
    let sessions = own_sessions();
    // What this session claimed by editing is no reason to send it elsewhere.
    let (claims, active): (Vec<_>, Vec<_>) = active
        .into_iter()
        .partition(|l| l.claimed && l.belongs_to(&sessions));
    let (own, others): (Vec<_>, Vec<_>) = active.into_iter().partition(|l| l.task == slug);
    let own = own.into_iter().next();
    if let Some(lock) = &own {
        check_same_task(lock, task, &sessions, pid)?;
    }
    let worktrees = list_worktrees(root)?;
    let main_root = main_worktree(root, &worktrees)?;
    // A task that already holds a folder keeps it, unless the folder is gone.
    let held = own.as_ref().and_then(|lock| {
        let path = canonical(&lock.path);
        let usable = lock.mode == "worktree" || !start.needs_worktree();
        let wt = worktrees.iter().find(|wt| canonical(&wt.path) == path);
        (usable && path.exists()).then_some((lock, wt))
    });

    let porcelain = run_git(root, &["status", "--porcelain"])?;
    let is_dirty = !porcelain.is_empty();

    let task_branch = format!("agent/{slug}");
    let default_path = main_root.join(worktree_dir).join(&slug);
    let existing = find_task_worktree(&worktrees, &default_path, &task_branch);

    let (use_worktree, reason) = if let Some((lock, _)) = held {
        (
            lock.mode == "worktree",
            "task already holds this folder".to_string(),
        )
    } else if start.needs_worktree() {
        (true, "a worktree was asked for".to_string())
    } else if existing.is_some_and(|wt| wt.path.exists()) {
        (true, "this task already has a worktree".to_string())
    } else if !others.is_empty() {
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

    let mode = if use_worktree { "worktree" } else { "in-place" };
    let target_path = match held {
        Some((lock, _)) => PathBuf::from(&lock.path),
        None if use_worktree => existing.map_or(default_path, |wt| wt.path.clone()),
        None => root.to_path_buf(),
    };
    let target = canonical(&target_path);
    // Whoever took the task's lock before its agent started can still look up the folder.
    let looks_up = held.is_some() && sessions.is_empty();
    let in_the_way = |l: &&AgentLock| canonical(&l.path) == target && !(looks_up && l.claimed);
    if let Some(holder) = others.iter().find(in_the_way) {
        return Err(format!(
            "{} is already in use by task '{}'",
            target_path.display(),
            holder.display_name()
        ));
    }
    if let Some((_, wt)) = held {
        check_folder(root, &target_path, wt)?;
        if let Some(wt) = wt {
            start.check_folder(root, wt)?;
        }
    }
    let branch = match held {
        _ if !use_worktree => None,
        Some((_, wt)) => wt.and_then(|wt| wt.branch.clone()),
        None => prepare_worktree(root, &target_path, existing, &task_branch, &start)?,
    };
    if use_worktree {
        if let Err(e) = exclude_worktree(&main_root, &target_path) {
            eprintln!("Warning: git status will list the worktree as a new file: {e}");
        }
    }

    let lock_path = ldir.join(format!("{slug}.json"));
    let here = |lock: &&AgentLock| canonical(&lock.path) == target;
    let is_new = own.as_ref().filter(here).is_none();
    if let Some(moved) = own.as_ref().filter(|_| is_new) {
        record::end(moved, false);
    }
    let mut lock = AgentLock {
        task: slug,
        name: Some(task.to_string()),
        mode: mode.to_string(),
        path: target_path.to_string_lossy().to_string(),
        pid: pid.or(own.as_ref().and_then(|l| l.pid)),
        created_at_unix: now_unix(),
        record: own.as_ref().and_then(|l| l.record.clone()),
        sessions: match own {
            Some(lock) if sessions.is_empty() => lock.sessions,
            _ => sessions,
        },
        claimed: false,
    };
    let workers = lock.sessions.clone();
    if is_new {
        record::start(&mut lock, &ldir, &workers);
    } else {
        record::join(&lock, &workers);
    }
    write_lock(&lock_path, &lock)?;
    // The task's lock takes the place of a claim on the same folder.
    for claim in claims.iter().filter(|l| canonical(&l.path) == target) {
        let file = ldir.join(format!("{}.json", claim.task));
        remove_lock(&file, claim, false)?;
    }

    let result = AcquireResult {
        mode: mode.to_string(),
        reason,
        path: target_path.to_string_lossy().to_string(),
        branch,
        commit: run_git(&target_path, &["rev-parse", "--verify", "--quiet", "HEAD"]).ok(),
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
        if let Some(c) = result.commit {
            println!("Commit: {c}");
        }
    }
    Ok(())
}

/// Refuses to release a lock that belongs to another task or owner.
fn check_release(lock: &AgentLock, task: &str, pid: Option<u32>) -> Result<(), String> {
    let hint = "use --force only if that agent is gone";
    let same_name = task == lock.task || task == lock.display_name();
    if !same_name {
        return Err(format!(
            "this lock belongs to task '{}', not '{task}'; {hint}",
            lock.display_name()
        ));
    }
    match lock.pid {
        Some(owner) if pid != Some(owner) && is_pid_alive(owner) => Err(format!(
            "the lock of task '{task}' belongs to pid {owner}, which is still running; {hint}"
        )),
        None if pid.is_some() => Err(format!(
            "the lock of task '{task}' has no pid, so release it without --pid; {hint}"
        )),
        _ => Ok(()),
    }
}

fn handle_release(
    root: &Path,
    task: &str,
    pid: Option<u32>,
    force: bool,
    as_json: bool,
) -> Result<(), String> {
    let slug = sanitize_slug(task);
    let ldir = locks_dir(root)?;
    let _guard = guard_locks(&ldir)?;
    let lock_path = ldir.join(format!("{slug}.json"));
    let existed = match read_lock(&lock_path) {
        Ok(None) => false,
        Ok(Some(lock)) => {
            if !force {
                check_release(&lock, task, pid)?;
            }
            // A session that edited under this lock may have a claim beside it.
            let folder = canonical(&lock.path);
            let beside = |l: &AgentLock| l.claimed && !lock.claimed && canonical(&l.path) == folder;
            for (file, claim) in read_locks(&ldir).unwrap_or_default() {
                if beside(&claim) {
                    remove_lock(&file, &claim, false)?;
                }
            }
            remove_lock(&lock_path, &lock, false)?;
            true
        }
        // Without --pid even an unreadable lock can be released.
        Err(e) if pid.is_some() && !force => return Err(e),
        Err(_) => {
            fs::remove_file(&lock_path).map_err(|e| format!("failed to remove lock: {e}"))?;
            true
        }
    };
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
    let active_locks: Vec<LockStatus> = read_locks(&ldir)?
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
    (all, save): (bool, bool),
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
    let (reaped_stale_locks, active) = reap_stale_locks(&ldir, stale_hours, dry_run)?;
    let base_branch = detect_base_branch(root, base);

    // Work merged on a server is often not in the local branch yet.
    let mut bases = vec![base_branch.clone()];
    let upstream = format!("{base_branch}@{{upstream}}");
    let upstream = run_git(root, &["rev-parse", "--symbolic-full-name", &upstream]);
    let remote = upstream.as_deref().ok();
    let remote = remote.and_then(|name| name.strip_prefix("refs/remotes/"));
    bases.extend(remote.map(str::to_string));

    let worktrees = list_worktrees(root)?;
    let wt_base = canonical(main_worktree(root, &worktrees)?.join(worktree_dir));
    let current = canonical(root);
    let paths: Vec<PathBuf> = worktrees.iter().map(|wt| canonical(&wt.path)).collect();

    let mut items = Vec::new();
    for (wt, path) in worktrees.iter().zip(&paths) {
        if !path.starts_with(&wt_base) {
            continue;
        }
        let holder = active.iter().find(|l| canonical(&l.path).starts_with(path));
        let in_use = if let Some(lock) = holder {
            Some(format!("locked by active task '{}'", lock.display_name()))
        } else if *path == current {
            Some("current worktree".to_string())
        } else if paths.iter().any(|p| p != path && p.starts_with(path)) {
            Some("contains another worktree".to_string())
        } else if wt.locked.is_some() {
            Some("locked in git".to_string())
        } else if !path.exists() {
            Some("folder is missing; `smart-worktree prune` clears it if it is safe".to_string())
        } else {
            None
        };
        if let Some(reason) = in_use {
            items.push(CleanupItem {
                path: wt.path.to_string_lossy().to_string(),
                branch: wt.branch.clone(),
                action: "skipped".to_string(),
                reason,
            });
            continue;
        }
        let files = local_files(&wt.path);
        let (dirty, ignored) = match files {
            Ok((dirty, ignored)) if !dirty || save => (dirty, ignored),
            _ => {
                items.push(CleanupItem {
                    path: wt.path.to_string_lossy().to_string(),
                    branch: wt.branch.clone(),
                    action: "skipped".to_string(),
                    reason: files.map_or_else(
                        |e| format!("could not check it: {e}"),
                        |_| {
                            "worktree has uncommitted changes (use --save to keep them in a commit)"
                                .to_string()
                        },
                    ),
                });
                continue;
            }
        };

        let head = wt.head.as_deref().unwrap_or_default();
        let merged = merged_into(root, head, &bases);
        if merged.is_none() && !all {
            items.push(CleanupItem {
                path: wt.path.to_string_lossy().to_string(),
                branch: wt.branch.clone(),
                action: "skipped".to_string(),
                reason: format!("it is not merged into {base_branch} (use --all to remove)"),
            });
            continue;
        }

        let wt_str = wt.path.to_string_lossy().to_string();
        let unsaved = match wt.branch {
            Some(_) => None,
            None => unsaved_commit(root, wt)
                .unwrap_or_else(|e| Some(format!("could not check its commit: {e}"))),
        };
        let needs_saving = save && (dirty || unsaved.is_some());
        let unsaved = unsaved.filter(|_| !save);
        let kept = unsaved
            .or_else(|| ignored_files_lost(&wt.path, &ignored))
            .or_else(|| {
                save::work_out_of_sight(&wt.path)
                    .unwrap_or_else(|e| Some(format!("could not check it: {e}")))
            });
        if let Some(reason) = kept {
            items.push(CleanupItem {
                path: wt_str,
                branch: wt.branch.clone(),
                action: "skipped".to_string(),
                reason,
            });
            continue;
        }
        let mut saved = String::new();
        if needs_saving && dry_run {
            saved = "; its work would be saved in a commit first".to_string();
        }
        if !dry_run {
            let save = || match needs_saving {
                true => save::save(&wt.path).map(Some),
                false => Ok(None),
            };
            let force: &[&str] = if dirty { &["--force"] } else { &[] };
            let remove = [&["worktree", "remove"], force, &[wt_str.as_str()]].concat();
            let removed = save().and_then(|name| run_git(root, &remove).map(|_| name));
            if let Ok(Some(name)) = &removed {
                saved = format!(
                    "; its work is saved, and comes back with: git worktree add --detach \
                     \"{wt_str}\" {name}"
                );
            }
            if let Err(reason) = removed {
                items.push(CleanupItem {
                    path: wt_str,
                    branch: wt.branch.clone(),
                    action: "failed".to_string(),
                    reason,
                });
                continue;
            }
            if let Some(b) = wt.branch.as_deref().filter(|b| b.starts_with("agent/")) {
                if merged.is_some() {
                    let _ = run_git(root, &["branch", "-d", b]);
                }
            }
        }

        items.push(CleanupItem {
            path: wt_str,
            branch: wt.branch.clone(),
            action: if dry_run { "would-remove" } else { "removed" }.to_string(),
            reason: if let Some(base) = merged {
                format!("merged into {base}{saved}")
            } else if let Some(b) = &wt.branch {
                format!("removed via --all; unmerged branch '{b}' kept{saved}")
            } else {
                format!("removed via --all{saved}")
            },
        });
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
            print_items(&res.items);
        }
    }
    Ok(())
}

fn print_items(items: &[CleanupItem]) {
    for item in items {
        println!(
            "  - [{}] {} ({}) — {}",
            item.action,
            item.path,
            item.branch.as_deref().unwrap_or("detached"),
            item.reason
        );
    }
}

fn handle_prune(root: &Path, stale_hours: u64, as_json: bool) -> Result<(), String> {
    let ldir = locks_dir(root)?;
    let _guard = guard_locks(&ldir)?;
    let (reaped, active) = reap_stale_locks(&ldir, stale_hours, false)?;

    // `git worktree prune` would clear every missing worktree, even one that is only moved
    // or unmounted and has staged work. The first entry is the main checkout.
    let mut items = Vec::new();
    for wt in list_worktrees(root)?.iter().skip(1) {
        let missing = wt.path.try_exists().map(|exists| !exists);
        if let Ok(false) = missing {
            continue;
        }
        let path = canonical(&wt.path);
        let path_arg = wt.path.to_string_lossy().to_string();
        let holder = active
            .iter()
            .find(|l| canonical(&l.path).starts_with(&path));
        let keep = if let Some(lock) = holder {
            Some(format!("locked by active task '{}'", lock.display_name()))
        } else if wt.locked.is_some() {
            Some("locked in git".to_string())
        } else {
            missing
                .map_err(|e| e.to_string())
                .and_then(|_| work_in_record(root, wt))
                .and_then(|keep| match keep {
                    None => run_git(root, &["worktree", "remove", &path_arg]).map(|_| None),
                    keep => Ok(keep),
                })
                .unwrap_or_else(|e| Some(format!("could not check it: {e}")))
        };
        let force = if wt.locked.is_some() { "-f -f " } else { "" };
        items.push(CleanupItem {
            action: if keep.is_some() { "kept" } else { "removed" }.to_string(),
            reason: keep.map_or_else(
                || "folder is gone and its record held no work".to_string(),
                |why| {
                    format!(
                        "{why}; to clear it anyway, run: git worktree remove {force}\"{path_arg}\""
                    )
                },
            ),
            path: path_arg,
            branch: wt.branch.clone(),
        });
    }

    if as_json {
        println!(
            "{}",
            serde_json::json!({ "pruned": true, "reaped_stale_locks": reaped, "items": items })
        );
    } else {
        if !reaped.is_empty() {
            println!("Reaped stale locks: {}", reaped.join(", "));
        }
        if items.is_empty() {
            println!("No worktree folders are missing.");
        }
        print_items(&items);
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
            name: None,
            mode: "in-place".into(),
            path: "/tmp".into(),
            pid: Some(0),
            created_at_unix: now_unix(),
            sessions: Vec::new(),
            claimed: false,
            record: None,
        };
        let (alive, stale) = is_lock_stale(&dead, now_unix(), 3600);
        assert_eq!(alive, Some(false));
        assert!(stale);

        let expired = AgentLock {
            task: "expired".into(),
            name: None,
            mode: "in-place".into(),
            path: "/tmp".into(),
            pid: Some(std::process::id()),
            created_at_unix: 100,
            sessions: Vec::new(),
            claimed: false,
            record: None,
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
