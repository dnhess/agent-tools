//! Runs the real `acp-router` binary against fake agents.
//!
//! PATH holds only a per-test directory of shell scripts, so no real agent or
//! `smart-worktree` can ever be launched.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Generous limit that only a hung router reaches.
const TIMEOUT: Duration = Duration::from_secs(20);

/// Held while writing scripts and while spawning. Otherwise a process forked by
/// one test could briefly inherit another test's open script, and Linux would
/// refuse to execute that script ("text file busy").
static WRITE_OR_SPAWN: Mutex<()> = Mutex::new(());

fn write_or_spawn_lock() -> MutexGuard<'static, ()> {
    WRITE_OR_SPAWN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Passes its input back as output until stdin closes, keeping a copy.
const ECHO: &str = r#"exec /usr/bin/tee "$root/received""#;

/// A temp directory holding the fake programs and the log of their calls.
struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("acp-router-{}-{id}", std::process::id()));
        fs::create_dir(&root).unwrap();
        // Scripts report physical paths, and macOS temp paths contain a symlink.
        let root = root.canonicalize().unwrap();
        for dir in ["bin", "base", "worktree"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        Sandbox { root }
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// Installs a fake program that logs `name [arg]... @ directory`, then runs `body`.
    fn fake(&self, name: &str, body: &str) {
        let script = format!(
            r#"#!/bin/sh
root='{}'
{{
    printf '%s' '{name}'
    [ $# -eq 0 ] || printf ' [%s]' "$@"
    printf ' @ %s\n' "$(pwd -P)"
}} >> "$root/calls"
{body}
"#,
            self.root.display()
        );
        let path = self.dir("bin").join(name);
        let _guard = write_or_spawn_lock();
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Installs a `smart-worktree` whose `acquire` runs `acquire`.
    fn fake_smart_worktree(&self, acquire: &str) {
        self.fake(
            "smart-worktree",
            &format!("[ \"$1\" = acquire ] || exit 0\n{acquire}"),
        );
    }

    /// The router, launched from `base` with nothing but the fakes on PATH.
    fn router(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_acp-router"));
        cmd.args(args)
            .current_dir(self.dir("base"))
            .env_clear()
            .env("PATH", self.dir("bin"));
        cmd
    }

    /// Runs the router with no client input; returns its exit code and stderr.
    fn run(&self, args: &[&str]) -> (Option<i32>, String) {
        let mut cmd = self.router(args);
        cmd.stdin(Stdio::null()).stdout(Stdio::null());
        let code = self.spawn(&mut cmd).exit_code();
        (code, self.read("stderr"))
    }

    fn spawn(&self, cmd: &mut Command) -> Router {
        cmd.stderr(fs::File::create(self.dir("stderr")).unwrap());
        let _guard = write_or_spawn_lock();
        Router(cmd.spawn().unwrap())
    }

    /// Starts a client session; the agent must stay alive until stdin closes.
    fn session(&self, cmd: &mut Command) -> Session {
        let mut router = self.spawn(cmd.stdin(Stdio::piped()).stdout(Stdio::piped()));
        let stdin = router.0.stdin.take().unwrap();
        let stdout = router.0.stdout.take().unwrap();
        let (tx, lines) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        Session {
            router,
            stdin,
            lines,
        }
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.root.join(file)).unwrap_or_default()
    }

    /// Every fake program launched so far, in order.
    fn calls(&self) -> Vec<String> {
        self.read("calls").lines().map(str::to_string).collect()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A running router, killed if the test ends early.
struct Router(Child);

impl Router {
    fn exit_code(&mut self) -> Option<i32> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status.code();
            }
            assert!(Instant::now() < deadline, "router did not exit");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Router {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Session {
    router: Router,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

impl Session {
    /// Sends one line and returns the agent's reply.
    fn exchange(&mut self, line: &str) -> String {
        writeln!(self.stdin, "{line}").unwrap();
        self.lines.recv_timeout(TIMEOUT).expect("no reply")
    }

    fn close(mut self) -> Option<i32> {
        drop(self.stdin);
        self.router.exit_code()
    }
}

fn call(command: &str, dir: &Path) -> String {
    format!("{command} @ {}", dir.display())
}

#[test]
fn each_agent_choice_launches_only_its_own_adapter() {
    let cases: [(&[&str], &str); 5] = [
        (&[], "opencode [acp]"),
        (&["--agent", "opencode"], "opencode [acp]"),
        (&["--agent", "claude"], "claude-agent-acp"),
        (&["--agent", "codex"], "codex-acp"),
        (&["--agent", "gemini"], "gemini [--experimental-acp]"),
    ];
    for (args, expected) in cases {
        let sandbox = Sandbox::new();
        for program in ["opencode", "claude-agent-acp", "codex-acp", "gemini"] {
            sandbox.fake(program, "");
        }
        sandbox.fake_smart_worktree("exit 1");
        assert_eq!(sandbox.run(args).0, Some(0), "{args:?}");
        assert_eq!(sandbox.calls(), [call(expected, &sandbox.dir("base"))]);
    }
}

#[test]
fn custom_command_replaces_the_chosen_agent() {
    let sandbox = Sandbox::new();
    sandbox.fake("my-agent", "");
    let args = ["--agent", "claude", "--custom-cmd", "my-agent --fast  acp"];
    assert_eq!(sandbox.run(&args).0, Some(0));
    assert_eq!(
        sandbox.calls(),
        [call("my-agent [--fast] [acp]", &sandbox.dir("base"))]
    );
}

#[test]
fn cwd_option_sets_the_agent_directory() {
    let sandbox = Sandbox::new();
    sandbox.fake("opencode", "");
    let dir = sandbox.dir("worktree");
    assert_eq!(sandbox.run(&["--cwd", dir.to_str().unwrap()]).0, Some(0));
    assert_eq!(sandbox.calls(), [call("opencode [acp]", &dir)]);
}

#[test]
fn auto_worktree_runs_the_agent_there_and_releases_it_even_if_the_agent_fails() {
    for (agent_exit, router_exit) in [("exit 0", 0), ("exit 3", 1)] {
        let sandbox = Sandbox::new();
        let (base, worktree) = (sandbox.dir("base"), sandbox.dir("worktree"));
        sandbox.fake("opencode", agent_exit);
        sandbox.fake_smart_worktree(r#"printf '{"path":"%s"}' "$root/worktree""#);

        let mut cmd = sandbox.router(&["--auto-worktree", "--task", "fix-login"]);
        let mut router = sandbox.spawn(cmd.stdin(Stdio::null()).stdout(Stdio::null()));
        // The lock must belong to the router, which outlives the agent session.
        let owner = router.0.id();

        assert_eq!(router.exit_code(), Some(router_exit));
        assert_eq!(
            sandbox.calls(),
            [
                call(
                    &format!(
                        "smart-worktree [acquire] [--task=fix-login] [--pid={owner}] [--json]"
                    ),
                    &base
                ),
                call("opencode [acp]", &worktree),
                call(
                    &format!("smart-worktree [release] [--task=fix-login] [--pid={owner}]"),
                    &base
                ),
            ]
        );
    }
}

#[test]
fn agent_is_not_started_when_no_worktree_is_available() {
    let cases = [
        // A path printed by a failed acquire must not be trusted.
        (
            Some(r#"printf '{"path":"%s"}' "$root/worktree"; echo 'all busy' >&2; exit 1"#),
            "all busy",
        ),
        (Some("echo not-json"), "invalid smart-worktree JSON"),
        (Some("echo '{}'"), "missing 'path'"),
        (None, "failed to run smart-worktree"),
    ];
    for (acquire, reason) in cases {
        let sandbox = Sandbox::new();
        sandbox.fake("opencode", "");
        if let Some(acquire) = acquire {
            sandbox.fake_smart_worktree(acquire);
        }

        let (code, stderr) = sandbox.run(&["--auto-worktree"]);

        assert_eq!(code, Some(1), "{reason}");
        assert!(stderr.contains(reason), "{reason:?} not in {stderr:?}");
        let started = sandbox.calls().iter().any(|c| c.starts_with("opencode"));
        assert!(!started, "{:?}", sandbox.calls());
    }
}

#[test]
fn agent_failure_is_reported_in_the_exit_code() {
    let sandbox = Sandbox::new();
    sandbox.fake("opencode", "exit 3");
    assert_eq!(sandbox.run(&[]).0, Some(1));
}

#[test]
fn output_written_just_before_the_agent_exits_reaches_the_client() {
    let sandbox = Sandbox::new();
    sandbox.fake(
        "opencode",
        r#"i=0; while [ $i -lt 200 ]; do i=$((i+1)); echo "line $i"; done"#,
    );
    let mut cmd = sandbox.router(&[]);
    cmd.stdin(Stdio::null())
        .stdout(fs::File::create(sandbox.dir("stdout")).unwrap());
    assert_eq!(sandbox.spawn(&mut cmd).exit_code(), Some(0));
    let expected: String = (1..=200).map(|i| format!("line {i}\n")).collect();
    assert_eq!(sandbox.read("stdout"), expected);
}

#[test]
fn router_exits_when_the_agent_dies_while_the_client_is_still_connected() {
    let sandbox = Sandbox::new();
    sandbox.fake("opencode", "exit 3");
    let mut session = sandbox.session(&mut sandbox.router(&[]));
    assert_eq!(session.router.exit_code(), Some(1));
    drop(session.stdin);
}

#[test]
fn router_exits_even_if_the_agent_leaves_a_process_holding_its_output_open() {
    let sandbox = Sandbox::new();
    sandbox.fake("opencode", "/bin/sleep 25 &");
    assert_eq!(sandbox.run(&[]).0, Some(0));
}

#[test]
fn missing_agent_program_fails_and_is_named() {
    let (code, stderr) = Sandbox::new().run(&["--agent", "codex"]);
    assert_eq!(code, Some(1));
    assert!(stderr.contains("failed to spawn 'codex-acp'"), "{stderr}");
}

#[test]
fn messages_pass_through_unchanged_in_both_directions() {
    let sandbox = Sandbox::new();
    sandbox.fake("opencode", ECHO);
    let mut session = sandbox.session(&mut sandbox.router(&["--mcp-url", "http://mcp.test"]));
    let messages = [
        r#"{ "method":"initialize",  "id":1, "a":"héllo \u00e9" }"#,
        "",
        "  not json\t",
    ];
    for message in messages {
        assert_eq!(session.exchange(message), message);
    }
    assert_eq!(session.close(), Some(0));
    assert_eq!(sandbox.read("received"), messages.join("\n") + "\n");
}

#[test]
fn new_sessions_reach_the_agent_with_the_configured_mcp_server() {
    let url = "http://mcp.test/";
    let cases: [(&[&str], Option<&str>, &str); 2] = [
        (&["--mcp-url", url, "--mcp-name", "notes"], None, "notes"),
        (&[], Some(url), "graphiti"),
    ];
    for (args, env_url, name) in cases {
        let sandbox = Sandbox::new();
        sandbox.fake("opencode", ECHO);
        let mut cmd = sandbox.router(args);
        cmd.envs(env_url.map(|url| ("ACP_ROUTER_MCP_URL", url)));
        let mut session = sandbox.session(&mut cmd);

        let reply = session.exchange(r#"{"id":1,"method":"session/new","params":{}}"#);

        let message: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let server = serde_json::json!({"type": "http", "name": name, "url": url, "headers": []});
        assert_eq!(message["params"]["mcpServers"], serde_json::json!([server]));
        assert_eq!(session.close(), Some(0));
    }
}
