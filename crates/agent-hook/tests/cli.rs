//! Runs the real hook with the real `smart-worktree`.

#[path = "../../smart-worktree/tests/support/mod.rs"]
mod support;

use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use support::{smart_worktree, stderr, TestRepo};

const ALLOWED: Option<i32> = Some(0);
const NOT_CHECKED: Option<i32> = Some(1);
const REFUSED: Option<i32> = Some(2);

/// Windows looks for programs next to the hook first, where an old `smart-worktree` may be left
/// from another build. So the hook gets a place next to the one that is tested.
fn program() -> &'static Path {
    static PROGRAM: OnceLock<PathBuf> = OnceLock::new();
    PROGRAM.get_or_init(|| {
        let built = Path::new(env!("CARGO_BIN_EXE_agent-hook"));
        if cfg!(not(windows)) {
            return built.into();
        }
        let copy = smart_worktree().with_file_name("agent-hook.exe");
        std::fs::copy(built, &copy).unwrap();
        copy
    })
}

/// The hook as an agent starts it, without the variables of the agent running the tests.
fn hook() -> Command {
    let mut path = vec![smart_worktree().parent().unwrap().to_path_buf()];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let mut hook = Command::new(program());
    hook.env("PATH", std::env::join_paths(path).unwrap())
        .env_remove("AGENT_HOOK")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("CLAUDE_PID");
    hook
}

fn send(mut hook: Command, input: &str) -> Output {
    let mut child = hook
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The hook may exit without reading.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

fn event(session: &str, cwd: &Path, tool: &str, input: Value) -> String {
    json!({
        "hook_event_name": "PreToolUse", "session_id": session, "cwd": cwd,
        "tool_name": tool, "tool_input": input,
    })
    .to_string()
}

fn edit(session: &str, repo: &TestRepo, file: &Path) -> Output {
    send(
        hook(),
        &event(session, &repo.dir, "Edit", json!({ "file_path": file })),
    )
}

fn locks(repo: &TestRepo) -> usize {
    repo.json(&["status"])["active_locks"]
        .as_array()
        .unwrap()
        .len()
}

#[test]
fn the_first_session_to_edit_keeps_the_checkout_until_it_ends() {
    let repo = TestRepo::new();
    let file = repo.dir.join("a.txt");
    let first = edit("first", &repo, &file);
    assert_eq!(first.status.code(), ALLOWED);
    assert!(
        first.stdout.is_empty() && first.stderr.is_empty(),
        "{first:?}"
    );

    let second = edit("second", &repo, &file);
    assert_eq!(second.status.code(), REFUSED);
    let reason = stderr(&second);
    assert!(
        reason.starts_with("agent-hook: another agent session is editing"),
        "{reason}"
    );

    let end = json!({"hook_event_name": "SessionEnd", "session_id": "first", "cwd": repo.dir});
    assert_eq!(send(hook(), &end.to_string()).status.code(), ALLOWED);
    assert_eq!(locks(&repo), 0);
    assert_eq!(edit("second", &repo, &file).status.code(), ALLOWED);
}

#[test]
fn a_session_that_cannot_be_ended_says_so() {
    let repo = TestRepo::new();
    let end = |cwd: &Path| {
        let end = json!({"hook_event_name": "SessionEnd", "session_id": "first", "cwd": cwd});
        send(hook(), &end.to_string())
    };
    // Most sessions outside a repository have nothing to release.
    let outside = end(&std::env::temp_dir());
    assert_eq!(outside.status.code(), ALLOWED, "{outside:?}");
    assert!(outside.stderr.is_empty(), "{outside:?}");

    std::fs::create_dir_all(repo.lock_dir()).unwrap();
    std::fs::write(repo.lock_file("broken"), "{").unwrap();
    let broken = end(&repo.dir);
    assert_eq!(broken.status.code(), NOT_CHECKED);
    assert!(stderr(&broken).contains("unreadable lock"), "{broken:?}");
}

#[test]
fn a_patch_is_checked_in_every_checkout_it_touches() {
    let repo = TestRepo::new();
    let other = repo.dir.join("other");
    repo.git(&["worktree", "add", "-q", "--detach", other.to_str().unwrap()]);
    assert_eq!(
        edit("first", &repo, &other.join("x")).status.code(),
        ALLOWED
    );

    let patch = "*** Begin Patch\n*** Add File: a.txt\n+a\n*** Add File: other/b.txt\n+b\n";
    let patch = event(
        "second",
        &repo.dir,
        "apply_patch",
        json!({ "command": patch }),
    );
    assert_eq!(send(hook(), &patch).status.code(), REFUSED);
    // The patch wasn't applied, so its session has nothing here.
    let third = edit("third", &repo, &repo.dir.join("a.txt"));
    assert_eq!(third.status.code(), ALLOWED);
}

#[test]
fn a_large_patch_is_checked_in_time() {
    let repo = TestRepo::new();
    let files: String = (0..150)
        .map(|n| format!("*** Add File: {n}/a.txt\n+a\n"))
        .collect();
    let patch = event(
        "first",
        &repo.dir,
        "apply_patch",
        json!({ "command": files }),
    );
    let start = std::time::Instant::now();
    assert_eq!(send(hook(), &patch).status.code(), ALLOWED);
    // One call for each folder would take over 20 seconds here, and the agents wait for 10.
    assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    assert_eq!(locks(&repo), 1);
}

#[test]
fn an_agent_started_from_another_agents_shell_may_edit_there() {
    let repo = TestRepo::new();
    let file = repo.dir.join("a.txt");
    assert_eq!(edit("outer", &repo, &file).status.code(), ALLOWED);
    for variable in ["CLAUDE_CODE_SESSION_ID", "CODEX_THREAD_ID"] {
        let mut inner = hook();
        inner.env(variable, "outer");
        let edit = event("inner", &repo.dir, "Write", json!({ "file_path": file }));
        assert_eq!(send(inner, &edit).status.code(), ALLOWED);
    }
    assert_eq!(locks(&repo), 1);
}

#[test]
fn the_process_id_is_kept_only_for_the_session_it_belongs_to() {
    let repo = TestRepo::new();
    let pid = std::process::id();
    for (session, inherited, wanted) in [("one", "one", json!(pid)), ("two", "one", json!(null))] {
        let mut hook = hook();
        hook.env("CLAUDE_CODE_SESSION_ID", inherited)
            .env("CLAUDE_PID", pid.to_string());
        let edit = event(session, &repo.dir, "Write", json!({ "file_path": "a.txt" }));
        assert_eq!(send(hook, &edit).status.code(), ALLOWED);
        assert_eq!(repo.read_lock(&format!("session-{session}"))["pid"], wanted);
        repo.json(&[
            "release",
            "--force",
            "--task",
            &format!("session-{session}"),
        ]);
    }
}

#[test]
fn anything_that_goes_wrong_lets_the_agent_carry_on() {
    let repo = TestRepo::new();
    let edit = |session| event(session, &repo.dir, "Edit", json!({ "file_path": "a.txt" }));
    // Windows also looks next to the hook for programs, so give it a folder of its own.
    let folder = repo.dir.join("alone");
    std::fs::create_dir(&folder).unwrap();
    let copy = folder.join(format!("agent-hook{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_agent-hook"), &copy).unwrap();
    let mut alone = Command::new(copy);
    alone.env("PATH", &folder).env_remove("AGENT_HOOK");
    for (hook, input, hint) in [
        (hook(), "not json".to_string(), "could not read the event"),
        (hook(), edit(""), "names no session"),
        (alone, edit("first"), "failed to run smart-worktree"),
    ] {
        let out = send(hook, &input);
        assert_eq!(out.status.code(), NOT_CHECKED, "{out:?}");
        assert!(stderr(&out).contains(hint), "{out:?}");
    }

    std::fs::create_dir_all(repo.lock_dir()).unwrap();
    std::fs::write(repo.lock_file("broken"), "{").unwrap();
    let out = send(hook(), &edit("first"));
    assert_eq!(out.status.code(), NOT_CHECKED);
    assert!(stderr(&out).contains("unreadable lock"), "{out:?}");
}

#[test]
fn other_events_and_tools_are_ignored() {
    let repo = TestRepo::new();
    for (name, tool) in [
        ("PostToolUse", "Edit"),
        ("Stop", ""),
        ("PreToolUse", "Read"),
    ] {
        let event = json!({
            "hook_event_name": name, "session_id": "first", "cwd": repo.dir,
            "tool_name": tool, "tool_input": {"file_path": "a.txt"},
        });
        assert_eq!(send(hook(), &event.to_string()).status.code(), ALLOWED);
    }
    assert_eq!(locks(&repo), 0);
}

#[test]
fn it_can_be_turned_off_and_has_no_usage_errors() {
    let repo = TestRepo::new();
    let mut off = hook();
    off.env("AGENT_HOOK", "off");
    let edit = event("first", &repo.dir, "Edit", json!({ "file_path": "a.txt" }));
    assert_eq!(send(off, &edit).status.code(), ALLOWED);
    assert_eq!(locks(&repo), 0);

    for (arg, wanted) in [
        (
            "--version",
            concat!("agent-hook ", env!("CARGO_PKG_VERSION")),
        ),
        ("-V", concat!("agent-hook ", env!("CARGO_PKG_VERSION"))),
        ("--nonsense", "takes no arguments"),
    ] {
        let mut hook = hook();
        hook.arg(arg);
        let out = send(hook, "");
        assert_eq!(out.status.code(), ALLOWED);
        assert!(String::from_utf8_lossy(&out.stdout).contains(wanted));
    }
}
