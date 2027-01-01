use std::process::Command;

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_agent-overnight"))
        .args(args)
        .output()
        .expect("failed to run agent-overnight")
}

#[test]
fn dry_run_prints_all_agent_flags_without_prompt() {
    let out = run(&[
        "--task",
        "Demo Task",
        "--prompt",
        "SECRET_PROMPT_BODY",
        "--agent",
        "codex",
        "--sandbox",
        "strict",
        "--extra-arg",
        "--full-auto",
        "--dry-run",
    ]);
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines.contains(&"[dry-run] Task:    demo-task"), "{stdout}");
    assert!(
        lines.contains(&"[dry-run] Agent:   codex exec --sandbox strict --full-auto"),
        "{stdout}"
    );
    assert!(
        lines.contains(&"[dry-run] Mode:    smart-worktree"),
        "{stdout}"
    );
    assert!(!stdout.contains("SECRET_PROMPT_BODY"), "{stdout}");
}

#[test]
fn dry_run_supports_grok_defaults_and_in_place_mode() {
    let out = run(&[
        "--task",
        "audit",
        "--prompt",
        "check repo",
        "--agent",
        "grok",
        "--in-place",
        "--dry-run",
    ]);
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(
        lines.contains(&"[dry-run] Agent:   grok --sandbox workspace -p"),
        "{stdout}"
    );
    assert!(lines.contains(&"[dry-run] Mode:    in-place"), "{stdout}");
}

#[test]
fn remote_dry_run_forwards_agent_sandbox_and_extra_args() {
    let out = run(&[
        "--task",
        "nightly",
        "--prompt",
        "run checks",
        "--agent",
        "grok",
        "--sandbox",
        "strict",
        "--extra-arg",
        "--model",
        "--extra-arg",
        "grok-4",
        "--remote",
        "user@vm",
        "--remote-dir",
        "/srv/repo",
        "--dry-run",
    ]);
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout
            .contains("[dry-run] Would upload prompt to user@vm:/tmp/overnight-nightly.prompt.md"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "[dry-run] Would run via ssh user@vm: tmux new-session -d -s 'overnight-nightly'"
        ),
        "{stdout}"
    );
    assert!(stdout.contains("--agent grok"), "{stdout}");
    assert!(stdout.contains("--sandbox '\\''strict'\\''"), "{stdout}");
    assert!(stdout.contains("--extra-arg '\\''--model'\\''"), "{stdout}");
    assert!(stdout.contains("--extra-arg '\\''grok-4'\\''"), "{stdout}");
}

#[test]
fn remote_without_remote_dir_fails() {
    let out = run(&[
        "--task",
        "nightly",
        "--prompt",
        "run checks",
        "--remote",
        "user@vm",
        "--dry-run",
    ]);
    assert!(!out.status.success(), "{out:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("--remote-dir is required when using --remote"),
        "{stderr}"
    );
}

#[test]
fn missing_prompt_fails() {
    let out = run(&["--task", "nightly", "--dry-run"]);
    assert!(!out.status.success(), "{out:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stderr.contains("provide either --prompt-file or --prompt"),
        "{stderr}"
    );
}
