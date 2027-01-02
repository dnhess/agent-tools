//! One small file for each piece of work: which agents did it, where, and from which commit to
//! which. Other tools may add to it, such as a review.
//!
//! Work never depends on these files, so a problem with one is only a warning.

use crate::{canonical, now_unix, run_git, sanitize_slug, AgentLock};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

/// The agents that give their shell a session id, and the variable it is in.
pub const SESSION_VARIABLES: [(&str, &str); 2] = [
    ("claude", "CLAUDE_CODE_SESSION_ID"),
    ("codex", "CODEX_THREAD_ID"),
];

/// Where records go. Temporary repositories, such as those made by tests, have none.
fn folder(repo: &Path) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("AGENT_RUNS_DIR") {
        return std::path::absolute(dir).ok();
    }
    if canonical(repo).starts_with(canonical(std::env::temp_dir())) {
        return None;
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let home = PathBuf::from(home);
    Some(home.join(".local").join("share").join("agent-runs"))
}

/// The commit and branch of a checkout, and whether it has uncommitted work.
fn state(checkout: &str) -> Value {
    let mut state = json!({"at_unix": now_unix(), "commit": null, "branch": null});
    let checkout = Path::new(checkout);
    let untracked = "--untracked-files=normal";
    let args = ["status", "--porcelain=v2", "--branch", untracked];
    // Without a `.git` of its own, git would answer for the checkout around it.
    let is_checkout = checkout.join(".git").exists();
    let status = is_checkout.then(|| run_git(checkout, &args).ok()).flatten();
    let Some(status) = status else {
        state["uncommitted"] = Value::Null;
        return state;
    };
    for line in status.lines() {
        let value = |key, none| line.strip_prefix(key).filter(|v| *v != none);
        if let Some(commit) = value("# branch.oid ", "(initial)") {
            state["commit"] = commit.into();
        } else if let Some(branch) = value("# branch.head ", "(detached)") {
            state["branch"] = branch.into();
        }
    }
    state["uncommitted"] = status.lines().any(|line| !line.starts_with('#')).into();
    state
}

/// Starts the record of a lock that is about to be written, and notes its file in the lock.
/// `sessions` are those that do the work.
pub fn start(lock: &mut AgentLock, lock_dir: &Path, sessions: &[String]) {
    // A task that moved still has the record of its last folder.
    lock.record = None;
    // The locks are in the repository's `.git` folder.
    let git_dir = lock_dir.parent().unwrap_or(lock_dir);
    let repo = if git_dir.ends_with(".git") {
        git_dir.parent().unwrap_or(git_dir)
    } else {
        git_dir
    };
    let Some(folder) = folder(repo) else {
        return;
    };
    let mut state = state(&lock.path);
    if let Some(state) = state.as_object_mut() {
        state.remove("uncommitted");
    }
    // Windows marks some paths in a way that other programs don't expect.
    let repo_path = repo.to_string_lossy();
    let repo_path = repo_path.strip_prefix(r"\\?\").unwrap_or(&repo_path);
    let record = json!({
        "repo": repo_path,
        "task": lock.display_name(),
        "sessions": sessions.iter().map(described).collect::<Vec<_>>(),
        "folder": lock.path,
        "start": state,
    });

    let repo_name = repo.file_name().unwrap_or_default().to_string_lossy();
    let name = sanitize_slug(&format!("{repo_name}-{}", lock.task));
    let name = format!("{}-{name}", now_unix());
    let created = fs::create_dir_all(&folder).and_then(|()| create(&folder, &name));
    let written = created.and_then(|(path, mut file)| {
        file.write_all(pretty(&record).as_bytes())?;
        Ok(path)
    });
    match written {
        Ok(path) => lock.record = Some(path.to_string_lossy().to_string()),
        Err(e) => eprintln!(
            "Warning: this task is not recorded in {}: {e}",
            folder.display()
        ),
    }
}

/// Creates a file that wasn't there. Two repositories can have the same name.
fn create(folder: &Path, name: &str) -> std::io::Result<(PathBuf, File)> {
    let others = (2..100).map(|n| format!("{name}-{n}"));
    let mut refused = ErrorKind::AlreadyExists.into();
    for name in std::iter::once(name.to_string()).chain(others) {
        let path = folder.join(format!("{name}.json"));
        match File::create_new(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) => refused = e,
        }
    }
    Err(refused)
}

/// A session and its agent, which is known if this command runs in that agent's shell.
fn described(session: &String) -> Value {
    let is_its = |variable| std::env::var(variable).is_ok_and(|id| id == *session);
    let mut agents = SESSION_VARIABLES.iter();
    let agent = agents.find(|(_, variable)| is_its(variable));
    json!({"id": session, "agent": agent.map(|(agent, _)| agent)})
}

/// Adds sessions that work under a lock which others took, and agents that weren't known yet.
pub fn join(lock: &AgentLock, sessions: &[String]) {
    change(lock, |record| {
        let Some(known) = record["sessions"].as_array_mut() else {
            return false;
        };
        let before = known.clone();
        for session in sessions.iter().map(described) {
            match known.iter_mut().find(|other| other["id"] == session["id"]) {
                Some(same) if same["agent"].is_null() => *same = session,
                Some(_) => {}
                None => known.push(session),
            }
        }
        *known != before
    });
}

/// Ends the record of a lock that is being removed.
pub fn end(lock: &AgentLock, expired: bool) {
    change(lock, |record| {
        record["end"] = state(&lock.path);
        record["end"]["expired"] = expired.into();
        true
    });
}

/// Writes a record again if `edit` says that it changed something.
fn change(lock: &AgentLock, edit: impl FnOnce(&mut Value) -> bool) {
    let Some(file) = &lock.record else {
        return;
    };
    let changed = fs::read_to_string(file)
        .map_err(|e| e.to_string())
        .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
        .and_then(|mut record: Value| {
            if !record.is_object() {
                return Err("it is not an object".to_string());
            }
            if edit(&mut record) {
                fs::write(file, pretty(&record)).map_err(|e| e.to_string())?;
            }
            Ok(())
        });
    if let Err(e) = changed {
        eprintln!("Warning: the record {file} could not be updated: {e}");
    }
}

fn pretty(record: &Value) -> String {
    format!("{record:#}\n")
}
