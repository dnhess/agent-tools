use clap::{Parser, ValueEnum};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

/// How long to keep forwarding output after the agent exits. Output normally ends at
/// once; only a process the agent left running can hold it open.
const DRAIN_LIMIT: Duration = Duration::from_secs(5);

#[derive(ValueEnum, Clone, Debug)]
enum AgentTarget {
    Claude,
    Codex,
    Gemini,
    Opencode,
}

#[derive(Parser, Debug)]
#[command(
    name = "acp-router",
    version,
    about = "ACP JSON-RPC 2.0 stdio proxy that routes to Claude, Codex, Gemini, or OpenCode with shared MCP injection"
)]
struct Cli {
    /// Target ACP agent to spawn
    #[arg(long, value_enum, default_value = "opencode")]
    agent: AgentTarget,

    /// Optional custom command override instead of built-in adapter defaults
    #[arg(long)]
    custom_cmd: Option<String>,

    /// Optional remote MCP server URL to inject into ACP session/new requests (e.g. Graphiti)
    #[arg(long, env = "ACP_ROUTER_MCP_URL")]
    mcp_url: Option<String>,

    /// Name for the injected MCP server
    #[arg(long, default_value = "graphiti")]
    mcp_name: String,

    /// Run smart-worktree before spawning the agent and execute in the chosen directory
    #[arg(long)]
    auto_worktree: bool,

    /// Task name used when --auto-worktree is enabled [default: acp-session-<pid>]
    #[arg(long)]
    task: Option<String>,

    /// Working directory override
    #[arg(long)]
    cwd: Option<PathBuf>,
}

fn default_agent_command(target: &AgentTarget) -> (&'static str, Vec<&'static str>) {
    match target {
        AgentTarget::Claude => ("claude-agent-acp", vec![]),
        AgentTarget::Codex => ("codex-acp", vec![]),
        AgentTarget::Gemini => ("gemini", vec!["--experimental-acp"]),
        AgentTarget::Opencode => ("opencode", vec!["acp"]),
    }
}

/// The checkout a folder belongs to. Parts of the path that don't exist yet are ignored.
async fn checkout_of(folder: &Path) -> Option<PathBuf> {
    let existing = folder.ancestors().find(|dir| dir.is_dir())?;
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(existing)
        .output()
        .await
        .ok()
        .filter(|out| out.status.success())?;
    let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Path::new(&root).canonicalize().ok()
}

/// Where sessions are moved when the agent runs in a worktree of its own.
struct SessionFolders {
    source: PathBuf,
    chosen: PathBuf,
}

impl SessionFolders {
    /// The folder a session should use instead of `cwd`, or `None` to leave it alone.
    async fn relocate(&self, cwd: &Path) -> Option<PathBuf> {
        // A relative folder already starts from the agent's own.
        if cwd.is_relative() {
            return None;
        }
        let checkout = checkout_of(cwd).await;
        if checkout.is_some() && checkout == self.chosen.canonicalize().ok() {
            return None;
        }
        let relative = cwd.ancestors().find_map(|dir| {
            let inside = dir.canonicalize().ok()?.join(cwd.strip_prefix(dir).ok()?);
            Some(inside.strip_prefix(&self.source).ok()?.to_path_buf())
        });
        match relative {
            Some(relative) if checkout.as_ref() == Some(&self.source) => {
                // Collecting avoids the trailing slash that joining an empty path adds.
                Some(self.chosen.join(relative).components().collect())
            }
            _ => {
                eprintln!(
                    "[acp-router] session folder {} is outside {}; the session will use it as it is",
                    cwd.display(),
                    self.source.display()
                );
                None
            }
        }
    }

    /// Moves the `cwd` of an ACP `session/*` request.
    async fn rewrite(&self, line: String) -> String {
        let Ok(mut msg) = serde_json::from_str::<Value>(&line) else {
            return line;
        };
        let is_session = msg["method"]
            .as_str()
            .is_some_and(|method| method.starts_with("session/"));
        let Some(cwd) = msg["params"]["cwd"].as_str().filter(|_| is_session) else {
            return line;
        };
        let Some(folder) = self.relocate(Path::new(cwd)).await else {
            return line;
        };
        msg["params"]["cwd"] = json!(folder);
        msg.to_string()
    }
}

/// Inject a remote MCP server entry into an ACP `session/new` JSON-RPC request if not already present.
fn maybe_inject_mcp(line: &str, mcp_name: &str, mcp_url: Option<&str>) -> String {
    let Some(url) = mcp_url else {
        return line.to_string();
    };

    let Ok(mut msg) = serde_json::from_str::<Value>(line) else {
        return line.to_string();
    };

    let is_session_new = msg
        .get("method")
        .and_then(|m| m.as_str())
        .map(|m| m == "session/new")
        .unwrap_or(false);

    if !is_session_new {
        return line.to_string();
    }

    if let Some(params) = msg.get_mut("params").and_then(|p| p.as_object_mut()) {
        let servers = params
            .entry("mcpServers")
            .or_insert_with(|| Value::Array(vec![]));

        if let Some(arr) = servers.as_array_mut() {
            let already_exists = arr.iter().any(|s| {
                s.get("name")
                    .and_then(|n| n.as_str())
                    .map(|n| n == mcp_name)
                    .unwrap_or(false)
            });

            if !already_exists {
                arr.push(json!({
                    "type": "http",
                    "name": mcp_name,
                    "url": url,
                    "headers": []
                }));
            }
        }
    }

    serde_json::to_string(&msg).unwrap_or_else(|_| line.to_string())
}

/// `owner_pid` must outlive the agent session, or smart-worktree treats the lock as stale.
fn acquire_args(task: &str, owner_pid: u32) -> Vec<String> {
    vec![
        "acquire".into(),
        format!("--task={task}"),
        format!("--pid={owner_pid}"),
        "--json".into(),
    ]
}

async fn resolve_worktree_dir(base_cwd: &PathBuf, task: &str) -> Result<PathBuf, String> {
    let output = Command::new("smart-worktree")
        .args(acquire_args(task, std::process::id()))
        .current_dir(base_cwd)
        .output()
        .await
        .map_err(|e| format!("failed to run smart-worktree (is it on PATH?): {e}"))?;

    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }

    let val: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("invalid smart-worktree JSON output: {e}"))?;
    let path_str = val
        .get("path")
        .and_then(|p| p.as_str())
        .ok_or_else(|| "missing 'path' in smart-worktree response".to_string())?;

    Ok(PathBuf::from(path_str))
}

async fn release_worktree(base_cwd: &Path, task: &str) {
    let _ = Command::new("smart-worktree")
        .arg("release")
        .arg(format!("--task={task}"))
        .arg(format!("--pid={}", std::process::id()))
        .current_dir(base_cwd)
        .output()
        .await;
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    let base_cwd = match cli.cwd {
        Some(p) => p,
        None => match std::env::current_dir() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("[acp-router] failed to get cwd: {e}");
                return ExitCode::FAILURE;
            }
        },
    };

    let task = cli
        .task
        .unwrap_or_else(|| format!("acp-session-{}", std::process::id()));

    let effective_cwd = if cli.auto_worktree {
        match resolve_worktree_dir(&base_cwd, &task).await {
            Ok(p) => {
                eprintln!("[acp-router] smart-worktree selected: {}", p.display());
                p
            }
            Err(e) => {
                eprintln!("[acp-router] could not get a folder to work in: {e}");
                if e.contains("not a git repository") {
                    eprintln!("[acp-router] outside a git repository, run without --auto-worktree");
                }
                return ExitCode::FAILURE;
            }
        }
    } else {
        base_cwd.clone()
    };

    let (program, args): (String, Vec<String>) = if let Some(custom) = cli.custom_cmd {
        let mut parts = custom.split_whitespace();
        let prog = parts.next().unwrap_or("opencode").to_string();
        let rest = parts.map(|s| s.to_string()).collect();
        (prog, rest)
    } else {
        let (p, a) = default_agent_command(&cli.agent);
        (
            p.to_string(),
            a.into_iter().map(|s| s.to_string()).collect(),
        )
    };

    let mut child = match Command::new(&program)
        .args(&args)
        .current_dir(&effective_cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[acp-router] failed to spawn '{program}': {e}");
            if cli.auto_worktree {
                release_worktree(&base_cwd, &task).await;
            }
            return ExitCode::FAILURE;
        }
    };

    let mut child_stdin = child.stdin.take().expect("child stdin piped");
    let child_stdout = child.stdout.take().expect("child stdout piped");

    let mcp_name = cli.mcp_name.clone();
    let mcp_url = cli.mcp_url.clone();
    let session_folders = match cli.auto_worktree {
        true => checkout_of(&base_cwd).await.map(|source| SessionFolders {
            source,
            chosen: effective_cwd,
        }),
        false => None,
    };

    // Forward client stdin -> agent stdin (injecting MCP on session/new)
    let client_to_agent = tokio::spawn(async move {
        let mut reader = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = reader.next_line().await {
            let mut rewritten = maybe_inject_mcp(&line, &mcp_name, mcp_url.as_deref());
            if let Some(folders) = &session_folders {
                rewritten = folders.rewrite(rewritten).await;
            }
            if child_stdin.write_all(rewritten.as_bytes()).await.is_err() {
                break;
            }
            if child_stdin.write_all(b"\n").await.is_err() {
                break;
            }
            let _ = child_stdin.flush().await;
        }
    });

    // Forward agent stdout -> client stdout verbatim
    let agent_to_client = tokio::spawn(async move {
        let mut reader = BufReader::new(child_stdout).lines();
        let mut stdout = tokio::io::stdout();
        while let Ok(Some(line)) = reader.next_line().await {
            if stdout.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if stdout.write_all(b"\n").await.is_err() {
                break;
            }
            let _ = stdout.flush().await;
        }
    });

    let status = child.wait().await;
    client_to_agent.abort();
    // The agent's last lines may still be in the pipe, so let them through first.
    let _ = tokio::time::timeout(DRAIN_LIMIT, agent_to_client).await;

    if cli.auto_worktree {
        release_worktree(&base_cwd, &task).await;
    }

    // Returning would wait for the blocked stdin read, which ends only when the client
    // disconnects, so exit directly.
    let succeeded = status.is_ok_and(|s| s.success());
    std::process::exit(if succeeded { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injects_mcp_into_session_new() {
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}"#;
        let out = maybe_inject_mcp(req, "graphiti", Some("http://127.0.0.1:8000/mcp/"));
        let parsed: Value = serde_json::from_str(&out).unwrap();
        let servers = parsed["params"]["mcpServers"].as_array().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["name"], "graphiti");
        assert_eq!(servers[0]["url"], "http://127.0.0.1:8000/mcp/");
    }

    #[test]
    fn acquires_lock_for_the_given_owner() {
        assert_eq!(
            acquire_args("fix", 42),
            ["acquire", "--task=fix", "--pid=42", "--json"]
        );
    }

    #[tokio::test]
    async fn leaves_requests_without_a_session_folder_untouched() {
        let folders = SessionFolders {
            source: "/source".into(),
            chosen: "/chosen".into(),
        };
        for line in [
            r#"{ "method": "initialize", "params": {"cwd": "/source"} }"#,
            r#"{ "method": "session/new" }"#,
            r#"{ "method": "session/new", "params": [] }"#,
            r#"{ "method": "session/new", "params": {"cwd": 1} }"#,
            r#"{ "method": "session/new", "params": {"cwd": "src"} }"#,
            "[]",
            "not json",
        ] {
            assert_eq!(folders.rewrite(line.into()).await, line);
        }
    }

    #[test]
    fn leaves_other_methods_untouched() {
        let req = r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{}}"#;
        let out = maybe_inject_mcp(req, "graphiti", Some("http://127.0.0.1:8000/mcp/"));
        assert_eq!(out, req);
    }

    const URL: &str = "http://127.0.0.1:8000/mcp/";

    /// Sends a `session/new` with these params through injection of "graphiti".
    fn inject_into(params: Value) -> Value {
        let req = json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": params});
        let out = maybe_inject_mcp(&req.to_string(), "graphiti", Some(URL));
        serde_json::from_str(&out).unwrap()
    }

    #[test]
    fn creates_the_server_list_and_keeps_the_rest_of_the_request() {
        let entry = json!({"type": "http", "name": "graphiti", "url": URL, "headers": []});
        assert_eq!(
            inject_into(json!({"cwd": "/tmp"})),
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/new",
                "params": {"cwd": "/tmp", "mcpServers": [entry]},
            })
        );
    }

    #[test]
    fn keeps_the_clients_own_server_of_the_same_name() {
        let params =
            json!({"mcpServers": [{"name": "other"}, {"name": "graphiti", "url": "mine"}]});
        assert_eq!(inject_into(params.clone())["params"], params);
    }

    #[test]
    fn adds_to_differently_named_servers() {
        let out = inject_into(json!({"mcpServers": [{"name": "other"}]}));
        let servers = out["params"]["mcpServers"].as_array().unwrap();
        let names: Vec<_> = servers.iter().map(|s| &s["name"]).collect();
        assert_eq!(names, ["other", "graphiti"]);
    }

    #[test]
    fn leaves_lines_untouched_without_a_url_or_valid_json() {
        let req = r#"{ "method": "session/new", "params": {} }"#;
        assert_eq!(maybe_inject_mcp(req, "graphiti", None), req);
        let broken = r#"{"method":"session/new","params":{"#;
        assert_eq!(maybe_inject_mcp(broken, "graphiti", Some(URL)), broken);
    }
}
