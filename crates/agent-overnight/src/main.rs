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
    Grok,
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

    /// OS sandbox profile/mode to pass to supported agents (e.g. workspace-write for codex, strict/workspace for grok, enabled for gemini)
    #[arg(long)]
    sandbox: Option<String>,

    /// Additional arguments passed through to the agent CLI before the prompt (repeatable)
    #[arg(long = "extra-arg", allow_hyphen_values = true)]
    extra_args: Vec<String>,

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

fn build_agent_invocation(
    agent: &AgentKind,
    prompt: &str,
    sandbox: Option<&str>,
    extra_args: &[String],
) -> (&'static str, Vec<String>) {
    let mut args = Vec::new();
    match agent {
        AgentKind::Claude => {
            args.extend(extra_args.iter().cloned());
            args.push("-p".into());
            args.push(prompt.into());
            ("claude", args)
        }
        AgentKind::Opencode => {
            args.push("run".into());
            args.extend(extra_args.iter().cloned());
            args.push(prompt.into());
            #[cfg(windows)]
            let bin = "opencode.cmd";
            #[cfg(not(windows))]
            let bin = "opencode";
            (bin, args)
        }
        AgentKind::Codex => {
            args.push("exec".into());
            args.push("--sandbox".into());
            args.push(sandbox.unwrap_or("workspace-write").into());
            args.extend(extra_args.iter().cloned());
            args.push(prompt.into());
            ("codex", args)
        }
        AgentKind::Gemini => {
            if let Some(mode) = sandbox {
                if mode != "off" && mode != "false" {
                    args.push("--sandbox".into());
                }
            }
            args.extend(extra_args.iter().cloned());
            args.push("-p".into());
            args.push(prompt.into());
            #[cfg(windows)]
            let bin = "gemini.cmd";
            #[cfg(not(windows))]
            let bin = "gemini";
            (bin, args)
        }
        AgentKind::Grok => {
            args.push("--sandbox".into());
            args.push(sandbox.unwrap_or("workspace").into());
            args.extend(extra_args.iter().cloned());
            args.push("-p".into());
            args.push(prompt.into());
            ("grok", args)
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

fn build_remote_inner_cmd(
    cli: &Cli,
    slug: &str,
    remote_dir: &str,
    remote_prompt: &str,
    remote_report: &str,
) -> String {
    let agent_flag = match cli.agent {
        AgentKind::Claude => "claude",
        AgentKind::Opencode => "opencode",
        AgentKind::Codex => "codex",
        AgentKind::Gemini => "gemini",
        AgentKind::Grok => "grok",
    };

    let mut inner = format!(
        "export PATH=\"$HOME/.local/bin:$HOME/.opencode/bin:$PATH\" && cd {} && agent-overnight --task {} --prompt-file {} --agent {} --report {}",
        shell_quote(remote_dir),
        shell_quote(slug),
        shell_quote(remote_prompt),
        agent_flag,
        shell_quote(remote_report)
    );
    if let Some(ref sandbox) = cli.sandbox {
        inner.push_str(&format!(" --sandbox {}", shell_quote(sandbox)));
    }
    for extra in &cli.extra_args {
        inner.push_str(&format!(" --extra-arg {}", shell_quote(extra)));
    }
    if cli.in_place {
        inner.push_str(" --in-place");
    }
    if cli.force_worktree {
        inner.push_str(" --force-worktree");
    }
    if cli.record_memory {
        inner.push_str(" --record-memory");
    }
    inner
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

    let inner = build_remote_inner_cmd(cli, slug, remote_dir, &remote_prompt, &remote_report);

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

    let (program, args) =
        build_agent_invocation(&cli.agent, &prompt, cli.sandbox.as_deref(), &cli.extra_args);

    if cli.dry_run {
        let flags = args
            .split_last()
            .map(|(_, flags)| flags.join(" "))
            .unwrap_or_default();
        println!("[dry-run] Task:    {slug}");
        println!("[dry-run] Repo:    {}", base_repo.display());
        println!("[dry-run] Agent:   {program} {flags}");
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

    fn test_cli(agent: AgentKind) -> Cli {
        Cli {
            task: "demo".into(),
            prompt_file: None,
            prompt: Some("hello".into()),
            agent,
            sandbox: None,
            extra_args: Vec::new(),
            repo: None,
            report: None,
            in_place: false,
            force_worktree: false,
            remote: None,
            remote_dir: None,
            record_memory: false,
            dry_run: true,
        }
    }

    #[test]
    fn builds_agent_invocations() {
        let extra = vec!["--model".into(), "fast".into()];

        let (p, a) = build_agent_invocation(&AgentKind::Claude, "hello", Some("ignored"), &[]);
        assert_eq!(p, "claude");
        assert_eq!(a, vec!["-p", "hello"]);
        let (_, a) = build_agent_invocation(&AgentKind::Claude, "hello", None, &extra);
        assert_eq!(a, vec!["--model", "fast", "-p", "hello"]);

        let (p, a) = build_agent_invocation(&AgentKind::Opencode, "hello", None, &extra);
        assert_eq!(
            p,
            if cfg!(windows) {
                "opencode.cmd"
            } else {
                "opencode"
            }
        );
        assert_eq!(a, vec!["run", "--model", "fast", "hello"]);

        let (p, a) = build_agent_invocation(&AgentKind::Codex, "hello", None, &[]);
        assert_eq!(p, "codex");
        assert_eq!(a, vec!["exec", "--sandbox", "workspace-write", "hello"]);
        let (_, a) = build_agent_invocation(&AgentKind::Codex, "hello", Some("read-only"), &extra);
        assert_eq!(
            a,
            vec!["exec", "--sandbox", "read-only", "--model", "fast", "hello"]
        );

        let (p, a) = build_agent_invocation(&AgentKind::Gemini, "hello", None, &[]);
        assert_eq!(
            p,
            if cfg!(windows) {
                "gemini.cmd"
            } else {
                "gemini"
            }
        );
        assert_eq!(a, vec!["-p", "hello"]);
        let (_, a) = build_agent_invocation(&AgentKind::Gemini, "hello", Some("off"), &[]);
        assert_eq!(a, vec!["-p", "hello"]);
        let (_, a) = build_agent_invocation(&AgentKind::Gemini, "hello", Some("false"), &[]);
        assert_eq!(a, vec!["-p", "hello"]);
        let (_, a) = build_agent_invocation(&AgentKind::Gemini, "hello", Some("on"), &extra);
        assert_eq!(a, vec!["--sandbox", "--model", "fast", "-p", "hello"]);

        let (p, a) = build_agent_invocation(&AgentKind::Grok, "hello", None, &[]);
        assert_eq!(p, "grok");
        assert_eq!(a, vec!["--sandbox", "workspace", "-p", "hello"]);
        let (_, a) = build_agent_invocation(&AgentKind::Grok, "hello", Some("strict"), &extra);
        assert_eq!(
            a,
            vec!["--sandbox", "strict", "--model", "fast", "-p", "hello"]
        );
    }

    #[test]
    fn builds_remote_inner_cmd_with_all_agents_and_forwarded_flags() {
        for (agent, flag) in [
            (AgentKind::Claude, "claude"),
            (AgentKind::Opencode, "opencode"),
            (AgentKind::Codex, "codex"),
            (AgentKind::Gemini, "gemini"),
            (AgentKind::Grok, "grok"),
        ] {
            let cli = test_cli(agent);
            let cmd = build_remote_inner_cmd(
                &cli,
                "my-task",
                "/srv/repo",
                "/tmp/overnight-my-task.prompt.md",
                "/srv/repo/my-task-morning-report.md",
            );
            assert_eq!(
                cmd,
                format!(
                    "export PATH=\"$HOME/.local/bin:$HOME/.opencode/bin:$PATH\" && cd '/srv/repo' && agent-overnight --task 'my-task' --prompt-file '/tmp/overnight-my-task.prompt.md' --agent {flag} --report '/srv/repo/my-task-morning-report.md'"
                )
            );
        }

        let mut cli = test_cli(AgentKind::Grok);
        cli.sandbox = Some("strict".into());
        cli.extra_args = vec!["--model".into(), "grok-4's".into()];
        cli.in_place = true;
        cli.force_worktree = true;
        cli.record_memory = true;
        let cmd = build_remote_inner_cmd(
            &cli,
            "audit",
            "/srv/repo",
            "/tmp/p.md",
            "/srv/repo/report.md",
        );
        assert!(
            cmd.ends_with(
                " --agent grok --report '/srv/repo/report.md' --sandbox 'strict' --extra-arg '--model' --extra-arg 'grok-4'\\''s' --in-place --force-worktree --record-memory"
            ),
            "{cmd}"
        );
    }

    #[test]
    fn run_remote_requires_remote_dir_and_supports_dry_run() {
        let mut cli = test_cli(AgentKind::Grok);
        cli.remote = Some("user@vm".into());
        assert_eq!(
            run_remote(&cli, "demo", "hi"),
            Err("--remote-dir is required when using --remote".into())
        );

        cli.remote_dir = Some("/srv/repo".into());
        assert_eq!(run_remote(&cli, "demo", "hi"), Ok(()));
    }

    #[test]
    fn parses_grok_sandbox_and_hyphenated_extra_args() {
        let cli = Cli::try_parse_from([
            "agent-overnight",
            "--task",
            "t",
            "--prompt",
            "hi",
            "--agent",
            "grok",
            "--sandbox",
            "strict",
            "--extra-arg",
            "--model",
            "--extra-arg",
            "grok-4",
        ])
        .unwrap();
        assert!(matches!(cli.agent, AgentKind::Grok));
        assert_eq!(cli.sandbox.as_deref(), Some("strict"));
        assert_eq!(cli.extra_args, vec!["--model", "grok-4"]);
    }

    #[test]
    fn sanitizes_task_slugs() {
        assert_eq!(sanitize_slug("Fix Auth / OAuth2!"), "fix-auth---oauth2");
        assert_eq!(sanitize_slug("  ---My_Task_1---  "), "my_task_1");
        assert_eq!(sanitize_slug("!!!"), "overnight");
        assert_eq!(sanitize_slug(""), "overnight");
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
