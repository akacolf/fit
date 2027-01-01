//! End-to-end tests: real git repositories, driven through the fit binary.

mod os;

use serde_json::{Value, json};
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

/// On Windows, a directory that someone is in cannot be removed.
#[cfg(unix)]
#[test]
fn a_directory_that_is_gone_is_named_with_the_way_out() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    let fit = env!("CARGO_BIN_EXE_fit");
    let out = Command::new("sh")
        .current_dir(&ws)
        .env("PWD", &ws)
        .args(["-c", "\"$0\" drop && \"$0\" list", fit])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(said.contains("error[directory_gone]"), "{said}");
    let main = s.repo.file_name().unwrap().to_str().unwrap();
    assert!(said.trim_end().ends_with(&format!("/{main}")), "{said}");
}

#[test]
fn undo_leaves_files_that_are_ignored_again() {
    let s = Sandbox::new();
    write(&s.repo, ".gitignore", "deps/\n*.env\n");
    git(&s.repo, &["add", "."]);
    git(&s.repo, &["commit", "-qm", "ignore"]);
    let ws = s.spawn("one");
    fs::create_dir_all(ws.join("deps/a")).unwrap();
    write(&ws, "deps/a/x", "installed");
    write(&ws, "my.env", "secret");

    // By hand. What was new in that state still goes.
    fs::remove_file(ws.join(".gitignore")).unwrap();
    write(&ws, "new.txt", "new");
    fit(&ws, &["checkpoint"]);
    let undone = fit(&ws, &["undo"]);
    assert_eq!(read(&ws, ".gitignore"), "deps/\n*.env\n");
    assert_eq!(read(&ws, "deps/a/x"), "installed");
    assert_eq!(read(&ws, "my.env"), "secret");
    assert!(!ws.join("new.txt").exists());
    assert_eq!(fit(&ws, &["status"])["changes"], json!([]));

    // There and back again, as long as they are the same.
    let previous = undone["previous"].as_str().unwrap();
    fit(&ws, &["undo", "--to", previous]);
    assert!(!ws.join(".gitignore").exists());
    assert_eq!(read(&ws, "new.txt"), "new");
    fit(&ws, &["undo"]);
    assert_eq!(read(&ws, "deps/a/x"), "installed");

    // Only some of it is ignored again.
    write(&ws, ".gitignore", "");
    fit(&ws, &["checkpoint"]);
    write(&ws, ".gitignore", "deps/\n");
    fit(&ws, &["checkpoint"]);
    fit(&ws, &["undo", "--steps", "2"]);
    assert_eq!(read(&ws, "my.env"), "secret");
    assert_eq!(read(&ws, "deps/a/x"), "installed");

    // The rules are as before, but what was saved meanwhile is still part of the workspace.
    fs::remove_file(ws.join(".gitignore")).unwrap();
    fit(&ws, &["checkpoint"]);
    write(&ws, ".gitignore", "deps/\n*.env\n");
    write(&ws, "new.txt", "new");
    fit(&ws, &["checkpoint"]);
    fit(&ws, &["undo", "--steps", "2"]);
    assert_eq!(read(&ws, "deps/a/x"), "installed");
    assert!(!ws.join("new.txt").exists());

    // A command that changes the rules is one step.
    fit(&ws, &["revert", "main"]);
    assert_ne!(read(&ws, ".gitignore"), "deps/\n*.env\n");
    fit(&ws, &["undo"]);
    assert_eq!(read(&ws, ".gitignore"), "deps/\n*.env\n");
    assert_eq!(read(&ws, "deps/a/x"), "installed");
    assert_eq!(read(&ws, "my.env"), "secret");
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
fn overlaps_merges_only_what_changed() {
    let s = Sandbox::new();
    let spaces: Vec<PathBuf> = (0..4).map(|i| s.spawn(&format!("w{i}"))).collect();
    for (i, ws) in spaces.iter().enumerate() {
        write(ws, "b.txt", &format!("from {i}\n"));
    }
    let merges = || {
        let trace = s.repo.with_file_name("merges");
        let _ = fs::remove_file(&trace);
        let out = fit_command(&s.repo, &["overlaps"])
            .env("FIT_TRACE", &trace)
            .output()
            .unwrap();
        let count = fs::read_to_string(&trace)
            .unwrap_or_default()
            .matches("merge\n")
            .count();
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["ok"], true, "{json}");
        (count, json)
    };
    let conflicting = |json: &Value| {
        let pairs = json["overlaps"].as_array().unwrap();
        assert_eq!(pairs.len(), 6);
        pairs
            .iter()
            .filter(|p| p["conflicts"] == serde_json::json!(["b.txt"]))
            .count()
    };
    let (count, first) = merges();
    assert_eq!((count, conflicting(&first)), (6, 6));
    let (count, again) = merges();
    assert_eq!((count, &again), (0, &first), "all remembered");

    // Only the pairs of the workspace that changed are merged.
    write(&spaces[0], "b.txt", "something new\n");
    let (count, json) = merges();
    assert_eq!((count, conflicting(&json)), (3, 6));

    // The same files as in w1: those merges are known, except with w1 itself.
    write(&spaces[0], "b.txt", "from 1\n");
    let (count, json) = merges();
    assert_eq!((count, conflicting(&json)), (1, 5));

    // Landed work is merged with too: one target merge for each that is left.
    fit(&spaces[3], &["land", "-m", "x"]);
    let (_, json) = merges();
    assert_eq!(json["target_conflicts"].as_array().unwrap().len(), 3);
    let (count, _) = merges();
    assert_eq!(count, 0);

    // How git merges can change without any file in a workspace changing.
    write(&s.repo, ".gitattributes", "b.txt merge=union\n");
    let (count, json) = merges();
    assert!(count > 0);
    assert_eq!(json["target_conflicts"], serde_json::json!([]));
    git(&s.repo, &["config", "merge.renames", "false"]);
    assert!(merges().0 > 0);

    write(&s.repo, ".git/fit/merges.json", "broken");
    assert_eq!(merges().1, json);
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

#[cfg(unix)]
#[test]
fn landing_never_reaches_through_a_link() {
    let s = Sandbox::new();
    fs::create_dir(s.repo.join("lib")).unwrap();
    for file in ["lib/gone.txt", "lib/new.txt"] {
        write(&s.repo, file, "old\n");
    }
    git(&s.repo, &["add", "."]);
    git(&s.repo, &["commit", "-q", "-m", "lib"]);
    let ws = s.spawn("one");

    // Someone moves the directory away and puts a link in its place.
    let away = s.repo.with_file_name("away");
    fs::rename(s.repo.join("lib"), &away).unwrap();
    os::symlink(&away, s.repo.join("lib")).unwrap();
    for change in ["delete", "write"] {
        match change {
            "delete" => fs::remove_file(ws.join("lib/gone.txt")).unwrap(),
            _ => write(&ws, "lib/new.txt", "new\n"),
        }
        fit_err(&ws, &["land", "-m", change], "target_busy");
        assert!(s.repo.join("lib").is_symlink());
        assert_eq!(read(&away, "gone.txt"), "old\n");
        assert_eq!(read(&away, "new.txt"), "old\n");
        fit(&ws, &["undo"]);
    }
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
    for bad in [
        "../x", "/a", "a/", "a//b", ".hid", "_repo", "x.lock", "a..b", "",
    ] {
        fit_err(&s.repo, &["spawn", bad], "invalid_name");
    }
    s.spawn("one");
    fit_err(&s.repo, &["spawn", "one"], "workspace_exists");
    fit_err(&s.repo, &["checkpoint"], "no_workspace");
    fit_err(&s.repo, &["log", "-w", "nope"], "unknown_workspace");
}

/// Have new workspaces called `slow` wait, after their files are written, for the file that
/// is returned.
fn slow_spawns(s: &Sandbox) -> (PathBuf, PathBuf) {
    let (begun, go) = (s.repo.with_file_name("begun"), s.repo.with_file_name("go"));
    let hook = s.repo.join(".git/hooks/post-checkout");
    let text = format!(
        "#!/bin/sh\ncase \"$PWD\" in */slow) touch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done;; esac\n",
        begun.display(),
        go.display()
    );
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, text).unwrap();
    os::make_runnable(&hook);
    (begun, go)
}

#[test]
fn nobody_waits_for_the_files_of_a_new_workspace() {
    let s = Sandbox::new();
    let one = s.spawn("one");
    let (begun, go) = slow_spawns(&s);
    let slow = start(&s.repo, &["spawn", "slow"]);
    wait_until("its files are written", || begun.exists());

    write(&one, "1.txt", "1");
    let mut others = vec![start(&one, &["land", "-m", "one"])];
    others.push(start(&s.repo, &["spawn", "two"]));
    let done = |c: &mut std::process::Child| c.try_wait().unwrap().is_some();
    wait_until("others are done", || others.iter_mut().all(done));
    // Forgets working trees that are gone, and not the one that is on its way.
    fs::remove_dir_all(s.repo.with_file_name("proj.fit").join("two")).unwrap();
    fit(&s.repo, &["drop", "-w", "two"]);
    assert_eq!(read(&s.repo, "1.txt"), "1");

    fs::write(&go, "").unwrap();
    let (code, json) = finish(slow);
    assert_eq!(code, 0, "{json}");
    let ws = PathBuf::from(json["workspace"]["path"].as_str().unwrap());
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    write(&ws, "2.txt", "2");
    assert_eq!(fit(&ws, &["land", "-m", "two"])["landed"], true);
    assert_eq!(read(&s.repo, "1.txt"), "1");
}

#[test]
fn a_branch_can_go_while_a_workspace_for_it_is_made() {
    let s = Sandbox::new();
    git(&s.repo, &["branch", "gone"]);
    let (begun, go) = slow_spawns(&s);
    let slow = start(&s.repo, &["spawn", "slow", "--onto", "gone"]);
    wait_until("its files are written", || begun.exists());
    fit(&s.repo, &["branch", "gone", "--delete"]);
    fs::write(&go, "").unwrap();
    let (code, json) = finish(slow);
    assert_eq!(code, 1, "{json}");
    assert_eq!(json["error"]["code"], "unknown_branch", "{json}");
    // Nothing is left that would be in the way.
    assert!(!s.repo.with_file_name("proj.fit").join("slow").exists());
    s.spawn("slow");
}

#[test]
fn a_task_is_claimed_by_one_workspace() {
    let s = Sandbox::new();
    let spaces: Vec<PathBuf> = (0..6).map(|i| s.spawn(&format!("w{i}"))).collect();
    // Everyone wants the same one.
    let args = ["claim", "Fix issue 12"];
    let tries: Vec<_> = spaces.iter().map(|ws| start(ws, &args)).collect();
    let mut won = Vec::new();
    for (i, child) in tries.into_iter().enumerate() {
        match finish(child) {
            (0, _) => won.push(i),
            (_, json) => assert_eq!(json["error"]["code"], "claimed", "{json}"),
        }
    }
    assert_eq!(won.len(), 1, "{won:?}");
    let (winner, other) = (&spaces[won[0]], &spaces[(won[0] + 1) % 6]);
    let name = format!("w{}", won[0]);

    // The same words are the same task, and asking again is fine.
    fit(winner, &["claim", " fix  ISSUE 12"]);
    let e = fit_err(other, &["claim", "docs", "fix issue 12"], "claimed");
    let holder = &e["error"]["details"]["claims"][0];
    assert_eq!(holder["workspace"], *name, "{e}");
    assert!(holder["last_active_unix"].as_u64().unwrap() > 0);
    // All or nothing.
    let claims = fit(&s.repo, &["claim"]);
    assert_eq!(claims["claims"].as_array().unwrap().len(), 1, "{claims}");
    let list = fit(&s.repo, &["list"]);
    assert_eq!(list["workspaces"][won[0]]["claims"][0], "Fix issue 12");

    // Only the holder can give it up, but others can take it.
    let none = fit(other, &["claim", "--release"]);
    assert_eq!(none["released"], serde_json::json!([]));
    let out = fit(other, &["claim", "fix issue 12", "docs", "--take"]);
    assert_eq!(out["taken_from"][0]["workspace"], *name);
    fit_err(winner, &["claim", "fix issue 12"], "claimed");
    fit(other, &["claim", "--release", "Docs"]);
    fit(winner, &["claim", "docs"]);

    // It goes away with the workspace, also for a new one of the same name.
    let gone = format!("w{}", (won[0] + 1) % 6);
    fit(&s.repo, &["drop", "-w", &gone]);
    s.spawn(&gone);
    let claims = fit(&s.repo, &["claim"]);
    assert_eq!(claims["claims"].as_array().unwrap().len(), 1, "{claims}");
    fit(winner, &["claim", "fix issue 12"]);

    fit_err(&s.repo, &["claim", "x"], "no_workspace");
    fit_err(winner, &["claim", " "], "bad_arguments");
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

#[cfg(unix)]
/// The PATH with a `git` in front that leaves a trace and fails.
fn without_git(s: &Sandbox) -> (std::ffi::OsString, PathBuf) {
    let (dir, called) = (
        s.repo.with_file_name("bin"),
        s.repo.with_file_name("called"),
    );
    fs::create_dir_all(&dir).unwrap();
    let git = dir.join("git");
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> '{}'\nexit 97\n",
        called.display()
    );
    fs::write(&git, script).unwrap();
    os::make_runnable(&git);
    let old = std::env::var_os("PATH").unwrap();
    let all = std::iter::once(dir).chain(std::env::split_paths(&old));
    (std::env::join_paths(all).unwrap(), called)
}

#[cfg(unix)]
#[test]
fn no_git_is_needed() {
    let s = Sandbox::new();
    let (path, called) = without_git(&s);
    let run = |dir: &Path, args: &[&str]| {
        let out = fit_command(dir, args).env("PATH", &path).output().unwrap();
        let shown = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "fit {args:?}: {shown}");
        assert!(!called.exists(), "fit {args:?} ran git");
        serde_json::from_str::<Value>(&shown).unwrap()
    };
    let one = run(&s.repo, &["spawn", "one"]);
    let one = PathBuf::from(one["workspace"]["path"].as_str().unwrap());
    let two = run(&s.repo, &["spawn", "two"]);
    let two = PathBuf::from(two["workspace"]["path"].as_str().unwrap());
    write(&one, "a.txt", "one\n2\n3\n4\n5\n6\n7\n8\n9\n");
    write(&two, "a.txt", "1\n2\n3\n4\n5\n6\n7\n8\nnine\n");
    for args in [
        &["status"][..],
        &["checkpoint", "-m", "x"],
        &["log"],
        &["list"],
        &["diff"],
        &["diff", "--stat"],
        &["overlaps"],
        &["undo"],
    ] {
        run(&one, args);
    }
    write(&one, "a.txt", "one\n2\n3\n4\n5\n6\n7\n8\n9\n");
    run(&one, &["land", "-m", "one", "--verify", "true"]);
    run(&one, &["why", "a.txt:1"]);
    run(&two, &["sync"]);
    run(&two, &["land", "-m", "two"]);
    for args in [
        &["status"][..],
        &["history", "--path", "a.txt"],
        &["show", "main"],
        &["branch", "other", "--from", "main~1"],
        &["switch", "other"],
        &["merge", "main"],
        &["branch", "other", "--rename", "that"],
        &["switch", "main"],
        &["branch", "that", "--delete"],
        &["tag", "v1", "-m", "one"],
        &["tag"],
        &["config", "a.b", "c"],
        &["remote"],
        &["check", "--verify", "true"],
        &["bisect", "--good", "main~2", "--run", "grep -q '^9' a.txt"],
        &["drop", "--workspace", "one"],
    ] {
        run(&s.repo, args);
    }
    assert_eq!(read(&s.repo, "a.txt"), "one\n2\n3\n4\n5\n6\n7\n8\nnine\n");
    git(&s.repo, &["fsck", "--strict"]);
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");
}

/// Merging has to give what git gives, conflicts included.
#[test]
fn merges_are_those_of_git() {
    let s = Sandbox::new();
    // Always the same numbers, so that a failure can be repeated.
    let mut seed = 7u64;
    let mut random = move |below: u64| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % below
    };
    let lines: String = (0..30).map(|i| format!("line {i}\n")).collect();
    for name in ["f0", "f1", "f2"] {
        write(&s.repo, name, &lines.replace("line", name));
    }
    git(&s.repo, &["add", "."]);
    git(&s.repo, &["commit", "-q", "-m", "files"]);
    let (mut clean, mut conflicts) = (0, 0);
    for round in 0..12 {
        let spaces = ["x", "y"].map(|side| s.spawn(&format!("{side}{round}")));
        for ws in &spaces {
            for name in ["f0", "f1", "f2"] {
                let Ok(old) = fs::read_to_string(ws.join(name)) else {
                    continue;
                };
                match random(8) {
                    0 => fs::remove_file(ws.join(name)).unwrap(),
                    1 => fs::rename(ws.join(name), ws.join(format!("{name}-{round}"))).unwrap(),
                    2 => {}
                    _ => {
                        let mut all: Vec<String> = old.lines().map(String::from).collect();
                        let at = random(5) as usize; // often close to each other
                        all[at] = format!("edit {}", random(1000));
                        write(ws, name, &(all.join("\n") + "\n"));
                    }
                }
            }
        }
        let [one, two] = &spaces;
        fit(one, &["land", "-m", "one"]);
        fit(two, &["save"]);
        let theirs = format!("refs/fit/ws/y{round}");
        let out = Command::new("git")
            .arg("-C")
            .arg(&s.repo)
            .args(["merge-tree", "--write-tree", "--name-only", "main", &theirs])
            .output()
            .unwrap();
        let shown = String::from_utf8(out.stdout).unwrap();
        let (code, landed) = fit_raw(two, &["land", "-m", "two"]);
        if out.status.success() {
            clean += 1;
            assert_eq!(code, 0, "round {round}: {landed}");
            let tree = git(&s.repo, &["rev-parse", "main^{tree}"]);
            assert_eq!(shown.trim(), tree, "round {round}");
        } else {
            conflicts += 1;
            assert_eq!(code, 3, "round {round}: {landed}");
            // The first line is the tree, and messages follow an empty one.
            let files: Vec<&str> = shown
                .lines()
                .skip(1)
                .take_while(|l| !l.is_empty())
                .collect();
            assert_eq!(
                landed["error"]["details"]["files"],
                serde_json::json!(files)
            );
        }
    }
    assert!(clean > 1 && conflicts > 1, "{clean} and {conflicts}");
}

#[test]
fn filters_of_the_repository_are_used() {
    let s = Sandbox::new();
    git(&s.repo, &["config", "filter.swap.clean", "tr ab ba"]);
    git(&s.repo, &["config", "filter.swap.smudge", "tr ab ba"]);
    git(&s.repo, &["config", "filter.swap.required", "true"]);
    write(&s.repo, ".gitattributes", "*.swap filter=swap\n");
    write(&s.repo, "x.swap", "aab\n");
    git(&s.repo, &["add", "."]);
    git(&s.repo, &["commit", "-q", "-m", "filtered"]);
    let ws = s.spawn("one");
    assert_eq!(read(&ws, "x.swap"), "aab\n");
    assert_eq!(fit(&ws, &["checkpoint"])["created"], false);
    write(&ws, "x.swap", "aaa\n");
    fit(&ws, &["land", "-m", "x"]);
    assert_eq!(git(&s.repo, &["show", "main:x.swap"]), "bbb");
    assert_eq!(read(&s.repo, "x.swap"), "aaa\n");
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");

    // Never store a file as it is if its filter does not work.
    git(&s.repo, &["config", "filter.swap.clean", "false"]);
    write(&ws, "x.swap", "secret\n");
    assert_ne!(fit_raw(&ws, &["checkpoint"]).0, 0);
}

#[test]
fn files_are_put_back_if_not_all_can_be_written() {
    let s = Sandbox::new();
    for (key, value) in [("clean", "cat"), ("smudge", "cat"), ("required", "true")] {
        git(&s.repo, &["config", &format!("filter.big.{key}"), value]);
    }
    write(&s.repo, ".gitattributes", "*.big filter=big\n");
    write(&s.repo, "old.big", "old\n");
    git(&s.repo, &["add", "."]);
    git(&s.repo, &["commit", "-q", "-m", "filtered"]);
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&one, "a.txt", "changed\n");
    fs::remove_file(one.join("b.txt")).unwrap();
    write(&one, "new.txt", "new\n");
    write(&one, "old.big", "changed\n");
    write(&one, "z.big", "new\n");
    let before = read(&s.repo, "a.txt");

    // Such as Git LFS when its server cannot be reached.
    git(&s.repo, &["config", "filter.big.smudge", "false"]);
    let same = |dir: &Path| {
        assert_eq!(read(dir, "a.txt"), before);
        assert_eq!(read(dir, "b.txt"), "b\n");
        assert_eq!(read(dir, "old.big"), "old\n");
        assert!(!dir.join("new.txt").exists() && !dir.join("z.big").exists());
    };
    fit_err(&one, &["land", "-m", "x"], "target_busy");
    same(&s.repo);
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");
    git(&s.repo, &["config", "filter.big.smudge", "cat"]);
    fit(&one, &["land", "-m", "x"]);
    assert_eq!(read(&s.repo, "z.big"), "new\n");

    git(&s.repo, &["config", "filter.big.smudge", "false"]);
    fit_err(&two, &["sync"], "workspace_busy");
    same(&two);
    git(&s.repo, &["config", "filter.big.smudge", "cat"]);
    fit(&two, &["sync"]);
    assert_eq!(read(&two, "a.txt"), "changed\n");
}

#[test]
fn commits_and_tags_are_signed_if_git_would() {
    let s = Sandbox::new();
    let key = s.repo.with_file_name("key");
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "t", "-f"])
        .arg(&key)
        .status();
    if !made.is_ok_and(|s| s.success()) {
        return;
    }
    let public = fs::read_to_string(key.with_extension("pub")).unwrap();
    let signers = s.repo.with_file_name("signers");
    let email = git(&s.repo, &["config", "user.email"]);
    fs::write(&signers, format!("{email} {public}")).unwrap();
    for (name, value) in [
        ("gpg.format", "ssh"),
        ("user.signingKey", key.to_str().unwrap()),
        ("gpg.ssh.allowedSignersFile", signers.to_str().unwrap()),
        ("commit.gpgSign", "true"),
        ("tag.gpgSign", "true"),
    ] {
        git(&s.repo, &["config", name, value]);
    }
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    fit(&ws, &["land", "-m", "signed"]);
    git(&s.repo, &["verify-commit", "main"]);
    fit(&s.repo, &["tag", "v1", "-m", "signed"]);
    git(&s.repo, &["verify-tag", "v1"]);
}

#[test]
fn big_workspaces_are_written_by_several_workers() {
    let cores = std::thread::available_parallelism().unwrap().get();
    let s = Sandbox::new();
    fs::create_dir(s.repo.join("many")).unwrap();
    for i in 0..300 {
        write(&s.repo, &format!("many/{i}"), &format!("{i}\n"));
    }
    git(&s.repo, &["add", "."]);
    git(&s.repo, &["commit", "-q", "-m", "many"]);
    let workers = |name: &str| {
        let trace = s.repo.with_file_name(format!("trace-{name}"));
        let out = fit_command(&s.repo, &["spawn", name])
            .env("FIT_TRACE", &trace)
            .output()
            .unwrap();
        assert!(out.status.success());
        let ws = s.repo.with_file_name("proj.fit").join(name);
        assert_eq!(read(&ws, "many/299"), "299\n");
        assert_eq!(git(&ws, &["status", "--porcelain"]), "");
        fs::read_to_string(&trace).unwrap_or_default()
    };
    if cores > 1 {
        assert_eq!(workers("one"), format!("writers {cores}\n"));
    }
    // Whoever has chosen a number gets it.
    git(&s.repo, &["config", "checkout.workers", "1"]);
    assert_eq!(workers("two"), "");
}

#[test]
fn a_killed_spawn_can_be_repeated_unless_there_is_work() {
    let s = Sandbox::new();
    let out = fit_command(&s.repo, &["spawn", "one"])
        .env("FIT_DIE_AT", "announced")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(137));
    let list = fit(&s.repo, &["list"]);
    assert_eq!(list["workspaces"], serde_json::json!([]));
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    fit(&ws, &["checkpoint"]);

    // What was saved in a workspace whose file is lost stays.
    let saved = git(&s.repo, &["rev-parse", "refs/fit/ws/one"]);
    fs::remove_file(s.repo.join(".git/fit/workspaces/one.json")).unwrap();
    let again = s.repo.with_file_name("again");
    let again = again.to_str().unwrap();
    let out = fit_command(&s.repo, &["spawn", "one", "--path", again]);
    assert!(!{ out }.output().unwrap().status.success());
    assert_eq!(git(&s.repo, &["rev-parse", "refs/fit/ws/one"]), saved);
    assert!(!Path::new(again).exists());

    // Nor does one that cannot be made leave anything.
    fs::create_dir(s.repo.with_file_name("full")).unwrap();
    write(&s.repo.with_file_name("full"), "x", "x");
    let full = s.repo.with_file_name("full");
    fit_err(
        &s.repo,
        &["spawn", "two", "--path", full.to_str().unwrap()],
        "path_exists",
    );
    assert_eq!(git(&s.repo, &["for-each-ref", "refs/fit/ws/two"]), "");
    s.spawn("two");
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

#[cfg(unix)]
#[test]
fn git_and_fit_agree_on_checkpoints() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    fs::create_dir_all(ws.join("deep/er")).unwrap();
    write(&ws, "deep/er/ü.txt", "x");
    fs::remove_file(ws.join("a.txt")).unwrap();
    os::symlink("deep", ws.join("link")).unwrap();
    // A file that becomes a link is one changed file, not two.
    fs::remove_file(ws.join("b.txt")).unwrap();
    os::symlink("deep", ws.join("b.txt")).unwrap();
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
    let s = Sandbox::new();
    let ws = s.spawn("one");
    let log = s.repo.with_file_name("hook.log");
    let hook = s.repo.join(".git/hooks/reference-transaction");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, format!("#!/bin/sh\ncat >> '{}'\n", log.display())).unwrap();
    os::make_runnable(&hook);
    write(&ws, "x.txt", "x");
    fit(&ws, &["checkpoint"]);
    assert!(fs::read_to_string(log).unwrap().contains("refs/fit/ws/one"));
}

#[test]
fn repositories_with_reftables_work() {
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

// --- verified landing

/// Start a command in the background and collect its exit code and JSON later.
fn start(dir: &Path, args: &[&str]) -> std::process::Child {
    fit_command(dir, args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

fn finish(child: std::process::Child) -> (i32, Value) {
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap(),
        serde_json::from_slice(&out.stdout).unwrap(),
    )
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..600 {
        if done() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("gave up waiting until {what}");
}

/// Requests waiting to be landed.
fn queued(s: &Sandbox) -> usize {
    fs::read_dir(s.repo.join(".git/fit/queue"))
        .unwrap()
        .filter(|e| {
            let path = e.as_ref().unwrap().path();
            path.extension().is_some_and(|x| x == "json")
        })
        .count()
}

#[test]
fn files_edited_during_verification_do_not_count_as_tested() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "bad");
    // The command itself makes the files good.
    let e = fit_err(
        &ws,
        &["checkpoint", "--verify", "printf good > n.txt"],
        "changed_during_verify",
    );
    assert_eq!(e["error"]["details"]["files"][0], "n.txt");
    assert_eq!(e["error"]["details"]["checkpoint"]["verify"], Value::Null);
    write(&ws, "n.txt", "bad");
    fit_err(&ws, &["land", "--verified", "-m", "x"], "not_verified");

    // Someone else makes them good while the command runs.
    let started = s.repo.with_file_name("started");
    let go = s.repo.with_file_name("go");
    let command = format!(
        "touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; grep -q good n.txt",
        started.display(),
        go.display()
    );
    let run = start(&ws, &["checkpoint", "--verify", &command]);
    wait_until("the test runs", || started.exists());
    write(&ws, "n.txt", "good");
    fs::write(&go, "").unwrap();
    let (code, json) = finish(run);
    assert_eq!(code, 4);
    assert_eq!(json["error"]["code"], "changed_during_verify");
    write(&ws, "n.txt", "bad");
    fit_err(&ws, &["land", "--verified", "-m", "x"], "not_verified");
}

#[test]
fn land_verify_tests_the_merged_result() {
    let s = Sandbox::new();
    // Each is fine alone, and they merge cleanly, but not both may exist.
    let check = "test ! -e x || test ! -e y";
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&one, "x", "");
    write(&two, "y", "");
    let out = fit(&one, &["land", "-m", "x", "--verify", check]);
    assert_eq!(out["landed"], true);
    assert_eq!(out["verify"]["command"], check);
    assert_eq!(out["warning"], Value::Null);

    let tip = git(&s.repo, &["rev-parse", "main"]);
    let shown = format!("echo why it failed; {check}");
    let (code, json) = fit_raw(&two, &["land", "-m", "y", "--verify", &shown]);
    assert_eq!(code, 4);
    assert_eq!(json["error"]["code"], "verify_failed");
    assert_eq!(json["error"]["details"]["output"], "why it failed");
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), tip);
    assert!(two.join("y").exists() && !two.join("x").exists());

    // Nothing is left behind.
    assert_eq!(queued(&s), 0);
    assert_eq!(
        git(&s.repo, &["worktree", "list"]).lines().count(),
        4,
        "main, one, two and the checkout for tests"
    );
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");
}

#[test]
fn land_verify_ignores_what_is_not_in_the_commit() {
    let s = Sandbox::new();
    fs::create_dir(s.repo.join("cache")).unwrap();
    write(&s.repo, "cache/dep", "from main");
    let out = fit(&s.repo, &["spawn", "one", "--warm", "cache"]);
    let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    write(&ws, "n.txt", "n");
    write(&ws, "cache/only-here", "forgotten dependency");
    let land = |verify| ["land", "-m", "n", "--verify", verify];
    fit_err(&ws, &land("test -e cache/only-here"), "verify_failed");
    // A command may not repair the files it is testing either.
    fit_err(&ws, &land("echo fixed > b.txt"), "changed_during_verify");
    // Warmed paths are there, and new files such as reports are fine.
    let ok = "echo r > report.txt; test \"$(cat cache/dep)\" = 'from main'";
    assert_eq!(fit(&ws, &land(ok))["landed"], true);
    assert!(!s.repo.join("report.txt").exists());
}

#[test]
fn a_command_cannot_outrun_its_time_limit() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    // Each process starts another and waits for it. It ends by itself after 200, so
    // that nothing goes on forever if this fails.
    let script = s.repo.with_file_name("chain.sh");
    let beat = s.repo.with_file_name("beat");
    let text = format!(
        "[ $1 -gt 0 ] || exit 0\necho >> '{}'\nsleep 0.02\nsh \"$0\" $(($1 - 1)) &\nwait\n",
        beat.display()
    );
    fs::write(&script, text).unwrap();
    let command = format!("sh '{}' 200", script.display());
    let args = [
        "land",
        "-m",
        "n",
        "--verify",
        &command,
        "--verify-timeout",
        "1",
    ];
    // On a busy computer, the time can be up before the first line is written.
    let beats = || fs::metadata(&beat).map_or(0, |m| m.len());
    // Several times, as it depends on what was just starting at that moment.
    for _ in 0..3 {
        let _ = fs::remove_file(&beat);
        let e = fit_err(&ws, &args, "verify_failed");
        assert_eq!(e["error"]["details"]["timed_out"], true);
        assert_eq!(e["error"]["details"]["left_running"], false);
        let before = beats();
        assert!(before < 200, "it was still going");
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert_eq!(beats(), before, "something is still running");
    }
}

#[test]
fn what_outlives_the_time_limit_is_reported() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    // Its parent is gone when the time is up, so nothing tells where it came from.
    let command = "(sleep 8 &); sleep 60";
    let args = [
        "land",
        "-m",
        "n",
        "--verify",
        command,
        "--verify-timeout",
        "1",
    ];
    let e = fit_err(&ws, &args, "verify_failed");
    assert_eq!(e["error"]["details"]["timed_out"], true);
    // Windows knows it all the same, and has stopped it.
    assert_eq!(e["error"]["details"]["left_running"], !cfg!(windows));
    if cfg!(windows) {
        return;
    }
    let message = e["error"]["message"].as_str().unwrap();
    assert!(message.ends_with("is still running"), "{message}");
}

#[cfg(unix)]
#[test]
fn land_verify_stops_commands_that_hang() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    // A name of its own: the same test may be running elsewhere on this machine.
    let sleep = format!("sleep 98765.{}", std::process::id());
    let hang = format!("{sleep} & wait");
    let args = [
        "land",
        "-m",
        "n",
        "--verify",
        &hang,
        "--verify-timeout",
        "1",
    ];
    let e = fit_err(&ws, &args, "verify_failed");
    assert_eq!(e["error"]["details"]["timed_out"], true);
    let left = Command::new("pgrep")
        .args(["-f", &format!("^{sleep}")])
        .output();
    assert!(left.unwrap().stdout.is_empty(), "the command lives on");
}

#[test]
fn a_batch_shares_runs_and_singles_out_the_bad_change() {
    let s = Sandbox::new();
    let runs = s.repo.with_file_name("runs");
    let go = s.repo.with_file_name("go");
    let command = format!(
        "echo run >> '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; test ! -e bad.txt",
        runs.display(),
        go.display()
    );
    let names: Vec<String> = (0..8).map(|i| format!("w{i}")).collect();
    let spaces: Vec<PathBuf> = names.iter().map(|n| s.spawn(n)).collect();
    for (i, ws) in spaces.iter().enumerate() {
        let file = if i == 5 {
            "bad.txt".into()
        } else {
            format!("{i}.txt")
        };
        write(ws, &file, "x");
    }
    let land = |i: usize| start(&spaces[i], &["land", "-m", &names[i], "--verify", &command]);
    // Hold up the first until all others are in the queue.
    let mut lands = vec![land(0)];
    wait_until("the first is being tested", || runs.exists());
    lands.extend((1..8).map(land));
    wait_until("all are queued", || queued(&s) == 8);
    fs::write(&go, "").unwrap();

    for (i, child) in lands.into_iter().enumerate() {
        let (code, json) = finish(child);
        assert_eq!(code, if i == 5 { 4 } else { 0 }, "{i}: {json}");
        assert_eq!(s.repo.join(format!("{i}.txt")).exists(), i != 5);
    }
    assert!(!s.repo.join("bad.txt").exists());
    assert_eq!(git(&s.repo, &["rev-list", "--count", "main"]), "8");
    // One for the first, then 7 -> 3 + 4 -> 2 + 2 -> 1 + 1, some of them known.
    let runs = fs::read_to_string(runs).unwrap().lines().count();
    assert!(runs <= 7, "{runs} runs");
}

#[test]
fn who_has_landed_does_not_wait_for_the_tests_of_others() {
    let s = Sandbox::new();
    let file = |name: &str| s.repo.with_file_name(name);
    let (runs, go) = (file("runs"), file("go"));
    let (failed, again, end) = (file("failed"), file("again"), file("end"));
    // The bad change fails along with the others, and then, on its own, takes long.
    let command = format!(
        "echo run >> '{}'; while [ ! -e '{}' ]; do sleep 0.05; done
         [ -e bad.txt ] || exit 0
         [ -e '{2}' ] || {{ touch '{2}'; exit 1; }}
         touch '{3}'; while [ ! -e '{4}' ]; do sleep 0.05; done; exit 1",
        runs.display(),
        go.display(),
        failed.display(),
        again.display(),
        end.display()
    );
    let names = ["first", "serves", "good", "bad"];
    let spaces: Vec<PathBuf> = names.iter().map(|n| s.spawn(n)).collect();
    let mut lands = Vec::new();
    for (i, (name, ws)) in names.iter().zip(&spaces).enumerate() {
        write(ws, &format!("{name}.txt"), "x");
        let args = ["land", "-m", name, "--verify", &command, "--reruns", "1"];
        lands.push(start(ws, &args));
        // One after the other, as the oldest is served first.
        wait_until("it is queued", || queued(&s) == i + 1);
        if i == 0 {
            wait_until("the first is being tested", || runs.exists());
        }
    }
    fs::write(&go, "").unwrap();
    wait_until("the bad one is tested again", || again.exists());
    // Whoever tests it has the turn. The others that landed are done all the same.
    let mut done = 0;
    wait_until("two of the three that landed are done", || {
        done = lands[..3]
            .iter_mut()
            .filter_map(|run| run.try_wait().unwrap())
            .count();
        done >= 2
    });
    assert!(lands[3].try_wait().unwrap().is_none());
    fs::write(&end, "").unwrap();
    for (name, child) in names.iter().zip(lands) {
        let (code, json) = finish(child);
        assert_eq!(code, if *name == "bad" { 4 } else { 0 }, "{name}: {json}");
    }
    assert_eq!(queued(&s), 0);
}

#[test]
fn the_bad_change_can_be_looked_for_in_several_places_at_once() {
    let s = Sandbox::new();
    let (runs, go) = (s.repo.with_file_name("runs"), s.repo.with_file_name("go"));
    // After the first run and that of the batch, four have to be there at the same time.
    let command = format!(
        "echo run >> '{0}'; count() {{ wc -l < '{0}'; }}; n=$(count)
         while [ ! -e '{1}' ]; do sleep 0.05; done
         if [ $n -gt 2 ]; then
           for i in $(seq 600); do [ $(count) -ge 6 ] && break; sleep 0.05; done
           [ $(count) -ge 6 ] || exit 9
         fi
         test ! -e bad.txt",
        runs.display(),
        go.display()
    );
    fit_err(&s.repo, &["config", "fit.job", "4"], "bad_arguments");
    fit(&s.repo, &["config", "fit.jobs", "4"]);
    let spaces: Vec<PathBuf> = (0..11).map(|i| s.spawn(&format!("w{i}"))).collect();
    let file = |i| match i {
        6 => "bad.txt".into(),
        _ => format!("{i}.txt"),
    };
    let mut lands = Vec::new();
    for (i, ws) in spaces.iter().enumerate() {
        write(ws, &file(i), "x");
        let mut args = vec!["land", "-m", "x", "--verify", &command];
        if i == 3 {
            args.extend(["--jobs", "8"]); // the others allow only four
        }
        lands.push(start(ws, &args));
        if i == 0 {
            wait_until("the first is being tested", || runs.exists());
        }
    }
    wait_until("all are queued", || queued(&s) == 11);
    fs::write(&go, "").unwrap();

    for (i, child) in lands.into_iter().enumerate() {
        let (code, json) = finish(child);
        assert_eq!(code, if i == 6 { 4 } else { 0 }, "{i}: {json}");
        if i == 6 {
            assert_eq!(json["error"]["code"], "verify_failed", "{json}");
            assert_eq!(json["error"]["details"]["exit_code"], 1, "{json}");
        }
        assert_eq!(s.repo.join(file(i)).exists(), i != 6);
    }
    assert_eq!(git(&s.repo, &["rev-list", "--count", "main"]), "11");
    // Only one of the checkouts is kept.
    let kept = fs::read_dir(s.repo.with_file_name("proj.fit")).unwrap();
    let kept = kept.filter(|e| {
        let name = e.as_ref().unwrap().file_name();
        name.to_string_lossy().starts_with("_verify-")
    });
    assert_eq!(kept.count(), 1);
}

#[test]
fn the_number_of_tests_at_once_has_to_make_sense() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    fit_err(&ws, &["land", "-m", "n", "--jobs", "2"], "bad_arguments");
    let land = ["land", "-m", "n", "--verify", "true"];
    for wrong in ["0", "many"] {
        fit(&s.repo, &["config", "fit.jobs", wrong]);
        fit_err(&ws, &land, "bad_setting");
    }
    // Without a test, the setting does not matter.
    assert_eq!(fit(&ws, &["land", "-m", "n"])["landed"], true);
}

#[test]
fn a_change_that_only_conflicts_with_a_failing_one_still_lands() {
    let s = Sandbox::new();
    let go = s.repo.with_file_name("go");
    let begun = s.repo.with_file_name("begun");
    let command = format!(
        "touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; test \"$(cat b.txt)\" != bad",
        begun.display(),
        go.display()
    );
    let (first, bad, good) = (s.spawn("first"), s.spawn("bad"), s.spawn("good"));
    write(&first, "f.txt", "f");
    write(&bad, "b.txt", "bad\n");
    write(&good, "b.txt", "good\n");
    let land = |ws: &Path| start(ws, &["land", "-m", "x", "--verify", &command]);
    let a = land(&first);
    wait_until("the first is being tested", || begun.exists());
    let b = land(&bad);
    wait_until("the bad one is queued", || queued(&s) == 2);
    let c = land(&good);
    wait_until("the good one is queued", || queued(&s) == 3);
    fs::write(&go, "").unwrap();
    assert_eq!(finish(a).0, 0);
    assert_eq!(finish(b).1["error"]["code"], "verify_failed");
    assert_eq!(finish(c).0, 0);
    assert_eq!(read(&s.repo, "b.txt"), "good\n");
}

#[test]
fn a_moved_target_is_tested_again_and_later_edits_are_kept() {
    let s = Sandbox::new();
    let go = s.repo.with_file_name("go");
    let begun = s.repo.with_file_name("begun");
    // Fails once landed work and this change come together.
    let command = format!(
        "touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; test ! -e rival.txt",
        begun.display(),
        go.display()
    );
    for rival in [false, true] {
        let ws = s.spawn(if rival { "two" } else { "one" });
        write(&ws, "a.txt", &format!("{rival}\n2\n3\n4\n5\n6\n7\n8\n9\n"));
        let run = start(&ws, &["land", "-m", "x", "--verify", &command]);
        wait_until("it is being tested", || begun.exists());
        // The workspace is not locked meanwhile.
        write(
            &ws,
            "a.txt",
            &format!("{rival}\n2\n3\n4\n5\n6\n7\n8\nlater\n"),
        );
        fit(&ws, &["checkpoint", "-m", "later"]);
        if rival {
            write(&s.repo, "rival.txt", "r");
            git(&s.repo, &["add", "."]);
            git(&s.repo, &["commit", "-q", "-m", "rival"]);
        }
        fs::write(&go, "").unwrap();
        let (code, json) = finish(run);
        assert_eq!(code, if rival { 4 } else { 0 }, "{json}");
        assert!(read(&ws, "a.txt").ends_with("later\n"));
        assert!(!read(&s.repo, "a.txt").contains("later"));
        if !rival {
            assert_eq!(json["warning"], Value::Null);
            let list = fit(&s.repo, &["list"]);
            assert_eq!(list["workspaces"][0]["behind"], 0);
            assert_eq!(git(&ws, &["diff", "--stat"]).lines().count(), 2);
        }
        fs::remove_file(&go).unwrap();
        fs::remove_file(&begun).unwrap();
    }
}

#[test]
fn a_killed_landing_does_not_block_the_queue() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&one, "1.txt", "1");
    write(&two, "2.txt", "2");
    let begun = s.repo.with_file_name("begun");
    let command = format!("touch '{}'; sleep 5", begun.display());
    let mut run = start(&one, &["land", "-m", "1", "--verify", &command]);
    wait_until("it is being tested", || begun.exists());
    run.kill().unwrap();
    run.wait().unwrap();
    fit(&two, &["land", "-m", "2", "--verify", "true"]);
    assert_eq!(git(&s.repo, &["rev-list", "--count", "main"]), "2");
    assert_eq!(queued(&s), 0);
    let left = fs::read_dir(s.repo.with_file_name("proj.fit")).unwrap();
    // On Windows, the test that still runs keeps the empty directory it is in.
    let kept = usize::from(cfg!(windows));
    let left = left.count();
    assert!(
        (3..=3 + kept).contains(&left),
        "two workspaces and one checkout for tests: {left}"
    );
    fit(&one, &["land", "-m", "1", "--verify", "true"]);
}

#[test]
fn landings_on_other_branches_do_not_wait() {
    let s = Sandbox::new();
    git(&s.repo, &["branch", "release/1"]);
    let one = s.spawn("one");
    let out = fit(&s.repo, &["spawn", "two", "--onto", "release/1"]);
    let two = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    write(&one, "1.txt", "1");
    write(&two, "2.txt", "2");
    let begun = s.repo.with_file_name("begun");
    let go = s.repo.with_file_name("go");
    let held = format!(
        "touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; test -e 1.txt && test ! -e 2.txt",
        begun.display(),
        go.display()
    );
    let slow = start(&one, &["land", "-m", "1", "--verify", &held]);
    wait_until("main is being tested", || begun.exists());

    // Lands, in a checkout of its own, while the tests for main still run.
    let quick = "test -e 2.txt && test ! -e 1.txt";
    let out = fit(&two, &["land", "-m", "2", "--verify", quick]);
    assert_eq!(out["landed"], true);
    assert_eq!(git(&s.repo, &["show", "release/1:2.txt"]), "2");
    assert_eq!(git(&s.repo, &["rev-list", "--count", "main"]), "1");
    // Neither does dropping a workspace wait, nor take the checkout in use.
    fit(&two, &["drop"]);

    fs::write(&go, "").unwrap();
    let (code, json) = finish(slow);
    assert_eq!(code, 0, "{json}");
    assert_eq!(read(&s.repo, "1.txt"), "1");
    assert_eq!(test_sites(&s).len(), 1, "one is kept");

    fit(&one, &["drop"]);
    assert!(test_sites(&s).is_empty());
    let state = s.repo.join(".git/fit");
    assert_eq!(fs::read_dir(state.join("idle-sites")).unwrap().count(), 0);
    let left = fs::read_dir(state.join("locks"))
        .unwrap()
        .filter(|e| {
            let name = e.as_ref().unwrap().file_name();
            name.to_string_lossy().starts_with("_verify-")
        })
        .count();
    assert_eq!(left, 0, "no locks of checkouts that are gone");
}

/// Dies at every step of a landing in turn. Whatever was reached, no work is
/// lost, nothing is stuck and trying again finishes the job.
#[test]
fn a_landing_can_be_killed_at_every_step() {
    // Those from "moved" on die after the branch has the change.
    let steps = [
        ("filed", false),
        ("checked-out", false),
        ("tested", false),
        ("recorded", false),
        ("moved", true),
        ("answered", true),
        ("switched", true),
        ("followed", true),
    ];
    let trials = steps.map(|(step, on_main)| {
        std::thread::spawn(move || {
            let s = Sandbox::new();
            let (one, two) = (s.spawn("one"), s.spawn("two"));
            // Landed work that `one` has not seen yet.
            write(&two, "2.txt", "2");
            fit(&two, &["land", "-m", "two"]);
            write(&one, "1.txt", "1");
            write(&one, "a.txt", "ONE\n2\n3\n4\n5\n6\n7\n8\n9\n");
            let land = ["land", "-m", "one", "--verify", "test -e 1.txt"];
            let out = fit_command(&one, &land)
                .env("FIT_DIE_AT", step)
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(137), "{step} was not reached");
            assert!(out.stdout.is_empty());
            let landed = git(&s.repo, &["log", "--format=%s", "main"]);
            assert_eq!(landed.lines().any(|l| l == "one"), on_main, "{step}");
            assert_eq!(read(&one, "1.txt"), "1", "{step}");

            // Others can go on, also with files that `one` was just given.
            write(&two, "2.txt", "2, again");
            let other = ["land", "-m", "more", "--verify", "true"];
            assert_eq!(fit(&two, &other)["landed"], true, "{step}");

            let again = fit(&one, &land);
            assert_eq!(again["landed"], !on_main, "{step}: {again}");
            fit(&one, &["sync"]);
            for dir in [&s.repo, &one] {
                assert_eq!(read(dir, "1.txt"), "1", "{step}");
                assert_eq!(read(dir, "2.txt"), "2, again", "{step}");
                assert!(read(dir, "a.txt").starts_with("ONE"), "{step}");
            }
            let landed = git(&s.repo, &["log", "--format=%s", "main"]);
            let count = landed.lines().filter(|l| *l == "one").count();
            assert_eq!(count, 1, "{step}: landed exactly once");
            assert_eq!(git(&s.repo, &["status", "--porcelain"]), "", "{step}");
            assert_eq!(queued(&s), 0, "{step}");
            assert_eq!(test_sites(&s).len(), 1, "{step}");
            git(&s.repo, &["fsck", "--strict"]);
        })
    });
    let failed = trials.map(|t| t.join().is_err());
    let failed: Vec<_> = steps.iter().zip(failed).filter(|(_, f)| *f).collect();
    assert!(failed.is_empty(), "{failed:?}");
}

#[test]
fn a_killed_sync_never_brings_back_what_others_deleted() {
    for step in ["switched", "followed"] {
        let s = Sandbox::new();
        let (one, two) = (s.spawn("one"), s.spawn("two"));
        write(&two, "old.txt", "old");
        fit(&two, &["land", "-m", "add"]);
        write(&one, "1.txt", "1");
        let out = fit_command(&one, &["sync"])
            .env("FIT_DIE_AT", step)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(137));
        // Edits made after the crash are the agent's own.
        write(&one, "b.txt", "mine\n");
        fs::remove_file(two.join("old.txt")).unwrap();
        fit(&two, &["land", "-m", "delete"]);

        let list = fit(&s.repo, &["list"]);
        let changed = &list["workspaces"][0]["changed_files"];
        assert_eq!(*changed, serde_json::json!(["1.txt", "b.txt"]), "{step}");
        assert_eq!(fit(&one, &["land", "-m", "one"])["landed"], true);
        assert!(!s.repo.join("old.txt").exists(), "{step}");
        assert_eq!(read(&s.repo, "b.txt"), "mine\n");
        assert_eq!(git(&one, &["status", "--porcelain"]), "", "{step}");
    }
}

#[test]
fn land_verify_keeps_each_authors_name() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    let out = fit_command(&ws, &["land", "-m", "n", "--verify", "true"])
        .env("GIT_AUTHOR_NAME", "Agent Smith")
        .env("GIT_AUTHOR_EMAIL", "smith@example.com")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        git(&s.repo, &["log", "-1", "--format=%an|%ae|%cn"]),
        "Agent Smith|smith@example.com|Tester"
    );
}

#[test]
fn land_verify_refuses_to_overwrite_local_edits() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "b.txt", "agent\n");
    write(&s.repo, "b.txt", "human\n");
    fit_err(&ws, &["land", "-m", "x", "--verify", "true"], "target_busy");
    assert_eq!(read(&s.repo, "b.txt"), "human\n");
    assert_eq!(git(&s.repo, &["for-each-ref", "refs/fit/landed"]), "");
}

// --- background saves

#[test]
fn a_save_without_changes_keeps_the_trees_for_the_next_one() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    fs::create_dir(ws.join("deep")).unwrap();
    write(&ws, "deep/n.txt", "n");
    // Git writes the index again as long as a file is as new as the index, in seconds.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    fit(&ws, &["save"]);
    fit(&ws, &["save"]);
    let index = || fs::read(s.repo.join(".git/fit/index/one")).unwrap();
    let stored = index();
    // A directory whose tree is known, with the number of files below it.
    assert!(stored.windows(6).any(|w| w == b"deep\x001"));
    fit(&ws, &["save"]);
    assert!(index() == stored, "it was written again");
    write(&ws, "deep/n.txt", "m");
    fit(&ws, &["save"]);
    assert_eq!(git(&s.repo, &["show", "refs/fit/ws/one:deep/n.txt"]), "m");
}

#[test]
fn an_edit_right_after_a_save_is_never_missed() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    for i in 10..30 {
        // Of the same size each time, so that only the time can tell.
        write(&ws, "n.txt", &i.to_string());
        fit(&ws, &["save"]);
        let tree = git(&s.repo, &["show", "refs/fit/ws/one:n.txt"]);
        assert_eq!(tree, i.to_string());
        if i % 2 == 0 {
            fit(&ws, &["save"]);
        }
    }
}

#[test]
fn background_saves_are_a_net_that_undo_skips() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "f.txt", "v1");
    fit(&ws, &["checkpoint", "-m", "v1"]);
    let mut lost = Value::Null;
    for v in ["draft 1", "draft 2"] {
        write(&ws, "f.txt", v);
        let saved = fit(&ws, &["save"]);
        assert_eq!(saved["saved"], true);
        lost = saved["checkpoint"]["id"].clone();
    }
    assert_eq!(fit(&ws, &["save"])["saved"], false);
    let log = fit(&ws, &["log"]);
    assert_eq!(log["hidden_saves"], 2);
    assert_eq!(log["checkpoints"].as_array().unwrap().len(), 2);
    let all = fit(&ws, &["log", "--all"]);
    assert_eq!(all["checkpoints"].as_array().unwrap().len(), 4);

    git(&ws, &["clean", "-fdq"]);
    assert!(!ws.join("f.txt").exists());
    fit(&ws, &["undo", "--to", lost.as_str().unwrap()]);
    assert_eq!(read(&ws, "f.txt"), "draft 2");
    fit(&ws, &["undo"]);
    assert_eq!(read(&ws, "f.txt"), "v1");

    // An explicit checkpoint of files that were already saved still counts.
    write(&ws, "f.txt", "v3");
    fit(&ws, &["save"]);
    assert_eq!(fit(&ws, &["checkpoint"])["created"], true);
    assert_eq!(fit(&ws, &["checkpoint"])["created"], false);
    write(&ws, "f.txt", "v4");
    fit(&ws, &["undo"]);
    assert_eq!(read(&ws, "f.txt"), "v3");
}

#[test]
fn undoing_a_sync_returns_to_work_that_was_only_saved() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&two, "two.txt", "2");
    fit(&two, &["land", "-m", "two"]);
    write(&one, "one.txt", "1");
    fit(&one, &["save"]);
    fit(&one, &["sync"]);
    fit(&one, &["undo"]);
    assert_eq!(read(&one, "one.txt"), "1");
    assert!(!one.join("two.txt").exists());
}

#[test]
fn watch_rescues_the_main_working_tree() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    let mut watch = fit_command(&s.repo, &["watch", "--interval", "1"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let saved = |args: &[&str], n: usize| {
        let log = fit(&s.repo, args);
        log["checkpoints"].as_array().unwrap().len() >= n
    };
    write(&s.repo, "b.txt", "days of work\n");
    write(&s.repo, "new.txt", "never added\n");
    git(&s.repo, &["add", "b.txt"]);
    write(&ws, "w.txt", "w");
    wait_until("both are saved", || {
        saved(&["log", "--main"], 2) && saved(&["log", "-w", "one", "--all"], 2)
    });
    fit_err(&s.repo, &["watch"], "already_watching");
    watch.kill().unwrap();
    watch.wait().unwrap();
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    assert_eq!(git(&s.repo, &["diff", "--cached", "--name-only"]), "b.txt");

    git(&s.repo, &["reset", "-q", "--hard"]);
    git(&s.repo, &["clean", "-fdq"]);
    assert_eq!(read(&s.repo, "b.txt"), "b\n");
    fit(&s.repo, &["undo", "--main"]);
    assert_eq!(read(&s.repo, "b.txt"), "days of work\n");
    assert_eq!(read(&s.repo, "new.txt"), "never added\n");
    assert_eq!(git(&s.repo, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&s.repo, &["symbolic-ref", "HEAD"]), "refs/heads/main");
}

#[test]
fn main_can_be_restored_after_its_branch_moved() {
    let s = Sandbox::new();
    write(&s.repo, "b.txt", "committed\n");
    git(&s.repo, &["commit", "-qam", "second"]);
    write(&s.repo, "b.txt", "unsaved\n");
    fit(&s.repo, &["save"]);
    git(&s.repo, &["reset", "-q", "--hard", "HEAD~1"]);
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    fit(&s.repo, &["undo", "--main"]);
    assert_eq!(read(&s.repo, "b.txt"), "unsaved\n");
    assert_eq!(git(&s.repo, &["rev-parse", "HEAD"]), head);
    fit_err(&s.repo, &["spawn", "_main"], "invalid_name");
    assert_eq!(fit(&s.repo, &["list"])["workspaces"][0], Value::Null);
}

#[test]
fn an_index_lock_left_by_a_killed_git_is_cleared() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    fs::write(s.repo.join(".git/fit/index/one.lock"), "").unwrap();
    write(&ws, "n.txt", "n");
    assert_eq!(fit(&ws, &["checkpoint"])["created"], true);
}

#[test]
fn landing_respects_the_index_lock_of_others() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    let before = git(&s.repo, &["rev-parse", "main"]);
    let lock = s.repo.join(".git/index.lock");
    write(&ws, "n.txt", "n");
    // Someone else's, such as that of a running git.
    fs::write(&lock, "").unwrap();
    fit_err(&ws, &["land", "-m", "n"], "target_busy");
    assert!(lock.exists());
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), before);
    // One of a fit that is gone.
    let mut child = Command::new("true").spawn().unwrap();
    child.wait().unwrap();
    fs::write(&lock, format!("fit {}", child.id())).unwrap();
    fit(&ws, &["land", "-m", "n"]);
    assert!(!lock.exists());
    assert_eq!(read(&s.repo, "n.txt"), "n");
}

// --- conflicts

#[test]
fn a_conflict_can_be_shown_resolved_and_landed() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&one, "b.txt", "from one\n");
    write(&one, "a.txt", "ONE\n2\n3\n4\n5\n6\n7\n8\n9\n");
    write(&two, "b.txt", "from two\n");
    write(&two, "a.txt", "1\n2\n3\n4\n5\n6\n7\n8\nTWO\n");
    fit(&one, &["land", "-m", "one"]);
    fit_err(&two, &["sync"], "conflict");

    let c = fit(&two, &["conflicts"]);
    assert_eq!(c["files"].as_array().unwrap().len(), 1);
    let f = &c["files"][0];
    assert_eq!(f["path"], "b.txt");
    assert_eq!(f["base"], "b\n");
    assert_eq!(f["target"], "from one\n");
    assert_eq!(f["workspace"], "from two\n");
    let merged = f["merged"].as_str().unwrap();
    assert!(merged.contains("<<<<<<< target\nfrom one\n"), "{merged}");
    assert!(merged.contains("from two\n>>>>>>> workspace"), "{merged}");
    let at = c["target_commit"].as_str().unwrap();

    // Meanwhile the target changes the same file again.
    write(&one, "b.txt", "from one, revised\n");
    fit(&one, &["land", "-m", "one again"]);

    fit_err(&two, &["resolve", "--at", at, "a.txt"], "not_in_conflict");
    write(&two, "b.txt", merged);
    fit_err(
        &two,
        &["resolve", "--at", at, "b.txt"],
        "unresolved_markers",
    );
    write(&two, "b.txt", "from one and two\n");
    let r = fit(&two, &["resolve", "--at", at, "b.txt"]);
    assert_eq!(r["behind"], 1);
    assert_eq!(read(&two, "a.txt"), "ONE\n2\n3\n4\n5\n6\n7\n8\nTWO\n");

    // The revision was not part of the resolution, so it is not lost silently.
    fit_err(&two, &["land", "-m", "two"], "conflict");
    let c = fit(&two, &["conflicts"]);
    assert_eq!(c["files"][0]["target"], "from one, revised\n");
    write(&two, "b.txt", "all of it\n");
    let at = c["target_commit"].as_str().unwrap();
    fit(&two, &["resolve", "--at", at, "b.txt"]);
    fit(&two, &["land", "-m", "two"]);
    assert_eq!(read(&s.repo, "b.txt"), "all of it\n");
    assert_eq!(fit(&two, &["conflicts"])["files"][0], Value::Null);
}

#[test]
fn long_files_do_not_fill_the_answer() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    let long = |line: &str| format!("{line}\n").repeat(20_000);
    write(&one, "a.txt", &long("from one"));
    write(&one, "b.txt", "from one\n");
    write(&two, "a.txt", &long("from two"));
    write(&two, "b.txt", "from two\n");

    let d = fit(&one, &["diff"]);
    assert_eq!(d["files"], serde_json::json!(["a.txt", "b.txt"]));
    assert_eq!(d["truncated"], true);
    assert_eq!(d["omitted"].as_array().unwrap().len(), 1);
    assert_eq!(d["omitted"][0]["path"], "a.txt");
    assert!(d["omitted"][0]["bytes"].as_u64().unwrap() > 100_000);
    assert!(d["hint"].as_str().unwrap().contains("--path"));
    let patch = d["patch"].as_str().unwrap();
    assert!(patch.starts_with("diff --git a/b.txt"), "{patch}");
    for args in [&["diff", "--all"][..], &["diff", "--path", "a.txt"]] {
        let d = fit(&one, args);
        assert_eq!(d["truncated"], false);
        assert_eq!(d["omitted"], serde_json::json!([]));
        assert!(d["patch"].as_str().unwrap().len() > 100_000);
    }

    // A directory does not name the files in it.
    let d = fit(&one, &["diff", "--path", "."]);
    assert_eq!(d["omitted"][0]["path"], "a.txt");
    let d = fit(&one, &["diff", "--path", ".", "--path", "./a.txt"]);
    assert_eq!(d["truncated"], false);

    let landed = fit(&one, &["land", "-m", "one"]);
    let id = landed["commit"].as_str().unwrap();
    let shown = fit(&one, &["show", id]);
    assert_eq!(shown["truncated"], true);
    assert_eq!(shown["omitted"][0]["path"], "a.txt");
    let whole = fit(&one, &["show", &format!("{id}:a.txt")]);
    assert_eq!(whole["content"], long("from one"));
    assert_eq!(fit(&one, &["show", id, "--all"])["truncated"], false);

    // Both long versions can be had from what the error says.
    let e = fit_err(&two, &["pick", id], "pick_conflict");
    let details = &e["error"]["details"];
    assert_eq!(details["truncated"], true);
    assert_eq!(details["omitted"][0]["path"], "a.txt");
    assert!(details["hint"].as_str().unwrap().contains("fit show"));

    let c = fit(&two, &["conflicts"]);
    assert_eq!(c["truncated"], true);
    assert_eq!(c["omitted"][0]["path"], "a.txt");
    let (a, b) = (&c["files"][0], &c["files"][1]);
    assert_eq!((&a["path"], &a["omitted"]), (&"a.txt".into(), &true.into()));
    // Null would say that the target has no such file.
    assert!(a.get("target").is_none() && a.get("merged").is_none());
    assert_eq!(b["target"], "from one\n");
    let c = fit(&two, &["conflicts", "a.txt"]);
    assert_eq!(c["files"].as_array().unwrap().len(), 1);
    assert_eq!(c["truncated"], false);
    assert_eq!(c["files"][0]["target"], long("from one"));
    let all = fit(&two, &["conflicts", "--all"]);
    assert_eq!(all["files"][0], c["files"][0]);
    fit_err(&two, &["conflicts", "c.txt"], "not_in_conflict");
}

#[test]
fn deleted_and_binary_files_can_be_resolved() {
    let s = Sandbox::new();
    fs::write(s.repo.join("img"), b"\0base").unwrap();
    git(&s.repo, &["add", "."]);
    git(&s.repo, &["commit", "-qm", "img"]);
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&one, "a.txt", "edited\n");
    write(&one, "b.txt", "edited\n");
    fs::write(one.join("img"), b"\0one").unwrap();
    fit(&one, &["land", "-m", "one"]);
    fs::remove_file(two.join("a.txt")).unwrap();
    fs::remove_file(two.join("b.txt")).unwrap();
    fs::write(two.join("img"), b"\0two").unwrap();

    let c = fit(&two, &["conflicts"]);
    let paths: Vec<_> = (0..3).map(|i| c["files"][i]["path"].clone()).collect();
    assert_eq!(paths, ["a.txt", "b.txt", "img"]);
    assert_eq!(c["files"][0]["workspace"], Value::Null);
    assert_eq!(c["files"][0]["merged"], Value::Null);
    assert_eq!(c["files"][2]["binary"], true);
    let at = c["target_commit"].as_str().unwrap();
    let e = fit_err(&two, &["resolve", "--at", at, "a.txt"], "conflict");
    assert_eq!(e["error"]["details"]["files"][0], "b.txt");

    let typo = ["resolve", "--at", at, "a.txt", "b.txt", "img", "nope"];
    // Keep one deletion, take back the other.
    write(&two, "b.txt", "edited\n");
    fit_err(&two, &typo, "not_in_conflict");
    fit(&two, &["resolve", "--at", at, "a.txt", "b.txt", "img"]);
    fit(&two, &["land", "-m", "two"]);
    assert!(!s.repo.join("a.txt").exists());
    assert_eq!(read(&s.repo, "b.txt"), "edited\n");
    assert_eq!(fs::read(s.repo.join("img")).unwrap(), b"\0two");
}

#[test]
fn resolving_needs_a_commit_of_the_target() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&one, "b.txt", "1\n");
    write(&two, "b.txt", "2\n");
    let own = fit(&two, &["checkpoint"]);
    fit(&one, &["land", "-m", "one"]);
    let id = own["checkpoint"]["id"].as_str().unwrap();
    fit_err(
        &two,
        &["resolve", "--at", id, "b.txt"],
        "wrong_target_commit",
    );
    assert_eq!(read(&two, "b.txt"), "2\n");
}

// --- why

#[test]
fn why_finds_the_prompt_behind_a_line() {
    let s = Sandbox::new();
    let out = fit(&s.repo, &["spawn", "one", "--agent", "claude"]);
    let one = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    let two = s.spawn("two");
    // Work by someone else lands first and moves the lines.
    write(&two, "a.txt", "zero\n1\n2\n3\n4\n5\n6\n7\n8\n9\n");
    fit(&two, &["land", "-m", "Add zero"]);

    write(&one, "a.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\nten\n");
    fit(&one, &["save"]); // before there is an explanation
    let first = fit(
        &one,
        &[
            "checkpoint",
            "-m",
            "ten",
            "--prompt",
            "count on",
            "--model",
            "m1",
            "--verify",
            "true",
        ],
    );
    write(&one, "a.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\nten\neleven\n");
    let second = fit(&one, &["checkpoint", "-m", "eleven", "--prompt", "go on"]);

    let w = fit(&one, &["why", "a.txt:10"]);
    assert_eq!(w["status"], "checkpointed");
    assert_eq!(w["prompt"], "count on");
    assert_eq!(w["agent"], "claude");
    assert_ne!(
        w["checkpoint"], first["checkpoint"]["id"],
        "it was saved earlier"
    );
    write(&one, "new.txt", "unsaved\n");
    assert_eq!(fit(&one, &["why", "new.txt:1"])["status"], "unsaved");
    fs::remove_file(one.join("new.txt")).unwrap();

    // Undoing and redoing does not hide where it came from.
    fit(&one, &["undo", "--steps", "2"]);
    fit(
        &one,
        &["undo", "--to", second["checkpoint"]["id"].as_str().unwrap()],
    );
    let landed = fit(&one, &["land", "-m", "Count to eleven", "--verify", "true"]);
    for dir in [&s.repo, &one] {
        let w = fit(dir, &["why", "a.txt:11"]);
        assert_eq!(w["text"], "ten");
        assert_eq!(w["status"], "landed");
        assert_eq!(w["commit"], landed["commit"]);
        assert_eq!(w["commit_message"], "Count to eleven");
        assert_eq!(
            (&w["prompt"], &w["model"]),
            (&"count on".into(), &"m1".into())
        );
        assert_eq!(w["verify"]["exit_code"], 0);
        let w = fit(dir, &["why", "a.txt:12"]);
        assert_eq!(w["prompt"], "go on");
        assert_eq!(w["checkpoint"], second["checkpoint"]["id"]);
        assert_eq!(fit(dir, &["why", "a.txt:1"])["workspace"], "two");
        assert_eq!(fit(dir, &["why", "a.txt:2"])["status"], "committed");

        // Several lines at once, those that came in together as one.
        let ranges = fit(dir, &["why", "a.txt:1-12"])["ranges"].clone();
        let ranges = ranges.as_array().unwrap();
        let ends = |r: &Value| (r["from"].as_u64().unwrap(), r["to"].as_u64().unwrap());
        assert_eq!(
            ranges.iter().map(ends).collect::<Vec<_>>(),
            [(1, 1), (2, 10), (11, 11), (12, 12)]
        );
        assert_eq!(ranges[0]["workspace"], "two");
        assert_eq!(ranges[1]["lines"][8], "9");
        assert_eq!(ranges[2]["prompt"], "count on");
        assert_eq!(ranges[3]["lines"], serde_json::json!(["eleven"]));
        let one = fit(dir, &["why", "a.txt:12-12"]);
        assert_eq!(one["ranges"].as_array().unwrap().len(), 1);
    }

    // It still works once the workspace is gone.
    fit(&one, &["drop"]);
    assert_eq!(fit(&s.repo, &["why", "a.txt:12"])["prompt"], "go on");
    fit_err(&s.repo, &["why", "a.txt:99"], "unknown_line");
    fit_err(&s.repo, &["why", "a.txt:11-13"], "unknown_line");
    for wrong in ["a.txt", "a.txt:0-2", "a.txt:3-2", "a.txt:1-", "a.txt:1-101"] {
        fit_err(&s.repo, &["why", wrong], "bad_location");
    }
    fit_err(&s.repo, &["why", "nope.txt:1"], "unknown_file");
}

// --- workspaces that change while their landing is being tested

/// Land `ws` with a test command that waits; do `meanwhile`; let it finish.
fn land_during(s: &Sandbox, ws: &Path, meanwhile: impl FnOnce()) -> Value {
    let go = s.repo.with_file_name("go");
    let begun = s.repo.with_file_name("begun");
    let command = format!(
        "touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done",
        begun.display(),
        go.display()
    );
    let run = start(ws, &["land", "-m", "x", "--verify", &command]);
    wait_until("it is being tested", || begun.exists());
    meanwhile();
    fs::write(&go, "").unwrap();
    let (code, json) = finish(run);
    assert_eq!(code, 0, "{json}");
    json
}

#[test]
fn undoing_a_sync_during_a_landing_never_reverts_others() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&one, "mine.txt", "m");
    let mine = fit(&one, &["checkpoint", "-m", "mine"]);
    write(&two, "theirs.txt", "t");
    fit(&two, &["land", "-m", "theirs"]);
    fit(&one, &["sync"]);
    write(&one, "more.txt", "+");
    let out = land_during(&s, &one, || {
        let id = mine["checkpoint"]["id"].as_str().unwrap();
        fit(&one, &["undo", "--to", id]);
    });
    assert!(out["warning"].as_str().unwrap().contains("run fit sync"));
    write(&one, "next.txt", "n");
    fit(&one, &["land", "-m", "next"]);
    for file in ["mine.txt", "theirs.txt", "more.txt", "next.txt"] {
        assert!(s.repo.join(file).exists(), "{file} was reverted");
    }
}

#[test]
fn a_new_workspace_of_the_same_name_is_left_alone() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "old.txt", "o");
    let out = land_during(&s, &ws, || {
        fit(&ws, &["drop"]);
        s.spawn("one");
    });
    assert!(out["warning"].as_str().unwrap().contains("run fit sync"));
    write(&ws, "new.txt", "n");
    fit(&ws, &["land", "-m", "new"]);
    assert!(s.repo.join("old.txt").exists() && s.repo.join("new.txt").exists());
}

#[test]
fn syncing_during_a_landing_is_fine() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&two, "theirs.txt", "t");
    write(&one, "a.txt", "ONE\n2\n3\n4\n5\n6\n7\n8\n9\n");
    let out = land_during(&s, &one, || {
        fit(&two, &["land", "-m", "theirs"]);
        fit(&one, &["sync"]);
    });
    assert!(out["warning"].as_str().unwrap().contains("run fit sync"));
    fit(&one, &["sync"]);
    assert_eq!(fit(&one, &["land", "-m", "again"])["landed"], false);
    assert_eq!(read(&s.repo, "theirs.txt"), "t");
}

#[test]
fn many_failures_in_a_row_do_not_use_up_the_good_change() {
    let s = Sandbox::new();
    let spaces: Vec<PathBuf> = (0..12).map(|i| s.spawn(&format!("w{i}"))).collect();
    let go = s.repo.with_file_name("go");
    let begun = s.repo.with_file_name("begun");
    // All change the same line, so none can be tested along with another.
    let command = format!(
        "touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; grep -q good b.txt",
        begun.display(),
        go.display()
    );
    let mut lands = Vec::new();
    for (i, ws) in spaces.iter().enumerate() {
        let text = if i == 11 {
            "good".into()
        } else {
            format!("bad {i}")
        };
        write(ws, "b.txt", &text);
        lands.push(start(ws, &["land", "-m", "x", "--verify", &command]));
        wait_until("it is queued", || queued(&s) == i + 1);
    }
    wait_until("the first is being tested", || begun.exists());
    fs::write(&go, "").unwrap();
    for (i, child) in lands.into_iter().enumerate() {
        let (code, json) = finish(child);
        assert_eq!(code, if i == 11 { 0 } else { 4 }, "{i}: {json}");
    }
    assert_eq!(read(&s.repo, "b.txt"), "good");
}

#[test]
fn why_handles_unusual_file_names() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    let names = ["café.txt", "a b.txt", "tab\there.txt", "quo\"te\\.txt"];
    // Windows cannot have the others.
    let names = &names[..if cfg!(windows) { 2 } else { 4 }];
    for name in names {
        write(&ws, name, "line\n");
    }
    fit(&ws, &["checkpoint", "--prompt", "odd names"]);
    fit(&ws, &["land", "-m", "x"]);
    for name in names {
        let w = fit(&s.repo, &["why", &format!("{name}:1")]);
        assert_eq!(w["prompt"], "odd names", "{name}");
    }
}

#[test]
fn a_file_against_a_directory_is_explained() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    fs::create_dir(one.join("x")).unwrap();
    write(&one, "x/inner.txt", "i");
    fit(&one, &["land", "-m", "directory"]);
    write(&two, "x", "file");
    let e = fit_err(&two, &["sync"], "conflict");
    assert_eq!(e["error"]["details"]["files"], serde_json::json!(["x"]));
    let c = fit(&two, &["conflicts"]);
    assert_eq!(c["files"][0]["path"], "x");
    assert_eq!(c["files"][0]["workspace"], "file");
    assert_eq!(c["files"][0]["file_and_directory"], true);
    let at = c["target_commit"].as_str().unwrap();
    fit_err(&two, &["resolve", "--at", at, "x"], "file_and_directory");
    // As the message says: move it, and there is no conflict any more.
    fs::rename(two.join("x"), two.join("y")).unwrap();
    fit(&two, &["sync"]);
    assert_eq!(read(&two, "x/inner.txt"), "i");
    assert_eq!(read(&two, "y"), "file");
}

#[test]
fn conflicting_submodules_can_be_shown_and_resolved() {
    let s = Sandbox::new();
    // Submodules at three commits, without needing their contents.
    let point = |dir: &Path, digit: &str| {
        fs::create_dir_all(dir.join("sub")).unwrap();
        let info = format!("160000,{},sub", digit.repeat(40));
        git(dir, &["update-index", "--add", "--cacheinfo", &info]);
    };
    point(&s.repo, "1");
    git(&s.repo, &["commit", "-qm", "sub"]);
    // fit takes submodules from the files, so make real repositories.
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    for (ws, name) in [(&one, "one"), (&two, "two")] {
        let sub = ws.join("sub");
        git(&sub, &["init", "-q"]);
        git(&sub, &["config", "user.name", "T"]);
        git(&sub, &["config", "user.email", "t@example.com"]);
        git(&sub, &["commit", "-q", "--allow-empty", "-m", name]);
    }
    fit(&one, &["land", "-m", "one"]);
    let c = fit(&two, &["conflicts"]);
    assert_eq!(c["files"][0]["path"], "sub");
    assert_eq!(c["files"][0]["binary"], true);
    let at = c["target_commit"].as_str().unwrap();
    fit(&two, &["resolve", "--at", at, "sub"]);
    fit(&two, &["land", "-m", "two"]);
    let own = git(&two.join("sub"), &["rev-parse", "HEAD"]);
    assert_eq!(git(&s.repo, &["rev-parse", "main:sub"]), own);
}

#[test]
fn resolving_a_renamed_file_never_deletes_it() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    fs::rename(one.join("a.txt"), one.join("c.txt")).unwrap();
    write(&one, "c.txt", "1\n2\n3\n4\nONE\n6\n7\n8\n9\n");
    fit(&one, &["land", "-m", "rename"]);
    write(&two, "a.txt", "1\n2\n3\n4\nTWO\n6\n7\n8\n9\n");
    let c = fit(&two, &["conflicts"]);
    assert_eq!(c["files"][0]["path"], "c.txt");
    let at = c["target_commit"].as_str().unwrap();
    let resolve = ["resolve", "--at", at, "c.txt"];
    fit_err(&two, &resolve, "missing_file");
    assert!(read(&two, "a.txt").contains("TWO"));
    write(&two, "c.txt", "1\n2\n3\n4\nBOTH\n6\n7\n8\n9\n");
    fs::remove_file(two.join("a.txt")).unwrap();
    fit(&two, &resolve);
    fit(&two, &["land", "-m", "two"]);
    assert!(read(&s.repo, "c.txt").contains("BOTH"));
    assert!(!s.repo.join("a.txt").exists());
}

fn test_sites(s: &Sandbox) -> Vec<String> {
    let Ok(home) = fs::read_dir(s.repo.with_file_name("proj.fit")) else {
        return Vec::new();
    };
    home.map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("_verify-"))
        .collect()
}

#[test]
fn the_checkout_for_tests_is_reused_and_clean() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    // Leaves behind a new file, an ignored one, a staged one and an edit.
    let dirty = "echo x > new; mkdir cache; echo x > cache/x; echo x > staged; \
                 git add staged; echo x >> a.txt";
    let args = ["land", "-m", "n", "--verify", dirty];
    fit_err(&ws, &args, "changed_during_verify");
    let site = test_sites(&s);
    assert_eq!(site.len(), 1);

    let clean = "test ! -e new && test ! -e cache && test ! -e staged && test -e n.txt && \
                 test \"$(tail -n 1 a.txt)\" = 9";
    assert_eq!(
        fit(&ws, &["land", "-m", "n", "--verify", clean])["landed"],
        true
    );
    // One that a killed fit left goes, although there is an idle one to use.
    let old = s.repo.with_file_name("proj.fit").join("_verify-1-1");
    fs::create_dir(&old).unwrap();
    write(&ws, "k.txt", "k");
    fit(&ws, &["land", "-m", "k", "--verify", "true"]);
    assert!(!old.exists());
    assert_eq!(test_sites(&s), site);

    // A broken one is replaced.
    fs::write(
        s.repo
            .with_file_name("proj.fit")
            .join(&site[0])
            .join(".git"),
        "?",
    )
    .unwrap();
    write(&ws, "m.txt", "m");
    assert_eq!(
        fit(&ws, &["land", "-m", "m", "--verify", clean])["landed"],
        true
    );
    assert_ne!(test_sites(&s), site);

    fit(&ws, &["drop"]);
    assert!(test_sites(&s).is_empty());
}

#[test]
fn old_build_output_never_looks_up_to_date() {
    let s = Sandbox::new();
    fs::create_dir(s.repo.join("cache")).unwrap();
    write(&s.repo, "cache/built", "");
    let out = fit(&s.repo, &["spawn", "one", "--warm", "cache"]);
    let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    // What make and cargo do: rebuild if the source is newer than the output.
    let rebuilds = "test -z \"$(find a.txt ! -newer cache/built)\"";
    write(&ws, "1.txt", "1");
    fit(&ws, &["land", "-m", "1", "--verify", rebuilds]);
    let site = test_sites(&s);

    // Built again in the main tree, from files that may differ from the commit.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(&s.repo, "cache/built", "");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(&ws, "2.txt", "2");
    fit(&ws, &["land", "-m", "2", "--verify", rebuilds]);
    assert_eq!(test_sites(&s), site, "it was reused");
}

#[test]
fn a_checkout_with_something_still_running_is_not_reused() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    fit(&ws, &["land", "-m", "n", "--verify", "sleep 20 & true"]);
    assert!(test_sites(&s).is_empty());
}

// --- workspaces with only some directories

impl Sandbox {
    /// A sandbox with files in `x/in`, `x/out` and `y`.
    fn with_dirs() -> Self {
        let s = Self::new();
        for dir in ["x/in", "x/out", "y"] {
            fs::create_dir_all(s.repo.join(dir)).unwrap();
            write(&s.repo, &format!("{dir}/f"), "1\n2\n3\n");
        }
        write(&s.repo, "x/next", "next");
        git(&s.repo, &["add", "."]);
        git(&s.repo, &["commit", "-q", "-m", "dirs"]);
        s
    }

    fn spawn_only(&self, name: &str, dir: &str) -> PathBuf {
        let out = fit(&self.repo, &["spawn", name, "--only", dir]);
        PathBuf::from(out["workspace"]["path"].as_str().unwrap())
    }
}

#[test]
fn a_workspace_can_have_only_some_directories() {
    let s = Sandbox::with_dirs();
    let ws = s.spawn_only("one", "./x/in/");
    assert!(ws.join("x/in/f").exists() && ws.join("x/next").exists());
    assert!(ws.join("a.txt").exists());
    assert!(!ws.join("x/out").exists() && !ws.join("y").exists());
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    assert_eq!(fit(&ws, &["checkpoint"])["created"], false);

    write(&ws, "x/in/f", "one\n2\n3\n");
    let diff = fit(&ws, &["diff"]);
    assert_eq!(diff["files"], serde_json::json!(["x/in/f"]));
    // The tests see all files.
    let all = "test -e y/f && test -e x/out/f && grep -q one x/in/f";
    fit(&ws, &["land", "-m", "one", "--verify", all]);
    assert_eq!(read(&s.repo, "x/in/f"), "one\n2\n3\n");
    assert_eq!(read(&s.repo, "y/f"), "1\n2\n3\n");
    assert!(!ws.join("y").exists());
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    // The main working tree and other workspaces are as before.
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");
    assert!(s.spawn("two").join("y/f").exists());
    fit(&ws, &["drop"]);
}

#[test]
fn what_happens_in_absent_directories_is_not_undone() {
    let s = Sandbox::with_dirs();
    let ws = s.spawn_only("one", "x/in");
    let other = s.spawn("other");
    write(&other, "y/f", "changed\n");
    write(&other, "y/new", "new");
    fs::create_dir(other.join("z")).unwrap();
    write(&other, "z/f", "z");
    fs::remove_file(other.join("x/out/f")).unwrap();
    fit(&other, &["land", "-m", "other"]);

    write(&ws, "x/in/f", "mine\n");
    fit(&ws, &["checkpoint"]);
    fit(&ws, &["sync"]);
    assert_eq!(git(&ws, &["status", "--porcelain"]), " M x/in/f");
    assert!(!ws.join("y").exists() && !ws.join("z").exists());
    fit(&ws, &["undo"]);
    fit(&ws, &["undo"]);
    assert_eq!(read(&ws, "x/in/f"), "1\n2\n3\n");
    write(&ws, "x/in/f", "mine\n");
    fit(&ws, &["land", "-m", "mine"]);
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    let changed = git(&s.repo, &["diff", "--name-only", "HEAD^", "HEAD"]);
    assert_eq!(changed, "x/in/f");
    assert_eq!(read(&s.repo, "y/f"), "changed\n");
    assert!(!s.repo.join("x/out/f").exists());
}

#[test]
fn files_can_be_made_and_resolved_in_absent_directories() {
    let s = Sandbox::with_dirs();
    let ws = s.spawn_only("one", "x/in");
    fs::create_dir(ws.join("y")).unwrap();
    write(&ws, "y/f", "mine\n");
    write(&ws, "y/made", "made");
    let diff = fit(&ws, &["diff"]);
    assert_eq!(diff["files"], serde_json::json!(["y/f", "y/made"]));

    let other = s.spawn("other");
    write(&other, "y/f", "theirs\n");
    fit(&other, &["land", "-m", "other"]);
    let e = fit_err(&ws, &["land", "-m", "mine"], "conflict");
    let at = e["error"]["details"]["target_commit"].as_str().unwrap();
    fs::create_dir_all(ws.join("y")).unwrap();
    write(&ws, "y/f", "both\n");
    fit(&ws, &["resolve", "--at", at, "y/f"]);
    fit(&ws, &["land", "-m", "mine"]);
    assert_eq!(read(&s.repo, "y/f"), "both\n");
    assert_eq!(read(&s.repo, "y/made"), "made");
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    // Later work does not take them for deleted.
    write(&ws, "x/in/f", "later\n");
    fit(&ws, &["land", "-m", "later"]);
    assert_eq!(read(&s.repo, "y/made"), "made");

    // More can be brought in, and work carried on from elsewhere.
    git(&ws, &["sparse-checkout", "add", "x/out"]);
    assert_eq!(read(&ws, "x/out/f"), "1\n2\n3\n");
    assert_eq!(fit(&ws, &["checkpoint"])["created"], false);
    write(&ws, "x/out/f", "out\n");
    let head = fit(&ws, &["checkpoint"])["checkpoint"]["id"].clone();
    let args = [
        "spawn",
        "two",
        "--from",
        head.as_str().unwrap(),
        "--only",
        "y",
    ];
    let two = PathBuf::from(fit(&s.repo, &args)["workspace"]["path"].as_str().unwrap());
    // What was changed is there in any case, and only that.
    assert!(two.join("y/made").exists() && !two.join("x/in").exists());
    assert_eq!(read(&two, "x/out/f"), "out\n");
    let diff = fit(&two, &["diff"]);
    assert_eq!(diff["files"], serde_json::json!(["x/out/f"]));
}

#[test]
fn all_directories_can_be_brought_back() {
    let s = Sandbox::with_dirs();
    let ws = s.spawn_only("one", "x/in");
    let other = s.spawn("other");
    write(&other, "y/new", "new");
    fit(&other, &["land", "-m", "other"]);
    git(&ws, &["sparse-checkout", "disable"]);
    assert_eq!(fit(&ws, &["checkpoint"])["created"], false);
    assert_eq!(fit(&ws, &["sync"])["synced"], true);
    assert_eq!(read(&ws, "y/new"), "new");
    write(&ws, "y/f", "mine\n");
    let out = fit(&ws, &["land", "-m", "mine"]);
    assert_eq!(out["warning"], Value::Null);
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    let changed = git(&s.repo, &["diff", "--name-only", "HEAD^", "HEAD"]);
    assert_eq!(changed, "y/f");
}

#[test]
fn a_changed_choice_of_directories_is_followed() {
    let s = Sandbox::with_dirs();
    let files = |ws: &Path| fit(ws, &["diff"])["files"].clone();
    // Changed at once, before fit has looked at what came in.
    let ws = s.spawn_only("one", "x/in");
    git(&ws, &["sparse-checkout", "add", "x/out"]);
    fs::remove_file(ws.join("x/out/f")).unwrap();
    assert_eq!(files(&ws), serde_json::json!(["x/out/f"]));
    git(&ws, &["checkout", "-q", "--", "x/out/f"]);
    assert_eq!(files(&ws), serde_json::json!([]));

    git(&ws, &["sparse-checkout", "disable"]);
    fs::remove_file(ws.join("y/f")).unwrap();
    write(&ws, "x/out/f", "mine\n");
    assert_eq!(files(&ws), serde_json::json!(["x/out/f", "y/f"]));
    git(&ws, &["checkout", "-q", "--", "."]);

    // What is left out later is not deleted either.
    git(&ws, &["sparse-checkout", "set", "--cone", "y"]);
    assert!(!ws.join("x/in").exists());
    assert_eq!(files(&ws), serde_json::json!([]));
    write(&ws, "y/f", "mine\n");
    fit(&ws, &["land", "-m", "mine"]);
    let changed = git(&s.repo, &["diff", "--name-only", "HEAD^", "HEAD"]);
    assert_eq!(changed, "y/f");
}

#[test]
fn changes_in_absent_directories_are_never_hidden() {
    let s = Sandbox::with_dirs();
    let one = s.spawn("one");
    write(&one, "x/out/f", "changed\n");
    fs::remove_file(one.join("y/f")).unwrap();
    let head = fit(&one, &["checkpoint"])["checkpoint"]["id"].clone();
    let args = [
        "spawn",
        "two",
        "--only",
        "x/in",
        "--from",
        head.as_str().unwrap(),
    ];
    let out = fit(&s.repo, &args);
    let two = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    let both = serde_json::json!(["x/out/f", "y/f"]);
    let same = |ws: &Path| {
        assert_eq!(read(ws, "x/out/f"), "changed\n");
        assert_eq!(git(ws, &["status", "--porcelain"]), " M x/out/f\n D y/f");
        assert_eq!(fit(ws, &["diff"])["files"], both);
    };
    same(&two);
    // Also after moving to another base, after an undo and with all files there.
    let other = s.spawn("other");
    write(&other, "a.txt", "other\n");
    fit(&other, &["land", "-m", "other"]);
    fit(&two, &["sync"]);
    same(&two);
    write(&two, "x/out/f", "again\n");
    fit(&two, &["checkpoint"]);
    fit(&two, &["undo"]);
    same(&two);
    git(&two, &["sparse-checkout", "disable"]);
    assert_eq!(fit(&two, &["diff"])["files"], both);
}

#[test]
fn a_directory_can_come_from_the_checkpoint() {
    let s = Sandbox::with_dirs();
    let one = s.spawn("one");
    fs::create_dir(one.join("fresh")).unwrap();
    write(&one, "fresh/f", "fresh");
    let head = fit(&one, &["checkpoint"])["checkpoint"]["id"].clone();
    let head = head.as_str().unwrap();
    let args = ["spawn", "two", "--from", head, "--only", "fresh"];
    let out = fit(&s.repo, &args);
    let two = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    assert_eq!(read(&two, "fresh/f"), "fresh");
    assert!(!two.join("y").exists());
    assert_eq!(fit(&two, &["checkpoint"])["created"], false);
}

#[test]
fn why_knows_absent_files() {
    let s = Sandbox::with_dirs();
    let other = s.spawn("other");
    write(&other, "y/f", "1\nchanged\n3\n");
    let landed = fit(&other, &["land", "-m", "other"])["commit"].clone();
    let ws = s.spawn_only("one", "x/in");
    let why = fit(&ws, &["why", "y/f:2"]);
    assert_eq!(why["commit"], landed);
    assert_eq!(why["text"], "changed");
    let below = fit(&ws.join("x/in"), &["why", "../../y/f:2"]);
    assert_eq!(below["commit"], landed);
    fit_err(&ws, &["why", "y/nope:1"], "unknown_file");
    fit_err(&ws, &["why", "../../y/f:1"], "unknown_file");
    // Deleting a file that is here is something else.
    fs::remove_file(ws.join("x/in/f")).unwrap();
    fit_err(&ws, &["why", "x/in/f:1"], "unknown_file");
}

#[test]
fn only_takes_directories_that_exist() {
    let s = Sandbox::with_dirs();
    for dir in ["nope", "a.txt", "../x", "/x", "."] {
        fit_err(
            &s.repo,
            &["spawn", "one", "--only", dir],
            "invalid_only_path",
        );
    }
    assert!(!s.repo.with_file_name("proj.fit").join("one").exists());
}

// --- branches and remotes

impl Sandbox {
    /// A sandbox with `main` pushed to a remote, and a colleague's clone of it.
    fn shared() -> (Self, PathBuf, PathBuf) {
        let s = Self::new();
        let hub = s.repo.with_file_name("hub.git");
        let shown = hub.to_str().unwrap();
        git(&s.repo, &["init", "-q", "--bare", "-b", "main", shown]);
        git(&s.repo, &["remote", "add", "origin", shown]);
        fit(&s.repo, &["push"]);
        let other = s.repo.with_file_name("other");
        git(&s.repo, &["clone", "-q", shown, other.to_str().unwrap()]);
        for (key, value) in [
            ("user.name", "Colleague"),
            ("user.email", "colleague@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            git(&other, &["config", key, value]);
        }
        (s, hub, other)
    }
}

fn commit(dir: &Path, file: &str, text: &str) -> String {
    write(dir, file, text);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", file]);
    git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn a_branch_can_be_created_landed_on_and_pushed() {
    let (s, hub, _) = Sandbox::shared();
    fit(&s.repo, &["branch", "feature/x"]);
    fit_err(&s.repo, &["branch", "feature/x"], "branch_exists");
    fit_err(&s.repo, &["branch", "bad..name"], "invalid_name");
    fit_err(
        &s.repo,
        &["branch", "y", "--from", "nope"],
        "unknown_revision",
    );

    let out = fit(&s.repo, &["spawn", "one", "--onto", "feature/x"]);
    let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    write(&ws, "n.txt", "n");
    let early = fit(&ws, &["push"]);
    assert_eq!(early["branch"], "feature/x");
    assert_eq!(early["unlanded_files"], serde_json::json!(["n.txt"]));

    let landed = fit(&ws, &["land", "-m", "n"]);
    let list = fit(&s.repo, &["branch"]);
    let row = &list["branches"][0];
    assert_eq!(row["name"], "feature/x");
    assert_eq!(row["upstream"], "origin/feature/x");
    assert_eq!((&row["ahead"], &row["behind"]), (&1.into(), &0.into()));
    assert_eq!(row["workspaces"], serde_json::json!(["one"]));

    let pushed = fit(&ws, &["push"]);
    assert_eq!(pushed["pushed"], true);
    assert_eq!(pushed["unlanded_files"], serde_json::json!([]));
    assert_eq!(pushed["commit"], landed["commit"]);
    assert_eq!(git(&hub, &["show", "feature/x:n.txt"]), "n");
    assert_eq!(fit(&ws, &["push"])["pushed"], false);
    // Checkpoints stay private.
    assert_eq!(git(&hub, &["for-each-ref", "refs/fit"]), "");
}

#[test]
fn a_new_branch_in_a_workspace_starts_at_its_target() {
    let s = Sandbox::new();
    fit(&s.repo, &["branch", "side"]);
    let out = fit(&s.repo, &["spawn", "one", "--onto", "side"]);
    let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    write(&ws, "n.txt", "n");
    fit(&ws, &["land", "-m", "n"]);
    let made = fit(&ws, &["branch", "next"]);
    assert_eq!(made["commit"], git(&s.repo, &["rev-parse", "side"]));
}

#[test]
fn a_branch_is_deleted_only_if_nothing_is_lost() {
    let s = Sandbox::new();
    fit_err(&s.repo, &["branch", "main", "--delete"], "branch_in_use");
    fit_err(&s.repo, &["branch", "nope", "--delete"], "unknown_branch");
    fit(&s.repo, &["branch", "side"]);
    let out = fit(&s.repo, &["spawn", "one", "--onto", "side"]);
    let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    write(&ws, "n.txt", "n");
    let tip = fit(&ws, &["land", "-m", "n"])["commit"].clone();
    let json = fit_err(&s.repo, &["branch", "side", "--delete"], "branch_in_use");
    assert_eq!(
        json["error"]["details"]["workspaces"],
        serde_json::json!(["one"])
    );

    fit(&s.repo, &["drop", "-w", "one"]);
    let json = fit_err(
        &s.repo,
        &["branch", "side", "--delete"],
        "branch_not_merged",
    );
    assert_eq!(json["error"]["details"]["commit"], tip);
    assert_eq!(git(&s.repo, &["rev-parse", "side"]), tip);

    git(&s.repo, &["merge", "-q", "--no-ff", "--no-edit", "side"]);
    assert_eq!(fit(&s.repo, &["branch", "side", "--delete"])["commit"], tip);
    assert_eq!(git(&s.repo, &["branch", "--list", "side"]), "");
}

#[test]
fn a_pushed_branch_can_be_deleted_here() {
    let (s, hub, _) = Sandbox::shared();
    git(&s.repo, &["checkout", "-q", "-b", "side"]);
    let tip = commit(&s.repo, "n.txt", "n");
    git(&s.repo, &["checkout", "-q", "main"]);
    fit(&s.repo, &["push", "side"]);
    fit(&s.repo, &["branch", "side", "--delete"]);
    assert_eq!(git(&hub, &["rev-parse", "side"]), tip);
    assert_eq!(fit(&s.repo, &["pull", "side"])["commit"], tip);
}

#[test]
fn push_goes_to_the_same_name_whatever_the_upstream() {
    let (s, hub, _) = Sandbox::shared();
    let before = git(&hub, &["rev-parse", "main"]);
    git(
        &s.repo,
        &["checkout", "-q", "-b", "topic", "--track", "origin/main"],
    );
    commit(&s.repo, "t.txt", "t");
    fit(&s.repo, &["push"]);
    assert_eq!(git(&hub, &["rev-parse", "main"]), before);
    assert_eq!(git(&hub, &["show", "topic:t.txt"]), "t");
}

#[test]
fn pull_gets_what_push_was_missing_whatever_the_upstream() {
    let (s, hub, other) = Sandbox::shared();
    git(
        &s.repo,
        &["checkout", "-q", "-b", "topic", "--track", "origin/main"],
    );
    // Until the remote has a branch of this name, the upstream is all there is.
    let on_main = commit(&other, "m.txt", "m");
    git(&other, &["push", "-q"]);
    assert_eq!(fit(&s.repo, &["pull"])["commit"], on_main);

    commit(&s.repo, "t.txt", "t");
    fit(&s.repo, &["push"]);
    git(&other, &["fetch", "-q"]);
    git(&other, &["checkout", "-q", "topic"]);
    commit(&other, "theirs.txt", "theirs");
    git(&other, &["push", "-q", "origin", "topic"]);
    commit(&s.repo, "ours.txt", "ours");

    fit_err(&s.repo, &["push"], "behind_remote");
    assert_eq!(fit(&s.repo, &["pull"])["result"], "merged");
    assert_eq!(read(&s.repo, "theirs.txt"), "theirs");
    assert_eq!(fit(&s.repo, &["push"])["pushed"], true);
    assert_eq!(git(&hub, &["show", "topic:ours.txt"]), "ours");
}

#[test]
fn push_can_go_to_another_name() {
    let (s, hub, other) = Sandbox::shared();
    let before = git(&hub, &["rev-parse", "main"]);
    let tip = commit(&s.repo, "t.txt", "t");
    let out = fit(&s.repo, &["push", "--to", "topic"]);
    assert_eq!(
        (&out["branch"], &out["to"]),
        (&"main".into(), &"topic".into())
    );
    assert_eq!(git(&hub, &["rev-parse", "topic"]), tip);
    assert_eq!(git(&hub, &["rev-parse", "main"]), before);
    assert_eq!(fit(&s.repo, &["push", "--to", "topic"])["pushed"], false);
    fit_err(&s.repo, &["push", "--to", "bad..name"], "invalid_name");

    // A branch without an upstream does not get one from this.
    fit(&s.repo, &["branch", "side"]);
    fit(&s.repo, &["push", "side", "--to", "topic"]);
    assert_eq!(
        fit(&s.repo, &["branch"])["branches"][1]["upstream"],
        Value::Null
    );

    // It never forces, and does not suggest a pull, which would not help.
    git(&other, &["fetch", "-q"]);
    git(&other, &["checkout", "-q", "topic"]);
    let theirs = commit(&other, "o.txt", "o");
    git(&other, &["push", "-q", "origin", "topic"]);
    let json = fit_err(&s.repo, &["push", "--to", "topic"], "behind_remote");
    let message = json["error"]["message"].as_str().unwrap();
    assert!(!message.contains("fit pull"), "{message}");
    assert_eq!(git(&hub, &["rev-parse", "topic"]), theirs);
}

#[test]
fn pull_fast_forwards_the_branch_and_its_checkout() {
    let (s, _, other) = Sandbox::shared();
    let ws = s.spawn("one");
    let theirs = commit(&other, "theirs.txt", "t");
    git(&other, &["push", "-q"]);

    let fetched = fit(&s.repo, &["fetch"]);
    assert_eq!(fetched["updated"][0]["branch"], "origin/main");
    assert_eq!(fetched["updated"][0]["to"], theirs);
    assert!(!s.repo.join("theirs.txt").exists());
    assert_eq!(fit(&s.repo, &["fetch"])["updated"], serde_json::json!([]));
    assert_eq!(fit(&s.repo, &["branch"])["branches"][0]["behind"], 1);

    let pulled = fit(&ws, &["pull"]);
    assert_eq!(pulled["result"], "fast_forward");
    assert_eq!(pulled["commit"], theirs);
    assert_eq!(read(&s.repo, "theirs.txt"), "t");
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");
    fit(&ws, &["sync"]);
    assert_eq!(read(&ws, "theirs.txt"), "t");
    assert_eq!(fit(&ws, &["pull"])["result"], "up_to_date");
    assert_eq!(git(&s.repo, &["for-each-ref", "refs/fit/fetch"]), "");
}

#[test]
fn fetch_can_forget_branches_deleted_on_the_remote() {
    let (s, hub, _) = Sandbox::shared();
    fit(&s.repo, &["branch", "done"]);
    let tip = fit(&s.repo, &["push", "done"])["commit"].clone();
    git(&hub, &["branch", "-D", "done"]);

    // Only when asked: that ref may be the last one to hold those commits.
    assert_eq!(fit(&s.repo, &["fetch"])["removed"], serde_json::json!([]));
    assert_eq!(fit(&s.repo, &["branch"])["branches"][0]["behind"], 0);

    let out = fit(&s.repo, &["fetch", "--prune"]);
    assert_eq!(
        out["removed"],
        serde_json::json!([{ "branch": "origin/done", "commit": tip }])
    );
    assert_eq!(out["updated"], serde_json::json!([]));
    let row = &fit(&s.repo, &["branch"])["branches"][0];
    assert_eq!((&row["name"], &row["commit"]), (&"done".into(), &tip));
    assert_eq!(row["behind"], Value::Null);
}

#[test]
fn pull_merges_when_both_sides_moved() {
    let (s, hub, other) = Sandbox::shared();
    let ws = s.spawn("one");
    write(&ws, "ours.txt", "o\n");
    fit(&ws, &["checkpoint", "--prompt", "make ours"]);
    let ours = fit(&ws, &["land", "-m", "ours"])["commit"].clone();
    let theirs = commit(&other, "theirs.txt", "t\n");
    git(&other, &["push", "-q"]);

    fit_err(&s.repo, &["push"], "behind_remote");
    // Known by now, which git words differently.
    fit(&s.repo, &["fetch"]);
    fit_err(&s.repo, &["push"], "behind_remote");
    assert_eq!(git(&hub, &["rev-parse", "main"]), theirs);

    let pulled = fit(&s.repo, &["pull"]);
    assert_eq!(pulled["result"], "merged");
    assert_eq!(pulled["new_commits"], 1);
    assert_eq!(
        git(&s.repo, &["log", "-1", "--format=%P|%an|%s"]),
        format!(
            "{} {theirs}|Tester|Merge branch 'main' of origin",
            ours.as_str().unwrap()
        )
    );
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");
    fit(&s.repo, &["push"]);

    // Both sides can still be traced, whichever way round they were merged.
    let why = fit(&s.repo, &["why", "ours.txt:1"]);
    assert_eq!(
        (&why["commit"], &why["prompt"]),
        (&ours, &"make ours".into())
    );
    assert_eq!(fit(&s.repo, &["why", "theirs.txt:1"])["commit"], theirs);
    fit(&ws, &["sync"]);
    assert_eq!(read(&ws, "theirs.txt"), "t\n");
}

#[test]
fn why_follows_a_line_through_someone_elses_merge() {
    let (s, _, other) = Sandbox::shared();
    let ws = s.spawn("one");
    write(&ws, "ours.txt", "o\n");
    fit(&ws, &["checkpoint", "--prompt", "make ours"]);
    fit(&ws, &["land", "-m", "ours"]);
    fit(&s.repo, &["push"]);
    // The colleague's commit is the first parent.
    commit(&other, "theirs.txt", "t\n");
    git(&other, &["pull", "-q", "--no-rebase", "--no-edit"]);
    git(&other, &["push", "-q"]);
    assert_eq!(fit(&s.repo, &["pull"])["result"], "fast_forward");
    let why = fit(&s.repo, &["why", "ours.txt:1"]);
    assert_eq!(why["prompt"], "make ours");
}

#[test]
fn a_pull_that_cannot_finish_changes_nothing() {
    let (s, _, other) = Sandbox::shared();
    let theirs = commit(&other, "b.txt", "theirs\n");
    git(&other, &["push", "-q"]);

    // Edits that are not committed are in the way.
    write(&s.repo, "b.txt", "mine\n");
    fit_err(&s.repo, &["pull"], "target_busy");
    assert_eq!(read(&s.repo, "b.txt"), "mine\n");

    let tip = commit(&s.repo, "b.txt", "mine\n");
    let (code, json) = fit_raw(&s.repo, &["pull"]);
    assert_eq!(code, 3);
    assert_eq!(json["error"]["code"], "pull_conflict");
    assert_eq!(json["error"]["details"]["files"][0], "b.txt");
    assert_eq!(json["error"]["details"]["remote_commit"], theirs);
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), tip);
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");
}

#[test]
fn pull_creates_a_branch_that_only_the_remote_has() {
    let (s, _, other) = Sandbox::shared();
    git(&other, &["checkout", "-q", "-b", "review"]);
    let theirs = commit(&other, "r.txt", "r");
    git(&other, &["push", "-q", "origin", "review"]);
    assert_eq!(fit(&s.repo, &["pull", "review"])["result"], "created");
    assert_eq!(git(&s.repo, &["rev-parse", "review"]), theirs);
    assert_eq!(git(&s.repo, &["branch", "--show-current"]), "main");
    fit(&s.repo, &["spawn", "one", "--onto", "review"]);
    fit_err(&s.repo, &["pull", "nowhere"], "unknown_branch");
}

#[test]
fn remotes_are_chosen_with_care() {
    let s = Sandbox::new();
    fit_err(&s.repo, &["push"], "no_remote");
    let (s, hub, _) = Sandbox::shared();
    fit_err(&s.repo, &["fetch", "--remote", "nope"], "unknown_remote");
    git(&s.repo, &["remote", "add", "gone", "/does/not/exist"]);
    fit_err(&s.repo, &["fetch", "--remote", "gone"], "remote_failed");
    fit_err(&s.repo, &["push", "--remote", "gone"], "remote_failed");
    // A fork to push to, while pulling from origin.
    let fork = s.repo.with_file_name("fork.git");
    git(&s.repo, &["init", "-q", "--bare", fork.to_str().unwrap()]);
    git(&s.repo, &["remote", "add", "fork", fork.to_str().unwrap()]);
    git(&s.repo, &["config", "remote.pushDefault", "fork"]);
    let before = git(&hub, &["rev-parse", "main"]);
    let new = commit(&s.repo, "f.txt", "f");
    assert_eq!(fit(&s.repo, &["push"])["remote"], "fork");
    assert_eq!(git(&fork, &["rev-parse", "main"]), new);
    assert_eq!(git(&hub, &["rev-parse", "main"]), before);
    assert_eq!(fit(&s.repo, &["pull"])["remote"], "origin");
}

#[test]
fn settings_are_read_the_way_git_does() {
    let (s, _, _) = Sandbox::shared();
    let fork = s.repo.with_file_name("fork.git");
    git(&s.repo, &["init", "-q", "--bare", fork.to_str().unwrap()]);
    git(&s.repo, &["remote", "add", "Fork", fork.to_str().unwrap()]);
    // Names of branches and remotes keep their case and dots, and the last value
    // counts, also if it comes from an included file.
    git(&s.repo, &["checkout", "-q", "-b", "Fix.V1"]);
    git(&s.repo, &["config", "branch.Fix.V1.pushRemote", "origin"]);
    assert_eq!(fit(&s.repo, &["push"])["remote"], "origin");
    let more = s.repo.with_file_name("more.config");
    fs::write(&more, "[branch \"Fix.V1\"]\n\tPUSHREMOTE = Fork\n").unwrap();
    git(&s.repo, &["config", "include.path", more.to_str().unwrap()]);
    let pushed = fit(&s.repo, &["push"]);
    assert_eq!(
        (&pushed["branch"], &pushed["remote"]),
        (&"Fix.V1".into(), &"Fork".into())
    );

    git(&s.repo, &["checkout", "-q", "--detach"]);
    fit_err(&s.repo, &["push"], "no_branch");
}

#[test]
fn a_push_refused_by_a_hook_says_so() {
    let (s, hub, _) = Sandbox::shared();
    let hook = hub.join("hooks/pre-receive");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\necho no pushing on fridays >&2\nexit 1\n").unwrap();
    os::make_runnable(&hook);
    commit(&s.repo, "n.txt", "n");
    let json = fit_err(&s.repo, &["push"], "push_rejected");
    let message = json["error"]["message"].as_str().unwrap();
    assert!(message.contains("no pushing on fridays"), "{message}");
}

/// A command that fails `times` times, whatever it is run on, and then passes.
fn flaky(s: &Sandbox, times: usize) -> String {
    let runs = s.repo.with_file_name("flaky-runs");
    format!(
        "echo run >> '{0}'; echo noise; test $(wc -l < '{0}') -gt {times}",
        runs.display()
    )
}

#[test]
fn a_flaky_failure_can_be_run_again() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    let command = flaky(&s, 3);
    let land = |reruns| ["land", "-m", "n", "--verify", &command, "--reruns", reruns];
    // Two runs, and both fail.
    fit_err(&ws, &land("1"), "verify_failed");
    // The third fails as well, the fourth passes, and that is on record.
    let out = fit(&ws, &land("5"));
    assert_eq!(out["landed"], true);
    assert_eq!(out["verify"]["failed_before"], 1);
    let why = fit(&s.repo, &["why", "n.txt:1"]);
    assert_eq!(why["verify"]["failed_before"], 1, "{why}");
}

#[test]
fn a_flaky_batch_does_not_cost_anyone_the_landing() {
    let s = Sandbox::new();
    let (runs, go) = (s.repo.with_file_name("runs"), s.repo.with_file_name("go"));
    // The first run passes, the second is of the batch and fails for no reason.
    let command = format!(
        "echo run >> '{0}'; n=$(wc -l < '{0}'); while [ ! -e '{1}' ]; do sleep 0.05; done; test $n -ne 2",
        runs.display(),
        go.display()
    );
    let spaces: Vec<PathBuf> = (0..3).map(|i| s.spawn(&format!("w{i}"))).collect();
    let mut lands = Vec::new();
    for (i, ws) in spaces.iter().enumerate() {
        write(ws, &format!("{i}.txt"), "x");
        lands.push(start(
            ws,
            &["land", "-m", "x", "--verify", &command, "--reruns", "1"],
        ));
        if i == 0 {
            wait_until("the first is being tested", || runs.exists());
        }
    }
    wait_until("all are queued", || queued(&s) == 3);
    fs::write(&go, "").unwrap();
    // The last lands on top of the second, as the very files that failed before.
    for child in lands {
        let (code, json) = finish(child);
        assert_eq!(code, 0, "{json}");
    }
    assert_eq!(git(&s.repo, &["rev-list", "--count", "main"]), "4");
}

#[test]
fn long_output_goes_to_a_file() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    let noisy = "seq 1 5000; exit 1";
    for args in [
        ["checkpoint", "-m", "n", "--verify", noisy],
        ["land", "-m", "n", "--verify", noisy],
    ] {
        let out = fit_command(&ws, &args).output().unwrap();
        assert_eq!(out.status.code(), Some(4));
        assert!(out.stdout.len() + out.stderr.len() < 12_000, "{args:?}");
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        let details = &json["error"]["details"];
        assert!(details["output"].as_str().unwrap().ends_with("5000"));
        let log = fs::read_to_string(details["log"].as_str().unwrap()).unwrap();
        assert_eq!(log.lines().count(), 5000);
    }
    // Only failures leave a log.
    fit(&ws, &["land", "-m", "n", "--verify", "echo fine"]);
    let logs = fs::read_dir(s.repo.join(".git/fit/logs")).unwrap();
    assert_eq!(logs.count(), 2);
}

// --- shorter commands

#[test]
fn start_makes_a_branch_and_its_workspace() {
    let s = Sandbox::new();
    let first = git(&s.repo, &["rev-parse", "main"]);
    let out = fit(&s.repo, &["start", "one"]);
    assert_eq!(out["branch_created"], true);
    assert_eq!(out["workspace"]["target"], "one");
    let one = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    write(&one, "x", "x");
    let landed = fit(&one, &["land", "-m", "x"]);
    assert_eq!(landed["target"], "one");
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), first);

    // Like `branch`, it starts where you land, unless told otherwise.
    assert_eq!(fit(&one, &["start", "two"])["base"], landed["commit"]);
    let three = fit(&one, &["start", "three", "--from", "main"]);
    assert_eq!(three["base"], first);
}

#[test]
fn a_branch_with_slashes_has_a_workspace_with_dashes() {
    let s = Sandbox::new();
    let out = fit(&s.repo, &["start", "fix/log/in"]);
    assert_eq!(out["workspace"]["name"], "fix-log-in");
    assert_eq!(out["workspace"]["target"], "fix/log/in");
    let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    assert!(ws.ends_with("fix-log-in"), "{ws:?}");
    write(&ws, "x", "x");

    // Either name leads to it.
    for name in ["fix/log/in", "fix-log-in"] {
        fit(&s.repo, &["log", name]);
        fit(&s.repo, &["status", name]);
        fit(&s.repo, &["checkpoint", "-w", name, "-m", "x"]);
    }
    // The branch is meant here, but it lacks what did not land.
    let text = fit(&s.repo, &["diff", "main", "fix/log/in"]).to_string();
    assert!(text.contains("the workspace fix-log-in has"), "{text}");
    assert_eq!(fit(&ws, &["land", "-m", "x"])["target"], "fix/log/in");
    assert_eq!(git(&s.repo, &["show", "fix/log/in:x"]), "x");

    fit_err(&s.repo, &["start", "fix/log-in"], "workspace_exists");
    fit(&s.repo, &["drop", "fix/log/in"]);
    assert!(!ws.exists());
    let out = fit(&s.repo, &["spawn", "fix/log/in", "--onto", "fix/log/in"]);
    assert_eq!(out["workspace"]["name"], "fix-log-in");

    // A path is not taken for a workspace.
    fit(&s.repo, &["spawn", "dir/file"]);
    fs::create_dir(s.repo.join("dir")).unwrap();
    write(&s.repo, "dir/file", "x");
    let out = fit(&s.repo, &["diff", "--main", "dir/file"]);
    assert!(out.to_string().contains("dir/file"), "{out}");
}

#[test]
fn a_start_that_fails_leaves_nothing() {
    let s = Sandbox::new();
    let branches = || git(&s.repo, &["branch", "--format=%(refname:short)"]);
    fit_err(&s.repo, &["start", "a//b"], "invalid_name");
    fit_err(
        &s.repo,
        &["start", "one", "--from", "nope"],
        "unknown_revision",
    );
    let warm = ["start", "one", "--warm", "b.txt"];
    fit_err(&s.repo, &warm, "invalid_warm_path");
    let only = ["start", "one", "--only", "nope"];
    fit_err(&s.repo, &only, "invalid_only_path");
    s.spawn("two");
    fit_err(&s.repo, &["start", "two"], "workspace_exists");
    assert_eq!(branches(), "main");
    // A branch that was there is not touched.
    git(&s.repo, &["branch", "one"]);
    let e = fit_err(&s.repo, &["start", "one"], "branch_exists");
    let message = e["error"]["message"].as_str().unwrap();
    assert!(message.contains("fit spawn one --onto one"), "{message}");
    assert_eq!(branches(), "main\none");
}

#[test]
fn the_command_that_tests_a_landing_can_be_a_setting() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    let land = |more: &[&str]| fit_raw(&ws, &[&["land", "-m", "x"], more].concat());
    write(&ws, "bad", "");
    // Without a test there is nothing to run again.
    let (code, json) = land(&["--reruns", "1"]);
    assert_eq!((code, &json["error"]["code"]), (1, &"bad_arguments".into()));
    fit_err(&s.repo, &["check"], "bad_arguments");

    fit(&s.repo, &["config", "fit.verify", "test ! -e bad"]);
    assert_eq!(land(&[]).0, 4);
    assert_eq!(land(&["--reruns", "1"]).0, 4);
    assert_eq!(
        land(&["--verified"]).1["error"]["code"],
        "not_verified",
        "asked for something else"
    );
    let (code, json) = land(&["--verify", "test -e bad"]);
    assert_eq!(
        (code, &json["verify"]["command"]),
        (0, &"test -e bad".into())
    );
    fit_err(&s.repo, &["check"], "verify_failed");
    write(&ws, "more", "");
    let (code, json) = land(&["--no-verify"]);
    assert_eq!((code, &json["verify"]), (0, &Value::Null));
    fs::remove_file(ws.join("bad")).unwrap();
    let (code, json) = land(&[]);
    assert_eq!(
        (code, &json["verify"]["command"]),
        (0, &"test ! -e bad".into())
    );
    assert_eq!(fit(&s.repo, &["check"])["passed"], true);
}

#[test]
fn paths_to_copy_can_be_a_setting() {
    let s = Sandbox::new();
    fit(&s.repo, &["config", "fit.warm", "cache/one, cache/two"]);
    // Nothing was built yet.
    let (code, _, err) = plain(&s.repo, &["spawn", "early"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("cache/two is not in"), "{err}");

    fs::create_dir(s.repo.join("cache")).unwrap();
    for file in ["cache/one", "cache/two"] {
        write(&s.repo, file, "built");
    }
    let copied = |args: &[&str]| {
        let out = fit(&s.repo, args);
        let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
        ["cache/one", "cache/two"].map(|file| ws.join(file).exists())
    };
    assert_eq!(copied(&["start", "a"]), [true, true]);
    assert_eq!(
        copied(&["spawn", "b", "--warm", "cache/two"]),
        [false, true]
    );
    assert_eq!(copied(&["spawn", "c", "--no-warm"]), [false, false]);
    let check = ["check", "--verify", "test -e cache/one"];
    assert_eq!(fit(&s.repo, &check)["passed"], true);

    // What git does not ignore is refused all the same.
    fit(&s.repo, &["config", "fit.warm", "b.txt"]);
    fit_err(&s.repo, &["spawn", "d"], "invalid_warm_path");
}

#[test]
fn a_misspelled_setting_is_refused() {
    let s = Sandbox::new();
    let e = fit_err(&s.repo, &["config", "fit.verfy", "x"], "bad_arguments");
    let message = e["error"]["message"].as_str().unwrap();
    assert!(message.contains("fit.verify"), "{message}");
    fit(&s.repo, &["config", "FIT.Verify", "x"]);
    assert_eq!(fit(&s.repo, &["config", "fit.verify"])["value"], "x");
}

/// Without --json, as an agent sees it: exit code, stdout and stderr.
fn plain(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fit"));
    let out = cmd.current_dir(dir).args(args).output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (
        out.status.code().unwrap(),
        text(out.stdout),
        text(out.stderr),
    )
}

#[test]
fn plain_errors_have_their_code() {
    let s = Sandbox::new();
    let (code, out, err) = plain(&s.repo, &["undo"]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert!(err.starts_with("error[no_workspace]: "), "{err}");
}

#[test]
fn plain_output_of_tests_is_short() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    let noisy = |status| format!("seq 1 5000; exit {status}");
    let (code, out, err) = plain(&ws, &["checkpoint", "--verify", &noisy(1)]);
    assert_eq!((code, out.as_str()), (4, ""));
    assert!(err.len() < 6_000 && err.contains("\n5000\n"), "{err}");
    let log = err.split("(all output: ").nth(1).unwrap();
    let log = fs::read_to_string(log.split(")\n").next().unwrap()).unwrap();
    assert_eq!(log.lines().count(), 5000);

    let (code, out, err) = plain(&ws, &["checkpoint", "--verify", &noisy(0)]);
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(out.contains("(verified)"), "{out}");
}

#[test]
fn plain_output_says_what_it_leaves_out() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    let long = |line: &str| format!("{line}\n").repeat(20_000);
    for (ws, line) in [(&one, "from one"), (&two, "from two")] {
        write(ws, "a.txt", &long(line));
        write(ws, "b.txt", &format!("{line}\n"));
    }
    let short = |dir: &Path, args: &[&str]| {
        let (code, out, err) = plain(dir, args);
        assert_eq!(code, 0, "{err}");
        assert!(out.len() < 5_000 && out.contains("left out"), "{out}");
        assert!(out.contains("from one"), "{out}");
        assert!(
            err.starts_with("warning: incomplete, left out: a.txt ("),
            "{err}"
        );
        assert!(err.contains("--all"), "{err}");
        out
    };
    let whole = |dir: &Path, args: &[&str]| {
        let (code, out, err) = plain(dir, args);
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.len() > 100_000 && !out.contains("left out"));
        out
    };
    // git takes all of a patch or, if something is missing, nothing.
    let applies = |patch: &str| {
        let file = s.repo.with_file_name("patch");
        fs::write(&file, patch).unwrap();
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&s.repo).args(["apply", "--check"]);
        cmd.arg(file).output().unwrap().status.success()
    };
    assert!(!applies(&short(&one, &["diff"])));
    assert!(applies(&whole(&one, &["diff", "--all"])));
    whole(&one, &["diff", "--path", "a.txt"]);

    let landed = fit(&one, &["land", "-m", "one"]);
    let id = landed["commit"].as_str().unwrap();
    short(&one, &["show", id]);
    whole(&one, &["show", id, "--all"]);

    let out = short(&two, &["conflicts"]);
    assert!(out.contains("fit resolve --at"), "{out}");
    whole(&two, &["conflicts", "--all"]);
    whole(&two, &["conflicts", "a.txt"]);
}

// --- big repositories

/// Files that git would have to read again to know whether they changed.
fn forgotten(dir: &Path) -> String {
    git(dir, &["diff-files", "--name-only"])
}

#[test]
fn landing_and_syncing_keep_what_git_knows_about_files() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&one, "n.txt", "n");
    fit(&one, &["land", "-m", "n"]);
    fit(&two, &["sync"]);
    for ws in [&one, &two] {
        // At most the file that is new, never those that stayed the same.
        assert!(!forgotten(ws).contains("a.txt"));
        assert_eq!(git(ws, &["status", "--porcelain"]), "");
    }
}

#[test]
fn files_with_a_new_time_are_not_read_again() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    let known = "test -z \"$(git diff-files --name-only)\"";
    for file in ["1.txt", "2.txt", "3.txt"] {
        write(&ws, file, file);
        fit(&ws, &["land", "-m", file, "--verify", known]);
    }
    // An edit of the same size is still noticed.
    write(&ws, "4.txt", "4");
    let sneaky = ["land", "-m", "4", "--verify", "echo c > b.txt"];
    fit_err(&ws, &sneaky, "changed_during_verify");
}

#[cfg(unix)]
#[test]
fn a_hook_that_edits_the_test_checkout_is_noticed() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    let before = git(&s.repo, &["rev-parse", "main"]);
    let hook = s.repo.join(".git/hooks/post-checkout");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    // Of the same size, so that only the time tells.
    fs::write(&hook, "#!/bin/sh\necho X > b.txt\n").unwrap();
    os::make_runnable(&hook);
    // Several times, as it depends on when exactly the hook runs.
    for _ in 0..5 {
        let args = ["land", "-m", "n", "--verify", "grep -q X b.txt"];
        let e = fit_err(&ws, &args, "changed_during_verify");
        assert_eq!(e["error"]["details"]["files"], serde_json::json!(["b.txt"]));
    }
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), before);
}

impl Sandbox {
    /// Enough of them for cloning to be worth it.
    fn with_many_files() -> Self {
        let s = Self::new();
        for d in 0..21 {
            let dir = s.repo.join(format!("d{}/e{d}", d % 3));
            fs::create_dir_all(&dir).unwrap();
            for i in 0..100 {
                write(&dir, &format!("{i}"), &format!("{d} {i}\n"));
            }
        }
        #[cfg(unix)]
        os::symlink("../../a.txt", s.repo.join("d0/e0/link")).unwrap();
        git(&s.repo, &["add", "."]);
        git(&s.repo, &["update-index", "--chmod=+x", "d0/e0/1"]);
        git(&s.repo, &["commit", "-q", "-m", "many"]);
        git(&s.repo, &["checkout", "-q", "--", "."]);
        // Files as new as the index are not trusted, so let some time go by.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        git(&s.repo, &["reset", "-q", "--hard"]);
        git(&s.repo, &["update-index", "--really-refresh"]);
        s
    }
}

/// Spawn in a sandbox with many files. Says whether directories were cloned.
fn spawn_big(s: &Sandbox, name: &str) -> (PathBuf, bool) {
    let trace = s.repo.with_file_name(format!("trace-{name}"));
    let out = fit_command(&s.repo, &["spawn", name])
        .env("FIT_TRACE", &trace)
        .output()
        .unwrap();
    assert!(out.status.success());
    let cloned = fs::read_to_string(&trace)
        .unwrap_or_default()
        .contains("cloned");
    (s.repo.with_file_name("proj.fit").join(name), cloned)
}

#[test]
fn files_share_blocks_where_that_works() {
    let s = Sandbox::with_many_files();
    fs::create_dir(s.repo.join("cache")).unwrap();
    write(&s.repo, "cache/big", &"built ".repeat(10_000));
    // Neither of these may reach the workspace.
    write(&s.repo, "d1/e1/5", "X 5\n");
    fs::remove_file(s.repo.join("d2/e5/7")).unwrap();
    let trace = s.repo.with_file_name("trace");
    let out = fit_command(&s.repo, &["spawn", "one", "--warm", "cache"])
        .env("FIT_TRACE", &trace)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let trace = fs::read_to_string(&trace).unwrap();
    // CI also runs this on Btrfs, XFS and ReFS.
    if std::env::var_os("FIT_TEST_SHARES").is_some() {
        assert!(trace.contains("files share blocks"), "{trace}");
        assert!(trace.contains("copies share blocks"), "{trace}");
    }
    let ws = s.repo.with_file_name("proj.fit").join("one");
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    assert_eq!(read(&ws, "d1/e1/5"), "1 5\n");
    assert_eq!(read(&ws, "d2/e5/7"), "5 7\n");
    assert_eq!(read(&ws, "cache/big").len(), 60_000);
    assert!(!ws.join(".fit-probe").exists());
    // What one of them changes is not seen by the other.
    write(&ws, "d0/e0/3", "mine\n");
    write(&ws, "cache/big", "mine");
    assert_eq!(read(&s.repo, "d0/e0/3"), "0 3\n");
    assert_eq!(read(&s.repo, "cache/big").len(), 60_000);
}

#[test]
fn cloned_files_are_tested_with_new_times() {
    let s = Sandbox::with_many_files();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n");
    // So that some directories are written and the others are cloned.
    write(&s.repo, "d1/e1/5", "X 5\n");
    let built = s.repo.with_file_name("built");
    fs::write(&built, "").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let trace = s.repo.with_file_name("trace");
    let known = "test -z \"$(git diff-files)\"";
    let rebuilds = format!(
        "test -z \"$(find d0 d1 d2 -type f ! -newer '{}')\" && {known}",
        built.display()
    );
    let out = fit_command(&ws, &["land", "-m", "n", "--verify", &rebuilds])
        .env("FIT_TRACE", &trace)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let trace = fs::read_to_string(&trace).unwrap();
    assert_eq!(trace.contains("cloned"), cfg!(target_os = "macos"));
}

#[test]
fn bisect_builds_from_files_with_new_times() {
    let s = Sandbox::with_many_files();
    let good = git(&s.repo, &["rev-parse", "main"]);
    for i in 0..3 {
        write(&s.repo, "n.txt", &i.to_string());
        git(&s.repo, &["add", "n.txt"]);
        git(&s.repo, &["commit", "-q", "-m", &format!("n {i}")]);
    }
    let bad = git(&s.repo, &["rev-parse", "main~1"]);
    let built = s.repo.with_file_name("built");
    fs::write(&built, "").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    // An old file exits with 126, which is an error and not a verdict.
    let command = format!(
        "test -z \"$(find d0 d1 d2 -type f ! -newer '{}')\" || exit 126; ! grep -q '[12]' n.txt",
        built.display()
    );
    let out = fit(&s.repo, &["bisect", "--good", &good, "--run", &command]);
    assert_eq!(out["first_bad"], bad);
}

#[test]
fn if_cloning_fails_halfway_all_files_are_written() {
    let s = Sandbox::with_many_files();
    let trace = s.repo.with_file_name("trace");
    let out = fit_command(&s.repo, &["spawn", "one"])
        .env("FIT_FAIL_AT", "clone")
        .env("FIT_TRACE", &trace)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let trace = fs::read_to_string(&trace).unwrap();
    assert_eq!(trace.contains("clone undone"), cfg!(target_os = "macos"));
    let ws = s.repo.with_file_name("proj.fit").join("one");
    assert_eq!(git(&ws, &["status", "--porcelain", "--ignored"]), "");
    assert_eq!(read(&ws, "d2/e20/99"), "20 99\n");
    assert_eq!(fit(&ws, &["checkpoint"])["created"], false);
    assert_eq!(git(&s.repo, &["worktree", "list"]).lines().count(), 2);

    // The same for a test checkout, whose files must all be new.
    write(&ws, "n.txt", "n");
    let built = s.repo.with_file_name("built");
    fs::write(&built, "").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let rebuilds = format!(
        "test $(find d0 d1 d2 -type f -newer '{}' | wc -l) = 2100",
        built.display()
    );
    let out = fit_command(&ws, &["land", "-m", "n", "--verify", &rebuilds])
        .env("FIT_FAIL_AT", "clone")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    // The main tree, the workspace and the one test checkout that is kept.
    assert_eq!(git(&s.repo, &["worktree", "list"]).lines().count(), 3);
}

#[test]
fn cloned_workspaces_hold_exactly_the_commit() {
    let s = Sandbox::with_many_files();

    // None of this may reach the workspace: an edit of the same size, a new file,
    // an ignored one, a deletion and an edit that was staged.
    write(&s.repo, "d1/e1/5", "X 5\n");
    write(&s.repo, "d1/e4/new", "new");
    fs::create_dir(s.repo.join("d2/e2/cache")).unwrap();
    write(&s.repo, "d2/e2/cache/x", "x");
    fs::remove_file(s.repo.join("d2/e5/7")).unwrap();
    write(&s.repo, "d2/e8/8", "staged");
    git(&s.repo, &["add", "d2/e8/8"]);
    let hook = s.repo.join(".git/hooks/post-checkout");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    let ran = s.repo.with_file_name("hook-ran");
    fs::write(
        &hook,
        format!("#!/bin/sh\necho \"$2 $3\" >> '{}'\n", ran.display()),
    )
    .unwrap();
    os::make_runnable(&hook);

    let exact = |ws: &Path| {
        assert_eq!(forgotten(ws), "");
        assert_eq!(git(ws, &["status", "--porcelain", "--ignored"]), "");
        // Read everything, trusting no times.
        let fresh = ws.with_extension("index");
        let read_all = Command::new("git")
            .current_dir(ws)
            .env("GIT_INDEX_FILE", &fresh)
            .args(["add", "-A"])
            .status();
        assert!(read_all.unwrap().success());
        let tree = Command::new("git")
            .current_dir(ws)
            .env("GIT_INDEX_FILE", &fresh)
            .arg("write-tree")
            .output();
        let tree = String::from_utf8(tree.unwrap().stdout).unwrap();
        // On Windows, files do not say which of them can be run.
        if cfg!(unix) {
            assert_eq!(tree.trim(), git(&s.repo, &["rev-parse", "main^{tree}"]));
        }
        assert_eq!(fit(ws, &["checkpoint"])["created"], false);
    };
    let can_clone = cfg!(target_os = "macos");
    let (one, cloned) = spawn_big(&s, "one");
    assert_eq!(cloned, can_clone);
    exact(&one);
    let tip = git(&s.repo, &["rev-parse", "main"]);
    assert_eq!(fs::read_to_string(&ran).unwrap(), format!("{tip} 1\n"));

    // An edit in one is not an edit in the other.
    write(&one, "d0/e3/3", "mine");
    assert_eq!(read(&s.repo, "d0/e3/3"), "3 3\n");
    fit(
        &one,
        &[
            "land",
            "-m",
            "x",
            "--verify",
            "test \"$(cat d0/e3/3)\" = mine",
        ],
    );

    // Other attributes can mean other contents, so then all files are written.
    write(&s.repo, "d1/.gitattributes", "* text eol=crlf\n");
    git(&s.repo, &["add", "d1/.gitattributes"]);
    let (two, cloned) = spawn_big(&s, "two");
    assert!(!cloned);
    exact(&two);
}

// --- testing a branch after landing

#[test]
fn check_finds_the_landing_that_broke_the_branch() {
    let s = Sandbox::new();
    let runs = s.repo.with_file_name("runs");
    let command = format!("echo run >> '{}'; test ! -e bad.txt", runs.display());
    let check = ["check", "main", "--verify", &command];
    let out = fit(&s.repo, &check);
    assert_eq!(out["passed"], true);
    // Nothing new, so nothing to run.
    assert_eq!(fit(&s.repo, &check)["runs"], 0);

    let ws = fit(&s.repo, &["spawn", "one", "--agent", "bob"]);
    let ws = PathBuf::from(ws["workspace"]["path"].as_str().unwrap());
    let mut landed = Vec::new();
    for i in 0..10 {
        let file = if i == 6 {
            "bad.txt".into()
        } else {
            format!("{i}.txt")
        };
        write(&ws, &file, "x");
        let out = fit(&ws, &["land", "-m", &format!("change {i}")]);
        landed.push(out["commit"].as_str().unwrap().to_string());
    }
    fs::remove_file(&runs).unwrap();
    // From inside a workspace, it is about the branch that it lands on.
    let e = fit_err(&ws, &["check", "--verify", &command], "verify_failed");
    let details = &e["error"]["details"];
    assert_eq!(details["culprit"]["commit"], landed[6]);
    assert_eq!(details["culprit"]["message"], "change 6");
    assert_eq!(details["culprit"]["workspace"], "one");
    assert_eq!(details["culprit"]["agent"], "bob");
    assert_eq!(details["last_good"], landed[5]);
    let count = fs::read_to_string(&runs).unwrap().lines().count();
    assert_eq!(details["runs"], count);
    assert!(count <= 5, "{count} runs for 10 commits");

    // Nothing was changed, and once it is repaired it passes.
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), landed[9]);
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");
    fs::remove_file(ws.join("bad.txt")).unwrap();
    fit(&ws, &["land", "-m", "repair"]);
    assert_eq!(fit(&s.repo, &check)["passed"], true);
}

#[test]
fn a_failed_test_says_that_dependencies_are_not_installed() {
    let s = Sandbox::new();
    write(&s.repo, ".gitignore", "node_modules/\n");
    fs::create_dir(s.repo.join("web")).unwrap();
    write(&s.repo, "web/package.json", "{}\n");
    git(&s.repo, &["add", "."]);
    git(&s.repo, &["commit", "-q", "-m", "web"]);
    let ws = s.spawn("one");
    write(&ws, "new.txt", "x");
    let test = "test -e web/node_modules/tool";
    let land = |command| {
        fit_err(
            &ws,
            &["land", "-m", "x", "--verify", command],
            "verify_failed",
        )
    };
    let hint = |e: &Value| {
        let message = e["error"]["message"].as_str().unwrap();
        let said = message.contains("dependencies are not installed");
        let missing = e["error"]["details"]["missing_dependencies"].clone();
        assert_eq!(said, missing != json!([]), "{e}");
        missing
    };
    // Nobody has them, so they cannot be what makes the difference.
    assert_eq!(hint(&land(test)), json!([]));

    fs::create_dir(ws.join("web/node_modules")).unwrap();
    write(&ws, "web/node_modules/tool", "");
    assert_eq!(hint(&land(test)), json!(["web/node_modules"]));
    let e = fit_err(&ws, &["check", "--verify", test], "verify_failed");
    assert_eq!(hint(&e), json!(["web/node_modules"]));

    // The command installed them, and fails for another reason.
    assert_eq!(hint(&land("mkdir web/node_modules && false")), json!([]));
    let install = "mkdir web/node_modules && touch web/node_modules/tool";
    let command = format!("{install} && {test}");
    let out = fit(&ws, &["land", "-m", "x", "--verify", &command]);
    assert_eq!(out["landed"], true);
}

#[test]
fn check_says_what_it_does_not_know() {
    let s = Sandbox::new();
    let first = git(&s.repo, &["rev-parse", "main"]);
    let ws = s.spawn("one");
    write(&ws, "bad.txt", "x");
    let landed = fit(&ws, &["land", "-m", "bad"])["commit"].clone();
    let command = "test ! -e bad.txt";
    let e = fit_err(&s.repo, &["check", "--verify", command], "verify_failed");
    assert_eq!(e["error"]["details"]["culprit"], Value::Null);
    let args = ["check", "--verify", command, "--good", &first];
    let e = fit_err(&s.repo, &args, "verify_failed");
    assert_eq!(e["error"]["details"]["culprit"]["commit"], landed);

    // A commit from elsewhere is no help, and neither is one that was reset away.
    git(&s.repo, &["checkout", "-q", "--orphan", "other"]);
    git(&s.repo, &["commit", "-q", "-m", "other"]);
    let args = ["check", "main", "--verify", command, "--good", "other"];
    fit_err(&s.repo, &args, "not_an_ancestor");
}

#[test]
fn landings_go_on_during_a_check() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    let (begun, go) = (s.repo.with_file_name("begun"), s.repo.with_file_name("go"));
    let command = format!(
        "touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done",
        begun.display(),
        go.display()
    );
    let tip = git(&s.repo, &["rev-parse", "main"]);
    let check = start(&s.repo, &["check", "--verify", &command]);
    wait_until("the check has begun", || begun.exists());
    write(&ws, "n.txt", "n");
    fit(&ws, &["land", "-m", "n", "--verify", "test -e n.txt"]);
    fs::write(&go, "").unwrap();
    let (code, json) = finish(check);
    assert_eq!(code, 0, "{json}");
    assert_eq!(json["commit"], tip);
}

#[test]
fn check_does_not_accept_a_command_that_repairs_files() {
    let s = Sandbox::new();
    let first = git(&s.repo, &["rev-parse", "main"]);
    write(&s.repo, "b.txt", "bad\n");
    git(&s.repo, &["commit", "-qam", "by hand"]);
    let bad = git(&s.repo, &["rev-parse", "main"]);
    write(&s.repo, "c.txt", "c");
    git(&s.repo, &["add", "c.txt"]);
    git(&s.repo, &["commit", "-qm", "harmless"]);

    let repairs = "test \"$(cat b.txt)\" = b || echo b > b.txt";
    let args = [
        "check", "--verify", repairs, "--good", &first, "--reruns", "2",
    ];
    let e = fit_err(&s.repo, &args, "changed_during_verify");
    let details = &e["error"]["details"];
    assert_eq!(details["files"], serde_json::json!(["b.txt"]));
    // It was not landed with fit, so only the commit is known.
    assert_eq!(details["culprit"]["commit"], bad);
    assert_eq!(details["culprit"]["workspace"], Value::Null);
    assert_eq!(details["runs"], 2);
    // It did not count as passing, so it fails again.
    fit_err(&s.repo, &args, "changed_during_verify");
}

#[test]
fn check_can_run_a_flaky_command_again_and_stops_one_that_hangs() {
    let s = Sandbox::new();
    let command = flaky(&s, 2);
    let args = ["check", "--verify", &command, "--reruns", "2"];
    assert_eq!(fit(&s.repo, &args)["runs"], 3);

    let args = [
        "check",
        "--verify",
        "sleep 60",
        "--verify-timeout",
        "1",
        "--reruns",
        "2",
    ];
    let e = fit_err(&s.repo, &args, "verify_failed");
    assert_eq!(e["error"]["details"]["timed_out"], true);
    assert_eq!(e["error"]["details"]["runs"], 1);
}

// --- what a workspace has besides its files

fn ports_of(file: &Path) -> Vec<u16> {
    let text = fs::read_to_string(file).unwrap();
    text.lines().map(|l| l.trim().parse().unwrap()).collect()
}

#[test]
fn every_checkout_has_ports_of_its_own() {
    let s = Sandbox::new();
    let seen = s.repo.with_file_name("ports");
    let note = format!("echo $FIT_PORT >> '{}'", seen.display());
    let one = fit(&s.repo, &["spawn", "one"]);
    let two = fit(&s.repo, &["spawn", "two"]);
    let (first, second) = (one["port"].as_u64().unwrap(), two["port"].as_u64().unwrap());
    assert!(first.abs_diff(second) >= 10, "{first} {second}");
    let one = PathBuf::from(one["workspace"]["path"].as_str().unwrap());

    // It stays the same, whatever the agent's own shell says.
    let verify = ["checkpoint", "--verify", &note];
    for _ in 0..2 {
        let out = fit_command(&one, &verify).env("FIT_PORT", "1").output();
        assert!(out.unwrap().status.success());
    }
    // The checkout for tests has others.
    write(&one, "n.txt", "n");
    fit(&one, &["land", "-m", "n", "--verify", &note]);
    fit(&s.repo, &["check", "--verify", &note]);
    let seen = ports_of(&seen);
    assert_eq!(seen[..2], [first as u16; 2]);
    assert!(!seen[2..].contains(&(first as u16)) && !seen[2..].contains(&(second as u16)));
    assert_eq!(fit(&s.repo, &["list"])["workspaces"][0]["port"], first);

    // Those of a dropped workspace can be used again.
    fit(&s.repo, &["drop", "-w", "one"]);
    assert_eq!(fit(&s.repo, &["spawn", "three"])["port"], first);
}

#[test]
fn tests_at_the_same_time_have_different_ports() {
    let s = Sandbox::new();
    let (seen, go) = (s.repo.with_file_name("ports"), s.repo.with_file_name("go"));
    let command = format!(
        "echo $FIT_PORT >> '{}'; while [ ! -e '{}' ]; do sleep 0.05; done",
        seen.display(),
        go.display()
    );
    let mut lands = Vec::new();
    for name in ["one", "two", "three"] {
        let ws = fit(&s.repo, &["start", name]);
        let ws = PathBuf::from(ws["workspace"]["path"].as_str().unwrap());
        write(&ws, "n.txt", "n");
        lands.push(start(&ws, &["land", "-m", "n", "--verify", &command]));
    }
    wait_until("all are being tested", || {
        fs::read_to_string(&seen).is_ok_and(|t| t.lines().count() == 3)
    });
    fs::write(&go, "").unwrap();
    for child in lands {
        assert_eq!(finish(child).0, 0);
    }
    let mut ports = ports_of(&seen);
    ports.sort();
    ports.dedup();
    assert_eq!(ports.len(), 3);
}

#[test]
fn commands_of_many_agents_take_turns() {
    let s = Sandbox::new();
    let (turns, seen) = (
        s.repo.with_file_name("turns"),
        s.repo.with_file_name("seen"),
    );
    let go = s.repo.with_file_name("go");
    fit(&s.repo, &["config", "fit.maxRunning", "1"]);
    // What has a turn can use fit without waiting for itself.
    let nested = s.spawn("nested");
    let command = format!(
        "cd '{}' && '{}' checkpoint --verify true && echo x >> '{}'; \
         while [ ! -e '{}' ]; do sleep 0.05; done",
        nested.display(),
        env!("CARGO_BIN_EXE_fit"),
        seen.display(),
        go.display()
    );
    let run = |name: &str| {
        fit_command(&s.spawn(name), &["checkpoint", "--verify", &command])
            .env("FIT_TURNS", &turns)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let begun = || fs::read_to_string(&seen).map_or(0, |t| t.lines().count());
    let first = run("one");
    wait_until("the first runs", || begun() == 1);
    let second = run("two");
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert_eq!(begun(), 1);
    fs::write(&go, "").unwrap();
    assert!(first.wait_with_output().unwrap().status.success());
    let second = second.wait_with_output().unwrap();
    assert!(second.status.success());
    let said = String::from_utf8_lossy(&second.stderr);
    assert!(said.contains("waiting for a turn"), "{said}");
    assert_eq!(begun(), 2);
}

#[cfg(unix)]
#[test]
fn commands_let_other_programs_go_first() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    let seen = s.repo.with_file_name("nice");
    let command = format!("ps -o nice= -p $$ > '{}'", seen.display());
    fit(&ws, &["checkpoint", "--verify", &command]);
    let nice: i32 = fs::read_to_string(&seen).unwrap().trim().parse().unwrap();
    assert!(nice >= 5, "{nice}");
}

#[cfg(target_os = "macos")]
#[test]
fn warm_directories_are_cloned_whole() {
    let s = Sandbox::new();
    fs::create_dir_all(s.repo.join("cache/deep")).unwrap();
    write(&s.repo, "cache/deep/big", "built");
    std::os::unix::fs::symlink("deep/big", s.repo.join("cache/link")).unwrap();
    let trace = s.repo.with_file_name("trace");
    let out = fit_command(&s.repo, &["spawn", "one", "--warm", "cache"])
        .env("FIT_TRACE", &trace)
        .output()
        .unwrap();
    assert!(out.status.success());
    let trace = fs::read_to_string(&trace).unwrap();
    assert!(trace.contains("cloned whole"), "{trace}");
    let out: Value = serde_json::from_slice(&out.stdout).unwrap();
    let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    let time = |dir: &Path| {
        fs::metadata(dir.join("cache/deep/big"))
            .unwrap()
            .modified()
            .unwrap()
    };
    assert_eq!(time(&ws), time(&s.repo));
    assert_eq!(
        fs::read_link(ws.join("cache/link")).unwrap(),
        Path::new("deep/big")
    );
    // It is a copy: neither sees what happens to the other.
    write(&ws, "cache/deep/big", "changed");
    assert_eq!(read(&s.repo, "cache/deep/big"), "built");
}

#[test]
fn a_workspace_can_be_set_up_and_torn_down() {
    let s = Sandbox::new();
    let gone = s.repo.with_file_name("gone");
    // It can use fit, also for the workspace that it is in.
    let fit_path = env!("CARGO_BIN_EXE_fit");
    let setup = format!(
        "mkdir cache && echo $FIT_WORKSPACE $FIT_PORT > cache/env && cat \"$FIT_ROOT/b.txt\" \
         >> cache/env && '{fit_path}' list && '{fit_path}' checkpoint -m prepared"
    );
    let teardown = format!("echo $FIT_WORKSPACE >> '{}'", gone.display());
    fit(&s.repo, &["config", "fit.setup", &setup]);
    fit(&s.repo, &["config", "fit.teardown", &teardown]);
    let out = fit(&s.repo, &["spawn", "one"]);
    let one = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    assert_eq!(read(&one, "cache/env"), format!("one {}\nb\n", out["port"]));
    fit(&s.repo, &["drop", "-w", "one"]);
    assert_eq!(fs::read_to_string(&gone).unwrap(), "one\n");

    // Options win.
    let out = fit(&s.repo, &["spawn", "two", "--no-setup"]);
    let two = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    assert!(!two.join("cache").exists());
    fit(&s.repo, &["drop", "-w", "two", "--no-teardown"]);
    assert_eq!(fs::read_to_string(&gone).unwrap(), "one\n");

    // If it fails, nothing is left, not even the branch.
    let bad = ["start", "three", "--setup", "echo oops; exit 7"];
    let e = fit_err(&s.repo, &bad, "setup_failed");
    assert_eq!(e["error"]["details"]["exit_code"], 7, "{e}");
    assert_eq!(e["error"]["details"]["output"], "oops");
    assert_eq!(fs::read_to_string(&gone).unwrap(), "one\nthree\n");
    assert_eq!(git(&s.repo, &["branch", "--list", "three"]), "");
    fit(&s.repo, &["start", "three", "--setup", "true"]);

    // A teardown that fails does not keep the workspace.
    fit(&s.repo, &["config", "fit.teardown", "exit 3"]);
    let out = fit(&s.repo, &["drop", "-w", "three"]);
    let warning = out["warning"].as_str().unwrap();
    assert!(warning.contains("exited with 3"), "{out}");
    assert_eq!(fit(&s.repo, &["list"])["workspaces"], serde_json::json!([]));
}

/// Make the newest checkpoint of a workspace look older.
fn age(s: &Sandbox, name: &str, secs: u64) {
    let name = format!("refs/fit/ws/{name}");
    let text = git(&s.repo, &["cat-file", "commit", &name]);
    let (before, rest) = text.split_once("\"created_unix\":").unwrap();
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap();
    let then = rest[..end].parse::<u64>().unwrap() - secs;
    let raw = s.repo.with_file_name("raw");
    let text = format!("{before}\"created_unix\":{then}{}\n", &rest[end..]);
    fs::write(&raw, text).unwrap();
    let raw = raw.to_str().unwrap();
    let id = git(&s.repo, &["hash-object", "-t", "commit", "-w", raw]);
    git(&s.repo, &["update-ref", &name, &id]);
}

/// The same for its claims.
fn age_claims(s: &Sandbox) {
    let file = s.repo.join(".git/fit/claims.json");
    let mut all: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    for claim in all.as_array_mut().unwrap() {
        claim["since_unix"] = 1000.into();
    }
    fs::write(&file, all.to_string()).unwrap();
}

#[test]
fn only_an_idle_agent_loses_its_task() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    fit(&one, &["claim", "docs"]);
    let take = ["claim", "docs", "--take", "--idle", "30"];
    fit_err(&two, &take, "claimed");
    age_claims(&s);
    // The claim is old, but not the last checkpoint.
    fit_err(&two, &take, "claimed");
    age(&s, "one", 3600);

    // It has not saved for an hour, but is running a test.
    let (begun, go) = (s.repo.with_file_name("begun"), s.repo.with_file_name("go"));
    let command = format!(
        "touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done",
        begun.display(),
        go.display()
    );
    let test = start(&one, &["checkpoint", "--verify", &command]);
    wait_until("the test runs", || begun.exists());
    fit_err(&two, &take, "claimed");
    fs::write(&go, "").unwrap();
    assert_eq!(finish(test).0, 0);

    // Or it has edited a file since.
    age(&s, "one", 3600);
    write(&one, "n.txt", "n");
    fit_err(&two, &take, "claimed");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let file = fs::File::options().write(true).open(one.join("n.txt"));
    file.unwrap().set_modified(old).unwrap();
    assert_eq!(fit(&two, &take)["taken_from"][0]["workspace"], "one");
    fit_err(&two, &["claim", "x", "--idle", "5"], "bad_usage");
}

#[test]
fn finished_workspaces_can_be_dropped_together() {
    let s = Sandbox::new();
    let names = ["done", "edited", "fresh", "here", "recent"];
    let spaces: Vec<PathBuf> = names.iter().map(|n| s.spawn(n)).collect();
    for (i, ws) in spaces.iter().enumerate().filter(|(i, _)| *i != 2) {
        write(ws, &format!("{i}.txt"), "x");
        fit(ws, &["land", "-m", "x"]);
    }
    write(&spaces[1], "more.txt", "x");
    fit(&spaces[1], &["checkpoint"]);
    names[..4].iter().for_each(|name| age(&s, name, 7200));

    let out = fit(&spaces[3], &["drop", "--landed"]);
    let dropped = out["workspaces"].as_array().unwrap();
    assert_eq!(dropped.len(), 1, "{out}");
    assert_eq!(dropped[0]["dropped"], "done");
    let reasons = out["kept"].as_array().unwrap().iter();
    let reasons = reasons.map(|k| k["reason"].as_str().unwrap());
    let expected = [
        "has changes that have not landed",
        "nothing has landed from it",
        "you are in it",
        "active",
    ];
    assert_eq!(reasons.collect::<Vec<_>>(), expected);
    assert!(!spaces[0].exists() && spaces[1..].iter().all(|p| p.exists()));

    let out = fit(&s.repo, &["drop", "--landed", "--idle", "0"]);
    assert_eq!(out["workspaces"].as_array().unwrap().len(), 2, "{out}");
}

#[test]
fn check_can_take_back_what_broke_the_branch() {
    let s = Sandbox::new();
    let command = "test ! -e bad.txt";
    let check = ["check", "main", "--verify", command, "--revert"];
    fit(&s.repo, &check);
    let ws = s.spawn("one");
    for file in ["1.txt", "bad.txt", "2.txt"] {
        write(&ws, file, "x");
        fit(&ws, &["land", "-m", file]);
    }
    let bad = git(&s.repo, &["rev-parse", "main~1"]);
    let out = fit(&s.repo, &check);
    assert_eq!(out["reverted"]["commit"], bad, "{out}");
    assert_eq!(out["passed"], true);
    assert_eq!(out["commit"], git(&s.repo, &["rev-parse", "main"]));
    let message = git(&s.repo, &["log", "-1", "--format=%B", "main"]);
    assert!(message.starts_with("Revert \"bad.txt\"\n\nThis reverts commit "));
    // The files of the main working tree follow, and the rest stays.
    assert!(!s.repo.join("bad.txt").exists() && s.repo.join("2.txt").exists());
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");
    // It is known to pass.
    assert_eq!(fit(&s.repo, &check)["runs"], 0);
}

#[test]
fn check_leaves_the_branch_alone_if_taking_back_does_not_help() {
    let s = Sandbox::new();
    let command = "test ! -e bad.txt && test ! -e worse.txt";
    let check = ["check", "main", "--verify", command, "--revert"];
    fit(&s.repo, &check);
    let ws = s.spawn("one");
    for file in ["bad.txt", "worse.txt"] {
        write(&ws, file, "x");
        fit(&ws, &["land", "-m", file]);
    }
    let tip = git(&s.repo, &["rev-parse", "main"]);
    let e = fit_err(&s.repo, &check, "verify_failed");
    let why = &e["error"]["details"]["not_reverted"]["reason"];
    assert!(why.as_str().unwrap().contains("does not pass"), "{e}");
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), tip);

    // Something was built on it.
    fs::remove_file(ws.join("worse.txt")).unwrap();
    write(&ws, "bad.txt", "y");
    fit(&ws, &["land", "-m", "on top"]);
    let tip = git(&s.repo, &["rev-parse", "main"]);
    let e = fit_err(&s.repo, &check, "verify_failed");
    let refused = &e["error"]["details"]["not_reverted"];
    assert_eq!(refused["details"]["files"][0], "bad.txt", "{e}");
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), tip);
}

#[test]
fn a_commit_is_taken_back_while_others_land() {
    let s = Sandbox::new();
    let (begun, go) = (s.repo.with_file_name("begun"), s.repo.with_file_name("go"));
    // Without the bad file, it waits: that is the test of the branch without the commit.
    let command = format!(
        "test ! -e bad.txt || exit 1; test -e 1.txt || exit 0
         touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done",
        begun.display(),
        go.display()
    );
    let check = ["check", "main", "--verify", &command, "--revert"];
    fit(&s.repo, &check);
    let ws = s.spawn("one");
    for file in ["bad.txt", "1.txt"] {
        write(&ws, file, "x");
        fit(&ws, &["land", "-m", file]);
    }
    let running = start(&s.repo, &check);
    wait_until("it is tested without the commit", || begun.exists());
    write(&ws, "2.txt", "x");
    fit(&ws, &["land", "-m", "meanwhile"]);
    fs::write(&go, "").unwrap();
    let (code, out) = finish(running);
    assert_eq!(code, 0, "{out}");
    // What landed meanwhile has not been tested with it.
    assert_eq!(out["passed"], false);
    assert!(!s.repo.join("bad.txt").exists() && s.repo.join("2.txt").exists());
    assert_eq!(fit(&s.repo, &check)["runs"], 1);
}

fn journal(s: &Sandbox) -> Vec<Value> {
    let text = fs::read_to_string(s.repo.join(".git/fit/journal.jsonl")).unwrap_or_default();
    let lines = text.lines().map(serde_json::from_str);
    lines.collect::<Result<_, _>>().unwrap()
}

#[test]
fn what_came_of_commands_is_recorded_without_what_was_typed() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "a.txt", "one\n");
    let test = "test ! -f a.txt || grep -q one a.txt";
    let land = ["land", "-m", "hunter2", "--verify", test];
    assert_eq!(fit(&ws, &land)["landed"], true);
    fit_raw(&ws, &["land", "--hunter=hunter2"]);
    fit_raw(&ws, &["hunter2"]);
    let other = s.spawn("two");
    write(&s.repo, "a.txt", "main\n");
    fit(&s.repo, &["commit", "-m", "hunter2"]);
    write(&other, "a.txt", "two\n");
    fit_err(&other, &["sync"], "conflict");

    let all = journal(&s);
    let of =
        |command: &str| -> Vec<&Value> { all.iter().filter(|e| e["command"] == command).collect() };
    let landing = of("land");
    assert_eq!(landing[0]["landed"], true);
    assert_eq!(landing[0]["workspace"], "one");
    assert_eq!(landing[1]["unknown"], "--hunter");
    assert_eq!(landing[1]["error"], "bad_usage");
    assert_eq!(of("")[0]["unknown"], "<other>");
    assert_eq!(of("_test")[0]["test"]["passed"], true);
    let sync = of("sync")[0];
    assert_eq!(sync["error"], "conflict");
    assert_eq!(sync["files"], serde_json::json!(["a.txt"]));
    let text = Value::from(all.clone()).to_string();
    assert!(!text.contains("hunter2"), "{text}");
    assert!(!text.contains("grep"), "{text}");

    fit(&s.repo, &["config", "fit.journal", "false"]);
    let before = journal(&s).len();
    fit(&s.repo, &["status"]);
    assert_eq!(journal(&s).len(), before);
}

/// Put back the time of everything that was recorded, as if it had happened earlier.
fn age_journal(s: &Sandbox, secs: u64) {
    let mut events = journal(s);
    for event in &mut events {
        event["at_unix"] = (event["at_unix"].as_u64().unwrap() - secs).into();
    }
    let lines: Vec<String> = events.iter().map(|e| format!("{e}\n")).collect();
    fs::write(s.repo.join(".git/fit/journal.jsonl"), lines.concat()).unwrap();
}

#[test]
fn what_keeps_going_wrong_is_found_and_told_once() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    for time in 1..=3 {
        fit_raw(&ws, &["diff", "--zoom"]);
        fit_raw(&ws, &["diff", "--zoom"]);
        write(&ws, "n.txt", &format!("{time}"));
        let landed = fit(&ws, &["land", "-m", "x"]);
        let id = match time {
            3 => Value::from("option:diff --zoom"),
            _ => Value::Null,
        };
        assert_eq!(landed["noticed"]["id"], id, "{landed}");
        age_journal(&s, 3600);
    }
    write(&ws, "n.txt", "again");
    let again = fit(&ws, &["land", "-m", "x"]);
    assert_eq!(again["noticed"], Value::Null);

    let retro = fit(&s.repo, &["retro"]);
    let found = &retro["findings"][0];
    assert_eq!(found["id"], "option:diff --zoom");
    assert_eq!(found["occasions"], 3);
    assert_eq!(found["times"], 6);
    assert_eq!(found["about"], "fit");
    assert_eq!(retro["effort"]["landed"], 4);
    assert_eq!(retro["unused"], Value::Null);

    // Together with another repository, once is enough to make it more.
    let other = Sandbox::new();
    fit(&other.repo, &["status"]);
    fit_raw(&other.repo, &["diff", "--zoom"]);
    let dir = other.repo.to_str().unwrap();
    let both = fit(&s.repo, &["retro", "--in", dir]);
    assert_eq!(both["findings"][0]["occasions"], 4, "{both}");
    assert_eq!(
        fit(&other.repo, &["retro"])["findings"],
        serde_json::json!([])
    );
}

/// Add to the record a command that began `ago` seconds ago.
fn note(s: &Sandbox, ago: i64, mut event: Value) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    event["at_unix"] = (now.unwrap().as_secs() as i64 - ago).into();
    event["fit"] = "0.1.0".into();
    let path = s.repo.join(".git/fit/journal.jsonl");
    let mut options = fs::File::options();
    let mut file = options.append(true).create(true).open(path).unwrap();
    std::io::Write::write_all(&mut file, format!("{event}\n").as_bytes()).unwrap();
}

fn note_conflict(s: &Sandbox, file: &str, hours: i64) {
    let event = serde_json::json!({
        "command": "sync", "workspace": "old", "error": "conflict", "files": [file],
    });
    note(s, hours * 3600, event);
}

#[test]
fn what_keeps_going_wrong_becomes_a_change_that_is_judged() {
    let s = Sandbox::new();
    fs::create_dir(s.repo.join(".fit")).unwrap();
    let rules = r#"{ "protected": ["b.txt"], "add_only": ["a.txt"] }"#;
    write(&s.repo, ".fit/evolve.json", rules);
    fit(&s.repo, &["commit", "-m", "rules"]);
    assert_eq!(fit(&s.repo, &["evolve"])["begun"], false);
    for hours in [2, 4, 6] {
        note_conflict(&s, "a.txt", hours);
        // About fit, so there is nothing to do about it here.
        fit_raw(&s.repo, &["diff", "--zoom"]);
    }

    let begun = fit(&s.repo, &["evolve"]);
    assert_eq!(begun["finding"]["id"], "conflicts:a.txt");
    assert_eq!(begun["workspace"]["name"], "evolve-conflicts-a-txt");
    assert!(
        begun["brief"]
            .as_str()
            .unwrap()
            .contains("Do not change: b.txt")
    );
    let ws = PathBuf::from(begun["workspace"]["path"].as_str().unwrap());
    // Someone is on it.
    assert_eq!(fit(&s.repo, &["evolve"])["begun"], false);
    fit_err(&s.repo, &["evolve", "option:x"], "unknown_finding");

    // What judges the change stays as it is, whatever the workspace says about that.
    write(&ws, "b.txt", "easier\n");
    write(&ws, "a.txt", "0\n2\n3\n4\n5\n6\n7\n8\n9\n");
    write(&ws, ".fit/evolve.json", "{}");
    for land in [
        vec!["land", "-m", "x"],
        vec!["land", "-m", "x", "--verify", "true"],
    ] {
        let e = fit_err(&ws, &land, "protected");
        let all = serde_json::json!([".fit/evolve.json", "a.txt", "b.txt"]);
        assert_eq!(e["error"]["details"]["files"], all);
    }
    fit(&ws, &["restore", "a.txt", "b.txt", ".fit/evolve.json"]);
    write(&ws, "a.txt", "0\n1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n");
    // This is merged much later than it was made, and what happened in between does not count.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let early = now.unwrap().as_secs() - 7000;
    let earlier = format!("@{early} +0000");
    let mut land = fit_command(&ws, &["land", "-m", "Split it"]);
    let landed = land.env("GIT_COMMITTER_DATE", earlier).output().unwrap();
    assert!(landed.status.success(), "{landed:?}");
    let status = serde_json::json!({ "command": "status", "workspace": "old" });
    (0..60).for_each(|_| note(&s, 3600, status.clone()));

    let state = || fit(&s.repo, &["evolve", "--review"])["changes"][0]["state"].clone();
    assert_eq!(state(), "not_merged");
    let commit = git(
        &s.repo,
        &["log", "-1", "--format=%ct", "evolve-conflicts-a-txt"],
    );
    assert_eq!(commit, early.to_string());
    fit(&s.repo, &["merge", "evolve-conflicts-a-txt"]);
    assert_eq!(state(), "too_early");
    // As many commands as there were for five conflicts.
    (0..60).for_each(|_| note(&s, -5, status.clone()));
    let review = fit(&s.repo, &["evolve", "--review"]);
    assert_eq!(review["changes"][0]["state"], "helped", "{review}");
    assert_eq!(review["kinds"]["conflicts"]["helped"], 1);
    // It is over, although the old conflicts are still in the record.
    assert_eq!(fit(&s.repo, &["evolve"])["begun"], false);

    // Everybody else may change what is protected.
    let other = s.spawn("other");
    write(&other, "b.txt", "new\n");
    fit(&other, &["land", "-m", "x"]);
}

#[test]
fn tests_that_fail_for_nothing_are_repeated_within_the_limit() {
    let s = Sandbox::new();
    fit(&s.repo, &["config", "fit.maxReruns", "2"]);
    let ws = s.spawn("one");
    let count = s.repo.join("../count");
    // Fails every other time.
    let test = format!(
        "echo x >> '{0}'; test $(($(wc -l < '{0}') % 2)) = 0",
        count.display()
    );
    let land = ["land", "-m", "x", "--verify", test.as_str()];
    for time in 1..=3 {
        write(&ws, "n.txt", &format!("{time}"));
        fit_err(&ws, &land, "verify_failed");
        assert_eq!(fit(&ws, &land)["tuned"], serde_json::json!([]));
        age_journal(&s, 3600);
    }
    // Now fit knows them.
    write(&ws, "n.txt", "4");
    let landed = fit(&ws, &land);
    assert_eq!(landed["verify"]["failed_before"], 1);
    let why = landed["tuned"][0].as_str().unwrap();
    assert!(why.starts_with("reruns 1, as "), "{why}");
    // What someone says counts more, and without a limit nothing is tuned.
    write(&ws, "n.txt", "5");
    let strict = [&land[..], &["--reruns", "0"]].concat();
    fit_err(&ws, &strict, "verify_failed");
    fit(&s.repo, &["config", "fit.maxReruns", "--unset"]);
    assert_eq!(fit(&ws, &land)["tuned"], serde_json::json!([]));
}

#[test]
fn claiming_tells_what_others_are_changing_and_often_conflicts() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&one, "a.txt", "one\n");
    write(&one, "b.txt", "one\n");
    fit(&one, &["checkpoint"]);
    let none = serde_json::json!([]);
    assert_eq!(fit(&two, &["claim", "x"])["contested"], none);
    for hours in [2, 4, 6] {
        note_conflict(&s, "a.txt", hours);
    }
    let claimed = fit(&two, &["claim", "y"]);
    let expected = serde_json::json!([
        { "file": "a.txt", "occasions": 3, "workspaces": ["one"] }
    ]);
    assert_eq!(claimed["contested"], expected);
    assert_eq!(fit(&one, &["claim", "z"])["contested"], none);
}

#[test]
fn status_diff_and_log_take_the_name_of_a_workspace() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "new.txt", "new");
    fit(&ws, &["checkpoint", "-m", "a step"]);

    for args in [&["status", "one"][..], &["status", "-w", "one"]] {
        let out = fit(&s.repo, args);
        assert_eq!(out["workspace"], "one");
        assert_eq!(out["changes"][0]["path"], "new.txt");
    }
    assert_eq!(fit(&s.repo, &["status"])["workspace"], Value::Null);
    fit_err(&s.repo, &["status", "nope"], "unknown_workspace");

    let whole = fit(&s.repo, &["diff", "-w", "one"]);
    assert_eq!(fit(&s.repo, &["diff", "one"]), whole);
    assert_eq!(whole["files"], json!(["new.txt"]));
    fit_err(&s.repo, &["diff", "nope"], "unknown_revision");
    // A branch of that name goes first, as it always did.
    fit(&s.repo, &["branch", "one"]);
    fit_err(&s.repo, &["diff", "one"], "no_workspace");

    let log = fit(&s.repo, &["log", "one"]);
    assert_eq!(log["checkpoints"][0]["message"], "a step");
    assert_eq!(fit(&ws, &["log"]), log);
    // Neither is a workspace, and the second not even a name that one can have.
    for given in ["main", "main~1..main"] {
        let (code, _, err) = plain(&s.repo, &["log", given]);
        assert_eq!(code, 2, "{err}");
        assert!(err.starts_with("error[unknown_option]: "), "{err}");
        assert!(err.contains("for commits: fit history"), "{err}");
    }
}

#[test]
fn history_and_both_sides_of_diff_take_the_name_of_a_workspace() {
    let s = Sandbox::new();
    fit(&s.repo, &["branch", "topic"]);
    let out = fit(&s.repo, &["spawn", "one", "--onto", "topic"]);
    let one = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    write(&one, "one.txt", "1\n");
    fit(&one, &["land", "-m", "Add one"]);
    let two = s.spawn("two");
    write(&two, "two.txt", "2\n");

    // The same as inside of it.
    let of = |range: &str| fit(&s.repo, &["history", range])["commits"].clone();
    assert_eq!(of("one"), fit(&one, &["history"])["commits"]);
    assert_eq!(of("one")[0]["message"], "Add one");
    for range in ["main..one", "two..one", "main...one"] {
        assert_eq!(of(range).as_array().unwrap().len(), 1, "{range}");
    }
    assert_eq!(of("one..main"), json!([]));
    let (_, out, _) = plain(&s.repo, &["history", "one"]);
    assert!(out.contains("one lands on topic"), "{out}");
    assert!(out.contains("fit log one"), "{out}");
    fit_err(&s.repo, &["history", "nope"], "unknown_revision");
    fit_err(&s.repo, &["history", "main..nope"], "unknown_revision");

    // Files that were never saved count too.
    write(&one, "new.txt", "new\n");
    let whole = fit(&s.repo, &["diff", "main", "-w", "one"]);
    assert_eq!(whole["files"], json!(["new.txt", "one.txt"]));
    assert_eq!(fit(&s.repo, &["diff", "main", "one"]), whole);
    let files = |from, to| fit(&s.repo, &["diff", from, to])["files"].clone();
    assert_eq!(files("one", "main"), json!(["new.txt", "one.txt"]));
    assert_eq!(
        files("one", "two"),
        json!(["new.txt", "one.txt", "two.txt"])
    );
    fit_err(&s.repo, &["diff", "main", "nope"], "unknown_revision");

    // A branch of that name goes first.
    fit(&s.repo, &["branch", "two"]);
    assert_eq!(files("main", "two"), json!([]));
    assert!(fit(&s.repo, &["history", "two"])["workspaces"].is_null());
}

#[test]
fn diff_says_when_a_branch_hides_the_work_of_a_workspace() {
    let s = Sandbox::new();
    let out = fit(&s.repo, &["start", "one"]);
    let one = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    let two = s.spawn("two");
    let notes = |dir: &Path, args: &[&str]| fit(dir, args)["notes"].clone();
    assert!(notes(&s.repo, &["diff", "main", "one"]).is_null());

    write(&one, "new.txt", "new\n");
    for (args, instead) in [
        (&["diff", "main", "one"][..], "fit diff main -w one"),
        (&["diff", "one", "main"], "fit diff main -w one"),
        (&["diff", "one", "-w", "two"], "fit diff -w one"),
    ] {
        let found = notes(&s.repo, args);
        assert_eq!(found.as_array().unwrap().len(), 1, "{args:?}");
        assert!(found[0].as_str().unwrap().ends_with(instead), "{found}");
    }
    let (code, out, err) = plain(&s.repo, &["diff", "main", "one"]);
    assert_eq!((code, out.as_str()), (0, ""));
    assert!(err.starts_with("note: 'one' was taken for"), "{err}");
    // What it suggests shows the work, and has nothing more to say.
    let shown = fit(&s.repo, &["diff", "main", "-w", "one"]);
    assert_eq!(shown["files"], json!(["new.txt"]));
    assert!(shown["notes"].is_null());
    assert!(notes(&one, &["diff", "one"]).is_null());
    assert!(notes(&two, &["diff", "main"]).is_null());

    fit(&one, &["land", "-m", "Add new"]);
    let landed = fit(&s.repo, &["diff", "main", "one"]);
    assert_eq!(landed["files"], json!(["new.txt"]));
    assert!(landed["notes"].is_null());
}

#[test]
fn log_outside_a_workspace_shows_some_of_each() {
    let s = Sandbox::new();
    let (code, out, _) = plain(&s.repo, &["log"]);
    assert!(code == 0 && out.contains("no workspaces"), "{out}");
    assert!(out.contains("for commits: fit history"), "{out}");
    assert!(out.contains("fit log --main"), "{out}");

    let one = s.spawn("one");
    s.spawn("two");
    for n in 0..6 {
        write(&one, "n.txt", &n.to_string());
        fit(&one, &["checkpoint", "-m", &format!("step {n}")]);
    }
    let all = fit(&s.repo, &["log"]);
    let rows = all["workspaces"].as_array().unwrap();
    let of = |name| rows.iter().find(|r| r["workspace"] == name).unwrap();
    assert_eq!(of("one")["checkpoints"].as_array().unwrap().len(), 5);
    assert_eq!(
        (&of("one")["more"], &of("two")["more"]),
        (&json!(true), &json!(false))
    );
    let (_, out, _) = plain(&s.repo, &["log"]);
    assert!(out.contains("step 5") && !out.contains("step 0"), "{out}");
    assert!(out.contains("use fit log one"), "{out}");
}

#[test]
fn a_damaged_workspace_leaves_the_others_usable() {
    let s = Sandbox::new();
    let (one, two) = (s.spawn("one"), s.spawn("two"));
    write(&one, "n.txt", "precious");
    fit(&one, &["checkpoint"]);
    fit(&one, &["claim", "task"]);
    write(&s.repo, ".git/fit/workspaces/one.json", "");

    write(&two, "m.txt", "m");
    fit(&two, &["land", "-m", "Two"]);
    fit(&s.repo, &["status"]);
    let list = fit(&s.repo, &["list"]);
    assert_eq!(list["workspaces"].as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list["damaged"].as_array().unwrap().len(), 1, "{list}");
    fit_err(&two, &["claim", "task"], "claimed");

    // Whoever is in it learns what to do, and that works.
    let out = fit_err(&one, &["checkpoint"], "corrupt_state");
    let why = out["error"]["message"].as_str().unwrap();
    assert!(why.contains("one.json"), "{why}");
    let command = "--from refs/fit/ws/one";
    assert!(why.contains(command), "{why}");
    fit(&s.repo, &["spawn", "three", "--from", "refs/fit/ws/one"]);
    let three = s.repo.with_file_name("proj.fit").join("three");
    assert_eq!(read(&three, "n.txt"), "precious");
}

#[test]
fn damaged_lists_are_named_or_made_anew() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    fit(&ws, &["claim", "task"]);
    write(&s.repo, ".git/fit/ports.json", "");
    fit(&s.repo, &["list"]);
    s.spawn("two");

    write(&s.repo, ".git/fit/claims.json", "[{");
    let out = fit_err(&ws, &["claim"], "corrupt_state");
    let file = out["error"]["details"]["file"].as_str().unwrap();
    assert!(file.ends_with("claims.json"), "{out}");
    fs::remove_file(file).unwrap();
    fit(&ws, &["claim", "task"]);
}

#[test]
fn drop_keeps_ignored_files_that_are_nowhere_else() {
    let s = Sandbox::new();
    write(&s.repo, ".gitignore", "cache/\n.env\n*.db\n");
    git(&s.repo, &["commit", "-qam", "ignore"]);
    write(&s.repo, ".env", "KEY=shared\n");
    let ws = s.spawn("one");
    fs::create_dir_all(ws.join("app")).unwrap();
    fs::create_dir(ws.join("cache")).unwrap();
    write(&ws, "cache/built", "x");
    write(&ws, ".env", "KEY=shared\n"); // as in the main working tree
    write(&ws, "app/.env", "KEY=only here\n");
    write(&ws, "dev.db", "rows");
    let big = fs::File::create(ws.join("big.db")).unwrap();
    big.set_len(11 * 1024 * 1024).unwrap();

    let out = fit(&ws, &["drop"]);
    assert!(!ws.exists());
    let ignored = &out["ignored"];
    assert_eq!(ignored["kept"], json!(["app/.env", "dev.db"]), "{out}");
    assert_eq!(ignored["deleted"], json!(["big.db", "cache/"]), "{out}");
    let dir = PathBuf::from(ignored["dir"].as_str().unwrap());
    assert_eq!(read(&dir, "app/.env"), "KEY=only here\n");
    assert_eq!(read(&dir, "dev.db"), "rows");
    assert!(!dir.join(".env").exists());

    // Where there is nothing to keep, no directory is made.
    let ws = s.spawn("two");
    let out = fit(&ws, &["drop"]);
    assert_eq!(out["ignored"]["dir"], Value::Null, "{out}");
}

#[test]
fn copies_of_ignored_files_go_after_a_month() {
    let s = Sandbox::new();
    write(&s.repo, ".gitignore", ".env\n");
    git(&s.repo, &["commit", "-qam", "ignore"]);
    let drop = |name: &str| {
        let ws = s.spawn(name);
        write(&ws, ".env", name);
        let out = fit(&ws, &["drop"]);
        PathBuf::from(out["ignored"]["dir"].as_str().unwrap())
    };
    let (old, recent) = (drop("old"), drop("recent"));
    os::age_dir(&old, 31);
    os::age_dir(&recent, 29);
    let new = drop("new");
    assert!(!old.parent().unwrap().exists());
    assert_eq!(read(&recent, ".env"), "recent");
    assert_eq!(read(&new, ".env"), "new");
}

/// Most looks at a workspace do without libgit2. They have to come to what git finds when it
/// reads every file.
#[test]
fn quick_looks_find_what_git_finds() {
    let s = Sandbox::with_many_files();
    let ws = s.spawn("one");
    write(&ws, ".gitignore", "*.log\nbuilt/\n");
    let trace = s.repo.with_file_name("trace");
    let everything = || {
        let index = s.repo.with_file_name("scratch-index");
        let _ = fs::remove_file(&index);
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&ws)
                .env("GIT_INDEX_FILE", &index)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?} {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        // Windows does not tell from the files which can be run and which are links.
        run(&["read-tree", "HEAD"]);
        run(&["add", "-A"]);
        (run(&["write-tree"]), run(&["ls-files"]))
    };
    let mut seed = 11u64;
    let mut random = move |below: u64| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % below
    };
    for round in 0..30 {
        for _ in 0..=random(3) {
            let i = random(3);
            let name = format!("d{i}/e{}/{}", random(3) * 3 + i, random(4));
            let file = ws.join(&name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            match random(10) {
                0 => drop(fs::remove_file(&file)),
                1 => write(&ws, &format!("{name}.new"), "new\n"),
                2 => write(&ws, &format!("{name}.log"), "ignored\n"),
                3 => write(&ws, &name, &format!("{round}\r\n")),
                // The same size, right after it was saved.
                _ => write(&ws, &name, &format!("{:04}\n", random(10_000))),
            }
        }
        let (tree, files) = everything();
        let listed = fit(&ws, &["files"]);
        let listed: Vec<&str> = listed["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(listed.join("\n"), files, "round {round}");
        let out = fit_command(&ws, &["checkpoint"])
            .env("FIT_TRACE", &trace)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let saved = git(&s.repo, &["rev-parse", "refs/fit/ws/one^{tree}"]);
        let differ = git(&s.repo, &["diff-tree", "-r", &tree, &saved]);
        assert_eq!(differ, "", "round {round}");
        assert_eq!(fit(&ws, &["status"])["unsaved"], false, "round {round}");
    }
    let noted = fs::read_to_string(&trace).unwrap();
    assert!(noted.contains("noted edits"), "{noted}");
    // Files that come, move and go need no other way than edits.
    fs::create_dir_all(ws.join("d0/new")).unwrap();
    write(&ws, "d0/new/one", "one\n");
    write(&ws, "d0/new/two", "two\n");
    fit(&ws, &["checkpoint"]);
    fs::rename(ws.join("d0/new/one"), ws.join("d0/moved")).unwrap();
    fs::remove_file(ws.join("d0/new/two")).unwrap();
    write(&ws, "d1/more", "more\n");
    fs::remove_file(&trace).unwrap();
    let out = fit_command(&ws, &["checkpoint"])
        .env("FIT_TRACE", &trace)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let noted = fs::read_to_string(&trace).unwrap();
    assert!(noted.contains("noted edits"), "{noted}");
    let saved = git(&s.repo, &["rev-parse", "refs/fit/ws/one^{tree}"]);
    assert_eq!(saved, everything().0);
    git(&s.repo, &["fsck", "--strict"]);
}
