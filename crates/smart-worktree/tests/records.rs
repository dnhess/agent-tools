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
        let out = Command::new(smart_worktree())
            .args(args)
            .current_dir(&self.repo.dir)
            .env("AGENT_RUNS_DIR", &self.dir)
            .env("CLAUDE_CODE_SESSION_ID", "me")
            .env_remove("CODEX_THREAD_ID")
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
        "repo": null, "task": "Fix Auth", "agent": "claude", "sessions": ["me"], "folder": null,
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
    assert_eq!(records.read()["agent"], "claude");

    records.repo.git(&["switch", "-q", "--detach"]);
    fs::write(records.repo.dir.join("a.txt"), "a").unwrap();
    records.run(&["release", "--session", "me"]);
    let end = &records.read()["end"];
    assert_eq!(end["branch"], Value::Null);
    assert_eq!(end["uncommitted"], true);

    // Another agent's session, which this shell knows nothing about.
    fs::remove_file(&records.files()[0]).unwrap();
    records.run(&["claim", "--session", "other", "--path", "a.txt"]);
    assert_eq!(records.read()["agent"], Value::Null);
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
    // Nobody knows which agent this was for.
    let record: Value = serde_json::from_str(&fs::read_to_string(file.path()).unwrap()).unwrap();
    assert_eq!(record["agent"], Value::Null);
    assert_eq!(record["sessions"], json!([]));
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
