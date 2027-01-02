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

/// Claims the checkout for a session, then for each one that started it.
fn claims_as(repo: &TestRepo, sessions: &[&str], pid: Option<u32>) -> bool {
    let pid = pid.map(|pid| pid.to_string());
    let mut args = vec!["claim", "--path", repo.dir.to_str().unwrap()];
    args.extend(sessions.iter().flat_map(|id| ["--session", id]));
    args.extend(pid.iter().flat_map(|pid| ["--pid", pid]));
    let out = repo.run(&args);
    match out.status.code() {
        Some(0) => true,
        Some(REFUSED) => false,
        _ => panic!("{out:?}"),
    }
}

/// Runs `acquire` from the shell of an agent session.
fn try_acquire_in(repo: &TestRepo, variable: &str, session: &str, task: &str) -> Output {
    Command::new(smart_worktree())
        .args(["acquire", "--json", "--task", task])
        .current_dir(&repo.dir)
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env(variable, session)
        .output()
        .unwrap()
}

fn acquire_in(repo: &TestRepo, variable: &str, session: &str, task: &str) -> Value {
    let out = try_acquire_in(repo, variable, session, task);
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
    assert!(claims(&repo, "outer", &repo.dir));
    assert!(claims_as(&repo, &["inner", "outer"], None));
    assert!(!claims(&repo, "inner", &repo.dir));
}

#[test]
fn a_shared_claim_outlives_the_agents_that_a_session_starts() {
    for later in [&["outer"][..], &["sibling", "outer"]] {
        let repo = TestRepo::new();
        assert!(claims_as(&repo, &["inner", "outer"], Some(dead_pid())));
        assert!(claims_as(&repo, later, None));
        repo.json(&["release", "--session", "inner"]);
        assert!(!claims(&repo, "stranger", &repo.dir), "{later:?}");

        repo.json(&["release", "--session", "outer"]);
        assert!(claims(&repo, "stranger", &repo.dir), "{later:?}");
    }
}

#[test]
fn a_resumed_session_takes_its_new_parent_along() {
    let repo = TestRepo::new();
    assert!(claims_as(&repo, &["inner", "old"], None));
    assert!(claims_as(&repo, &["inner", "new"], None));
    assert!(!claims(&repo, "old", &repo.dir));
    assert!(claims(&repo, "new", &repo.dir));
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
    let claim_for = |sessions: &[&str], pid| assert!(claims_as(&repo, sessions, Some(pid)));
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
fn an_agent_that_outlives_its_session_keeps_the_claim() {
    let repo = TestRepo::new();
    assert!(claims_as(&repo, &["outer"], Some(dead_pid())));
    let running = Some(std::process::id());
    assert!(claims_as(&repo, &["inner", "outer"], running));
    assert!(!claims(&repo, "stranger", &repo.dir));
    // The session may be resumed.
    assert!(claims(&repo, "outer", &repo.dir));
}

#[test]
fn an_edit_that_names_no_process_keeps_the_one_that_runs() {
    let repo = TestRepo::new();
    let pid = || repo.read_lock("session-first")["pid"].as_u64();
    let running = std::process::id();
    assert!(claims_as(&repo, &["first"], Some(running)));
    assert!(claims_as(&repo, &["first"], None));
    assert_eq!(pid(), Some(running.into()));

    // The session was resumed by something that doesn't say which process it is.
    assert!(claims_as(&repo, &["first"], Some(dead_pid())));
    assert!(claims_as(&repo, &["first"], None));
    assert_eq!(pid(), None);
    assert!(!claims(&repo, "second", &repo.dir));
}

/// Inside a sandbox, Windows may refuse to say which processes are running.
#[cfg(windows)]
#[test]
fn a_process_that_cannot_be_looked_up_counts_as_running() {
    let repo = TestRepo::new();
    // Windows looks next to a program first. This one fails when called like `tasklist`.
    let folder = repo.dir.join("programs");
    std::fs::create_dir(&folder).unwrap();
    let program = folder.join("smart-worktree.exe");
    std::fs::copy(smart_worktree(), &program).unwrap();
    std::fs::copy(smart_worktree(), folder.join("tasklist.exe")).unwrap();

    assert!(claims_as(&repo, &["first"], Some(std::process::id())));
    let out = Command::new(program)
        .args(["claim", "--session", "second", "--path"])
        .arg(&repo.dir)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(REFUSED), "{out:?}");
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
fn a_task_belongs_to_the_session_that_acquired_it() {
    let repo = TestRepo::new();
    let variable = "CODEX_THREAD_ID";
    acquire_in(&repo, variable, "first", "fix");
    acquire_in(&repo, variable, "first", "fix");

    let out = try_acquire_in(&repo, variable, "second", "fix");
    assert!(!out.status.success());
    let refusal = stderr(&out);
    assert!(refusal.contains("release --task \"fix\""), "{refusal}");
    assert!(claims(&repo, "first", &repo.dir));

    // Someone looking up the folder from a plain terminal doesn't take it either.
    repo.acquire("fix");
    assert!(!claims(&repo, "second", &repo.dir));
}

#[test]
fn a_task_without_a_session_goes_to_the_first_that_acquires_it() {
    let repo = TestRepo::new();
    repo.acquire("fix");
    acquire_in(&repo, "CODEX_THREAD_ID", "first", "fix");
    let out = try_acquire_in(&repo, "CODEX_THREAD_ID", "second", "fix");
    assert!(stderr(&out).contains("belongs to another agent session"));
    assert!(!claims(&repo, "second", &repo.dir));
}

#[test]
fn the_first_session_to_edit_under_a_lock_without_one_keeps_others_out() {
    let repo = TestRepo::new();
    let variable = "CODEX_THREAD_ID";
    // acp-router and agent-overnight acquire a folder for an agent they start later.
    repo.acquire("routed");
    assert!(claims(&repo, "first", &repo.dir));
    assert!(claims(&repo, "first", &repo.dir));
    assert!(!claims(&repo, "second", &repo.dir));
    assert_eq!(locks(&repo), ["routed", "session-first"]);

    // Whoever took the lock can still look up the folder, but another session can't have it.
    repo.acquire("routed");
    let out = try_acquire_in(&repo, variable, "second", "routed");
    assert!(stderr(&out).contains("already in use by task 'session-first'"));

    repo.json(&["release", "--task", "routed"]);
    assert!(locks(&repo).is_empty());
}

#[test]
fn releasing_a_task_keeps_claims_on_other_folders() {
    let repo = TestRepo::new();
    let other = repo.dir.join("other");
    repo.git(&["worktree", "add", "-q", "--detach", other.to_str().unwrap()]);
    repo.acquire("routed");
    assert!(claims(&repo, "first", &other));
    repo.json(&["release", "--task", "routed"]);
    assert_eq!(locks(&repo), ["session-first"]);

    // Without a lock of its own, a task can't move in with a session.
    repo.json(&["release", "--task", "session-first"]);
    repo.git(&[
        "worktree",
        "add",
        "-q",
        ".worktrees/late",
        "-b",
        "agent/late",
    ]);
    assert!(claims(&repo, "first", &repo.worktree("late")));
    let error = repo.error(&["acquire", "--task", "late"]);
    assert!(
        error.contains("already in use by task 'session-first'"),
        "{error}"
    );
}

#[test]
fn an_edit_renews_the_lock_of_a_task() {
    let repo = TestRepo::new();
    let day = 24 * 60;
    acquire_in(&repo, "CODEX_THREAD_ID", "first", "task");
    // No other session has needed the folder since the lock expired.
    set_age(&repo, "task", day + 1);
    let old = repo.read_lock("task");
    assert!(claims_as(&repo, &["first"], Some(std::process::id())));
    let mut renewed = repo.read_lock("task");
    assert!(now() - renewed["created_at_unix"].as_u64().unwrap() < 60);
    // Nothing else changes. The task's lock doesn't end with the session's process.
    renewed["created_at_unix"] = old["created_at_unix"].clone();
    assert_eq!(renewed, old);

    let mut lock = old;
    lock["pid"] = std::process::id().into();
    repo.write_lock("task", &lock);
    set_age(&repo, "task", day - 1);
    assert!(claims(&repo, "first", &repo.dir));
    assert!(now() - repo.read_lock("task")["created_at_unix"].as_u64().unwrap() < 60);

    // The process that the lock was taken for has ended, but the session is still editing.
    lock["pid"] = dead_pid().into();
    repo.write_lock("task", &lock);
    assert!(claims(&repo, "first", &repo.dir));
    assert!(!claims(&repo, "second", &repo.dir));
}

#[test]
fn a_task_cannot_take_the_name_of_a_claim() {
    let repo = TestRepo::new();
    assert!(claims(&repo, "first", &repo.dir));
    for session in ["first", "second"] {
        let out = try_acquire_in(&repo, "CODEX_THREAD_ID", session, "session-first");
        assert!(stderr(&out).contains("choose another name"), "{out:?}");
    }
    assert!(!claims(&repo, "second", &repo.dir));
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
fn several_checkouts_are_claimed_together_or_not_at_all() {
    let (repo, elsewhere) = (TestRepo::new(), TestRepo::new());
    let other = repo.dir.join("other");
    repo.git(&["worktree", "add", "-q", "--detach", other.to_str().unwrap()]);
    let files = [&repo.dir, &elsewhere.dir, &other].map(|dir| dir.join("a.txt"));
    let claims_all = |session: &str| {
        let mut args = vec!["claim", "--session", session];
        args.extend(files.iter().flat_map(|f| ["--path", f.to_str().unwrap()]));
        repo.run(&args).status.code()
    };
    for taken in [&other, &elsewhere.dir] {
        assert!(claims(&repo, "first", taken));
        assert_eq!(claims_all("second"), Some(REFUSED));
        assert_eq!(locks(&repo).len() + locks(&elsewhere).len(), 1);
        for repo in [&repo, &elsewhere] {
            repo.json(&["release", "--session", "first"]);
        }
    }
    for _ in 0..2 {
        assert_eq!(claims_all("second"), Some(0));
        assert_eq!(locks(&repo), ["session-second", "session-second-2"]);
        assert_eq!(locks(&elsewhere), ["session-second"]);
    }
}

#[test]
fn files_outside_a_checkout_need_no_claim() {
    let repo = TestRepo::new();
    let outside = repo.dir.parent().unwrap().join("not-a-repo").join("a.txt");
    assert!(claims(&repo, "first", &outside));
    assert!(claims(&repo, "first", &repo.dir.join(".git/info/exclude")));
    assert!(locks(&repo).is_empty());
}

#[test]
fn a_repository_that_git_cannot_read_is_an_error() {
    let repo = TestRepo::new();
    std::fs::write(repo.dir.join(".git/config"), "[broken").unwrap();
    let out = claim(&repo, "first", &repo.dir);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
}

#[test]
fn a_relative_path_is_in_the_chosen_repository() {
    let (here, there) = (TestRepo::new(), TestRepo::new());
    let chosen = there.dir.to_str().unwrap();
    let args = [
        "--repo",
        chosen,
        "claim",
        "--session",
        "first",
        "--path",
        "a",
    ];
    assert!(here.run(&args).status.success());
    assert!(locks(&here).is_empty());
    assert_eq!(locks(&there), ["session-first"]);
}
