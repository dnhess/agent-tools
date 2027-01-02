//! Runs the real `agent-doctor` against repositories locked by the real `smart-worktree`.

#[path = "../../smart-worktree/tests/support/mod.rs"]
mod support;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use support::{smart_worktree, stderr, TestRepo};

/// The details of the doctor's worktree warnings, run with only git and these programs on
/// PATH, and outside any checkout, so only `dir` is inspected.
fn warnings(repo: &TestRepo, args: &[&str], dir: &Path, programs: &[&Path]) -> Vec<String> {
    let git = format!("git{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").unwrap();
    let git_dir: PathBuf = std::env::split_paths(&path)
        .find(|d| d.join(&git).is_file())
        .unwrap();
    let mut path_dirs = vec![git_dir];
    path_dirs.extend(programs.iter().map(|p| p.parent().unwrap().to_path_buf()));
    let home = repo.dir.with_extension("home");
    std::fs::create_dir_all(&home).unwrap();
    // Windows also looks for programs next to this one, where cargo may have put them.
    let mut doctor = PathBuf::from(env!("CARGO_BIN_EXE_agent-doctor"));
    if cfg!(windows) {
        doctor = home.join("agent-doctor.exe");
        std::fs::copy(env!("CARGO_BIN_EXE_agent-doctor"), &doctor).unwrap();
    }
    let out = Command::new(doctor)
        .args(["--json"])
        .args(args)
        .arg(dir)
        .current_dir(&home)
        .env("PATH", std::env::join_paths(path_dirs).unwrap())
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
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["name"].as_str().unwrap().starts_with("worktrees:"))
        .map(|c| c["detail"].as_str().unwrap().to_string())
        .collect()
}

/// The only warning when `smart-worktree` isn't there to say which locks are still held.
fn warning(repo: &TestRepo, args: &[&str], dir: &Path) -> String {
    let mut details = warnings(repo, args, dir, &[]);
    assert_eq!(details.len(), 1, "{details:?}");
    details.remove(0)
}

#[test]
fn work_in_progress_is_not_left_over() {
    let repo = TestRepo::new();
    repo.acquire("one");
    repo.acquire("two");
    let check = || warnings(&repo, &["--repo"], &repo.dir, &[smart_worktree()]);
    assert_eq!(check(), [""; 0]);
    let team = ["--force-worktree", "--worktree-dir", ".worktrees/team"];
    repo.json(&[&["acquire", "--task", "three"], &team[..]].concat());
    assert_eq!(check(), [""; 0]);

    // Nobody came back for the second task.
    repo.age_lock("two", 25);
    let details = check();
    assert!(
        details[0].starts_with("1 agent lock(s), 1 .worktrees/ dir(s)"),
        "{details:?}"
    );

    repo.json(&["release", "--task", "two"]);
    let details = check();
    assert!(
        details[0].starts_with("0 agent lock(s), 1 .worktrees/ dir(s)"),
        "{details:?}"
    );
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
