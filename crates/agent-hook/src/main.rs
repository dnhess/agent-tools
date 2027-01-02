//! Runs before a coding agent uses a tool. It stays silent, or refuses with exit code 2 and
//! says what to do instead. Claude Code, Codex, Grok and Gemini CLI all read that the same way.
//!
//! Any other failure exits with 1, which lets the agent carry on. So this takes no arguments
//! and has no usage errors: those conventionally exit with 2 and would block every command.

mod shell;

use serde_json::Value;
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const REFUSE: u8 = 2;

/// Exit code of `smart-worktree claim` when another session is editing.
const CLAIM_REFUSED: i32 = 3;

/// Ids of the session an agent's shell belongs to. An agent started from there inherits them.
const SESSION_VARIABLES: [&str; 2] = ["CLAUDE_CODE_SESSION_ID", "CODEX_THREAD_ID"];

fn main() -> ExitCode {
    if let Some(arg) = std::env::args().nth(1) {
        if arg == "--version" || arg == "-V" {
            println!("agent-hook {}", env!("CARGO_PKG_VERSION"));
        } else {
            println!(
                "agent-hook reads a hook event as JSON from its input and takes no arguments."
            );
        }
        return ExitCode::SUCCESS;
    }
    if std::env::var("AGENT_HOOK").is_ok_and(|value| value == "off") {
        return ExitCode::SUCCESS;
    }
    let mut input = String::new();
    let event = std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|e| e.to_string())
        .and_then(|_| serde_json::from_str(&input).map_err(|e| e.to_string()));
    let answer = match event {
        Ok(event) => handle(&event),
        Err(e) => Err(format!("could not read the event: {e}")),
    };
    match answer {
        Ok(None) => ExitCode::SUCCESS,
        Ok(Some(refusal)) => {
            eprintln!("agent-hook: {refusal}");
            ExitCode::from(REFUSE)
        }
        Err(e) => {
            eprintln!("agent-hook did not check this: {e}");
            ExitCode::FAILURE
        }
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// Returns the reason to refuse, if there is one.
fn handle(event: &Value) -> Result<Option<String>, String> {
    let session = text(event, "session_id");
    let cwd = Path::new(text(event, "cwd"));
    match text(event, "hook_event_name") {
        "SessionEnd" if !session.is_empty() => end_session(session, cwd).map(|()| None),
        "PreToolUse" | "BeforeTool" => {
            let edited = edited_files(event);
            if edited.is_empty() {
                Ok(check_command(event, cwd))
            } else {
                claim(session, cwd, &edited)
            }
        }
        _ => Ok(None),
    }
}

/// The files an editing tool is about to change. Empty for any other tool.
fn edited_files(event: &Value) -> Vec<String> {
    let input = &event["tool_input"];
    match text(event, "tool_name") {
        // Codex gives its patch where other tools have a command.
        "apply_patch" => patched_files(text(input, "command")),
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "search_replace" | "StrReplace"
        | "EditNotebook" | "replace" | "write_file" => {
            let keys = ["file_path", "notebook_path", "path", "target_notebook"];
            let path = text(event, "resolvedPath");
            std::iter::once(path)
                .chain(keys.iter().map(|key| text(input, key)))
                .find(|path| !path.is_empty())
                .map(String::from)
                .into_iter()
                .collect()
        }
        _ => Vec::new(),
    }
}

fn patched_files(patch: &str) -> Vec<String> {
    let markers = ["Add File: ", "Update File: ", "Delete File: ", "Move to: "];
    patch
        .lines()
        .filter_map(|line| line.strip_prefix("*** "))
        .filter_map(|line| markers.iter().find_map(|marker| line.strip_prefix(marker)))
        .map(|path| path.trim().to_string())
        .collect()
}

/// Claims the checkouts these files are in, or says who else is editing there.
fn claim(session: &str, cwd: &Path, files: &[String]) -> Result<Option<String>, String> {
    if session.is_empty() {
        return Err("the event names no session".to_string());
    }
    let mut args = vec!["claim".to_string(), format!("--session={session}")];
    let inherited = SESSION_VARIABLES.map(|name| std::env::var(name).unwrap_or_default());
    for id in inherited.iter().filter(|id| !id.is_empty()) {
        if id != session {
            args.push(format!("--session={id}"));
        }
    }
    // Claude Code gives its process id, which belongs to this session only if the ids match.
    if inherited[0] == session {
        if let Some(pid) = std::env::var("CLAUDE_PID")
            .ok()
            .and_then(|pid| pid.parse::<u32>().ok())
        {
            args.push(format!("--pid={pid}"));
        }
    }
    // Files in one folder are in one checkout, so name each folder once.
    let folders: BTreeSet<PathBuf> = files
        .iter()
        .map(|file| cwd.join(file))
        .map(|file| file.parent().unwrap_or(&file).to_path_buf())
        .collect();
    let mut claim = Command::new("smart-worktree");
    claim.args(&args);
    for folder in folders {
        claim.arg("--path").arg(folder);
    }
    let out = claim
        .output()
        .map_err(|e| format!("failed to run smart-worktree: {e}"))?;
    let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
    match out.status.code() {
        Some(0) => Ok(None),
        Some(CLAIM_REFUSED) => Ok(Some(said)),
        _ => Err(format!("smart-worktree claim failed: {said}")),
    }
}

fn end_session(session: &str, cwd: &Path) -> Result<(), String> {
    let out = Command::new("smart-worktree")
        .args(["release", "--session", session])
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to run smart-worktree: {e}"))?;
    let said = String::from_utf8_lossy(&out.stderr);
    if out.status.success() || said.contains("not a git repository") {
        return Ok(());
    }
    Err(format!("smart-worktree release failed: {}", said.trim()))
}

/// Whether a command sets AGENT_HOOK to off, and whether that lasts for the ones after it.
fn turns_off(words: &[String]) -> (bool, bool) {
    let before_program = |word: &&String| word.contains('=') || *word == "export" || *word == "env";
    let settings: Vec<_> = words.iter().take_while(before_program).collect();
    let is_set = settings.iter().any(|word| *word == "AGENT_HOOK=off");
    // PowerShell allows spaces around the `=`.
    let is_set_there = words.concat().eq_ignore_ascii_case("$env:AGENT_HOOK=off");
    let lasts = is_set_there || (is_set && settings.len() == words.len());
    (is_set, lasts)
}

/// Refuses shell commands that have a safer replacement.
fn check_command(event: &Value, cwd: &Path) -> Option<String> {
    let command = text(&event["tool_input"], "command");
    // Test repositories are made in the temporary folder.
    if cwd.starts_with(std::env::temp_dir()) {
        return None;
    }
    let tool = text(event, "tool_name");
    for words in shell::commands(command, tool == "PowerShell") {
        let (is_off, stays_off) = turns_off(&words);
        if stays_off {
            return None;
        }
        if is_off {
            continue;
        }
        let Some((program, args)) = shell::program(&words) else {
            continue;
        };
        let options = ["-C", "-c", "--git-dir", "--work-tree", "--namespace"];
        let args = shell::subcommand(args, &options);
        let asks_for_help = args.iter().any(|arg| arg == "-h" || arg == "--help");
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        let adds = match program.as_str() {
            "git" => words.starts_with(&["worktree", "add"]),
            // What is left of `git -C $(pwd) worktree add`, which is split at the brackets.
            "worktree" => words.starts_with(&["add"]),
            _ => false,
        };
        if adds && !asks_for_help {
            let off = match tool {
                "PowerShell" => "$env:AGENT_HOOK='off'; git worktree add ...",
                _ => "AGENT_HOOK=off git worktree add ...",
            };
            return Some(format!(
                "use smart-worktree instead of `git worktree add`. It locks the folder for you, \
                 prints it, and can clean it up safely later.\n\
                 - To review or test a commit: \
                 smart-worktree acquire --task <name> --detach --from <commit>\n\
                 - To work on a branch: \
                 smart-worktree acquire --task <name> --branch <branch> --from <commit>\n\
                 - When you're done: smart-worktree release --task <name>\n\
                 Only for a throwaway test repository, run: {off}"
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn refuses(tool: &str, command: &str) -> bool {
        let event = json!({
            "hook_event_name": "PreToolUse", "tool_name": tool, "session_id": "s",
            "cwd": "/repo", "tool_input": {"command": command},
        });
        handle(&event).unwrap().is_some()
    }

    #[test]
    fn refuses_to_add_a_worktree_with_git() {
        for command in [
            "git worktree add ../x",
            "cd /repo && git -C . worktree add --detach ../x HEAD",
            "GIT_TRACE=1 rtk git --no-pager -c a=b worktree add x",
            "rtk proxy git worktree add x",
            "echo AGENT_HOOK=off; git worktree add x",
            "$env:AGENT_HOOK = 'on'; git worktree add x",
            "AGENT_HOOK=off git worktree add x; git worktree add y",
            "git -C $(pwd) worktree add x",
            "echo $((1 << 2)); ((a = b << 2))\ngit worktree add x",
            "x=$(git worktree add y)",
            "if true; then git worktree add x; fi",
            "cat <<EOF\ntext\nEOF\ngit worktree add x",
            "git worktree list\n\"C:/Program Files/Git/cmd/git.exe\" worktree add x",
        ] {
            assert!(refuses("Bash", command), "{command}");
        }
        for command in [
            "& 'C:\\git\\git.exe' worktree add x",
            "& \"C:\\Program Files\\git.exe\" worktree add x",
            "git worktree `\r\n  add x",
            "$out = git worktree add x 2>&1",
            "ls \"C:\\\"; git worktree add x",
        ] {
            assert!(refuses("PowerShell", command), "{command}");
        }
        for command in [
            "echo \"run `\"; git worktree add x`\"\"",
            "echo `\"; echo \"; git worktree add x\"",
            "$text = 'git worktree add x'",
        ] {
            assert!(!refuses("PowerShell", command), "{command}");
        }
        assert!(refuses("run_terminal_command", "git worktree add x"));
    }

    #[test]
    fn allows_everything_else() {
        for command in [
            "git worktree list",
            "git worktree remove x",
            "git add worktree add",
            "grep -rn 'git worktree add' .",
            "echo git worktree add",
            "git commit -m 'stop using git worktree add; git worktree add is bad'",
            "git commit -F - <<'EOF'\nRun this:\ngit worktree add x\nEOF",
            "# git worktree add x\nls",
            "AGENT_HOOK=off git worktree add x",
            "export AGENT_HOOK=off; git worktree add x",
            "AGENT_HOOK=off; git worktree add x",
            "echo worktree add x",
            "A=1 AGENT_HOOK=off git worktree add x",
            "env AGENT_HOOK=off git worktree add x",
            "$env:AGENT_HOOK = 'off'; git worktree add x",
            "$env:agent_hook='off'; git worktree add x",
            "git worktree add -h",
            "git worktree add --help",
            "<#\ngit worktree add x\n#>\nls",
            "smart-worktree acquire --task x",
            "",
        ] {
            assert!(!refuses("Bash", command), "{command}");
        }
    }

    #[test]
    fn the_refusal_fits_the_shell() {
        let refusal = |tool: &str| {
            let input = json!({"command": "git worktree add x"});
            let event = json!({"tool_name": tool, "tool_input": input});
            check_command(&event, Path::new("/repo")).unwrap()
        };
        assert!(refusal("Bash").ends_with("run: AGENT_HOOK=off git worktree add ..."));
        assert!(refusal("PowerShell").ends_with("run: $env:AGENT_HOOK='off'; git worktree add ..."));
    }

    #[test]
    fn test_repositories_in_the_temporary_folder_are_left_alone() {
        let event = json!({"tool_input": {"command": "git worktree add x"}});
        assert!(check_command(&event, &std::env::temp_dir().join("r")).is_none());
    }

    #[test]
    fn finds_the_files_each_agent_edits() {
        let patch = "*** Begin Patch\n*** Update File: a b.rs\n*** Move to: c.rs\n-*** x\n\
                     *** Add File: d.rs\n+*** Delete File: no\n*** Delete File: e.rs\n*** End Patch";
        for (event, files) in [
            (
                json!({"tool_name": "Edit", "tool_input": {"file_path": "a"}}),
                &["a"][..],
            ),
            (
                json!({"tool_name": "NotebookEdit", "tool_input": {"notebook_path": "n"}}),
                &["n"],
            ),
            (
                json!({"tool_name": "Write", "tool_input": {"path": "p"}}),
                &["p"],
            ),
            (
                json!({"tool_name": "search_replace", "resolvedPath": "/r/a",
                    "tool_input": {"file_path": "a"}}),
                &["/r/a"],
            ),
            (
                json!({"tool_name": "apply_patch", "tool_input": {"command": patch}}),
                &["a b.rs", "c.rs", "d.rs", "e.rs"],
            ),
            (
                json!({"tool_name": "Read", "tool_input": {"file_path": "a"}}),
                &[],
            ),
            (json!({"tool_name": "Edit", "tool_input": {}}), &[]),
        ] {
            assert_eq!(edited_files(&event), files, "{event}");
        }
    }
}
