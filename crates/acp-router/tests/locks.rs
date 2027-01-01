//! Runs the real `acp-router` and `smart-worktree` with a scripted agent.
#![cfg(unix)]

#[path = "../../smart-worktree/tests/support/mod.rs"]
mod support;

use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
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
fn session_folders_inside_the_checkout_move_to_the_chosen_folder() {
    let session = Session::new();
    session.repo.acquire("other");
    let root = &session.repo.dir;
    let (sub, gone) = (root.join("src").join("app"), root.join("new").join("dir"));
    fs::create_dir_all(&sub).unwrap();
    let message = |method: &str, cwd: &Path| json!({"method": method, "params": {"cwd": cwd}});
    let input = [
        message("session/new", root),
        message("session/load", &sub),
        message("session/resume", &sub),
        message("session/fork", &gone),
        message("other/method", root),
        json!({"method": "session/prompt", "params": {"text": "hi"}}),
    ];

    let args = ["--auto-worktree", "--task", "fix"];
    let out = session.run_agent(&args, &input);
    assert!(out.status.success(), "{}", stderr(&out));
    let received = session.received();
    let chosen = session.repo.worktree("fix").canonicalize().unwrap();
    let cwd = |i: usize| PathBuf::from(received[i]["params"]["cwd"].as_str().unwrap());
    assert_eq!(cwd(0).canonicalize().unwrap(), chosen);
    assert!(!cwd(0).to_str().unwrap().ends_with('/'));
    for (i, sub) in [(1, "src/app"), (2, "src/app"), (3, "new/dir")] {
        assert!(
            cwd(i).ends_with(Path::new(".worktrees/fix").join(sub)),
            "{received:#?}"
        );
        assert_eq!(received[i]["method"], input[i]["method"]);
    }
    assert_eq!(received[4..], input[4..]);
    assert!(!stderr(&out).contains("outside"), "{}", stderr(&out));

    let out = session.run_agent(&[], &input);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(session.received(), input);
}

#[test]
fn session_folders_outside_the_checkout_are_left_alone_with_a_warning() {
    let session = Session::new();
    session.repo.acquire("other");
    let inner = session.repo.dir.join("vendor");
    session.repo.git(&["init", "-q", "vendor"]);
    let other = session.repo.worktree("another");
    session
        .repo
        .git(&["worktree", "add", "-q", other.to_str().unwrap()]);
    for folder in [&session.side, &inner, &other] {
        let input = [json!({"method": "session/new", "params": {"cwd": folder}})];
        let args = ["--auto-worktree", "--task", "fix"];
        let out = session.run_agent(&args, &input);
        assert!(out.status.success(), "{}", stderr(&out));
        assert_eq!(session.received(), input);
        let warning = format!("{} is outside", folder.display());
        assert!(stderr(&out).contains(&warning), "{}", stderr(&out));
    }
}

#[test]
fn session_folders_already_in_the_chosen_folder_are_left_alone() {
    let session = Session::new();
    session.repo.acquire("other");
    let args = ["--auto-worktree", "--task", "fix"];
    session.run_agent(&args, &[]);
    let inside = session.repo.worktree("fix").join("src");
    fs::create_dir(&inside).unwrap();

    let input = [json!({"method": "session/load", "params": {"cwd": inside}})];
    let out = session.run_agent(&args, &input);
    assert_eq!(session.received(), input);
    assert!(!stderr(&out).contains("outside"), "{}", stderr(&out));
}

#[test]
fn outside_a_repository_the_error_suggests_dropping_the_option() {
    let session = Session::new();
    let cwd = ["--auto-worktree", "--cwd", session.side.to_str().unwrap()];
    let out = session.run_agent(&cwd, &[]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("without --auto-worktree"),
        "{}",
        stderr(&out)
    );

    session.repo.acquire_for("fix", std::process::id());
    let out = session.run_agent(&["--auto-worktree", "--task", "fix"], &[]);
    assert!(
        !stderr(&out).contains("without --auto-worktree"),
        "{}",
        stderr(&out)
    );
}
