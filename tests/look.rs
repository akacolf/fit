//! Looking around where `.git` cannot be written, as in the sandboxes of some agents.

#![cfg(unix)] // what a sandbox forbids is made with the permissions of Unix

use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

struct Place {
    tmp: TempDir,
}

impl Place {
    fn new() -> Self {
        let place = Self {
            tmp: TempDir::new().unwrap(),
        };
        fs::create_dir(place.repo()).unwrap();
        fs::create_dir(place.temp()).unwrap();
        fs::write(place.repo().join("a.txt"), "one\ntwo\n").unwrap();
        fs::write(place.repo().join("b.txt"), "b\n").unwrap();
        place.ok(&place.repo(), "init");
        place
    }

    fn repo(&self) -> PathBuf {
        self.tmp.path().join("repo")
    }

    fn temp(&self) -> PathBuf {
        self.tmp.path().join("temp")
    }

    fn run(&self, dir: &Path, line: &str) -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_fit"))
            .current_dir(dir)
            .arg("--json")
            .args(line.split(' '))
            .env("TMPDIR", self.temp())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            let why = String::from_utf8_lossy(&out.stderr);
            panic!("fit {line}: {e}: {why}")
        })
    }

    fn ok(&self, dir: &Path, line: &str) -> Value {
        let json = self.run(dir, line);
        assert_eq!(json["ok"], true, "fit {line}: {json}");
        json
    }

    /// Let nobody write in `.git`, or allow it again.
    fn protect(&self, on: bool) {
        fn all(path: &Path, on: bool) {
            let meta = fs::symlink_metadata(path).unwrap();
            let bits = match (meta.is_dir(), on) {
                (true, true) => 0o555,
                (true, false) => 0o755,
                (false, true) => 0o444,
                (false, false) => 0o644,
            };
            if meta.is_symlink() {
                return;
            }
            if meta.is_dir() {
                fs::set_permissions(path, PermissionsExt::from_mode(0o755)).unwrap();
                for entry in fs::read_dir(path).unwrap() {
                    all(&entry.unwrap().path(), on);
                }
            }
            fs::set_permissions(path, PermissionsExt::from_mode(bits)).unwrap();
        }
        all(&self.repo().join(".git"), on);
    }

    /// Whether protecting something helps at all: root may write everywhere.
    fn can_protect(&self) -> bool {
        self.protect(true);
        let helps = fs::write(self.repo().join(".git/try"), "").is_err();
        self.protect(false);
        helps
    }
}

/// So that `TempDir` can remove everything, also if a test fails.
impl Drop for Place {
    fn drop(&mut self) {
        self.protect(false);
    }
}

/// Every file below `dir` with its content.
fn contents(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut all = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                all.insert(path.clone(), fs::read(path).unwrap());
            }
        }
    }
    all
}

#[test]
fn looking_needs_no_permission_to_write() {
    let place = Place::new();
    if !place.can_protect() {
        return;
    }
    let repo = place.repo();
    // In a repository where fit has never been used, too.
    fs::remove_dir_all(repo.join(".git/fit")).ok();
    fs::write(repo.join("a.txt"), "one\nTWO\n").unwrap();
    fs::write(repo.join("new.txt"), "new\n").unwrap();
    place.protect(true);
    let before = contents(&repo);
    let status = place.ok(&repo, "status");
    assert_eq!(status["changes"].as_array().unwrap().len(), 2, "{status}");
    assert_eq!(place.ok(&repo, "list")["workspaces"], serde_json::json!([]));
    assert_eq!(contents(&repo), before);
    assert_eq!(
        place.ok(&repo, "files")["files"],
        serde_json::json!(["a.txt", "b.txt", "new.txt"])
    );
    let found = place.ok(&repo, "grep TWO").to_string();
    assert!(found.contains("a.txt"), "{found}");
    let diff = place.ok(&repo, "diff --main").to_string();
    assert!(diff.contains("+TWO") && diff.contains("new.txt"), "{diff}");
    assert_eq!(contents(&repo), before);
    place.protect(false);
    fs::write(repo.join("a.txt"), "one\ntwo\n").unwrap();

    // Two workspaces with work that is saved, not saved, and in conflict.
    for (name, text) in [("one", "1\ntwo\n"), ("two", "2\ntwo\n")] {
        place.ok(&repo, &format!("spawn {name}"));
        let ws = place.tmp.path().join("repo.fit").join(name);
        fs::write(ws.join("a.txt"), text).unwrap();
        place.ok(&ws, "checkpoint -m saved");
        fs::write(ws.join("b.txt"), format!("{name}\n")).unwrap();
    }
    let one = place.tmp.path().join("repo.fit/one");
    let two = place.tmp.path().join("repo.fit/two");
    place.ok(&two, "land -m two");
    fs::write(repo.join("b.txt"), "edited here\n").unwrap();

    let looks = [
        (&repo, "status"),
        (&repo, "list"),
        (&repo, "history"),
        (&repo, "show HEAD"),
        (&repo, "show HEAD:a.txt"),
        (&repo, "files"),
        (&repo, "grep two"),
        (&repo, "why a.txt:1"),
        (&repo, "branch"),
        (&repo, "tag"),
        (&repo, "claim"),
        (&repo, "remote"),
        (&repo, "moves"),
        (&repo, "base main main"),
        (&repo, "overlaps"),
        (&repo, "diff HEAD~1 HEAD"),
        (&repo, "diff --main"),
        (&one, "status"),
        (&one, "diff"),
        (&one, "log"),
        (&one, "conflicts"),
        (&two, "status"),
    ];
    let normal: Vec<Value> = looks.iter().map(|(d, line)| place.ok(d, line)).collect();
    place.protect(true);
    let before = contents(place.tmp.path());
    for ((dir, line), normal) in looks.iter().zip(normal) {
        assert_eq!(place.ok(dir, line), normal, "fit {line}");
    }
    place.ok(&repo, "retro");
    // Neither the repository nor the temporary directory has anything new.
    assert_eq!(contents(place.tmp.path()), before);
}

#[test]
fn what_changes_something_stops_before_it_begins() {
    let place = Place::new();
    if !place.can_protect() {
        return;
    }
    let repo = place.repo();
    place.ok(&repo, "spawn one");
    let one = place.tmp.path().join("repo.fit/one");
    fs::write(one.join("a.txt"), "edited\n").unwrap();
    place.ok(&one, "checkpoint -m edited");
    place.protect(true);
    let before = contents(place.tmp.path());
    for line in [
        "undo",
        "checkpoint -m x",
        "restore a.txt",
        "sync",
        "land -m x",
        "drop",
        "claim x",
        "branch x",
        "start x",
    ] {
        let refused = place.run(&one, line);
        assert_eq!(
            refused["error"]["code"], "read_only",
            "fit {line}: {refused}"
        );
    }
    assert_eq!(contents(place.tmp.path()), before);
}

/// Lines from many commits, some moved, some in a file that was renamed.
#[test]
fn several_lines_are_explained_as_each_of_them_is() {
    let place = Place::new();
    let repo = place.repo();
    let write = |name: &str, lines: &[String]| fs::write(repo.join(name), lines.concat()).unwrap();
    let mut lines: Vec<String> = (0..12).map(|i| format!("{i}\n")).collect();
    write("old.txt", &lines);
    place.ok(&repo, "commit -m start");
    for i in 0..8 {
        let at = (i * 5) % lines.len();
        match i % 4 {
            0 => lines.insert(at, format!("new {i}\nand {i}\n")),
            1 => lines[at] = format!("changed {i}\n"),
            2 => drop(lines.remove(at)),
            _ => lines.push(format!("last {i}\n")),
        }
        let name = if i < 4 { "old.txt" } else { "new.txt" };
        write(name, &lines);
        if i == 4 {
            fs::remove_file(repo.join("old.txt")).unwrap();
        }
        place.ok(&repo, &format!("commit -m {i}"));
    }
    lines.insert(3, "not saved\n".into());
    write("new.txt", &lines);

    let count = lines.concat().lines().count();
    let all = place.ok(&repo, &format!("why new.txt:1-{count}"));
    let ranges = all["ranges"].as_array().unwrap();
    assert!(ranges.len() > 5, "{all}");
    for range in ranges {
        let from = range["from"].as_u64().unwrap();
        for (text, line) in range["lines"].as_array().unwrap().iter().zip(from..) {
            let one = place.ok(&repo, &format!("why new.txt:{line}"));
            assert_eq!(one["text"], *text);
            for fact in ["status", "commit", "commit_message", "workspace", "agent"] {
                assert_eq!(one[fact], range[fact], "{fact} of line {line}");
            }
        }
    }
    let error = place.run(&repo, &format!("why new.txt:2-{}", count + 1));
    assert_eq!(error["error"]["code"], "unknown_line");
}
