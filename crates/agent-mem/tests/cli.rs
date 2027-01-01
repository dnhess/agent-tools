//! Runs the real `agent-mem` binary against a fake Graphiti server on localhost.
//! HOME and the git config are temporary, so no test can reach real memories.

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

const SESSION: &str = "session-42";

#[derive(Clone, Debug)]
struct Request {
    line: String,
    session: Option<String>,
    body: Value,
}

/// Records every request and answers each `tools/call` with the same `result`.
struct FakeGraphiti {
    url: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl FakeGraphiti {
    /// Replies the way Graphiti does: the tool's JSON packed inside a text block.
    fn replying(tool_output: Value) -> Self {
        Self::with_envelope(
            json!({ "result": { "content": [{ "type": "text", "text": tool_output.to_string() }] } }),
        )
    }

    fn with_envelope(envelope: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                serve(stream, &envelope, &log);
            }
        });
        Self { url, requests }
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    /// The name and arguments of the only tool call the server received.
    fn only_tool_call(&self) -> (String, Value) {
        let calls: Vec<_> = self
            .requests()
            .into_iter()
            .filter(|r| r.body["method"] == "tools/call")
            .collect();
        assert_eq!(calls.len(), 1, "expected one tool call, got {calls:?}");
        assert_eq!(calls[0].session.as_deref(), Some(SESSION));
        let params = &calls[0].body["params"];
        (
            params["name"].as_str().unwrap().to_string(),
            params["arguments"].clone(),
        )
    }
}

fn serve(stream: TcpStream, envelope: &Value, log: &Mutex<Vec<Request>>) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let (mut length, mut session) = (0, None);
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let Some((name, value)) = header.trim().split_once(':') else {
            break;
        };
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse().unwrap(),
            "mcp-session-id" => session = Some(value.trim().to_string()),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);

    let reply = if line.starts_with("GET /health ") {
        json!({ "status": "healthy" }).to_string()
    } else if body["method"] == "tools/call" {
        format!("event: message\ndata: {envelope}\n\n")
    } else {
        json!({ "result": {} }).to_string()
    };
    log.lock().unwrap().push(Request {
        line: line.trim().to_string(),
        session,
        body,
    });
    write!(
        reader.get_mut(),
        "HTTP/1.1 200 OK\r\nmcp-session-id: {SESSION}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )
    .unwrap();
}

/// A temporary home folder, removed when the test ends.
struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "agent-mem-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("gitconfig"), "").unwrap();
        Self(dir)
    }

    fn command(&self, program: &str, cwd: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(cwd)
            .env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .env("GIT_CONFIG_GLOBAL", self.0.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GRAPHITI_URL");
        cmd
    }

    fn agent_mem(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_agent-mem"), &self.0)
            .args(args)
            .output()
            .unwrap()
    }

    fn git(&self, cwd: &Path, args: &[&str]) {
        let out = self
            .command("git", cwd)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
    }

    /// A git repo on branch `topic` with one commit.
    fn repo(&self, name: &str) -> PathBuf {
        let repo = self.0.join(name);
        fs::create_dir(&repo).unwrap();
        self.git(&repo, &["init", "-q"]);
        self.git(&repo, &["checkout", "-q", "-b", "topic"]);
        self.git(
            &repo,
            &["commit", "-q", "--allow-empty", "-m", "first commit"],
        );
        repo
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Runs a command that must succeed, and returns what it printed.
fn run(server: &FakeGraphiti, args: &[&str]) -> String {
    let out = Sandbox::new().agent_mem(&[&["--url", &server.url], args].concat());
    assert!(out.status.success(), "{args:?}: {}", stderr(&out));
    stdout(&out)
}

/// Runs a command that must fail, and returns its error message.
fn run_err(server: &FakeGraphiti, args: &[&str]) -> String {
    let out = Sandbox::new().agent_mem(&[&["--url", &server.url], args].concat());
    assert!(!out.status.success(), "{args:?} should have failed");
    stderr(&out)
}

#[test]
fn clear_without_yes_refuses_and_never_contacts_the_server() {
    let server = FakeGraphiti::replying(json!({}));
    let err = run_err(&server, &["clear", "--group", "dotfiles"]);
    assert!(err.contains("refusing to clear group 'dotfiles'"), "{err}");
    assert!(err.contains("--yes"), "{err}");
    assert!(server.requests().is_empty(), "{:?}", server.requests());
}

#[test]
fn clear_with_yes_clears_only_the_named_group() {
    let server = FakeGraphiti::replying(json!({ "message": "Graph cleared" }));
    let out = run(&server, &["clear", "--group", "dotfiles", "--yes"]);
    assert_eq!(out, "Graph cleared\n");
    assert_eq!(
        server.only_tool_call(),
        ("clear_graph".into(), json!({ "group_ids": ["dotfiles"] }))
    );
}

#[test]
fn clear_targets_the_lowercase_name_that_add_stores_under() {
    let server = FakeGraphiti::replying(json!({}));
    run(&server, &["clear", "--group", "DotFiles", "--yes"]);
    assert_eq!(
        server.only_tool_call().1,
        json!({ "group_ids": ["dotfiles"] })
    );
}

#[test]
fn clear_needs_an_explicit_group() {
    let server = FakeGraphiti::replying(json!({}));
    let err = run_err(&server, &["clear", "--yes"]);
    assert!(err.contains("--group"), "{err}");
    assert!(server.requests().is_empty());
}

#[test]
fn status_reports_health_and_mcp_state() {
    let server = FakeGraphiti::replying(json!({ "message": "connected to FalkorDB" }));
    let out = run(&server, &["status"]);
    assert_eq!(
        out,
        format!(
            "URL:    {}\nHealth: healthy\nMCP:    connected to FalkorDB\n",
            server.url
        )
    );
    assert!(server.requests()[0].line.starts_with("GET /health "));
    assert_eq!(server.only_tool_call(), ("get_status".into(), json!({})));
}

#[test]
fn status_json_combines_health_and_mcp_state() {
    let server = FakeGraphiti::replying(json!({ "message": "connected" }));
    let out = run(&server, &["status", "--json"]);
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({
            "mcp_url": server.url,
            "health": { "status": "healthy" },
            "mcp_status": { "message": "connected" }
        })
    );
}

#[test]
fn list_prints_the_first_line_of_each_episode() {
    let server = FakeGraphiti::replying(json!({ "episodes": [
        { "name": "handoff", "created_at": "2026-01-02", "content": "line one\nline two" }
    ]}));
    let out = run(&server, &["list", "--group", "Demo", "--max", "3"]);
    assert_eq!(out, "Group: demo\n- [2026-01-02] handoff: line one\n");
    assert_eq!(
        server.only_tool_call(),
        (
            "get_episodes".into(),
            json!({ "group_ids": ["demo"], "max_episodes": 3 })
        )
    );
}

#[test]
fn search_prints_matching_facts() {
    let server = FakeGraphiti::replying(json!({ "facts": [
        { "name": "CHOSE", "fact": "we chose FalkorDB", "valid_at": "2026-01-02" }
    ]}));
    let out = run(&server, &["search", "why", "--group", "demo", "--max", "4"]);
    assert_eq!(
        out,
        "Group: demo | Query: why\n- [CHOSE] we chose FalkorDB (valid_at: 2026-01-02)\n"
    );
    assert_eq!(
        server.only_tool_call(),
        (
            "search_memory_facts".into(),
            json!({ "query": "why", "group_ids": ["demo"], "max_facts": 4 })
        )
    );
}

#[test]
fn nodes_prints_matching_entities() {
    let server = FakeGraphiti::replying(json!({ "nodes": [
        { "name": "FalkorDB", "summary": "graph database" }
    ]}));
    let out = run(&server, &["nodes", "db", "--group", "demo", "--max", "5"]);
    assert_eq!(out, "Group: demo | Query: db\n- FalkorDB: graph database\n");
    assert_eq!(
        server.only_tool_call(),
        (
            "search_nodes".into(),
            json!({ "query": "db", "group_ids": ["demo"], "max_nodes": 5 })
        )
    );
}

#[test]
fn empty_results_say_so() {
    for (args, reply, message) in [
        (vec!["list"], "episodes", "(no episodes stored)"),
        (vec!["search", "q"], "facts", "(no matching facts)"),
        (vec!["nodes", "q"], "nodes", "(no matching nodes)"),
    ] {
        let server = FakeGraphiti::replying(json!({ reply: [] }));
        let out = run(&server, &[&args[..], &["--group", "demo"]].concat());
        assert!(out.ends_with(&format!("{message}\n")), "{args:?}: {out}");
    }
}

#[test]
fn json_flag_prints_only_the_tool_output() {
    let reply = json!({ "message": "raw", "episodes": [], "facts": [], "nodes": [] });
    for args in [
        vec!["list", "--group", "demo"],
        vec!["search", "q", "--group", "demo"],
        vec!["nodes", "q", "--group", "demo"],
        vec!["add", "--name", "n", "--body", "b", "--group", "demo"],
        vec!["clear", "--group", "demo", "--yes"],
    ] {
        let server = FakeGraphiti::replying(reply.clone());
        let out = run(&server, &[&args[..], &["--json"]].concat());
        assert_eq!(
            serde_json::from_str::<Value>(&out).ok(),
            Some(reply.clone()),
            "{args:?}: {out}"
        );
    }
}

#[test]
fn add_sends_the_episode() {
    let server = FakeGraphiti::replying(json!({ "message": "queued" }));
    let out = run(
        &server,
        &["add", "--name", "n", "--body", "b", "--group", "demo"],
    );
    assert_eq!(out, "queued\n");
    assert_eq!(
        server.only_tool_call(),
        (
            "add_memory".into(),
            json!({ "name": "n", "episode_body": "b", "group_id": "demo", "source": "text" })
        )
    );
}

#[test]
fn handoff_records_branch_commits_and_uncommitted_files() {
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("My-Repo");
    fs::write(repo.join("draft.txt"), "x").unwrap();
    let server = FakeGraphiti::replying(json!({}));
    let out = sandbox.agent_mem(&[
        "--url",
        &server.url,
        "handoff",
        "--summary",
        "API done",
        "--repo",
        repo.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", stderr(&out));

    let (tool, args) = server.only_tool_call();
    assert_eq!(tool, "add_memory");
    assert_eq!(args["group_id"], "my-repo");
    assert_eq!(args["name"], "handoff-my-repo-topic");
    let body = args["episode_body"].as_str().unwrap();
    assert!(
        body.starts_with(
            "Cross-agent handoff for repo 'my-repo' (branch: topic).\nSummary: API done\n"
        ),
        "{body}"
    );
    assert!(body.contains("\nRecent commits:\n"), "{body}");
    assert!(body.contains(" first commit\n"), "{body}");
    assert!(
        body.contains("\nUncommitted files:\n?? draft.txt\n"),
        "{body}"
    );
}

#[test]
fn handoff_leaves_out_sections_with_nothing_to_report() {
    let sandbox = Sandbox::new();
    let plain_dir = sandbox.0.join("not-a-repo");
    fs::create_dir(&plain_dir).unwrap();
    let server = FakeGraphiti::replying(json!({}));
    let out = sandbox.agent_mem(&[
        "--url",
        &server.url,
        "handoff",
        "--summary",
        "s",
        "--repo",
        plain_dir.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        server.only_tool_call().1["episode_body"],
        "Cross-agent handoff for repo 'not-a-repo' (branch: unknown).\nSummary: s\n"
    );
}

#[test]
fn group_defaults_to_the_repo_root_name_even_from_a_subfolder() {
    let sandbox = Sandbox::new();
    let subfolder = sandbox.repo("My-Repo").join("src");
    fs::create_dir(&subfolder).unwrap();
    let server = FakeGraphiti::replying(json!({ "episodes": [] }));
    let out = sandbox
        .command(env!("CARGO_BIN_EXE_agent-mem"), &subfolder)
        .args(["--url", &server.url, "list"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(server.only_tool_call().1["group_ids"], json!(["my-repo"]));
}

#[test]
fn url_comes_from_chezmoi_config_unless_given() {
    let sandbox = Sandbox::new();
    let configured = FakeGraphiti::replying(json!({ "episodes": [] }));
    let explicit = FakeGraphiti::replying(json!({ "episodes": [] }));
    let config_dir = sandbox.0.join(".config").join("chezmoi");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("chezmoi.toml"),
        format!("[data]\n  graphiti_url = \"{}/\"\n", configured.url),
    )
    .unwrap();

    let list = ["list", "--group", "demo"];
    let out = sandbox.agent_mem(&[&["--url", &explicit.url], &list[..]].concat());
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(explicit.only_tool_call().0, "get_episodes");
    assert!(configured.requests().is_empty());

    // Run from another folder, so that only the home folder can supply the config.
    let elsewhere = sandbox.0.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let out = sandbox
        .command(env!("CARGO_BIN_EXE_agent-mem"), &elsewhere)
        .args(list)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(configured.only_tool_call().0, "get_episodes");
    assert!(configured.requests()[0].line.starts_with("POST /mcp "));
}

#[test]
fn server_errors_fail_the_command_and_show_the_reason() {
    for (envelope, reason) in [
        (
            json!({ "error": { "code": -32000, "message": "no such tool" } }),
            "no such tool",
        ),
        (
            json!({ "result": { "isError": true, "content": [{ "text": "database offline" }] } }),
            "database offline",
        ),
    ] {
        let server = FakeGraphiti::with_envelope(envelope);
        let err = run_err(&server, &["list", "--group", "demo"]);
        assert!(err.contains(reason), "{err}");
    }
}

#[test]
fn replies_that_are_not_packed_json_are_still_shown() {
    for (result, expected) in [
        (
            json!({ "isError": false, "content": [{ "text": "plain words" }] }),
            json!({ "text": "plain words" }),
        ),
        (json!({ "direct": 1 }), json!({ "direct": 1 })),
    ] {
        let server = FakeGraphiti::with_envelope(json!({ "result": result }));
        let out = run(&server, &["list", "--group", "demo", "--json"]);
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), expected);
    }
}
