//! What is different on Windows: `\` in paths, line ends, links, and files in use.
#![cfg(windows)]

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output();
    let out = out.unwrap();
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {why}");
    String::from_utf8(out.stdout).unwrap().trim_end().into()
}

fn raw(dir: &Path, args: &[&str]) -> (bool, Value) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fit"));
    let out = cmd.current_dir(dir).arg("--json").args(args).output();
    let out = out.unwrap();
    let json = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("fit {args:?}: {e}: {out:?}"));
    (out.status.success(), json)
}

fn fit(dir: &Path, args: &[&str]) -> Value {
    let (ok, json) = raw(dir, args);
    assert!(ok, "fit {args:?}: {json}");
    json
}

fn sandbox() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("proj");
    fs::create_dir_all(repo.join("src")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    for (key, value) in [("user.name", "T"), ("user.email", "t@example.com")] {
        git(&repo, &["config", key, value]);
    }
    fs::write(repo.join("src/a.txt"), "one\ntwo\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "first"]);
    (tmp, repo)
}

fn spawn(repo: &Path, name: &str) -> PathBuf {
    let made = fit(repo, &["spawn", name]);
    made["workspace"]["path"].as_str().unwrap().into()
}

#[test]
fn work_lands_and_git_agrees() {
    let (_tmp, repo) = sandbox();
    let ws = spawn(&repo, "one");
    assert!(
        !ws.to_string_lossy().starts_with(r"\\?\"),
        "{}",
        ws.display()
    );
    // Git finds its way from the workspace to the repository and back.
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    assert!(git(&repo, &["worktree", "list"]).contains("proj.fit/one"));
    fs::create_dir(ws.join("new")).unwrap();
    fs::write(ws.join(r"new\b.txt"), "b\n").unwrap();
    let test = "test -f new/b.txt && test -n \"$FIT_PORT\"";
    fit(&ws, &["land", "-m", "Add b", "--verify", test]);
    assert_eq!(git(&repo, &["show", "main:new/b.txt"]), "b");
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    // Names with `\`, as they are typed here, in every place that takes one.
    let why = fit(&repo, &["why", r"src\a.txt:1"]);
    assert_eq!(why["file"], "src/a.txt", "{why}");
    let files = fit(&repo, &["files", r"new\b.txt"]);
    assert!(files.to_string().contains("new/b.txt"), "{files}");
}

#[test]
fn a_workspace_can_be_dropped_from_inside() {
    let (_tmp, repo) = sandbox();
    let ws = spawn(&repo, "one");
    let mut shell = Command::new("ping")
        .args(["-n", "60", "127.0.0.1"])
        .stdout(std::process::Stdio::null())
        .current_dir(&ws)
        .spawn()
        .unwrap();
    fit(&ws, &["drop"]);
    assert!(!ws.join("src").exists());
    assert!(!git(&repo, &["worktree", "list"]).contains("one"));
    // The empty directory is not in the way of the next one.
    assert!(spawn(&repo, "one").join("src/a.txt").exists());
    shell.kill().unwrap();
    shell.wait().unwrap();
}

#[test]
fn what_windows_does_not_know_stays_as_it_was() {
    let (_tmp, repo) = sandbox();
    git(&repo, &["config", "core.symlinks", "false"]);
    git(&repo, &["update-index", "--chmod=+x", "src/a.txt"]);
    let target = git(&repo, &["rev-parse", "HEAD:src/a.txt"]);
    git(
        &repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{target},link"),
        ],
    );
    git(&repo, &["commit", "-qm", "modes"]);
    git(&repo, &["checkout", "-q", "."]);
    let ws = spawn(&repo, "one");
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    fs::write(ws.join("src/a.txt"), "changed\n").unwrap();
    fit(&ws, &["land", "-m", "Change a"]);
    let tree = git(&repo, &["ls-tree", "-r", "main"]);
    assert!(tree.contains("100755 blob"), "{tree}");
    assert!(tree.contains("120000 blob"), "{tree}");
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}

#[test]
fn line_ends_are_converted_as_git_does_it() {
    let (_tmp, repo) = sandbox();
    git(&repo, &["config", "core.autocrlf", "true"]);
    let ws = spawn(&repo, "one");
    assert_eq!(fs::read(ws.join("src/a.txt")).unwrap(), b"one\r\ntwo\r\n");
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    fs::write(ws.join("b.txt"), "1\r\n2\r\n").unwrap();
    fit(&ws, &["land", "-m", "Add b"]);
    assert_eq!(git(&repo, &["cat-file", "-s", "main:b.txt"]), "4");
}

#[test]
fn names_that_windows_cannot_have_change_nothing() {
    let (_tmp, repo) = sandbox();
    let blob = git(&repo, &["rev-parse", "HEAD:src/a.txt"]);
    git(&repo, &["config", "core.protectNTFS", "false"]);
    git(
        &repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{blob},aux.txt"),
        ],
    );
    git(&repo, &["commit", "-qm", "a device"]);
    let (ok, said) = raw(&repo, &["spawn", "one"]);
    assert!(!ok);
    assert_eq!(said["error"]["code"], "impossible_name", "{said}");
}
