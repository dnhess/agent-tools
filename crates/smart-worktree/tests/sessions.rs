//! Folders that agent sessions claim by editing in them.

mod support;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use support::{folder, now, smart_worktree, stderr, TestRepo};

const REFUSED: i32 = 3;

fn claim(repo: &TestRepo, session: &str, path: &Path) -> Output {
    repo.run(&[
        "claim",
        "--session",
        session,
        "--path",
        path.to_str().unwrap(),
    ])
}

fn claims(repo: &TestRepo, session: &str, path: &Path) -> bool {
    let out = claim(repo, session, path);
    match out.status.code() {
        Some(0) => true,
        Some(REFUSED) => false,
        _ => panic!("{out:?}"),
    }
}

/// Acquires a folder from the shell of an agent session.
fn acquire_in(repo: &TestRepo, variable: &str, session: &str, task: &str) -> Value {
    let out = Command::new(smart_worktree())
        .args(["acquire", "--json", "--task", task])
        .current_dir(&repo.dir)
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env(variable, session)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn locks(repo: &TestRepo) -> Vec<String> {
    let status = repo.json(&["status"]);
    let locks = status["active_locks"].as_array().unwrap();
    let mut names: Vec<_> = locks
        .iter()
        .map(|lock| lock["task"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

fn set_age(repo: &TestRepo, task: &str, minutes: u64) {
    let mut lock = repo.read_lock(task);
    lock["created_at_unix"] = (now() - minutes * 60).into();
    repo.write_lock(task, &lock);
}

fn dead_pid() -> u32 {
    let mut child = Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    child.wait().unwrap();
    child.id()
}

#[test]
fn a_second_session_cannot_edit_in_the_same_checkout() {
    let repo = TestRepo::new();
    let file = repo.dir.join("new folder").join("a.txt");
    assert!(claims(&repo, "first-session", &file));
    assert!(claims(&repo, "first-session", &repo.dir.join("b.txt")));
    assert_eq!(locks(&repo), ["session-first-se"]);

    let refusal = stderr(&claim(&repo, "second-session", &file));
    for hint in [
        "another agent session is editing in",
        "smart-worktree acquire --task",
        "smart-worktree release --task session-first-se",
    ] {
        assert!(refusal.contains(hint), "{refusal}");
    }
    assert_eq!(locks(&repo), ["session-first-se"]);

    repo.json(&["release", "--task", "session-first-se"]);
    assert!(claims(&repo, "second-session", &file));
}

#[test]
fn an_agent_started_by_a_session_shares_its_folder() {
    let repo = TestRepo::new();
    let path = repo.dir.to_str().unwrap();
    assert!(claims(&repo, "outer", &repo.dir));
    let inner = [
        "claim",
        "--session",
        "inner",
        "--session",
        "outer",
        "--path",
    ];
    assert!(repo.run(&[&inner[..], &[path]].concat()).status.success());
    assert!(!claims(&repo, "inner", &repo.dir));
}

#[test]
fn a_claim_ends_after_half_an_hour_without_edits() {
    let repo = TestRepo::new();
    let name = "session-first";
    assert!(claims(&repo, "first", &repo.dir));

    set_age(&repo, name, 29);
    assert!(!claims(&repo, "second", &repo.dir));
    // An edit renews the claim.
    assert!(claims(&repo, "first", &repo.dir));
    assert!(now() - repo.read_lock(name)["created_at_unix"].as_u64().unwrap() < 60);

    set_age(&repo, name, 31);
    assert!(claims(&repo, "second", &repo.dir));
    assert_eq!(locks(&repo), ["session-second"]);
}

#[test]
fn a_claim_ends_with_its_process() {
    let repo = TestRepo::new();
    let claim_for = |sessions: &[&str], pid: u32| {
        let (path, pid) = (repo.dir.to_str().unwrap(), pid.to_string());
        let mut args = vec!["claim", "--path", path, "--pid", &pid];
        args.extend(sessions.iter().flat_map(|id| ["--session", id]));
        assert!(repo.run(&args).status.success());
    };
    claim_for(&["first"], dead_pid());
    // The session was resumed in a new process, and then started an agent that has ended.
    claim_for(&["first"], std::process::id());
    claim_for(&["inner", "first"], dead_pid());
    assert!(!claims(&repo, "second", &repo.dir));

    claim_for(&["first"], dead_pid());
    assert!(claims(&repo, "second", &repo.dir));
    assert_eq!(locks(&repo), ["session-second"]);
}

#[test]
fn ending_a_session_frees_only_what_it_claimed_by_editing() {
    let repo = TestRepo::new();
    acquire_in(&repo, "CLAUDE_CODE_SESSION_ID", "first", "task");
    let other = repo.dir.join("other");
    repo.git(&["worktree", "add", "-q", "--detach", other.to_str().unwrap()]);
    assert!(claims(&repo, "first", &other));
    let third = repo.dir.join("third");
    repo.git(&["worktree", "add", "-q", "--detach", third.to_str().unwrap()]);
    assert!(claims(&repo, "second", &third));
    assert_eq!(locks(&repo), ["session-first", "session-second", "task"]);

    let result = repo.json(&["release", "--session", "first"]);
    assert_eq!(result["released"], json!(["session-first"]));
    assert_eq!(locks(&repo), ["session-second", "task"]);
    repo.error(&["release", "--session", "first", "--task", "task"]);
    repo.error(&["release"]);
}

#[test]
fn a_sessions_own_claim_does_not_push_it_into_a_worktree() {
    for variable in ["CLAUDE_CODE_SESSION_ID", "CODEX_THREAD_ID"] {
        let repo = TestRepo::new();
        assert!(claims(&repo, "first", &repo.dir));
        let mine = acquire_in(&repo, variable, "first", "mine");
        assert_eq!(mine["mode"], "in-place");
        // The task's lock takes the place of the claim.
        assert_eq!(locks(&repo), ["mine"]);

        assert!(claims(&repo, "first", &repo.dir));
        assert!(!claims(&repo, "second", &repo.dir));
        assert_eq!(locks(&repo), ["mine"]);
    }
}

#[test]
fn a_claim_sends_other_sessions_to_a_worktree_of_their_own() {
    let repo = TestRepo::new();
    assert!(claims(&repo, "first", &repo.dir));
    let theirs = acquire_in(&repo, "CLAUDE_CODE_SESSION_ID", "second", "theirs");
    assert_eq!(theirs["mode"], "worktree");

    let file: PathBuf = repo.worktree("theirs").join("a.txt");
    assert!(folder(&theirs).exists());
    assert!(claims(&repo, "second", &file));
    assert!(!claims(&repo, "first", &file));
    assert_eq!(locks(&repo), ["session-first", "theirs"]);
}

#[test]
fn a_lock_that_names_no_session_lets_any_session_edit() {
    let repo = TestRepo::new();
    // acp-router and agent-overnight acquire a folder for an agent they start later.
    repo.acquire_for("routed", std::process::id());
    assert!(claims(&repo, "first", &repo.dir));
    assert_eq!(locks(&repo), ["routed"]);
}

#[test]
fn a_session_can_claim_several_checkouts() {
    let repo = TestRepo::new();
    let other = repo.dir.join("other");
    repo.git(&["worktree", "add", "-q", "--detach", other.to_str().unwrap()]);
    for _ in 0..2 {
        assert!(claims(&repo, "first", &repo.dir));
        assert!(claims(&repo, "first", &other.join("a.txt")));
    }
    assert_eq!(locks(&repo), ["session-first", "session-first-2"]);
    assert!(!claims(&repo, "second", &repo.dir));
    assert!(!claims(&repo, "second", &other));
}

#[test]
fn files_outside_a_repository_need_no_claim() {
    let repo = TestRepo::new();
    let outside = repo.dir.parent().unwrap().join("not-a-repo").join("a.txt");
    assert!(claims(&repo, "first", &outside));
    assert!(locks(&repo).is_empty());
}
