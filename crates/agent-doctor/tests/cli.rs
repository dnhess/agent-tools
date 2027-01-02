//! Runs the real binary in a sandbox: its own home folder, and a PATH holding only
//! scripted stand-ins, so the developer's tools, config and servers are never touched.
#![cfg(unix)]

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const REQUIRED: [&str; 4] = ["chezmoi", "opencode", "smart-worktree", "acp-router"];
const OPTIONAL: [&str; 11] = [
    "herdr",
    "claude",
    "codex",
    "gemini",
    "grok",
    "rtk",
    "agent-mem",
    "agent-overnight",
    "agent-hook",
    "tailscale",
    "gh",
];

/// The tools of this workspace are released together.
const VERSION: &str = env!("CARGO_PKG_VERSION");

struct Sandbox(PathBuf);

impl Sandbox {
    /// A machine with no tools installed and nothing configured.
    fn empty() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "agent-doctor-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        for sub in ["bin", "replies", "home", "cwd"] {
            fs::create_dir(dir.join(sub)).unwrap();
        }
        Sandbox(dir)
    }

    /// A machine with just the required tools installed.
    fn healthy() -> Self {
        let sandbox = Self::empty();
        for tool in REQUIRED {
            sandbox.on(
                &format!("{tool} --version"),
                &format!("echo {tool} {VERSION}"),
            );
        }
        sandbox
    }

    /// Installs the tool if needed and makes this exact call run the shell snippet `reply`.
    fn on(&self, call: &str, reply: &str) {
        let tool = self.0.join("bin").join(call.split(' ').next().unwrap());
        if !tool.exists() {
            let fake = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-tool.sh");
            symlink(fake, tool).unwrap();
        }
        fs::write(self.0.join("replies").join(call), reply).unwrap();
    }

    fn uninstall(&self, tool: &str) {
        fs::remove_file(self.0.join("bin").join(tool)).unwrap();
    }

    fn chezmoi_config(&self, text: &str) {
        let dir = self.0.join("home/.config/chezmoi");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("chezmoi.toml"), text).unwrap();
    }

    fn agent_rule(&self, file_name: &str) {
        let dir = self.0.join("home/.config/agent-rules");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(file_name), "# rule\n").unwrap();
    }

    /// A command that sees only this sandbox.
    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("HOME", self.0.join("home"))
            .env("USERPROFILE", self.0.join("home"))
            .env("PATH", self.0.join("bin"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CEILING_DIRECTORIES", &self.0)
            .current_dir(self.0.join("cwd"));
        cmd
    }

    fn install_git(&self) {
        let dst = self.0.join("bin/git");
        if dst.exists() {
            return;
        }
        let path = std::env::var_os("PATH").unwrap();
        let git = std::env::split_paths(&path)
            .map(|dir| dir.join("git"))
            .find(|git| git.is_file())
            .expect("these tests need git");
        symlink(git, dst).unwrap();
    }

    /// Makes the real git available and creates a repository in the working directory.
    fn git_repo(&self, origin: Option<&str>, email: Option<&str>) -> PathBuf {
        self.install_git();

        let root = self.0.join("cwd");
        self.git(&["init", "--quiet"]);
        if let Some(url) = origin {
            self.git(&["remote", "add", "origin", url]);
        }
        if let Some(email) = email {
            self.git(&["config", "user.email", email]);
        }
        root
    }

    fn git(&self, args: &[&str]) {
        self.git_in(&self.0.join("cwd"), args);
    }

    fn git_in(&self, dir: &Path, args: &[&str]) {
        let out = finish(
            self.command(self.0.join("bin/git"))
                .current_dir(dir)
                .args(args),
        );
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    fn doctor(&self, args: &[&str]) -> Output {
        finish(self.command(env!("CARGO_BIN_EXE_agent-doctor")).args(args))
    }

    fn report(&self, args: &[&str]) -> Report {
        let out = self.doctor(&[&["--json"], args].concat());
        let json = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {out:?}"));
        Report {
            json,
            exit_code: out.status.code(),
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs to completion, or kills the process and fails the test after 30 seconds.
fn finish(cmd: &mut Command) -> Output {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("timed out: {cmd:?}");
        }
        thread::sleep(Duration::from_millis(5));
    }
    child.wait_with_output().unwrap()
}

struct Report {
    json: Value,
    exit_code: Option<i32>,
}

impl Report {
    /// Status and detail of the one check with this name, or None if it was not reported.
    fn find(&self, name: &str) -> Option<(&str, &str)> {
        let checks = self.json["checks"].as_array().unwrap();
        let mut found = checks.iter().filter(|c| c["name"] == name);
        let check = found.next()?;
        assert!(found.next().is_none(), "{name} was reported twice");
        Some((
            check["status"].as_str().unwrap(),
            check["detail"].as_str().unwrap(),
        ))
    }

    #[track_caller]
    fn check(&self, name: &str) -> (&str, &str) {
        self.find(name)
            .unwrap_or_else(|| panic!("no {name} check in {:#}", self.json))
    }
}

/// A local Graphiti that answers `/health` with this status line and body, and anything
/// else with 404. Returns its base URL. The thread ends with the test process.
fn fake_graphiti(status: &'static str, body: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let head: Vec<String> = BufReader::new(&stream)
                .lines()
                .map_while(Result::ok)
                .take_while(|line| !line.is_empty())
                .collect();
            let is_health = head.first().is_some_and(|l| l.starts_with("GET /health "));
            let (status, body) = if is_health {
                (status, body)
            } else {
                ("404 Not Found", "healthy, but the wrong path")
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

#[test]
fn missing_optional_tools_only_warn() {
    let report = Sandbox::healthy().report(&[]);
    for tool in REQUIRED {
        let version = format!("{tool} {VERSION}");
        assert_eq!(report.check(&format!("tool:{tool}")), ("OK", &*version));
    }
    for tool in OPTIONAL {
        assert_eq!(report.check(&format!("tool:{tool}")).0, "WARN", "{tool}");
    }
    assert_eq!(report.json["ok"], true);
    assert_eq!(report.exit_code, Some(0));
}

#[test]
fn a_tool_from_another_release_warns() {
    let sandbox = Sandbox::healthy();
    sandbox.on("smart-worktree --version", "echo smart-worktree 0.0.1");
    sandbox.on("agent-hook --version", "echo agent-hook 0.0.1");
    // Only the tools of this workspace share its version.
    sandbox.on("codex --version", "echo codex 0.0.1");
    let report = sandbox.report(&[]);
    for tool in ["smart-worktree", "agent-hook"] {
        let detail = format!("{tool} 0.0.1, but agent-doctor is {VERSION} — reinstall agent-tools");
        let found = report.check(&format!("tool:{tool}"));
        assert_eq!(found, ("WARN", &*detail));
    }
    assert_eq!(report.check("tool:codex"), ("OK", "codex 0.0.1"));
    assert_eq!(report.json["ok"], true);
}

#[test]
fn checks_run_side_by_side_and_are_listed_in_order() {
    let sandbox = Sandbox::healthy();
    // Each of a pair only answers once the other has started.
    let pairs = [
        ("claude --version", "codex --version"),
        ("tailscale status --json", "chezmoi status"),
    ];
    for (one, other) in pairs {
        for (call, awaited) in [(one, other), (other, one)] {
            let file = |call: &str| sandbox.0.join(format!("started {call}"));
            let (mine, theirs) = (file(call), file(awaited));
            sandbox.on(
                call,
                &format!(
                    ": > '{}'; while [ ! -e '{}' ]; do :; done",
                    mine.display(),
                    theirs.display()
                ),
            );
        }
    }
    let report = sandbox.report(&[]);
    let checks = report.json["checks"].as_array().unwrap();
    let names: Vec<_> = checks.iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names[..2], ["tool:chezmoi", "tool:opencode"]);
    let at = |name| names.iter().position(|n| *n == name).unwrap();
    assert!(at("tool:gh") < at("tailscale"), "{names:?}");
    assert!(at("tailscale") < at("graphiti"), "{names:?}");
    assert!(at("graphiti") < at("chezmoi"), "{names:?}");
}

#[test]
fn any_missing_required_tool_fails_the_run() {
    for tool in REQUIRED {
        let sandbox = Sandbox::healthy();
        sandbox.uninstall(tool);
        let report = sandbox.report(&[]);
        assert_eq!(
            report.check(&format!("tool:{tool}")),
            ("FAIL", "not found on PATH")
        );
        assert_eq!(report.json["ok"], false, "{tool}");
        assert_eq!(report.exit_code, Some(1), "{tool}");
    }
}

#[test]
fn installed_tool_that_exits_with_an_error_is_not_ok() {
    let sandbox = Sandbox::healthy();
    sandbox.on("acp-router --version", "echo acp-router 1.0; exit 3");
    sandbox.on("claude --version", "echo claude 1.0; exit 3");
    let report = sandbox.report(&[]);
    assert_eq!(report.check("tool:acp-router").0, "FAIL");
    assert_eq!(report.check("tool:claude").0, "WARN");
}

#[test]
fn tool_version_is_the_first_line_from_stdout_or_else_stderr() {
    let sandbox = Sandbox::healthy();
    sandbox.on("codex --version", "echo codex 2.0; echo more; echo log >&2");
    sandbox.on("rtk --version", "echo rtk 3.0 >&2");
    sandbox.on("grok --version", "echo grok 1.2");
    let report = sandbox.report(&[]);
    assert_eq!(report.check("tool:codex"), ("OK", "codex 2.0"));
    assert_eq!(report.check("tool:rtk"), ("OK", "rtk 3.0"));
    assert_eq!(report.check("tool:grok"), ("OK", "grok 1.2"));
}

#[test]
fn windows_cmd_shims_count_as_installed() {
    let sandbox = Sandbox::healthy();
    sandbox.uninstall("opencode");
    sandbox.on("opencode.cmd --version", "echo shim 4.0");
    sandbox.on("gemini.cmd --version", "echo shim 5.0");
    let report = sandbox.report(&[]);
    assert_eq!(report.check("tool:opencode"), ("OK", "shim 4.0"));
    assert_eq!(report.check("tool:gemini"), ("OK", "shim 5.0"));
}

#[test]
fn text_output_shows_each_check_and_the_overall_result() {
    let sandbox = Sandbox::healthy();
    let out = sandbox.doctor(&[]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("[OK  ] tool:chezmoi"), "{text}");
    assert!(text.ends_with("Overall: HEALTHY\n"), "{text}");
    assert_eq!(out.status.code(), Some(0));

    sandbox.uninstall("chezmoi");
    let out = sandbox.doctor(&[]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("[FAIL] tool:chezmoi"), "{text}");
    assert!(text.ends_with("Overall: ISSUES FOUND\n"), "{text}");
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn tailscale_lists_only_online_peers() {
    let sandbox = Sandbox::healthy();
    sandbox.on(
        "tailscale status --json",
        r#"echo '{"BackendState": "Running", "Self": {"HostName": "laptop"}, "Peer": {
            "a": {"HostName": "vm", "Online": true},
            "b": {"HostName": "old-phone", "Online": false},
            "c": {"HostName": "desktop", "Online": true}}}'"#,
    );
    let report = sandbox.report(&[]);
    assert_eq!(
        report.check("tailscale"),
        ("OK", "Running as 'laptop'; online peers: vm, desktop")
    );
}

#[test]
fn tailscale_that_is_not_connected_warns() {
    let stopped = r#"echo '{"BackendState": "Stopped", "Self": {"HostName": "laptop"}}'"#;
    for (reply, detail) in [
        (stopped, "Stopped as 'laptop'; online peers: none"),
        ("echo oops", "could not parse tailscale status JSON"),
        ("exit 1", "tailscale CLI unavailable or not running"),
    ] {
        let sandbox = Sandbox::healthy();
        sandbox.on("tailscale status --json", reply);
        assert_eq!(sandbox.report(&[]).check("tailscale"), ("WARN", detail));
    }
}

#[test]
fn graphiti_health_url_is_derived_from_the_chezmoi_config() {
    let server = fake_graphiti("200 OK", r#"{"status":"healthy"}"#);
    let expected = format!(r#"{server}/health -> {{"status":"healthy"}}"#);
    for line in [
        format!("graphiti_url = \"{server}/mcp\""),
        format!("  graphiti_url='{server}/mcp/'"),
        format!("graphiti_url = \"{server}\""),
    ] {
        let sandbox = Sandbox::healthy();
        sandbox.chezmoi_config(&format!("[data]\nname = \"x\"\n{line}\n"));
        let report = sandbox.report(&[]);
        assert_eq!(report.check("graphiti"), ("OK", &*expected), "{line}");
    }
}

#[test]
fn graphiti_config_is_found_through_userprofile_when_home_is_unset() {
    let server = fake_graphiti("200 OK", "healthy");
    let sandbox = Sandbox::healthy();
    sandbox.chezmoi_config(&format!("graphiti_url = \"{server}/mcp\""));
    let mut cmd = sandbox.command(env!("CARGO_BIN_EXE_agent-doctor"));
    let out = finish(cmd.env_remove("HOME"));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains(&format!("{server}/health -> healthy")),
        "{text}"
    );
}

#[test]
fn graphiti_without_a_configured_url_warns() {
    for config in [None, Some("[data]\n"), Some("graphiti_url = \"\"\n")] {
        let sandbox = Sandbox::healthy();
        if let Some(text) = config {
            sandbox.chezmoi_config(text);
        }
        let report = sandbox.report(&[]);
        let (status, detail) = report.check("graphiti");
        assert_eq!(status, "WARN", "{config:?}");
        assert!(detail.starts_with("graphiti_url not set"), "{detail}");
    }
}

#[test]
fn graphiti_that_answers_without_being_healthy_warns() {
    let server = fake_graphiti("200 OK", "starting");
    let sandbox = Sandbox::healthy();
    sandbox.chezmoi_config(&format!("graphiti_url = \"{server}/mcp\""));
    let report = sandbox.report(&[]);
    assert_eq!(report.check("graphiti").0, "WARN");
    assert_eq!(report.json["ok"], true);
}

#[test]
fn graphiti_that_returns_an_error_fails_the_run() {
    let server = fake_graphiti("503 Service Unavailable", "healthy");
    let sandbox = Sandbox::healthy();
    sandbox.chezmoi_config(&format!("graphiti_url = \"{server}/mcp\""));
    let report = sandbox.report(&[]);
    let (status, detail) = report.check("graphiti");
    assert_eq!(status, "FAIL");
    let expected = format!("unreachable at {server}/health");
    assert!(detail.starts_with(&expected), "{detail}");
    assert_eq!(report.json["ok"], false);
    assert_eq!(report.exit_code, Some(1));
}

#[test]
fn chezmoi_reports_how_many_files_drifted() {
    for (reply, status, detail) in [
        ("exit 0", "OK", "clean (0 drifted files)"),
        (
            "echo ' M .zshrc'; echo ' M .vimrc'",
            "WARN",
            "2 file(s) differ",
        ),
        ("exit 1", "WARN", "chezmoi not initialized or unavailable"),
    ] {
        let sandbox = Sandbox::healthy();
        sandbox.on("chezmoi status", reply);
        let report = sandbox.report(&[]);
        let found = report.check("chezmoi");
        assert_eq!(found.0, status, "{found:?}");
        assert!(found.1.starts_with(detail), "{found:?}");
    }
}

const GH_LOGIN: &str = "gh api user -q .login";

#[test]
fn gh_account_is_compared_with_the_origin_owner() {
    for (login, status, detail) in [
        ("Octo", "OK", "gh account 'Octo' matches origin owner 'octo' (git email: me@example.com)"),
        ("other", "WARN", "active gh account is 'other' but repo origin owner is 'octo' (git email: me@example.com)"),
    ] {
        let sandbox = Sandbox::healthy();
        sandbox.git_repo(Some("git@github.com:octo/app.git"), Some("me@example.com"));
        sandbox.on(GH_LOGIN, &format!("echo {login}"));
        let report = sandbox.report(&[]);
        assert_eq!(report.check("github:identity"), (status, detail));
    }
}

#[test]
fn gh_account_is_still_shown_when_there_is_no_origin_to_compare() {
    let sandbox = Sandbox::healthy();
    sandbox.on(GH_LOGIN, "echo octo");
    assert_eq!(
        sandbox.report(&[]).check("github:identity"),
        ("OK", "active gh account: octo")
    );
    sandbox.git_repo(None, None);
    assert_eq!(
        sandbox.report(&[]).check("github:identity"),
        ("OK", "active gh account: octo (git email: unset)")
    );
}

#[test]
fn signed_out_gh_reports_no_identity() {
    let sandbox = Sandbox::healthy();
    sandbox.git_repo(Some("git@github.com:octo/app.git"), None);
    sandbox.on(GH_LOGIN, "echo 'run gh auth login' >&2; exit 4");
    assert_eq!(sandbox.report(&[]).find("github:identity"), None);
}

#[test]
fn repo_option_inspects_that_repo_from_anywhere_inside_it() {
    let sandbox = Sandbox::healthy();
    let root = sandbox.git_repo(None, None);
    let inside = root.join(".worktrees/task");
    fs::create_dir_all(&inside).unwrap();
    let elsewhere = sandbox.0.join("home");
    let run = |repo: &Path| sandbox.report(&["--repo", repo.to_str().unwrap()]);

    let report = run(&inside);
    let (status, detail) = report.check("worktrees:cwd");
    assert_eq!(status, "WARN");
    assert!(detail.contains("1 .worktrees/ dir(s)"), "{detail}");
    assert_eq!(run(&elsewhere).find("worktrees:cwd"), None);
}

#[test]
fn workspace_is_scanned_only_when_asked() {
    let sandbox = Sandbox::healthy();
    let workspace = sandbox.0.join("workspace");
    fs::create_dir_all(workspace.join("app/.git")).unwrap();
    fs::create_dir_all(workspace.join("app/.worktrees/task")).unwrap();

    let report = sandbox.report(&["--scan-dir", workspace.to_str().unwrap()]);
    assert_eq!(report.check("worktrees:app").0, "WARN");
    let (status, detail) = report.check("workspace:scan");
    assert_eq!(status, "OK");
    assert!(detail.starts_with("scanned 1 git repo(s)"), "{detail}");

    assert_eq!(sandbox.report(&[]).find("workspace:scan"), None);
}

#[test]
fn chezmoi_detects_when_source_repo_is_behind_origin_or_upstream() {
    let sandbox = Sandbox::healthy();
    sandbox.install_git();

    let origin = sandbox.0.join("chezmoi-origin.git");
    let src = sandbox.0.join("chezmoi-source");
    let other = sandbox.0.join("chezmoi-other");
    fs::create_dir(&origin).unwrap();

    sandbox.git_in(&origin, &["init", "--bare", "-b", "main", "--quiet"]);
    sandbox.git_in(
        &sandbox.0,
        &[
            "clone",
            "--quiet",
            origin.to_str().unwrap(),
            src.to_str().unwrap(),
        ],
    );
    fs::write(src.join("dot_zshrc"), "v1\n").unwrap();
    sandbox.git_in(&src, &["add", "dot_zshrc"]);
    sandbox.git_in(
        &src,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--quiet",
            "-m",
            "init",
        ],
    );
    sandbox.git_in(&src, &["push", "--quiet", "-u", "origin", "HEAD"]);

    sandbox.on("chezmoi status", "exit 0");
    sandbox.on(
        "chezmoi source-path",
        &format!("printf '%s\\n' '{}'", src.display()),
    );

    // Clean and up to date with origin
    assert_eq!(
        sandbox.report(&[]).check("chezmoi"),
        ("OK", "clean (0 drifted files)")
    );

    // Advance bare origin from a second clone without fetching in `src`
    sandbox.git_in(
        &sandbox.0,
        &[
            "clone",
            "--quiet",
            origin.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    for (file, msg) in [("dot_a", "second"), ("dot_b", "third")] {
        fs::write(other.join(file), format!("{msg}\n")).unwrap();
        sandbox.git_in(&other, &["add", file]);
        sandbox.git_in(
            &other,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--quiet",
                "-m",
                msg,
            ],
        );
    }
    sandbox.git_in(&other, &["push", "--quiet", "origin", "HEAD"]);

    // Local tracking ref is still stale (HEAD..@{u} == 0), so ls-remote catches it
    assert_eq!(
        sandbox.report(&[]).check("chezmoi"),
        (
            "WARN",
            "source repo differs from origin — run `chezmoi update`"
        )
    );

    // After fetch, HEAD..@{u} is 2 commits behind
    sandbox.git_in(&src, &["fetch", "--quiet"]);
    assert_eq!(
        sandbox.report(&[]).check("chezmoi"),
        ("WARN", "2 commit(s) behind upstream — run `chezmoi update`")
    );

    // Empty source-path is ignored even when cwd itself is behind upstream
    let cwd = sandbox.0.join("cwd");
    fs::remove_dir(&cwd).unwrap();
    sandbox.git_in(
        &sandbox.0,
        &[
            "clone",
            "--quiet",
            origin.to_str().unwrap(),
            cwd.to_str().unwrap(),
        ],
    );
    sandbox.git_in(&cwd, &["reset", "--hard", "--quiet", "HEAD~1"]);
    sandbox.on("chezmoi source-path", "exit 0");
    assert_eq!(
        sandbox.report(&[]).check("chezmoi"),
        ("OK", "clean (0 drifted files)")
    );
}

#[test]
fn chezmoi_is_compared_with_the_branch_it_follows() {
    let sandbox = Sandbox::healthy();
    let origin = sandbox.git_repo(None, None);
    let name = ["-c", "user.name=T", "-c", "user.email=t@example.com"];
    let commit = || {
        let commit = ["commit", "--quiet", "--allow-empty", "-m", "more"];
        sandbox.git(&[&name[..], &commit].concat());
    };
    commit();
    sandbox.git(&["switch", "--quiet", "-c", "team"]);
    let src = sandbox.0.join("source");
    let (from, to) = (origin.to_str().unwrap(), src.to_str().unwrap());
    sandbox.git(&["clone", "--quiet", "--origin", "work", from, to]);
    sandbox.on("chezmoi status", "exit 0");
    sandbox.on("chezmoi source-path", &format!("echo '{to}'"));
    let clean = ("OK", "clean (0 drifted files)");

    // The origin's default branch moves on, but not the one that is followed here.
    sandbox.git(&["switch", "--quiet", "-c", "other"]);
    commit();
    assert_eq!(sandbox.report(&[]).check("chezmoi"), clean);

    sandbox.git(&["branch", "--force", "team", "other"]);
    sandbox.git(&["switch", "--quiet", "--detach", "HEAD~1"]);
    assert_eq!(sandbox.report(&[]).check("chezmoi").0, "WARN");

    // An origin that never answers doesn't hold up the other checks for long.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("git://{}/source", silent.local_addr().unwrap());
    sandbox.git_in(&src, &["remote", "set-url", "work", &url]);
    let start = Instant::now();
    assert_eq!(sandbox.report(&[]).check("chezmoi"), clean);
    assert!(start.elapsed() < Duration::from_secs(20));
    assert!(silent.accept().is_ok());
}

#[test]
fn agent_rules_warns_when_global_files_are_missing() {
    let sandbox = Sandbox::healthy();
    let report = sandbox.report(&[]);
    assert_eq!(
        report.check("agent-rules"),
        (
            "WARN",
            "missing design-principles.md, empirical-research.md in ~/.config/agent-rules/ — run interview-me"
        )
    );
    assert_eq!(report.json["ok"], true);

    sandbox.agent_rule("design-principles.md");
    assert_eq!(
        sandbox.report(&[]).check("agent-rules"),
        (
            "WARN",
            "missing empirical-research.md in ~/.config/agent-rules/ — run interview-me"
        )
    );

    let sandbox2 = Sandbox::healthy();
    sandbox2.agent_rule("empirical-research.md");
    assert_eq!(
        sandbox2.report(&[]).check("agent-rules"),
        (
            "WARN",
            "missing design-principles.md in ~/.config/agent-rules/ — run interview-me"
        )
    );

    // Unavailable home_dir() also warns cleanly
    let mut cmd = sandbox.command(env!("CARGO_BIN_EXE_agent-doctor"));
    let out = finish(
        cmd.args(["--json"])
            .env_remove("HOME")
            .env_remove("USERPROFILE"),
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let report_no_home = Report {
        json,
        exit_code: out.status.code(),
    };
    assert_eq!(
        report_no_home.check("agent-rules"),
        (
            "WARN",
            "missing design-principles.md, empirical-research.md in ~/.config/agent-rules/ — run interview-me"
        )
    );
}

#[test]
fn agent_rules_checks_repo_project_goals_when_global_rules_exist() {
    let sandbox = Sandbox::healthy();
    sandbox.agent_rule("design-principles.md");
    sandbox.agent_rule("empirical-research.md");

    // Outside any git repo
    assert_eq!(
        sandbox.report(&[]).check("agent-rules"),
        ("OK", "global rules present")
    );

    // Inside a git repo without docs/agents/project-goals.md
    let root = sandbox.git_repo(None, None);
    assert_eq!(
        sandbox.report(&[]).check("agent-rules"),
        (
            "OK",
            "global rules present; repo docs/agents/project-goals.md missing"
        )
    );

    // Inside a git repo with docs/agents/project-goals.md (checked via --repo from subdir)
    let goals = root.join("docs/agents/project-goals.md");
    fs::create_dir_all(goals.parent().unwrap()).unwrap();
    fs::write(&goals, "# Goals\n").unwrap();
    let sub = root.join("src");
    fs::create_dir(&sub).unwrap();
    assert_eq!(
        sandbox
            .report(&["--repo", sub.to_str().unwrap()])
            .check("agent-rules"),
        (
            "OK",
            "global rules present; repo docs/agents/project-goals.md present"
        )
    );
}
