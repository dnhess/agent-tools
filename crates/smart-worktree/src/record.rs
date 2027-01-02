//! One small file for each piece of work: which agent did it, where, and from which commit to
//! which. Other tools may add to it, such as a review.
//!
//! Work never depends on these files, so a problem with one is only a warning.

use crate::{canonical, now_unix, run_git, sanitize_slug, AgentLock};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

/// The agents that give their shell a session id, and the variable it is in.
pub const SESSION_VARIABLES: [(&str, &str); 2] = [
    ("claude", "CLAUDE_CODE_SESSION_ID"),
    ("codex", "CODEX_THREAD_ID"),
];

/// Where records go. Temporary repositories, such as those made by tests, have none.
fn folder(repo: &Path) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("AGENT_RUNS_DIR") {
        return Some(dir.into());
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
    let args = ["status", "--porcelain=v2", "--branch"];
    let Ok(status) = run_git(Path::new(checkout), &args) else {
        state["uncommitted"] = Value::Null;
        return state;
    };
    for line in status.lines() {
        // Git writes `(initial)` and `(detached)` where there is none.
        let value = |key| line.strip_prefix(key).filter(|v| !v.starts_with('('));
        if let Some(commit) = value("# branch.oid ") {
            state["commit"] = commit.into();
        } else if let Some(branch) = value("# branch.head ") {
            state["branch"] = branch.into();
        }
    }
    state["uncommitted"] = status.lines().any(|line| !line.starts_with('#')).into();
    state
}

/// Starts the record of a lock that is about to be written, and notes its file in the lock.
pub fn start(lock: &mut AgentLock, lock_dir: &Path) {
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
    let agent = lock.sessions.first().and_then(|session| {
        let is_its = |variable| std::env::var(variable).is_ok_and(|id| id == *session);
        let mut agents = SESSION_VARIABLES.iter();
        agents
            .find(|(_, variable)| is_its(variable))
            .map(|(agent, _)| agent)
    });
    let mut state = state(&lock.path);
    if let Some(state) = state.as_object_mut() {
        state.remove("uncommitted");
    }
    let record = json!({
        "repo": repo.to_string_lossy(),
        "task": lock.display_name(),
        "agent": agent,
        "sessions": lock.sessions,
        "folder": lock.path,
        "start": state,
    });

    let repo_name = repo.file_name().unwrap_or_default().to_string_lossy();
    let name = sanitize_slug(&format!("{repo_name}-{}", lock.task));
    let file = folder.join(format!("{}-{name}.json", now_unix()));
    let written = fs::create_dir_all(&folder).and_then(|()| fs::write(&file, pretty(&record)));
    match written {
        Ok(()) => lock.record = Some(file.to_string_lossy().to_string()),
        Err(e) => eprintln!(
            "Warning: this task is not recorded in {}: {e}",
            file.display()
        ),
    }
}

/// Ends the record of a lock that is being removed.
pub fn end(lock: &AgentLock, expired: bool) {
    let Some(file) = &lock.record else {
        return;
    };
    let ended = fs::read_to_string(file)
        .map_err(|e| e.to_string())
        .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
        .and_then(|mut record: Value| {
            let parts = record.as_object_mut().ok_or("it is not an object")?;
            let mut state = state(&lock.path);
            state["expired"] = expired.into();
            parts.insert("sessions".to_string(), json!(lock.sessions));
            parts.insert("end".to_string(), state);
            fs::write(file, pretty(&record)).map_err(|e| e.to_string())
        });
    if let Err(e) = ended {
        eprintln!("Warning: the record {file} has no end: {e}");
    }
}

fn pretty(record: &Value) -> String {
    format!("{record:#}\n")
}
