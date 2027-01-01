//! Runs the real `acp-router` and `smart-worktree` with a scripted agent.
#![cfg(unix)]

#[path = "../../smart-worktree/tests/support/mod.rs"]
mod support;

use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use support::{smart_worktree, stderr, TestRepo};

/// Saves its input and the locks it sees, then exits when its input ends.
const AGENT: &str = r#"smart-worktree status --json > "$SIDE/status"; cat > "$SIDE/received""#;

struct Session {
    repo: TestRepo,
    /// Outside the repository, so nothing here makes it dirty.
    side: PathBuf,
}

impl Session {
    fn new() -> Self {
        let repo = TestRepo::new();
        let side = repo.dir.with_extension("side");
        let _ = fs::remove_dir_all(&side);
        fs::create_dir_all(&side).unwrap();
        fs::write(side.join("agent"), AGENT).unwrap();
        Session { repo, side }
    }

    fn run(&self, args: &[&str], agent: &str, input: &[Value]) -> Output {
        let path = [
            smart_worktree().parent().unwrap().to_path_buf(),
            "/usr/bin".into(),
            "/bin".into(),
        ];
        let mut child = Command::new(env!("CARGO_BIN_EXE_acp-router"))
            .args(["--custom-cmd", agent])
            .args(args)
            .current_dir(&self.repo.dir)
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("SIDE", &self.side)
            .env_remove("ACP_ROUTER_MCP_URL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        for message in input {
            // A router that refused to start has closed its input.
            let _ = writeln!(stdin, "{message}");
        }
        drop(stdin);
        child.wait_with_output().unwrap()
    }

    fn run_agent(&self, args: &[&str], input: &[Value]) -> Output {
        let agent = format!("sh {}", self.side.join("agent").display());
        self.run(args, &agent, input)
    }

    fn lock_seen(&self) -> Value {
        let status = fs::read_to_string(self.side.join("status")).unwrap();
        serde_json::from_str::<Value>(&status).unwrap()["active_locks"][0].clone()
    }

    fn received(&self) -> Vec<Value> {
        let text = fs::read_to_string(self.side.join("received")).unwrap();
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.side);
    }
}

#[test]
fn a_session_without_a_task_name_gets_its_own_lock() {
    let session = Session::new();
    let out = session.run_agent(&["--auto-worktree"], &[]);
    assert!(out.status.success(), "{}", stderr(&out));

    let lock = session.lock_seen();
    assert_eq!(lock["pid_alive"], true);
    assert_eq!(lock["task"], format!("acp-session-{}", lock["pid"]));
    let left = fs::read_dir(session.repo.lock_dir()).unwrap().count();
    assert_eq!(left, 1, "only guard.lock should be left");
}

#[test]
fn a_task_name_may_start_with_a_dash() {
    let session = Session::new();
    let out = session.run_agent(&["--auto-worktree", "--task=-fix"], &[]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(session.lock_seen()["name"], "-fix");
    assert!(!session.repo.lock_file("fix").exists());
}

#[test]
fn a_failed_acquire_stops_the_session() {
    let session = Session::new();
    session.repo.acquire_for("fix", std::process::id());

    let out = session.run_agent(&["--auto-worktree", "--task", "fix"], &[]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("already running"), "{}", stderr(&out));
    assert!(!session.side.join("received").exists());
    // The other session's lock must survive.
    assert!(session.repo.lock_file("fix").exists());
}

#[test]
fn the_lock_is_released_if_the_agent_cannot_start() {
    let session = Session::new();
    let args = ["--auto-worktree", "--task", "fix"];
    let out = session.run(&args, "/no/such/agent", &[]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("failed to spawn"), "{}", stderr(&out));
    assert!(!session.repo.lock_file("fix").exists());
}

#[test]
fn sessions_are_pointed_at_the_chosen_folder() {
    let session = Session::new();
    session.repo.acquire("other");
    let message = |method: &str| json!({"method": method, "params": {"cwd": "/client"}});
    let input = ["session/new", "session/load", "session/prompt"].map(message);

    let args = ["--auto-worktree", "--task", "fix"];
    let out = session.run_agent(&args, &input);
    assert!(out.status.success(), "{}", stderr(&out));
    let received = session.received();
    let chosen = session.repo.worktree("fix").canonicalize().unwrap();
    for (sent, got) in input.iter().zip(&received).take(2) {
        assert_eq!(got["method"], sent["method"]);
        let cwd = PathBuf::from(got["params"]["cwd"].as_str().unwrap());
        assert_eq!(cwd.canonicalize().unwrap(), chosen);
    }
    assert_eq!(received[2], input[2]);

    let out = session.run_agent(&[], &input);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(session.received(), input);
}
