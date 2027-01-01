//! Runs the real `agent-doctor` against repositories locked by the real `smart-worktree`.

#[path = "../../smart-worktree/tests/support/mod.rs"]
mod support;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use support::{stderr, TestRepo};

/// The detail of the doctor's only worktree warning, run with nothing but git on PATH
/// and outside any checkout, so only `dir` is inspected.
fn warning(repo: &TestRepo, args: &[&str], dir: &Path) -> String {
    let git = format!("git{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").unwrap();
    let git_dir: PathBuf = std::env::split_paths(&path)
        .find(|d| d.join(&git).is_file())
        .unwrap();
    let home = repo.dir.with_extension("home");
    std::fs::create_dir_all(&home).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_agent-doctor"))
        .args(["--json"])
        .args(args)
        .arg(dir)
        .current_dir(&home)
        .env("PATH", git_dir)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("GH_CONFIG_DIR", &home)
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .output()
        .unwrap();
    std::fs::remove_dir_all(&home).unwrap();
    let report: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", stderr(&out)));
    let details: Vec<&str> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["name"].as_str().unwrap().starts_with("worktrees:"))
        .map(|c| c["detail"].as_str().unwrap())
        .collect();
    assert_eq!(details.len(), 1, "{report:#}");
    details[0].to_string()
}

#[test]
fn locks_and_worktrees_are_counted_from_every_checkout() {
    let repo = TestRepo::new();
    repo.acquire("one");
    repo.acquire("two");
    for dir in [&repo.dir, &repo.worktree("two")] {
        let detail = warning(&repo, &["--repo"], dir);
        assert!(
            detail.starts_with("2 agent lock(s), 1 .worktrees/ dir(s)"),
            "{}: {detail}",
            dir.display()
        );
    }
}

#[test]
fn a_scan_counts_locks_of_linked_worktrees() {
    let repo = TestRepo::new();
    repo.acquire("one");
    repo.acquire("two");
    let detail = warning(&repo, &["--scan-dir"], &repo.dir.join(".worktrees"));
    assert!(
        detail.starts_with("2 agent lock(s), 1 .worktrees/ dir(s)"),
        "{detail}"
    );
}

#[test]
fn a_separate_git_folder_is_followed() {
    let repo = TestRepo::new();
    let data = repo.dir.with_extension("data");
    repo.git(&["init", "-q", "--separate-git-dir", data.to_str().unwrap()]);
    repo.acquire("one");
    std::fs::create_dir_all(repo.worktree("left")).unwrap();
    let detail = warning(&repo, &["--repo"], &repo.dir);
    std::fs::remove_dir_all(&data).unwrap();
    assert!(
        detail.starts_with("1 agent lock(s), 1 .worktrees/ dir(s)"),
        "{detail}"
    );
}
