//! Keeps what isn't committed in a worktree in a commit of its own, so that the worktree can be
//! removed without losing it.

use crate::{now_unix, output_of, run_git, sanitize_slug, unfinished_operation};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Saves the worktree as it is now, and returns the ref that keeps it. The worktree doesn't
/// change. Files that git ignores are not saved.
pub fn save(worktree: &Path) -> Result<String, String> {
    let record = PathBuf::from(run_git(worktree, &["rev-parse", "--absolute-git-dir"])?);
    if let Some(reason) = unfinished_operation(&record)? {
        return Err(reason);
    }
    let files = run_git(worktree, &["ls-files", "-v"])?;
    let is_hidden = |line: &str| line.starts_with(|flag: char| flag.is_lowercase() || flag == 'S');
    if files.lines().any(is_hidden) {
        return Err("git is told to overlook changes in some of its files".to_string());
    }
    // Work in a copy of the index, so that a failure leaves everything as it was.
    let index = record.join("index.saving");
    fs::copy(record.join("index"), &index).map_err(|e| format!("failed to copy its index: {e}"))?;
    let commit = commit_all(worktree, &index);
    let _ = fs::remove_file(&index);
    let commit = commit?;

    let folder = worktree.file_name().unwrap_or_default().to_string_lossy();
    let name = format!("refs/agent-saved/{}-{}", sanitize_slug(&folder), now_unix());
    // The empty value makes git refuse a name that exists.
    run_git(worktree, &["update-ref", &name, &commit, ""])?;
    Ok(name)
}

fn commit_all(worktree: &Path, index: &Path) -> Result<String, String> {
    let git = |args: &[&str]| {
        let mut command = Command::new("git");
        let command = command.args(["-c", "user.name=smart-worktree"]);
        let command = command.args(["-c", "user.email=smart-worktree"]);
        let command = command.args(args).current_dir(worktree);
        output_of(command.env("GIT_INDEX_FILE", index))
    };
    let head = git(&["rev-parse", "HEAD"])?;
    let committed = git(&["rev-parse", "HEAD^{tree}"])?;
    let staged = git(&["write-tree"])?;
    git(&["add", "--all"])?;
    let all = git(&["write-tree"])?;
    if git(&["ls-files", "--stage"])?
        .lines()
        .any(|line| line.starts_with("160000 "))
    {
        return Err("it contains another git repository".to_string());
    }
    // An index without the times of the files makes git compare their contents.
    git(&["read-tree", &all])?;
    git(&["diff", "--quiet"]).map_err(|_| "its files differ from the saved ones".to_string())?;

    let mut parent = head.clone();
    if staged != committed && staged != all {
        let message = "Staged changes";
        parent = git(&["commit-tree", &staged, "-p", &parent, "-m", message])?;
    }
    if all == committed && parent == head {
        return Ok(head);
    }
    let message = "Uncommitted changes, saved before their worktree was removed";
    git(&["commit-tree", &all, "-p", &parent, "-m", message])
}
