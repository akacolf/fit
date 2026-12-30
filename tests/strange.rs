//! Repositories that are not as usual: git allows a lot that few people ever see.
//!
//! Whatever is in them, fit has to work, or say what is wrong and change nothing.

#![cfg(unix)] // names that are not text, and links

use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

struct Sandbox {
    tmp: TempDir,
    repo: PathBuf,
}

/// Without the settings of whoever runs the tests.
fn command(program: &str, dir: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "protocol.file.allow")
        .env("GIT_CONFIG_VALUE_0", "always");
    for role in ["AUTHOR", "COMMITTER"] {
        cmd.env(format!("GIT_{role}_NAME"), "Tester")
            .env(format!("GIT_{role}_EMAIL"), "tester@example.com");
    }
    cmd
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = command("git", dir).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim_end().into()
}

fn raw(dir: &Path, args: &[&str]) -> (i32, Value) {
    let mut cmd = command(env!("CARGO_BIN_EXE_fit"), dir);
    let out = cmd.arg("--json").args(args).output().unwrap();
    let json = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "fit {args:?}: {e}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.code().unwrap(), json)
}

fn fit(dir: &Path, args: &[&str]) -> Value {
    let (code, json) = raw(dir, args);
    assert_eq!(code, 0, "fit {args:?}: {json}");
    json
}

/// What an error says.
fn fit_err(dir: &Path, args: &[&str], code: &str) -> String {
    let (status, json) = raw(dir, args);
    assert_ne!(status, 0, "fit {args:?} should fail: {json}");
    assert_eq!(json["error"]["code"], code, "{json}");
    json["error"]["message"].as_str().unwrap().to_string()
}

fn read(dir: &Path, file: &str) -> String {
    fs::read_to_string(dir.join(file)).unwrap()
}

fn write(dir: &Path, file: &str, text: &str) {
    fs::write(dir.join(file), text).unwrap();
}

fn commit(dir: &Path, file: &str, text: &str) -> String {
    write(dir, file, text);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", &format!("Change {file}")]);
    git(dir, &["rev-parse", "HEAD"])
}

fn is_clean(dir: &Path) {
    assert_eq!(git(dir, &["status", "--porcelain"]), "");
}

impl Sandbox {
    fn new() -> Self {
        Self::with(&[])
    }

    /// Created with more options of `git init`.
    fn with(options: &[&str]) -> Self {
        let tmp = TempDir::new().unwrap();
        // As fit shows it: the one of macOS has a link in it.
        let repo = fs::canonicalize(tmp.path()).unwrap().join("proj");
        fs::create_dir(&repo).unwrap();
        git(&repo, &[&["init", "-q", "-b", "main"], options].concat());
        commit(&repo, "a.txt", "1\n2\n3\n4\n5\n");
        commit(&repo, "b.txt", "b\n");
        Self { tmp, repo }
    }

    fn next_to(&self, name: &str) -> PathBuf {
        self.repo.with_file_name(name)
    }
}

fn spawn(dir: &Path, name: &str) -> PathBuf {
    let out = fit(dir, &["spawn", name]);
    PathBuf::from(out["workspace"]["path"].as_str().unwrap())
}

/// Everything that is done all day, from a checkpoint to a conflict.
fn a_day_of_work(main: &Path) {
    let ws = spawn(main, "day");
    write(&ws, "a.txt", "1\n2\n3\n4\nfive\n");
    write(&ws, "new.txt", "new\n");
    fit(&ws, &["checkpoint", "-m", "one"]);
    write(&ws, "new.txt", "newer\n");
    fit(&ws, &["undo"]);
    assert_eq!(read(&ws, "new.txt"), "new\n");
    fit(&ws, &["land", "-m", "One", "--verify", "test -e new.txt"]);
    assert_eq!(read(main, "a.txt"), "1\n2\n3\n4\nfive\n");
    is_clean(main);

    write(main, "a.txt", "one\n2\n3\n4\nfive\n");
    fit(main, &["commit", "-m", "Two"]);
    write(&ws, "a.txt", "ONE\n2\n3\n4\nfive\n");
    let (code, out) = raw(&ws, &["land", "-m", "Three"]);
    assert_eq!(code, 3, "{out}");
    let at = out["error"]["details"]["target_commit"].as_str().unwrap();
    write(&ws, "a.txt", "one and ONE\n2\n3\n4\nfive\n");
    fit(&ws, &["resolve", "--at", at, "a.txt"]);
    fit(&ws, &["land", "-m", "Three"]);
    assert_eq!(read(main, "a.txt"), "one and ONE\n2\n3\n4\nfive\n");
    is_clean(main);
    assert_eq!(fit(&ws, &["why", "new.txt:1"])["status"], "landed");
    fit(main, &["gc"]);
    fit(main, &["save"]);
    git(main, &["fsck", "--strict"]);
    fit(&ws, &["drop"]);
}

#[test]
fn object_ids_can_be_sha256() {
    let s = Sandbox::with(&["--object-format=sha256"]);
    assert_eq!(git(&s.repo, &["rev-parse", "HEAD"]).len(), 64);
    a_day_of_work(&s.repo);
}

#[test]
fn hooks_get_zeros_as_long_as_an_id() {
    for (format, width) in [("sha1", 40), ("sha256", 64)] {
        let option = format!("--object-format={format}");
        let s = Sandbox::with(&[&option]);
        let hub = s.next_to("hub.git");
        git(&s.repo, &["init", "-q", "--bare", &option, "../hub.git"]);
        git(&s.repo, &["remote", "add", "origin", "../hub.git"]);
        let hooks = [
            (s.repo.join(".git/hooks/pre-push"), "pushed"),
            (hub.join("hooks/pre-receive"), "received"),
        ];
        for (hook, out) in &hooks {
            fs::create_dir_all(hook.parent().unwrap()).unwrap();
            let out = s.next_to(out);
            fs::write(hook, format!("#!/bin/sh\ncat > '{}'\n", out.display())).unwrap();
            fs::set_permissions(hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fit(&s.repo, &["push"]);
        let (id, zeros) = (git(&s.repo, &["rev-parse", "HEAD"]), "0".repeat(width));
        let main = "refs/heads/main";
        let said = |file: &str| fs::read_to_string(s.next_to(file)).unwrap();
        assert_eq!(said("pushed"), format!("{main} {id} {main} {zeros}\n"));
        assert_eq!(said("received"), format!("{zeros} {id} {main}\n"));
    }
}

#[test]
fn the_repository_can_be_kept_elsewhere() {
    let tmp = TempDir::new().unwrap();
    let top = fs::canonicalize(tmp.path()).unwrap();
    let (repo, kept) = (top.join("work/proj"), top.join("kept"));
    fs::create_dir_all(&repo).unwrap();
    let separate = format!("--separate-git-dir={}", kept.display());
    git(&repo, &["init", "-q", "-b", "main", &separate]);
    commit(&repo, "a.txt", "1\n2\n3\n4\n5\n");
    a_day_of_work(&repo);
    let ws = spawn(&repo, "one");
    assert_eq!(ws, top.join("work/proj.fit/one"));

    // Nothing in the repository says where it is used, so fit notes it down.
    fs::rename(&repo, top.join("work/moved")).unwrap();
    let said = fit_err(&ws, &["status"], "no_main_tree");
    assert!(said.contains("fit status"), "{said}");
    fit(&top.join("work/moved"), &["status"]);
    write(&ws, "a.txt", "new\n");
    fit(&ws, &["land", "-m", "x"]);
    assert_eq!(read(&top.join("work/moved"), "a.txt"), "new\n");
}

#[test]
fn a_repository_can_borrow_objects_and_have_packed_refs() {
    let s = Sandbox::new();
    let borrower = s.next_to("borrower");
    let to = borrower.to_str().unwrap();
    git(&s.repo, &["clone", "-q", "--shared", ".", to]);
    git(&borrower, &["branch", "a/b"]);
    git(&borrower, &["pack-refs", "--all"]);
    a_day_of_work(&borrower);
    let out = fit(&borrower, &["branch"]);
    assert_eq!(out["branches"].as_array().unwrap().len(), 2);
    fit(&borrower, &["branch", "a/b", "--delete"]);
    assert_eq!(git(&borrower, &["branch", "--list", "a/b"]), "");
    // A packed one is in the way of one inside of it, like any other.
    git(&borrower, &["branch", "x"]);
    git(&borrower, &["pack-refs", "--all"]);
    let before = git(&borrower, &["for-each-ref"]);
    fit_err(&borrower, &["branch", "x/y"], "git_failed");
    assert_eq!(git(&borrower, &["for-each-ref"]), before);
}

#[test]
fn a_bare_repository_can_have_workspaces() {
    let s = Sandbox::new();
    let hub = s.next_to("hub.git");
    git(
        &s.repo,
        &["clone", "-q", "--bare", ".", hub.to_str().unwrap()],
    );
    fit_err(&hub, &["status"], "not_a_repo");
    // One made by git is the way in.
    let tree = s.next_to("tree");
    let to = tree.to_str().unwrap();
    git(&hub, &["worktree", "add", "-q", "-b", "other", to]);
    let out = fit(&tree, &["spawn", "one", "--onto", "main"]);
    let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    write(&ws, "a.txt", "new\n");
    fit(&ws, &["land", "-m", "x"]);
    assert_eq!(git(&hub, &["show", "main:a.txt"]), "new");
    write(&tree, "b.txt", "new\n");
    fit(&tree, &["commit", "-m", "y"]);
    assert_eq!(git(&hub, &["show", "other:b.txt"]), "new");
    fit_err(&tree, &["undo", "--main"], "no_main_tree");
}

#[test]
fn working_trees_made_by_git_are_kept_up_to_date() {
    let s = Sandbox::new();
    let tree = s.next_to("tree");
    let to = tree.to_str().unwrap();
    git(&s.repo, &["worktree", "add", "-q", "-b", "other", to]);
    let out = fit(&tree, &["spawn", "one"]);
    assert_eq!(out["workspace"]["target"], "other");
    let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    write(&ws, "a.txt", "new\n");
    fit(&ws, &["land", "-m", "x"]);
    assert_eq!(read(&tree, "a.txt"), "new\n");
    is_clean(&tree);
    // Edits there are safe from landings, and other branches from being checked out twice.
    write(&tree, "a.txt", "edited\n");
    write(&ws, "a.txt", "newer\n");
    fit_err(&ws, &["land", "-m", "y"], "target_busy");
    assert_eq!(read(&tree, "a.txt"), "edited\n");
    fit_err(&tree, &["switch", "main"], "target_busy");
    fit_err(&s.repo, &["branch", "other", "--delete"], "branch_in_use");
}

#[test]
fn a_repository_can_have_no_commits_yet() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("proj");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    write(&repo, "a.txt", "a\n");
    let first = "there are no commits on main yet; to make the first one: fit commit -m <message>";
    for args in [
        &["history"][..],
        &["show", "HEAD"],
        &["files"],
        &["grep", "a"],
        &["start", "x"],
        &["branch", "x"],
        &["tag", "x"],
        &["reset", "HEAD"],
        &["check", "--verify", "true"],
    ] {
        assert_eq!(fit_err(&repo, args, "unknown_revision"), first, "{args:?}");
    }
    assert_eq!(fit(&repo, &["why", "a.txt:1"])["status"], "unsaved");
    assert_eq!(fit(&repo, &["status"])["changes"][0]["path"], "a.txt");
    assert_eq!(git(&repo, &["for-each-ref"]), "");

    write(&repo, ".env", "KEY=1\n");
    fit_err(&repo, &["commit", "-m", "Oops"], "likely_secrets");
    fs::remove_file(repo.join(".env")).unwrap();
    let out = fit(&repo, &["commit", "-m", "First"]);
    assert_eq!(out["files"], json!(["a.txt"]));
    assert_eq!(git(&repo, &["log", "--format=%s %P"]), "First");
    is_clean(&repo);
    write(&repo, "a.txt", "1\n2\n3\n4\n5\n");
    fit(&repo, &["commit", "-m", "Second"]);
    a_day_of_work(&repo);
}

#[test]
fn histories_can_have_nothing_in_common() {
    let s = Sandbox::new();
    git(&s.repo, &["switch", "-q", "--orphan", "alone"]);
    // A branch without commits, among others that have some.
    let said = fit_err(&s.repo, &["history"], "unknown_revision");
    assert!(said.contains("on alone yet"), "{said}");
    write(&s.repo, "z.txt", "z\n");
    fit(&s.repo, &["commit", "-m", "Alone"]);
    assert_eq!(git(&s.repo, &["log", "--format=%s"]), "Alone");
    fit(&s.repo, &["switch", "main"]);
    assert!(!s.repo.join("z.txt").exists());

    let before = git(&s.repo, &["for-each-ref"]);
    fit_err(&s.repo, &["merge", "alone"], "unrelated_histories");
    assert_eq!(git(&s.repo, &["for-each-ref"]), before);
    let ws = spawn(&s.repo, "one");
    let with = ["conflicts", "--with", "alone"];
    fit_err(&ws, &with, "unrelated_histories");
    // Its files can be brought over all the same.
    fit(&ws, &["pick", "alone"]);
    fit(&ws, &["land", "-m", "x"]);
    assert_eq!(read(&s.repo, "z.txt"), "z\n");
    let out = fit(&s.repo, &["diff", "alone", "main"]);
    assert_eq!(out["files"], json!(["a.txt", "b.txt"]));
}

#[test]
fn merges_can_have_several_bases_and_many_parents() {
    let s = Sandbox::new();
    git(&s.repo, &["branch", "other"]);
    let one = commit(&s.repo, "a.txt", "one\n2\n3\n4\n5\n");
    git(&s.repo, &["switch", "-q", "other"]);
    let five = commit(&s.repo, "a.txt", "1\n2\n3\n4\nfive\n");
    git(&s.repo, &["merge", "-q", "--no-edit", &one]);
    commit(&s.repo, "o.txt", "o\n");
    git(&s.repo, &["switch", "-q", "main"]);
    git(&s.repo, &["merge", "-q", "--no-edit", &five]);
    commit(&s.repo, "a.txt", "one\n2\nthree\n4\nfive\n");
    let bases = git(&s.repo, &["merge-base", "--all", "main", "other"]);
    assert_eq!(bases.lines().count(), 2);
    fit(&s.repo, &["merge", "other"]);
    assert_eq!(read(&s.repo, "a.txt"), "one\n2\nthree\n4\nfive\n");
    assert_eq!(read(&s.repo, "o.txt"), "o\n");

    for name in ["x", "y", "z"] {
        git(&s.repo, &["switch", "-q", "-c", name, "main"]);
        commit(&s.repo, &format!("{name}.txt"), "text\n");
    }
    git(&s.repo, &["switch", "-q", "main"]);
    commit(&s.repo, "m.txt", "m\n");
    git(&s.repo, &["merge", "-q", "--no-edit", "x", "y", "z"]);
    let out = fit(&s.repo, &["show", "HEAD"]);
    assert_eq!(out["commit"]["parents"].as_array().unwrap().len(), 4);
    assert_eq!(out["commit"]["files"].as_array().unwrap().len(), 3);
    a_day_of_work(&s.repo);
}

#[test]
fn a_shallow_clone_can_be_worked_in() {
    let s = Sandbox::new();
    commit(&s.repo, "c.txt", "c\n");
    git(&s.repo, &["switch", "-q", "--detach"]);
    let from = format!("file://{}", s.repo.display());
    let shallow = s.next_to("shallow");
    let to = shallow.to_str().unwrap();
    git(
        &s.repo,
        &["clone", "-q", "--depth=1", "--branch=main", &from, to],
    );
    a_day_of_work(&shallow);
    fit(&shallow, &["push"]);
    git(&s.repo, &["fsck"]);
    assert_eq!(git(&s.repo, &["show", "main:new.txt"]), "new");
    let oldest = git(&shallow, &["rev-list", "--reverse", "main"]);
    let oldest = oldest.lines().next().unwrap();
    let said = fit_err(&shallow, &["show", oldest], "shallow_clone");
    assert!(said.ends_with("fit fetch --unshallow"), "{said}");
}

#[test]
fn a_clone_can_lack_contents() {
    let s = Sandbox::new();
    commit(&s.repo, "a.txt", "changed\n");
    git(&s.repo, &["config", "uploadpack.allowFilter", "true"]);
    let from = format!("file://{}", s.repo.display());
    let partial = s.next_to("partial");
    let to = partial.to_str().unwrap();
    git(&s.repo, &["clone", "-q", "--filter=blob:none", &from, to]);
    // What is checked out is there, and that is enough to work.
    let ws = spawn(&partial, "one");
    write(&ws, "a.txt", "new\n");
    fit(&ws, &["land", "-m", "x"]);
    assert_eq!(read(&partial, "a.txt"), "new\n");
    let old = git(&partial, &["rev-parse", "main~2"]);
    let before = git(&partial, &["for-each-ref"]);
    for args in [&["show", "main~1"][..], &["diff", &old, "main"]] {
        let said = fit_err(&partial, args, "partial_clone");
        assert!(said.contains("fit clone"), "{said}");
    }
    assert_eq!(git(&partial, &["for-each-ref"]), before);
    // Elsewhere, a missing object is no such thing.
    let missing = git(&s.repo, &["rev-parse", "main:a.txt"]);
    let (dir, file) = missing.split_at(2);
    fs::remove_file(s.repo.join(".git/objects").join(dir).join(file)).unwrap();
    fit_err(&s.repo, &["show", "main"], "git_failed");
}

#[test]
fn an_index_that_cannot_be_read_is_named() {
    let s = Sandbox::new();
    git(&s.repo, &["update-index", "--split-index"]);
    git(&s.repo, &["config", "core.splitIndex", "true"]);
    write(&s.repo, "a.txt", "new\n");
    git(&s.repo, &["add", "a.txt"]);
    let before = git(&s.repo, &["for-each-ref"]);
    for args in [&["commit", "-m", "x"][..], &["status"]] {
        let said = fit_err(&s.repo, args, "split_index");
        assert!(said.contains("--no-split-index"), "{said}");
    }
    assert_eq!(git(&s.repo, &["for-each-ref"]), before);
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "M  a.txt");
    git(&s.repo, &["config", "core.splitIndex", "false"]);
    git(&s.repo, &["update-index", "--no-split-index"]);
    // The newest version, which leaves out what names have in common.
    git(&s.repo, &["update-index", "--index-version", "4"]);
    fit(&s.repo, &["commit", "-m", "x"]);
    git(&s.repo, &["fsck"]);
    is_clean(&s.repo);
}

#[test]
fn head_can_be_detached() {
    let s = Sandbox::new();
    git(&s.repo, &["switch", "-q", "--detach", "HEAD~1"]);
    let old = git(&s.repo, &["rev-parse", "HEAD"]);
    write(&s.repo, "a.txt", "edited\n");
    assert_eq!(fit(&s.repo, &["status"])["branch"], Value::Null);
    fit(&s.repo, &["save"]);
    fit(&s.repo, &["undo", "--main"]);
    assert_eq!(read(&s.repo, "a.txt"), "1\n2\n3\n4\n5\n");
    fit_err(&s.repo, &["commit", "-m", "x"], "no_branch");
    let out = fit(&s.repo, &["spawn", "one", "--onto", "main"]);
    let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    write(&ws, "a.txt", "new\n");
    fit(&ws, &["land", "-m", "x"]);
    // Nothing moves where the branch is not checked out.
    assert_eq!(git(&s.repo, &["rev-parse", "HEAD"]), old);
    assert_eq!(read(&s.repo, "a.txt"), "1\n2\n3\n4\n5\n");
    fit(&s.repo, &["switch", "main"]);
    assert_eq!(read(&s.repo, "a.txt"), "new\n");
}

/// The files and their contents, from one side of a round trip to the other.
fn round_trip(names: &[&std::ffi::OsStr]) {
    let s = Sandbox::new();
    let ws = spawn(&s.repo, "one");
    let set = |dir: &Path, text: &str| {
        for name in names {
            fs::write(dir.join(name), text).unwrap();
        }
    };
    let all = |dir: &Path, text: &str| {
        for name in names {
            let content = fs::read_to_string(dir.join(name)).ok();
            assert_eq!(content.as_deref(), Some(text), "{name:?}");
        }
    };
    set(&ws, "one\n");
    fit(&ws, &["checkpoint"]);
    set(&ws, "two\n");
    fit(&ws, &["undo"]);
    all(&ws, "one\n");
    fit(&ws, &["land", "-m", "x", "--verify", "true"]);
    all(&s.repo, "one\n");
    is_clean(&s.repo);
    let shown = fit(&s.repo, &["files"])["files"].clone();
    let shown: Vec<&str> = shown
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap())
        .filter(|name| !["a.txt", "b.txt"].contains(name))
        .collect();
    assert_eq!(shown.len(), names.len());

    // What fit calls a file is what it takes for it.
    for name in shown {
        set(&ws, "edited\n");
        let path = format!("--path={name}");
        let out = fit(&ws, &["diff", &path]);
        assert_eq!(out["files"], json!([name]));
        fit(&ws, &["restore", "--", name]);
        let left = fit(&ws, &["diff"])["files"].as_array().unwrap().len();
        assert_eq!(left, names.len() - 1, "{name}");
        let of = format!("main:{name}");
        assert_eq!(fit(&s.repo, &["show", &of])["content"], "one\n");
        let line = format!("{name}:1");
        assert_eq!(fit(&s.repo, &["why", "--", &line])["file"], name);
        let args = ["history", "main", &path];
        let commits = fit(&s.repo, &args)["commits"].clone();
        assert_eq!(commits.as_array().unwrap().len(), 1, "{name}");
        let found = fit(&s.repo, &["grep", "one", "--", name]);
        assert_eq!(found["matches"][0]["path"], name);
    }

    // Conflicts have to be settled by name.
    set(&s.repo, "theirs\n");
    fit(&s.repo, &["commit", "-m", "Theirs"]);
    set(&ws, "mine\n");
    let (code, out) = raw(&ws, &["sync"]);
    assert_eq!(code, 3, "{out}");
    let details = &out["error"]["details"];
    let files = details["files"].as_array().unwrap();
    let files: Vec<&str> = files.iter().map(|f| f.as_str().unwrap()).collect();
    assert_eq!(files.len(), names.len());
    set(&ws, "both\n");
    let at = details["target_commit"].as_str().unwrap();
    fit(&ws, &[&["resolve", "--at", at, "--"], &files[..]].concat());
    fit(&ws, &["land", "-m", "y"]);
    all(&s.repo, "both\n");
    is_clean(&s.repo);
}

#[test]
fn file_names_can_hold_almost_anything() {
    let names = [
        "a b",
        " x ",
        "new\nline",
        "tab\t.txt",
        "\"quoted\"",
        "\"\\351\"",
        "back\\slash",
        "é",
        "-dash",
        "$(x)",
        "!not",
        "#sharp",
        "[ab]",
        "x*",
    ];
    round_trip(&names.map(std::ffi::OsStr::new));
}

/// macOS does not allow such names.
#[test]
#[cfg(target_os = "linux")]
fn file_names_need_not_be_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let names: [&[u8]; 3] = [b"caf\xe9.txt", b"\xff", b"\"\xfe\\"];
    round_trip(&names.map(std::ffi::OsStr::from_bytes));

    // They can be typed as they are, too, and a directory can have such a name.
    let s = Sandbox::new();
    let ws = spawn(&s.repo, "one");
    let dir = std::ffi::OsStr::from_bytes(b"d\xe9");
    fs::create_dir(ws.join(dir)).unwrap();
    fs::write(ws.join(dir).join("in"), "one\n").unwrap();
    fit(&ws, &["land", "-m", "x"]);
    fs::write(ws.join(dir).join("in"), "two\n").unwrap();
    for path in [&b"d\xe9/in"[..], b"d\xe9"] {
        let out = command(env!("CARGO_BIN_EXE_fit"), &ws)
            .args(["--json", "diff", "--path"])
            .arg(std::ffi::OsStr::from_bytes(path))
            .output()
            .unwrap();
        let out: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(out["files"], json!(["\"d\\351/in\""]));
    }
    let out = command(env!("CARGO_BIN_EXE_fit"), &ws)
        .arg("restore")
        .arg(dir)
        .output()
        .unwrap();
    assert!(out.status.success());
    let left = fs::read_to_string(ws.join(dir).join("in")).unwrap();
    assert_eq!(left, "one\n");
    assert_eq!(fs::read_dir(&ws).unwrap().count(), 4, "nothing else is new");
}

#[test]
#[cfg(target_os = "linux")]
fn names_can_differ_only_in_case() {
    let names = ["Name", "name", "NAME"];
    round_trip(&names.map(std::ffi::OsStr::new));
}

#[test]
fn a_change_of_case_arrives() {
    let s = Sandbox::new();
    let ws = spawn(&s.repo, "one");
    git(&s.repo, &["mv", "b.txt", "B.txt"]);
    git(&s.repo, &["commit", "-q", "-m", "Rename"]);
    fit(&ws, &["sync"]);
    let names = |dir: &Path| {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != ".git")
            .collect();
        names.sort();
        names
    };
    assert_eq!(names(&ws), ["B.txt", "a.txt"]);
    assert_eq!(fit(&ws, &["land", "-m", "x"])["landed"], false);
    fit(&s.repo, &["reset", "HEAD~1"]);
    assert_eq!(names(&s.repo), ["a.txt", "b.txt"]);
    is_clean(&s.repo);
}

#[test]
fn links_and_modes_are_kept_and_never_followed() {
    let s = Sandbox::new();
    let outside = s.next_to("outside");
    fs::create_dir(&outside).unwrap();
    write(&outside, "f", "precious\n");
    fs::create_dir(s.repo.join("d")).unwrap();
    commit(&s.repo, "d/f", "f\n");
    let ws = spawn(&s.repo, "one");
    symlink("nowhere", ws.join("broken")).unwrap();
    symlink("a.txt", ws.join("link")).unwrap();
    write(&ws, "run", "#!/bin/sh\n");
    fs::set_permissions(ws.join("run"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(ws.join("d")).unwrap();
    symlink(&outside, ws.join("d")).unwrap();
    fit(&ws, &["checkpoint"]);
    fit(&ws, &["undo"]);
    assert!(ws.join("d").symlink_metadata().unwrap().is_dir());
    let out = fit(&ws, &["log"]);
    let saved = out["checkpoints"][1]["id"].as_str().unwrap();
    fit(&ws, &["undo", "--to", saved]);
    fit(&ws, &["land", "-m", "x"]);
    let target = |name: &str| fs::read_link(s.repo.join(name)).unwrap();
    assert_eq!(target("broken"), Path::new("nowhere"));
    assert_eq!(target("link"), Path::new("a.txt"));
    assert_eq!(target("d"), outside);
    let mode = fs::metadata(s.repo.join("run")).unwrap().permissions();
    assert_eq!(mode.mode() & 0o111, 0o111);
    is_clean(&s.repo);
    fit(&s.repo, &["reset", "HEAD~1"]);
    assert_eq!(read(&s.repo, "d/f"), "f\n");
    assert_eq!(read(&outside, "f"), "precious\n");
}

#[test]
fn a_submodule_is_a_repository_of_its_own() {
    let s = Sandbox::new();
    let lib = s.next_to("lib");
    git(&s.repo, &["clone", "-q", ".", lib.to_str().unwrap()]);
    git(&s.repo, &["submodule", "-q", "add", "../lib", "lib"]);
    git(&s.repo, &["commit", "-q", "-m", "Use lib"]);
    let link = git(&s.repo, &["rev-parse", "main:lib"]);
    a_day_of_work(&s.repo);
    assert_eq!(git(&s.repo, &["rev-parse", "main:lib"]), link);

    // Work in it does not show up around it, but for the commit it is at.
    let inner = s.repo.join("lib");
    let ws = spawn(&inner, "one");
    assert_eq!(fit(&s.repo, &["status"])["changes"], json!([]));
    write(&ws, "b.txt", "new\n");
    fit(&ws, &["land", "-m", "Inner"]);
    assert_eq!(read(&inner, "b.txt"), "new\n");
    let out = fit(&s.repo, &["commit", "-m", "Newer lib"]);
    assert_eq!(out["files"], json!(["lib"]));
    assert_eq!(
        git(&s.repo, &["rev-parse", "main:lib"]),
        git(&inner, &["rev-parse", "HEAD"])
    );
    // A repository without commits cannot be recorded.
    git(&s.repo, &["init", "-q", "nested"]);
    write(&s.repo.join("nested"), "f", "f\n");
    let before = git(&s.repo, &["for-each-ref"]);
    fit_err(&s.repo, &["commit", "-m", "x"], "nested_repo");
    assert_eq!(git(&s.repo, &["for-each-ref"]), before);
}

#[test]
fn files_can_differ_on_disk_from_what_is_stored() {
    let s = Sandbox::new();
    let rules = "* text=auto\n*.bat eol=crlf\n*.up filter=up\n*.id ident\n";
    write(&s.repo, ".gitattributes", rules);
    git(&s.repo, &["config", "filter.up.clean", "tr a-z A-Z"]);
    git(&s.repo, &["config", "filter.up.smudge", "tr A-Z a-z"]);
    write(&s.repo, "x.bat", "a\r\nb\r\n");
    write(&s.repo, "x.up", "hello\n");
    write(&s.repo, "x.id", "$Id$\n");
    fit(&s.repo, &["commit", "-m", "Rules"]);
    assert_eq!(git(&s.repo, &["show", "main:x.bat"]), "a\nb");
    assert_eq!(git(&s.repo, &["show", "main:x.up"]), "HELLO");
    is_clean(&s.repo);

    let ws = spawn(&s.repo, "one");
    assert_eq!(read(&ws, "x.bat"), "a\r\nb\r\n");
    assert_eq!(read(&ws, "x.up"), "hello\n");
    assert_eq!(fit(&ws, &["land", "-m", "x"])["landed"], false);
    write(&ws, "x.bat", "a\r\nc\r\n");
    write(&ws, "x.up", "world\n");
    fit(&ws, &["checkpoint"]);
    fit(&ws, &["undo"]);
    assert_eq!(read(&ws, "x.bat"), "a\r\nb\r\n");
    write(&ws, "x.up", "world\n");
    fit(&ws, &["land", "-m", "x"]);
    assert_eq!(read(&s.repo, "x.up"), "world\n");
    assert_eq!(git(&s.repo, &["show", "main:x.up"]), "WORLD");
    is_clean(&s.repo);

    // One that has to work and does not: nothing half-made is left.
    git(&s.repo, &["config", "filter.up.required", "true"]);
    git(&s.repo, &["config", "filter.up.smudge", "false"]);
    let said = fit_err(&s.repo, &["spawn", "two"], "git_failed");
    assert!(said.contains("the filter 'up' failed"), "{said}");
    assert!(!ws.with_file_name("two").exists());
    assert_eq!(
        fit(&s.repo, &["list"])["workspaces"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn ids_in_files_are_those_of_git() {
    let s = Sandbox::new();
    write(
        &s.repo,
        ".gitattributes",
        "*.id ident\n*.bat ident eol=crlf\n",
    );
    let text = "$Id$ and $Id$\n$Idea costs 5$\n$Id: one\ntwo$\n";
    for name in ["a.id", "a.bat", "b.id"] {
        write(&s.repo, name, text);
    }
    fit(&s.repo, &["commit", "-m", "Ids"]);
    assert_eq!(git(&s.repo, &["show", "main:a.id"]), text.trim_end());

    let ws = spawn(&s.repo, "one");
    let by_git = s.next_to("by-git");
    let as_git_does = |name: &str| {
        let place = by_git.to_str().unwrap();
        git(
            &s.repo,
            &["worktree", "add", "-q", "--detach", place, "main"],
        );
        let there = read(&by_git, name);
        git(&s.repo, &["worktree", "remove", "--force", place]);
        there
    };
    for name in ["a.id", "a.bat", "b.id"] {
        let id = git(&s.repo, &["rev-parse", &format!("main:{name}")]);
        let here = read(&ws, name);
        assert!(
            here.starts_with(&format!("$Id: {id} $ and $Id: {id} $")),
            "{here}"
        );
        assert_eq!(here, as_git_does(name));
    }
    is_clean(&ws);
    assert_eq!(fit(&ws, &["land", "-m", "Nothing"])["landed"], false);

    // Edits next to an id change just what was edited, and the file gets its new id.
    let edited = read(&ws, "a.id").replace("costs 5", "costs 6");
    write(&ws, "a.id", &edited);
    fit(&ws, &["checkpoint"]);
    fit(&ws, &["undo"]);
    assert_eq!(read(&ws, "a.id"), as_git_does("a.id"));
    write(&ws, "a.id", &edited);
    fit(&ws, &["land", "-m", "Edit"]);
    let stored = text.trim_end().replace("costs 5", "costs 6");
    assert_eq!(git(&s.repo, &["show", "main:a.id"]), stored);
    assert_eq!(read(&s.repo, "a.id"), as_git_does("a.id"));
    is_clean(&s.repo);
}

#[test]
fn a_path_can_be_too_long_for_a_workspace() {
    // Deep directories next to the limit: they fit in the short path of the main working
    // tree, but not in that of a workspace.
    let s = Sandbox::new();
    let limit = if cfg!(target_os = "macos") {
        1024
    } else {
        4096
    };
    let part = "d".repeat(100);
    let room = limit - s.repo.as_os_str().len() - 20;
    let deep: Vec<&str> = vec![&part; room / 101];
    let mut dir = deep.join("/");
    dir += &format!("/{}", "e".repeat(room - dir.len()).trim_end_matches('/'));
    let dir = dir.trim_end_matches('/').to_string();
    fs::create_dir_all(s.repo.join(&dir)).unwrap();
    write(&s.repo, &format!("{dir}/f"), "deep\n");
    let out = fit(&s.repo, &["commit", "-m", "Deep"]);
    assert_eq!(out["files"], json!([format!("{dir}/f")]));
    let long = "a-workspace-with-a-long-name-to-go-over-the-limit";
    let (code, out) = raw(&s.repo, &["spawn", long]);
    assert_eq!(code, 1, "{out}");
    assert!(!s.next_to("proj.fit").join(long).exists());
    assert_eq!(fit(&s.repo, &["list"])["workspaces"], json!([]));
    // In a shorter place, it works.
    let short = s.tmp.path().join("w");
    fit(&s.repo, &["spawn", "w", "--path", short.to_str().unwrap()]);
    assert_eq!(read(&short, &format!("{dir}/f")), "deep\n");
}

#[test]
fn commits_can_be_empty_and_messages_in_any_encoding() {
    let s = Sandbox::new();
    git(&s.repo, &["commit", "-q", "--allow-empty", "-m", "Empty"]);
    let none = ["commit", "-q", "--allow-empty", "--allow-empty-message"];
    git(&s.repo, &[&none[..], &["-m", ""]].concat());
    let message = s.next_to("message");
    fs::write(&message, b"caf\xe9\n").unwrap();
    git(
        &s.repo,
        &[
            "-c",
            "i18n.commitEncoding=ISO-8859-1",
            "commit",
            "-q",
            "--allow-empty",
            "-F",
            message.to_str().unwrap(),
        ],
    );
    let out = fit(&s.repo, &["history"]);
    let subjects: Vec<&str> = out["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["message"].as_str().unwrap())
        .collect();
    assert_eq!(subjects[..3], ["caf\u{fffd}", "", "Empty"]);
    for rev in ["HEAD", "HEAD~1", "HEAD~2"] {
        assert_eq!(fit(&s.repo, &["show", rev])["commit"]["files"], json!([]));
    }
    let ws = spawn(&s.repo, "one");
    assert_eq!(fit(&ws, &["pick", "HEAD~2"])["changed"], false);
    assert_eq!(fit(&ws, &["revert", "HEAD~1"])["changed"], false);
    // A patch that cannot be shown as it is must not pass for one that can be applied.
    fs::write(ws.join("latin.txt"), b"caf\xe9\n").unwrap();
    let out = command(env!("CARGO_BIN_EXE_fit"), &ws)
        .arg("diff")
        .output()
        .unwrap();
    let warning = String::from_utf8(out.stderr).unwrap();
    assert!(warning.contains("cannot be applied"), "{warning}");
    a_day_of_work(&s.repo);
    let bisect = ["bisect", "--good", "main~3", "--run", "test ! -e new.txt"];
    fit(&s.repo, &bisect);
}
