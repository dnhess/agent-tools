//! The records of who worked on what.

mod support;

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use support::{now, smart_worktree, stderr, TestRepo};

struct Records {
    repo: TestRepo,
    dir: PathBuf,
}

impl Records {
    fn new() -> Self {
        let repo = TestRepo::new();
        let dir = repo.dir.join(".git").join("records");
        Records { repo, dir }
    }

    /// Runs `smart-worktree` from the shell of a Claude session.
    fn run(&self, args: &[&str]) -> Output {
        self.run_as(&[("CLAUDE_CODE_SESSION_ID", "me")], args)
    }

    fn run_as(&self, variables: &[(&str, &str)], args: &[&str]) -> Output {
        let out = Command::new(smart_worktree())
            .args(args)
            .current_dir(&self.repo.dir)
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env("AGENT_RUNS_DIR", &self.dir)
            .envs(variables.iter().copied())
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        out
    }

    fn files(&self) -> Vec<PathBuf> {
        let entries = fs::read_dir(&self.dir).into_iter().flatten();
        let mut files: Vec<_> = entries.map(|entry| entry.unwrap().path()).collect();
        files.sort();
        files
    }

    /// The only record there is.
    fn read(&self) -> Value {
        let files = self.files();
        assert_eq!(files.len(), 1, "{files:?}");
        serde_json::from_str(&fs::read_to_string(&files[0]).unwrap()).unwrap()
    }

    fn head(&self, dir: &Path) -> String {
        let args = ["rev-parse", "HEAD"];
        let out = Command::new("git").args(args).current_dir(dir).output();
        String::from_utf8(out.unwrap().stdout)
            .unwrap()
            .trim()
            .into()
    }

    fn commit(&self, dir: &Path) -> String {
        let dir_arg = dir.to_str().unwrap();
        let name = ["-c", "user.name=T", "-c", "user.email=t@example.com"];
        let commit = ["commit", "-q", "--allow-empty", "-m", "more"];
        self.repo
            .git(&[&["-C", dir_arg], &name[..], &commit].concat());
        self.head(dir)
    }
}

/// Takes a time out of a record, after checking that it's recent.
fn take_time(part: &mut Value) {
    let at = part["at_unix"].take().as_u64().unwrap();
    assert!(now() - at < 60, "{at}");
}

#[test]
fn a_task_is_recorded_from_start_to_end() {
    let records = Records::new();
    let first = records.head(&records.repo.dir);
    let args = ["acquire", "--task", "Fix Auth", "--branch", "fix/auth"];
    records.run(&args);
    let folder = records.repo.worktree("fix-auth");

    let mut record = records.read();
    take_time(&mut record["start"]);
    let path = PathBuf::from(record["folder"].take().as_str().unwrap());
    assert_eq!(path.canonicalize().unwrap(), folder.canonicalize().unwrap());
    let repo = PathBuf::from(record["repo"].take().as_str().unwrap());
    assert_eq!(
        repo.canonicalize().unwrap(),
        records.repo.dir.canonicalize().unwrap()
    );
    let wanted = json!({
        "repo": null, "task": "Fix Auth", "folder": null,
        "sessions": [{"id": "me", "agent": "claude"}],
        "start": {"at_unix": null, "commit": first, "branch": "fix/auth"},
    });
    assert_eq!(record, wanted);

    // Looking the folder up again is still the same piece of work.
    records.run(&args);
    let mut record = records.read();
    // Other tools may add to the record.
    record["review"] = json!("pass");
    fs::write(&records.files()[0], record.to_string()).unwrap();
    let last = records.commit(&folder);
    records.run(&["release", "--task", "Fix Auth"]);

    let mut ended = records.read();
    take_time(&mut ended["end"]);
    record["end"] = json!({
        "at_unix": null, "commit": last, "branch": "fix/auth",
        "uncommitted": false, "expired": false,
    });
    assert_eq!(ended, record);
}

#[test]
fn a_claim_is_recorded_too() {
    let records = Records::new();
    records.run(&["claim", "--session", "me", "--path", "a.txt"]);
    records.run(&["claim", "--session", "me", "--path", "b.txt"]);
    assert_eq!(records.read()["task"], "session-me");
    let repo = records.read()["repo"].as_str().unwrap().to_string();
    assert!(!repo.starts_with(r"\\?\"), "{repo}");

    records.repo.git(&["switch", "-q", "--detach"]);
    fs::write(records.repo.dir.join("a.txt"), "a").unwrap();
    records.run(&["release", "--session", "me"]);
    let end = &records.read()["end"];
    assert_eq!(end["branch"], Value::Null);
    assert_eq!(end["uncommitted"], true);
}

#[test]
fn everyone_who_took_part_is_recorded() {
    let records = Records::new();
    let claude = ("CLAUDE_CODE_SESSION_ID", "c");
    let codex = ("CODEX_THREAD_ID", "x");
    let claim = |variables: &[_], sessions: &[&str]| {
        let mut args = vec!["claim", "--path", "a.txt"];
        args.extend(sessions.iter().flat_map(|id| ["--session", id]));
        records.run_as(variables, &args);
    };
    let sessions = || records.read()["sessions"].clone();
    let (c, x) = (
        json!({"id": "c", "agent": "claude"}),
        json!({"id": "x", "agent": "codex"}),
    );
    // Codex, started by Claude, edits first. Claude only counts once it edits too.
    claim(&[claude, codex], &["x", "c"]);
    assert_eq!(sessions(), json!([x]));
    for _ in 0..2 {
        claim(&[claude], &["c"]);
        assert_eq!(sessions(), json!([x, c]));
    }
    // This shell doesn't say which agent it belongs to.
    claim(&[claude], &["other", "c"]);
    let other = json!({"id": "other", "agent": null});
    assert_eq!(sessions(), json!([x, c, other]));
    // A later one does, and the one after that doesn't again.
    let other = json!({"id": "other", "agent": "codex"});
    for variables in [&[("CODEX_THREAD_ID", "other")][..], &[]] {
        claim(variables, &["other", "c"]);
        assert_eq!(sessions(), json!([x, c, other]));
    }
    records.run(&["release", "--session", "c"]);
    assert_eq!(sessions(), json!([x, c, other]));

    fs::remove_file(&records.files()[0]).unwrap();
    records.run_as(&[], &["acquire", "--task", "fix"]);
    assert_eq!(sessions(), json!([]));
    records.run_as(&[codex], &["acquire", "--task", "fix"]);
    assert_eq!(sessions(), json!([x]));
}

#[test]
fn a_task_that_moves_gets_another_record() {
    let records = Records::new();
    records.run(&["acquire", "--task", "fix"]);
    let first = records.files().remove(0);
    fs::write(records.repo.dir.join("a.txt"), "a").unwrap();
    // Run by hand this time, so the lock stays with the session that has the task.
    records.run_as(&[], &["acquire", "--task", "fix", "--force-worktree"]);

    let read = |file: &Path| -> Value {
        serde_json::from_str(&fs::read_to_string(file).unwrap()).unwrap()
    };
    assert_eq!(read(&first)["end"]["uncommitted"], true);
    let second = records.files().into_iter().find(|file| *file != first);
    let second = read(&second.unwrap());
    assert_eq!(second["start"]["branch"], "agent/fix");
    assert_eq!(second["sessions"][0]["id"], "me");
    assert_eq!(second["end"], Value::Null);
}

#[test]
fn a_record_that_ended_is_left_alone() {
    let records = Records::new();
    records.run(&["acquire", "--task", "fix"]);
    let before = || fs::read_to_string(&records.files()[0]).unwrap();
    fs::write(records.repo.dir.join("a.txt"), "a").unwrap();
    // The new folder can't be recorded, because a file is in the way.
    let blocked = records.repo.dir.join("a.txt");
    let blocked = [("AGENT_RUNS_DIR", blocked.to_str().unwrap())];
    let out = records.run_as(&blocked, &["acquire", "--task", "fix", "--force-worktree"]);
    assert!(stderr(&out).contains("not recorded"), "{out:?}");
    let ended = before();
    assert!(ended.contains("\"uncommitted\": true"), "{ended}");
    records.run(&["release", "--task", "fix"]);
    assert_eq!(before(), ended);
}

#[test]
fn repositories_with_the_same_name_have_their_own_records() {
    let records = Records::new();
    let inside = records.repo.dir.join("repos");
    let repos = ["a", "b", "c"].map(|dir| inside.join(dir).join("same"));
    let mut args = vec!["claim", "--session", "me"];
    for repo in &repos {
        let repo = repo.to_str().unwrap();
        records.repo.git(&["clone", "-q", ".", repo]);
        args.extend(["--path", repo]);
    }
    // They all start at the same time.
    records.run(&args);
    assert_eq!(records.files().len(), 3);
}

#[test]
fn the_state_is_that_of_the_checkout_itself() {
    let records = Records::new();
    let repo = &records.repo;
    repo.git(&["switch", "-q", "-c", "(draft)"]);
    repo.git(&["config", "status.showUntrackedFiles", "no"]);
    records.run(&["claim", "--session", "me", "--path", "a.txt"]);
    fs::write(repo.dir.join("a.txt"), "a").unwrap();
    records.run(&["release", "--session", "me"]);
    let record = records.read();
    assert_eq!(record["start"]["branch"], "(draft)");
    assert_eq!(record["end"]["uncommitted"], true);

    // Git would answer for the checkout around a worktree that lost its `.git` file.
    fs::remove_file(&records.files()[0]).unwrap();
    records.run(&["acquire", "--task", "broken", "--force-worktree"]);
    fs::remove_file(repo.worktree("broken").join(".git")).unwrap();
    records.run(&["release", "--task", "broken"]);
    let end = &records.read()["end"];
    assert_eq!(end["branch"], Value::Null);
    assert_eq!(end["uncommitted"], Value::Null);
}

#[test]
fn a_relative_folder_for_records_is_found_from_anywhere() {
    let records = Records::new();
    let relative = [("AGENT_RUNS_DIR", ".git/records")];
    records.run_as(&relative, &["acquire", "--task", "fix"]);
    let repo = records.repo.dir.to_str().unwrap();
    let out = records.repo.run_in(
        &std::env::temp_dir(),
        &["--repo", repo, "release", "--task", "fix"],
    );
    assert!(out.stderr.is_empty(), "{out:?}");
    assert_eq!(records.read()["end"]["expired"], false);
}

#[test]
fn the_record_of_a_claim_ends_when_a_task_takes_over() {
    let records = Records::new();
    records.run(&["claim", "--session", "me", "--path", "a.txt"]);
    let claim = records.files().remove(0);
    records.run(&["acquire", "--task", "fix"]);
    assert_eq!(records.files().len(), 2);
    let claim: Value = serde_json::from_str(&fs::read_to_string(claim).unwrap()).unwrap();
    assert_eq!(claim["task"], "session-me");
    assert_eq!(claim["end"]["expired"], false);
}

#[test]
fn an_expired_lock_ends_its_record() {
    let records = Records::new();
    records.run(&["acquire", "--task", "fix"]);
    records.repo.age_lock("fix", 25);
    // A preview changes nothing.
    records.run(&["cleanup", "--dry-run"]);
    assert_eq!(records.read()["end"], Value::Null);
    records.run(&["prune"]);
    assert_eq!(records.read()["end"]["expired"], true);
}

#[test]
fn work_goes_on_without_a_record() {
    let records = Records::new();
    // A file is in the way of the folder.
    fs::write(&records.dir, "").unwrap();
    let out = records.run(&["acquire", "--task", "one"]);
    assert!(stderr(&out).contains("Warning: this task is not recorded"));
    records.run(&["release", "--task", "one"]);

    fs::remove_file(&records.dir).unwrap();
    for broken in [None, Some("{"), Some("[]")] {
        records.run(&["acquire", "--task", "two"]);
        let file = records.files().remove(0);
        match broken {
            Some(text) => fs::write(&file, text).unwrap(),
            None => fs::remove_file(&file).unwrap(),
        }
        let out = records.run(&["release", "--task", "two"]);
        assert!(stderr(&out).contains("Warning: the record"), "{out:?}");
        let _ = fs::remove_file(&file);
    }

    // The task's folder is gone, so nobody can say how it was left.
    records.run(&["acquire", "--task", "three", "--force-worktree"]);
    fs::remove_dir_all(records.repo.worktree("three")).unwrap();
    records.run(&["release", "--task", "three"]);
    let end = &records.read()["end"];
    assert_eq!(end["commit"], Value::Null);
    assert_eq!(end["uncommitted"], Value::Null);
}

#[test]
fn only_temporary_repositories_have_no_record() {
    let repo = TestRepo::new();
    let home = repo.dir.join(".git").join("home");
    let acquire = |task: &str, temp: Option<&Path>| {
        let mut command = Command::new(smart_worktree());
        command
            .args(["acquire", "--task", task])
            .current_dir(&repo.dir)
            .env_remove("AGENT_RUNS_DIR")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env("HOME", &home)
            .env("USERPROFILE", &home);
        if let Some(temp) = temp {
            for name in ["TMP", "TEMP", "TMPDIR"] {
                command.env(name, temp);
            }
        }
        let out = command.output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
    };
    let records = home.join(".local").join("share").join("agent-runs");
    acquire("temporary", None);
    assert!(!records.exists());

    let elsewhere = repo.dir.join(".git").join("temp");
    fs::create_dir(&elsewhere).unwrap();
    acquire("Real Work", Some(&elsewhere));
    let file = fs::read_dir(&records).unwrap().next().unwrap().unwrap();
    let name = file.file_name().into_string().unwrap();
    assert!(name.ends_with("-real-work.json"), "{name}");
}

#[test]
fn a_repository_without_a_main_checkout_is_recorded_by_its_own_folder() {
    let records = Records::new();
    let (bare, checkout) = (records.dir.join("../b.git"), records.dir.join("../b"));
    let (bare, checkout) = (bare.to_str().unwrap(), checkout.to_str().unwrap());
    let repo = &records.repo;
    repo.git(&["clone", "-q", "--bare", ".", bare]);
    repo.git(&["-C", bare, "worktree", "add", "-q", "--detach", checkout]);
    // Files in a `.git` folder are never claimed, so this one acquires.
    records.run(&["--repo", checkout, "acquire", "--task", "fix"]);
    let found = PathBuf::from(records.read()["repo"].as_str().unwrap());
    let wanted = Path::new(bare).canonicalize().unwrap();
    assert_eq!(found.canonicalize().unwrap(), wanted);
}
