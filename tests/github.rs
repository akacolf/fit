//! The commands for GitHub, with stand-ins for it in `shim`.

#![cfg(unix)] // the stand-ins for curl and ssh are scripts

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

struct Sandbox {
    _tmp: TempDir,
    repo: PathBuf,
    hub: PathBuf,
    fake: PathBuf,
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

/// What GitHub says about a pull request, as far as fit reads it.
fn pull(number: u64, head: &str) -> Value {
    json!({
        "number": number, "title": "Add x", "state": "open", "draft": false, "body": "why",
        "node_id": "PR_1", "user": { "login": "ann" }, "merged_at": null,
        "head": { "ref": head, "sha": "a".repeat(40), "repo": { "full_name": "o/n" } },
        "base": { "ref": "main" }, "mergeable_state": "clean",
        "html_url": format!("https://github.com/o/n/pull/{number}"),
    })
}

impl Sandbox {
    /// A repository whose remote claims to be on GitHub, and is a directory.
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("proj");
        let hub = tmp.path().join("hub.git");
        let fake = tmp.path().join("fake");
        for dir in [&repo, &hub, &fake] {
            fs::create_dir(dir).unwrap();
        }
        git(&hub, &["init", "-q", "--bare", "-b", "main"]);
        git(&repo, &["init", "-q", "-b", "main"]);
        for (key, value) in [
            ("user.name", "Tester"),
            ("user.email", "tester@example.com"),
            ("commit.gpgsign", "false"),
            ("remote.origin.url", "git@github.com:o/n.git"),
            ("remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"),
        ] {
            git(&repo, &["config", key, value]);
        }
        let s = Self {
            _tmp: tmp,
            repo,
            hub,
            fake,
        };
        s.commit("a.txt", "a\n");
        s
    }

    fn commit(&self, file: &str, text: &str) -> String {
        fs::write(self.repo.join(file), text).unwrap();
        git(&self.repo, &["add", "."]);
        git(
            &self.repo,
            &["commit", "-q", "-m", &format!("Add {file}\n\nBecause.")],
        );
        git(&self.repo, &["rev-parse", "HEAD"])
    }

    fn answer(&self, request: &str, status: u16, body: Value) {
        let name = request.replace('/', "_");
        fs::write(self.fake.join(name), format!("{status}\n{body}")).unwrap();
    }

    fn list(&self, path: &str, items: Value) {
        let joint = if path.contains('?') { '&' } else { '?' };
        self.answer(&format!("GET {path}{joint}per_page=100&page=1"), 200, items);
    }

    /// What the same request gets the `time`th time.
    fn later(&self, request: &str, time: usize, status: u16, body: Value) {
        self.answer(&format!("{request}.{time}"), status, body);
    }

    /// So many times, the server is not found when this is asked.
    fn away(&self, request: &str, times: u32) {
        let name = format!("away {}", request.replace('/', "_"));
        fs::write(self.fake.join(name), times.to_string()).unwrap();
    }

    /// The requests that changed something, with what they sent.
    fn sent(&self) -> Vec<(String, String)> {
        fs::read_to_string(self.fake.join("log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .filter(|(name, _)| !name.starts_with("GET ") && *name != "threads")
            .map(|(name, body)| (name.to_string(), body.to_string()))
            .collect()
    }

    fn command(&self, args: &[&str]) -> Command {
        let shim = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/shim");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fit"));
        cmd.current_dir(&self.repo)
            .arg("--json")
            .args(args)
            .env("PATH", format!("{shim}:{}", std::env::var("PATH").unwrap()))
            .env("FAKE", &self.fake)
            .env("HUB", &self.hub)
            .env("GIT_SSH_COMMAND", format!("'{shim}/ssh'"))
            .env("GH_TOKEN", "test-token")
            .env("FIT_CHECKS_PAUSE_MS", "50")
            .env_remove("GH_HOST");
        cmd
    }

    fn raw(&self, args: &[&str]) -> (i32, Value) {
        let out = self.command(args).output().unwrap();
        let json = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "fit {args:?}: {e}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap(), json)
    }

    fn fit(&self, args: &[&str]) -> Value {
        let (code, json) = self.raw(args);
        assert_eq!(code, 0, "fit {args:?}: {json}");
        json
    }

    fn err(&self, args: &[&str], code: &str) -> Value {
        let (status, json) = self.raw(args);
        assert_ne!(status, 0, "fit {args:?} should fail: {json}");
        assert_eq!(json["error"]["code"], code, "{json}");
        json
    }
}

fn body(sent: &(String, String)) -> Value {
    serde_json::from_str(&sent.1).unwrap_or_else(|e| panic!("{e}: {}", sent.1))
}

#[test]
fn a_pull_request_is_opened_once_and_then_updated() {
    let s = Sandbox::new();
    let tip = s.commit("x.txt", "x\n");
    s.answer("GET repos/o/n", 200, json!({ "default_branch": "main" }));
    // From main into main: that would push untested work onto main itself.
    let json = s.err(&["pr", "open"], "same_branch");
    assert!(json["error"]["message"].as_str().unwrap().contains("--to"));
    assert_eq!(git(&s.hub, &["for-each-ref"]), "");

    let query = "repos/o/n/pulls?state=open&head=o%3Aadd-x";
    s.list(query, json!([]));
    s.answer("POST repos/o/n/pulls", 201, pull(7, "add-x"));
    let out = s.fit(&["pr", "open", "--to", "add-x", "--draft"]);
    assert_eq!(
        (&out["created"], &out["pushed"]),
        (&true.into(), &true.into())
    );
    assert_eq!(out["pull_request"]["number"], 7);
    assert_eq!(git(&s.hub, &["rev-parse", "add-x"]), tip);
    let sent = s.sent();
    assert_eq!(
        body(&sent[0]),
        json!({
            "title": "Add x.txt", "body": "Because.", "head": "add-x", "base": "main",
            "draft": true,
        })
    );

    // Doing it again with more commits only pushes them.
    let tip = s.commit("y.txt", "y\n");
    s.list(query, json!([pull(7, "add-x")]));
    let out = s.fit(&["pr", "open", "--to", "add-x"]);
    assert_eq!(
        (&out["created"], &out["pushed"]),
        (&false.into(), &true.into())
    );
    assert_eq!(git(&s.hub, &["rev-parse", "add-x"]), tip);
    assert_eq!(s.sent().len(), 1);
}

#[test]
fn a_pull_request_into_another_branch_is_updated_too() {
    let s = Sandbox::new();
    s.commit("x.txt", "x\n");
    s.answer("GET repos/o/n", 200, json!({ "default_branch": "main" }));
    let mut other = pull(7, "add-x");
    other["base"]["ref"] = "develop".into();
    let query = "repos/o/n/pulls?state=open&head=o%3Aadd-x";
    s.list(query, json!([other]));
    s.answer("POST repos/o/n/pulls", 201, pull(8, "add-x"));
    let out = s.fit(&["pr", "open", "--to", "add-x"]);
    assert_eq!(out["created"], false);
    assert_eq!(out["pull_request"]["number"], 7);
    assert_eq!(s.sent().len(), 0);

    // Unless another base is asked for, or it has one into the main branch.
    let out = s.fit(&["pr", "open", "--to", "add-x", "--base", "main"]);
    assert_eq!(out["created"], true);
    s.list(query, json!([other, pull(8, "add-x")]));
    let out = s.fit(&["pr", "open", "--to", "add-x"]);
    assert_eq!(out["pull_request"]["number"], 8);
}

#[test]
fn a_pull_request_can_come_from_a_fork() {
    let s = Sandbox::new();
    s.fit(&["remote", "add", "fork", "git@github.com:me/n.git"]);
    s.answer("GET repos/o/n", 200, json!({ "default_branch": "main" }));
    s.list("repos/o/n/pulls?state=open&head=me%3Amain", json!([]));
    s.answer("POST repos/o/n/pulls", 201, pull(8, "main"));
    s.fit(&["pr", "open", "--remote", "fork"]);
    assert_eq!(body(&s.sent()[0])["head"], "me:main");
}

#[test]
fn a_pull_request_can_be_found_by_its_branch() {
    let s = Sandbox::new();
    let mut old = pull(3, "side");
    old["state"] = "closed".into();
    s.list(
        "repos/o/n/pulls?state=all&head=o%3Aside",
        json!([old, pull(2, "side")]),
    );
    s.answer("GET repos/o/n/pulls/2", 200, pull(2, "side"));
    s.answer(
        "GET repos/o/n/issues/2/comments?per_page=100&page=1",
        200,
        json!([]),
    );
    s.answer(
        "GET repos/o/n/pulls/2/reviews?per_page=100&page=1",
        200,
        json!([]),
    );
    let sha = "a".repeat(40);
    let at = format!("repos/o/n/commits/{sha}");
    s.list(&format!("{at}/check-runs"), json!({ "check_runs": [] }));
    s.list(&format!("{at}/status"), json!({ "statuses": [] }));
    s.err(&["pr", "checks", "side"], "no_checks");
    s.err(&["pr", "checks", "side", "--watch"], "no_checks");
    // That is why nothing runs.
    let mut stuck = pull(2, "side");
    stuck["mergeable"] = false.into();
    s.answer("GET repos/o/n/pulls/2", 200, stuck);
    let why = s.err(&["pr", "checks", "side"], "pr_conflict");
    assert_eq!(why["error"]["details"]["base"], "main");
    s.err(&["pr", "checks", "2", "side"], "pr_conflict");
    s.answer("GET repos/o/n/pulls/2", 200, pull(2, "side"));

    s.list(
        "repos/o/n/pulls/2/files",
        json!([{ "filename": "a.txt", "status": "modified", "additions": 3, "deletions": 1 }]),
    );
    let files = s.fit(&["pr", "diff", "side", "--stat"]);
    assert_eq!(files["files"][0]["additions"], 3);
    let files = s.fit(&["pr", "diff", "2", "--name-only"]);
    assert_eq!(files["files"][0]["path"], "a.txt");
    // The open one, although it is not the newest.
    let shown = s.fit(&["pr", "show", "side"]);
    assert_eq!(shown["pull_request"]["number"], 2);
    assert_eq!(shown["pull_request"]["checks_state"], "none");
    // Who knows `gh` types this.
    let viewed = s.fit(&["pr", "view", "side"]);
    assert_eq!(viewed["pull_request"], shown["pull_request"]);
    let url = "https://github.com/O/N/pull/2/files";
    assert_eq!(s.fit(&["pr", "show", url])["pull_request"]["number"], 2);
    s.err(
        &["pr", "show", "https://github.com/other/n/pull/2"],
        "bad_arguments",
    );
}

#[test]
fn closing_and_reopening_say_whether_anything_changed() {
    let s = Sandbox::new();
    let mut closed = pull(7, "x");
    closed["state"] = "closed".into();
    s.answer("GET repos/o/n/pulls/7", 200, pull(7, "x"));
    s.answer("PATCH repos/o/n/pulls/7", 200, closed.clone());
    s.answer("POST repos/o/n/issues/7/comments", 201, json!({ "id": 1 }));
    let out = s.fit(&["pr", "close", "7", "--comment", "not \"now\"\\\nlater"]);
    assert_eq!(out["pull_request"]["state"], "closed");
    let sent = s.sent();
    assert_eq!(body(&sent[0]), json!({ "body": "not \"now\"\\\nlater" }));
    assert_eq!(body(&sent[1]), json!({ "state": "closed" }));

    s.answer("GET repos/o/n/pulls/7", 200, closed);
    assert_eq!(s.fit(&["pr", "close", "7"])["changed"], false);
    assert_eq!(s.sent().len(), 2);

    let mut merged = pull(7, "x");
    merged["merged_at"] = "2026-01-01".into();
    s.answer("GET repos/o/n/pulls/7", 200, merged);
    s.err(&["pr", "reopen", "7"], "github_refused");
}

#[test]
fn merging_names_the_commit_it_is_about() {
    let s = Sandbox::new();
    s.answer("GET repos/o/n/pulls/7", 200, pull(7, "topic/x"));
    s.answer(
        "mergePullRequest",
        200,
        json!({ "data": { "mergePullRequest": { "pullRequest": { "merged": true, "mergeCommit": { "oid": "b".repeat(40) } } } } }),
    );
    s.answer("DELETE repos/o/n/git/refs/heads/topic/x", 204, Value::Null);
    let head = json!({ "object": { "sha": "a".repeat(40) } });
    s.answer("GET repos/o/n/git/ref/heads/topic/x", 200, head);
    s.list("repos/o/n/pulls?state=open&base=topic%2Fx", json!([]));
    s.err(&["pr", "merge", "7", "--at", "bbbbbbbb"], "target_moved");
    assert!(s.sent().is_empty());

    let out = s.fit(&[
        "pr",
        "merge",
        "7",
        "--author-email",
        "a@b",
        "--delete-branch",
    ]);
    assert_eq!(out["commit"], "b".repeat(40));
    assert_eq!(out["branch_deleted"], true);
    assert_eq!(out["pull_request"]["merge_commit"], out["commit"]);
    let sent = s.sent();
    assert_eq!(
        body(&sent[0])["variables"]["input"],
        json!({
            "pullRequestId": "PR_1", "expectedHeadOid": "a".repeat(40),
            "mergeMethod": "MERGE", "authorEmail": "a@b",
        })
    );
    assert_eq!(sent[1].0, "DELETE repos_o_n_git_refs_heads_topic_x");

    // GraphQL says no in an answer that looks like a success.
    let no = json!({ "data": null, "errors": [{ "message": "not mergeable" }] });
    s.answer("mergePullRequest", 200, no);
    let json = s.err(&["pr", "merge", "7"], "github_refused");
    assert_eq!(json["error"]["message"], "not mergeable");

    // Waiting only makes sense if there is something to wait for.
    let mut blocked = pull(7, "x");
    blocked["mergeable_state"] = "blocked".into();
    s.answer("GET repos/o/n/pulls/7", 200, blocked);
    s.answer("enablePullRequestAutoMerge", 200, json!({ "data": {} }));
    let out = s.fit(&["pr", "merge", "7", "--auto", "--method", "squash"]);
    assert_eq!(
        (&out["merged"], &out["auto_merge"]),
        (&false.into(), &true.into())
    );
}

#[test]
fn comments_can_be_made_answered_changed_and_resolved() {
    let s = Sandbox::new();
    s.answer("GET repos/o/n/pulls/7", 200, pull(7, "x"));
    let made =
        json!({ "id": 5, "user": { "login": "me" }, "body": "hm", "path": "a.txt", "line": 3 });
    s.answer("POST repos/o/n/pulls/7/comments", 201, made.clone());
    s.answer(
        "POST repos/o/n/pulls/7/comments/5/replies",
        201,
        made.clone(),
    );
    let out = s.fit(&["pr", "comment", "7", "-b", "hm", "--on", "a.txt:3"]);
    assert_eq!(out["comment"]["line"], 3);
    s.fit(&["pr", "comment", "7", "-b", "done", "--reply-to", "5"]);
    s.err(
        &["pr", "comment", "7", "-b", "x", "--on", "a.txt"],
        "bad_location",
    );
    s.err(&["pr", "comment", "7", "-b", " "], "empty_message");
    assert_eq!(
        body(&s.sent()[0]),
        json!({
            "body": "hm", "commit_id": "a".repeat(40), "path": "a.txt", "line": 3, "side": "RIGHT",
        })
    );

    // Two kinds of comments can have the same id: this one is of another issue.
    s.answer(
        "GET repos/o/n/issues/comments/5",
        200,
        json!({ "issue_url": "https://api.github.com/repos/o/n/issues/70" }),
    );
    s.err(&["pr", "comment", "7", "--delete", "5"], "not_found");
    s.answer(
        "GET repos/o/n/pulls/comments/5",
        200,
        json!({ "pull_request_url": "https://api.github.com/repos/o/n/pulls/7" }),
    );
    s.answer("DELETE repos/o/n/pulls/comments/5", 204, Value::Null);
    s.fit(&["pr", "comment", "7", "--delete", "5"]);
    assert_eq!(s.sent()[2].0, "DELETE repos_o_n_pulls_comments_5");

    let thread = |id: &str, resolved: bool, comment: &str| {
        json!({
            "id": id, "isResolved": resolved, "isOutdated": false, "path": "a.txt", "line": 3,
            "comments": { "totalCount": 1, "nodes": [{
                "databaseId": comment, "author": { "login": "ann" }, "body": "why?",
            }] },
        })
    };
    let nodes = json!([thread("T1", true, "4"), thread("T2", false, "3000000005")]);
    s.answer(
        "threads",
        200,
        json!({ "data": { "repository": { "pullRequest": { "reviewThreads": {
            "pageInfo": { "hasNextPage": false }, "nodes": nodes,
        } } } } }),
    );
    let open = s.fit(&["pr", "comments", "7", "--unresolved"]);
    assert_eq!(open["threads"].as_array().unwrap().len(), 1);
    assert_eq!(open["threads"][0]["comments"][0]["id"], 3_000_000_005_u64);
    s.answer("resolveReviewThread", 200, json!({ "data": {} }));
    assert_eq!(s.fit(&["pr", "resolve", "7", "4"])["changed"], false);
    assert_eq!(
        s.fit(&["pr", "resolve", "7", "3000000005"])["changed"],
        true
    );
    assert_eq!(body(s.sent().last().unwrap())["variables"]["id"], "T2");
    s.err(&["pr", "resolve", "7", "1"], "not_found");
}

#[test]
fn reviews_need_a_verdict_and_a_reason() {
    let s = Sandbox::new();
    s.answer("GET repos/o/n/pulls/7", 200, pull(7, "x"));
    s.answer(
        "POST repos/o/n/pulls/7/reviews",
        200,
        json!({ "state": "APPROVED" }),
    );
    assert_eq!(
        s.command(&["pr", "review", "7"]).status().unwrap().code(),
        Some(2)
    );
    s.err(&["pr", "review", "7", "--request-changes"], "empty_message");
    let out = s.fit(&["pr", "review", "7", "--approve"]);
    assert_eq!(out["review"]["state"], "approved");
    assert_eq!(body(&s.sent()[0])["event"], "APPROVE");
}

#[test]
fn failed_checks_have_an_exit_code() {
    let s = Sandbox::new();
    s.answer("GET repos/o/n/pulls/7", 200, pull(7, "x"));
    let at = format!("repos/o/n/commits/{}", "a".repeat(40));
    let run = |name: &str, conclusion: Value| {
        let status = if conclusion.is_null() {
            "in_progress"
        } else {
            "completed"
        };
        json!({ "name": name, "status": status, "conclusion": conclusion })
    };
    let runs = |runs: Value| s.list(&format!("{at}/check-runs"), json!({ "check_runs": runs }));
    s.list(&format!("{at}/status"), json!({ "statuses": [] }));

    runs(json!([
        run("a", "success".into()),
        run("b", "skipped".into())
    ]));
    assert_eq!(s.fit(&["pr", "checks", "7", "--watch"])["state"], "passed");
    runs(json!([run("a", "success".into()), run("b", Value::Null)]));
    assert_eq!(s.fit(&["pr", "checks", "7"])["state"], "pending");
    s.err(
        &["pr", "checks", "7", "--watch", "--timeout", "0"],
        "checks_pending",
    );
    runs(json!([run("a", "timed_out".into())]));
    let (code, json) = s.raw(&["pr", "checks", "7"]);
    assert_eq!((code, &json["error"]["code"]), (4, &"checks_failed".into()));

    // The older kind of result counts too.
    runs(json!([]));
    s.list(
        &format!("{at}/status"),
        json!({ "statuses": [{ "context": "ci", "state": "error" }] }),
    );
    s.err(&["pr", "checks", "7"], "checks_failed");
}

#[test]
fn a_pull_request_can_be_got_as_a_branch() {
    let s = Sandbox::new();
    let tip = s.commit("x.txt", "x\n");
    let hub = s.hub.to_str().unwrap();
    git(
        &s.repo,
        &["push", "-q", hub, &format!("{tip}:refs/pull/7/head")],
    );
    git(&s.repo, &["reset", "-q", "--hard", "HEAD~1"]);
    s.answer("GET repos/o/n/pulls/7", 200, pull(7, "x"));
    let out = s.fit(&["pr", "get", "7"]);
    assert_eq!(
        (&out["branch"], &out["result"]),
        (&"pr-7".into(), &"created".into())
    );
    assert_eq!(git(&s.repo, &["rev-parse", "pr-7"]), tip);
    assert_eq!(s.fit(&["pr", "get", "7"])["result"], "up_to_date");
    // Work on the branch of that name is not thrown away.
    s.fit(&["branch", "mine"]);
    git(&s.repo, &["checkout", "-q", "mine"]);
    s.commit("mine.txt", "m\n");
    s.err(&["pr", "get", "7", "--as", "mine"], "branch_exists");
}

#[test]
fn issues_are_told_apart_from_pull_requests() {
    let s = Sandbox::new();
    let issue = json!({
        "number": 4, "title": "Broken", "state": "open", "user": { "login": "ann" },
        "labels": [{ "name": "bug" }],
    });
    let mut other = pull(7, "x");
    other["pull_request"] = json!({});
    s.list(
        "repos/o/n/issues?state=open&labels=bug",
        json!([other, issue]),
    );
    let out = s.fit(&["issue", "list", "--label", "bug"]);
    assert_eq!(out["issues"].as_array().unwrap().len(), 1);
    assert_eq!(out["issues"][0]["labels"], json!(["bug"]));

    s.answer("GET repos/o/n/issues/7", 200, other);
    s.err(&["issue", "close", "7"], "bad_arguments");
    s.answer("GET repos/o/n/issues/4", 200, issue.clone());
    s.answer("PATCH repos/o/n/issues/4", 200, issue.clone());
    s.fit(&["issue", "close", "#4", "--reason", "not-planned"]);
    assert_eq!(
        body(&s.sent()[0]),
        json!({ "state": "closed", "state_reason": "not_planned" })
    );

    s.answer("POST repos/o/n/issues", 201, issue);
    let file = s.repo.join("report.md");
    fs::write(&file, "It\nbroke\t\"badly\"\n").unwrap();
    s.fit(&["issue", "open", "-t", "Broken", "--body-file", "report.md"]);
    assert_eq!(body(&s.sent()[1])["body"], "It\nbroke\t\"badly\"\n");

    // A text may start like a list, or like an option.
    s.fit(&["issue", "open", "-t", "-x fails", "--body", "- one\n- two"]);
    let sent = body(s.sent().last().unwrap());
    assert_eq!(sent["title"], "-x fails");
    assert_eq!(sent["body"], "- one\n- two");
    s.answer(
        "DELETE repos/o/n/issues/4/labels/help%20wanted",
        200,
        json!([]),
    );
    s.fit(&["issue", "edit", "4", "--remove-label", "help wanted"]);
    s.err(&["issue", "edit", "4"], "bad_arguments");
}

#[test]
fn a_release_is_published_only_with_its_files() {
    let s = Sandbox::new();
    s.list("repos/o/n/releases", json!([]));
    s.err(&["release", "create", "v1"], "unknown_tag");
    assert!(s.sent().is_empty());
    s.answer("GET repos/o/n/git/ref/tags/v1", 200, json!({}));
    s.list(
        "repos/o/n/releases",
        json!([{ "tag_name": "v1", "draft": true }]),
    );
    s.err(&["release", "create", "v1"], "release_exists");
    assert!(s.sent().is_empty());
    s.list("repos/o/n/releases", json!([]));
    let release = json!({
        "id": 9, "tag_name": "v1", "draft": true,
        "upload_url": "https://uploads.github.com/repos/o/n/releases/9/assets{?name,label}",
    });
    s.answer("POST repos/o/n/releases", 201, release);
    fs::write(s.repo.join("fit 1.tgz"), "bytes").unwrap();
    s.err(&["release", "create", "v1", "nope.tgz"], "unknown_file");
    s.answer("DELETE repos/o/n/releases/9", 204, Value::Null);
    let json = s.err(&["release", "create", "v1", "fit 1.tgz"], "not_found");
    let message = json["error"]["message"].as_str().unwrap();
    assert!(message.contains("nothing was published"), "{message}");
    assert_eq!(s.sent().last().unwrap().0, "DELETE repos_o_n_releases_9");

    s.answer(
        "POST repos/o/n/releases/9/assets?name=fit%201.tgz",
        201,
        json!({}),
    );
    s.answer("PATCH repos/o/n/releases/9", 200, json!({ "draft": false }));
    let before = s.sent().len();
    s.fit(&["release", "create", "v1", "fit 1.tgz"]);
    let sent = &s.sent()[before..];
    assert_eq!(body(&sent[0])["draft"], true);
    assert_eq!(sent[1].1, "file:bytes");
    assert_eq!(body(&sent[2]), json!({ "draft": false }));
}

#[test]
fn downloads_stay_in_their_directory() {
    let s = Sandbox::new();
    let release = |name: &str| {
        json!({ "tag_name": "v1", "assets": [{
            "name": name, "url": "https://api.github.com/repos/o/n/releases/assets/1",
        }] })
    };
    s.answer("GET repos/o/n/releases/tags/v1", 200, release("fit.txt"));
    fs::write(
        s.fake.join("GET repos_o_n_releases_assets_1"),
        "200\nbytes\n",
    )
    .unwrap();
    // One that breaks off leaves nothing behind.
    let down = s.fake.join("down GET repos_o_n_releases_assets_1");
    fs::write(&down, "").unwrap();
    s.err(
        &["release", "download", "v1", "--dir", "out"],
        "remote_failed",
    );
    assert_eq!(fs::read_dir(s.repo.join("out")).unwrap().count(), 0);
    fs::remove_file(down).unwrap();
    s.fit(&["release", "download", "v1", "--dir", "out"]);
    assert_eq!(
        fs::read_to_string(s.repo.join("out/fit.txt")).unwrap(),
        "bytes\n"
    );
    s.err(
        &["release", "download", "v1", "--dir", "out"],
        "file_exists",
    );
    s.answer("GET repos/o/n/releases/tags/v1", 200, release("../evil"));
    s.err(
        &["release", "download", "v1", "--dir", "out"],
        "github_failed",
    );
}

#[test]
fn a_run_shows_the_end_of_failed_logs() {
    let s = Sandbox::new();
    s.answer(
        "GET repos/o/n/actions/runs/3",
        200,
        json!({ "id": 3, "status": "completed", "conclusion": "failure" }),
    );
    s.list(
        "repos/o/n/actions/runs/3/jobs",
        json!({ "jobs": [
            { "id": 1, "name": "good", "status": "completed", "conclusion": "success" },
            { "id": 2, "name": "bad", "status": "completed", "conclusion": "failure",
              "steps": [{ "name": "test", "conclusion": "failure" }] },
        ] }),
    );
    let log: String = (0..300).map(|i| format!("line {i}\n")).collect();
    fs::write(
        s.fake.join("GET repos_o_n_actions_jobs_2_logs"),
        format!("200\n{log}"),
    )
    .unwrap();
    let out = s.fit(&["run", "show", "3"]);
    let jobs = &out["run"]["jobs"];
    assert_eq!(jobs[0]["log"], Value::Null);
    assert_eq!(jobs[1]["failed_steps"], json!(["test"]));
    let shown = jobs[1]["log"].as_str().unwrap();
    assert!(shown.starts_with("line 200\n") && shown.ends_with("line 299"));
    s.err(&["run", "cancel", "3"], "github_refused");
}

#[test]
fn a_run_can_be_waited_for() {
    let s = Sandbox::new();
    let at = "GET repos/o/n/actions/runs/3";
    let run = |status: &str, conclusion: Value| json!({ "id": 3, "name": "Release", "status": status, "conclusion": conclusion });
    s.answer(at, 200, run("queued", Value::Null));
    s.err(&["run", "watch", "3", "--timeout", "0"], "run_pending");

    let jobs = |conclusion: &str| {
        s.list(
            "repos/o/n/actions/runs/3/jobs",
            json!({ "jobs": [
                { "id": 1, "name": "build", "status": "completed", "conclusion": conclusion },
            ] }),
        );
    };
    let restart = || fs::remove_file(s.fake.join("log")).unwrap();
    restart();
    s.later(at, 2, 200, run("in_progress", Value::Null));
    s.later(at, 3, 200, run("completed", "success".into()));
    jobs("success");
    let out = s.fit(&["run", "watch", "3"]);
    assert_eq!(out["run"]["conclusion"], "success");
    assert_eq!(out["run"]["jobs"][0]["name"], "build");

    // The log says why it failed, but cannot steer the terminal.
    restart();
    s.later(at, 3, 200, run("completed", "failure".into()));
    jobs("failure");
    fs::write(
        s.fake.join("GET repos_o_n_actions_jobs_1_logs"),
        "200\nno \x1b[31mspace\n",
    )
    .unwrap();
    let (code, json) = s.raw(&["run", "watch", "3"]);
    assert_eq!((code, &json["error"]["code"]), (4, &"run_failed".into()));
    let message = json["error"]["message"].as_str().unwrap();
    assert!(message.contains("no [31mspace"), "{message:?}");

    // One that somebody stopped did not succeed either.
    s.answer(at, 200, run("completed", "cancelled".into()));
    restart();
    jobs("cancelled");
    s.err(&["run", "watch", "3"], "run_failed");
}

#[test]
fn a_workflow_can_be_started() {
    let s = Sandbox::new();
    s.list(
        "repos/o/n/actions/workflows",
        json!({ "workflows": [
            { "id": 7, "name": "Benchmark", "path": ".github/workflows/bench.yml" },
            { "id": 8, "name": "Twice", "path": ".github/workflows/a.yml" },
            { "id": 9, "name": "Twice", "path": ".github/workflows/b.yaml" },
        ] }),
    );
    s.answer("GET repos/o/n", 200, json!({ "default_branch": "trunk" }));
    let start = "POST repos/o/n/actions/workflows/7/dispatches";
    let url = "https://github.com/o/n/actions/runs/3";
    s.answer(start, 200, json!({ "workflow_run_id": 3, "html_url": url }));

    // By its file or its name, on the default branch or another one.
    let out = s.fit(&["run", "start", "bench"]);
    assert_eq!((&out["run"], &out["url"]), (&3.into(), &url.into()));
    s.fit(&["run", "start", "bench.yml"]);
    let with_inputs = ["--branch", "x", "-i", "what=land", "--input", "expr=a=b"];
    s.fit(&[&["run", "start", "benchmark"], &with_inputs[..]].concat());
    let sent = s.sent();
    assert_eq!(sent.len(), 3);
    assert_eq!(
        body(&sent[0]),
        json!({ "ref": "trunk", "inputs": {}, "return_run_details": true })
    );
    assert_eq!(body(&sent[2])["ref"], "x");
    assert_eq!(
        body(&sent[2])["inputs"],
        json!({ "what": "land", "expr": "a=b" })
    );

    // Nothing is started if it is not clear what.
    let json = s.err(&["run", "start", "banch"], "not_found");
    let message = json["error"]["message"].as_str().unwrap();
    assert!(message.contains("bench.yml, a.yml, b.yaml"), "{message}");
    s.err(&["run", "start", "twice"], "bad_arguments");
    let (code, _) = s.raw(&["run", "start", "bench", "-i", "what"]);
    assert_ne!(code, 0);
    assert_eq!(s.sent().len(), 3);

    // It can wait for the run.
    s.answer(
        "GET repos/o/n/actions/runs/3",
        200,
        json!({ "id": 3, "status": "completed", "conclusion": "success" }),
    );
    s.list("repos/o/n/actions/runs/3/jobs", json!({ "jobs": [] }));
    let out = s.fit(&["run", "start", "bench", "--watch"]);
    assert_eq!(out["run"]["conclusion"], "success");

    // Older servers do not say which run it is.
    s.answer(start, 204, Value::Null);
    let out = s.fit(&["run", "start", "bench"]);
    assert_eq!((&out["started"], &out["run"]), (&true.into(), &Value::Null));
    let json = s.err(&["run", "start", "bench", "--watch"], "github_failed");
    assert_eq!(json["error"]["details"]["started"], true, "{json}");
}

#[test]
fn a_repository_is_created_private_and_becomes_origin() {
    let s = Sandbox::new();
    s.answer(
        "POST user/repos",
        201,
        json!({ "full_name": "me/new", "clone_url": "https://github.com/me/new.git" }),
    );
    // There already is an origin.
    assert_eq!(s.fit(&["repo", "create", "new"])["remote_added"], false);
    assert_eq!(body(&s.sent()[0])["private"], true);
    git(&s.repo, &["remote", "remove", "origin"]);
    assert_eq!(s.fit(&["repo", "create", "new"])["remote_added"], true);
    assert_eq!(
        s.fit(&["remote"])["remotes"][0]["url"],
        "https://github.com/me/new.git"
    );
}

#[test]
fn anything_else_can_be_asked_for() {
    let s = Sandbox::new();
    s.answer("GET repos/o/n/labels", 200, json!([{ "name": "bug" }]));
    let out = s.fit(&["api", "get", "/repos/{owner}/{repo}/labels"]);
    assert_eq!(out["response"][0]["name"], "bug");
    s.answer("POST repos/x/y/labels", 201, json!({}));
    s.fit(&[
        "api",
        "POST",
        "repos/{owner}/{repo}/labels",
        "--data",
        r#"{"name":"a"}"#,
        "-R",
        "x/y",
    ]);
    assert_eq!(body(&s.sent()[0]), json!({ "name": "a" }));
    s.err(&["api", "GET", "https://evil.example/x"], "bad_arguments");
    s.err(&["api", "POST", "x", "--data", "{"], "bad_arguments");
    s.err(&["api", "FETCH", "x"], "bad_arguments");
}

#[test]
fn api_looks_unless_told_otherwise() {
    let s = Sandbox::new();
    s.answer("GET repos/o/n/labels", 200, json!([{ "name": "bug" }]));
    let out = s.fit(&["api", "repos/{owner}/{repo}/labels"]);
    assert_eq!(out["response"][0]["name"], "bug");
    // What to do with data is not guessed, and a method alone is no path.
    s.err(
        &["api", "repos/o/n/labels", "--data", "{}"],
        "bad_arguments",
    );
    s.err(&["api", "post"], "bad_arguments");
    assert_eq!(s.sent().len(), 0);
}

#[test]
fn api_says_what_it_did_not_find() {
    let s = Sandbox::new();
    let said = |path: &str| {
        let e = s.err(&["api", "GET", path], "not_found")["error"].clone();
        let message = e["message"].as_str().unwrap().to_string();
        assert!(!message.contains("is it in"), "{message}");
        (message, e["details"]["use"].clone())
    };
    let (message, meant) = said("repos/x/y/nothing");
    assert!(message.contains("at repos/x/y/nothing"), "{message}");
    assert_eq!(meant, Value::Null);
    for (typed, right) in [
        ("pulls/7", "repos/o/n/pulls/7"),
        ("issues/7", "repos/o/n/issues/7"),
        ("/labels?page=2", "repos/o/n/labels?page=2"),
        ("o/n/labels", "repos/o/n/labels"),
        ("{owner}/{repo}", "repos/o/n"),
    ] {
        // To look, what was left out is filled in.
        let (message, _) = said(typed);
        assert!(message.contains(&format!("at {right}")), "{message}");
        s.answer(&format!("GET {right}"), 200, json!({ "found": typed }));
        let out = s.fit(&["api", typed]);
        assert_eq!(out["response"]["found"], typed);
        assert_eq!(out["path"], right);
        // To change something, it has to be written out.
        let e = s.err(&["api", "DELETE", typed], "not_found")["error"].clone();
        assert_eq!(e["details"]["use"], right);
        let way = format!("fit api DELETE {right}");
        assert!(e["message"].as_str().unwrap().contains(&way), "{e}");
    }
    // Most likely from an empty variable of the shell.
    let asked = s.sent().len();
    s.err(&["api", "repos/o/n/actions/runs//jobs"], "bad_arguments");
    assert_eq!(s.sent().len(), asked);
    // Not every 404 is a doubt.
    let none = json!({ "message": "Branch not protected" });
    s.answer("GET repos/o/n/branches/main/protection", 404, none);
    let (message, _) = said("repos/o/n/branches/main/protection");
    assert!(!message.contains("may not see"), "{message}");
    // These are something of their own.
    s.answer("GET issues", 200, json!([]));
    assert_eq!(s.fit(&["api", "issues"])["path"], "issues");
}

#[test]
fn what_people_know_from_gh_is_accepted_or_answered() {
    let s = Sandbox::new();
    s.answer("DELETE repos/o/n/labels/x", 204, Value::Null);
    s.fit(&["api", "-X", "DELETE", "repos/o/n/labels/x"]);
    s.fit(&["api", "--method=DELETE", "repos/o/n/labels/x"]);
    assert_eq!(s.sent().len(), 2);
    let both = s.raw(&["api", "-X", "DELETE", "GET", "repos/o/n/labels/x"]);
    assert_eq!(both.0, 2);

    // A list if nothing is said, and one of them by its number.
    s.list(
        "repos/o/n/actions/runs",
        json!({ "workflow_runs": [{ "id": 3 }] }),
    );
    assert_eq!(s.fit(&["run"])["runs"][0]["id"], 3);
    s.list(
        "repos/x/y/actions/runs",
        json!({ "workflow_runs": [{ "id": 4 }] }),
    );
    assert_eq!(s.fit(&["run", "-R", "x/y"])["runs"][0]["id"], 4);
    s.answer("GET repos/o/n/actions/runs/3", 200, json!({ "id": 3 }));
    s.list("repos/o/n/actions/runs/3/jobs", json!({ "jobs": [] }));
    assert_eq!(s.fit(&["run", "3"])["run"]["id"], 3);

    for (typed, way) in [
        (&["run", "download", "3"][..], "fit run show <run>"),
        (&["run", "trigger", "bench"], "fit run start <workflow>"),
        (&["run", "frobnicate"], "list, show, watch, start"),
        (&["pr", "create"], "fit pr open"),
        (&["workflow", "run", "x"], "fit run start <workflow>"),
        (&["api", "x", "--jq", ".a"], "| jq '<filter>'"),
        (&["api", "x", "-f", "a=b"], "--data"),
    ] {
        let (code, json) = s.raw(typed);
        assert_eq!(code, 2, "{typed:?}: {json}");
        let said = json["error"]["message"].as_str().unwrap();
        assert!(said.contains(way), "{typed:?}: {said}");
    }
    assert_eq!(s.sent().len(), 2);
    // What fit knows is written down, and what could be a value is not.
    let journal = fs::read_to_string(s.repo.join(".git/fit/journal.jsonl")).unwrap_or_default();
    assert!(!journal.contains("frobnicate"), "{journal}");
}

#[test]
fn a_run_can_be_named_by_what_it_ran_on() {
    let s = Sandbox::new();
    let commit = "b".repeat(40);
    let of = format!("repos/o/n/actions/runs?head_sha={commit}");
    s.answer("GET repos/o/n/commits/v1", 200, json!({ "sha": commit }));
    let run = |id: u64, branch: &str| json!({ "id": id, "head_branch": branch, "name": "CI" });
    // Those of another branch at the same commit do not count, so it waits for its own.
    s.list(&of, json!({ "workflow_runs": [run(3, "main")] }));
    s.err(&["run", "show", "v1"], "not_found");
    let page = format!("GET {of}&per_page=100&page=1");
    let both = json!({ "workflow_runs": [run(3, "main"), run(4, "v1")] });
    s.later(&page, 3, 200, both);
    s.answer(
        "GET repos/o/n/actions/runs/4",
        200,
        json!({ "id": 4, "status": "completed", "conclusion": "success" }),
    );
    s.list("repos/o/n/actions/runs/4/jobs", json!({ "jobs": [] }));
    let made = json!([
        { "id": 9, "name": "$(evil)", "size_in_bytes": 5, "expired": false },
        { "id": 8, "name": "old", "size_in_bytes": 5, "expired": true },
    ]);
    s.list(
        "repos/o/n/actions/runs/4/artifacts",
        json!({ "artifacts": made }),
    );
    let out = s.fit(&["run", "watch", "v1"]);
    assert_eq!(out["run"]["id"], 4);
    let files = out["run"]["artifacts"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "repos/o/n/actions/artifacts/9/zip");

    // Which of several is not for fit to guess.
    s.answer(
        &format!("GET repos/o/n/commits/{}", &commit[..8]),
        200,
        json!({ "sha": commit }),
    );
    let json = s.err(&["run", "watch", &commit[..8]], "bad_arguments");
    let said = json["error"]["message"].as_str().unwrap();
    assert!(said.contains("\n3  ") && said.contains("\n4  "), "{said}");

    // Without a name, it is about the branch one is on.
    s.answer("GET repos/o/n/commits/main", 200, json!({ "sha": commit }));
    s.answer("GET repos/o/n/actions/runs/3", 200, json!({ "id": 3 }));
    s.list("repos/o/n/actions/runs/3/jobs", json!({ "jobs": [] }));
    assert_eq!(s.fit(&["run", "show"])["run"]["id"], 3);
}

#[test]
fn waiting_goes_on_after_an_outage() {
    let s = Sandbox::new();
    let at = "GET repos/o/n/actions/runs/3";
    let run = |status: &str| json!({ "id": 3, "status": status, "conclusion": "success" });
    s.answer(at, 200, run("in_progress"));
    // More often than one request is tried.
    for time in 2..=5 {
        s.later(at, time, 502, json!({ "message": "busy" }));
    }
    s.later(at, 6, 200, run("completed"));
    s.list("repos/o/n/actions/runs/3/jobs", json!({ "jobs": [] }));
    assert_eq!(
        s.fit(&["run", "watch", "3"])["run"]["conclusion"],
        "success"
    );

    // The same for the checks of a pull request.
    s.answer("GET repos/o/n/pulls/7", 200, pull(7, "x"));
    let commit = "a".repeat(40);
    s.checked(&commit, "success");
    let checks = format!("GET repos/o/n/commits/{commit}/check-runs?per_page=100&page=1");
    let passed = fs::read(s.fake.join(checks.replace('/', "_"))).unwrap();
    for time in 1..=4 {
        s.later(&checks, time, 502, json!({ "message": "busy" }));
    }
    s.answer(&checks, 502, json!({ "message": "busy" }));
    fs::write(
        s.fake.join(format!("{}.5", checks.replace('/', "_"))),
        passed,
    )
    .unwrap();
    s.err(&["pr", "checks", "7"], "github_failed");
    fs::remove_file(s.fake.join("log")).unwrap();
    assert_eq!(s.fit(&["pr", "checks", "7", "--watch"])["state"], "passed");

    // But not if there never was an answer, nor after the time to wait is over.
    s.answer(
        "GET repos/o/n/actions/runs/5",
        502,
        json!({ "message": "busy" }),
    );
    s.err(&["run", "watch", "5"], "github_failed");
    fs::remove_file(s.fake.join("log")).unwrap();
    s.err(&["run", "watch", "3", "--timeout", "0"], "run_pending");

    // An outage that lasts until then leaves open what became of it.
    s.away(at, 1000);
    s.answer("GET repos/o/n/commits/v1", 200, json!({ "sha": commit }));
    s.list(
        &format!("repos/o/n/actions/runs?head_sha={commit}"),
        json!({ "workflow_runs": [{ "id": 3, "head_branch": "v1" }] }),
    );
    let json = s.err(&["run", "watch", "v1", "--timeout", "1"], "run_pending");
    let message = json["error"]["message"].as_str().unwrap();
    assert!(message.contains("Could not resolve host"), "{message}");
    assert!(message.contains("fit run watch 3"), "{message}");
    s.away(&checks, 1000);
    let args = ["pr", "checks", "7", "--watch", "--timeout", "1"];
    s.err(&args, "checks_pending");
}

#[test]
fn what_never_reached_the_server_is_sent_again() {
    let s = Sandbox::new();
    let at = "POST repos/o/n/labels";
    let args = ["api", "POST", "repos/o/n/labels", "--data", "{}"];
    s.answer(at, 201, json!({ "name": "x" }));
    s.away(at, 2);
    assert_eq!(s.fit(&args)["response"]["name"], "x");
    assert_eq!(s.sent().len(), 1);
    // But nobody wants to wait long for a single command.
    s.away(at, 3);
    s.err(&args, "remote_failed");
    assert_eq!(s.sent().len(), 1);
    // If the connection broke later, the server may have done it.
    s.away(at, 0);
    fs::write(s.fake.join("down POST repos_o_n_labels"), "").unwrap();
    s.err(&args, "remote_failed");
    assert_eq!(s.sent().len(), 2);
}

#[test]
fn answers_that_are_not_json_can_be_had_too() {
    let s = Sandbox::new();
    let answer = |name: &str, bytes: &[u8]| {
        let all = [b"200\n", bytes].concat();
        fs::write(s.fake.join(format!("GET {name}")), all).unwrap();
    };
    answer("logs", b"line 1\nline 2\n");
    let out = s.fit(&["api", "GET", "logs"]);
    assert_eq!(out["response"], "line 1\nline 2\n");

    let zip = b"PK\x03\x04\xff\n\xfe";
    answer("zip", zip);
    let e = s.err(&["api", "GET", "zip"], "not_text");
    assert!(e["error"]["message"].as_str().unwrap().contains("--output"));
    s.fit(&["api", "GET", "zip", "--output", "x.zip"]);
    assert_eq!(fs::read(s.repo.join("x.zip")).unwrap(), zip);

    // Files that are there stay as they are, and failures leave none.
    s.err(&["api", "GET", "logs", "-o", "x.zip"], "file_exists");
    assert_eq!(fs::read(s.repo.join("x.zip")).unwrap(), zip);
    let before = fs::read_dir(&s.repo).unwrap().count();
    s.err(&["api", "GET", "nothing", "-o", "y.zip"], "not_found");
    assert_eq!(fs::read_dir(&s.repo).unwrap().count(), before);
}

#[test]
fn trouble_with_github_is_explained() {
    let s = Sandbox::new();
    let at = "GET repos/o/n/pulls/7";
    s.err(&["pr", "show", "7"], "not_found");
    s.answer(at, 403, json!({ "message": "API rate limit exceeded" }));
    s.err(&["pr", "show", "7"], "rate_limited");
    s.answer(at, 502, json!("<html>"));
    s.err(&["pr", "show", "7"], "github_failed");
    s.answer(
        "PATCH repos/o/n/issues/7",
        422,
        json!({ "message": "Validation Failed", "errors": [{ "field": "title", "code": "missing" }] }),
    );
    let json = s.err(&["pr", "edit", "7", "-t", ""], "github_refused");
    let message = json["error"]["message"].as_str().unwrap();
    assert!(message.contains("title missing"), "{message}");

    let out = s
        .command(&["pr", "show", "7"])
        .env("GH_TOKEN", "wrong")
        .output()
        .unwrap();
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["error"]["code"], "not_signed_in");
    assert!(!json.to_string().contains("wrong"), "{json}");
}

#[test]
fn the_token_only_goes_to_github() {
    let s = Sandbox::new();
    git(
        &s.repo,
        &[
            "remote",
            "set-url",
            "origin",
            "https://gitlab.example/o/n.git",
        ],
    );
    s.err(&["pr", "list"], "not_github");
    git(&s.repo, &["remote", "set-url", "origin", "/srv/n.git"]);
    s.err(&["pr", "list"], "not_github");
    // Where a release says to send its files.
    s.answer(
        "GET repos/o/n/releases/tags/v1",
        200,
        json!({
            "tag_name": "v1", "upload_url": "https://evilgithub.com/x{?name}",
        }),
    );
    s.err(
        &["release", "upload", "v1", "a.txt", "-R", "o/n"],
        "github_failed",
    );
    assert!(s.sent().is_empty());
}

#[test]
fn text_from_others_cannot_steer_the_terminal() {
    let s = Sandbox::new();
    let mut odd = pull(7, "x");
    odd["title"] = "a\u{1b}]0;b\u{7}c".into();
    s.list("repos/o/n/pulls?state=open", json!([odd]));
    let shim = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/shim");
    let out = Command::new(env!("CARGO_BIN_EXE_fit"))
        .args(["pr", "list"])
        .current_dir(&s.repo)
        .env("PATH", format!("{shim}:{}", std::env::var("PATH").unwrap()))
        .env("FAKE", &s.fake)
        .env("GH_TOKEN", "test-token")
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("a]0;bc"), "{text:?}");
}

#[test]
fn how_to_merge_can_be_a_setting() {
    let s = Sandbox::new();
    s.answer("GET repos/o/n/pulls/7", 200, pull(7, "x"));
    s.answer(
        "mergePullRequest",
        200,
        json!({ "data": { "mergePullRequest": { "pullRequest": { "merged": true, "mergeCommit": { "oid": "b".repeat(40) } } } } }),
    );
    s.answer("DELETE repos/o/n/git/refs/heads/x", 204, Value::Null);
    let head = json!({ "object": { "sha": "a".repeat(40) } });
    s.answer("GET repos/o/n/git/ref/heads/x", 200, head);
    s.list("repos/o/n/pulls?state=open&base=x", json!([]));
    s.fit(&["config", "fit.authorEmail", "a@b"]);
    s.fit(&["config", "fit.deleteBranch", "true"]);

    let deleted = |more: &[&str]| {
        let out = s.fit(&[&["pr", "merge", "7"], more].concat());
        out["branch_deleted"].as_bool().unwrap()
    };
    let email = || {
        let sent = s.sent();
        let merge = sent.iter().rfind(|(name, _)| name == "mergePullRequest");
        body(merge.unwrap())["variables"]["input"]["authorEmail"].clone()
    };
    assert!(deleted(&[]));
    assert_eq!(email(), "a@b");
    assert!(!deleted(&["--keep-branch", "--author-email", "c@d"]));
    assert_eq!(email(), "c@d");
    assert!(!deleted(&["--repo", "o/n"]), "it is about this repository");
    assert!(!deleted(&["--auto"]), "as with the option");

    // Outside a repository, settings for all of them still count.
    let global = s.fake.join("gitconfig");
    fs::write(&global, "[fit]\n\tauthorEmail = e@f\n").unwrap();
    let out = s
        .command(&["pr", "merge", "7", "--repo", "o/n"])
        .current_dir(&s.fake)
        .env("GIT_CONFIG_GLOBAL", &global)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(email(), "e@f");
    // As with git, the system's settings come second, and can be turned off.
    let asked = |no_system: &str, key: &str| {
        let out = s
            .command(&["config", key])
            .current_dir(&s.fake)
            .env("GIT_CONFIG_GLOBAL", &global)
            .env("GIT_CONFIG_SYSTEM", s.fake.join("system"))
            .env("GIT_CONFIG_NOSYSTEM", no_system)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["value"].clone()
    };
    let system = "[fit]\n\tauthorEmail = g@h\n\tother = yes\n";
    fs::write(s.fake.join("system"), system).unwrap();
    assert_eq!(asked("0", "fit.authorEmail"), "e@f");
    assert_eq!(asked("0", "fit.other"), "yes");
    assert_eq!(asked("1", "fit.other"), Value::Null);

    // Nothing is merged if it is not clear what to do then.
    let before = s.sent().len();
    s.fit(&["config", "fit.deleteBranch", "maybe"]);
    s.err(&["pr", "merge", "7"], "bad_setting");
    assert_eq!(s.sent().len(), before);
}

#[test]
fn a_branch_with_later_commits_is_not_deleted() {
    let s = Sandbox::new();
    let mut merged = pull(7, "x");
    merged["merged_at"] = "2026-01-01".into();
    merged["merge_commit_sha"] = "b".repeat(40).into();
    s.answer("GET repos/o/n/pulls/7", 200, merged);
    s.answer("DELETE repos/o/n/git/refs/heads/x", 204, Value::Null);
    let at = |id: &str| {
        let head = json!({ "object": { "sha": id.repeat(40) } });
        s.answer("GET repos/o/n/git/ref/heads/x", 200, head);
    };
    let merge = ["pr", "merge", "7", "--delete-branch"];
    at("c");
    let out = s.fit(&merge);
    assert_eq!(
        (&out["merged"], &out["branch_deleted"]),
        (&true.into(), &false.into())
    );
    assert!(
        out["warning"].as_str().unwrap().contains("not merged"),
        "{out}"
    );
    // Nor one that another pull request is based on.
    at("a");
    let based = "repos/o/n/pulls?state=open&base=x";
    s.list(based, json!([pull(8, "y")]));
    assert!(s.fit(&merge)["warning"].as_str().unwrap().contains("#8"));
    assert!(s.sent().is_empty());
    s.list(based, json!([]));
    assert_eq!(s.fit(&merge)["branch_deleted"], true);
    assert_eq!(s.sent().len(), 1);
}

#[test]
fn the_local_branch_of_a_merge_goes_too_if_nothing_needs_it() {
    let s = Sandbox::new();
    let has = |name: &str| !git(&s.repo, &["branch", "--list", name]).is_empty();
    git(&s.repo, &["switch", "-q", "-c", "x"]);
    let tip = s.commit("x.txt", "x\n");
    let mut merged = pull(7, "x");
    merged["merged_at"] = "2026-01-01".into();
    merged["merge_commit_sha"] = "b".repeat(40).into();
    merged["head"]["sha"] = tip.clone().into();
    s.answer("GET repos/o/n/pulls/7", 200, merged);
    let head = json!({ "object": { "sha": tip } });
    s.answer("GET repos/o/n/git/ref/heads/x", 200, head);
    s.answer("DELETE repos/o/n/git/refs/heads/x", 204, Value::Null);
    s.list("repos/o/n/pulls?state=open&base=x", json!([]));
    let merge = || s.fit(&["pr", "merge", "7", "--delete-branch"]);
    let kept = |why: &str| {
        let out = merge();
        assert_eq!(out["branch_deleted"], true);
        let because = out["local_branch"]["kept_because"].as_str().unwrap();
        assert!(because.contains(why), "{because}");
        assert!(has("x"));
    };
    kept("is checked out");
    s.commit("later.txt", "later\n");
    git(&s.repo, &["switch", "-q", "main"]);
    kept("not merged");
    git(&s.repo, &["branch", "-f", "x", &tip]);
    s.fit(&["spawn", "one", "--onto", "x"]);
    kept("workspaces land");
    s.fit(&["drop", "-w", "one"]);

    // Although no other branch has its commit, as after a squash.
    let out = merge();
    assert_eq!(out["local_branch"]["deleted"], true);
    assert_eq!(out["local_branch"]["commit"], tip);
    assert!(!has("x") && has("main"));
    assert_eq!(merge()["local_branch"]["deleted"], false);
}

#[test]
fn a_merge_is_only_reported_when_it_happened() {
    let s = Sandbox::new();
    let mut unknown = pull(7, "x");
    unknown["mergeable_state"] = "unknown".into();
    s.answer("GET repos/o/n/pulls/7", 200, unknown);
    // Checks that are not required are not waited for, nor passed over.
    let unstable = "Pull request Pull request is in unstable status";
    s.answer(
        "enablePullRequestAutoMerge",
        200,
        json!({ "errors": [{ "message": unstable }] }),
    );
    let json = s.err(&["pr", "merge", "7", "--auto"], "github_refused");
    let message = json["error"]["message"].as_str().unwrap();
    assert!(message.contains("fit pr checks 7 --watch"), "{message}");
    assert_eq!(s.sent().len(), 1);
    // Nothing to wait for after all, so it is merged at once.
    let clean = "Pull request Pull request is in clean status";
    s.answer(
        "enablePullRequestAutoMerge",
        200,
        json!({ "errors": [{ "message": clean }] }),
    );
    let answer = |merged: bool, commit: Value| {
        json!({ "data": { "mergePullRequest": { "pullRequest": {
            "merged": merged, "mergeCommit": commit,
        } } } })
    };
    s.answer(
        "mergePullRequest",
        200,
        answer(true, json!({ "oid": "b".repeat(40) })),
    );
    assert_eq!(s.fit(&["pr", "merge", "7", "--auto"])["merged"], true);
    // A merge queue takes the order, and merges later.
    fs::remove_file(s.fake.join("log")).unwrap();
    s.answer("mergePullRequest", 200, answer(false, Value::Null));
    let out = s.fit(&["pr", "merge", "7", "--delete-branch"]);
    assert_eq!(out["merged"], false);
    assert_eq!(s.sent().len(), 1);
}

#[test]
fn watching_waits_for_checks_that_are_still_to_come() {
    let s = Sandbox::new();
    s.answer("GET repos/o/n/pulls/7", 200, pull(7, "x"));
    let commit = "a".repeat(40);
    let page = "per_page=100&page=1";
    let runs = format!("GET repos/o/n/commits/{commit}/check-runs?{page}");
    let flows = format!("GET repos/o/n/actions/runs?head_sha={commit}&{page}");
    s.list(
        &format!("repos/o/n/commits/{commit}/status"),
        json!({ "statuses": [] }),
    );
    let check = |name: &str, conclusion: Value| {
        let status = if conclusion.is_null() {
            "queued"
        } else {
            "completed"
        };
        json!({ "name": name, "status": status, "conclusion": conclusion })
    };
    let good = check("fast", "success".into());
    let one = json!({ "check_runs": [good.clone()] });
    s.answer(&runs, 200, json!({ "check_runs": [] })); // nothing yet
    s.later(
        &runs,
        2,
        200,
        json!({ "check_runs": [check("fast", Value::Null)] }),
    );
    s.later(&runs, 3, 200, one.clone()); // passed, but a workflow is queued
    s.later(&runs, 4, 200, one.clone()); // passed, but only just
    s.later(
        &runs,
        5,
        200,
        json!({ "check_runs": [good, check("slow", "failure".into())] }),
    );
    let queued = json!([{ "name": "slow", "status": "queued" }]);
    s.answer(&flows, 200, json!({ "workflow_runs": [] }));
    s.later(&flows, 3, 200, json!({ "workflow_runs": queued }));
    s.later(&flows, 4, 200, json!({ "workflow_runs": [] }));
    s.err(&["pr", "checks", "7", "--watch"], "checks_failed");

    // One that somebody has to allow first is no pass either.
    fs::remove_file(s.fake.join("log")).unwrap();
    s.answer(&runs, 200, one);
    let waiting = json!([{ "name": "CI", "status": "completed", "conclusion": "action_required" }]);
    s.answer(&flows, 200, json!({ "workflow_runs": waiting }));
    s.err(&["pr", "checks", "7"], "checks_failed");
}

#[test]
fn passing_trouble_is_tried_again_but_only_when_looking() {
    let s = Sandbox::new();
    let at = "GET repos/o/n/pulls/7/reviews?per_page=100&page=1";
    s.answer(at, 503, json!({ "message": "busy" }));
    s.later(at, 2, 200, json!([]));
    let out = s.fit(&[
        "api",
        "GET",
        "repos/o/n/pulls/7/reviews?per_page=100&page=1",
    ]);
    assert_eq!(out["response"], json!([]));
    s.answer("POST repos/o/n/labels", 503, json!({ "message": "busy" }));
    s.err(
        &["api", "POST", "repos/o/n/labels", "--data", "{}"],
        "github_failed",
    );
    assert_eq!(s.sent().len(), 1);
}

#[test]
fn lists_go_on_after_the_first_page() {
    let s = Sandbox::new();
    let page = |from: u64, to: u64| -> Value { (from..to).map(|n| pull(n, "x")).collect() };
    let at = |n: u64| format!("GET repos/o/n/pulls?state=open&per_page=100&page={n}");
    s.answer(&at(1), 200, page(0, 100));
    s.answer(&at(2), 200, page(100, 200));
    s.answer(&at(3), 200, page(200, 203));
    let count = |limit: &str| {
        let out = s.fit(&["pr", "list", "-n", limit]);
        out["pull_requests"].as_array().unwrap().len()
    };
    assert_eq!((count("150"), count("1000"), count("5")), (150, 203, 5));
}

impl Sandbox {
    fn in_dir(&self, dir: &Path, args: &[&str]) -> (i32, Value) {
        let out = self.command(args).current_dir(dir).output().unwrap();
        let json = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("fit {args:?}: {e}: {out:?}"));
        (out.status.code().unwrap(), json)
    }

    /// The branch `x` with a workspace that has a change, and GitHub ready for a pull request.
    fn ready_to_deliver(&self) -> PathBuf {
        self.fit(&["push", "main"]);
        let out = self.fit(&["start", "x"]);
        let ws = PathBuf::from(out["workspace"]["path"].as_str().unwrap());
        fs::write(ws.join("x.txt"), "x\n").unwrap();
        self.answer("GET repos/o/n", 200, json!({ "default_branch": "main" }));
        self.list("repos/o/n/pulls?state=open&head=o%3Ax", json!([]));
        self.answer("POST repos/o/n/pulls", 201, pull(7, "x"));
        ws
    }

    /// One check of a commit, from a job of GitHub Actions.
    fn checked(&self, commit: &str, conclusion: &str) {
        let at = format!("repos/o/n/commits/{commit}");
        self.list(
            &format!("{at}/check-runs"),
            json!({ "check_runs": [{
                "id": 2, "name": "test", "status": "completed", "conclusion": conclusion,
                "app": { "slug": "github-actions" },
                "details_url": "https://github.com/o/n/actions/runs/3/job/2",
            }] }),
        );
        self.list(&format!("{at}/status"), json!({ "statuses": [] }));
    }
}

#[test]
fn deliver_goes_from_a_change_to_the_merged_result() {
    let s = Sandbox::new();
    let ws = s.ready_to_deliver();
    // With more at stake, it tries for longer to reach the server.
    s.away("POST repos/o/n/pulls", 5);
    // It has no way to know the checks of a commit that is yet to be made.
    let (code, out) = s.in_dir(&ws, &["deliver", "-m", "Add x\n\nWhy.", "--no-wait"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["landed"], true);
    assert_eq!(out["pull_request"]["number"], 7);
    assert_eq!(
        (&out["checks_state"], &out["merged"]),
        (&Value::Null, &false.into())
    );
    let tip = git(&s.repo, &["rev-parse", "x"]);
    assert_eq!(out["commit"], tip);
    assert_eq!(git(&s.hub, &["rev-parse", "x"]), tip);
    let sent = body(&s.sent()[0]);
    assert_eq!(
        (&sent["title"], &sent["body"], &sent["base"]),
        (&"Add x".into(), &"Why.".into(), &"main".into())
    );

    // What GitHub will do.
    let main = git(&s.repo, &["rev-parse", "main"]);
    let tree = format!("{tip}^{{tree}}");
    let merge = git(
        &s.repo,
        &["commit-tree", &tree, "-p", &main, "-p", &tip, "-m", "Merge"],
    );
    let to = format!("{merge}:refs/heads/main");
    git(&s.repo, &["push", "-q", s.hub.to_str().unwrap(), &to]);
    let mut opened = pull(7, "x");
    opened["head"]["sha"] = tip.clone().into();
    s.list("repos/o/n/pulls?state=open&head=o%3Ax", json!([opened]));
    s.answer("GET repos/o/n/pulls/7", 200, opened);
    s.answer(
        "mergePullRequest",
        200,
        json!({ "data": { "mergePullRequest": { "pullRequest": {
            "merged": true, "mergeCommit": { "oid": merge },
        } } } }),
    );
    let head = json!({ "object": { "sha": tip } });
    s.answer("GET repos/o/n/git/ref/heads/x", 200, head);
    s.answer("DELETE repos/o/n/git/refs/heads/x", 204, Value::Null);
    s.list("repos/o/n/pulls?state=open&base=x", json!([]));

    // Nothing is merged that failed, or that nothing has checked.
    let on = ["deliver", "--landed", "--merge", "--drop"];
    let at = format!("repos/o/n/commits/{tip}");
    s.list(&format!("{at}/check-runs"), json!({ "check_runs": [] }));
    s.list(&format!("{at}/status"), json!({ "statuses": [] }));
    let (code, out) = s.in_dir(&ws, &on);
    assert_eq!((code, &out["error"]["code"]), (1, &"no_checks".into()));
    s.checked(&tip, "failure");
    let (code, out) = s.in_dir(&ws, &on);
    assert_eq!((code, &out["error"]["code"]), (4, &"checks_failed".into()));
    assert_eq!(out["error"]["details"]["done"]["pull_request"]["number"], 7);
    assert!(!s.sent().iter().any(|(name, _)| name == "mergePullRequest"));
    assert!(ws.exists());

    s.checked(&tip, "success");
    s.away("mergePullRequest", 5);
    let (code, out) = s.in_dir(&ws, &on);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["warnings"], json!([]));
    for step in ["merged", "pulled", "dropped"] {
        assert_eq!(out[step], true, "{step}: {out}");
    }
    assert_eq!(out["landed"], false);
    let order = s.sent();
    let order = order.iter().rfind(|(name, _)| name == "mergePullRequest");
    assert_eq!(
        body(order.unwrap())["variables"]["input"]["expectedHeadOid"],
        tip
    );
    assert_eq!(git(&s.repo, &["rev-parse", "main"]), merge);
    assert_eq!(fs::read_to_string(s.repo.join("x.txt")).unwrap(), "x\n");
    assert!(!ws.exists());
    assert_eq!(git(&s.repo, &["branch", "--list", "x"]), "");
}

#[test]
fn deliver_says_what_was_done_before_it_stopped() {
    let s = Sandbox::new();
    let ws = s.ready_to_deliver();
    let before = git(&s.repo, &["rev-parse", "x"]);

    // What makes no sense is said before anything lands.
    let (_, out) = s.in_dir(&ws, &["deliver", "-m", "Add x", "--base", "x"]);
    assert_eq!(out["error"]["code"], "same_branch");
    let (_, out) = s.in_dir(&ws, &["deliver", "--landed"]);
    assert_eq!(out["error"]["code"], "nothing_to_deliver");
    for args in [
        &["deliver"][..],
        &["deliver", "-m", "x", "--landed"],
        &["deliver", "-m", "x", "--drop"],
        &["deliver", "-m", "x", "--merge", "--no-wait"],
    ] {
        assert_eq!(s.in_dir(&ws, args).0, 2, "{args:?}");
    }
    let (code, out) = s.in_dir(&ws, &["deliver", "-m", "Add x", "--verify", "false"]);
    assert_eq!((code, &out["error"]["code"]), (4, &"verify_failed".into()));
    assert_eq!(git(&s.repo, &["rev-parse", "x"]), before);
    assert!(s.sent().is_empty());

    s.answer("POST repos/o/n/pulls", 403, json!({ "message": "no" }));
    let (code, out) = s.in_dir(&ws, &["deliver", "-m", "Add x"]);
    assert_ne!(code, 0);
    let error = &out["error"];
    assert_eq!(error["details"]["done"]["landed"], true);
    let said = error["message"].as_str().unwrap();
    assert!(said.contains("landed "), "{said}");
    assert!(said.contains("fit deliver --landed"), "{said}");
    assert_ne!(git(&s.repo, &["rev-parse", "x"]), before);
    // It counts as a change that landed.
    assert_eq!(s.fit(&["retro"])["effort"]["landed"], 1);

    // Without checks there is nothing to wait for, and without --merge that is fine.
    let tip = git(&s.repo, &["rev-parse", "x"]);
    s.answer("POST repos/o/n/pulls", 201, pull(7, "x"));
    let at = format!("repos/o/n/commits/{tip}");
    s.list(&format!("{at}/check-runs"), json!({ "check_runs": [] }));
    s.list(&format!("{at}/status"), json!({ "statuses": [] }));
    let (code, out) = s.in_dir(&ws, &["deliver", "--landed"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["checks_state"], "none");
}

#[test]
fn failed_checks_show_what_failed() {
    let s = Sandbox::new();
    s.answer("GET repos/o/n/pulls/7", 200, pull(7, "x"));
    s.checked(&"a".repeat(40), "failure");
    let time = "2026-12-28T19:07:01.1234567Z";
    let mut log: String = (0..300).map(|i| format!("{time} line {i}\n")).collect();
    log += &format!("{time} ##[error]Process completed with exit code 1.\n");
    log += &format!("{time} Cleaning up orphan processes\n");
    let file = s.fake.join("GET repos_o_n_actions_jobs_2_logs");
    fs::write(&file, format!("200\n{log}")).unwrap();
    let out = s.err(&["pr", "checks", "7"], "checks_failed");
    let said = out["error"]["message"].as_str().unwrap();
    assert!(said.contains("\ntest:\n    line 261\n"), "{said}");
    assert!(said.contains("    ##[error]Process completed"), "{said}");
    assert!(!said.contains("Cleaning up"), "{said}");
    assert!(said.contains("fit run show 3 --log"), "{said}");
    let log = out["error"]["details"]["checks"][0]["log"].as_str();
    assert!(log.unwrap().starts_with("line 261\n"));

    // Logs do not stay forever.
    fs::remove_file(file).unwrap();
    let out = s.err(&["pr", "checks", "7"], "checks_failed");
    assert!(
        out["error"]["message"]
            .as_str()
            .unwrap()
            .contains("test: no log")
    );
}

#[test]
fn several_pull_requests_are_checked_at_once() {
    let s = Sandbox::new();
    let commits = ["a".repeat(40), "b".repeat(40), "c".repeat(40)];
    for (number, commit) in (7..).zip(&commits) {
        let mut one = pull(number, "x");
        one["head"]["sha"] = commit.as_str().into();
        s.answer(&format!("GET repos/o/n/pulls/{number}"), 200, one);
        s.checked(commit, "success");
    }
    let out = s.fit(&["pr", "checks", "7", "8", "7", "--watch"]);
    assert_eq!(out["state"], "passed");
    let numbers = |rows: &Value| -> Vec<Value> {
        let rows = rows.as_array().unwrap();
        rows.iter().map(|row| row["number"].clone()).collect()
    };
    assert_eq!(numbers(&out["pull_requests"]), [7, 8]);

    // One that failed counts, and the others are still there.
    s.checked(&commits[1], "failure");
    let (code, out) = s.raw(&["pr", "checks", "7", "8", "9", "--watch"]);
    assert_eq!((code, &out["error"]["code"]), (4, &"checks_failed".into()));
    let rows = &out["error"]["details"]["pull_requests"];
    assert_eq!(numbers(rows), [7, 8, 9]);
    let states: Vec<&Value> = (0..3).map(|i| &rows[i]["state"]).collect();
    assert_eq!(states, ["passed", "failed", "passed"]);
    let said = out["error"]["message"].as_str().unwrap();
    assert!(said.contains("#7 passed\n"), "{said}");
    assert!(
        said.contains("#8 at bbbbbbbbbb has failed checks"),
        "{said}"
    );
}
