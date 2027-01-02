//! Keeps what isn't committed in a worktree in a commit of its own, so that the worktree can be
//! removed without losing it.

use crate::{now_unix, output_of, run_git, sanitize_slug, unfinished_operation};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Says which work `git status` doesn't show, and no commit here could hold.
pub fn work_out_of_sight(worktree: &Path) -> Result<Option<String>, String> {
    let record = run_git(worktree, &["rev-parse", "--absolute-git-dir"])?;
    if let Some(reason) = unfinished_operation(Path::new(&record))? {
        return Ok(Some(reason));
    }
    let mut folders = BTreeSet::new();
    let files = run_git(worktree, &["ls-files", "-z", "-v", "--stage"])?;
    // Each one is a flag, a mode, an id and a stage, then a tab and the path.
    for (about, path) in files
        .split_terminator('\0')
        .filter_map(|f| f.split_once('\t'))
    {
        let is_overlooked = about.starts_with(|flag: char| flag.is_lowercase() || flag == 'S');
        // Files left out by a sparse checkout have the same flag.
        if is_overlooked && fs::symlink_metadata(worktree.join(path)).is_ok() {
            return Ok(Some(format!("git is told to overlook changes in {path}")));
        }
        let is_repository = about.contains(" 160000 ");
        folders.extend(
            Path::new(path)
                .ancestors()
                .skip(usize::from(!is_repository)),
        );
    }
    let mut folders = folders.iter().filter(|f| !f.as_os_str().is_empty());
    let nested = folders.find(|folder| worktree.join(folder).join(".git").exists());
    Ok(nested.map(|folder| format!("another git repository is in {}", folder.display())))
}

/// Saves the worktree as it is now, and returns the ref that keeps it. The worktree doesn't
/// change. Files that git ignores are not saved.
pub fn save(worktree: &Path) -> Result<String, String> {
    let record = PathBuf::from(run_git(worktree, &["rev-parse", "--absolute-git-dir"])?);
    // Work in a copy of the index, so that a failure leaves everything as it was.
    let index = record.join("index.saving");
    fs::copy(record.join("index"), &index).map_err(|e| format!("failed to copy its index: {e}"))?;
    let saved = save_with(worktree, &index);
    let _ = fs::remove_file(&index);
    saved
}

fn save_with(worktree: &Path, index: &Path) -> Result<String, String> {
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

    let is_repository = |line: &str| line.starts_with("160000 ");
    if git(&["ls-files", "--stage"])?.lines().any(is_repository) {
        return Err("it contains another git repository".to_string());
    }
    let changed = git(&["diff", "--cached", "--name-only", "-z", "HEAD"])?;
    let changed: Vec<&str> = changed.split_terminator('\0').collect();
    for some in changed.chunks(50) {
        let filters = git(&[&["check-attr", "-z", "filter", "--"], some].concat())?;
        let filters: Vec<&str> = filters.split_terminator('\0').collect();
        // Each answer is a path, the attribute and its value. Git LFS keeps the whole file.
        let known = ["unspecified", "unset", "lfs"];
        if let Some(other) = filters.chunks(3).find(|f| !known.contains(&f[f.len() - 1])) {
            return Err(format!("a git filter may leave out some of {}", other[0]));
        }
    }

    let mut commit = head.clone();
    if staged != committed && staged != all {
        let message = "Staged changes";
        commit = git(&["commit-tree", &staged, "-p", &commit, "-m", message])?;
    }
    if all != committed || commit != head {
        let message = "Uncommitted changes, saved before their worktree was removed";
        commit = git(&["commit-tree", &all, "-p", &commit, "-m", message])?;
    }
    let folder = worktree.file_name().unwrap_or_default().to_string_lossy();
    let name = format!("refs/agent-saved/{}-{}", sanitize_slug(&folder), now_unix());
    // The empty value makes git refuse a name that exists.
    git(&["update-ref", &name, &commit, ""])?;

    // This comes last, in case someone is still working there. An index without the times of
    // the files makes git compare what is in them.
    git(&["read-tree", &all])?;
    let same = git(&["diff", "--quiet"]).is_ok();
    if !same || !git(&["ls-files", "--others", "--exclude-standard"])?.is_empty() {
        return Err(format!("it changed while it was being saved as {name}"));
    }
    Ok(name)
}
