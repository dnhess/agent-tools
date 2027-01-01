use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "agent-mem",
    version,
    about = "Inspect, search, and record cross-agent handoffs in your Graphiti MCP server"
)]
struct Cli {
    /// Graphiti MCP URL (defaults to GRAPHITI_URL, ~/.config/chezmoi/chezmoi.toml, or http://127.0.0.1:8000/mcp)
    #[arg(long, env = "GRAPHITI_URL", global = true)]
    url: Option<String>,

    /// Output raw JSON
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Check Graphiti HTTP /health and MCP get_status
    Status,
    /// List recent episodes for a group (defaults to current git repo name)
    List {
        #[arg(long)]
        group: Option<String>,
        #[arg(long, default_value_t = 10)]
        max: usize,
    },
    /// Search temporal facts in Graphiti
    Search {
        query: String,
        #[arg(long)]
        group: Option<String>,
        #[arg(long, default_value_t = 10)]
        max: usize,
    },
    /// Search entity nodes in Graphiti
    Nodes {
        query: String,
        #[arg(long)]
        group: Option<String>,
        #[arg(long, default_value_t = 10)]
        max: usize,
    },
    /// Queue a memory episode into Graphiti
    Add {
        #[arg(long)]
        name: String,
        #[arg(long)]
        body: String,
        #[arg(long)]
        group: Option<String>,
    },
    /// Capture current git branch, recent commits, status, and summary as a cross-agent handoff
    Handoff {
        #[arg(long)]
        summary: String,
        #[arg(long)]
        group: Option<String>,
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Clear all Graphiti data for a specific group_id
    Clear {
        #[arg(long)]
        group: String,
        /// Required confirmation flag
        #[arg(long)]
        yes: bool,
    },
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn read_graphiti_url_from_chezmoi() -> Option<String> {
    let path = home_dir()?
        .join(".config")
        .join("chezmoi")
        .join("chezmoi.toml");
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("graphiti_url") {
            let rest = rest.trim().strip_prefix('=')?.trim();
            let unquoted = rest.trim_matches('"').trim_matches('\'');
            if !unquoted.is_empty() {
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

fn resolve_mcp_url(explicit: Option<&str>) -> String {
    let raw = explicit
        .map(|s| s.to_string())
        .or_else(read_graphiti_url_from_chezmoi)
        .unwrap_or_else(|| "http://127.0.0.1:8000/mcp".to_string());
    raw.trim_end_matches('/').to_string()
}

fn derive_health_url(mcp_url: &str) -> String {
    if let Some(base) = mcp_url.strip_suffix("/mcp") {
        format!("{base}/health")
    } else {
        format!("{mcp_url}/health")
    }
}

fn run_git(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

fn detect_group_id(explicit: Option<&str>, repo: Option<&Path>) -> String {
    if let Some(g) = explicit {
        return g.to_ascii_lowercase();
    }
    let cwd = repo
        .map(|p| p.to_path_buf())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let root = run_git(&cwd, &["rev-parse", "--show-toplevel"])
        .map(PathBuf::from)
        .unwrap_or(cwd);
    root.file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "global".to_string())
}

fn parse_mcp_body(body: &str) -> Result<Value, String> {
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        return serde_json::from_str(trimmed).map_err(|e| format!("invalid JSON: {e}"));
    }
    // Streamable HTTP SSE format: extract last `data: {...}` line
    let mut last_data = None;
    for line in trimmed.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            let candidate = rest.trim();
            if candidate.starts_with('{') {
                last_data = Some(candidate);
            }
        }
    }
    let json_str = last_data.ok_or_else(|| format!("unexpected MCP response: {trimmed}"))?;
    serde_json::from_str(json_str).map_err(|e| format!("invalid SSE JSON: {e}"))
}

struct McpClient {
    url: String,
    agent: ureq::Agent,
    session_id: Option<String>,
}

impl McpClient {
    fn connect(url: String) -> Result<Self, String> {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(30))
            .build();
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "agent-mem", "version": env!("CARGO_PKG_VERSION") }
            }
        });
        let resp = agent
            .post(&url)
            .set("Accept", "application/json, text/event-stream")
            .send_json(init_req)
            .map_err(|e| format!("failed to connect to {url}: {e}"))?;
        let session_id = resp.header("mcp-session-id").map(|s| s.to_string());
        let _ = resp.into_string();
        Ok(Self {
            url,
            agent,
            session_id,
        })
    }

    fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, String> {
        let mut req = self
            .agent
            .post(&self.url)
            .set("Accept", "application/json, text/event-stream");
        if let Some(ref sid) = self.session_id {
            req = req.set("mcp-session-id", sid);
        }
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments
            }
        });
        let resp = req
            .send_json(payload)
            .map_err(|e| format!("MCP tool '{name}' failed: {e}"))?;
        let text = resp
            .into_string()
            .map_err(|e| format!("failed reading MCP response: {e}"))?;
        let envelope = parse_mcp_body(&text)?;
        if let Some(err) = envelope.get("error") {
            return Err(format!("MCP error: {err}"));
        }
        let result = envelope.get("result").cloned().unwrap_or(Value::Null);
        if result.get("isError").and_then(|v| v.as_bool()) == Some(true) {
            let msg = result
                .pointer("/content/0/text")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown tool error");
            return Err(msg.to_string());
        }
        // Unwrap text JSON if present
        if let Some(inner_str) = result.pointer("/content/0/text").and_then(|v| v.as_str()) {
            if let Ok(parsed) = serde_json::from_str::<Value>(inner_str) {
                return Ok(parsed);
            }
            return Ok(json!({ "text": inner_str }));
        }
        Ok(result)
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let mcp_url = resolve_mcp_url(cli.url.as_deref());

    let res = match cli.command {
        Commands::Status => cmd_status(&mcp_url, cli.json),
        Commands::List { group, max } => {
            let g = detect_group_id(group.as_deref(), None);
            cmd_list(&mcp_url, &g, max, cli.json)
        }
        Commands::Search { query, group, max } => {
            let g = detect_group_id(group.as_deref(), None);
            cmd_search(&mcp_url, &g, &query, max, cli.json)
        }
        Commands::Nodes { query, group, max } => {
            let g = detect_group_id(group.as_deref(), None);
            cmd_nodes(&mcp_url, &g, &query, max, cli.json)
        }
        Commands::Add { name, body, group } => {
            let g = detect_group_id(group.as_deref(), None);
            cmd_add(&mcp_url, &g, &name, &body, cli.json)
        }
        Commands::Handoff {
            summary,
            group,
            repo,
        } => {
            let g = detect_group_id(group.as_deref(), repo.as_deref());
            cmd_handoff(&mcp_url, &g, &summary, repo.as_deref(), cli.json)
        }
        Commands::Clear { group, yes } => {
            let g = detect_group_id(Some(&group), None);
            cmd_clear(&mcp_url, &g, yes, cli.json)
        }
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_status(mcp_url: &str, as_json: bool) -> Result<(), String> {
    let health_url = derive_health_url(mcp_url);
    let health: Value = ureq::get(&health_url)
        .timeout(Duration::from_secs(5))
        .call()
        .map_err(|e| format!("health check {health_url} failed: {e}"))?
        .into_json()
        .map_err(|e| format!("invalid health JSON: {e}"))?;

    let client = McpClient::connect(mcp_url.to_string())?;
    let mcp_status = client.call_tool("get_status", json!({}))?;

    let combined = json!({
        "mcp_url": mcp_url,
        "health": health,
        "mcp_status": mcp_status
    });
    if as_json {
        println!("{}", serde_json::to_string_pretty(&combined).unwrap());
    } else {
        println!("URL:    {mcp_url}");
        println!(
            "Health: {}",
            health
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
        );
        println!(
            "MCP:    {}",
            mcp_status
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("ok")
        );
    }
    Ok(())
}

fn cmd_list(mcp_url: &str, group: &str, max: usize, as_json: bool) -> Result<(), String> {
    let client = McpClient::connect(mcp_url.to_string())?;
    let out = client.call_tool(
        "get_episodes",
        json!({ "group_ids": [group], "max_episodes": max }),
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        println!("Group: {group}");
        if let Some(arr) = out.get("episodes").and_then(|v| v.as_array()) {
            if arr.is_empty() {
                println!("(no episodes stored)");
            } else {
                for ep in arr {
                    let name = ep.get("name").and_then(|v| v.as_str()).unwrap_or("unnamed");
                    let ts = ep.get("created_at").and_then(|v| v.as_str()).unwrap_or("");
                    let content = ep
                        .get("content")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .lines()
                        .next()
                        .unwrap_or("");
                    println!("- [{ts}] {name}: {content}");
                }
            }
        } else {
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
        }
    }
    Ok(())
}

fn cmd_search(
    mcp_url: &str,
    group: &str,
    query: &str,
    max: usize,
    as_json: bool,
) -> Result<(), String> {
    let client = McpClient::connect(mcp_url.to_string())?;
    let out = client.call_tool(
        "search_memory_facts",
        json!({ "query": query, "group_ids": [group], "max_facts": max }),
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        println!("Group: {group} | Query: {query}");
        if let Some(arr) = out.get("facts").and_then(|v| v.as_array()) {
            if arr.is_empty() {
                println!("(no matching facts)");
            } else {
                for f in arr {
                    let rel = f.get("name").and_then(|v| v.as_str()).unwrap_or("FACT");
                    let fact = f.get("fact").and_then(|v| v.as_str()).unwrap_or("");
                    let valid = f.get("valid_at").and_then(|v| v.as_str()).unwrap_or("");
                    println!("- [{rel}] {fact} (valid_at: {valid})");
                }
            }
        } else {
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
        }
    }
    Ok(())
}

fn cmd_nodes(
    mcp_url: &str,
    group: &str,
    query: &str,
    max: usize,
    as_json: bool,
) -> Result<(), String> {
    let client = McpClient::connect(mcp_url.to_string())?;
    let out = client.call_tool(
        "search_nodes",
        json!({ "query": query, "group_ids": [group], "max_nodes": max }),
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        println!("Group: {group} | Query: {query}");
        if let Some(arr) = out.get("nodes").and_then(|v| v.as_array()) {
            if arr.is_empty() {
                println!("(no matching nodes)");
            } else {
                for n in arr {
                    let name = n.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let summary = n.get("summary").and_then(|v| v.as_str()).unwrap_or("");
                    println!("- {name}: {summary}");
                }
            }
        } else {
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
        }
    }
    Ok(())
}

fn cmd_add(
    mcp_url: &str,
    group: &str,
    name: &str,
    body: &str,
    as_json: bool,
) -> Result<(), String> {
    let client = McpClient::connect(mcp_url.to_string())?;
    let out = client.call_tool(
        "add_memory",
        json!({
            "name": name,
            "episode_body": body,
            "group_id": group,
            "source": "text"
        }),
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        println!(
            "{}",
            out.get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("Episode queued.")
        );
    }
    Ok(())
}

fn cmd_handoff(
    mcp_url: &str,
    group: &str,
    summary: &str,
    repo: Option<&Path>,
    as_json: bool,
) -> Result<(), String> {
    let cwd = repo
        .map(|p| p.to_path_buf())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let branch = run_git(&cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .unwrap_or_else(|| "unknown".to_string());
    let commits = run_git(&cwd, &["log", "-n", "5", "--oneline"]).unwrap_or_default();
    let dirty = run_git(&cwd, &["status", "--short"]).unwrap_or_default();

    let mut body =
        format!("Cross-agent handoff for repo '{group}' (branch: {branch}).\nSummary: {summary}\n");
    if !commits.is_empty() {
        body.push_str("\nRecent commits:\n");
        body.push_str(&commits);
        body.push('\n');
    }
    if !dirty.is_empty() {
        body.push_str("\nUncommitted files:\n");
        body.push_str(&dirty);
        body.push('\n');
    }

    let name = format!("handoff-{group}-{branch}");
    cmd_add(mcp_url, group, &name, &body, as_json)
}

fn cmd_clear(mcp_url: &str, group: &str, yes: bool, as_json: bool) -> Result<(), String> {
    if !yes {
        return Err(format!(
            "refusing to clear group '{group}' without --yes confirmation"
        ));
    }
    let client = McpClient::connect(mcp_url.to_string())?;
    let out = client.call_tool("clear_graph", json!({ "group_ids": [group] }))?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        println!(
            "{}",
            out.get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("Cleared.")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_health_url() {
        assert_eq!(
            derive_health_url("http://100.116.31.117:8000/mcp"),
            "http://100.116.31.117:8000/health"
        );
    }

    #[test]
    fn parses_sse_mcp_payload() {
        let sse =
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"ok\":true}}\n\n";
        let v = parse_mcp_body(sse).unwrap();
        assert_eq!(v["result"]["ok"], true);
    }

    #[test]
    fn health_url_is_appended_when_the_url_has_no_mcp_suffix() {
        assert_eq!(derive_health_url("http://host:1"), "http://host:1/health");
    }

    #[test]
    fn parses_plain_json_payload() {
        let v = parse_mcp_body(" {\"result\":{\"ok\":true}}\n").unwrap();
        assert_eq!(v["result"]["ok"], true);
    }

    #[test]
    fn sse_uses_the_last_json_event_and_skips_other_data() {
        let sse = "data: {\"id\":1}\n\ndata: {\"id\":2}\n\ndata: [DONE]\n\n";
        assert_eq!(parse_mcp_body(sse).unwrap()["id"], 2);
    }

    #[test]
    fn rejects_bodies_without_valid_json() {
        for (body, reason) in [
            ("<html>", "unexpected MCP response: <html>"),
            ("{oops", "invalid JSON"),
            ("data: {oops", "invalid SSE JSON"),
        ] {
            let err = parse_mcp_body(body).unwrap_err();
            assert!(err.starts_with(reason), "{err}");
        }
    }

    #[test]
    fn group_id_is_lowercased_or_global_when_the_folder_has_no_name() {
        assert_eq!(detect_group_id(Some("DotFiles"), None), "dotfiles");
        assert_eq!(detect_group_id(None, Some(Path::new("/"))), "global");
    }
}
