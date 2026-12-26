//! End-to-end tests: real git repositories, driven through the fit binary.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

struct Sandbox {
    _tmp: TempDir,
    repo: PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim_end().into()
}

fn fit_command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fit"));
    cmd.current_dir(dir).arg("--json").args(args);
    cmd
}

fn fit_raw(dir: &Path, args: &[&str]) -> (i32, Value) {
    let out = fit_command(dir, args).output().unwrap();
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
    let (code, json) = fit_raw(dir, args);
    assert_eq!(code, 0, "fit {args:?}: {json}");
    assert_eq!(json["ok"], true);
    json
}

fn fit_err(dir: &Path, args: &[&str], code: &str) -> Value {
    let (status, json) = fit_raw(dir, args);
    assert_ne!(status, 0, "fit {args:?} should fail: {json}");
    assert_eq!(json["error"]["code"], code, "{json}");
    json
}

fn read(dir: &Path, file: &str) -> String {
    fs::read_to_string(dir.join(file)).unwrap()
}

fn write(dir: &Path, file: &str, text: &str) {
    fs::write(dir.join(file), text).unwrap();
}

impl Sandbox {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("proj");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Tester"]);
        git(&repo, &["config", "user.email", "tester@example.com"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        write(&repo, "a.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n");
        write(&repo, "b.txt", "b\n");
        write(&repo, ".gitignore", "cache/\n");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        Self { _tmp: tmp, repo }
    }

    fn spawn(&self, name: &str) -> PathBuf {
        let out = fit(&self.repo, &["spawn", name]);
        PathBuf::from(out["workspace"]["path"].as_str().unwrap())
    }
}

#[test]
fn land_makes_one_clean_commit_and_updates_the_checkout() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "new.txt", "hello\n");
    fit(&ws, &["checkpoint", "-m", "wip"]);
    fs::remove_file(ws.join("b.txt")).unwrap();
    let out = fit(&ws, &["land", "-m", "Add greeting"]);
    assert_eq!(out["landed"], true);
    assert_eq!(out["warning"], Value::Null);

    assert_eq!(read(&s.repo, "new.txt"), "hello\n");
    assert!(!s.repo.join("b.txt").exists());
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    assert_eq!(git(&s.repo, &["rev-list", "--count", "main"]), "2");
    assert_eq!(
        git(&s.repo, &["log", "-1", "--format=%an|%B"]),
        "Tester|Add greeting"
    );
    // Retrying is harmless.
    assert_eq!(fit(&ws, &["land", "-m", "again"])["landed"], false);
}

#[test]
fn checkpoint_is_idempotent_and_leaves_the_staging_area_alone() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "x.txt", "x");
    let args = [
        "checkpoint",
        "-m",
        "x",
        "--model",
        "m1",
        "--prompt",
        "do\nx",
    ];
    let first = fit(&ws, &args);
    assert_eq!(first["created"], true);
    assert_eq!(first["checkpoint"]["prompt"], "do\nx");
    assert_eq!(git(&ws, &["status", "--porcelain"]), "?? x.txt");

    let second = fit(&ws, &args);
    assert_eq!(second["created"], false);
    assert_eq!(second["checkpoint"]["id"], first["checkpoint"]["id"]);
}

#[test]
fn undo_walks_back_and_can_be_reversed() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    for v in ["v1", "v2"] {
        write(&ws, "f.txt", v);
        fit(&ws, &["checkpoint"]);
    }
    write(&ws, "f.txt", "unsaved");

    let undone = fit(&ws, &["undo"]);
    assert_eq!(undone["autosaved"], true);
    assert_eq!(read(&ws, "f.txt"), "v2");
    fit(&ws, &["undo"]);
    assert_eq!(read(&ws, "f.txt"), "v1");
    fit(&ws, &["undo"]);
    assert!(!ws.join("f.txt").exists());
    fit_err(&ws, &["undo"], "nothing_to_undo");

    let previous = undone["previous"].as_str().unwrap();
    fit(&ws, &["undo", "--to", previous]);
    assert_eq!(read(&ws, "f.txt"), "unsaved");
    fit(&ws, &["undo", "--steps", "2"]);
    assert_eq!(read(&ws, "f.txt"), "v1");
}

#[test]
fn undo_past_a_sync_never_reverts_landed_work() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&one, "one.txt", "1");
    fit(&one, &["checkpoint"]);
    write(&two, "two.txt", "2");
    fit(&two, &["land", "-m", "two"]);

    fit(&one, &["sync"]);
    assert_eq!(read(&one, "two.txt"), "2");
    fit(&one, &["undo"]);
    assert!(!one.join("two.txt").exists());
    fit(&one, &["land", "-m", "one"]);
    assert_eq!(read(&s.repo, "one.txt"), "1");
    assert_eq!(read(&s.repo, "two.txt"), "2");
}

#[test]
fn separate_edits_to_one_file_both_land() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&one, "a.txt", "ONE\n2\n3\n4\n5\n6\n7\n8\n9\n");
    write(&two, "a.txt", "1\n2\n3\n4\n5\n6\n7\n8\nTWO\n");

    let o = fit(&s.repo, &["overlaps"]);
    assert_eq!(o["overlaps"][0]["shared_files"][0], "a.txt");
    assert_eq!(o["overlaps"][0]["conflicts"].as_array().unwrap().len(), 0);

    fit(&one, &["land", "-m", "one"]);
    fit(&two, &["land", "-m", "two"]);
    assert_eq!(read(&s.repo, "a.txt"), "ONE\n2\n3\n4\n5\n6\n7\n8\nTWO\n");
}

#[test]
fn conflicts_are_predicted_and_change_nothing() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&one, "b.txt", "from one\n");
    write(&two, "b.txt", "from two\n");
    let o = fit(&s.repo, &["overlaps"]);
    assert_eq!(o["overlaps"][0]["conflicts"][0], "b.txt");

    fit(&one, &["land", "-m", "one"]);
    let tip = git(&s.repo, &["rev-parse", "main"]);
    let o = fit(&s.repo, &["overlaps"]);
    assert_eq!(o["target_conflicts"][0]["workspace"], "two");
    for args in [&["land", "-m", "two"][..], &["sync"]] {
        let (code, json) = fit_raw(&two, args);
        assert_eq!(code, 3);
        assert_eq!(json["error"]["details"]["files"][0], "b.txt");
    }
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), tip);
    assert_eq!(read(&two, "b.txt"), "from two\n");
}

#[test]
fn land_refuses_to_overwrite_local_edits() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "b.txt", "agent\n");
    write(&s.repo, "b.txt", "human\n");
    fit_err(&ws, &["land", "-m", "x"], "target_busy");
    assert_eq!(read(&s.repo, "b.txt"), "human\n");
    assert_eq!(git(&s.repo, &["rev-list", "--count", "main"]), "1");
}

#[test]
fn land_works_when_the_target_is_not_checked_out() {
    let s = Sandbox::new();
    git(&s.repo, &["branch", "side"]);
    let out = fit(&s.repo, &["spawn", "one", "--onto", "side"]);
    let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    write(&ws, "n.txt", "n");
    fit(&ws, &["land", "-m", "n"]);
    assert_eq!(git(&s.repo, &["show", "side:n.txt"]), "n");
    assert!(!s.repo.join("n.txt").exists());
}

#[test]
fn verified_land_needs_a_pass_for_these_exact_files() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    let land = ["land", "--verified", "-m", "x"];
    write(&ws, "n.txt", "bad");
    fit_err(&ws, &land, "not_verified");

    let check = ["checkpoint", "--verify", "echo noise; grep -q good n.txt"];
    let (code, json) = fit_raw(&ws, &check);
    assert_eq!(code, 4);
    assert_eq!(json["error"]["code"], "verify_failed");
    fit_err(&ws, &land, "not_verified");

    write(&ws, "n.txt", "good");
    fit(&ws, &check);
    write(&ws, "n.txt", "good, but edited since");
    fit_err(&ws, &land, "not_verified");
    fit(&ws, &check);
    assert_eq!(fit(&ws, &land)["landed"], true);
}

#[test]
fn dropped_work_can_be_brought_back() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "precious");
    let head = fit(&ws, &["drop"])["head"].as_str().unwrap().to_string();
    assert!(!ws.exists());
    assert_eq!(fit(&s.repo, &["list"])["workspaces"][0], Value::Null);

    fit(&s.repo, &["spawn", "one", "--from", &head]);
    assert_eq!(read(&ws, "n.txt"), "precious");
    fit(&ws, &["land", "-m", "back"]);
    assert_eq!(read(&s.repo, "n.txt"), "precious");
}

#[test]
fn an_agents_own_commits_stay_reachable() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "-q", "-m", "agent commit"]);
    let own = git(&ws, &["rev-parse", "HEAD"]);
    write(&ws, "m.txt", "m");
    fit(&ws, &["land", "-m", "all"]);
    assert_eq!(read(&s.repo, "n.txt"), "n");
    git(
        &s.repo,
        &["merge-base", "--is-ancestor", &own, "refs/fit/ws/one"],
    );
}

#[test]
fn warm_copies_ignored_paths_only() {
    let s = Sandbox::new();
    fs::create_dir(s.repo.join("cache")).unwrap();
    write(&s.repo, "cache/big", "built");
    fit_err(
        &s.repo,
        &["spawn", "one", "--warm", "b.txt"],
        "invalid_warm_path",
    );
    fit_err(
        &s.repo,
        &["spawn", "one", "--warm", "../x"],
        "invalid_warm_path",
    );
    let out = fit(&s.repo, &["spawn", "one", "--warm", "cache"]);
    let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    assert_eq!(read(&ws, "cache/big"), "built");
    let list = fit(&s.repo, &["list"]);
    assert_eq!(list["workspaces"][0]["unsaved"], false);
}

#[test]
fn names_are_checked() {
    let s = Sandbox::new();
    for bad in ["../x", "a/b", ".hid", "_repo", "x.lock", "a..b", ""] {
        fit_err(&s.repo, &["spawn", bad], "invalid_name");
    }
    s.spawn("one");
    fit_err(&s.repo, &["spawn", "one"], "workspace_exists");
    fit_err(&s.repo, &["checkpoint"], "no_workspace");
    fit_err(&s.repo, &["log", "-w", "nope"], "unknown_workspace");
}

#[test]
fn many_agents_can_land_at_once() {
    let s = Sandbox::new();
    let start = |i: usize, dir: &Path, args: &[&str]| {
        fit_command(dir, args)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("agent {i}: {e}"))
    };
    let names: Vec<String> = (0..8).map(|i| format!("agent{i}")).collect();
    let spawns: Vec<_> = (0..8)
        .map(|i| start(i, &s.repo, &["spawn", &names[i]]))
        .collect();
    for mut c in spawns {
        assert!(c.wait().unwrap().success());
    }
    let lands: Vec<_> = (0..8)
        .map(|i| {
            let ws = s.repo.with_file_name("proj.fit").join(&names[i]);
            write(&ws, &format!("{i}.txt"), "x");
            start(i, &ws, &["land", "-m", &names[i]])
        })
        .collect();
    for mut c in lands {
        assert!(c.wait().unwrap().success());
    }
    assert_eq!(git(&s.repo, &["rev-list", "--count", "main"]), "9");
    for i in 0..8 {
        assert_eq!(read(&s.repo, &format!("{i}.txt")), "x");
    }
}

/// How many git processes one fit command starts.
fn git_processes(s: &Sandbox, dir: &Path, args: &[&str]) -> usize {
    let trace = s.repo.with_file_name("trace");
    let _ = fs::remove_file(&trace);
    let out = fit_command(dir, args)
        .env("GIT_TRACE2_EVENT", &trace)
        .output()
        .unwrap();
    assert!(out.status.success(), "fit {args:?}");
    fs::read_to_string(&trace)
        .unwrap_or_default()
        .matches("\"event\":\"start\"")
        .count()
}

#[test]
fn everyday_commands_start_few_git_processes() {
    if std::env::var_os("FIT_GIT_ONLY").is_some() {
        return;
    }
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "x.txt", "x");
    assert_eq!(git_processes(&s, &ws, &["checkpoint"]), 1);
    assert_eq!(git_processes(&s, &ws, &["checkpoint"]), 1);
    assert_eq!(git_processes(&s, &ws, &["list"]), 1);
    assert_eq!(git_processes(&s, &ws, &["overlaps"]), 1);
    assert_eq!(git_processes(&s, &ws, &["log"]), 0);
}

#[test]
fn edits_right_after_spawn_are_noticed() {
    let s = Sandbox::new();
    for i in 0..5 {
        let ws = s.spawn(&format!("w{i}"));
        // Same size and nearly the same time as the file git just wrote.
        write(&ws, "b.txt", "c\n");
        assert_eq!(fit(&ws, &["checkpoint"])["created"], true);
    }
    let list = fit(&s.repo, &["list"]);
    let rows = list["workspaces"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row["name"], format!("w{i}"));
        assert_eq!(row["changed_files"], serde_json::json!(["b.txt"]));
        assert_eq!(row["behind"], 0);
    }
    let overlaps = fit(&s.repo, &["overlaps"]);
    assert_eq!(overlaps["overlaps"].as_array().unwrap().len(), 10);
}

#[test]
fn git_and_fit_agree_on_checkpoints() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    fs::create_dir_all(ws.join("deep/er")).unwrap();
    write(&ws, "deep/er/ü.txt", "x");
    fs::remove_file(ws.join("a.txt")).unwrap();
    std::os::unix::fs::symlink("deep", ws.join("link")).unwrap();
    // A file that becomes a link is one changed file, not two.
    fs::remove_file(ws.join("b.txt")).unwrap();
    std::os::unix::fs::symlink("deep", ws.join("b.txt")).unwrap();
    let made = fit(&ws, &["checkpoint"]);
    let tree = made["checkpoint"]["tree"].as_str().unwrap();
    git(&ws, &["add", "-A"]);
    assert_eq!(git(&ws, &["write-tree"]), tree);
    git(&s.repo, &["fsck", "--strict"]);
    let list = fit(&s.repo, &["list"]);
    assert_eq!(
        list["workspaces"][0]["changed_files"],
        serde_json::json!(["a.txt", "b.txt", "deep/er/ü.txt", "link"])
    );
}

#[test]
fn ref_hooks_still_run() {
    use std::os::unix::fs::PermissionsExt;
    let s = Sandbox::new();
    let ws = s.spawn("one");
    let log = s.repo.with_file_name("hook.log");
    let hook = s.repo.join(".git/hooks/reference-transaction");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, format!("#!/bin/sh\ncat >> '{}'\n", log.display())).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    write(&ws, "x.txt", "x");
    fit(&ws, &["checkpoint"]);
    assert!(fs::read_to_string(log).unwrap().contains("refs/fit/ws/one"));
}

#[test]
fn repositories_only_git_can_read_still_work() {
    let s = Sandbox::new();
    // Not every supported git has reftable.
    let migrated = Command::new("git")
        .arg("-C")
        .arg(&s.repo)
        .args(["refs", "migrate", "--ref-format=reftable"])
        .output()
        .unwrap();
    if !migrated.status.success() {
        return;
    }
    let ws = s.spawn("one");
    write(&ws, "x.txt", "x");
    fit(&ws, &["checkpoint"]);
    fit(&ws, &["undo"]);
    assert!(!ws.join("x.txt").exists());
    write(&ws, "y.txt", "y");
    fit(&ws, &["land", "-m", "y"]);
    assert_eq!(read(&s.repo, "y.txt"), "y");
}
