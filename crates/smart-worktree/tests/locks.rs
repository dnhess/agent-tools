//! Runs the real binary against throwaway git repositories.

mod support;

use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};
use support::{folder, now, smart_worktree, stderr, TestRepo};

/// The PID of a process that has already exited.
fn dead_pid() -> u32 {
    let mut child = Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    child.wait().unwrap();
    child.id()
}

fn listing(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        files.push((path.clone(), fs::read(&path).unwrap_or_default()));
    }
    files.sort();
    files
}

#[test]
fn second_task_gets_its_own_folder() {
    let repo = TestRepo::new();
    let first = repo.acquire("one");
    let second = repo.acquire("two");

    assert_eq!(first["mode"], "in-place");
    assert_eq!(second["mode"], "worktree");
    assert_ne!(folder(&first), folder(&second));
    assert_eq!(second["reaped_stale_locks"], json!([]));
}

#[test]
fn simultaneous_acquires_never_share_a_folder() {
    const TASKS: usize = 12;
    let repo = Arc::new(TestRepo::new());
    let barrier = Arc::new(Barrier::new(TASKS));
    let threads: Vec<_> = (0..TASKS)
        .map(|i| {
            let (repo, barrier) = (repo.clone(), barrier.clone());
            thread::spawn(move || {
                barrier.wait();
                repo.run(&["acquire", "--task", &format!("task-{i}"), "--json"])
            })
        })
        .collect();
    let outputs: Vec<Output> = threads.into_iter().map(|t| t.join().unwrap()).collect();

    let failures: Vec<String> = outputs
        .iter()
        .filter(|o| !o.status.success())
        .map(stderr)
        .collect();
    let results: Vec<Value> = outputs
        .iter()
        .filter(|o| o.status.success())
        .map(|o| serde_json::from_slice(&o.stdout).unwrap())
        .collect();
    let in_place = results.iter().filter(|r| r["mode"] == "in-place").count();
    let folders: HashSet<PathBuf> = results.iter().map(folder).collect();

    assert!(
        failures.is_empty() && in_place == 1 && folders.len() == TASKS,
        "{TASKS} acquires: {in_place} in-place, {} distinct folders, failures: {failures:?}",
        folders.len()
    );
}

#[test]
fn release_frees_the_repo() {
    let repo = TestRepo::new();
    repo.acquire("one");
    assert_eq!(repo.json(&["release", "--task", "one"])["released"], true);

    assert_eq!(repo.acquire("two")["mode"], "in-place");
}

#[test]
fn lock_of_a_dead_owner_is_reaped() {
    let repo = TestRepo::new();
    repo.acquire_for("one", dead_pid());
    let second = repo.acquire("two");

    assert_eq!(second["reaped_stale_locks"], json!(["one"]));
    assert_eq!(second["mode"], "in-place");
}

#[test]
fn lock_of_a_live_owner_is_kept() {
    let repo = TestRepo::new();
    repo.acquire_for("one", std::process::id());

    let lock = &repo.json(&["status"])["active_locks"][0];
    assert_eq!(lock["pid"], std::process::id());
    assert_eq!(lock["pid_alive"], true);
    assert_eq!(lock["stale"], false);
    assert_eq!(repo.acquire("two")["mode"], "worktree");
}

#[test]
fn lock_without_an_owner_expires_by_age() {
    let repo = TestRepo::new();
    repo.acquire("one");

    repo.age_lock("one", 23);
    let lock = &repo.json(&["status"])["active_locks"][0];
    assert_eq!(lock["pid_alive"], Value::Null);
    assert_eq!(lock["stale"], false);

    repo.age_lock("one", 25);
    assert_eq!(repo.json(&["status"])["active_locks"][0]["stale"], true);
    let second = repo.acquire("two");
    assert_eq!(second["reaped_stale_locks"], json!(["one"]));
    assert_eq!(second["mode"], "in-place");
}

#[test]
fn zero_is_not_an_owner_pid() {
    let repo = TestRepo::new();
    let out = repo.run(&["acquire", "--task", "one", "--pid", "0"]);

    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("invalid value '0'"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn old_format_lock_files_still_count() {
    let old_lock = |task: &str, pid: u32| {
        json!({
            "task": task,
            "mode": "in-place",
            "path": "/somewhere",
            "pid": pid,
            "created_at_unix": now(),
        })
    };
    let repo = TestRepo::new();
    repo.write_lock("live", &old_lock("live", std::process::id()));
    repo.write_lock("dead", &old_lock("dead", dead_pid()));
    let result = repo.acquire("new");

    assert_eq!(result["reaped_stale_locks"], json!(["dead"]));
    assert_eq!(result["mode"], "worktree");
}

#[test]
fn cleanup_dry_run_changes_nothing() {
    let repo = TestRepo::new();
    repo.json(&["cleanup", "--dry-run"]);
    assert!(!repo.lock_dir().exists(), "dry run created the lock folder");

    repo.acquire("one");
    repo.acquire("two");
    repo.age_lock("one", 25);
    fs::remove_file(repo.lock_dir().join("guard.lock")).ok();
    let before = listing(&repo.lock_dir());
    let result = repo.json(&["cleanup", "--dry-run"]);

    assert_eq!(result["reaped_stale_locks"], json!(["one"]));
    assert_eq!(listing(&repo.lock_dir()), before);
    assert!(repo.dir.join(".worktrees").join("two").exists());
}

fn action(cleanup: &Value, path: &Path) -> String {
    let items = cleanup["items"].as_array().unwrap();
    let item = items
        .iter()
        .find(|i| Path::new(i["path"].as_str().unwrap()).file_name() == path.file_name())
        .unwrap_or_else(|| panic!("{} not in {cleanup:#}", path.display()));
    format!(
        "{}: {}",
        item["action"].as_str().unwrap(),
        item["reason"].as_str().unwrap()
    )
}

#[test]
fn cleanup_keeps_worktrees_with_an_active_lock() {
    let repo = TestRepo::new();
    repo.acquire("one");
    repo.acquire("two");
    repo.acquire("three");
    repo.json(&["release", "--task", "three"]);
    let (locked, free) = (repo.worktree("two"), repo.worktree("three"));

    for args in [&["cleanup"][..], &["cleanup", "--all"]] {
        let preview = repo.json(&[args, &["--dry-run"]].concat());
        assert!(action(&preview, &locked).starts_with("skipped: locked by active task 'two'"));
        if free.exists() {
            assert!(action(&preview, &free).starts_with("would-remove: "));
        }
        let free_existed = free.exists();
        let result = repo.json(args);
        assert!(action(&result, &locked).starts_with("skipped: locked by active task 'two'"));
        assert_eq!(
            result["items"].as_array().unwrap().len(),
            1 + usize::from(free_existed)
        );
        assert!(locked.exists());
        assert!(!free.exists());
        assert!(repo.lock_file("two").exists());
    }
}

#[test]
fn cleanup_keeps_a_worktree_whose_subfolder_is_locked() {
    let repo = TestRepo::new();
    repo.json(&["acquire", "--task", "two", "--force-worktree"]);
    let inside = repo.worktree("two").join("nested");
    fs::create_dir(&inside).unwrap();
    let mut lock = repo.read_lock("two");
    lock["path"] = inside.to_str().unwrap().into();
    repo.write_lock("two", &lock);

    let result = repo.json(&["cleanup", "--all"]);
    assert!(action(&result, &repo.worktree("two")).starts_with("skipped: locked by active task"));
    assert!(repo.worktree("two").exists());
}

#[test]
fn cleanup_keeps_a_worktree_that_contains_another() {
    let repo = TestRepo::new();
    let (outer, inner) = (repo.worktree("outer"), repo.worktree("outer").join("inner"));
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "agent/outer",
        outer.to_str().unwrap(),
    ]);
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "agent/inner",
        inner.to_str().unwrap(),
    ]);
    fs::write(
        repo.dir.join(".git").join("info").join("exclude"),
        "inner/\n",
    )
    .unwrap();

    let preview = repo.json(&["cleanup", "--all", "--dry-run"]);
    let result = repo.json(&["cleanup", "--all"]);
    for (cleanup, removal) in [(&preview, "would-remove"), (&result, "removed")] {
        assert!(action(cleanup, &outer).starts_with("skipped: contains another worktree"));
        assert!(action(cleanup, &inner).starts_with(removal));
    }
    assert!(outer.exists());
    assert!(!inner.exists());
}

#[test]
fn cleanup_keeps_the_worktree_it_runs_in() {
    let repo = TestRepo::new();
    let here = repo.worktree("here");
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "agent/here",
        here.to_str().unwrap(),
    ]);

    let result = repo.json_in(&here, &["cleanup", "--all"]);
    assert!(action(&result, &here).starts_with("skipped: current worktree"));
    assert!(here.exists());
}

#[test]
fn cleanup_keeps_worktrees_locked_in_git() {
    let repo = TestRepo::new();
    let path = repo.worktree("kept");
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "agent/kept",
        path.to_str().unwrap(),
    ]);
    repo.git(&["worktree", "lock", path.to_str().unwrap()]);

    for args in [&["cleanup", "--dry-run"][..], &["cleanup"]] {
        assert!(action(&repo.json(args), &path).starts_with("skipped: locked in git"));
    }
}

#[test]
fn cleanup_continues_after_a_failed_removal() {
    let repo = TestRepo::new();
    let (bad, good) = (repo.worktree("bad"), repo.worktree("good"));
    for (path, branch) in [(&bad, "agent/bad"), (&good, "agent/good")] {
        repo.git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            branch,
            path.to_str().unwrap(),
        ]);
    }
    // Git refuses to remove a worktree with an initialised submodule, even a clean one.
    let admin = repo.dir.join(".git").join("worktrees").join("bad");
    fs::create_dir_all(admin.join("modules").join("sub")).unwrap();

    let result = repo.json(&["cleanup"]);
    assert!(action(&result, &bad).starts_with("failed: git worktree remove"));
    assert!(action(&result, &good).starts_with("removed: "));
    assert!(bad.exists());
    assert!(!good.exists());
}

#[test]
fn cleanup_never_deletes_another_tasks_lock_by_folder_name() {
    let repo = TestRepo::new();
    let path = repo.worktree("one");
    repo.acquire("one");
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "agent/one",
        path.to_str().unwrap(),
    ]);

    repo.json(&["cleanup"]);
    assert!(!path.exists());
    assert!(repo.lock_file("one").exists());
}

#[test]
fn acquiring_inside_a_worktree_does_not_nest() {
    let repo = TestRepo::new();
    repo.acquire("one");
    repo.acquire("two");
    let third = repo.json_in(&repo.worktree("two"), &["acquire", "--task", "three"]);

    assert_eq!(
        folder(&third),
        repo.worktree("three").canonicalize().unwrap()
    );
}

#[test]
fn in_place_means_the_current_checkout() {
    let repo = TestRepo::new();
    let other = repo.worktree("other");
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "other",
        other.to_str().unwrap(),
    ]);
    let result = repo.json_in(&other, &["acquire", "--task", "one"]);

    assert_eq!(result["mode"], "in-place");
    assert_eq!(folder(&result), other.canonicalize().unwrap());
}

#[test]
fn a_folder_held_by_another_task_is_refused() {
    let repo = TestRepo::new();
    let path = repo.worktree("two");
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "agent/two",
        path.to_str().unwrap(),
    ]);
    repo.json_in(&path, &["acquire", "--task", "holder"]);

    let error = repo.error(&["acquire", "--task", "two"]);
    assert!(error.contains("already in use by task 'holder'"), "{error}");
    assert!(!repo.lock_file("two").exists());
}

#[test]
fn different_names_with_the_same_slug_are_refused() {
    let repo = TestRepo::new();
    repo.acquire("Fix Auth");
    assert_eq!(repo.read_lock("fix-auth")["name"], "Fix Auth");

    let error = repo.error(&["acquire", "--task", "fix/auth"]);
    assert!(error.contains("'Fix Auth'"), "{error}");
    repo.acquire("Fix Auth");
}

#[test]
fn the_same_owner_can_acquire_again() {
    let repo = TestRepo::new();
    repo.acquire_for("one", std::process::id());
    assert_eq!(
        repo.acquire_for("one", std::process::id())["mode"],
        "in-place"
    );
}

#[test]
fn a_task_with_another_live_owner_is_refused() {
    let repo = TestRepo::new();
    repo.acquire_for("one", std::process::id());
    let mut other = Command::new("git")
        .args(["cat-file", "--batch"])
        .current_dir(&repo.dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();

    let error = repo.error(&["acquire", "--task", "one", "--pid", &other.id().to_string()]);
    other.kill().unwrap();
    other.wait().unwrap();

    assert!(
        error.contains(&format!("pid {}", std::process::id())),
        "{error}"
    );
    assert_eq!(repo.read_lock("one")["pid"], std::process::id());
}

#[test]
fn reacquiring_returns_the_same_folder_and_renews_the_lock() {
    let repo = TestRepo::new();
    let first = repo.acquire_for("one", std::process::id());
    // The agent's own edits must not push it into a second folder.
    fs::write(repo.dir.join("edited.txt"), "work").unwrap();
    repo.age_lock("one", 5);
    let again = repo.acquire_for("one", std::process::id());

    assert_eq!(again["mode"], "in-place");
    assert_eq!(again["branch"], Value::Null);
    assert_eq!(folder(&again), folder(&first));
    let lock = repo.read_lock("one");
    assert_eq!(lock["pid"], std::process::id());
    assert!(now() - lock["created_at_unix"].as_u64().unwrap() < 3600);

    let second = repo.acquire("two");
    repo.json(&["release", "--task", "one", "--force"]);
    fs::remove_file(repo.dir.join("edited.txt")).unwrap();
    let again = repo.acquire("two");
    assert_eq!(again["mode"], "worktree");
    assert_eq!(again["branch"], "agent/two");
    assert_eq!(folder(&again), folder(&second));
}

#[test]
fn a_lock_without_an_owner_cannot_be_claimed_with_a_pid() {
    let repo = TestRepo::new();
    repo.acquire("one");
    let me = std::process::id().to_string();
    let error = repo.error(&["acquire", "--task", "one", "--pid", &me]);
    assert!(error.contains("release --task"), "{error}");
    assert_eq!(repo.read_lock("one")["pid"], Value::Null);
}

#[test]
fn an_owned_lock_needs_its_pid_to_acquire_again() {
    let repo = TestRepo::new();
    repo.acquire_for("one", std::process::id());
    let error = repo.error(&["acquire", "--task", "one"]);
    let owner = format!("pid {}", std::process::id());
    assert!(error.contains(&owner), "{error}");
}

#[test]
fn reacquiring_replaces_a_folder_that_is_gone() {
    let repo = TestRepo::new();
    repo.acquire("one");
    repo.acquire("two");
    fs::remove_dir_all(repo.worktree("two")).unwrap();

    let again = repo.acquire("two");
    assert_eq!(again["mode"], "worktree");
    assert!(repo.worktree("two").join(".git").exists());
}

#[test]
fn reacquiring_never_returns_a_folder_that_is_no_longer_a_worktree() {
    let repo = TestRepo::new();
    repo.acquire("one");
    repo.acquire("two");
    let path = repo.worktree("two");
    repo.git(&["worktree", "remove", path.to_str().unwrap()]);
    fs::create_dir(&path).unwrap();

    let error = repo.error(&["acquire", "--task", "two"]);
    assert!(
        error.contains("not a worktree of this repository"),
        "{error}"
    );
}

#[test]
fn force_worktree_moves_an_in_place_task_to_a_worktree() {
    let repo = TestRepo::new();
    repo.acquire("one");
    for _ in 0..2 {
        let forced = repo.json(&["acquire", "--task", "one", "--force-worktree"]);
        assert_eq!(forced["mode"], "worktree");
        assert_eq!(
            folder(&forced),
            repo.worktree("one").canonicalize().unwrap()
        );
    }
}

#[test]
fn a_leftover_folder_is_reused_only_if_it_is_this_tasks_worktree() {
    let repo = TestRepo::new();
    let force = |task| ["acquire", "--task", task, "--force-worktree"];
    let path = |task| repo.worktree(task).to_str().unwrap().to_string();

    repo.git(&["worktree", "add", "-q", "-b", "agent/mine", &path("mine")]);
    assert_eq!(
        folder(&repo.json(&force("mine"))),
        repo.worktree("mine").canonicalize().unwrap()
    );

    fs::create_dir(repo.worktree("plain")).unwrap();
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "agent/frozen",
        &path("frozen"),
    ]);
    repo.git(&["worktree", "lock", &path("frozen")]);
    for (task, reason) in [
        ("plain", "not a worktree of this repository"),
        ("frozen", "locked in git"),
    ] {
        let error = repo.error(&force(task));
        assert!(error.contains(reason), "{task}: {error}");
        assert!(!repo.lock_file(task).exists());
    }
}

#[test]
fn a_deleted_worktree_can_be_recreated_on_its_branch() {
    let repo = TestRepo::new();
    let args = ["acquire", "--task", "one", "--force-worktree"];
    repo.json(&args);
    repo.json(&["release", "--task", "one"]);
    fs::remove_dir_all(repo.worktree("one")).unwrap();

    assert_eq!(repo.json(&args)["branch"], "agent/one");
    assert!(repo.worktree("one").join(".git").exists());
}

#[test]
fn the_real_git_error_is_shown() {
    let repo = TestRepo::new();
    // Git cannot create agent/one while a branch named "agent" exists.
    repo.git(&["branch", "agent"]);
    let error = repo.error(&["acquire", "--task", "one", "--force-worktree"]);
    assert!(error.contains("refs/heads/agent"), "{error}");
}

#[test]
fn an_unreadable_lock_is_an_error_naming_the_file() {
    let repo = TestRepo::new();
    fs::create_dir_all(repo.lock_dir()).unwrap();
    fs::write(repo.lock_file("broken"), "{\"task\": \"bro").unwrap();

    for args in [
        &["acquire", "--task", "one"][..],
        &["status"],
        &["cleanup"],
        &["cleanup", "--dry-run"],
        &["prune"],
        &["release", "--task", "broken", "--pid", "1"],
    ] {
        let error = repo.error(args);
        assert!(error.contains("broken.json"), "{args:?}: {error}");
    }
    assert!(!repo.lock_file("one").exists());

    repo.json(&["release", "--task", "broken"]);
    fs::write(repo.lock_file("broken"), "{").unwrap();
    repo.json(&["release", "--task", "broken", "--pid", "1", "--force"]);
    assert!(!repo.lock_file("broken").exists());
    repo.acquire("one");
}

#[test]
fn locks_that_cannot_be_read_from_disk_are_an_error() {
    let repo = TestRepo::new();
    fs::create_dir_all(repo.lock_file("folder")).unwrap();
    let error = repo.error(&["acquire", "--task", "one"]);
    assert!(error.contains("folder.json"), "{error}");

    fs::remove_dir_all(repo.lock_dir()).unwrap();
    fs::write(repo.lock_dir(), "not a folder").unwrap();
    let error = repo.error(&["cleanup", "--dry-run"]);
    assert!(error.contains("agent-locks"), "{error}");
}

#[test]
fn lock_files_are_replaced_whole() {
    let repo = TestRepo::new();
    repo.acquire("one");
    // A hard link keeps showing the old file only if the new one was renamed over it.
    let old = repo.lock_dir().join("old-copy");
    fs::hard_link(repo.lock_file("one"), &old).unwrap();
    // Written in place, so the link shows it too.
    repo.age_lock("one", 1);
    let before = fs::read(&old).unwrap();
    repo.acquire("one");

    assert_eq!(fs::read(&old).unwrap(), before);
    assert_ne!(fs::read(repo.lock_file("one")).unwrap(), before);
    let mut names: Vec<_> = listing(&repo.lock_dir())
        .into_iter()
        .map(|(p, _)| p.file_name().unwrap().to_str().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(names, ["guard.lock", "old-copy", "one.json"]);
}

#[test]
fn release_only_frees_the_owners_lock() {
    let repo = TestRepo::new();
    let (me, other) = (std::process::id().to_string(), dead_pid().to_string());
    let release = ["release", "--task", "one"];
    let with_pid = |pid| [&release[..], &["--pid", pid]].concat();

    repo.acquire("one");
    let error = repo.error(&with_pid(&me));
    assert!(
        error.contains("no pid") && error.contains("--force"),
        "{error}"
    );
    assert_eq!(repo.json(&release)["released"], true);

    repo.acquire_for("one", std::process::id());
    for args in [release.to_vec(), with_pid(&other)] {
        let error = repo.error(&args);
        let owner = format!("pid {me}");
        assert!(
            error.contains(&owner) && error.contains("--force"),
            "{error}"
        );
        assert!(repo.lock_file("one").exists());
    }
    assert_eq!(repo.json(&with_pid(&me))["released"], true);
    assert!(!repo.lock_file("one").exists());
    assert_eq!(repo.json(&with_pid(&me))["released"], false);
}

#[test]
fn release_frees_the_lock_of_a_dead_owner() {
    let repo = TestRepo::new();
    repo.acquire_for("one", dead_pid());
    assert_eq!(repo.json(&["release", "--task", "one"])["released"], true);
}

#[test]
fn release_refuses_another_tasks_name_but_accepts_the_slug() {
    let repo = TestRepo::new();
    repo.acquire("fix/auth");
    let error = repo.error(&["release", "--task", "fix auth"]);
    assert!(
        error.contains("'fix/auth'") && error.contains("--force"),
        "{error}"
    );
    assert!(repo.lock_file("fix-auth").exists());

    assert_eq!(
        repo.json(&["release", "--task", "fix-auth"])["released"],
        true
    );
}

#[test]
fn release_force_frees_any_lock() {
    let repo = TestRepo::new();
    repo.acquire_for("fix/auth", std::process::id());
    let args = ["release", "--task", "fix auth", "--force"];
    assert_eq!(repo.json(&args)["released"], true);
    assert!(!repo.lock_file("fix-auth").exists());
    assert_eq!(repo.json(&args)["released"], false);
}

#[test]
fn release_accepts_the_name_used_to_acquire() {
    let repo = TestRepo::new();
    repo.acquire("Fix Auth");
    assert_eq!(
        repo.json(&["release", "--task", "Fix Auth"])["released"],
        true
    );
    assert!(!repo.lock_file("fix-auth").exists());
}

#[test]
fn mutating_commands_wait_for_the_guard_and_never_delete_it() {
    for args in [
        &["acquire", "--task", "two"][..],
        &["release", "--task", "one"],
        &["cleanup"],
        &["prune"],
    ] {
        let repo = TestRepo::new();
        repo.acquire("one");
        let path = repo.lock_dir().join("guard.lock");
        fs::write(&path, "same file").unwrap();
        let guard = fs::File::options().write(true).open(&path).unwrap();
        fs4::FileExt::lock(&guard).unwrap();

        let mut child = Command::new(smart_worktree())
            .args(args)
            .current_dir(&repo.dir)
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("AGENT_RUNS_DIR")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(700));
        let waited = child.try_wait().unwrap().is_none();
        drop(guard);
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "{args:?} never finished");
            thread::sleep(Duration::from_millis(5));
        };

        assert!(waited, "{args:?} did not wait for the guard");
        assert!(status.success(), "{args:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "same file", "{args:?}");
    }
}

#[test]
fn stale_hours_sets_the_age_limit_and_zero_disables_it() {
    let repo = TestRepo::new();
    repo.acquire("one");
    repo.age_lock("one", 1000);
    let stale =
        |hours| repo.json(&["status", "--stale-hours", hours])["active_locks"][0]["stale"].clone();
    assert_eq!(stale("0"), false);
    assert_eq!(stale("1001"), false);
    assert_eq!(stale("999"), true);

    let second = repo.json(&["acquire", "--task", "two", "--stale-hours", "0"]);
    assert_eq!(second["mode"], "worktree");
    let third = repo.json(&["acquire", "--task", "three", "--stale-hours", "999"]);
    assert_eq!(third["reaped_stale_locks"], json!(["one"]));
}

#[test]
fn prune_and_cleanup_reap_stale_locks() {
    for command in ["prune", "cleanup"] {
        let repo = TestRepo::new();
        repo.acquire("old");
        repo.acquire("new");
        repo.age_lock("old", 25);
        assert_eq!(repo.json(&[command])["reaped_stale_locks"], json!(["old"]));
        assert!(!repo.lock_file("old").exists());
        assert!(repo.lock_file("new").exists());
    }
}

#[test]
fn a_dirty_repo_gets_a_worktree() {
    let repo = TestRepo::new();
    fs::write(repo.dir.join("notes.txt"), "unsaved").unwrap();
    assert_eq!(repo.acquire("one")["mode"], "worktree");
}

#[test]
fn a_submodule_keeps_its_worktrees_in_its_own_folder() {
    let (outer, library) = (TestRepo::new(), TestRepo::new());
    outer.git(&[
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "--quiet",
        "add",
        library.dir.to_str().unwrap(),
        "lib",
    ]);
    let lib = outer.dir.join("lib");
    for _ in 0..2 {
        let first = outer.json_in(&lib, &["acquire", "--task", "one"]);
        assert_eq!(first["mode"], "in-place");
        assert_eq!(folder(&first), lib.canonicalize().unwrap());
        fs::write(lib.join("edited.txt"), "work").unwrap();
    }
    let second = outer.json_in(&lib, &["acquire", "--task", "two"]);
    let expected = lib.join(".worktrees").join("two");
    assert_eq!(folder(&second), expected.canonicalize().unwrap());

    let first = outer.json_in(&expected, &["acquire", "--task", "one"]);
    assert_eq!(folder(&first), lib.canonicalize().unwrap());
}

/// Adds a worktree the way git or an older version would, without a lock.
fn add_worktree(repo: &TestRepo, branch: &str, path: &Path) {
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        branch,
        path.to_str().unwrap(),
    ]);
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn acquire_keeps_git_records_of_worktrees_that_are_temporarily_missing() {
    let repo = TestRepo::new();
    let (path, away) = (repo.worktree("away"), repo.dir.join(".git").join("moved"));
    add_worktree(&repo, "agent/away", &path);
    fs::write(path.join("staged.txt"), "work").unwrap();
    git_out(&path, &["add", "staged.txt"]);
    fs::rename(&path, &away).unwrap();

    repo.json(&["acquire", "--task", "new", "--force-worktree"]);

    fs::rename(&away, &path).unwrap();
    assert_eq!(git_out(&path, &["status", "--porcelain"]), "A  staged.txt");
}

#[test]
fn a_task_gets_its_folder_back_after_its_agent_switched_branches() {
    let repo = TestRepo::new();
    let args = ["acquire", "--task", "two", "--force-worktree"];
    let first = repo.json(&args);
    for (switch, branch) in [
        (&["switch", "-q", "-c", "feat/x"][..], json!("feat/x")),
        (&["switch", "-q", "--detach"], Value::Null),
    ] {
        git_out(&repo.worktree("two"), switch);
        repo.json(&["release", "--task", "two"]);
        let again = repo.json(&args);
        assert_eq!(folder(&again), folder(&first));
        assert_eq!(again["branch"], branch);
    }
}

#[test]
fn a_missing_folder_is_recreated_on_the_branch_it_had() {
    let repo = TestRepo::new();
    let args = ["acquire", "--task", "two", "--force-worktree"];
    repo.json(&args);
    git_out(&repo.worktree("two"), &["switch", "-q", "-c", "feat/x"]);
    repo.json(&["release", "--task", "two"]);
    fs::remove_dir_all(repo.worktree("two")).unwrap();

    assert_eq!(repo.json(&args)["branch"], "feat/x");
    let head = git_out(&repo.worktree("two"), &["branch", "--show-current"]);
    assert_eq!(head, "feat/x");
}

#[test]
fn a_repo_with_a_separate_git_folder_keeps_worktrees_in_the_checkout() {
    let repo = TestRepo::new();
    let data = repo.dir.with_extension("data");
    repo.git(&["init", "-q", "--separate-git-dir", data.to_str().unwrap()]);

    for _ in 0..2 {
        let first = repo.acquire("one");
        assert_eq!(first["mode"], "in-place");
        assert_eq!(folder(&first), repo.dir.canonicalize().unwrap());
        fs::write(repo.dir.join("edited.txt"), "work").unwrap();
    }
    let second = repo.acquire("two");
    let two = repo.worktree("two").canonicalize().unwrap();
    // From a linked worktree git cannot say where the checkout is.
    let third = repo.json_in(&two, &["acquire", "--task", "three"]);
    let in_data = folder(&third).starts_with(data.canonicalize().unwrap());
    fs::remove_dir_all(&data).unwrap();

    assert_eq!(folder(&second), two);
    assert!(!in_data, "{third:#}");
}

#[test]
fn a_bare_repo_keeps_worktrees_in_its_own_folder() {
    let repo = TestRepo::new();
    let bare = repo.dir.join("bare.git");
    repo.git(&["clone", "-q", "--bare", ".", "bare.git"]);
    let linked = repo.dir.join("linked");
    git_out(
        &bare,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            linked.to_str().unwrap(),
        ],
    );

    let result = repo.json_in(&linked, &["acquire", "--task", "one", "--force-worktree"]);
    let expected = bare.join(".worktrees").join("one").canonicalize().unwrap();
    assert_eq!(folder(&result), expected);
}

#[test]
fn a_nested_worktree_from_an_older_version_is_reused_unless_held() {
    let repo = TestRepo::new();
    let outer = repo.worktree("outer");
    let nested = outer.join(".worktrees").join("two");
    add_worktree(&repo, "agent/outer", &outer);
    add_worktree(&repo, "agent/two", &nested);

    let args = ["acquire", "--task", "two", "--force-worktree"];
    let result = repo.json(&args);
    assert_eq!(folder(&result), nested.canonicalize().unwrap());
    assert_eq!(result["branch"], "agent/two");
    repo.json(&["release", "--task", "two"]);

    repo.json_in(&nested, &["acquire", "--task", "holder"]);
    let error = repo.error(&args);
    assert!(error.contains("already in use by task 'holder'"), "{error}");
}

#[test]
fn the_main_checkout_is_never_reused_as_a_tasks_worktree() {
    let repo = TestRepo::new();
    repo.git(&["switch", "-q", "-c", "agent/one"]);
    let error = repo.error(&["acquire", "--task", "one", "--force-worktree"]);
    assert!(error.contains("agent/one"), "{error}");
}

#[test]
fn an_interrupted_worktree_says_how_to_recover() {
    let repo = TestRepo::new();
    let path = repo.worktree("one");
    add_worktree(&repo, "agent/one", &path);
    let target = path.to_str().unwrap();
    repo.git(&["worktree", "lock", "--reason", "initializing", target]);
    let args = ["acquire", "--task", "one", "--force-worktree"];

    let error = repo.error(&args);
    assert!(error.contains("git worktree remove -f -f "), "{error}");
    repo.git(&["worktree", "remove", "-f", "-f", target]);
    repo.json(&args);
}

#[test]
fn cleanup_all_keeps_unmerged_branches() {
    let repo = TestRepo::new();
    let path = repo.worktree("one");
    add_worktree(&repo, "agent/one", &path);
    let identity = ["-c", "user.name=T", "-c", "user.email=t@example.com"];
    let commit = [
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "work",
    ];
    git_out(&path, &[&identity[..], &commit].concat());
    let work = git_out(&path, &["rev-parse", "HEAD"]);

    for (args, removal) in [
        (&["cleanup", "--all", "--dry-run"][..], "would-remove: "),
        (&["cleanup", "--all"], "removed: "),
    ] {
        let action = action(&repo.json(args), &path);
        assert!(action.starts_with(removal), "{action}");
        assert!(action.contains("branch 'agent/one' kept"), "{action}");
    }
    assert!(!path.exists());
    assert_eq!(git_out(&repo.dir, &["rev-parse", "agent/one"]), work);
}

/// Commits in `dir` and returns the new commit.
fn commit(dir: &Path) -> String {
    // Git gives equal commits made in the same second the same id, so number them.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let args = format!(
        "-c user.name=T -c user.email=t@example.com -c commit.gpgsign=false \
         commit -q --allow-empty -m work-{}",
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    git_out(dir, &args.split_whitespace().collect::<Vec<_>>());
    git_out(dir, &["rev-parse", "HEAD"])
}

fn add_detached_worktree(repo: &TestRepo, path: &Path) {
    repo.git(&["worktree", "add", "-q", "--detach", path.to_str().unwrap()]);
}

fn git_records(repo: &TestRepo) -> String {
    git_out(&repo.dir, &["worktree", "list", "--porcelain"])
}

#[test]
fn staged_work_survives_while_its_folder_is_missing() {
    for args in [&["cleanup"][..], &["cleanup", "--all"], &["prune"]] {
        let repo = TestRepo::new();
        let (path, away) = (repo.worktree("away"), repo.dir.join(".git").join("moved"));
        add_worktree(&repo, "agent/away", &path);
        fs::write(path.join("staged.txt"), "work").unwrap();
        git_out(&path, &["add", "staged.txt"]);
        fs::rename(&path, &away).unwrap();

        let result = repo.json(args);

        fs::rename(&away, &path).unwrap();
        let status = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&path)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&status.stdout).trim_end(),
            "A  staged.txt",
            "{args:?}: {}",
            stderr(&status)
        );
        let expected = match args[0] {
            "prune" => "kept: it has staged changes",
            _ => "skipped: folder is missing",
        };
        let action = action(&result, &path);
        assert!(action.starts_with(expected), "{args:?}: {action}");
    }
}

#[test]
fn prune_clears_records_that_hold_no_work() {
    let repo = TestRepo::new();
    let names = ["branch", "detached", "tagged", "pushed"];
    add_worktree(&repo, "agent/branch", &repo.worktree("branch"));
    commit(&repo.worktree("branch"));
    for name in &names[1..] {
        add_detached_worktree(&repo, &repo.worktree(name));
    }
    let tagged = commit(&repo.worktree("tagged"));
    repo.git(&["update-ref", "refs/tags/v1", &tagged]);
    let pushed = commit(&repo.worktree("pushed"));
    repo.git(&["update-ref", "refs/remotes/origin/x", &pushed]);
    add_worktree(&repo, "agent/present", &repo.worktree("present"));
    for name in names {
        fs::remove_dir_all(repo.worktree(name)).unwrap();
    }

    let result = repo.json(&["prune"]);
    for name in names {
        let action = action(&result, &repo.worktree(name));
        assert!(action.starts_with("removed: "), "{name}: {action}");
    }
    assert_eq!(result["items"].as_array().unwrap().len(), names.len());
    assert!(repo.worktree("present").exists());
    let records = git_records(&repo);
    assert_eq!(records.matches("worktree ").count(), 2, "{records}");
    git_out(&repo.dir, &["rev-parse", "--verify", "agent/branch"]);
}

#[test]
fn prune_keeps_records_that_may_still_matter() {
    let repo = TestRepo::new();
    for task in ["active", "frozen", "broken"] {
        repo.json(&["acquire", "--task", task, "--force-worktree"]);
    }
    for task in ["frozen", "broken"] {
        repo.json(&["release", "--task", task]);
    }
    let frozen = repo.worktree("frozen");
    repo.git(&["worktree", "lock", frozen.to_str().unwrap()]);
    let records = repo.dir.join(".git").join("worktrees");
    fs::write(records.join("broken").join("index"), "not an index").unwrap();
    add_detached_worktree(&repo, &repo.worktree("loose"));
    let loose = commit(&repo.worktree("loose"));

    let loose_reason = format!("its commit {loose} is on no branch");
    let mut cases = vec![
        ("active", "locked by active task 'active'"),
        ("frozen", "locked in git"),
        ("broken", "could not check it"),
        ("loose", &loose_reason),
    ];
    let unfinished = [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
    ];
    for marker in unfinished {
        add_worktree(&repo, &format!("agent/{marker}"), &repo.worktree(marker));
        fs::write(records.join(marker).join(marker), "").unwrap();
        cases.push((marker, "unfinished"));
    }
    for (name, _) in &cases {
        fs::remove_dir_all(repo.worktree(name)).unwrap();
    }
    let before = git_records(&repo);
    let result = repo.json(&["prune"]);

    assert_eq!(git_records(&repo), before);
    for (name, reason) in cases {
        let action = action(&result, &repo.worktree(name));
        assert!(action.starts_with("kept: "), "{name}: {action}");
        assert!(action.contains(reason), "{name}: {action}");
        let force = if name == "frozen" { "-f -f " } else { "" };
        let command = format!("git worktree remove {force}\"");
        assert!(action.contains(&command), "{name}: {action}");
    }

    let text = repo.run(&["prune"]);
    let text = String::from_utf8_lossy(&text.stdout).into_owned();
    assert!(text.contains(&loose_reason), "{text}");
    repo.git(&[
        "worktree",
        "remove",
        repo.worktree("loose").to_str().unwrap(),
    ]);
    assert!(!git_records(&repo).contains("loose"));
}

#[test]
fn cleanup_all_keeps_detached_commits_that_nothing_else_has() {
    let repo = TestRepo::new();
    let (loose, on_main) = (repo.worktree("loose"), repo.worktree("on-main"));
    add_detached_worktree(&repo, &loose);
    add_detached_worktree(&repo, &on_main);
    let work = commit(&loose);

    for (args, removal) in [
        (&["cleanup", "--all", "--dry-run"][..], "would-remove: "),
        (&["cleanup", "--all"], "removed: "),
    ] {
        let result = repo.json(args);
        let kept = action(&result, &loose);
        assert!(kept.starts_with("skipped: "), "{kept}");
        assert!(
            kept.contains(&format!("git branch <name> {work}")),
            "{kept}"
        );
        assert!(action(&result, &on_main).starts_with(removal));
    }
    assert!(loose.exists());
    assert!(!on_main.exists());

    repo.git(&["branch", "saved", &work]);
    let result = repo.json(&["cleanup", "--all"]);
    assert!(action(&result, &loose).starts_with("removed: "));
    assert!(!loose.exists());
}

#[test]
fn prune_says_what_it_did() {
    let repo = TestRepo::new();
    let prune = || {
        let out = repo.run(&["prune"]);
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(prune(), "No worktree folders are missing.\n");
    repo.acquire("old");
    repo.age_lock("old", 25);
    assert!(prune().starts_with("Reaped stale locks: old\n"));
}

/// Ways a worktree's `.git` file can stop pointing at the worktree's own record.
const BREAKAGES: [&str; 5] = [
    "missing",
    "other repo",
    "other repo's worktree",
    "sibling",
    "a repo of its own",
];

fn break_worktree(repo: &TestRepo, other: &TestRepo, path: &Path, how: &str) {
    let link = path.join(".git");
    let points_to = |folder: PathBuf| format!("gitdir: {}\n", folder.display());
    fs::remove_file(&link).unwrap();
    match how {
        "missing" => {}
        "other repo" => fs::write(link, points_to(other.dir.join(".git"))).unwrap(),
        "other repo's worktree" => {
            add_worktree(other, "theirs", &other.worktree("theirs"));
            fs::copy(other.worktree("theirs").join(".git"), link).unwrap();
        }
        "sibling" => {
            add_worktree(repo, "sibling", &repo.worktree("sibling"));
            fs::copy(repo.worktree("sibling").join(".git"), link).unwrap();
        }
        _ => {
            git_out(path, &["init", "-q"]);
        }
    }
}

#[test]
fn a_folder_that_stopped_being_the_tasks_worktree_is_refused() {
    let args = ["acquire", "--task", "two", "--force-worktree"];
    for held in [false, true] {
        for how in BREAKAGES {
            let (repo, other) = (TestRepo::new(), TestRepo::new());
            let first = repo.json(&args);
            let path = repo.worktree("two");
            fs::write(path.join("staged.txt"), "work").unwrap();
            git_out(&path, &["add", "staged.txt"]);
            if !held {
                repo.json(&["release", "--task", "two"]);
            }
            break_worktree(&repo, &other, &path, how);
            let (locks, theirs) = (listing(&repo.lock_dir()), git_records(&other));

            let error = repo.error(&args);

            let case = format!("held: {held}, {how}: {error}");
            // On Windows git writes paths with forward slashes.
            let slashes = |text: &str| text.replace('\\', "/");
            let named = slashes(first["path"].as_str().unwrap());
            assert!(slashes(&error).contains(&named), "{case}");
            assert!(error.contains("no longer recognises it"), "{case}");
            let root = git_out(&repo.dir, &["rev-parse", "--show-toplevel"]);
            let repair = format!("git -C \"{root}\" worktree repair");
            assert!(error.contains(&repair), "{case}");
            let own_repo = how == "a repo of its own";
            assert_eq!(error.contains("move its .git folder"), own_repo, "{case}");
            assert_eq!(listing(&repo.lock_dir()), locks, "{case}");

            // The advice works and keeps the staged work.
            if own_repo {
                fs::rename(path.join(".git"), repo.dir.join(".git").join("aside")).unwrap();
            }
            repo.git(&["worktree", "repair"]);
            assert_eq!(folder(&repo.json(&args)), folder(&first), "{case}");
            let status = git_out(&path, &["status", "--porcelain"]);
            assert_eq!(status, "A  staged.txt", "{case}");
            assert_eq!(git_records(&other), theirs, "{case}");
        }
    }
}

#[test]
fn a_broken_folder_held_in_place_is_refused() {
    let repo = TestRepo::new();
    let path = repo.worktree("linked");
    add_worktree(&repo, "side", &path);
    let args = ["acquire", "--task", "one"];
    let first = repo.json_in(&path, &args);
    assert_eq!(first["mode"], "in-place");
    fs::remove_file(path.join(".git")).unwrap();

    let error = repo.error(&args);
    assert!(error.contains("no longer recognises it"), "{error}");
    repo.git(&["worktree", "repair"]);
    assert_eq!(folder(&repo.json(&args)), folder(&first));
}

#[test]
fn a_held_folder_that_git_has_no_record_of_is_refused() {
    let repo = TestRepo::new();
    repo.json(&["acquire", "--task", "two", "--force-worktree"]);
    let path = repo.worktree("two");
    fs::write(path.join("notes.txt"), "work").unwrap();
    fs::remove_dir_all(repo.dir.join(".git").join("worktrees")).unwrap();
    let args = ["acquire", "--task", "two", "--force-worktree"];

    for args in [&args[..3], &args] {
        let error = repo.error(args);
        assert!(error.contains("no longer recognises it"), "{error}");
        assert!(error.contains("move it elsewhere"), "{error}");
        assert!(!error.contains("worktree repair"), "{error}");
    }
    let aside = repo.dir.join(".git").join("aside");
    fs::rename(&path, &aside).unwrap();
    let again = repo.json(&args);
    assert_eq!(folder(&again), path.canonicalize().unwrap());
    assert!(aside.join("notes.txt").exists());
}

#[test]
fn a_task_keeps_a_checkout_that_git_cannot_list() {
    let repo = TestRepo::new();
    let data = repo.dir.with_extension("data");
    repo.git(&["init", "-q", "--separate-git-dir", data.to_str().unwrap()]);
    assert_eq!(repo.acquire("one")["mode"], "in-place");
    let linked = repo.worktree("linked");
    add_worktree(&repo, "side", &linked);

    let out = repo.run_in(&linked, &["acquire", "--task", "one", "--json"]);
    fs::remove_dir_all(&data).unwrap();

    assert!(out.status.success(), "{}", stderr(&out));
    let again: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(folder(&again), repo.dir.canonicalize().unwrap());
}

/// Makes git ignore these patterns in every worktree of the repository.
fn ignore(repo: &TestRepo, patterns: &str) {
    let info = repo.dir.join(".git").join("info");
    fs::create_dir_all(&info).unwrap();
    fs::write(info.join("exclude"), patterns).unwrap();
}

fn write(path: PathBuf, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

#[test]
fn cleanup_keeps_worktrees_with_ignored_files() {
    let repo = TestRepo::new();
    ignore(&repo, ".env\n/notes/\n*.log\n");
    let (one, many) = (repo.worktree("one"), repo.worktree("many"));
    add_worktree(&repo, "agent/one", &one);
    add_worktree(&repo, "agent/many", &many);
    write(one.join(".env"), "KEY=1");
    for file in [".env", "a.log", "b.log", "notes/plan.md", "src/c.log"] {
        write(many.join(file), "work");
    }

    for args in [
        &["cleanup", "--dry-run"][..],
        &["cleanup"],
        &["cleanup", "--all"],
    ] {
        let result = repo.json(args);
        let action_one = action(&result, &one);
        assert!(
            action_one
                .starts_with("skipped: removing it would delete files that git ignores: .env;"),
            "{action_one}"
        );
        assert!(
            action_one.contains("run: git worktree remove \""),
            "{action_one}"
        );
        let action_many = action(&result, &many);
        assert!(
            action_many.contains(": .env, a.log, b.log and 2 more;"),
            "{action_many}"
        );
    }
    assert_eq!(fs::read_to_string(one.join(".env")).unwrap(), "KEY=1");
    assert!(many.join("notes").join("plan.md").exists());
}

const CACHE_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# made by a tool\n";

#[test]
fn cleanup_removes_worktrees_whose_ignored_files_can_be_made_again() {
    let repo = TestRepo::new();
    ignore(&repo, "target/\nnode_modules/\n__pycache__/\n");
    let path = repo.worktree("built");
    add_worktree(&repo, "agent/built", &path);
    write(path.join("target").join("CACHEDIR.TAG"), CACHE_TAG);
    write(path.join("target").join("debug").join("app"), "binary");
    write(path.join("web/node_modules/left-pad/index.js"), "code");
    write(path.join("lib/__pycache__/a.pyc"), "bytes");

    let result = action(&repo.json(&["cleanup"]), &path);
    assert!(result.starts_with("removed: "), "{result}");
    assert!(!path.exists());
}

#[test]
fn cleanup_knows_caches_from_the_files_inside_them() {
    let repo = TestRepo::new();
    ignore(&repo, "*.pyc\nnode_modules/*\nempty/\n");
    let path = repo.worktree("built");
    add_worktree(&repo, "agent/built", &path);
    // Git lists the files one by one here, because no pattern names their folder.
    write(path.join("src/__pycache__/a.pyc"), "bytes");
    write(path.join("node_modules/left-pad/index.js"), "code");
    write(path.join(".pytest_cache/.gitignore"), "*");
    write(path.join(".pytest_cache/CACHEDIR.TAG"), CACHE_TAG);
    write(path.join(".pytest_cache/v/cache/lastfailed"), "{}");
    fs::create_dir_all(path.join("empty").join("nested")).unwrap();

    let result = action(&repo.json(&["cleanup"]), &path);
    assert!(result.starts_with("removed: "), "{result}");
    assert!(!path.exists());
}

#[test]
fn a_cache_tag_only_speaks_for_its_own_folder() {
    let repo = TestRepo::new();
    ignore(&repo, "CACHEDIR.TAG\n/out/\n.env\n");
    let path = repo.worktree("one");
    add_worktree(&repo, "agent/one", &path);
    write(path.join("CACHEDIR.TAG"), CACHE_TAG);
    write(path.join("out/cache/CACHEDIR.TAG"), CACHE_TAG);
    write(path.join("out/results.csv"), "data");
    write(path.join(".env"), "KEY=1");

    let result = action(&repo.json(&["cleanup"]), &path);
    assert!(result.contains(": .env, CACHEDIR.TAG, out/;"), "{result}");
    assert!(path.join("out").join("results.csv").exists());
}

#[cfg(unix)]
#[test]
fn a_link_is_not_a_cache_tag() {
    let repo = TestRepo::new();
    ignore(&repo, "/out/\n");
    let path = repo.worktree("one");
    add_worktree(&repo, "agent/one", &path);
    let real = repo.dir.join(".git").join("CACHEDIR.TAG");
    write(real.clone(), CACHE_TAG);
    write(path.join("out/results.csv"), "data");
    std::os::unix::fs::symlink(real, path.join("out/CACHEDIR.TAG")).unwrap();

    let result = action(&repo.json(&["cleanup"]), &path);
    assert!(result.contains("files that git ignores: out/;"), "{result}");
}

#[test]
fn cleanup_keeps_ignored_files_that_only_look_like_build_output() {
    let repo = TestRepo::new();
    ignore(&repo, "target\nnode_modules\n");
    for (task, file, content) in [
        ("untagged", "target/results.csv", "data"),
        ("wrong-tag", "target/CACHEDIR.TAG", "my own notes"),
        ("plain-file", "node_modules", "not a folder"),
    ] {
        let path = repo.worktree(task);
        add_worktree(&repo, &format!("agent/{task}"), &path);
        write(path.join(file), content);

        let result = action(&repo.json(&["cleanup"]), &path);
        assert!(
            result.contains("files that git ignores"),
            "{task}: {result}"
        );
        assert!(path.join(file).exists(), "{task}");
    }
}

#[test]
fn cleanup_sees_untracked_files_that_git_is_told_to_hide() {
    let repo = TestRepo::new();
    repo.git(&["config", "status.showUntrackedFiles", "no"]);
    let path = repo.worktree("one");
    add_worktree(&repo, "agent/one", &path);
    write(path.join("new.txt"), "work");

    for args in [&["cleanup"][..], &["cleanup", "--all"]] {
        let result = action(&repo.json(args), &path);
        assert_eq!(
            result,
            "skipped: worktree has uncommitted changes (use --save to keep them in a commit)"
        );
    }
    assert!(path.join("new.txt").exists());
}

/// The worktree's branch, or nothing if it has none.
fn branch_of(dir: &Path) -> String {
    git_out(dir, &["branch", "--show-current"])
}

fn head_of(dir: &Path) -> String {
    git_out(dir, &["rev-parse", "HEAD"])
}

#[test]
fn detach_gives_a_folder_at_a_commit_without_a_branch() {
    let repo = TestRepo::new();
    let old = head_of(&repo.dir);
    let new = commit(&repo.dir);

    let here = repo.json(&["acquire", "--task", "here", "--detach"]);
    let there = repo.json(&["acquire", "--task", "there", "--detach", "--from", "HEAD~1"]);

    for (result, wanted) in [(&here, &new), (&there, &old)] {
        assert_eq!(result["mode"], "worktree");
        assert_eq!(result["branch"], json!(null));
        assert_eq!(result["commit"], json!(wanted));
        assert_eq!(head_of(&folder(result)), *wanted);
        assert_eq!(branch_of(&folder(result)), "");
    }
    assert_eq!(git_out(&repo.dir, &["branch", "--list", "agent/*"]), "");
}

#[test]
fn a_new_branch_can_have_its_own_name_and_start() {
    let repo = TestRepo::new();
    let old = head_of(&repo.dir);
    commit(&repo.dir);
    repo.git(&["update-ref", "refs/remotes/origin/main", &old]);

    let args = ["acquire", "--task", "one", "--branch", "fix/one", "--from"];
    let one = repo.json(&[&args[..], &["origin/main"]].concat());
    let two = repo.json(&["acquire", "--task", "two", "--from", "origin/main"]);

    for (result, branch) in [(&one, "fix/one"), (&two, "agent/two")] {
        assert_eq!(result["branch"], branch);
        assert_eq!(branch_of(&folder(result)), branch);
        assert_eq!(head_of(&folder(result)), old);
        // Following origin/main would make a plain `git push` aim at it.
        let upstream = format!("branch.{branch}.merge");
        let config = git_out(&repo.dir, &["config", "--list"]);
        assert!(!config.contains(&upstream), "{config}");
    }
}

#[test]
fn a_start_that_cannot_work_changes_nothing() {
    let repo = TestRepo::new();
    let error = repo.error(&["acquire", "--task", "one", "--from", "nope"]);
    assert!(error.contains("no commit 'nope'"), "{error}");
    let error = repo.error(&["acquire", "--task", "one", "--branch", "a..b"]);
    assert!(error.contains("a..b"), "{error}");
    repo.error(&["acquire", "--task", "one", "--branch", "x", "--detach"]);

    assert!(!repo.lock_file("one").exists());
    assert!(!repo.worktree("one").exists());
}

#[test]
fn a_task_never_gets_a_folder_at_another_start_than_it_asked_for() {
    let repo = TestRepo::new();
    let old = head_of(&repo.dir);
    let new = commit(&repo.dir);
    let detach = |from| ["acquire", "--task", "look", "--detach", "--from", from];
    let first = repo.json(&detach(&old));

    // The same while the task holds the folder, and after it let go.
    for _ in 0..2 {
        assert_eq!(folder(&repo.json(&detach(&old))), folder(&first));
        assert_eq!(folder(&repo.acquire("look")), folder(&first));
        let error = repo.error(&detach(&new));
        assert!(error.contains("is at commit"), "{error}");
        let error = repo.error(&["acquire", "--task", "look", "--branch", "fix/look"]);
        assert!(error.contains("is not on branch 'fix/look'"), "{error}");
        assert_eq!(head_of(&folder(&first)), old);
        repo.json(&["release", "--task", "look"]);
        let error = repo.error(&detach(&new));
        assert!(error.contains("is at commit"), "{error}");
    }
}

#[test]
fn a_branch_keeps_its_start_when_its_task_comes_back() {
    let repo = TestRepo::new();
    let base = head_of(&repo.dir);
    let args = ["acquire", "--task", "one", "--from", &base];
    let path = folder(&repo.json(&args));
    let work = commit(&path);
    let newer = commit(&repo.dir);

    // Still built on the commit it asked for, so this is the task's own folder.
    assert_eq!(repo.json(&args)["commit"], json!(work));
    let error = repo.error(&["acquire", "--task", "one", "--from", &newer]);
    assert!(error.contains("does not contain commit"), "{error}");
    let error = repo.error(&["acquire", "--task", "one", "--detach"]);
    assert!(error.contains("is on branch 'agent/one'"), "{error}");

    // The same if its folder is gone but git still has the record.
    fs::remove_dir_all(&path).unwrap();
    let error = repo.error(&["acquire", "--task", "one", "--from", &newer]);
    assert!(error.contains("does not contain commit"), "{error}");
    assert_eq!(repo.json(&args)["commit"], json!(work));
}

#[test]
fn a_branch_open_in_another_folder_is_not_handed_out() {
    let repo = TestRepo::new();
    let other = repo.dir.join("elsewhere");
    add_worktree(&repo, "fix/shared", &other);

    let error = repo.error(&["acquire", "--task", "one", "--branch", "fix/shared"]);
    assert!(error.contains("fix/shared"), "{error}");
    assert!(!repo.lock_file("one").exists());
}

#[test]
fn a_missing_folder_without_a_branch_is_replaced_only_if_its_commit_is_safe() {
    let repo = TestRepo::new();
    let base = head_of(&repo.dir);
    let args = ["acquire", "--task", "look", "--detach", "--from", &base];
    let path = folder(&repo.json(&args));
    fs::remove_dir_all(&path).unwrap();
    assert_eq!(head_of(&folder(&repo.json(&args))), base);

    let unsaved = commit(&path);
    fs::remove_dir_all(&path).unwrap();
    let error = repo.error(&args);
    assert!(
        error.contains(&format!("git branch <name> {unsaved}")),
        "{error}"
    );
}

#[test]
fn worktrees_do_not_make_the_main_checkout_dirty() {
    let repo = TestRepo::new();
    for task in ["one", "two"] {
        repo.json(&["acquire", "--task", task, "--force-worktree"]);
        repo.json(&["release", "--task", task]);
    }
    assert_eq!(git_out(&repo.dir, &["status", "--porcelain"]), "");
    assert_eq!(repo.acquire("three")["mode"], "in-place");

    let exclude = repo.dir.join(".git").join("info").join("exclude");
    let text = fs::read_to_string(exclude).unwrap();
    assert_eq!(text.matches(".worktrees").count(), 1, "{text}");
}

#[test]
fn a_worktree_folder_that_is_already_ignored_is_not_excluded_again() {
    let repo = TestRepo::new();
    ignore(&repo, "# mine\n/.worktrees/");
    repo.json(&["acquire", "--task", "one", "--force-worktree"]);
    let exclude = repo.dir.join(".git").join("info").join("exclude");
    assert_eq!(fs::read_to_string(exclude).unwrap(), "# mine\n/.worktrees/");
}

#[test]
fn a_missing_folder_with_staged_work_is_not_replaced() {
    let repo = TestRepo::new();
    let path = folder(&repo.json(&["acquire", "--task", "one", "--branch", "topic"]));
    write(path.join("draft"), "staged");
    git_out(&repo.worktree("one"), &["add", "draft"]);
    let moved = repo.dir.join("moved");
    fs::rename(&path, &moved).unwrap();

    let error = repo.error(&["acquire", "--task", "one", "--branch", "topic"]);
    assert!(
        error.contains("is missing, and it has staged changes"),
        "{error}"
    );
    fs::rename(&moved, &path).unwrap();
    assert_eq!(
        git_out(&repo.worktree("one"), &["show", ":draft"]),
        "staged"
    );
}

#[test]
fn a_missing_folder_is_not_recreated_on_a_branch_now_open_elsewhere() {
    let repo = TestRepo::new();
    let args = ["acquire", "--task", "one", "--branch", "topic"];
    let path = folder(&repo.json(&args));
    fs::remove_dir_all(&path).unwrap();
    let elsewhere = repo.dir.join("elsewhere");
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-f",
        elsewhere.to_str().unwrap(),
        "topic",
    ]);

    let error = repo.error(&args);
    assert!(error.contains("topic"), "{error}");
    assert!(!path.exists());
}

#[test]
fn asking_for_a_start_without_detach_never_gives_a_folder_without_a_branch() {
    let repo = TestRepo::new();
    let base = head_of(&repo.dir);
    repo.json(&["acquire", "--task", "one", "--detach", "--from", &base]);
    let error = repo.error(&["acquire", "--task", "one", "--from", &base]);
    assert!(error.contains("has no branch"), "{error}");
}

#[test]
fn an_existing_branch_is_taken_over_only_at_the_start_that_was_asked_for() {
    let repo = TestRepo::new();
    let old = head_of(&repo.dir);
    let new = commit(&repo.dir);
    repo.git(&["branch", "existing"]);
    let on_branch = ["acquire", "--task", "one", "--branch", "existing"];

    let error = repo.error(&[&on_branch[..], &["--from", &old]].concat());
    assert!(
        error.contains(&format!("is at commit {new}, not {old}")),
        "{error}"
    );
    assert!(
        error.contains("leave out --from to continue on it"),
        "{error}"
    );
    let result = repo.json(&[&on_branch[..], &["--from", &new]].concat());
    assert_eq!(result["commit"], json!(new));
    // Asking for the same again gives the same folder.
    assert_eq!(folder(&repo.json(&on_branch)), folder(&result));
}

#[test]
fn detach_alone_means_the_current_commit() {
    let repo = TestRepo::new();
    let args = ["acquire", "--task", "look", "--detach"];
    let first = repo.json(&args);
    assert_eq!(folder(&repo.json(&args)), folder(&first));
    commit(&repo.dir);
    let error = repo.error(&args);
    assert!(error.contains("is at commit"), "{error}");
}

#[test]
fn excluding_a_worktree_keeps_the_rules_that_were_there() {
    let repo = TestRepo::new();
    let info = repo.dir.join(".git").join("info");
    fs::create_dir_all(&info).unwrap();
    // Not UTF-8, and without a line break at the end.
    fs::write(info.join("exclude"), b"# caf\xe9\n/mine").unwrap();
    write(repo.dir.join("mine"), "ignored");

    repo.json(&["acquire", "--task", "one", "--force-worktree"]);
    let text = fs::read(info.join("exclude")).unwrap();
    assert_eq!(text, b"# caf\xe9\n/mine\n/.worktrees/\n");
    assert_eq!(git_out(&repo.dir, &["status", "--porcelain"]), "");
}

#[test]
fn a_missing_exclude_file_is_created() {
    let repo = TestRepo::new();
    let info = repo.dir.join(".git").join("info");
    fs::remove_dir_all(&info).ok();
    let out = repo.run(&["acquire", "--task", "one", "--force-worktree"]);
    assert!(out.status.success());
    assert_eq!(stderr(&out), "");
    let text = fs::read_to_string(info.join("exclude")).unwrap();
    assert_eq!(text, "/.worktrees/\n");
}

#[test]
fn a_worktree_in_a_folder_of_the_users_hides_only_itself() {
    let repo = TestRepo::new();
    write(repo.dir.join("src").join("new.rs"), "work");
    // A rule for some other name in the folder says nothing about the worktree.
    ignore(&repo, "/other/x\n");
    for (task, dir) in [
        ("one", "src"),
        ("two", "other"),
        ("three", "."),
        ("four", "wt[1]"),
    ] {
        let args = ["acquire", "--task", task, "--detach", "--worktree-dir", dir];
        assert!(folder(&repo.json(&args)).exists());
    }
    let status = ["status", "--porcelain", "--untracked-files=all"];
    assert_eq!(git_out(&repo.dir, &status), "?? src/new.rs");
}

#[test]
fn a_worktree_outside_the_checkout_needs_no_rule() {
    let repo = TestRepo::new();
    let outside = TestRepo::new();
    let dir = outside.dir.join("worktrees");
    let args = ["acquire", "--task", "one", "--detach", "--worktree-dir"];
    let out = repo.run(&[&args[..], &[dir.to_str().unwrap()]].concat());
    assert!(out.status.success());
    assert_eq!(stderr(&out), "");
    let exclude = repo.dir.join(".git").join("info").join("exclude");
    let text = fs::read_to_string(exclude).unwrap_or_default();
    assert!(!text.contains("worktrees"), "{text}");
}

#[test]
fn a_released_task_gets_its_folder_back_even_if_the_main_checkout_is_clean() {
    let repo = TestRepo::new();
    let first = repo.json(&["acquire", "--task", "one", "--force-worktree"]);
    write(folder(&first).join("draft"), "work");
    repo.json(&["release", "--task", "one"]);

    let again = repo.acquire("one");
    assert_eq!(again["reason"], "this task already has a worktree");
    assert_eq!(folder(&again), folder(&first));
    // Once the folder is gone, there is nothing to come back to.
    repo.json(&["release", "--task", "one"]);
    fs::remove_dir_all(folder(&first)).unwrap();
    assert_eq!(repo.acquire("one")["mode"], "in-place");
}

#[test]
fn a_task_never_gets_the_folder_of_another_by_the_name_of_its_branch() {
    let repo = TestRepo::new();
    let first = repo.json(&["acquire", "--task", "first", "--branch", "agent/second"]);
    write(folder(&first).join("draft"), "work");
    repo.json(&["release", "--task", "first"]);

    let error = repo.error(&["acquire", "--task", "second", "--force-worktree"]);
    assert!(error.contains("agent/second"), "{error}");
    assert_eq!(repo.acquire("second")["mode"], "in-place");
}
