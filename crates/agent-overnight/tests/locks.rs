//! Runs the real `agent-overnight` and `smart-worktree` with a scripted agent.
#![cfg(unix)]

#[path = "../../smart-worktree/tests/support/mod.rs"]
mod support;

use serde_json::Value;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::{Command, Output};
use support::{smart_worktree, stderr, TestRepo};

struct Night {
    repo: TestRepo,
    /// Outside the repository, so nothing here makes it dirty.
    side: PathBuf,
}

impl Night {
    fn new() -> Self {
        let repo = TestRepo::new();
        let side = repo.dir.with_extension("side");
        let _ = fs::remove_dir_all(&side);
        fs::create_dir_all(side.join("bin")).unwrap();
        Night { repo, side }
    }

    fn with_agent() -> Self {
        let night = Self::new();
        let agent = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-agent.sh");
        symlink(agent, night.side.join("bin").join("claude")).unwrap();
        night
    }

    /// Runs the task with an agent that saves its folder and the locks it sees.
    fn run(&self, args: &[&str]) -> Output {
        let mut path = vec![
            self.side.join("bin"),
            smart_worktree().parent().unwrap().to_path_buf(),
        ];
        path.extend(["/usr/bin", "/bin"].map(PathBuf::from));
        Command::new(env!("CARGO_BIN_EXE_agent-overnight"))
            .args(["--prompt", "hi", "--report"])
            .arg(self.side.join("report.md"))
            .args(args)
            .current_dir(&self.repo.dir)
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("SIDE", &self.side)
            .env(
                "FAKE_AGENT",
                r#"pwd -P > "$SIDE/folder"; smart-worktree status --json > "$SIDE/status""#,
            )
            .output()
            .unwrap()
    }

    fn agent_folder(&self) -> Option<PathBuf> {
        let folder = fs::read_to_string(self.side.join("folder")).ok()?;
        Some(folder.trim_end().into())
    }
}

impl Drop for Night {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.side);
    }
}

#[test]
fn the_lock_names_the_running_process_and_is_released_after() {
    let night = Night::with_agent();
    let out = night.run(&["--task", "night"]);
    assert!(out.status.success(), "{}", stderr(&out));

    let seen = fs::read_to_string(night.side.join("status")).unwrap();
    let seen: Value = serde_json::from_str(&seen).unwrap();
    assert_eq!(seen["active_locks"][0]["task"], "night");
    assert_eq!(seen["active_locks"][0]["pid_alive"], true);
    assert!(!night.repo.lock_file("night").exists());
}

#[test]
fn a_failed_acquire_stops_the_run() {
    let night = Night::with_agent();
    night.repo.acquire_for("night", std::process::id());

    let out = night.run(&["--task", "night"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("already running"), "{}", stderr(&out));
    assert_eq!(night.agent_folder(), None);
    let report = fs::read_to_string(night.side.join("report.md")).unwrap();
    assert!(report.starts_with("# Overnight Report: night"), "{report}");
    assert!(report.contains("already running"), "{report}");
    // The other run's lock must survive.
    assert!(night.repo.lock_file("night").exists());
}

#[test]
fn in_place_still_runs_without_a_lock() {
    let night = Night::with_agent();
    night.repo.acquire_for("night", std::process::id());

    let out = night.run(&["--task", "night", "--in-place"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        night.agent_folder(),
        Some(night.repo.dir.canonicalize().unwrap())
    );
    assert!(night.repo.lock_file("night").exists());
}

#[test]
fn the_lock_is_released_if_the_agent_cannot_start() {
    let night = Night::new();
    let out = night.run(&["--task", "night"]);

    assert!(!out.status.success());
    let report = fs::read_to_string(night.side.join("report.md")).unwrap();
    assert!(report.contains("failed to execute claude"), "{report}");
    assert!(!night.repo.lock_file("night").exists());
}
