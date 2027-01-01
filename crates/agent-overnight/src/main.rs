use clap::{Parser, ValueEnum};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(ValueEnum, Clone, Debug)]
enum AgentKind {
    Claude,
    Opencode,
    Codex,
    Gemini,
}

#[derive(Parser, Debug)]
#[command(
    name = "agent-overnight",
    version,
    about = "Run unattended coding tasks with opt-in smart-worktree isolation and structured morning reports"
)]
struct Cli {
    /// Short task slug (used for worktree/branch/tmux session/report naming)
    #[arg(long)]
    task: String,

    /// Path to a markdown/text prompt file
    #[arg(long, conflicts_with = "prompt")]
    prompt_file: Option<PathBuf>,

    /// Inline prompt text
    #[arg(long, conflicts_with = "prompt_file")]
    prompt: Option<String>,

    /// Target coding agent CLI
    #[arg(long, value_enum, default_value = "claude")]
    agent: AgentKind,

    /// Target repository directory (defaults to current working directory)
    #[arg(long)]
    repo: Option<PathBuf>,

    /// Output path for the generated morning report markdown file
    #[arg(long)]
    report: Option<PathBuf>,

    /// Always stay in-place instead of calling smart-worktree
    #[arg(long)]
    in_place: bool,

    /// Force creating an isolated worktree even if repo is clean
    #[arg(long)]
    force_worktree: bool,

    /// Optional SSH target (e.g. dnhess@agent-vm) to launch detached inside tmux so your local PC can sleep
    #[arg(long)]
    remote: Option<String>,

    /// Remote repository directory (required when using --remote)
    #[arg(long)]
    remote_dir: Option<String>,

    /// Record a concise milestone episode to Graphiti via agent-mem on completion
    #[arg(long)]
    record_memory: bool,

    /// Print the execution plan without running the agent
    #[arg(long)]
    dry_run: bool,
}

fn sanitize_slug(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = s.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "overnight".to_string()
    } else {
        trimmed
    }
}

fn build_agent_invocation(agent: &AgentKind, prompt: &str) -> (&'static str, Vec<String>) {
    match agent {
        AgentKind::Claude => ("claude", vec!["-p".into(), prompt.into()]),
        AgentKind::Opencode => {
            #[cfg(windows)]
            {
                ("opencode.cmd", vec!["run".into(), prompt.into()])
            }
            #[cfg(not(windows))]
            {
                ("opencode", vec!["run".into(), prompt.into()])
            }
        }
        AgentKind::Codex => ("codex", vec!["exec".into(), prompt.into()]),
        AgentKind::Gemini => {
            #[cfg(windows)]
            {
                ("gemini.cmd", vec!["-p".into(), prompt.into()])
            }
            #[cfg(not(windows))]
            {
                ("gemini", vec!["-p".into(), prompt.into()])
            }
        }
    }
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// `owner_pid` must outlive the agent run, or smart-worktree treats the lock as stale.
fn acquire_args(slug: &str, owner_pid: u32, force: bool) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "acquire".into(),
        format!("--task={slug}"),
        format!("--pid={owner_pid}"),
        "--json".into(),
    ];
    if force {
        args.push("--force-worktree".into());
    }
    args
}

fn release_args(slug: &str, owner_pid: u32) -> [String; 3] {
    [
        "release".into(),
        format!("--task={slug}"),
        format!("--pid={owner_pid}"),
    ]
}

fn acquire_worktree(
    repo: &Path,
    slug: &str,
    force: bool,
) -> Result<(PathBuf, Option<String>), String> {
    let out = Command::new("smart-worktree")
        .args(acquire_args(slug, std::process::id(), force))
        .current_dir(repo)
        .output()
        .map_err(|e| format!("failed to run smart-worktree: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let val: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("invalid smart-worktree JSON: {e}"))?;
    let path = val
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing path in smart-worktree output".to_string())?;
    let branch = val
        .get("branch")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    Ok((PathBuf::from(path), branch))
}

fn git_diff_stat(dir: &Path) -> String {
    Command::new("git")
        .args(["diff", "--stat"])
        .current_dir(dir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// Writes the morning report, or says why it could not.
fn write_report(path: &Path, report: &str) -> bool {
    match fs::write(path, report) {
        Ok(()) => {
            println!("[agent-overnight] Wrote report to {}", path.display());
            true
        }
        Err(e) => {
            eprintln!("Error writing report '{}': {e}", path.display());
            false
        }
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn run_remote(cli: &Cli, slug: &str, prompt: &str) -> Result<(), String> {
    let remote = cli.remote.as_deref().unwrap();
    let remote_dir = cli
        .remote_dir
        .as_deref()
        .ok_or_else(|| "--remote-dir is required when using --remote".to_string())?;
    let session_name = format!("overnight-{slug}");
    let remote_prompt = format!("/tmp/overnight-{slug}.prompt.md");
    let remote_report = format!("{remote_dir}/{slug}-morning-report.md");

    let agent_flag = match cli.agent {
        AgentKind::Claude => "claude",
        AgentKind::Opencode => "opencode",
        AgentKind::Codex => "codex",
        AgentKind::Gemini => "gemini",
    };

    let mut inner = format!(
        "export PATH=\"$HOME/.local/bin:$HOME/.opencode/bin:$PATH\" && cd {} && agent-overnight --task {} --prompt-file {} --agent {} --report {}",
        shell_quote(remote_dir),
        shell_quote(slug),
        shell_quote(&remote_prompt),
        agent_flag,
        shell_quote(&remote_report)
    );
    if cli.in_place {
        inner.push_str(" --in-place");
    }
    if cli.force_worktree {
        inner.push_str(" --force-worktree");
    }
    if cli.record_memory {
        inner.push_str(" --record-memory");
    }

    let tmux_cmd = format!(
        "tmux new-session -d -s {} {}",
        shell_quote(&session_name),
        shell_quote(&inner)
    );

    if cli.dry_run {
        println!("[dry-run] Would upload prompt to {remote}:{remote_prompt}");
        println!("[dry-run] Would run via ssh {remote}: {tmux_cmd}");
        return Ok(());
    }

    // Upload prompt over ssh stdin
    let mut upload = Command::new("ssh")
        .args([remote, &format!("cat > {}", shell_quote(&remote_prompt))])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn ssh upload: {e}"))?;
    {
        use std::io::Write;
        if let Some(mut stdin) = upload.stdin.take() {
            stdin
                .write_all(prompt.as_bytes())
                .map_err(|e| format!("failed writing prompt over ssh: {e}"))?;
        }
    }
    let up_status = upload.wait().map_err(|e| e.to_string())?;
    if !up_status.success() {
        return Err("failed uploading prompt to remote host".into());
    }

    let launch = Command::new("ssh")
        .args([remote, &tmux_cmd])
        .output()
        .map_err(|e| format!("failed launching remote tmux session: {e}"))?;
    if !launch.status.success() {
        return Err(String::from_utf8_lossy(&launch.stderr).trim().to_string());
    }

    println!("Launched detached remote run on {remote}");
    println!("  tmux session: {session_name}");
    println!("  attach:       ssh -t {remote} \"tmux attach -t {session_name}\"");
    println!("  report path:  {remote}:{remote_report}");
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let slug = sanitize_slug(&cli.task);

    let prompt = match (&cli.prompt_file, &cli.prompt) {
        (Some(p), None) => match fs::read_to_string(p) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Error reading prompt file '{}': {e}", p.display());
                return ExitCode::FAILURE;
            }
        },
        (None, Some(s)) => s.clone(),
        _ => {
            eprintln!("Error: provide either --prompt-file or --prompt");
            return ExitCode::FAILURE;
        }
    };

    if cli.remote.is_some() {
        return match run_remote(&cli, &slug, &prompt) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("Error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    let base_repo = cli
        .repo
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let report_path = cli
        .report
        .clone()
        .unwrap_or_else(|| base_repo.join(format!("{slug}-morning-report.md")));

    let (program, args) = build_agent_invocation(&cli.agent, &prompt);

    if cli.dry_run {
        println!("[dry-run] Task:    {slug}");
        println!("[dry-run] Repo:    {}", base_repo.display());
        println!("[dry-run] Agent:   {program} {}", args[0]);
        println!(
            "[dry-run] Mode:    {}",
            if cli.in_place {
                "in-place"
            } else {
                "smart-worktree"
            }
        );
        println!("[dry-run] Report:  {}", report_path.display());
        return ExitCode::SUCCESS;
    }

    let (workdir, branch, acquired_lock) = if cli.in_place {
        (base_repo.clone(), None, false)
    } else {
        match acquire_worktree(&base_repo, &slug, cli.force_worktree) {
            Ok((p, b)) => (p, b, true),
            Err(e) => {
                eprintln!("[agent-overnight] could not get a folder to work in: {e}");
                eprintln!("[agent-overnight] use --in-place to run without a lock");
                let report = format!(
                    "# Overnight Report: {slug}\n\n\
                     The agent did not run, because it could not get a folder to work in.\n\n\
                     ## Reason\n\n```text\n{e}\n```\n"
                );
                write_report(&report_path, &report);
                return ExitCode::FAILURE;
            }
        }
    };

    let started = now_unix();
    println!(
        "[agent-overnight] Running '{slug}' with {program} in {}...",
        workdir.display()
    );
    let output = Command::new(program)
        .args(&args)
        .current_dir(&workdir)
        .output();
    let finished = now_unix();

    if acquired_lock {
        let _ = Command::new("smart-worktree")
            .args(release_args(&slug, std::process::id()))
            .current_dir(&base_repo)
            .output();
    }

    let (exit_code, stdout, stderr) = match output {
        Ok(o) => (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).to_string(),
            String::from_utf8_lossy(&o.stderr).to_string(),
        ),
        Err(e) => (
            -1,
            String::new(),
            format!("failed to execute {program}: {e}"),
        ),
    };

    let diff_stat = git_diff_stat(&workdir);
    let report = format!(
        "# Overnight Report: {slug}\n\n\
         - **Agent:** `{program}`\n\
         - **Directory:** `{}`\n\
         - **Branch:** `{}`\n\
         - **Exit Code:** `{exit_code}`\n\
         - **Duration:** `{}s`\n\n\
         ## Git Diff Summary\n\n```text\n{}\n```\n\n\
         ## Agent Output\n\n{}\n\n\
         ## Stderr\n\n```text\n{}\n```\n",
        workdir.display(),
        branch.as_deref().unwrap_or("(in-place)"),
        finished.saturating_sub(started),
        if diff_stat.is_empty() {
            "(no diff)"
        } else {
            &diff_stat
        },
        stdout.trim(),
        stderr.trim()
    );

    if !write_report(&report_path, &report) {
        return ExitCode::FAILURE;
    }

    if cli.record_memory {
        let summary = format!(
            "Overnight task '{slug}' finished with exit code {exit_code} in {}s. Report: {}. Diff: {}",
            finished.saturating_sub(started),
            report_path.display(),
            if diff_stat.is_empty() { "none" } else { diff_stat.lines().last().unwrap_or("changes") }
        );
        let _ = Command::new("agent-mem")
            .args([
                "add",
                "--name",
                &format!("overnight-{slug}"),
                "--body",
                &summary,
            ])
            .current_dir(&base_repo)
            .output();
    }

    if exit_code == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_agent_invocations() {
        let (p, a) = build_agent_invocation(&AgentKind::Claude, "hello");
        assert_eq!(p, "claude");
        assert_eq!(a, vec!["-p", "hello"]);

        let (p2, a2) = build_agent_invocation(&AgentKind::Codex, "hello");
        assert_eq!(p2, "codex");
        assert_eq!(a2, vec!["exec", "hello"]);
    }

    #[test]
    fn acquires_lock_for_the_given_owner() {
        assert_eq!(
            acquire_args("fix", 42, false),
            ["acquire", "--task=fix", "--pid=42", "--json"]
        );
        assert_eq!(
            acquire_args("fix", 42, true).last().map(String::as_str),
            Some("--force-worktree")
        );
    }

    #[test]
    fn quotes_shell_safely() {
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }
}
