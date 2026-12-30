//! A branch that loses commits after workspaces were based on them. Only what a workspace did
//! itself may land then: what was dropped must not come back with it, nor may its own work go.

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

struct Sandbox {
    tmp: TempDir,
    repo: PathBuf,
}

/// Without the settings of whoever runs the tests.
fn command(program: &str, dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", dir.join("no-such-file"));
    for role in ["AUTHOR", "COMMITTER"] {
        cmd.env(format!("GIT_{role}_NAME"), "Tester")
            .env(format!("GIT_{role}_EMAIL"), "tester@example.com");
    }
    cmd
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = command("git", dir, args).output().unwrap();
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {why}");
    String::from_utf8(out.stdout).unwrap().trim_end().into()
}

fn fit_command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = command(env!("CARGO_BIN_EXE_fit"), dir, args);
    cmd.arg("--json");
    cmd
}

fn fit(dir: &Path, args: &[&str]) -> Value {
    let out = fit_command(dir, args).output().unwrap();
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["ok"], true, "fit {args:?}: {json}");
    json
}

fn fit_err(dir: &Path, args: &[&str], code: &str) -> Value {
    let out = fit_command(dir, args).output().unwrap();
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["error"]["code"], code, "fit {args:?}: {json}");
    json["error"].clone()
}

/// What people see.
fn fit_text(dir: &Path, args: &[&str]) -> String {
    let out = command(env!("CARGO_BIN_EXE_fit"), dir, args)
        .output()
        .unwrap();
    assert!(out.status.success(), "fit {args:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn read(dir: &Path, file: &str) -> String {
    fs::read_to_string(dir.join(file)).unwrap()
}

fn write(dir: &Path, file: &str, text: &str) {
    fs::write(dir.join(file), text).unwrap();
}

/// Ten lines, with other text at some of them.
fn lines(other: &[(usize, &str)]) -> String {
    let line = |n: usize| {
        let found = other.iter().find(|(at, _)| *at == n);
        found.map_or(format!("{n}\n"), |(_, text)| format!("{text}\n"))
    };
    (1..=10).map(line).collect()
}

impl Sandbox {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("proj");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        // Git for Windows converts line endings unless it is told not to.
        git(&repo, &["config", "core.autocrlf", "false"]);
        write(&repo, "f", &lines(&[]));
        write(&repo, "g", &lines(&[]));
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        Self { tmp, repo }
    }

    /// With a commit on main that changes f and adds a file, and is about to go.
    fn with_bad() -> Self {
        let s = Self::new();
        s.commit_bad();
        s
    }

    fn commit_bad(&self) -> String {
        write(&self.repo, "f", &lines(&[(2, "BAD")]));
        write(&self.repo, "dropped.txt", "x\n");
        self.commit("Bad")
    }

    fn commit(&self, message: &str) -> String {
        let done = fit(&self.repo, &["commit", "-m", message]);
        done["commit"].as_str().unwrap().into()
    }

    fn spawn(&self, name: &str) -> PathBuf {
        let out = fit(&self.repo, &["spawn", name]);
        PathBuf::from(out["workspace"]["path"].as_str().unwrap())
    }

    fn reset(&self, to: &str) {
        fit(&self.repo, &["reset", to]);
    }

    fn files(&self) -> Vec<String> {
        let all = git(&self.repo, &["ls-tree", "--name-only", "main"]);
        all.lines().map(String::from).collect()
    }
}

/// The subjects of the commits that the target lost, and whether they were kept.
fn lost(answer: &Value) -> Vec<(String, bool)> {
    let commits = answer["rewritten"]["commits"].as_array();
    let commits = commits.unwrap_or_else(|| panic!("not rewritten: {answer}"));
    assert_eq!(answer["rewritten"]["count"], commits.len());
    commits
        .iter()
        .map(|c| {
            let subject = c["subject"].as_str().unwrap().to_string();
            (subject, c["kept"].as_bool().unwrap())
        })
        .collect()
}

fn some(all: &[(&str, bool)]) -> Vec<(String, bool)> {
    all.iter().map(|(s, kept)| (s.to_string(), *kept)).collect()
}

// --- work of others that was dropped

#[test]
fn dropped_commits_stay_away_however_a_workspace_lands() {
    let ways: [&[&[&str]]; 5] = [
        &[&["sync"], &["land", "-m", "mine"]],
        &[&["land", "-m", "mine"]],
        &[&["land", "-m", "mine", "--verify", "git --version"]],
        &[&["land", "-m", "mine", "--path", "g"]],
        &[&[
            "land",
            "-m",
            "mine",
            "--path",
            "g",
            "--verify",
            "git --version",
        ]],
    ];
    for way in ways {
        let s = Sandbox::with_bad();
        let ws = s.spawn("w");
        write(&ws, "g", &lines(&[(9, "mine")]));
        s.reset("main~1");
        let diff = fit(&ws, &["diff"]);
        assert_eq!(diff["files"], json!(["g"]));

        for (i, args) in way.iter().enumerate() {
            let out = fit(&ws, args);
            if i == 0 {
                assert_eq!(lost(&out), some(&[("Bad", false)]), "{way:?}");
            } else {
                assert_eq!(out["rewritten"], Value::Null, "{way:?}");
            }
        }
        assert_eq!(s.files(), ["f", "g"], "{way:?}");
        assert_eq!(read(&s.repo, "f"), lines(&[]), "{way:?}");
        assert_eq!(read(&s.repo, "g"), lines(&[(9, "mine")]), "{way:?}");
        // The workspace has the files of the target, too.
        assert!(!ws.join("dropped.txt").exists(), "{way:?}");
        assert_eq!(read(&ws, "f"), lines(&[]), "{way:?}");
        assert_eq!(fit(&ws, &["diff"])["files"], json!([]), "{way:?}");
    }
}

#[test]
fn sync_says_what_the_target_lost() {
    let s = Sandbox::with_bad();
    let ws = s.spawn("w");
    write(&ws, "g", "mine\n");
    s.reset("main~1");
    let text = fit_text(&ws, &["sync"]);
    assert!(text.contains("rewritten"), "{text}");
    assert!(text.contains("Bad (left out)"), "{text}");
    // Later there is nothing to say.
    assert!(!fit_text(&ws, &["sync"]).contains("rewritten"));
}

#[test]
fn nothing_to_land_is_still_nothing_after_a_rewrite() {
    let s = Sandbox::with_bad();
    let ws = s.spawn("w");
    s.reset("main~1");
    for verify in [&[][..], &["--verify", "git --version"]] {
        let args = [&["land", "-m", "mine"], verify].concat();
        let out = fit(&ws, &args);
        assert_eq!(out["landed"], false);
        assert_eq!(lost(&out), some(&[("Bad", false)]));
    }
    assert_eq!(s.files(), ["f", "g"]);
}

#[test]
fn landings_in_one_batch_leave_out_what_was_dropped() {
    let s = Sandbox::with_bad();
    let all: Vec<PathBuf> = ["one", "two", "three"].map(|n| s.spawn(n)).into();
    for (i, ws) in all.iter().enumerate() {
        write(ws, &format!("new{i}"), "mine\n");
    }
    s.reset("main~1");
    let args = ["land", "-m", "mine", "--verify", "git --version"];
    let running: Vec<_> = all
        .iter()
        .map(|ws| {
            let mut cmd = fit_command(ws, &args);
            cmd.stdout(std::process::Stdio::piped()).spawn().unwrap()
        })
        .collect();
    for run in running {
        let out = run.wait_with_output().unwrap();
        let out: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(out["landed"], true, "{out}");
        assert_eq!(lost(&out), some(&[("Bad", false)]));
    }
    assert_eq!(s.files(), ["f", "g", "new0", "new1", "new2"]);
    assert_eq!(read(&s.repo, "f"), lines(&[]));
}

#[test]
fn files_the_workspace_left_alone_are_not_in_conflict() {
    let s = Sandbox::with_bad();
    let ws = s.spawn("w");
    write(&ws, "g", "mine\n");
    s.reset("main~1");
    write(&s.repo, "f", &lines(&[(2, "GOOD")]));
    s.commit("Good");
    assert_eq!(fit(&ws, &["conflicts"])["files"], json!([]));
    assert_eq!(fit(&ws, &["overlaps"])["target_conflicts"], json!([]));
    fit(&ws, &["land", "-m", "mine"]);
    assert_eq!(read(&s.repo, "f"), lines(&[(2, "GOOD")]));
    assert_eq!(s.files(), ["f", "g"]);
}

#[test]
fn a_conflict_with_a_rewritten_target_can_be_resolved() {
    for sync_first in [true, false] {
        let s = Sandbox::with_bad();
        let ws = s.spawn("w");
        write(&ws, "f", &lines(&[(2, "MINE")]));
        s.reset("main~1");
        write(&s.repo, "f", &lines(&[(2, "GOOD")]));
        let good = s.commit("Good");

        let first: &[&str] = match sync_first {
            true => &["sync"],
            false => &["land", "-m", "mine"],
        };
        let e = fit_err(&ws, first, "conflict");
        assert_eq!(e["details"]["files"], json!(["f"]));
        assert_eq!(lost(&e["details"]), some(&[("Bad", false)]));
        assert!(e["message"].as_str().unwrap().contains("rewritten"), "{e}");
        let overlaps = fit(&ws, &["overlaps"]);
        assert_eq!(overlaps["target_conflicts"][0]["files"], json!(["f"]));

        let shown = fit(&ws, &["conflicts"]);
        let at = shown["target_commit"].as_str().unwrap();
        assert_eq!(at, good);
        assert_eq!(shown["files"].as_array().unwrap().len(), 1);
        assert_eq!(shown["files"][0]["base"], lines(&[(2, "BAD")]));
        assert_eq!(shown["files"][0]["target"], lines(&[(2, "GOOD")]));
        assert_eq!(shown["files"][0]["workspace"], lines(&[(2, "MINE")]));
        let marked = shown["files"][0]["merged"].as_str().unwrap();
        assert!(marked.contains("<<<<<<< target\n"), "{marked}");
        assert!(marked.contains(">>>>>>> workspace\n"), "{marked}");

        // Someone else lands before it is resolved.
        write(&s.repo, "g", &lines(&[(1, "later")]));
        s.commit("Later");
        write(&ws, "f", &lines(&[(2, "BOTH")]));
        let done = fit(&ws, &["resolve", "--at", at, "f"]);
        assert_eq!(done["behind"], 1);
        assert_eq!(lost(&done), some(&[("Bad", false)]));
        assert!(!ws.join("dropped.txt").exists());
        fit(&ws, &["land", "-m", "mine"]);
        assert_eq!(s.files(), ["f", "g"]);
        assert_eq!(read(&s.repo, "f"), lines(&[(2, "BOTH")]));
        assert_eq!(read(&s.repo, "g"), lines(&[(1, "later")]));
    }
}

#[test]
fn resolving_still_needs_a_commit_that_fits() {
    let s = Sandbox::with_bad();
    let old = git(&s.repo, &["rev-parse", "main~1"]);
    write(&s.repo, "g", &lines(&[(9, "kept")]));
    s.commit("Kept");
    let bad = s.commit_other("Bad again");
    let ws = s.spawn("w");
    s.reset("main~1");
    s.commit_other("Better");
    // Before what the workspace and the target share, and what is gone.
    for at in [&old, &bad] {
        fit_err(&ws, &["resolve", "--at", at, "f"], "wrong_target_commit");
    }
}

impl Sandbox {
    fn commit_other(&self, message: &str) -> String {
        write(&self.repo, "other", &format!("{message}\n"));
        self.commit(message)
    }
}

#[test]
fn overlaps_are_about_the_edits_of_workspaces() {
    let s = Sandbox::with_bad();
    let old = s.spawn("old");
    write(&old, "f", &lines(&[(2, "BAD"), (9, "old")]));
    s.reset("main~1");
    let new = s.spawn("new");
    // Where the dropped commit was, and the old workspace changed nothing.
    write(&new, "f", &lines(&[(2, "new")]));
    let found = fit(&s.repo, &["overlaps"]);
    assert_eq!(found["target_conflicts"], json!([]));
    assert_eq!(found["overlaps"][0]["shared_files"], json!(["f"]));
    assert_eq!(found["overlaps"][0]["conflicts"], json!([]), "{found}");
    // It still finds what does conflict.
    write(&new, "f", &lines(&[(9, "new")]));
    let found = fit(&s.repo, &["overlaps"]);
    assert_eq!(found["overlaps"][0]["conflicts"], json!(["f"]), "{found}");
}

#[test]
fn a_force_push_by_others_drops_commits_here_too() {
    let s = Sandbox::with_bad();
    let remote = s.tmp.path().join("remote.git");
    let place = remote.to_str().unwrap();
    git(&s.repo, &["init", "-q", "--bare", "-b", "main", place]);
    git(&s.repo, &["remote", "add", "origin", place]);
    fit(&s.repo, &["push", "main"]);
    let ws = s.spawn("w");
    write(&ws, "g", "mine\n");

    let other = s.tmp.path().join("other");
    git(&s.repo, &["clone", "-q", place, other.to_str().unwrap()]);
    git(&other, &["reset", "-q", "--hard", "HEAD~1"]);
    write(&other, "theirs", "x\n");
    git(&other, &["add", "."]);
    git(&other, &["commit", "-q", "-m", "Theirs"]);
    git(&other, &["push", "-q", "--force", "origin", "main"]);

    fit(&s.repo, &["fetch"]);
    s.reset("origin/main");
    let out = fit(&ws, &["land", "-m", "mine"]);
    assert_eq!(lost(&out), some(&[("Bad", false)]));
    assert_eq!(s.files(), ["f", "g", "theirs"]);
    assert_eq!(read(&s.repo, "f"), lines(&[]));
}

#[test]
fn a_workspace_can_go_on_with_another_branch() {
    let s = Sandbox::with_bad();
    fit(&s.repo, &["branch", "stable", "--from", "main~1"]);
    let ws = s.spawn("w");
    write(&ws, "g", "mine\n");
    let gone = fit(&ws, &["drop"]);
    let from = gone["head"].as_str().unwrap();
    fit(&s.repo, &["spawn", "w", "--onto", "stable", "--from", from]);
    let out = fit(&ws, &["land", "-m", "mine"]);
    assert_eq!(lost(&out), some(&[("Bad", false)]));
    let files = git(&s.repo, &["ls-tree", "--name-only", "stable"]);
    assert_eq!(files, "f\ng");
}

// --- work of the workspace itself that was dropped

#[test]
fn a_workspace_can_amend_what_it_landed() {
    let verify = ["land", "-m", "Better", "--verify", "git --version"];
    let ways: [&[&[&str]]; 4] = [
        &[&["sync"], &["land", "-m", "Better"]],
        &[&["land", "-m", "Better"]],
        &[&verify],
        &[&["sync"], &verify],
    ];
    for way in ways {
        let s = Sandbox::new();
        let ws = s.spawn("w");
        write(&ws, "f", &lines(&[(2, "mine")]));
        write(&ws, "new", "x\n");
        fit(&ws, &["land", "-m", "First"]);
        s.reset("main~1");
        write(&ws, "g", "more\n");
        assert_eq!(fit(&ws, &["diff"])["files"], json!(["f", "g", "new"]));
        for (i, args) in way.iter().enumerate() {
            let out = fit(&ws, args);
            if i == 0 {
                assert_eq!(lost(&out), some(&[("First", true)]), "{way:?}");
            }
        }
        assert_eq!(s.files(), ["f", "g", "new"], "{way:?}");
        assert_eq!(read(&s.repo, "f"), lines(&[(2, "mine")]), "{way:?}");
        assert_eq!(git(&s.repo, &["rev-list", "--count", "main"]), "2");
        assert_eq!(git(&s.repo, &["log", "-1", "--format=%s"]), "Better");
    }
}

#[test]
fn own_work_that_was_dropped_counts_as_not_landed() {
    let s = Sandbox::new();
    let ws = s.spawn("w");
    write(&ws, "new", "x\n");
    fit(&ws, &["land", "-m", "First"]);
    s.reset("main~1");
    let list = fit(&s.repo, &["list"]);
    assert_eq!(list["workspaces"][0]["changed_files"], json!(["new"]));
    let status = fit(&ws, &["status"]);
    assert_eq!(status["changes"][0]["path"], "new", "{status}");
    let out = fit(&s.repo, &["drop", "--landed", "--idle", "0"]);
    assert_eq!(out["workspaces"], json!([]), "{out}");
    // Also without a new edit.
    let text = fit_text(&ws, &["sync"]);
    assert!(text.contains("First (landed from here, so kept)"), "{text}");
    fit(&ws, &["land", "-m", "Again"]);
    assert_eq!(s.files(), ["f", "g", "new"]);
    let out = fit(&s.repo, &["drop", "--landed", "--idle", "0"]);
    assert_eq!(out["workspaces"][0]["dropped"], "w", "{out}");
}

#[test]
fn the_same_work_need_not_land_twice() {
    let s = Sandbox::new();
    let ws = s.spawn("w");
    write(&ws, "new", "x\n");
    fit(&ws, &["land", "-m", "First"]);
    // As after a rebase, or a squash merge.
    git(&s.repo, &["commit", "-q", "--amend", "-m", "Reworded"]);
    let list = fit(&s.repo, &["drop", "--landed", "--idle", "0"]);
    assert_eq!(list["workspaces"][0]["dropped"], "w", "{list}");
}

#[test]
fn only_a_part_of_dropped_own_work_can_land() {
    let s = Sandbox::new();
    let ws = s.spawn("w");
    write(&ws, "one", "1\n");
    write(&ws, "two", "2\n");
    fit(&ws, &["land", "-m", "Both"]);
    s.reset("main~1");
    let out = fit(&ws, &["land", "-m", "One", "--path", "one"]);
    assert_eq!(s.files(), ["f", "g", "one"]);
    assert_eq!(out["unlanded_files"], json!(["two"]));
    fit(&ws, &["land", "-m", "Two"]);
    assert_eq!(s.files(), ["f", "g", "one", "two"]);
}

#[test]
fn own_and_other_dropped_work_are_told_apart() {
    // The work of others comes before, or after, or both.
    for (before, after) in [(true, false), (false, true), (true, true)] {
        let s = Sandbox::new();
        let start = git(&s.repo, &["rev-parse", "main"]);
        if before {
            s.commit_bad();
        }
        let ws = s.spawn("w");
        write(&ws, "new", "x\n");
        fit(&ws, &["land", "-m", "Mine"]);
        if after {
            s.commit_other("Other");
        }
        fit(&ws, &["sync"]);
        write(&ws, "g", "more\n");
        s.reset(&start);

        let out = fit(&ws, &["land", "-m", "Again"]);
        let mut all = vec![("Mine", true)];
        if after {
            all.insert(0, ("Other", false));
        }
        if before {
            all.push(("Bad", false));
        }
        assert_eq!(lost(&out), some(&all));
        assert_eq!(s.files(), ["f", "g", "new"]);
        assert_eq!(read(&s.repo, "f"), lines(&[]));
        assert_eq!(read(&s.repo, "g"), "more\n");
    }
}

#[test]
fn dropped_work_that_cannot_be_told_apart_is_a_conflict() {
    // Others changed the lines that the workspace had landed, and all of it went.
    let s = Sandbox::new();
    let ws = s.spawn("w");
    write(&ws, "f", &lines(&[(2, "mine")]));
    write(&ws, "new", "x\n");
    fit(&ws, &["land", "-m", "Mine"]);
    write(&s.repo, "f", &lines(&[(2, "mine and theirs")]));
    s.commit("Other");
    fit(&ws, &["sync"]);
    s.reset("main~2");

    let e = fit_err(&ws, &["sync"], "conflict");
    assert_eq!(e["details"]["files"], json!(["f"]));
    let shown = fit(&ws, &["conflicts"]);
    let at = shown["target_commit"].as_str().unwrap();
    assert_eq!(shown["files"][0]["target"], lines(&[]));
    write(&ws, "f", &lines(&[(2, "mine")]));
    fit(&ws, &["resolve", "--at", at, "f"]);
    fit(&ws, &["land", "-m", "Again"]);
    assert_eq!(s.files(), ["f", "g", "new"]);
    assert_eq!(read(&s.repo, "f"), lines(&[(2, "mine")]));
}

#[test]
fn a_restored_workspace_knows_what_it_landed() {
    let s = Sandbox::new();
    let ws = s.spawn("w");
    write(&ws, "new", "x\n");
    fit(&ws, &["land", "-m", "First"]);
    let gone = fit(&ws, &["drop"]);
    let from = gone["head"].as_str().unwrap();
    fit(&s.repo, &["spawn", "w", "--onto", "main", "--from", from]);
    s.reset("main~1");
    let out = fit(&ws, &["land", "-m", "Again"]);
    assert_eq!(lost(&out), some(&[("First", true)]));
    assert_eq!(s.files(), ["f", "g", "new"]);
}

// --- histories that only look rewritten, or are stranger

#[test]
fn a_base_that_comes_back_by_another_way_is_not_undone() {
    let s = Sandbox::with_bad();
    let bad = git(&s.repo, &["rev-parse", "main"]);
    let ws = s.spawn("w");
    write(&ws, "g", "mine\n");
    s.reset("main~1");
    s.commit_other("Other");
    // Picked, so with another id. Then merged as it was.
    git(&s.repo, &["cherry-pick", &bad]);
    let out = fit(&ws, &["sync"]);
    assert_eq!(lost(&out), some(&[("Bad", false)]));
    assert_eq!(read(&ws, "f"), lines(&[(2, "BAD")]));
    assert_eq!(fit(&ws, &["diff"])["files"], json!(["g"]));
    fit(&ws, &["undo"]);

    git(&s.repo, &["merge", "-q", "-m", "Merge", &bad]);
    let out = fit(&ws, &["land", "-m", "mine"]);
    assert_eq!(out["rewritten"], Value::Null, "{out}");
    assert_eq!(s.files(), ["dropped.txt", "f", "g", "other"]);
    assert_eq!(read(&s.repo, "g"), "mine\n");
}

#[test]
fn histories_that_cross_have_only_one_base_here() {
    // Two branches that merged each other, so that they parted at two places.
    let s = Sandbox::new();
    git(&s.repo, &["branch", "side"]);
    write(&s.repo, "f", &lines(&[(2, "main")]));
    s.commit("On main");
    git(&s.repo, &["checkout", "-q", "side"]);
    write(&s.repo, "g", &lines(&[(2, "side")]));
    s.commit("On side");
    let side = git(&s.repo, &["rev-parse", "side"]);
    git(&s.repo, &["merge", "-q", "-m", "Main to side", "main"]);
    git(&s.repo, &["checkout", "-q", "main"]);
    git(&s.repo, &["merge", "-q", "-m", "Side to main", &side]);
    s.commit_bad_too();
    let ws = s.spawn("w");
    write(&ws, "new", "mine\n");
    s.reset("side");
    let bases = git(&s.repo, &["merge-base", "--all", "side", "main@{1}"]);
    assert_eq!(bases.lines().count(), 2);

    let at = git(&s.repo, &["rev-parse", "main"]);
    let shown = fit(&ws, &["conflicts"]);
    assert_eq!(shown["target_commit"], at);
    let out = fit(&ws, &["land", "-m", "mine"]);
    let all = [("Bad too", false), ("Side to main", false)];
    assert_eq!(lost(&out), some(&all));
    assert_eq!(s.files(), ["f", "g", "new"]);
    assert_eq!(read(&s.repo, "f"), lines(&[(2, "main")]));
    assert_eq!(read(&s.repo, "g"), lines(&[(2, "side")]));
}

impl Sandbox {
    fn commit_bad_too(&self) {
        write(&self.repo, "f", &lines(&[(2, "main"), (9, "BAD")]));
        self.commit("Bad too");
    }
}

#[test]
fn a_base_that_is_gone_is_an_error_that_changes_nothing() {
    let s = Sandbox::with_bad();
    let bad = git(&s.repo, &["rev-parse", "main"]);
    let ws = s.spawn("w");
    write(&ws, "g", "mine\n");
    fit(&ws, &["checkpoint"]);
    s.reset("main~1");
    fs::remove_file(s.repo.join(".git/objects").join(&bad[..2]).join(&bad[2..])).unwrap();
    let ways: [&[&str]; 4] = [
        &["sync"],
        &["land", "-m", "mine"],
        &["land", "-m", "mine", "--verify", "git --version"],
        &["conflicts"],
    ];
    for way in ways {
        let e = fit_err(&ws, way, "base_missing");
        assert!(e["message"].as_str().unwrap().contains(&bad[..10]), "{e}");
    }
    assert_eq!(read(&ws, "g"), "mine\n");
    assert_eq!(s.files(), ["f", "g"]);
    // The others can be used as before.
    let list = fit(&s.repo, &["list"]);
    assert_eq!(list["workspaces"][0]["changed_files"], Value::Null);
    assert_eq!(fit(&s.repo, &["overlaps"])["skipped"], json!(["w"]));
    // The way out that the message names.
    let new = s.spawn("new");
    fit(&new, &["restore", "g", "--from", "refs/fit/ws/w"]);
    fit(&new, &["land", "-m", "mine"]);
    assert_eq!(read(&s.repo, "g"), "mine\n");
}
