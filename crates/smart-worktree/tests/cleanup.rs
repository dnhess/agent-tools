//! Which worktrees `cleanup` takes for merged, and how `--save` keeps work that is only there.

mod support;

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use support::TestRepo;

fn git(dir: &Path, args: &[&str]) -> String {
    let name = ["-c", "user.name=T", "-c", "user.email=t@example.com"];
    let rest = ["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"];
    let out = Command::new("git")
        .args([&name[..], &rest, args].concat())
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn commit(dir: &Path, file: &str, text: &str) {
    fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", file]);
    git(dir, &["commit", "-q", "-m", text]);
}

/// A repository with one file, `a.txt`.
fn repo() -> TestRepo {
    let repo = TestRepo::new();
    git(&repo.dir, &["branch", "-M", "main"]);
    git(&repo.dir, &["config", "core.autocrlf", "false"]);
    commit(&repo.dir, "a.txt", "1\n2\n3\n");
    repo
}

/// Adds a worktree that nobody has locked.
fn worktree(repo: &TestRepo, name: &str, args: &[&str]) -> PathBuf {
    let path = repo.worktree(name);
    let add = ["worktree", "add", "-q", path.to_str().unwrap()];
    git(&repo.dir, &[&add[..], args].concat());
    path
}

/// What `cleanup` did with a worktree, and why.
fn cleanup(repo: &TestRepo, path: &Path, args: &[&str]) -> String {
    outcome(&repo.json(&[&["cleanup"], args].concat()), path)
}

fn outcome(result: &Value, path: &Path) -> String {
    let name = path.file_name().unwrap().to_str().unwrap();
    let mut items = result["items"].as_array().unwrap().iter();
    let item = items.find(|i| i["path"].as_str().unwrap().ends_with(name));
    let item = item.unwrap_or_else(|| panic!("{name} not in {result:#}"));
    let text = |key: &str| item[key].as_str().unwrap().to_string();
    format!("{}: {}", text("action"), text("reason"))
}

fn saved(repo: &TestRepo) -> String {
    let format = "--format=%(refname)";
    git(&repo.dir, &["for-each-ref", format, "refs/agent-saved"])
}

#[test]
fn a_squash_merge_counts_as_merged() {
    let repo = repo();
    let path = worktree(&repo, "one", &["-b", "one"]);
    commit(&path, "a.txt", "1\n2\nthree\n");
    commit(&path, "b.txt", "b\n");
    assert!(cleanup(&repo, &path, &[]).starts_with("skipped: it is not merged into main"));

    // Something else lands first.
    commit(&repo.dir, "c.txt", "c\n");
    git(&repo.dir, &["merge", "-q", "--squash", "one"]);
    git(&repo.dir, &["commit", "-q", "-m", "one (#1)"]);
    let more = worktree(&repo, "more", &["-b", "more", "one"]);
    commit(&more, "d.txt", "d\n");

    assert!(cleanup(&repo, &more, &["--dry-run"]).starts_with("skipped: it is not merged"));
    assert_eq!(cleanup(&repo, &path, &[]), "removed: merged into main");
    assert!(!path.exists() && more.exists());
    // Git doesn't see that the branch is merged, so it stays.
    git(&repo.dir, &["rev-parse", "--verify", "one"]);
}

#[test]
fn a_worktree_without_a_branch_can_be_merged() {
    let repo = repo();
    let path = worktree(&repo, "old", &["--detach"]);
    commit(&repo.dir, "b.txt", "b\n");
    assert_eq!(cleanup(&repo, &path, &[]), "removed: merged into main");
    assert!(!path.exists());
}

#[test]
fn work_merged_on_the_server_counts_as_merged() {
    let repo = repo();
    let server = repo.dir.join(".git").join("server");
    let server = server.to_str().unwrap();
    git(&repo.dir, &["clone", "-q", "--bare", ".", server]);
    git(&repo.dir, &["remote", "add", "origin", server]);
    let path = worktree(&repo, "one", &["-b", "one"]);
    commit(&path, "b.txt", "b\n");
    git(&path, &["push", "-q", "origin", "one:main"]);
    git(&repo.dir, &["fetch", "-q"]);
    // Nothing says yet that the local branch follows that one.
    assert!(cleanup(&repo, &path, &[]).starts_with("skipped: it is not merged"));
    // A branch can also follow a local one, which isn't a place to merge into.
    git(&repo.dir, &["branch", "-q", "-u", "one", "main"]);
    assert!(cleanup(&repo, &path, &[]).starts_with("skipped: it is not merged"));

    git(&repo.dir, &["branch", "-q", "-u", "origin/main", "main"]);
    for (args, action) in [
        (&["--base", "main", "--dry-run"][..], "would-remove"),
        (&[], "removed"),
    ] {
        let wanted = format!("{action}: merged into origin/main");
        assert_eq!(cleanup(&repo, &path, args), wanted);
    }
}

#[test]
fn uncommitted_work_is_saved_as_it_was() {
    let repo = repo();
    commit(&repo.dir, "gone.txt", "gone\n");
    let path = worktree(&repo, "My Work", &["--detach"]);
    let head = git(&path, &["rev-parse", "HEAD"]);
    fs::write(path.join("a.txt"), "staged\n").unwrap();
    git(&path, &["add", "a.txt"]);
    fs::write(path.join("a.txt"), "changed\n").unwrap();
    fs::remove_file(path.join("gone.txt")).unwrap();
    fs::create_dir(path.join("new")).unwrap();
    fs::write(path.join("new").join("ü b.txt"), "new\n").unwrap();
    // Git's settings can hide new files.
    git(&repo.dir, &["config", "status.showUntrackedFiles", "no"]);

    assert!(cleanup(&repo, &path, &[]).starts_with("skipped: worktree has uncommitted changes"));
    let preview = cleanup(&repo, &path, &["--save", "--dry-run"]);
    assert_eq!(
        preview,
        "would-remove: merged into main; its work would be saved in a commit first"
    );
    assert_eq!(saved(&repo), "");

    let result = cleanup(&repo, &path, &["--save"]);
    let name = saved(&repo);
    assert!(name.starts_with("refs/agent-saved/my-work-"), "{name}");
    assert!(
        result.starts_with("removed: merged into main; "),
        "{result}"
    );
    assert!(result.ends_with(&name), "{result}");
    assert!(!path.exists());

    git(
        &repo.dir,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            path.to_str().unwrap(),
            &name,
        ],
    );
    let read = |file: &str| fs::read_to_string(path.join(file)).unwrap();
    assert_eq!(read("a.txt"), "changed\n");
    assert_eq!(read("new/ü b.txt"), "new\n");
    assert!(!path.join("gone.txt").exists());
    assert_eq!(git(&path, &["show", "HEAD~1:a.txt"]), "staged");
    assert_eq!(git(&path, &["rev-parse", "HEAD~2"]), head);
}

#[test]
fn only_what_is_needed_is_saved() {
    let repo = repo();
    let clean = worktree(&repo, "clean", &["--detach"]);
    assert_eq!(
        cleanup(&repo, &clean, &["--save"]),
        "removed: merged into main"
    );
    assert_eq!(saved(&repo), "");

    let path = worktree(&repo, "lost", &["--detach"]);
    commit(&path, "b.txt", "b\n");
    let head = git(&path, &["rev-parse", "HEAD"]);
    assert!(cleanup(&repo, &path, &["--save"]).starts_with("skipped: it is not merged"));
    assert!(cleanup(&repo, &path, &["--all"]).starts_with("skipped: its commit"));
    let result = cleanup(&repo, &path, &["--all", "--save"]);
    assert!(
        result.starts_with("removed: removed via --all; its work is saved"),
        "{result}"
    );
    // The commit was all there was.
    assert_eq!(git(&repo.dir, &["rev-parse", &saved(&repo)]), head);

    // All changes are staged, so there's nothing else to keep.
    let path = worktree(&repo, "staged", &["--detach"]);
    fs::write(path.join("a.txt"), "staged\n").unwrap();
    git(&path, &["add", "a.txt"]);
    cleanup(&repo, &path, &["--save"]);
    let saved = saved(&repo);
    let name = saved.lines().find(|name| name.contains("staged")).unwrap();
    assert_eq!(
        git(&repo.dir, &["show", &format!("{name}:a.txt")]),
        "staged"
    );
    let parent = git(&repo.dir, &["rev-parse", &format!("{name}~1")]);
    assert_eq!(parent, git(&repo.dir, &["rev-parse", "HEAD"]));
}

#[test]
fn changes_that_are_only_staged_are_saved() {
    let repo = repo();
    let path = worktree(&repo, "one", &["--detach"]);
    fs::write(path.join("a.txt"), "staged\n").unwrap();
    git(&path, &["add", "a.txt"]);
    fs::write(path.join("a.txt"), "1\n2\n3\n").unwrap();
    cleanup(&repo, &path, &["--save"]);
    let name = saved(&repo);
    let text = |commit: &str| git(&repo.dir, &["show", &format!("{name}{commit}:a.txt")]);
    assert_eq!(text("~1"), "staged");
    assert_eq!(text(""), "1\n2\n3");
}

#[test]
fn work_that_git_does_not_show_stays() {
    let repo = repo();
    fs::create_dir(repo.dir.join("sub")).unwrap();
    commit(&repo.dir, "sub/b.txt", "b\n");
    git(&repo.dir, &["init", "-q", "inner"]);
    commit(&repo.dir.join("inner"), "c.txt", "c\n");
    git(&repo.dir, &["add", "inner"]);
    fs::write(repo.dir.join(".gitattributes"), "*.data filter=strip\n").unwrap();
    git(&repo.dir, &["add", ".gitattributes"]);
    commit(&repo.dir, "b.data", "b\n");

    // The merge is unfinished, but leaves no changes.
    let merging = worktree(&repo, "merging", &["-b", "merging"]);
    commit(&merging, "a.txt", "theirs\n");
    git(&merging, &["switch", "-q", "--detach", "main"]);
    git(
        &merging,
        &["merge", "-q", "--no-commit", "--no-ff", "merging"],
    );
    git(&merging, &["restore", "-q", "--staged", "--worktree", "."]);

    let nested = worktree(&repo, "nested", &["--detach"]);
    git(&nested.join("sub"), &["init", "-q"]);
    // This one is at the commit that the worktree wants.
    let pinned = worktree(&repo, "pinned", &["--detach"]);
    let inner = repo.dir.join("inner");
    git(
        &pinned.join("inner"),
        &["clone", "-q", inner.to_str().unwrap(), "."],
    );

    let filtered = worktree(&repo, "filtered", &["--detach"]);
    fs::write(filtered.join("b.data"), "7\n").unwrap();
    let deleted = worktree(&repo, "deleted", &["--detach"]);
    git(&deleted, &["update-index", "--assume-unchanged", "a.txt"]);
    fs::remove_file(deleted.join("a.txt")).unwrap();

    let mut kept = vec![
        (merging, "it has an unfinished operation (MERGE_HEAD)"),
        (nested, "another git repository is in sub"),
        (pinned, "another git repository is in inner"),
        (deleted, "git is told to overlook changes in a.txt"),
    ];
    for (name, flag) in [
        ("assumed", "--assume-unchanged"),
        ("skipped", "--skip-worktree"),
    ] {
        let path = worktree(&repo, name, &["--detach"]);
        git(&path, &["update-index", flag, "a.txt"]);
        fs::write(path.join("a.txt"), "changed\n").unwrap();
        kept.push((path, "git is told to overlook changes in a.txt"));
    }
    git(&repo.dir, &["config", "filter.strip.clean", "tr 0-9 b"]);
    let reason = "the git filter 'strip' may leave out a part of b.data";
    for args in [&["--save"][..], &[]] {
        let result = cleanup(&repo, &filtered, args);
        assert_eq!(result, format!("skipped: {reason}"));
    }
    git(&repo.dir, &["config", "--unset", "filter.strip.clean"]);

    for (path, _) in &kept {
        assert_eq!(git(path, &["status", "--porcelain"]), "");
    }
    for args in [&["--save", "--dry-run"][..], &["--save"], &[]] {
        let result = repo.json(&[&["cleanup"], args].concat());
        for (path, reason) in &kept {
            assert_eq!(outcome(&result, path), format!("skipped: {reason}"));
        }
    }
    assert_eq!(saved(&repo), "");

    // A file that a sparse checkout leaves out has the same flag, but nothing to lose.
    let sparse = worktree(&repo, "sparse", &["--detach"]);
    git(&sparse, &["update-index", "--skip-worktree", "a.txt"]);
    fs::remove_file(sparse.join("a.txt")).unwrap();
    assert_eq!(cleanup(&repo, &sparse, &[]), "removed: merged into main");
}

#[test]
fn work_that_a_commit_cannot_hold_stays() {
    let repo = repo();
    commit(&repo.dir, ".gitignore", "*.env\n");

    let nested = worktree(&repo, "nested", &["--detach"]);
    git(&nested, &["init", "-q", "inner"]);
    commit(&nested.join("inner"), "b.txt", "b\n");

    let ignored = worktree(&repo, "ignored", &["--detach"]);
    fs::write(ignored.join("new.txt"), "new\n").unwrap();
    fs::write(ignored.join("keys.env"), "secret\n").unwrap();

    for (path, reason) in [
        (&nested, "failed: it contains another git repository"),
        (
            &ignored,
            "skipped: removing it would delete files that git ignores",
        ),
    ] {
        let status = || git(path, &["status", "--porcelain", "--ignored"]);
        let before = status();
        let result = cleanup(&repo, path, &["--save"]);
        assert!(result.starts_with(reason), "{result}");
        assert_eq!(status(), before);
    }
    assert_eq!(saved(&repo), "");
}

#[test]
fn a_worktree_that_changes_while_it_is_saved_stays() {
    for change in [
        "echo later > a.txt",
        "echo later > later.txt",
        "git update-index --add --cacheinfo 100644,$(git rev-parse HEAD:a.txt),b.txt",
    ] {
        let repo = repo();
        let path = worktree(&repo, "busy", &["--detach"]);
        fs::write(path.join("a.txt"), "before\n").unwrap();
        // Git runs this when the ref is made, as if someone saved a file at that moment.
        let hook = repo.dir.join(".git/hooks/reference-transaction");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let busy = path.to_str().unwrap().replace('\\', "/");
        let when = "[ \"$1\" = committed ]";
        let script = format!(
            "#!/bin/sh\nunset GIT_INDEX_FILE GIT_DIR\n{when} && cd '{busy}' && {change}\nexit 0\n"
        );
        fs::write(&hook, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let result = cleanup(&repo, &path, &["--save"]);
        let wanted = "failed: it changed while it was being saved";
        assert!(result.starts_with(wanted), "{result}");
        assert!(path.exists());
    }
}
