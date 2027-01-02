//! Shared by the integration tests of every crate that works with worktree locks.
#![allow(dead_code)]

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// The `smart-worktree` binary of this workspace. Cargo only builds it for that crate's
/// own tests, so the other crates build it here.
pub fn smart_worktree() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(bin) = option_env!("CARGO_BIN_EXE_smart-worktree") {
            return bin.into();
        }
        let target = Path::new(env!("CARGO_TARGET_TMPDIR")).join("smart-worktree");
        let out = Command::new(env!("CARGO"))
            .args([
                "build",
                "--quiet",
                "--locked",
                "--package",
                "smart-worktree",
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .arg("--target-dir")
            .arg(&target)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        target
            .join("debug")
            .join(format!("smart-worktree{}", std::env::consts::EXE_SUFFIX))
    })
}

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

pub struct TestRepo {
    pub dir: PathBuf,
}

impl TestRepo {
    pub fn new() -> Self {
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

    pub fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.dir, args)
    }

    pub fn run_in(&self, dir: &Path, args: &[&str]) -> Output {
        Command::new(smart_worktree())
            .args(args)
            .current_dir(dir)
            // The tests may themselves be run by an agent.
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("AGENT_RUNS_DIR")
            .output()
            .unwrap()
    }

    /// Runs a command that must fail, and returns its error text.
    pub fn error(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?} succeeded: {out:?}");
        stderr(&out)
    }

    pub fn json_in(&self, dir: &Path, args: &[&str]) -> Value {
        let out = self.run_in(dir, &[args, &["--json"]].concat());
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    pub fn json(&self, args: &[&str]) -> Value {
        self.json_in(&self.dir, args)
    }

    pub fn acquire(&self, task: &str) -> Value {
        self.json(&["acquire", "--task", task])
    }

    pub fn acquire_for(&self, task: &str, pid: u32) -> Value {
        self.json(&["acquire", "--task", task, "--pid", &pid.to_string()])
    }

    pub fn lock_dir(&self) -> PathBuf {
        self.dir.join(".git").join("agent-locks")
    }

    pub fn lock_file(&self, task: &str) -> PathBuf {
        self.lock_dir().join(format!("{task}.json"))
    }

    pub fn read_lock(&self, task: &str) -> Value {
        serde_json::from_str(&fs::read_to_string(self.lock_file(task)).unwrap()).unwrap()
    }

    pub fn worktree(&self, task: &str) -> PathBuf {
        self.dir.join(".worktrees").join(task)
    }

    pub fn write_lock(&self, task: &str, lock: &Value) {
        fs::create_dir_all(self.lock_dir()).unwrap();
        fs::write(
            self.lock_dir().join(format!("{task}.json")),
            lock.to_string(),
        )
        .unwrap();
    }

    /// Rewrites a lock so it looks like it was taken `hours` ago.
    pub fn age_lock(&self, task: &str, hours: u64) {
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

pub fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

pub fn folder(result: &Value) -> PathBuf {
    Path::new(result["path"].as_str().unwrap())
        .canonicalize()
        .unwrap()
}
