//! What fit does so that nobody has to use git next to it.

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

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fit"));
    cmd.current_dir(dir).args(args);
    // `init` is not in a repository that could say who is committing.
    for role in ["AUTHOR", "COMMITTER"] {
        cmd.env(format!("GIT_{role}_NAME"), "Tester")
            .env(format!("GIT_{role}_EMAIL"), "tester@example.com");
    }
    cmd
}

fn raw(dir: &Path, args: &[&str]) -> (i32, Value) {
    let mut all = vec!["--json"];
    all.extend(args);
    let out = command(dir, &all).output().unwrap();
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

fn fit_err(dir: &Path, args: &[&str], code: &str) -> Value {
    let (status, json) = raw(dir, args);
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

fn commit(dir: &Path, file: &str, text: &str) -> String {
    write(dir, file, text);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", &format!("Change {file}")]);
    git(dir, &["rev-parse", "HEAD"])
}

fn hook(repo: &Path, name: &str, script: &str) {
    let file = repo.join(".git/hooks").join(name);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, format!("#!/bin/sh\n{script}\n")).unwrap();
    os::make_runnable(&file);
}

impl Sandbox {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("proj");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        for (key, value) in [
            ("user.name", "Tester"),
            ("user.email", "tester@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            git(&repo, &["config", key, value]);
        }
        write(&repo, ".gitignore", "cache/\n");
        write(&repo, "b.txt", "b\n");
        commit(&repo, "a.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\n");
        Self { _tmp: tmp, repo }
    }

    fn spawn(&self, name: &str) -> PathBuf {
        let out = fit(&self.repo, &["spawn", name]);
        PathBuf::from(out["workspace"]["path"].as_str().unwrap())
    }

    /// A bare repository that is the remote `origin`.
    fn hub(&self) -> PathBuf {
        let hub = self.repo.with_file_name("hub.git");
        let shown = hub.to_str().unwrap();
        git(&self.repo, &["init", "-q", "--bare", "-b", "main", shown]);
        fit(&self.repo, &["remote", "add", "origin", shown]);
        fit(&self.repo, &["push"]);
        hub
    }
}

#[test]
fn a_repository_can_be_started_and_cloned() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    fs::create_dir(dir.join("new")).unwrap();
    write(&dir.join("new"), ".gitignore", "secret\n");
    write(&dir.join("new"), "secret", "s");
    write(&dir.join("new"), "f.txt", "f");
    write(&dir.join("new"), ".env", "KEY=1");
    let json = fit_err(dir, &["init", "new"], "likely_secrets");
    assert_eq!(json["error"]["details"]["files"], json!([".env"]));
    write(&dir.join("new"), ".gitignore", "secret\n.env\n");
    let out = fit(dir, &["init", "new"]);
    assert_eq!((&out["branch"], &out["files"]), (&"main".into(), &2.into()));
    assert_eq!(fit(dir, &["init", "new"])["created"], false);
    fs::create_dir(dir.join("new/sub")).unwrap();
    fit_err(&dir.join("new"), &["init", "sub"], "inside_repo");
    // Ready to work in.
    fit(&dir.join("new"), &["spawn", "one"]);
    fit(dir, &["init", "empty"]);
    fit(&dir.join("empty"), &["spawn", "one"]);

    let out = fit(dir, &["clone", dir.join("new").to_str().unwrap(), "copy"]);
    assert_eq!(out["branch"], "main");
    assert_eq!(read(&dir.join("copy"), "f.txt"), "f");
    fit_err(dir, &["clone", "/does/not/exist"], "remote_failed");
}

#[test]
fn status_tells_where_you_are() {
    let s = Sandbox::new();
    s.hub();
    commit(&s.repo, "c.txt", "c\n");
    write(&s.repo, "new.txt", "n");
    fs::remove_file(s.repo.join("b.txt")).unwrap();
    let out = fit(&s.repo, &["status"]);
    assert_eq!(
        (&out["workspace"], &out["branch"]),
        (&Value::Null, &"main".into())
    );
    assert_eq!(
        (&out["remote"]["ahead"], &out["remote"]["behind"]),
        (&1.into(), &0.into())
    );
    let changes = json!([
        { "path": "b.txt", "status": "deleted" }, { "path": "new.txt", "status": "added" },
    ]);
    assert_eq!(out["changes"], changes);
    assert_eq!(out["recent"][0]["id"], out["head"]);
    assert_eq!(out["workspaces"], json!([]));

    let ws = s.spawn("one");
    fit(&ws, &["claim", "issue 12"]);
    let expected = json!([{ "name": "one", "target": "main", "claims": ["issue 12"] }]);
    assert_eq!(fit(&s.repo, &["status"])["workspaces"], expected);
    commit(&s.repo, "d.txt", "d\n");
    write(&ws, "a.txt", "x\n");
    let out = fit(&ws, &["status"]);
    assert_eq!(
        (&out["workspace"], &out["behind"]),
        (&"one".into(), &1.into())
    );
    assert_eq!(out["unsaved"], true);
    assert_eq!(
        out["changes"],
        json!([{ "path": "a.txt", "status": "modified" }])
    );
}

#[test]
fn history_and_commits_can_be_read() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n\n");
    fit(&ws, &["checkpoint", "--agent", "bot"]);
    let id = fit(&ws, &["land", "-m", "Add n\n\nWith a body."])["commit"].clone();
    commit(&s.repo, "m.txt", "m\n");

    let all = fit(&ws, &["history"]);
    assert_eq!(all["commits"].as_array().unwrap().len(), 3);
    let one = fit(&s.repo, &["history", "--path", "n.txt"]);
    assert_eq!(one["commits"].as_array().unwrap().len(), 1);
    assert_eq!(one["commits"][0]["id"], id);
    assert_eq!(one["commits"][0]["message"], "Add n\n\nWith a body.");
    assert_eq!(one["commits"][0]["author"]["name"], "Tester");
    let range = format!("{}..main", id.as_str().unwrap());
    let newer = fit(&s.repo, &["history", &range]);
    assert_eq!(newer["commits"].as_array().unwrap().len(), 1);
    fit_err(
        &s.repo,
        &["history", "--", "--output=x"],
        "unknown_revision",
    );

    let shown = fit(&s.repo, &["show", id.as_str().unwrap()]);
    let files = json!([{ "path": "n.txt", "status": "added" }]);
    assert_eq!(shown["commit"]["files"], files);
    assert_eq!(shown["commit"]["landing"]["workspace"], "one");
    let file = fit(&s.repo, &["show", "main~2:a.txt"]);
    assert!(file["content"].as_str().unwrap().starts_with("1\n2\n"));
    assert_eq!(
        fit(&s.repo, &["show", "main~2:"])["entries"],
        json!([".gitignore", "a.txt", "b.txt"])
    );
    fit_err(&s.repo, &["show", "main~2:n.txt"], "unknown_file");
    // The first commit has nothing before it.
    assert_eq!(
        fit(&s.repo, &["show", "main~2"])["commit"]["files"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn any_two_states_can_be_compared() {
    let s = Sandbox::new();
    commit(&s.repo, "b.txt", "B\n");
    commit(&s.repo, "c.txt", "c\n");
    let out = fit(&s.repo, &["diff", "main~2", "main"]);
    assert_eq!(out["files"], json!(["b.txt", "c.txt"]));
    let out = fit(&s.repo, &["diff", "main~2", "main", "--path", "c.txt"]);
    assert_eq!(out["files"], json!(["c.txt"]));
    assert!(!out["patch"].as_str().unwrap().contains("b.txt"));
    let ws = s.spawn("one");
    write(&ws, "n.txt", "n\n");
    assert_eq!(fit(&ws, &["diff"])["files"], json!(["n.txt"]));
    assert_eq!(
        fit(&ws, &["diff", "main~1"])["files"],
        json!(["c.txt", "n.txt"])
    );
    assert!(
        fit(&ws, &["diff", "--stat"])["stat"]
            .as_str()
            .unwrap()
            .contains("1 file")
    );
    write(&s.repo, "main.txt", "m\n");
    assert_eq!(
        fit(&s.repo, &["diff", "--main"])["files"],
        json!(["main.txt"])
    );
    fit_err(&s.repo, &["diff"], "no_workspace");
}

#[test]
fn the_commit_that_two_branches_have_in_common_is_found() {
    let s = Sandbox::new();
    let shared = commit(&s.repo, "b.txt", "B\n");
    git(&s.repo, &["branch", "other"]);
    let one = commit(&s.repo, "c.txt", "c\n");
    git(&s.repo, &["switch", "-q", "other"]);
    let two = commit(&s.repo, "d.txt", "d\n");
    let out = fit(&s.repo, &["base", "main", "other"]);
    assert_eq!(out["commit"], shared);
    assert_eq!(out["all"], json!([shared]));
    assert_eq!(out["commits"], json!([one, two]));
    // Nothing but the id, and git's name for it does the same.
    for args in [
        &["base", "main", "other"][..],
        &["base", "main"],
        &["merge-base", "main", "HEAD", "--all"],
    ] {
        let out = command(&s.repo, args).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{shared}\n"));
    }
    // In a workspace, the other one is the branch that it lands on.
    let out = fit(&s.repo, &["spawn", "one", "--onto", "main"]);
    let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    assert_eq!(fit(&ws, &["base", "other"])["commits"], json!([two, one]));
    // One that the other has already is the answer itself.
    assert_eq!(fit(&s.repo, &["base", &shared, "main"])["commit"], shared);

    // Each merged the other, so both `one` and `two` are shared.
    git(&s.repo, &["merge", "-q", "--no-edit", &one]);
    git(&s.repo, &["switch", "-q", "main"]);
    git(&s.repo, &["merge", "-q", "--no-edit", &two]);
    let out = fit(&s.repo, &["base", "main", "other"]);
    let mut all: Vec<&str> = out["all"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap())
        .collect();
    assert_eq!(out["commit"], all[0]);
    let mut both = [&*one, &*two];
    all.sort_unstable();
    both.sort_unstable();
    assert_eq!(all, both);
    let args = ["base", "main", "other", "--all"];
    let shown = command(&s.repo, &args).output().unwrap().stdout;
    assert_eq!(String::from_utf8(shown).unwrap().lines().count(), 2);

    fit_err(&s.repo, &["base", "main", "nothing"], "unknown_revision");
    git(&s.repo, &["switch", "-q", "--orphan", "alone"]);
    commit(&s.repo, "z.txt", "z\n");
    let out = fit_err(&s.repo, &["base", "main"], "unrelated_histories");
    let said = out["error"]["message"].as_str().unwrap();
    assert_eq!(said, "main and alone have no commit in common");
}

#[test]
fn a_shallow_clone_may_lack_the_common_commit() {
    let s = Sandbox::new();
    git(&s.repo, &["branch", "other"]);
    commit(&s.repo, "b.txt", "B\n");
    git(&s.repo, &["switch", "-q", "other"]);
    commit(&s.repo, "c.txt", "c\n");
    let from = os::file_url(&s.repo);
    let to = s.repo.with_file_name("shallow");
    let to = to.to_str().unwrap();
    git(
        &s.repo,
        &["clone", "-q", "--depth=1", "--no-single-branch", &from, to],
    );
    let args = ["base", "origin/main", "origin/other"];
    let out = fit_err(Path::new(to), &args, "unrelated_histories");
    let said = out["error"]["message"].as_str().unwrap();
    assert!(said.ends_with("fit fetch --unshallow"), "{said}");
    fit(Path::new(to), &["fetch", "--unshallow"]);
    let shared = git(&s.repo, &["merge-base", "main", "other"]);
    assert_eq!(fit(Path::new(to), &args)["commit"], shared);
}

#[test]
fn commits_can_be_picked_and_reverted() {
    let s = Sandbox::new();
    git(&s.repo, &["checkout", "-q", "-b", "side"]);
    let first = commit(&s.repo, "a.txt", "ONE\n2\n3\n4\n5\n6\n7\n8\n9\n");
    let second = commit(&s.repo, "n.txt", "n\n");
    git(&s.repo, &["checkout", "-q", "main"]);
    let ws = s.spawn("one");
    write(&ws, "a.txt", "1\n2\n3\n4\n5\n6\n7\n8\nNINE\n");
    write(&ws, "mine.txt", "m");

    let out = fit(&ws, &["pick", &first, &second]);
    assert_eq!(out["files"], json!(["a.txt", "n.txt"]));
    assert_eq!(out["message"], "Change a.txt\n\nChange n.txt");
    assert_eq!(read(&ws, "a.txt"), "ONE\n2\n3\n4\n5\n6\n7\n8\nNINE\n");
    assert_eq!(read(&ws, "mine.txt"), "m");
    assert_eq!(fit(&ws, &["pick", &second])["changed"], false);

    fit(&ws, &["undo"]);
    assert!(!ws.join("n.txt").exists());
    assert_eq!(read(&ws, "a.txt"), "1\n2\n3\n4\n5\n6\n7\n8\nNINE\n");

    fit(&ws, &["pick", &first, &second]);
    let out = fit(&ws, &["revert", &second]);
    assert!(
        out["message"]
            .as_str()
            .unwrap()
            .starts_with("Revert \"Change n.txt\"\n\nThis")
    );
    assert!(!ws.join("n.txt").exists());
    assert_eq!(read(&ws, "a.txt"), "ONE\n2\n3\n4\n5\n6\n7\n8\nNINE\n");
}

#[test]
fn reverting_a_merge_takes_back_all_it_brought() {
    let s = Sandbox::new();
    git(&s.repo, &["checkout", "-q", "-b", "side"]);
    commit(&s.repo, "x.txt", "x\n");
    commit(&s.repo, "y.txt", "y\n");
    git(&s.repo, &["checkout", "-q", "main"]);
    commit(&s.repo, "z.txt", "z\n");
    assert_eq!(fit(&s.repo, &["merge", "side"])["result"], "merged");
    let ws = s.spawn("one");
    assert_eq!(
        fit(&ws, &["revert", "main"])["files"],
        json!(["x.txt", "y.txt"])
    );
    fit(&ws, &["land", "-m", "Take side back"]);
    assert!(!s.repo.join("x.txt").exists());
    assert_eq!(read(&s.repo, "z.txt"), "z\n");
}

#[test]
fn a_conflicting_pick_can_be_settled() {
    let s = Sandbox::new();
    git(&s.repo, &["checkout", "-q", "-b", "side"]);
    write(&s.repo, "n.txt", "n\n");
    let id = commit(&s.repo, "b.txt", "theirs\n");
    git(&s.repo, &["checkout", "-q", "main"]);
    let ws = s.spawn("one");
    write(&ws, "b.txt", "mine\n");

    let (code, json) = raw(&ws, &["pick", &id]);
    assert_eq!((code, &json["error"]["code"]), (3, &"pick_conflict".into()));
    let version = &json["error"]["details"]["versions"][0];
    assert_eq!(
        (&version["workspace"], &version["incoming"]),
        (&"mine\n".into(), &"theirs\n".into())
    );
    let merged = version["merged"].as_str().unwrap();
    assert!(
        merged.contains("<<<<<<< workspace") && merged.contains(">>>>>>> incoming"),
        "{merged}"
    );
    assert_eq!(read(&ws, "b.txt"), "mine\n");
    assert!(!ws.join("n.txt").exists());

    write(&ws, "b.txt", merged);
    fit_err(
        &ws,
        &["pick", &id, "--resolved", "b.txt"],
        "unresolved_markers",
    );
    // Also if what was written does not conflict any more.
    for settled in ["both\n", "theirs\n", "b\n"] {
        write(&ws, "b.txt", settled);
        fit(&ws, &["pick", &id, "--resolved", "b.txt"]);
        assert_eq!(read(&ws, "b.txt"), settled);
        assert_eq!(read(&ws, "n.txt"), "n\n");
        fs::remove_file(ws.join("n.txt")).unwrap();
    }
}

#[test]
fn files_can_be_brought_back() {
    let s = Sandbox::new();
    fs::create_dir(s.repo.join("dir")).unwrap();
    write(&s.repo, "dir/x.txt", "x\n");
    commit(&s.repo, "dir/y.txt", "y\n");
    let ws = s.spawn("one");
    write(&ws, "dir/x.txt", "changed\n");
    fs::remove_file(ws.join("dir/y.txt")).unwrap();
    write(&ws, "dir/new.txt", "new\n");
    write(&ws, "a.txt", "keep\n");
    let out = fit(&ws, &["restore", "dir/"]);
    assert_eq!(
        out["files"],
        json!(["dir/new.txt", "dir/x.txt", "dir/y.txt"])
    );
    assert_eq!(
        (read(&ws, "dir/x.txt"), read(&ws, "dir/y.txt")),
        ("x\n".into(), "y\n".into())
    );
    assert!(!ws.join("dir/new.txt").exists());
    assert_eq!(read(&ws, "a.txt"), "keep\n");
    // What was there is not lost.
    fit(
        &ws,
        &[
            "restore",
            "dir/new.txt",
            "--from",
            out["previous"].as_str().unwrap(),
        ],
    );
    assert_eq!(read(&ws, "dir/new.txt"), "new\n");
    fit_err(&ws, &["restore", "nope"], "unknown_file");
}

#[test]
fn branches_that_conflict_can_be_merged_from_a_workspace() {
    let s = Sandbox::new();
    git(&s.repo, &["checkout", "-q", "-b", "side"]);
    write(&s.repo, "n.txt", "n\n");
    let theirs = commit(&s.repo, "b.txt", "theirs\n");
    git(&s.repo, &["checkout", "-q", "main"]);
    let ours = commit(&s.repo, "b.txt", "ours\n");
    let ws = s.spawn("one");
    write(&ws, "own.txt", "not landed\n");

    let (code, json) = raw(&ws, &["merge", "side"]);
    assert_eq!(
        (code, &json["error"]["code"]),
        (3, &"merge_conflict".into())
    );
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), ours);

    let shown = fit(&ws, &["conflicts", "--with", "side"]);
    let file = &shown["files"][0];
    assert_eq!(
        (&file["target"], &file["incoming"]),
        (&"ours\n".into(), &"theirs\n".into())
    );
    let at = shown["target_commit"].as_str().unwrap();
    write(&ws, "b.txt", "both\n");
    // Naming a file that does not conflict would silently drop their change to it.
    fit_err(
        &ws,
        &["merge", "side", "--at", at, "--resolved", "b.txt", "n.txt"],
        "not_in_conflict",
    );
    let out = fit(&ws, &["merge", "side", "--at", at, "--resolved", "b.txt"]);
    assert_eq!(out["result"], "merged");
    assert_eq!(
        git(&s.repo, &["log", "-1", "--format=%P|%s", "main"]),
        format!("{ours} {theirs}|Merge branch 'side' into main")
    );
    assert_eq!(
        (read(&s.repo, "b.txt"), read(&s.repo, "n.txt")),
        ("both\n".into(), "n\n".into())
    );
    assert!(!s.repo.join("own.txt").exists());
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");
    fit(&ws, &["sync"]);
    assert_eq!(fit(&ws, &["diff"])["files"], json!(["own.txt"]));
    assert_eq!(fit(&ws, &["merge", "side"])["result"], "up_to_date");
}

#[test]
fn a_merge_by_hand_never_undoes_what_landed_since() {
    let s = Sandbox::new();
    git(&s.repo, &["checkout", "-q", "-b", "side"]);
    commit(&s.repo, "b.txt", "theirs\n");
    git(&s.repo, &["checkout", "-q", "main"]);
    let at = commit(&s.repo, "b.txt", "ours\n");
    let ws = s.spawn("one");
    write(&ws, "b.txt", "both\n");
    let newer = commit(&s.repo, "b.txt", "newer\n");
    fit_err(
        &ws,
        &["merge", "side", "--at", &at, "--resolved", "b.txt"],
        "target_moved",
    );
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), newer);
}

#[test]
fn a_conflicting_pull_can_be_settled_with_fit_alone() {
    let s = Sandbox::new();
    let hub = s.hub();
    let other = s.repo.with_file_name("other");
    git(
        &s.repo,
        &[
            "clone",
            "-q",
            hub.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    git(&other, &["config", "user.name", "C"]);
    git(&other, &["config", "user.email", "c@example.com"]);
    git(&other, &["config", "commit.gpgsign", "false"]);
    commit(&other, "b.txt", "theirs\n");
    git(&other, &["push", "-q"]);
    commit(&s.repo, "b.txt", "ours\n");
    let ws = s.spawn("one");
    let json = fit_err(&ws, &["pull"], "pull_conflict");
    let theirs = json["error"]["details"]["remote_commit"].as_str().unwrap();
    let shown = fit(&ws, &["conflicts", "--with", theirs]);
    write(&ws, "b.txt", "both\n");
    let at = shown["target_commit"].as_str().unwrap();
    fit(&ws, &["merge", theirs, "--at", at, "--resolved", "b.txt"]);
    assert_eq!(fit(&ws, &["push"])["pushed"], true);
    assert_eq!(git(&hub, &["show", "main:b.txt"]), "both");
}

#[test]
fn tags_stay_where_they_are() {
    let s = Sandbox::new();
    let hub = s.hub();
    let first = git(&s.repo, &["rev-parse", "main"]);
    let out = fit(&s.repo, &["tag", "v1", "-m", "First", "--push"]);
    assert_eq!(
        (&out["commit"], &out["created"]),
        (&first.clone().into(), &true.into())
    );
    assert_eq!(git(&hub, &["rev-parse", "v1^{commit}"]), first);
    // Repeating the push is harmless.
    assert_eq!(fit(&s.repo, &["tag", "v1", "--push"])["created"], false);
    commit(&s.repo, "c.txt", "c\n");
    fit_err(&s.repo, &["tag", "v1"], "tag_exists");
    fit_err(
        &s.repo,
        &["tag", "v1", "--at", "main", "--push"],
        "tag_exists",
    );
    fit_err(&s.repo, &["tag", "bad..name"], "invalid_name");
    fit(&s.repo, &["tag", "light", "--at", "main~1"]);
    let tags = fit(&s.repo, &["tag"]);
    assert_eq!(
        tags["tags"],
        json!([
            { "name": "v1", "commit": first, "annotated": true, "message": "First" },
            { "name": "light", "commit": first, "annotated": false, "message": null },
        ])
    );
    fit(&s.repo, &["tag", "v1", "--delete", "--push"]);
    assert_eq!(git(&hub, &["tag"]), "");
    fit_err(&s.repo, &["tag", "v1", "--delete"], "unknown_tag");
}

#[test]
fn branches_can_be_renamed_and_deleted_everywhere() {
    let s = Sandbox::new();
    let hub = s.hub();
    fit(&s.repo, &["branch", "side"]);
    fit(&s.repo, &["spawn", "one", "--onto", "side"]);
    fit_err(
        &s.repo,
        &["branch", "side", "--rename", "x"],
        "branch_in_use",
    );
    fit(&s.repo, &["drop", "-w", "one"]);
    fit_err(
        &s.repo,
        &["branch", "side", "--rename", "main"],
        "branch_exists",
    );
    fit(&s.repo, &["branch", "side", "--rename", "topic"]);
    fit(&s.repo, &["switch", "topic"]);
    let tip = commit(&s.repo, "t.txt", "t\n");
    fit(&s.repo, &["switch", "main"]);
    fit(&s.repo, &["push", "topic"]);

    // The two copies do not count as each other's backup.
    let args = ["branch", "topic", "--delete", "--push"];
    fit_err(&s.repo, &args, "branch_not_merged");
    assert_eq!(git(&hub, &["rev-parse", "topic"]), tip);
    assert_eq!(git(&s.repo, &["rev-parse", "topic"]), tip);
    fit(&s.repo, &["merge", "topic"]);
    let out = fit(&s.repo, &args);
    assert_eq!(
        (&out["commit"], &out["remote_commit"]),
        (&tip.clone().into(), &tip.into())
    );
    assert_eq!(git(&hub, &["branch", "--list", "topic"]), "");

    fit(&s.repo, &["branch", "lost"]);
    fit(&s.repo, &["switch", "lost"]);
    let tip = commit(&s.repo, "l.txt", "l\n");
    fit(&s.repo, &["switch", "main"]);
    fit_err(
        &s.repo,
        &["branch", "lost", "--delete"],
        "branch_not_merged",
    );
    assert_eq!(
        fit(&s.repo, &["branch", "lost", "--delete", "--force"])["commit"],
        tip
    );
}

#[test]
fn switching_keeps_edits_safe() {
    let s = Sandbox::new();
    fit(&s.repo, &["branch", "side"]);
    commit(&s.repo, "b.txt", "B\n");
    write(&s.repo, "b.txt", "edited\n");
    fit_err(&s.repo, &["switch", "side"], "target_busy");
    assert_eq!(read(&s.repo, "b.txt"), "edited\n");
    git(&s.repo, &["checkout", "-q", "b.txt"]);
    fit(&s.repo, &["switch", "side"]);
    assert_eq!(git(&s.repo, &["branch", "--show-current"]), "side");
    fit_err(&s.repo, &["switch", "nope"], "unknown_branch");
    let ws = s.spawn("one");
    fit_err(&ws, &["switch", "main"], "in_workspace");
}

#[test]
fn remotes_and_settings_can_be_changed() {
    let s = Sandbox::new();
    fit(
        &s.repo,
        &[
            "remote",
            "add",
            "origin",
            "https://me:secret@example.com/o/n",
        ],
    );
    fit_err(&s.repo, &["remote", "add", "origin", "x"], "remote_exists");
    let list = fit(&s.repo, &["remote"]);
    assert_eq!(list["remotes"][0]["url"], "https://***@example.com/o/n");
    fit(&s.repo, &["remote", "rename", "origin", "up"]);
    fit(&s.repo, &["remote", "set-url", "up", "/x"]);
    assert_eq!(
        fit(&s.repo, &["remote"])["remotes"],
        json!([{ "name": "up", "url": "/x", "push_url": "/x" }])
    );
    fit(&s.repo, &["remote", "remove", "up"]);
    fit_err(&s.repo, &["remote", "remove", "up"], "unknown_remote");

    assert_eq!(fit(&s.repo, &["config", "user.name"])["value"], "Tester");
    fit(&s.repo, &["config", "demo.test", "a b"]);
    assert_eq!(git(&s.repo, &["config", "demo.test"]), "a b");
    fit(&s.repo, &["config", "demo.test", "--unset"]);
    assert_eq!(fit(&s.repo, &["config", "demo.test"])["value"], Value::Null);
}

#[test]
fn bisect_finds_the_commit_to_blame() {
    let s = Sandbox::new();
    let good = git(&s.repo, &["rev-parse", "main"]);
    let mut bad = String::new();
    for i in 0..6 {
        let id = commit(&s.repo, "n.txt", &format!("{i}\n"));
        if i == 3 {
            bad = id;
        }
    }
    write(&s.repo, "a.txt", "edited meanwhile\n");
    let test = "test ! -e n.txt || test $(cat n.txt) -lt 3";
    let out = fit(&s.repo, &["bisect", "--good", &good, "--run", test]);
    assert_eq!(
        (&out["first_bad"], &out["message"]),
        (&bad.into(), &"Change n.txt".into())
    );
    assert_eq!(read(&s.repo, "a.txt"), "edited meanwhile\n");
    // A command that says nothing about the commits blames nobody.
    fit_err(
        &s.repo,
        &["bisect", "--good", &good, "--run", "false"],
        "bad_arguments",
    );
    fit_err(
        &s.repo,
        &["bisect", "--good", &good, "--run", "true"],
        "bad_arguments",
    );
    fit_err(
        &s.repo,
        &["bisect", "--good", "main", "--bad", &good, "--run", "true"],
        "bad_arguments",
    );
    assert_eq!(git(&s.repo, &["worktree", "list"]).lines().count(), 1);
    assert_eq!(git(&s.repo, &["for-each-ref", "refs/bisect"]), "");
}

/// `f.txt` is edited on both sides, and renamed to `g.txt` on `side`.
fn renamed_and_edited(s: &Sandbox) {
    let lines = |five: &str| format!("1\n2\n3\n4\n{five}\n6\n7\n8\n9\n10\n");
    commit(&s.repo, "f.txt", &lines("5"));
    git(&s.repo, &["checkout", "-q", "-b", "side"]);
    git(&s.repo, &["mv", "f.txt", "g.txt"]);
    commit(&s.repo, "g.txt", &lines("side"));
    git(&s.repo, &["checkout", "-q", "main"]);
    commit(&s.repo, "f.txt", &lines("main"));
}

#[test]
fn a_file_is_only_left_out_of_a_merge_on_request() {
    let s = Sandbox::new();
    renamed_and_edited(&s);
    let tip = git(&s.repo, &["rev-parse", "main"]);
    let ws = s.spawn("one");
    let settle = |how: &str| ["merge", "side", "--at", &tip, how, "g.txt"].map(String::from);
    let run = |args: [String; 6]| {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        raw(&ws, &args).1
    };
    assert_eq!(run(settle("--resolved"))["error"]["code"], "missing_file");
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), tip);
    write(&ws, "g.txt", "both\n");
    assert_eq!(run(settle("--resolved"))["result"], "merged");
    assert_eq!(read(&s.repo, "g.txt"), "both\n");
    assert!(!s.repo.join("f.txt").exists());

    git(&s.repo, &["reset", "-q", "--hard", &tip]);
    assert_eq!(run(settle("--delete"))["result"], "merged");
    assert!(!s.repo.join("g.txt").exists() && !s.repo.join("f.txt").exists());
    fit_err(
        &ws,
        &["merge", "side", "--resolved", "g.txt"],
        "bad_arguments",
    );
}

#[test]
fn a_file_is_only_left_out_of_a_pick_on_request() {
    let s = Sandbox::new();
    git(&s.repo, &["checkout", "-q", "-b", "side"]);
    let id = commit(&s.repo, "b.txt", "theirs\n");
    git(&s.repo, &["checkout", "-q", "main"]);
    let ws = s.spawn("one");
    fs::remove_file(ws.join("b.txt")).unwrap();
    fit_err(&ws, &["pick", &id], "pick_conflict");
    fit_err(&ws, &["pick", &id, "--resolved", "b.txt"], "missing_file");
    assert_eq!(
        fit(&ws, &["pick", &id, "--delete", "b.txt"])["changed"],
        false
    );
    assert!(!ws.join("b.txt").exists());
}

#[test]
fn binary_files_and_directories_in_the_way_are_not_guessed_at() {
    let s = Sandbox::new();
    git(&s.repo, &["checkout", "-q", "-b", "side"]);
    fs::write(s.repo.join("b.txt"), [0, 1, 2]).unwrap();
    git(&s.repo, &["commit", "-qam", "binary"]);
    git(&s.repo, &["checkout", "-q", "main"]);
    let at = commit(&s.repo, "b.txt", "ours\n");
    let ws = s.spawn("one");
    let shown = fit(&ws, &["conflicts", "--with", "side"]);
    assert_eq!(
        (&shown["files"][0]["binary"], &shown["files"][0]["merged"]),
        (&true.into(), &Value::Null)
    );
    fs::write(ws.join("b.txt"), [0, 9]).unwrap();
    fit(&ws, &["merge", "side", "--at", &at, "--resolved", "b.txt"]);
    assert_eq!(fs::read(s.repo.join("b.txt")).unwrap(), [0, 9]);

    git(&s.repo, &["checkout", "-q", "-b", "dir"]);
    git(&s.repo, &["rm", "-q", "a.txt"]);
    fs::create_dir(s.repo.join("a.txt")).unwrap();
    commit(&s.repo, "a.txt/x", "x\n");
    git(&s.repo, &["checkout", "-q", "main"]);
    let at = commit(&s.repo, "a.txt", "edited\n");
    fit(&ws, &["sync"]);
    let shown = fit(&ws, &["conflicts", "--with", "dir"]);
    assert_eq!(shown["files"][0]["file_and_directory"], true);
    let args = ["merge", "dir", "--at", &at, "--resolved", "a.txt"];
    fit_err(&ws, &args, "file_and_directory");
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), at);
}

#[test]
fn paths_to_restore_can_be_written_in_any_way() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    let full = ws.join("b.txt");
    for path in ["./b.txt", ".", full.to_str().unwrap(), "a.txt/../b.txt"] {
        write(&ws, "b.txt", "changed\n");
        if path.contains("..") {
            fit_err(&ws, &["restore", path], "unknown_file");
        } else {
            assert_eq!(
                fit(&ws, &["restore", path])["files"],
                json!(["b.txt"]),
                "{path}"
            );
        }
    }
    // A directory where there was a file, and the reverse.
    fit(&ws, &["restore", "."]);
    fs::remove_file(ws.join("b.txt")).unwrap();
    fs::create_dir(ws.join("b.txt")).unwrap();
    write(&ws, "b.txt/x", "x\n");
    let with_dir = fit(&ws, &["checkpoint"])["checkpoint"]["id"].clone();
    fit(&ws, &["restore", "b.txt"]);
    assert_eq!(read(&ws, "b.txt"), "b\n");
    fit(
        &ws,
        &["restore", "b.txt/x", "--from", with_dir.as_str().unwrap()],
    );
    assert_eq!(read(&ws, "b.txt/x"), "x\n");
}

#[test]
fn commits_can_be_found_by_their_message() {
    let s = Sandbox::new();
    git(&s.repo, &["commit", "-q", "--allow-empty", "-m", "fix: x"]);
    let id = git(&s.repo, &["rev-parse", "HEAD"]);
    commit(&s.repo, "c.txt", "c\n");
    assert_eq!(
        fit(&s.repo, &["show", "HEAD^{/fix: x}"])["commit"]["id"],
        id
    );
    assert_eq!(fit(&s.repo, &["show", ":/fix"])["commit"]["id"], id);
    assert_eq!(
        fit(&s.repo, &["show", "HEAD^{/fix: x}:b.txt"])["content"],
        "b\n"
    );
    fit_err(&s.repo, &["show", ":b.txt"], "unknown_revision");
}

#[test]
fn a_tag_without_a_message_needs_no_signature() {
    let s = Sandbox::new();
    git(&s.repo, &["config", "tag.gpgSign", "true"]);
    fit(&s.repo, &["tag", "light"]);
    assert_eq!(fit(&s.repo, &["tag"])["tags"][0]["annotated"], false);
}

#[test]
fn a_clone_that_failed_can_be_tried_again() {
    let s = Sandbox::new();
    let dir = s.repo.parent().unwrap();
    fs::create_dir(dir.join("copy")).unwrap();
    let from = s.repo.to_str().unwrap();
    let args = ["clone", from, "copy", "--branch", "none"];
    fit_err(dir, &args, "unknown_branch");
    assert_eq!(fs::read_dir(dir.join("copy")).unwrap().count(), 0);
    fit(dir, &["clone", from, "copy"]);
    assert_eq!(read(&dir.join("copy"), "b.txt"), "b\n");
}

#[test]
fn a_shallow_clone_is_not_mistaken_for_the_whole() {
    let s = Sandbox::new();
    commit(&s.repo, "c.txt", "c\n");
    let from = os::file_url(&s.repo);
    let dir = s.repo.parent().unwrap();
    fit(dir, &["clone", &from, "copy", "--depth", "1"]);
    let ws = fit(&dir.join("copy"), &["spawn", "one"]);
    let ws = PathBuf::from(ws["workspace"]["path"].as_str().unwrap());
    fit_err(&ws, &["revert", "HEAD"], "shallow_clone");
    assert_eq!(read(&ws, "a.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n");
}

#[test]
fn bisect_copes_with_commands_that_misbehave() {
    let s = Sandbox::new();
    let good = git(&s.repo, &["rev-parse", "main"]);
    let ids: Vec<String> = (0..6)
        .map(|i| commit(&s.repo, "n.txt", &format!("{i}\n")))
        .collect();
    fs::create_dir(s.repo.join("cache")).unwrap();
    write(&s.repo, "cache/tool", "");
    // It changes files that git knows, leaves others, needs a warm path, and cannot
    // tell for one of the commits.
    let run = "test -e cache/tool || exit 126; test ! -e left || exit 126; n=$(cat n.txt || echo 0); \
               echo x > n.txt; echo x > a.txt; touch left; test $n != 2 || exit 125; test $n -lt 4";
    let bisect = |run: &str, more: &[&str]| {
        let mut args = vec!["bisect", "--good", &good, "--run", run];
        args.extend(more);
        raw(&s.repo, &args).1
    };
    // As left by a fit that was killed.
    let home = s.repo.with_file_name("proj.fit");
    let old = home.join("_bisect-1");
    git(
        &s.repo,
        &["worktree", "add", "-q", "--detach", old.to_str().unwrap()],
    );
    let out = bisect(run, &["--warm", "cache"]);
    assert_eq!(out["first_bad"], ids[4], "{out}");
    assert!(!home.exists());

    let out = bisect(
        "test ! -e n.txt || { test $(cat n.txt) -eq 5 && exit 1; exit 125; }",
        &[],
    );
    assert_eq!(out["error"]["code"], "bisect_failed", "{out}");
    let out = bisect("sleep 60", &["--timeout", "1"]);
    assert_eq!(out["error"]["code"], "bisect_failed", "{out}");
    assert_eq!(git(&s.repo, &["for-each-ref", "refs/bisect"]), "");
    assert_eq!(git(&s.repo, &["worktree", "list"]).lines().count(), 1);
}

/// What a command line that is not one of fit is answered with.
fn answer(dir: &Path, args: &[&str], code: &str) -> String {
    let (status, out) = raw(dir, args);
    assert_eq!(status, 2, "fit {args:?}: {out}");
    assert_eq!(out["error"]["code"], code, "fit {args:?}: {out}");
    // People see the same without --json.
    let plain = command(dir, args).output().unwrap();
    let message = out["error"]["message"].as_str().unwrap();
    assert_eq!(plain.status.code(), Some(2));
    if code != "bad_usage" {
        assert_eq!(
            String::from_utf8(plain.stderr).unwrap(),
            format!("error[{code}]: {message}\n")
        );
    }
    message.to_string()
}

#[test]
fn what_people_know_from_git_is_answered_and_not_run() {
    let s = Sandbox::new();
    commit(&s.repo, "b.txt", "B\n");
    write(&s.repo, "a.txt", "precious\n");
    let before = git(&s.repo, &["for-each-ref"]);
    for (typed, code, way) in [
        ("stash", "unknown_command", "use fit checkpoint"),
        ("stash pop", "unknown_command", "fit undo"),
        ("add .", "unknown_command", "use fit checkpoint"),
        ("cherry-pick HEAD", "unknown_command", "use fit pick"),
        ("checkout main", "unknown_command", "use fit switch"),
        ("checkout -b x", "unknown_command", "fit start <name>"),
        ("rebase main", "unknown_command", "use fit sync"),
        ("rebase --abort", "unknown_command", "fit abort"),
        ("blame a.txt", "unknown_command", "fit why <file>:<line>"),
        ("worktree add ../x", "unknown_command", "fit spawn <name>"),
        ("rm a.txt", "unknown_command", "the programs rm and mv"),
        ("submodule update", "unknown_command", "nor another one"),
        ("log --oneline", "unknown_option", "fit history"),
        ("log -5", "unknown_option", "-n <number>"),
        ("log main", "unknown_option", "fit history"),
        ("commit -am x", "unknown_option", "leave it out"),
        ("commit --amend", "unknown_option", "fit reset HEAD~1"),
        ("commit -m x a.txt", "unknown_option", "fit spawn"),
        ("status --porcelain", "unknown_option", "leave it out"),
        ("diff --cached", "unknown_option", "no staging area"),
        ("branch -D main", "unknown_option", "--delete"),
        ("branch x HEAD", "unknown_option", "--from <commit>"),
        ("switch -c x", "unknown_option", "fit start <name>"),
        (
            "reset --hard HEAD~1",
            "unknown_option",
            "fit reset <commit>",
        ),
        ("push --force", "unknown_option", "--replacing"),
        ("push origin main", "unknown_option", "--remote <remote>"),
        ("push -u origin x", "unknown_option", "leave it out"),
        ("pull --rebase", "unknown_option", "never rebases"),
        ("fetch origin", "unknown_option", "--remote <remote>"),
        ("merge --abort", "unknown_option", "fit abort"),
        ("history --format=%H", "unknown_option", "--json"),
        ("remote -v", "unknown_option", "fit remote"),
        (
            "remote rm origin",
            "unknown_option",
            "fit remote remove <name>",
        ),
        ("show", "bad_usage", "fit show HEAD"),
    ] {
        let args: Vec<&str> = typed.split(' ').collect();
        let (status, out) = raw(&s.repo, &args);
        assert_eq!(status, 2, "fit {typed}: {out}");
        let said = if typed == "show" {
            out["error"]["message"].as_str().unwrap().to_string()
        } else {
            answer(&s.repo, &args, code)
        };
        assert!(said.contains(way), "fit {typed}: {said}");
        assert!(out["error"]["details"]["use"] != Value::Null || way == "nor another one");
    }
    assert_eq!(git(&s.repo, &["for-each-ref"]), before);
    assert_eq!(read(&s.repo, "a.txt"), "precious\n");

    // `fit git` says the same about options.
    let out = fit_err(&s.repo, &["git", "checkout", "-b", "x"], "no_git");
    let said = out["error"]["message"].as_str().unwrap();
    assert!(said.contains("fit start <name>"), "{said}");
}

#[test]
fn options_of_git_that_change_nothing_are_accepted_by_what_only_looks() {
    let s = Sandbox::new();
    commit(&s.repo, "b.txt", "Bee\n");
    write(&s.repo, "b.txt", "Bee\nmore\n");
    for (typed, same) in [
        ("status -s", "status"),
        ("status --short --branch", "status"),
        ("history --oneline --no-color -n 1", "history -n 1"),
        ("show -p HEAD", "show HEAD"),
        ("diff --no-pager --main -p", "diff --main"),
        ("grep -n Bee", "grep Bee"),
        ("grep -rn Bee b.txt", "grep Bee b.txt"),
        ("grep -rin bee", "grep -i bee"),
    ] {
        let run = |line: &str| {
            let args: Vec<&str> = line.split(' ').collect();
            let out = command(&s.repo, &args).output().unwrap();
            let text = |bytes| String::from_utf8(bytes).unwrap();
            (out.status.code(), text(out.stdout), text(out.stderr))
        };
        let (typed_out, same_out) = (run(typed), run(same));
        assert_eq!(same_out.0, Some(0), "{same_out:?}");
        assert_eq!(typed_out, same_out, "fit {typed}");
    }
    // Next to one that is refused, the answer is about that one or about both.
    for typed in [
        "status -uno",
        "status -s --porcelain",
        "grep -n --frob Bee",
        "commit -a -m x",
    ] {
        let args: Vec<&str> = typed.split(' ').collect();
        assert_eq!(raw(&s.repo, &args).0, 2, "fit {typed}");
    }
    // After --, it is what to look for.
    commit(&s.repo, "c.txt", "a -n b\n");
    let found = fit(&s.repo, &["grep", "-n", "--", "-n"]);
    assert_eq!(found["count"], 1, "{found}");
}

#[test]
fn other_mistakes_are_not_taken_for_git() {
    let s = Sandbox::new();
    for args in [
        &["stauts"][..],
        &["status", "--frob"],
        &["pr", "--frob"],
        &["land"],
    ] {
        let said = answer(&s.repo, args, "bad_usage");
        assert!(!said.contains("git"), "{said}");
    }
    let out = command(&s.repo, &["stauts"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("'status'"));
    // Help is no mistake.
    let out = command(&s.repo, &["--json", "land", "--help"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Usage: fit land"));
}

#[test]
fn what_is_no_commit_is_explained() {
    let s = Sandbox::new();
    commit(&s.repo, "b.txt", "B\n");
    for (args, way) in [
        (&["diff", "main~1..main"][..], "fit diff main~1 main"),
        (&["diff", "main~1..", "--main"], "fit diff main~1 HEAD"),
    ] {
        let out = fit_err(&s.repo, args, "unknown_revision");
        let said = out["error"]["message"].as_str().unwrap();
        assert!(said.ends_with(way), "{args:?}: {said}");
    }
    let out = fit_err(&s.repo, &["diff", "x", "y"], "unknown_revision");
    assert_eq!(out["error"]["message"], "no such commit: x");
}

#[test]
fn what_is_no_commit_may_be_something_else() {
    let s = Sandbox::new();
    s.hub();
    git(&s.repo, &["push", "-q", "origin", "main:elsewhere"]);
    fit(&s.repo, &["fetch"]);
    let ws = s.spawn("one");
    for (args, way) in [
        (&["show", "a.txt"][..], "fit show HEAD:a.txt"),
        (&["show", "elsewhere"], "write origin/elsewhere"),
        (&["history", "elsewhere"], "write origin/elsewhere"),
        (&["show", "one"], "fit diff -w one"),
    ] {
        let said = hint(&ws, args, "unknown_revision");
        assert!(said.contains(way), "{args:?}: {said}");
    }
}

#[test]
fn a_deleted_file_is_found_where_it_was_last() {
    let s = Sandbox::new();
    commit(&s.repo, "gone.txt", "first\n");
    commit(&s.repo, "gone.txt", "last\n");
    let last = git(&s.repo, &["rev-parse", "HEAD"]);
    git(&s.repo, &["rm", "-q", "gone.txt"]);
    git(&s.repo, &["commit", "-q", "-m", "Tidy up"]);
    commit(&s.repo, "c.txt", "c\n");
    let ws = s.spawn("one");
    let short = &last[..10];
    let said = hint(&ws, &["show", "HEAD:gone.txt"], "unknown_file");
    assert!(
        said.ends_with(&format!("fit show {short}:gone.txt")),
        "{said}"
    );
    let said = hint(&ws, &["restore", "gone.txt"], "unknown_file");
    let way = format!("fit restore gone.txt --from {short}");
    assert!(said.ends_with(&way), "{said}");
    fit(&ws, &["restore", "gone.txt", "--from", short]);
    assert_eq!(read(&ws, "gone.txt"), "last\n");
    let out = fit_err(&ws, &["restore", "never.txt"], "unknown_file");
    assert_eq!(out["error"]["details"]["last_commit"], Value::Null);
}

#[test]
fn a_conflict_comes_with_both_sides() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    commit(&s.repo, "a.txt", "theirs\n");
    write(&ws, "a.txt", "mine\n");
    for args in [&["sync"][..], &["land", "-m", "x"]] {
        let sides = &fit_err(&ws, args, "conflict")["error"]["details"]["sides"];
        let mut asked = fit(&ws, &["conflicts"]);
        asked.as_object_mut().unwrap().remove("ok");
        assert_eq!(sides, &asked);
        // For people, with what to do next.
        let plain = command(&ws, args).output().unwrap();
        assert_eq!(plain.status.code(), Some(3));
        let said = String::from_utf8(plain.stderr).unwrap();
        assert!(said.contains("theirs\n=======\nmine\n"), "{said}");
        assert!(said.contains("then: fit resolve --at "), "{said}");
    }
    // Something long has to be asked for.
    write(&ws, "a.txt", &"long line\n".repeat(2000));
    let out = fit_err(&ws, &["sync"], "conflict");
    assert_eq!(out["error"]["details"]["sides"], Value::Null);

    // The same for a branch that is merged, in a workspace that lands on the other one.
    git(&s.repo, &["branch", "other", "main~1"]);
    let other = PathBuf::from(
        fit(&s.repo, &["spawn", "two", "--onto", "other"])["workspace"]["path"]
            .as_str()
            .unwrap(),
    );
    write(&other, "a.txt", "other\n");
    fit(&other, &["land", "-m", "Other"]);
    let main = s.spawn("three");
    let out = fit_err(&main, &["merge", "other"], "merge_conflict");
    let file = &out["error"]["details"]["sides"]["files"][0];
    assert_eq!(
        (&file["target"], &file["incoming"]),
        (&"theirs\n".into(), &"other\n".into())
    );
    let out = fit_err(&s.repo, &["merge", "other"], "merge_conflict");
    assert_eq!(out["error"]["details"]["sides"], Value::Null);
    let said = out["error"]["message"].as_str().unwrap();
    assert!(said.contains("fit spawn <name> --onto main"), "{said}");
}

#[test]
fn several_workspaces_and_their_branches_can_go_at_once() {
    let s = Sandbox::new();
    for name in ["one", "two", "three"] {
        fit(&s.repo, &["start", name]);
    }
    let there = |name: &str| {
        fit(&s.repo, &["list"])
            .to_string()
            .contains(&format!("\"{name}\""))
    };
    // None goes if one is not there.
    fit_err(&s.repo, &["drop", "one", "nosuch"], "unknown_workspace");
    assert!(there("one"));
    let out = fit(&s.repo, &["drop", "one", "two", "--delete-branch"]);
    assert_eq!(out["workspaces"][1]["dropped"], "two");
    assert_eq!(out["workspaces"][1]["branch_deleted"], true);
    assert_eq!(git(&s.repo, &["branch", "--list", "one", "two"]), "");

    // A branch with commits that no other has stays, and so does one in use.
    let ws = s.repo.with_file_name("proj.fit").join("three");
    write(&ws, "new.txt", "new\n");
    fit(&ws, &["land", "-m", "New"]);
    let out = fit(&ws, &["drop", "--delete-branch"]);
    assert_eq!(
        (&out["dropped"], &out["branch_deleted"]),
        (&"three".into(), &false.into())
    );
    assert!(git(&s.repo, &["branch", "--list", "three"]).contains("three"));
    s.spawn("four");
    let out = fit(&s.repo, &["drop", "four", "--delete-branch"]);
    assert_eq!(out["branch_deleted"], false, "{out}");
}

#[test]
fn paths_can_follow_commits_or_stand_alone() {
    let s = Sandbox::new();
    commit(&s.repo, "b.txt", "B\n");
    commit(&s.repo, "c.txt", "C\n");
    write(&s.repo, "b.txt", "more\n");
    write(&s.repo, "c.txt", "more\n");
    for (typed, same) in [
        ("diff --main b.txt", "diff --main --path b.txt"),
        ("diff --main HEAD b.txt", "diff --main HEAD --path b.txt"),
        (
            "diff main~2 main b.txt c.txt",
            "diff main~2 main --path b.txt --path c.txt",
        ),
        ("diff main~2 main -- b.txt", "diff main~2 main --path b.txt"),
        ("history b.txt", "history --path b.txt"),
        (
            "history main b.txt c.txt",
            "history main --path b.txt --path c.txt",
        ),
        (
            "history main~2..main c.txt",
            "history main~2..main --path c.txt",
        ),
        ("history -2", "history -n 2"),
        ("history main -1 b.txt", "history main -n 1 --path b.txt"),
        ("show main~1 b.txt", "show main~1 --path b.txt"),
    ] {
        let run = |line: &str| fit(&s.repo, &line.split(' ').collect::<Vec<_>>());
        assert_eq!(run(typed), run(same), "fit {typed}");
    }
    assert_eq!(
        fit(&s.repo, &["diff", "--main", "b.txt"])["files"],
        json!(["b.txt"])
    );
    let commits = fit(&s.repo, &["history", "c.txt"])["commits"].clone();
    assert_eq!(commits.as_array().unwrap().len(), 1);

    // What would seem to say that nothing changed is refused.
    fit_err(&s.repo, &["show", "main", "main~1"], "bad_arguments");
    fit_err(
        &s.repo,
        &["diff", "--main", "b.txt", "main"],
        "bad_arguments",
    );
    fit_err(
        &s.repo,
        &["diff", "main~2", "main~1", "main"],
        "bad_arguments",
    );
    fit_err(&s.repo, &["history", "nothing"], "unknown_revision");
    fit_err(&s.repo, &["diff", "main", "nothing"], "unknown_revision");
    // A commit goes before a file of the same name.
    fit(&s.repo, &["branch", "both", "--from", "main~2"]);
    write(&s.repo, "both", "");
    let all = fit(&s.repo, &["history", "both"])["commits"].clone();
    assert_eq!(all, fit(&s.repo, &["history", "main~2"])["commits"]);

    // The name of a workspace is still one.
    let ws = s.spawn("one");
    write(&ws, "b.txt", "one\n");
    write(&ws, "c.txt", "one\n");
    let changed = fit(&s.repo, &["diff", "one", "b.txt"]);
    assert_eq!(changed["files"], json!(["b.txt"]));
}

#[test]
fn the_advice_on_replacing_a_commit_works() {
    let s = Sandbox::new();
    let first = git(&s.repo, &["rev-parse", "main"]);
    write(&s.repo, "a.txt", "one\n");
    fit(&s.repo, &["commit", "-m", "Wrong"]);
    write(&s.repo, "b.txt", "two\n");
    fit(&s.repo, &["reset", "HEAD~1"]);
    fit(&s.repo, &["undo", "--main"]);
    fit(&s.repo, &["commit", "-m", "Right"]);
    assert_eq!(git(&s.repo, &["rev-parse", "main~1"]), first);
    assert_eq!(git(&s.repo, &["log", "-1", "--format=%s"]), "Right");
    assert_eq!(git(&s.repo, &["show", "main:a.txt"]), "one");
    assert_eq!(git(&s.repo, &["show", "main:b.txt"]), "two");
}

#[test]
fn bisect_keeps_warm_paths_that_a_commit_does_not_ignore() {
    let s = Sandbox::new();
    let good = git(&s.repo, &["rev-parse", "main"]);
    commit(&s.repo, "n.txt", "1\n");
    commit(&s.repo, ".gitignore", "");
    commit(&s.repo, "n.txt", "2\n");
    commit(&s.repo, ".gitignore", "cache/\n");
    let bad = commit(&s.repo, "n.txt", "bad\n");
    commit(&s.repo, "b.txt", "later\n");
    fs::create_dir(s.repo.join("cache")).unwrap();
    write(&s.repo, "cache/tool", "");
    let run = "test -e cache/tool && ! grep -q bad n.txt";
    let args = ["bisect", "--good", &good, "--run", run, "--warm", "cache"];
    assert_eq!(fit(&s.repo, &args)["first_bad"], bad);
}

#[test]
fn git_is_answered_with_the_command_of_fit() {
    let s = Sandbox::new();
    write(&s.repo, "a.txt", "precious\n");
    let out = fit_err(&s.repo, &["git", "-c", "a=b", "reset", "--hard"], "no_git");
    let message = out["error"]["message"].as_str().unwrap();
    assert!(message.contains("fit reset"), "{message}");
    assert_eq!(read(&s.repo, "a.txt"), "precious\n");
}

/// What an error says to do.
fn hint(dir: &Path, args: &[&str], code: &str) -> String {
    let out = fit_err(dir, args, code);
    out["error"]["message"].as_str().unwrap().to_string()
}

#[test]
fn outside_a_workspace_errors_name_what_works() {
    let s = Sandbox::new();
    write(&s.repo, "a.txt", "new\n");
    let start = "to create a workspace: fit spawn <name>";
    for (args, way) in [
        (&["diff"][..], "add --main"),
        (&["undo"], "add --main"),
        (&["checkpoint"], "fit save"),
        (&["land", "-m", "x"], "fit commit -m <message>"),
        (&["sync"], "fit pull"),
        (&["drop"], start),
        (&["conflicts"], start),
        (&["resolve", "--at", "HEAD", "a.txt"], start),
        (&["pick", "HEAD"], start),
        (&["revert", "HEAD"], start),
        (&["restore", "a.txt"], start),
        (&["only", "d"], start),
        (
            &["merge", "HEAD", "--at", "HEAD", "--delete", "a.txt"],
            start,
        ),
    ] {
        let said = hint(&s.repo, args, "no_workspace");
        assert!(said.contains(way), "{args:?}: {said}");
        // There is none that could be named.
        assert!(!said.contains("--workspace"), "{args:?}: {said}");
        let main = said.contains("--main");
        let has_main = ["diff", "undo"].contains(&args[0]);
        assert_eq!(main, has_main, "{args:?}: {said}");
    }
    // What it says is true.
    for args in [
        &["diff", "--main"][..],
        &["log", "--main"],
        &["save"],
        &["undo", "--main"],
    ] {
        fit(&s.repo, args);
    }

    s.spawn("one");
    let out = fit_err(&s.repo, &["drop"], "no_workspace");
    let said = out["error"]["message"].as_str().unwrap();
    assert!(said.ends_with("add --workspace <name>: one"), "{said}");
    assert_eq!(out["error"]["details"]["workspaces"], json!(["one"]));
    let said = hint(
        &s.repo,
        &["drop", "--workspace", "two"],
        "unknown_workspace",
    );
    assert!(said.ends_with("known are: one"), "{said}");
}

#[test]
fn in_a_working_tree_that_git_made_errors_say_where_to_go() {
    let s = Sandbox::new();
    let other = s.repo.with_file_name("other");
    git(
        &s.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            other.to_str().unwrap(),
        ],
    );
    let root = os::real(&s.repo);
    // Not that `--main` is about the files here.
    let said = hint(&other, &["diff"], "no_workspace");
    let main = format!("for the main working tree at {root}, add --main");
    assert!(said.contains(&main), "{said}");
    let said = hint(&other, &["checkpoint"], "no_workspace");
    assert!(!said.contains("fit save"), "{said}");
    let said = hint(&other, &["save"], "no_workspace");
    assert!(said.contains(&root), "{said}");
    assert!(!said.contains("--workspace"), "{said}");

    // A bare repository has no main working tree.
    let hub = s.repo.with_file_name("hub.git");
    let (from, to) = (s.repo.to_str().unwrap(), hub.to_str().unwrap());
    git(&s.repo, &["clone", "-q", "--bare", from, to]);
    let tree = s.repo.with_file_name("tree");
    git(
        &hub,
        &["worktree", "add", "-q", "-b", "x", tree.to_str().unwrap()],
    );
    let said = hint(&tree, &["diff"], "no_workspace");
    assert!(!said.contains("--main"), "{said}");
    let said = hint(&tree, &["diff", "--main"], "no_main_tree");
    assert!(said.contains("bare"), "{said}");
}

#[test]
fn without_commits_errors_say_how_to_make_the_first_one() {
    let tmp = TempDir::new().unwrap();
    git(tmp.path(), &["init", "-q"]);
    write(tmp.path(), "a.txt", "a\n");
    for (args, code) in [
        (&["diff"][..], "no_workspace"),
        (&["diff", "--main"], "no_main_tree"),
        (&["save"], "no_main_tree"),
    ] {
        let said = hint(tmp.path(), args, code);
        assert!(
            said.ends_with("to make the first one: fit init"),
            "{args:?}: {said}"
        );
    }
    fit(tmp.path(), &["init"]);
    fit(tmp.path(), &["save"]);
}

#[test]
fn without_a_branch_errors_name_the_option_that_is_missing() {
    let s = Sandbox::new();
    git(&s.repo, &["switch", "-q", "--detach"]);
    for (args, way) in [
        (&["start", "x"][..], "--from <commit>"),
        (&["branch", "x"], "--from <commit>"),
        (&["spawn", "x"], "--onto <branch>"),
        (&["tag", "x"], "--at <commit>"),
        (&["merge", "main"], "--into <branch>"),
        (&["reset", "HEAD"], "--branch <branch>"),
        (&["push"], "name a branch"),
        (&["moves"], "name a branch"),
    ] {
        let said = hint(&s.repo, args, "no_branch");
        assert!(said.ends_with(way), "{args:?}: {said}");
    }
    fit(&s.repo, &["start", "x", "--from", "HEAD"]);
    fit(&s.repo, &["branch", "y", "--from", "HEAD"]);
    fit(&s.repo, &["tag", "z", "--at", "HEAD"]);
    fit(&s.repo, &["merge", "main", "--into", "y"]);
    fit(&s.repo, &["reset", "HEAD", "--branch", "y"]);
}

#[test]
fn commands_to_run_next_work_where_they_were_suggested() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    commit(&s.repo, "a.txt", "theirs\n");
    write(&ws, "a.txt", "mine\n");
    for args in [
        &["sync"][..],
        &["land", "-m", "x"],
        &["land", "-m", "x", "--verify", "true"],
    ] {
        let said = hint(&ws, args, "conflict");
        assert!(said.ends_with("(see `fit conflicts`)"), "{said}");
        let outside = [args, &["--workspace", "one"]].concat();
        let said = hint(&s.repo, &outside, "conflict");
        let there = "(see `fit conflicts --workspace one`)";
        assert!(said.ends_with(there), "{said}");
    }
    let show = |dir: &Path, more: &[&str]| {
        let args = [&["conflicts"], more].concat();
        let out = command(dir, &args).output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let named = ["--workspace", "one"];
    assert!(show(&ws, &[]).contains("then: fit resolve --at "));
    assert!(show(&s.repo, &named).contains("then: fit resolve --workspace one --at "));

    let verified = ["land", "-m", "x", "--verified", "--workspace", "one"];
    let said = hint(&s.repo, &verified, "not_verified");
    assert!(said.contains("fit sync --workspace one"), "{said}");

    fs::remove_dir_all(&ws).unwrap();
    let said = hint(&s.repo, &["checkpoint", "-w", "one"], "workspace_missing");
    assert!(said.ends_with("fit drop --workspace one"), "{said}");
    fit(&s.repo, &["drop", "--workspace", "one"]);

    // Nothing to get a branch from.
    let said = hint(&s.repo, &["switch", "x"], "unknown_branch");
    assert!(!said.contains("fit pull"), "{said}");
}

#[test]
fn the_main_working_tree_can_be_committed() {
    let s = Sandbox::new();
    let before = git(&s.repo, &["rev-parse", "main"]);
    write(&s.repo, "a.txt", "new\n");
    write(&s.repo, "c.txt", "c\n");
    fs::remove_file(s.repo.join("b.txt")).unwrap();
    let out = fit(&s.repo, &["commit", "-m", "All of it"]);
    assert_eq!(out["files"], json!(["a.txt", "b.txt", "c.txt"]));
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), out["commit"]);
    assert_eq!(git(&s.repo, &["rev-parse", "main~1"]), before);
    assert_eq!(
        git(&s.repo, &["log", "-1", "--format=%an %s"]),
        "Tester All of it"
    );
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");
    let again = fit(&s.repo, &["commit", "-m", "Nothing"]);
    assert_eq!(again["created"], false);

    write(&s.repo, ".env", "KEY=1\n");
    fit_err(&s.repo, &["commit", "-m", "Oops"], "likely_secrets");
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "?? .env");
    fit(&s.repo, &["commit", "-m", "On purpose", "--allow-secrets"]);
    let ws = s.spawn("one");
    fit_err(&ws, &["commit", "-m", "x"], "in_workspace");
}

#[test]
fn hooks_have_a_say_in_commits() {
    let s = Sandbox::new();
    let before = git(&s.repo, &["rev-parse", "main"]);
    hook(&s.repo, "pre-commit", "echo no tabs >&2; exit 1");
    write(&s.repo, "a.txt", "new\n");
    let out = fit_err(&s.repo, &["commit", "-m", "x"], "hook_failed");
    assert!(
        out["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no tabs")
    );
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), before);
    // One that formats, and one that adds to the message.
    hook(
        &s.repo,
        "pre-commit",
        "echo formatted > a.txt && git add a.txt",
    );
    hook(&s.repo, "commit-msg", "echo 'Ticket: 7' >> \"$1\"");
    fit(&s.repo, &["commit", "-m", "x"]);
    assert_eq!(git(&s.repo, &["show", "main:a.txt"]), "formatted");
    assert_eq!(git(&s.repo, &["log", "-1", "--format=%B"]), "x\nTicket: 7");
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");
}

#[test]
fn a_hook_that_cannot_run_afterwards_changes_nothing() {
    let s = Sandbox::new();
    for name in ["post-merge", "post-commit", "post-checkout"] {
        let file = s.repo.join(".git/hooks").join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "#!/no/such/program\n").unwrap();
        os::make_runnable(&file);
    }
    let ws = s.spawn("one");
    for verify in [&[][..], &["--verify", "true"]] {
        write(&ws, "n.txt", &format!("{}\n", verify.len()));
        let out = fit(&ws, &[&["land", "-m", "x"], verify].concat());
        assert_eq!(out["landed"], true);
        assert_eq!(out["warning"], Value::Null);
        assert_eq!(git(&s.repo, &["rev-parse", "main"]), out["commit"]);
        assert_eq!(fit(&ws, &["status"])["behind"], 0);
    }
    write(&s.repo, "a.txt", "new\n");
    assert_eq!(fit(&s.repo, &["commit", "-m", "x"])["created"], true);
    fit(&s.repo, &["branch", "side"]);
    fit(&s.repo, &["switch", "side"]);
    let out = command(&s.repo, &["switch", "main"]).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    // On Windows it is `sh` that finds out.
    let why = ["warning: could not run the hook", "bad interpreter"];
    assert!(why.iter().any(|w| said.contains(w)), "{said}");
}

#[test]
fn hooks_have_a_say_in_landings() {
    for verify in [&[][..], &["--verify", "true"]] {
        let s = Sandbox::new();
        let ws = s.spawn("one");
        let land = |more: &[&'static str]| [&["land", "-m", "x"], verify, more].concat();
        let before = git(&s.repo, &["rev-parse", "main"]);

        // It sees new files as staged, and nothing of what others landed.
        commit(&s.repo, "other.txt", "secret\n");
        let moved = git(&s.repo, &["rev-parse", "main"]);
        assert_ne!(before, moved);
        hook(
            &s.repo,
            "pre-commit",
            "git diff --cached --name-only >&2; ! git diff --cached | grep -q secret",
        );
        write(&ws, "new.txt", "secret\n");
        let out = fit_err(&ws, &land(&[]), "hook_failed");
        let said = out["error"]["message"].as_str().unwrap();
        assert!(said.contains("nothing was landed"), "{said}");
        assert!(said.ends_with("\nnew.txt"), "{said}");
        assert_eq!(git(&s.repo, &["rev-parse", "main"]), moved);
        assert_eq!(read(&ws, "new.txt"), "secret\n");
        // The agent's own staging area is as it was.
        assert_eq!(git(&ws, &["diff", "--cached", "--name-only"]), "");
        write(&ws, "new.txt", "fine\n");
        fit(&ws, &land(&[]));

        // One that formats, and one that adds to the message.
        hook(
            &s.repo,
            "pre-commit",
            "echo formatted > a.txt; git add a.txt",
        );
        hook(&s.repo, "commit-msg", "echo 'Ticket: 7' >> \"$1\"");
        write(&ws, "a.txt", "new\n");
        fit(&ws, &land(&[]));
        assert_eq!(git(&s.repo, &["show", "main:a.txt"]), "formatted");
        assert_eq!(git(&s.repo, &["log", "-1", "--format=%B"]), "x\nTicket: 7");
        assert_eq!(read(&ws, "a.txt"), "formatted\n");

        // One that never agrees with itself.
        hook(&s.repo, "pre-commit", "echo more >> a.txt");
        write(&ws, "b.txt", "new\n");
        let out = fit_err(&ws, &land(&[]), "changed_during_hooks");
        assert_eq!(out["error"]["details"]["files"], json!(["a.txt"]));
        fit(&ws, &land(&["--no-hooks"]));
        assert_eq!(git(&s.repo, &["log", "-1", "--format=%B"]), "x");

        // Without changes there is nothing to ask about.
        hook(&s.repo, "pre-commit", "exit 1");
        assert_eq!(fit(&ws, &land(&[]))["landed"], false);
    }
}

#[test]
fn commits_can_be_signed_off() {
    let line = "Signed-off-by: Tester <tester@example.com>";
    for verify in [&["--no-verify"][..], &["--verify", "true"]] {
        let s = Sandbox::new();
        let ws = s.spawn("one");
        let message = |rev: &str| git(&s.repo, &["log", "-1", "--format=%B", rev]);
        let land = |message: &'static str, more: &[&'static str]| {
            write(&ws, "a.txt", &format!("{message} {more:?}\n"));
            fit(&ws, &[&["land", "-m", message], verify, more].concat())
        };
        land("x", &[]);
        assert_eq!(message("main"), "x");
        land("x", &["-s"]);
        assert_eq!(message("main"), format!("x\n\n{line}"));
        land("x\n\nRefs: #7", &["--signoff"]);
        assert_eq!(message("main"), format!("x\n\nRefs: #7\n{line}"));

        // For every commit, but for those where it is not wanted.
        fit(&s.repo, &["config", "fit.signoff", "true"]);
        land("y", &[]);
        assert_eq!(message("main"), format!("y\n\n{line}"));
        land("y", &["--no-signoff"]);
        assert_eq!(message("main"), "y");
        land(
            "z\n\nSigned-off-by: Tester <tester@example.com>",
            &["--signoff"],
        );
        assert_eq!(message("main"), format!("z\n\n{line}"));

        fit(&s.repo, &["config", "fit.signoff", "maybe"]);
        write(&ws, "a.txt", "new\n");
        fit_err(&ws, &["land", "-m", "x"], "bad_setting");
    }

    let s = Sandbox::new();
    let message = |rev: &str| git(&s.repo, &["log", "-1", "--format=%B", rev]);
    write(&s.repo, "a.txt", "new\n");
    fit(&s.repo, &["commit", "-s", "-m", "x"]);
    assert_eq!(message("main"), format!("x\n\n{line}"));
    fit(&s.repo, &["branch", "other", "--from", "main~1"]);
    git(&s.repo, &["switch", "-q", "other"]);
    commit(&s.repo, "b.txt", "new\n");
    fit(&s.repo, &["merge", "main", "--signoff"]);
    assert_eq!(
        message("other"),
        format!("Merge branch 'main' into other\n\n{line}")
    );
    let new = s.repo.with_file_name("new");
    fit(&s.repo, &["init", new.to_str().unwrap(), "-s"]);
    assert_eq!(
        git(&new, &["log", "-1", "--format=%B"]),
        format!("Initial commit\n\n{line}")
    );
}

#[test]
fn hooks_see_the_line_that_signs_off() {
    for verify in ["--no-verify", "--verify=true"] {
        let s = Sandbox::new();
        let ws = s.spawn("one");
        hook(
            &s.repo,
            "commit-msg",
            "grep -q '^Signed-off-by: ' \"$1\" || { echo sign it off >&2; exit 1; }",
        );
        write(&ws, "a.txt", "new\n");
        write(&s.repo, "b.txt", "new\n");
        let land = ["land", verify, "-m", "x"];
        let commit = ["commit", "-m", "x"];
        for (dir, args) in [(&ws, &land[..]), (&s.repo, &commit)] {
            let out = fit_err(dir, args, "hook_failed");
            let said = out["error"]["message"].as_str().unwrap();
            assert!(said.contains("sign it off"), "{said}");
            fit(dir, &[args, &["-s"]].concat());
        }
        // They have the last word on the message, as with git.
        hook(
            &s.repo,
            "prepare-commit-msg",
            "echo \"$2\" > told; echo 'Ticket: 7' >> \"$1\"",
        );
        write(&s.repo, ".gitignore", "cache/\ntold\n");
        fit(&s.repo, &["commit", "-s", "-m", "y"]);
        fit(&ws, &["sync"]);
        write(&ws, "a.txt", "newer\n");
        fit(&ws, &[&land[..], &["-s"]].concat());
        assert_eq!(
            git(&s.repo, &["log", "-1", "--format=%B"]),
            "x\n\nSigned-off-by: Tester <tester@example.com>\nTicket: 7"
        );
        assert_eq!(read(&ws, "told"), "message\n");
    }
}

#[test]
fn a_commit_needs_a_message() {
    let s = Sandbox::new();
    let before = git(&s.repo, &["rev-parse", "main"]);
    write(&s.repo, "a.txt", "new\n");
    for args in [&["commit", "-m", " "][..], &["commit", "-s", "-m", ""]] {
        fit_err(&s.repo, args, "empty_message");
    }
    hook(&s.repo, "commit-msg", ": > \"$1\"");
    fit_err(&s.repo, &["commit", "-m", "x"], "empty_message");
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), before);
}

#[test]
fn landing_finds_hooks_that_only_the_main_working_tree_has() {
    let s = Sandbox::new();
    git(&s.repo, &["config", "core.hooksPath", "cache/hooks"]);
    hook(&s.repo, "pre-commit", "pwd >&2; exit 1");
    fs::create_dir(s.repo.join("cache")).unwrap();
    fs::rename(s.repo.join(".git/hooks"), s.repo.join("cache/hooks")).unwrap();
    let ws = s.spawn("one");
    write(&ws, "a.txt", "new\n");
    let out = fit_err(&ws, &["land", "-m", "x"], "hook_failed");
    let said = out["error"]["message"].as_str().unwrap();
    assert!(said.trim_end().ends_with("/one"), "{said}");
}

#[test]
fn a_branch_can_go_back_and_return() {
    let s = Sandbox::new();
    let old = git(&s.repo, &["rev-parse", "main"]);
    let new = commit(&s.repo, "a.txt", "new\n");
    write(&s.repo, "b.txt", "edited\n");
    let out = fit(&s.repo, &["reset", "main~1"]);
    assert_eq!((&out["from"], &out["commit"]), (&json!(new), &json!(old)));
    assert_eq!(out["commits_left"], 1);
    assert_eq!(read(&s.repo, "a.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n");
    assert_eq!(read(&s.repo, "b.txt"), "edited\n", "it is not affected");
    assert_eq!(git(&s.repo, &["status", "--porcelain"]), " M b.txt");

    // The lost commit is still known.
    let moves = fit(&s.repo, &["moves"]);
    let lost = &moves["moves"][1];
    assert_eq!(
        (&lost["commit"], &lost["subject"]),
        (&json!(new), &json!("Change a.txt"))
    );
    fit(&s.repo, &["reset", &new]);
    assert_eq!(read(&s.repo, "a.txt"), "new\n");

    // An edit that would be overwritten stops it.
    write(&s.repo, "a.txt", "precious\n");
    fit_err(&s.repo, &["reset", "main~1"], "target_busy");
    assert_eq!(read(&s.repo, "a.txt"), "precious\n");
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), new);

    // A branch that is not checked out.
    git(&s.repo, &["branch", "side"]);
    fit(&s.repo, &["reset", &old, "--branch", "side"]);
    assert_eq!(git(&s.repo, &["rev-parse", "side"]), old);
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), new);
}

#[test]
fn what_git_left_unfinished_can_be_given_up() {
    let s = Sandbox::new();
    git(&s.repo, &["switch", "-q", "-c", "side"]);
    commit(&s.repo, "a.txt", "side\n");
    git(&s.repo, &["switch", "-q", "main"]);
    let main = commit(&s.repo, "a.txt", "main\n");
    let stuck = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&s.repo)
            .args(args)
            .output();
        assert!(!out.unwrap().status.success(), "{args:?} should conflict");
    };
    let clean = |branch: &str, content: &str| {
        assert_eq!(git(&s.repo, &["branch", "--show-current"]), branch);
        assert_eq!(git(&s.repo, &["status", "--porcelain"]), "");
        assert!(!git(&s.repo, &["status"]).contains("in progress"));
        assert_eq!(read(&s.repo, "a.txt"), content);
    };
    fit_err(&s.repo, &["abort"], "nothing_in_progress");
    stuck(&["merge", "side"]);
    fit_err(&s.repo, &["commit", "-m", "x"], "in_progress");
    write(&s.repo, "a.txt", "half merged\n");
    assert_eq!(fit(&s.repo, &["abort"])["aborted"], "merge");
    clean("main", "main\n");
    fit(&s.repo, &["undo", "--main"]);
    assert_eq!(read(&s.repo, "a.txt"), "half merged\n");
    git(&s.repo, &["checkout", "-q", "a.txt"]);

    stuck(&["cherry-pick", "side"]);
    assert_eq!(fit(&s.repo, &["abort"])["aborted"], "cherry-pick");
    clean("main", "main\n");

    git(&s.repo, &["switch", "-q", "side"]);
    stuck(&["rebase", "main"]);
    assert_eq!(fit(&s.repo, &["abort"])["aborted"], "rebase");
    clean("side", "side\n");
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), main);
}

#[test]
fn giving_up_a_merge_keeps_what_was_there_before_it() {
    let s = Sandbox::new();
    git(&s.repo, &["switch", "-q", "-c", "side"]);
    commit(&s.repo, "new.txt", "new\n");
    commit(&s.repo, "a.txt", "side\n");
    git(&s.repo, &["switch", "-q", "main"]);
    commit(&s.repo, "a.txt", "older\n");
    let main = commit(&s.repo, "a.txt", "main\n");
    // One that fit does not look after, so nothing there is saved first.
    let other = s.repo.with_file_name("other");
    let shown = other.to_str().unwrap();
    git(&s.repo, &["worktree", "add", "-q", "-b", "other", shown]);
    let stuck = |dir: &Path, args: &[&str]| {
        let mut cmd = Command::new("git");
        let out = cmd.arg("-C").arg(dir).args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?} should conflict");
    };

    for dir in [&s.repo, &other] {
        // With two commits, the first has been picked when the second conflicts.
        for args in [
            &["merge", "side"][..],
            &["cherry-pick", "side~1", "side"],
            &["revert", "HEAD~1"],
        ] {
            write(dir, "b.txt", "precious\n");
            stuck(dir, args);
            let brought = dir.join("new.txt").exists();
            assert_eq!(brought, args[0] != "revert", "{args:?}");
            assert_eq!(fit(dir, &["abort"])["commit"], main);
            assert!(!dir.join("new.txt").exists());
            assert_eq!(git(dir, &["rev-parse", "HEAD"]), main);
            assert_eq!(read(dir, "b.txt"), "precious\n");
            assert_eq!(read(dir, "a.txt"), "main\n");
            assert_eq!(git(dir, &["status", "--porcelain"]), " M b.txt");
            fit_err(dir, &["abort"], "nothing_in_progress");
        }
    }

    // What the merge brought was edited since, and nobody has saved that.
    stuck(&other, &["merge", "side"]);
    write(&other, "new.txt", "edited\n");
    fit_err(&other, &["abort"], "target_busy");
    assert_eq!(read(&other, "new.txt"), "edited\n");
    assert_eq!(fit(&other, &["status"])["in_progress"], "merge");
}

#[test]
fn files_and_lines_can_be_found() {
    let s = Sandbox::new();
    fs::create_dir(s.repo.join("src")).unwrap();
    let old = commit(&s.repo, "src/x.rs", "fn one() {}\nfn two() {}\n");
    write(&s.repo, "src/x.rs", "fn one() {}\nfn Three() {}\n");
    write(&s.repo, "src/new.rs", "fn new() {}\n");
    fs::create_dir(s.repo.join("cache")).unwrap();
    write(&s.repo, "cache/x", "fn ignored() {}\n");
    fs::write(s.repo.join("bin"), b"fn \0 binary").unwrap();

    let names = |args: &[&str]| fit(&s.repo, args)["files"].clone();
    assert_eq!(names(&["files", "src"]), json!(["src/new.rs", "src/x.rs"]));
    assert_eq!(names(&["files", "src/", "--at", &old]), json!(["src/x.rs"]));
    fit_err(&s.repo, &["files", "nowhere"], "unknown_file");

    let found = |args: &[&str]| -> Vec<String> {
        let out = fit(&s.repo, args);
        let all = out["matches"].as_array().unwrap().iter();
        all.map(|m| format!("{}:{}", m["path"].as_str().unwrap(), m["line"]))
            .collect()
    };
    assert_eq!(
        found(&["grep", "^fn (new|three)", "-i"]),
        ["src/new.rs:1", "src/x.rs:2"]
    );
    assert_eq!(found(&["grep", "^fn (new|three)"]), ["src/new.rs:1"]);
    assert_eq!(found(&["grep", "two", "--at", &old]), ["src/x.rs:2"]);
    assert!(found(&["grep", "two"]).is_empty());
    assert_eq!(
        names(&["grep", "fn", "-l", "src/x.rs"]),
        json!(["src/x.rs"])
    );
    fit_err(&s.repo, &["grep", "("], "bad_arguments");

    write(&s.repo, "many", &"same\n".repeat(300));
    let out = fit(&s.repo, &["grep", "same"]);
    assert_eq!(
        (&out["count"], &out["truncated"]),
        (&json!(300), &json!(true))
    );
    assert_eq!(out["matches"].as_array().unwrap().len(), 200);
}

#[test]
fn lines_around_matches_can_be_seen_and_matches_counted() {
    let s = Sandbox::new();
    write(&s.repo, "x", "1\n2 hit\n3\n4\n5\n6\n7 hit\n8 hit\n9\n");
    write(&s.repo, "y", "hit\n");
    let text = |line: &str| {
        let args: Vec<&str> = line.split(' ').collect();
        let out = command(&s.repo, &args).output().unwrap();
        assert!(out.status.success(), "fit {line}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    // Lines between matches are shown once, and a gap is marked.
    assert_eq!(
        text("grep -C1 hit"),
        "x-1-1\nx:2:2 hit\nx-3-3\n--\nx-6-6\nx:7:7 hit\nx:8:8 hit\nx-9-9\n--\ny:1:hit\n"
    );
    assert_eq!(text("grep -A 1 2 x"), "x:2:2 hit\nx-3-3\n");
    assert_eq!(text("grep -B 1 2 x"), "x-1-1\nx:2:2 hit\n");
    assert_eq!(text("grep -A 1 1 x"), "x:1:1\nx-2-2 hit\n");
    // The option for one side goes before the one for both.
    assert_eq!(text("grep -C 1 -A 0 2 x"), "x-1-1\nx:2:2 hit\n");
    assert_eq!(text("grep -c hit"), "x:3\ny:1\n");
    assert_eq!(text("grep hit y"), "y:1:hit\n");

    let out = fit(&s.repo, &["grep", "-A1", "2", "x"]);
    assert_eq!(out["count"], 1);
    assert_eq!(
        out["matches"],
        json!([
            { "path": "x", "line": 2, "text": "2 hit", "match": true },
            { "path": "x", "line": 3, "text": "3", "match": false },
        ])
    );
    let out = fit(&s.repo, &["grep", "-c", "hit"]);
    assert_eq!(out["count"], 4);
    assert_eq!(out["files"][0], json!({ "path": "x", "count": 3 }));

    // The limit is about all lines, and what was left out are matches.
    write(&s.repo, "z", &"same\nother\n".repeat(150));
    let out = fit(&s.repo, &["grep", "-A1", "same", "z"]);
    assert_eq!(out["matches"].as_array().unwrap().len(), 200);
    assert_eq!(
        (&out["count"], &out["truncated"]),
        (&json!(150), &json!(true))
    );
}

/// Old tools wrote directories with permissions, as in `40755`.
#[test]
fn directories_with_permissions_are_directories() {
    let s = Sandbox::new();
    fs::create_dir(s.repo.join("src")).unwrap();
    commit(&s.repo, "src/x.rs", "fn one() {}\n");
    let hex = git(&s.repo, &["rev-parse", "HEAD:src"]);
    let mut tree = b"40755 src\0".to_vec();
    tree.extend(
        (0..40)
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()),
    );
    fs::write(s.repo.join(".git/old"), tree).unwrap();
    let args = "hash-object -t tree --literally -w .git/old";
    let tree = git(&s.repo, &args.split(' ').collect::<Vec<_>>());
    let old = git(&s.repo, &["commit-tree", "-m", "Old", &tree]);

    for args in [
        &["files", "--at", &old][..],
        &["files", "src", "--at", &old],
    ] {
        assert_eq!(fit(&s.repo, args)["files"], json!(["src/x.rs"]));
    }
}

#[test]
fn any_file_of_a_commit_can_be_written() {
    let s = Sandbox::new();
    fs::write(s.repo.join("bin"), [0, 255, 10, 13]).unwrap();
    git(&s.repo, &["add", "bin"]);
    git(&s.repo, &["commit", "-q", "-m", "bin"]);
    let to = s.repo.with_file_name("copy");
    let to_text = to.to_str().unwrap();
    fit(&s.repo, &["show", "main:bin", "--output", to_text]);
    assert_eq!(fs::read(&to).unwrap(), [0, 255, 10, 13]);
    // What is there already could be precious.
    fit_err(
        &s.repo,
        &["show", "main:a.txt", "--output", to_text],
        "not_written",
    );
    assert_eq!(fs::read(&to).unwrap(), [0, 255, 10, 13]);
}

#[test]
fn directories_of_a_workspace_can_be_chosen_later() {
    let s = Sandbox::new();
    for dir in ["one", "two", "three"] {
        fs::create_dir(s.repo.join(dir)).unwrap();
        write(&s.repo, &format!("{dir}/f"), dir);
        write(&s.repo, &format!("{dir}/g"), dir);
    }
    git(&s.repo, &["add", "."]);
    git(&s.repo, &["commit", "-q", "-m", "dirs"]);
    let out = fit(&s.repo, &["spawn", "part", "--only", "one"]);
    let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
    assert!(!ws.join("two").exists());

    fit(&ws, &["only", "two"]);
    assert_eq!(read(&ws, "two/f"), "two");
    assert!(!ws.join("three").exists());
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");

    // What was edited stays, and is not lost from the next checkpoint.
    write(&ws, "two/f", "edited");
    let out = fit(&ws, &["only", "--remove", "two"]);
    assert_eq!(out["only"], json!(["one"]));
    assert_eq!(read(&ws, "two/f"), "edited");
    assert!(!ws.join("two/g").exists());
    let landed = fit(&ws, &["land", "-m", "edit"])["commit"].clone();
    let files = git(
        &s.repo,
        &["show", "--format=", "--name-only", landed.as_str().unwrap()],
    );
    assert_eq!(files, "two/f");
    // Files that are left out are not taken for deleted.
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    write(&ws, "one/f", "more");
    let landed = fit(&ws, &["land", "-m", "more"])["commit"].clone();
    let files = git(
        &s.repo,
        &["show", "--format=", "--name-only", landed.as_str().unwrap()],
    );
    assert_eq!(files, "one/f");

    let out = fit(&ws, &["only", "--all"]);
    assert_eq!(out["only"], Value::Null);
    assert_eq!(
        (read(&ws, "three/f"), read(&ws, "two/g")),
        ("three".into(), "two".into())
    );
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    fit_err(&s.repo, &["only", "one"], "no_workspace");
}

#[test]
fn packing_loses_nothing() {
    let s = Sandbox::new();
    let ws = s.spawn("one");
    write(&ws, "a.txt", "precious\n");
    let saved = fit(&ws, &["checkpoint"])["checkpoint"]["id"].clone();
    // In no branch, tag or reflog.
    let loose = s.repo.with_file_name("loose");
    fs::write(&loose, "unreachable\n").unwrap();
    let lost = git(&s.repo, &["hash-object", "-w", loose.to_str().unwrap()]);
    let objects = |r: &Path| git(r, &["cat-file", "--batch-all-objects", "--batch-check"]);
    let before = objects(&s.repo);

    let out = fit(&s.repo, &["gc"]);
    assert!(out["packed"].as_u64().unwrap() > 5, "{out}");
    assert_eq!(objects(&s.repo), before);
    assert!(git(&s.repo, &["count-objects"]).starts_with("0 objects"));
    assert_eq!(git(&s.repo, &["cat-file", "-p", &lost]), "unreachable");
    git(&s.repo, &["fsck", "--strict"]);
    fit(&ws, &["undo", "--to", saved.as_str().unwrap()]);
    fit(&ws, &["land", "-m", "still works"]);
    fit(&s.repo, &["gc"]);
    assert_eq!(fit(&s.repo, &["gc"])["packed"], 0);
}

#[test]
fn landing_packs_when_there_is_much() {
    let s = Sandbox::new();
    git(&s.repo, &["config", "gc.auto", "1"]);
    // Enough that one is in the directory that is looked at. The ids are always the same.
    let many = s.repo.with_file_name("many");
    fs::create_dir(&many).unwrap();
    let names: Vec<String> = (0..2000)
        .map(|i| {
            write(&many, &i.to_string(), &format!("content {i}\n"));
            many.join(i.to_string()).to_str().unwrap().into()
        })
        .collect();
    // Windows takes no longer lines.
    for some in names.chunks(200) {
        let mut args = vec!["hash-object", "-w"];
        args.extend(some.iter().map(String::as_str));
        git(&s.repo, &args);
    }
    let sample = s.repo.join(".git/objects/17");
    assert!(fs::read_dir(&sample).unwrap().count() > 0);
    let ws = s.spawn("one");
    write(&ws, "a.txt", "x\n");
    fit(&ws, &["land", "-m", "x"]);
    for _ in 0..600 {
        if git(&s.repo, &["count-objects"]).starts_with("0 objects") {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("nothing was packed");
}

#[test]
fn a_remote_branch_is_replaced_only_as_it_was_seen() {
    let s = Sandbox::new();
    let hub = s.hub();
    let base = git(&s.repo, &["rev-parse", "main"]);
    let first = commit(&s.repo, "a.txt", "first\n");
    fit(&s.repo, &["push", "main"]);
    fit(&s.repo, &["reset", &base]);
    let second = commit(&s.repo, "a.txt", "second\n");
    fit_err(&s.repo, &["push", "main"], "behind_remote");
    fit_err(
        &s.repo,
        &["push", "main", "--replacing", &base],
        "push_rejected",
    );
    assert_eq!(git(&hub, &["rev-parse", "main"]), first);
    let out = fit(&s.repo, &["push", "main", "--replacing", &first]);
    assert_eq!(out["replaced"], first);
    assert_eq!(git(&hub, &["rev-parse", "main"]), second);
}

#[test]
fn status_sees_what_is_staged_also_where_the_files_are_as_committed() {
    let s = Sandbox::new();
    let changes = || fit(&s.repo, &["status"])["changes"].clone();
    let one = |path: &str, status: &str| json!([{ "path": path, "status": status }]);
    commit(&s.repo, "c.txt", "c\n");
    assert_eq!(changes(), json!([]));

    // Staged, and then put back in the working tree.
    write(&s.repo, "c.txt", "staged\n");
    git(&s.repo, &["add", "c.txt"]);
    write(&s.repo, "c.txt", "c\n");
    assert_eq!(changes(), one("c.txt", "modified"));
    // Git now notes the tree of what is staged in the index, which is not the commit's.
    git(&s.repo, &["write-tree"]);
    assert_eq!(changes(), one("c.txt", "modified"));
    git(&s.repo, &["reset", "-q", "--hard"]);
    assert_eq!(changes(), json!([]));

    // The branch moved, and the index did not.
    git(&s.repo, &["reset", "-q", "--soft", "HEAD~1"]);
    assert_eq!(changes(), one("c.txt", "added"));
    git(&s.repo, &["reset", "-q", "--hard"]);

    write(&s.repo, "new.txt", "new\n");
    git(&s.repo, &["add", "-N", "new.txt"]);
    assert_eq!(changes(), one("new.txt", "added"));

    // No commit ever had it, so nothing is deleted.
    git(&s.repo, &["add", "new.txt"]);
    fs::remove_file(s.repo.join("new.txt")).unwrap();
    assert_eq!(changes(), json!([]));
}

#[test]
fn a_path_that_is_there_is_no_pattern() {
    let s = Sandbox::new();
    for dir in ["app/[id]", "app/i", "x[1]", "xa"] {
        fs::create_dir_all(s.repo.join(dir)).unwrap();
    }
    let files = ["app/[id]/page.tsx", "app/i/page.tsx", "x[1]/f", "xa/f"];
    for file in files {
        commit(&s.repo, file, "one\n");
    }
    let ws = s.spawn("one");
    for file in files {
        write(&ws, file, "two\n");
    }
    let differ = |path: &[&str]| fit(&ws, &[&["diff"], path].concat())["files"].clone();
    assert_eq!(differ(&["--path", files[0]]), json!([files[0]]));
    assert_eq!(differ(&["--path", "app/[id]"]), json!([files[0]]));
    assert_eq!(differ(&["--path", "./app/[id]/"]), json!([files[0]]));
    let two = ["--path", "x[1]", "--path", "app/[id]"];
    assert_eq!(differ(&two), json!([files[0], files[2]]));
    // What is not there can still be one.
    assert_eq!(
        differ(&["--path", "app/*.tsx"]),
        json!([files[0], files[1]])
    );
    assert_eq!(differ(&["--path", "x?/f"]), json!([files[3]]));

    // Nothing lands that was not asked for.
    let landed = fit(&ws, &["land", "-m", "a page", "--path", files[0]]);
    assert_eq!(landed["unlanded_files"], json!(files[1..]));
    let shown = fit(&s.repo, &["show", "main"]);
    let changed = json!([{ "path": files[0], "status": "modified" }]);
    assert_eq!(shown["commit"]["files"], changed);
    fit(&ws, &["land", "-m", "a directory", "--path", "x[1]"]);
    let shown = fit(&s.repo, &["show", "main", "--path", "x[1]"]);
    let changed = json!([{ "path": files[2], "status": "modified" }]);
    assert_eq!(shown["commit"]["files"], changed);

    let commits = |path: &str| {
        let found = fit(&s.repo, &["history", "--path", path]);
        found["commits"].as_array().unwrap().len()
    };
    for path in [files[0], "app/[id]", "app/[id]/", "x[1]"] {
        assert_eq!(commits(path), 2, "{path}");
    }
    assert_eq!(commits("app/i"), 1);
    assert_eq!(commits("app/*.tsx"), 3);
}

#[test]
fn a_file_is_found_whatever_the_commit_and_the_file_are_called() {
    let s = Sandbox::new();
    commit(&s.repo, "a}b.txt", "braces\n");
    git(&s.repo, &["commit", "-q", "--allow-empty", "-m", "fix: x"]);
    for (i, what) in [
        "HEAD:a}b.txt",
        "HEAD^{/fix: x}:a}b.txt",
        "HEAD^{commit}:a}b.txt",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(fit(&s.repo, &["show", what])["content"], "braces\n");
        let out = s.repo.with_file_name(format!("out{i}"));
        fit(&s.repo, &["show", what, "--output", out.to_str().unwrap()]);
        assert_eq!(fs::read_to_string(out).unwrap(), "braces\n");
    }
    assert_eq!(
        fit(&s.repo, &["show", "HEAD^{/fix: x}"])["commit"]["message"],
        "fix: x"
    );
    fit_err(&s.repo, &["show", "HEAD^{/none: x}"], "unknown_revision");
    fit_err(&s.repo, &["show", ":a}b.txt"], "unknown_revision");
}

#[test]
fn arguments_in_any_language_are_refused_without_a_crash() {
    let s = Sandbox::new();
    for args in [&["status", "a", "é"][..], &["moves", "main", "é"]] {
        assert_ne!(raw(&s.repo, args).0, 101, "{args:?}");
    }
    for date in ["2026-01-01 1 é", "2026-01-01 1 +é"] {
        fit_err(&s.repo, &["history", "--since", date], "bad_arguments");
    }
}

#[cfg(unix)]
#[test]
fn files_of_a_working_tree_are_listed_as_those_of_a_commit() {
    let s = Sandbox::new();
    for dir in ["d/e", "d-e"] {
        fs::create_dir_all(s.repo.join(dir)).unwrap();
    }
    for file in ["d/e/f", "d/g", "d-e/h", "d.txt"] {
        write(&s.repo, file, "x\n");
    }
    os::symlink("d.txt", s.repo.join("link")).unwrap();
    git(&s.repo, &["add", "."]);
    git(&s.repo, &["commit", "-q", "-m", "more"]);
    let ws = s.spawn("one");
    for paths in [
        &[][..],
        &["d"],
        &["d/"],
        &["./d/e", "d.txt"],
        &["link"],
        &["."],
    ] {
        let now = fit(&ws, &[&["files"], paths].concat());
        let then = fit(&ws, &[&["files", "--at", "main"], paths].concat());
        assert_eq!(now["files"], then["files"], "{paths:?}");
    }
    for path in ["d/e/f/g", "d/.", "d//e", "/d", "nothing"] {
        let (now, then) = (
            raw(&ws, &["files", path]),
            raw(&ws, &["files", "--at", "main", path]),
        );
        assert_eq!(now, then, "{path}");
        assert_ne!(now.0, 0, "{path}");
    }
}

#[test]
fn a_search_for_plain_text_finds_what_a_pattern_finds() {
    let s = Sandbox::new();
    commit(&s.repo, "c.txt", "one two\r\nTwo\nthree {2}\n");
    let ws = s.spawn("one");
    let found = |args: &[&str]| fit(&ws, &[&["grep"], args].concat())["matches"].clone();
    // With brackets or a class, the pattern is left to the system's library.
    assert_eq!(found(&["two"]), found(&["tw[o]"]));
    assert_eq!(found(&["two"]).as_array().unwrap().len(), 1);
    assert_eq!(found(&["-i", "two"]).as_array().unwrap().len(), 2);
    assert_eq!(found(&["one two"]).as_array().unwrap().len(), 1);
    assert_eq!(found(&["two$"]).as_array().unwrap().len(), 0);
    assert_eq!(found(&["three "]).as_array().unwrap().len(), 1);
    fit_err(&ws, &["grep", "e ("], "bad_arguments");
}

#[test]
fn a_remote_on_this_computer_has_a_say() {
    let s = Sandbox::new();
    let base = git(&s.repo, &["rev-parse", "main"]);
    let first = commit(&s.repo, "a.txt", "first\n");
    let hub = s.hub();
    fit(&s.repo, &["push", "main", "--to", "side"]);
    fit(&s.repo, &["reset", &base]);
    let replace = ["push", "main", "--replacing", &first, "--to", "side"];
    // As `git init --shared` sets it.
    git(&hub, &["config", "receive.denyNonFastForwards", "true"]);
    fit_err(&s.repo, &replace, "push_rejected");
    assert_eq!(git(&hub, &["rev-parse", "side"]), first);
    git(&hub, &["config", "receive.denyNonFastForwards", "false"]);
    fit(&s.repo, &replace);
    assert_eq!(git(&hub, &["rev-parse", "side"]), base);

    // Without its main branch, a clone would have no files.
    git(&s.repo, &["switch", "-q", "-c", "other"]);
    let delete = ["branch", "main", "--delete", "--push", "--force"];
    fit_err(&s.repo, &delete, "push_rejected");
    assert_eq!(git(&hub, &["rev-parse", "main"]), first);
    fit(
        &s.repo,
        &["branch", "side", "--delete", "--push", "--force"],
    );
    git(&hub, &["config", "receive.denyDeleteCurrent", "ignore"]);
    fit(&s.repo, &delete);
    assert_eq!(git(&hub, &["for-each-ref"]), "");
}

#[test]
fn a_part_of_the_changes_can_land() {
    for verify in [&[][..], &["--verify", "test ! -e later.txt"]] {
        let s = Sandbox::new();
        let ws = s.spawn("one");
        let land = |more: &[&'static str]| [&["land", "-m", "x"], verify, more].concat();
        commit(&s.repo, "other.txt", "of others\n");
        fs::create_dir(ws.join("dir")).unwrap();
        write(&ws, "dir/new.txt", "new\n");
        write(&ws, "later.txt", "later\n");
        fs::remove_file(ws.join("a.txt")).unwrap();
        fit_err(&ws, &land(&["--path", "nothing"]), "unknown_file");
        fit_err(&ws, &land(&["--path", "../x"]), "unknown_file");

        // Hooks see only that part as staged.
        hook(
            &s.repo,
            "pre-commit",
            "git diff --cached --name-only | tr '\\n' ' ' >&2; exit 1",
        );
        let args = land(&["--path", "dir", "--path", "a.txt"]);
        let out = fit_err(&ws, &args, "hook_failed");
        let said = out["error"]["message"].as_str().unwrap();
        assert!(said.trim_end().ends_with("\na.txt dir/new.txt"), "{said}");
        hook(&s.repo, "pre-commit", "exit 0");

        let out = fit(&ws, &args);
        assert_eq!(out["landed"], true);
        assert_eq!(out["warning"], Value::Null);
        assert_eq!(out["unlanded_files"], json!(["later.txt"]));
        let files = git(&s.repo, &["show", "--format=", "--name-status", "main"]);
        assert_eq!(files, "D\ta.txt\nA\tdir/new.txt");
        // The workspace has what others landed, and the rest is still its own.
        assert_eq!(read(&ws, "later.txt"), "later\n");
        assert_eq!(read(&ws, "other.txt"), "of others\n");
        let status = fit(&ws, &["status"]);
        assert_eq!(status["behind"], 0);
        assert_eq!(status["changes"].as_array().unwrap().len(), 1);
        let out = fit(&ws, &["land", "-m", "rest", "--no-verify", "--path", "."]);
        assert_eq!(out["unlanded_files"], json!([]));
        assert_eq!(git(&s.repo, &["show", "main:later.txt"]), "later");
    }
}

#[test]
fn what_agents_try_first_works() {
    let s = Sandbox::new();
    fs::create_dir(s.repo.join("dir")).unwrap();
    write(&s.repo, "dir/x.txt", "x\n");
    commit(&s.repo, "b.txt", "one\ntwo\n");

    let one = fit(&s.repo, &["show", "main", "--path", "dir"]);
    let changed = one["commit"]["files"].as_array().unwrap();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0]["path"], "dir/x.txt");
    let patch = one["commit"]["patch"].as_str().unwrap();
    assert!(patch.contains("dir/x.txt") && !patch.contains("b.txt"));
    let none = command(&s.repo, &["show", "main", "--path", "a.txt"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&none.stdout).contains("changed nothing at a.txt"));
    let stat = fit(&s.repo, &["show", "--stat", "main"]);
    let counted = stat["commit"]["stat"].as_str().unwrap();
    assert!(counted.contains("b.txt") && counted.contains("dir/x.txt"));
    assert_eq!(stat["commit"]["patch"], Value::Null);
    fit_err(&s.repo, &["show", "main:b.txt", "--stat"], "bad_arguments");

    // Nothing but the names, to use in other commands.
    let text = |line: &str| {
        let args: Vec<&str> = line.split(' ').collect();
        let out = command(&s.repo, &args).output().unwrap();
        assert!(out.status.success(), "fit {line}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(text("show --name-only main"), "b.txt\ndir/x.txt\n");
    assert_eq!(text("show main --name-only --path dir"), "dir/x.txt\n");
    assert_eq!(text("diff --name-only main~1 main"), "b.txt\ndir/x.txt\n");
    assert_eq!(text("diff --name-only main main"), "");
    let names = fit(&s.repo, &["show", "main", "--name-only"]);
    assert_eq!(names["commit"]["files"][0]["status"], "modified");
    assert_eq!(names["commit"]["files"][1]["status"], "added");
    assert_eq!(names["commit"]["patch"], Value::Null);
    let names = fit(&s.repo, &["diff", "main~1", "main", "--name-only"]);
    assert_eq!(names["files"], json!(["b.txt", "dir/x.txt"]));
    assert_eq!(names["patch"], Value::Null);
    fit_err(
        &s.repo,
        &["show", "main:b.txt", "--name-only"],
        "bad_arguments",
    );
    // In a workspace, with a file that is not saved yet.
    let ws = s.spawn("names");
    write(&ws, "new.txt", "new\n");
    assert_eq!(
        fit(&ws, &["diff", "--name-only"])["files"],
        json!(["new.txt"])
    );

    let at = fit(&s.repo, &["files", "--at", "main~1"]);
    assert_eq!(fit(&s.repo, &["files", "main~1"])["files"], at["files"]);
    let below = fit(&s.repo, &["files", "main", "dir"]);
    assert_eq!(below["files"], json!(["dir/x.txt"]));
    fit_err(&s.repo, &["files", "nothing"], "unknown_file");
    // A file goes before a commit of the same name.
    fit(&s.repo, &["branch", "same"]);
    write(&s.repo, "same", "");
    assert_eq!(fit(&s.repo, &["files", "same"])["files"], json!(["same"]));

    let ws = s.spawn("one");
    fit_err(&s.repo, &["drop", "two"], "unknown_workspace");
    assert_eq!(raw(&s.repo, &["drop", "one", "--landed"]).0, 2);
    assert_eq!(fit(&s.repo, &["drop", "one"])["dropped"], "one");
    assert!(!ws.exists());
}

#[test]
fn fit_alone_shows_what_there_is() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let mut fit = std::process::Command::new(env!("CARGO_BIN_EXE_fit"));
        fit.current_dir(dir.path()).args(args).output().unwrap()
    };
    let alone = run(&[]);
    assert_eq!(alone.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&alone.stdout).contains("Usage: fit"));
    assert!(alone.stderr.is_empty());
    // A program that wants JSON forgot something.
    assert_eq!(run(&["--json"]).status.code(), Some(2));
}

/// Directories whose times are as before are not read again, and nothing is missed by that.
#[test]
fn files_come_and_go_in_directories_that_are_remembered() {
    let s = Sandbox::new();
    for dir in ["d", "d/e", "f"] {
        fs::create_dir_all(s.repo.join(dir)).unwrap();
        write(&s.repo, &format!("{dir}/one"), "1\n");
        write(&s.repo, &format!("{dir}/two"), "2\n");
    }
    write(&s.repo, ".gitignore", "cache/\n*.log\n");
    commit(&s.repo, "c.txt", "c\n");
    let ws = s.spawn("w");
    write(&ws, "f/x.log", "x");
    write(&s.repo, "f/x.log", "x");
    // What changed just now is not remembered.
    std::thread::sleep(std::time::Duration::from_millis(3100));

    let trace = s.repo.with_file_name("trace");
    // How many directories were read to be remembered, if this file system can do that.
    let look = |dir: &Path, args: &[&str]| -> Option<usize> {
        let _ = fs::remove_file(&trace);
        let mut cmd = command(dir, args);
        let out = cmd.env("FIT_TRACE", &trace).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let trace = fs::read_to_string(&trace).unwrap_or_default();
        let line = trace.lines().rev();
        let mut counts = line.filter_map(|l| l.strip_prefix("directories to remember "));
        counts.next().map(|n| n.parse().unwrap())
    };
    let check = |dir: &Path| {
        let expected = git(dir, &["ls-files", "-co", "--exclude-standard"]);
        let mut expected: Vec<&str> = expected.lines().collect();
        expected.retain(|file| fs::symlink_metadata(dir.join(file)).is_ok());
        expected.sort();
        assert_eq!(fit(dir, &["files"])["files"], json!(expected));
        let text = command(dir, &["files"]).output().unwrap().stdout;
        assert_eq!(
            String::from_utf8(text).unwrap().trim_end(),
            expected.join("\n")
        );
    };
    for dir in [&ws, &s.repo] {
        check(dir);
        look(dir, &["status"]);
        assert_eq!(look(dir, &["files"]).unwrap_or(0), 0);
        assert_eq!(look(dir, &["status"]).unwrap_or(0), 0);

        write(dir, "d/e/new", "n");
        check(dir);
        fs::remove_file(dir.join("d/two")).unwrap();
        check(dir);
        fs::rename(dir.join("f/one"), dir.join("f/three")).unwrap();
        check(dir);
        // Its directory has not changed, but the rules have.
        write(dir, ".gitignore", "cache/\n");
        check(dir);
        assert!(fit(dir, &["files"])["files"].to_string().contains("x.log"));
        fs::remove_dir_all(dir.join("d/e")).unwrap();
        write(dir, "d/e", "a file now");
        check(dir);
        // An edit changes no name, and is still seen.
        write(dir, "c.txt", "edited\n");
        let status = fit(dir, &["status"]);
        let changes = status["changes"].as_array().unwrap();
        let edited = json!({ "path": "c.txt", "status": "modified" });
        assert!(changes.contains(&edited), "{status}");
    }
}

/// How many objects are stored one by one.
fn loose(repo: &Path) -> usize {
    let count = git(repo, &["count-objects"]);
    count.split(' ').next().unwrap().parse().unwrap()
}

#[test]
fn a_look_at_an_edit_stores_nothing_and_a_save_everything() {
    let s = Sandbox::new();
    let ws = s.spawn("w");
    fit(&ws, &["status"]);
    let before = loose(&s.repo);
    for i in 0..3 {
        write(&ws, "a.txt", &format!("edit {i}\n"));
        let status = fit(&ws, &["status"]);
        let edited = json!([{ "path": "a.txt", "status": "modified" }]);
        assert_eq!(
            (&status["changes"], &status["unsaved"]),
            (&edited, &json!(true))
        );
        let diff = fit(&ws, &["diff"]);
        assert_eq!(diff["files"], json!(["a.txt"]));
        assert!(
            diff["patch"]
                .as_str()
                .unwrap()
                .ends_with(&format!("+edit {i}"))
        );
        let stat = fit(&ws, &["diff", "--stat"]);
        assert!(stat["stat"].as_str().unwrap().contains("a.txt"));
        // From somewhere else, it has to say the same.
        assert_eq!(fit(&s.repo, &["diff", "-w", "w"])["patch"], diff["patch"]);
    }
    let seen_from_elsewhere = loose(&s.repo);
    write(&ws, "a.txt", "last edit\n");
    fit(&ws, &["status"]);
    fit(&ws, &["diff"]);
    assert_eq!(loose(&s.repo), seen_from_elsewhere);
    assert!(seen_from_elsewhere > before);
    assert_eq!(fit(&ws, &["checkpoint"])["created"], true);
    assert_eq!(git(&s.repo, &["show", "refs/fit/ws/w:a.txt"]), "last edit");
    git(&s.repo, &["fsck", "--strict"]);

    // Much is stored at once, so that the next look need not read it again.
    let much = "0123456789\n".repeat(200_000);
    write(&ws, "a.txt", &much);
    let before = loose(&s.repo);
    fit(&ws, &["status"]);
    let stored = loose(&s.repo);
    assert!(stored > before);
    assert_eq!(
        fit(&ws, &["diff", "--name-only"])["files"],
        json!(["a.txt"])
    );
    assert_eq!(loose(&s.repo), stored);
}

/// Run a command, and say what it noted about the way it went.
fn traced(s: &Sandbox, dir: &Path, args: &[&str]) -> Vec<String> {
    let trace = s.repo.with_file_name("trace-of-one");
    let _ = fs::remove_file(&trace);
    let mut cmd = command(dir, args);
    let out = cmd.env("FIT_TRACE", &trace).output().unwrap();
    assert!(out.status.success(), "fit {args:?}: {out:?}");
    let trace = fs::read_to_string(&trace).unwrap_or_default();
    trace.lines().map(String::from).collect()
}

/// The index and the files are those of the commit that is checked out, but for some edits.
fn is_checked_out(dir: &Path, edits: &str) {
    assert_eq!(git(dir, &["status", "--porcelain"]), edits);
    let staged = git(dir, &["ls-files", "-s"]);
    let staged: Vec<String> = staged.lines().map(|l| l.replace(" 0\t", "\t")).collect();
    let stored = git(dir, &["ls-tree", "-r", "HEAD"]);
    let stored: Vec<String> = stored.lines().map(|l| l.replace(" blob ", " ")).collect();
    assert_eq!(staged, stored);
    // Git takes the directories from the index, if it has them.
    assert_eq!(
        git(dir, &["write-tree"]),
        git(dir, &["rev-parse", "HEAD^{tree}"])
    );
    git(dir, &["fsck", "--strict"]); // also looks at the checksum of the index
}

/// Two branches, one of which changes, adds and deletes files, and whole directories.
fn two_sides(s: &Sandbox, count: usize) {
    for dir in ["a", "a/b", "gone/too", "z"] {
        fs::create_dir_all(s.repo.join(dir)).unwrap();
    }
    for i in 0..count {
        write(&s.repo, &format!("a/{i}"), &format!("{i}\n"));
        write(&s.repo, &format!("a/b/{i}"), &format!("{i}\n"));
    }
    write(&s.repo, "gone/too/x", "x\n");
    write(&s.repo, "a-b", "sorted between\n");
    write(&s.repo, "z/last", "z\n");
    git(&s.repo, &["add", "."]);
    commit(&s.repo, "c.txt", "c\n");
    git(&s.repo, &["checkout", "-q", "-b", "side"]);
    for i in 0..count {
        write(&s.repo, &format!("a/{i}"), &format!("{i} on the side\n"));
    }
    fs::remove_dir_all(s.repo.join("gone")).unwrap();
    fs::remove_file(s.repo.join("a/b/0")).unwrap();
    fs::create_dir_all(s.repo.join("new/deep")).unwrap();
    write(&s.repo, "new/deep/y", "y\n");
    write(&s.repo, "a/b/new", "new\n");
    write(&s.repo, "z/last", "z on the side\n");
    git(&s.repo, &["add", "-A"]);
    if cfg!(unix) {
        git(&s.repo, &["update-index", "--chmod=+x", "a/b/1"]);
    }
    git(&s.repo, &["commit", "-qm", "side"]);
    git(&s.repo, &["checkout", "-q", "-f", "main"]);
}

/// The index of git, the one of fit and the files go along with the branch, for few files and
/// for so many that several threads write them.
#[test]
fn switching_changes_only_what_differs() {
    for count in [3, 90] {
        let s = Sandbox::new();
        two_sides(&s, count);
        fit(&s.repo, &["status"]);
        for (i, branch) in ["side", "main", "side", "main"].iter().enumerate() {
            // From the third time on, with an edit that is carried along.
            let edits = if i >= 2 { " M c.txt" } else { "" };
            if i == 2 {
                write(&s.repo, "c.txt", "edited\n");
            }
            let trace = traced(&s, &s.repo, &["switch", branch]);
            for step in ["switched", "followed"] {
                assert!(trace.iter().any(|l| l == step), "{step}: {trace:?}");
            }
            is_checked_out(&s.repo, edits);
            assert_eq!(git(&s.repo, &["branch", "--show-current"]), *branch);
            assert_eq!(s.repo.join("new").exists(), *branch == "side");
            assert_eq!(s.repo.join("gone").exists(), *branch == "main");
            let status = fit(&s.repo, &["status"]);
            let changes = status["changes"].as_array().unwrap().len();
            assert_eq!(changes, edits.lines().count(), "{status}");
        }
        assert_eq!(read(&s.repo, "c.txt"), "edited\n");
    }
}

/// What is not usual goes another way, with the same result.
#[test]
fn switching_heeds_rules_and_what_is_in_the_way() {
    let s = Sandbox::new();
    two_sides(&s, 3);
    let other_way = |branch: &str| {
        let trace = traced(&s, &s.repo, &["switch", branch]);
        assert!(!trace.iter().any(|l| l == "switched"), "{trace:?}");
    };
    // Not saved by anyone: it is ignored.
    write(&s.repo, ".git/info/exclude", "new\n");
    fs::create_dir(s.repo.join("new")).unwrap();
    write(&s.repo, "new/deep", "mine\n");
    fit_err(&s.repo, &["switch", "side"], "target_busy");
    assert_eq!(read(&s.repo, "new/deep"), "mine\n");
    assert_eq!(read(&s.repo, "a/0"), "0\n");
    is_checked_out(&s.repo, "");
    fs::remove_dir_all(s.repo.join("new")).unwrap();

    // Rules that nobody committed count as well.
    write(&s.repo, ".git/info/attributes", "a/* text eol=crlf\n");
    other_way("side");
    assert_eq!(read(&s.repo, "a/0"), "0 on the side\r\n");
    write(&s.repo, ".git/info/attributes", "");
    fs::remove_file(s.repo.join(".git/info/attributes")).unwrap();
    git(&s.repo, &["checkout", "-q", "-f", "main"]);

    // An index without the directories is filled in by libgit2, once.
    fs::remove_file(s.repo.join(".git/index")).unwrap();
    git(&s.repo, &["add", "-A"]);
    for branch in ["side", "main"] {
        let trace = traced(&s, &s.repo, &["switch", branch]);
        assert!(trace.iter().any(|l| l == "switched"), "{trace:?}");
        is_checked_out(&s.repo, "");
    }
}

/// If not all files can be written, those that were are put back.
#[cfg(unix)]
#[test]
fn a_switch_that_fails_halfway_leaves_everything_as_it_was() {
    use std::os::unix::fs::PermissionsExt;
    let s = Sandbox::new();
    two_sides(&s, 3);
    let allow = |mode: u32| {
        fs::set_permissions(s.repo.join("z"), fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o555);
    let refused = raw(&s.repo, &["switch", "side"]);
    allow(0o755);
    assert_ne!(refused.0, 0, "{}", refused.1);
    is_checked_out(&s.repo, "");
    assert_eq!(read(&s.repo, "a/0"), "0\n");
    assert!(s.repo.join("gone/too/x").exists() && !s.repo.join("new").exists());
    fit(&s.repo, &["switch", "side"]);
    is_checked_out(&s.repo, "");
}

#[test]
fn undo_takes_back_edits_without_reading_all_files() {
    let s = Sandbox::new();
    two_sides(&s, 3);
    let ws = s.spawn("w");
    fit(&ws, &["status"]);
    write(&ws, "a/0", "edited\n");
    fit(&ws, &["checkpoint", "-m", "one"]);
    write(&ws, "a/0", "edited again\n");
    write(&ws, "a/b/1", "edited\n");
    fit(&ws, &["checkpoint", "-m", "two"]);
    let trace = traced(&s, &ws, &["undo"]);
    assert!(trace.iter().any(|l| l == "switched"), "{trace:?}");
    assert_eq!(read(&ws, "a/0"), "edited\n");
    assert_eq!(read(&ws, "a/b/1"), "1\n");
    assert_eq!(git(&ws, &["status", "--porcelain"]), " M a/0");
    // A new file goes, and comes back.
    write(&ws, "a/new", "new\n");
    fit(&ws, &["checkpoint", "-m", "three"]);
    let last = fit(&ws, &["undo"])["previous"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!ws.join("a/new").exists());
    fit(&ws, &["undo", "--to", &last]);
    assert_eq!(read(&ws, "a/new"), "new\n");
    assert_eq!(read(&ws, "a/0"), "edited\n");
}

/// The patch of edited files is made without libgit2's own comparison, and is the one of git.
#[test]
fn patches_of_edits_are_those_of_git() {
    let s = Sandbox::new();
    let long = |n: usize| -> String {
        let line = |i: usize| match i % 10 {
            0 => format!("fn part_{i}() {{\n"),
            _ => format!(
                "    step({});\n",
                if i.is_multiple_of(n) { i * n } else { i }
            ),
        };
        (1..120).map(line).collect()
    };
    fs::create_dir(s.repo.join("d")).unwrap();
    for i in 0..20 {
        write(&s.repo, &format!("d/{i}.rs"), &long(1000));
    }
    write(&s.repo, "ends", "one\ntwo");
    write(&s.repo, "empty", "");
    write(&s.repo, "latin", "one\n");
    commit(&s.repo, "windows", "1\r\n2\r\n");
    git(&s.repo, &["checkout", "-q", "-b", "side"]);
    for i in 0..20 {
        write(&s.repo, &format!("d/{i}.rs"), &long(i + 20));
    }
    write(&s.repo, "ends", "one\ntwo\n");
    write(&s.repo, "empty", "no longer\n");
    write(&s.repo, "latin", "zw\u{f6}lf\n");
    commit(&s.repo, "windows", "1\r\n3\r\n");

    let same = |quick: bool| {
        for (from, to) in [("main", "side"), ("side", "main")] {
            let args = ["diff", "--all", from, to];
            let trace = traced(&s, &s.repo, &args);
            // Git for Windows comes with rules of its own, which count as well.
            if cfg!(unix) {
                assert_eq!(trace.iter().any(|l| l == "quick patch"), quick, "{trace:?}");
            }
            let out = command(&s.repo, &args).output().unwrap();
            assert_eq!(
                String::from_utf8(out.stdout).unwrap().trim_end(),
                git(&s.repo, &["diff", "--indent-heuristic", from, to])
            );
        }
    };
    same(true);
    // Rules that say how to show a file, also if nobody committed them.
    write(&s.repo, "d/.gitattributes", "1*.rs -diff\n");
    same(false);
    write(&s.repo, "d/.gitattributes", "1*.rs text\n");
    same(true);
    git(&s.repo, &["config", "diff.noprefix", "true"]);
    same(false);
    git(&s.repo, &["config", "--unset", "diff.noprefix"]);
    // Something else than an edit.
    write(&s.repo, "windows", "1\0\n");
    git(&s.repo, &["commit", "-qm", "binary", "windows"]);
    same(false);
}

/// A look at edits stores nothing, so the directories with them are only in memory. They are found
/// there, however many there are.
#[test]
fn edits_in_many_directories_are_seen_without_saving_them() {
    let s = Sandbox::new();
    for i in 0..14 {
        fs::create_dir_all(s.repo.join(format!("d{i}/e"))).unwrap();
        write(&s.repo, &format!("d{i}/e/f"), "one\n");
    }
    commit(&s.repo, "c.txt", "c\n");
    let ws = s.spawn("w");
    for dir in [&ws, &s.repo] {
        fit(dir, &["status"]);
        for i in 0..14 {
            write(dir, &format!("d{i}/e/f"), "two\n");
        }
        // Which thread reads what is up to chance.
        for _ in 0..10 {
            let changes = fit(dir, &["status"])["changes"].clone();
            assert_eq!(changes.as_array().unwrap().len(), 14, "{changes}");
            let args: &[&str] = match dir == &ws {
                true => &["diff", "--all"],
                false => &["diff", "--all", "--main"],
            };
            let patch = fit(dir, args)["patch"].as_str().unwrap().to_string();
            assert_eq!(patch.matches("\n+two").count(), 14, "{patch}");
        }
    }
}

/// To trace a line, only its own file is looked at, and the answer is as with a look at all.
#[test]
fn a_line_is_traced_without_saving_other_files() {
    let s = Sandbox::new();
    let first = git(&s.repo, &["rev-parse", "HEAD"]);
    let ws = s.spawn("w");
    let why = |spot: &str| {
        let trace = s.repo.with_file_name("trace-of-why");
        let _ = fs::remove_file(&trace);
        let mut cmd = command(&ws, &["--json", "why", spot]);
        let out = cmd.env("FIT_TRACE", &trace).output().unwrap();
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["ok"], true, "{json}");
        let trace = fs::read_to_string(&trace).unwrap_or_default();
        (json, trace.lines().any(|l| l == "noted edits"))
    };
    // So that fit has an index here, and notes edits in it.
    fit(&ws, &["checkpoint", "-m", "start"]);
    // Not its own line, in a file with an edit above it, next to other edits.
    write(&ws, "b.txt", "edited\n");
    write(&ws, "a.txt", "0\n1\n2\n3\n4\n5\n6\n7\n8\n9\n");
    let (json, saved) = why("a.txt:4");
    assert_eq!(json["commit"], first, "{json}");
    assert_eq!((&json["text"], saved), (&"3".into(), false), "{json}");
    // One that was not saved before, and one with a new name, need a look at the others.
    fs::rename(ws.join("a.txt"), ws.join("moved.txt")).unwrap();
    let (json, saved) = why("moved.txt:4");
    assert_eq!(json["commit"], first, "{json}");
    assert!(saved);
}

/// A file that is written anew with what it had is read once, and not again by each look.
#[test]
fn a_look_notes_new_times_of_files_that_are_the_same() {
    let s = Sandbox::new();
    let ws = s.spawn("w");
    fit(&ws, &["checkpoint", "-m", "start"]);
    let pause = || std::thread::sleep(std::time::Duration::from_millis(50));
    let status = || {
        let trace = s.repo.with_file_name("trace-of-status");
        let _ = fs::remove_file(&trace);
        let mut cmd = command(&ws, &["--json", "status"]);
        let out = cmd.env("FIT_TRACE", &trace).output().unwrap();
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["ok"], true, "{json}");
        let trace = fs::read_to_string(&trace).unwrap_or_default();
        let noted = trace.lines().any(|l| l == "noted times");
        (json["changes"].as_array().unwrap().len(), noted)
    };
    pause();
    let text = read(&ws, "a.txt");
    write(&ws, "a.txt", &text);
    pause();
    assert_eq!(status(), (0, true));
    assert_eq!(status(), (0, false));
    // Next to an edit, which stays one.
    write(&ws, "a.txt", &text);
    write(&ws, "b.txt", "edited\n");
    pause();
    assert_eq!(status(), (1, true));
    assert_eq!(status(), (1, false));
    write(&ws, "a.txt", "another\n");
    assert_eq!(status(), (2, false));
}
