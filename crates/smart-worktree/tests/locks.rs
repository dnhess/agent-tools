//! Runs the real binary against throwaway git repositories.

use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

struct TestRepo {
    dir: PathBuf,
}

impl TestRepo {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "smart-worktree-test-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let repo = TestRepo { dir };
        repo.git(&["init", "--quiet"]);
        repo.git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "initial",
        ]);
        repo
    }

    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_smart-worktree"))
            .args(args)
            .current_dir(&self.dir)
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(&[args, &["--json"]].concat());
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn acquire(&self, task: &str) -> Value {
        self.json(&["acquire", "--task", task])
    }

    fn acquire_for(&self, task: &str, pid: u32) -> Value {
        self.json(&["acquire", "--task", task, "--pid", &pid.to_string()])
    }

    fn lock_dir(&self) -> PathBuf {
        self.dir.join(".git").join("agent-locks")
    }

    fn write_lock(&self, task: &str, lock: &Value) {
        fs::create_dir_all(self.lock_dir()).unwrap();
        fs::write(
            self.lock_dir().join(format!("{task}.json")),
            lock.to_string(),
        )
        .unwrap();
    }

    /// Rewrites a lock so it looks like it was taken `hours` ago.
    fn age_lock(&self, task: &str, hours: u64) {
        let path = self.lock_dir().join(format!("{task}.json"));
        let mut lock: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        lock["created_at_unix"] = (now() - hours * 3600).into();
        self.write_lock(task, &lock);
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn folder(result: &Value) -> PathBuf {
    Path::new(result["path"].as_str().unwrap())
        .canonicalize()
        .unwrap()
}

/// The PID of a process that has already exited.
fn dead_pid() -> u32 {
    let mut child = Command::new("git")
        .arg("--version")
        .stdout(std::process::Stdio::null())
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
    assert_eq!(second["reaped_stale_locks"], serde_json::json!([]));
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

    assert_eq!(second["reaped_stale_locks"], serde_json::json!(["one"]));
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
    assert_eq!(second["reaped_stale_locks"], serde_json::json!(["one"]));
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
        serde_json::json!({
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

    assert_eq!(result["reaped_stale_locks"], serde_json::json!(["dead"]));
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

    assert_eq!(result["reaped_stale_locks"], serde_json::json!(["one"]));
    assert_eq!(listing(&repo.lock_dir()), before);
    assert!(repo.dir.join(".worktrees").join("two").exists());
}
