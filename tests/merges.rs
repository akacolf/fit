//! Merges have to be those of git, whatever the two sides did.
//!
//! Many pairs of branches are made up and merged by both. Git is asked for all of them at once,
//! and nothing is checked out, so that a round costs little.

#![cfg(unix)] // links, and files that can be run

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use tempfile::TempDir;

const ROUNDS: usize = 80;

/// The mode and contents of each file.
type Files = BTreeMap<String, (&'static str, Vec<u8>)>;

const PLAIN: &str = "100644";
const RUNS: &str = "100755";
const LINK: &str = "120000";

fn git(dir: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
    let mut child = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    std::thread::scope(|scope| {
        // Git may answer before it has read everything.
        scope.spawn(move || stdin.write_all(input).unwrap());
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        out.stdout
    })
}

/// Always the same numbers, so that a failure can be repeated.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) % n as u64) as usize
    }

    fn one_of<'a>(&mut self, all: &[&'a str]) -> &'a str {
        all[self.below(all.len())]
    }
}

fn base() -> Files {
    let lines = |what: &str, n: usize, end: &str| -> Vec<u8> {
        let all: String = (0..n).map(|i| format!("{what} {i}{end}")).collect();
        all.into_bytes()
    };
    let mut files = Files::new();
    for dir in ["d", "e", "d/deep"] {
        for i in 0..3 {
            let text = lines(&format!("{dir} {i} line"), 24, "\n");
            files.insert(format!("{dir}/f{i}"), (PLAIN, text));
        }
    }
    files.insert("run.sh".into(), (RUNS, lines("echo", 12, "\n")));
    files.insert("crlf".into(), (PLAIN, lines("row", 20, "\r\n")));
    files.insert("end".into(), (PLAIN, b"p\nq\nr\ns\nt\nlast".to_vec()));
    files.insert(
        "bin".into(),
        (PLAIN, (0..=255).cycle().take(1024).collect()),
    );
    files.insert("link".into(), (LINK, b"d/f0".to_vec()));
    files
}

/// Do a few things to the files, and tell what.
fn change(files: &mut Files, random: &mut Random) -> Vec<String> {
    let mut done = Vec::new();
    for _ in 0..=random.below(4) {
        let names: Vec<String> = files.keys().cloned().collect();
        let name = names[random.below(names.len())].clone();
        let (mode, mut text) = files[&name].clone();
        let regular = mode != LINK;
        let what = random.one_of(&[
            "edit",
            "edit",
            "edit",
            "delete",
            "rename",
            "move",
            "mode",
            "mode",
            "crlf",
            "link",
            "file for directory",
            "binary",
            "end",
        ]);
        match what {
            "edit" if regular && name != "bin" => {
                let mut lines: Vec<Vec<u8>> = text.split(|b| *b == b'\n').map(Vec::from).collect();
                let at = random.below(lines.len().min(8)); // often close to each other
                lines[at] = format!("edit {}", random.below(3)).into_bytes();
                files.insert(name.clone(), (mode, lines.join(&b'\n')));
            }
            "delete" => drop(files.remove(&name)),
            "rename" if regular => {
                files.remove(&name);
                files.insert(format!("{name}-new"), (mode, text));
            }
            "move" => {
                for old in names.iter().filter(|n| n.starts_with("e/")) {
                    let file = files.remove(old).unwrap();
                    files.insert(old.replacen("e/", "moved/", 1), file);
                }
            }
            "mode" if regular => {
                let other = if mode == PLAIN { RUNS } else { PLAIN };
                files.insert(name.clone(), (other, text));
            }
            "crlf" if regular && name != "bin" => {
                let plain = String::from_utf8(text).unwrap().replace("\r\n", "\n");
                files.insert(
                    name.clone(),
                    (mode, plain.replace('\n', "\r\n").into_bytes()),
                );
            }
            "link" if files.contains_key("link") => {
                let to = format!("to{}", random.below(2));
                files.insert("link".into(), (LINK, to.into_bytes()));
            }
            "file for directory" => {
                files.retain(|n, _| !n.starts_with("d/deep"));
                files.insert("d/deep".into(), (PLAIN, b"now a file\n".to_vec()));
            }
            "binary" if files.contains_key("bin") => {
                let bin = files.get_mut("bin").unwrap();
                bin.1[0] = 1 + random.below(3) as u8;
            }
            "end" if files.contains_key("end") => {
                text = files["end"].1.clone();
                text.extend(random.one_of(&["\n", " x", "\nmore\n"]).bytes());
                files.get_mut("end").unwrap().1 = text;
            }
            _ => continue,
        }
        done.push(format!("{what} {name}"));
        if files.is_empty() {
            break;
        }
    }
    done
}

fn commit(out: &mut Vec<u8>, branch: &str, first: bool, files: &Files) {
    let mark = if first { "mark :1\n" } else { "" };
    let from = if first { "" } else { "from :1\n" };
    out.extend(
        format!(
            "commit refs/heads/{branch}\n{mark}committer T <t@example.com> 1700000000 +0000\n\
             data 1\nm\n{from}deleteall\n"
        )
        .bytes(),
    );
    for (name, (mode, text)) in files {
        out.extend(format!("M {mode} inline {name}\ndata {}\n", text.len()).bytes());
        out.extend(text);
        out.push(b'\n');
    }
}

#[test]
fn made_up_merges_are_those_of_git() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    git(repo, &["init", "-q", "-b", "main"], b"");
    git(repo, &["config", "user.name", "Tester"], b"");
    git(repo, &["config", "user.email", "t@example.com"], b"");
    git(repo, &["config", "commit.gpgsign", "false"], b"");

    let mut random = Random(11);
    let mut import = Vec::new();
    commit(&mut import, "main", true, &base());
    let mut stories = Vec::new();
    for i in 0..ROUNDS {
        stories.push(["ours", "theirs"].map(|side| {
            let mut files = base();
            let story = change(&mut files, &mut random);
            commit(&mut import, &format!("{side}{i}"), false, &files);
            story
        }));
    }
    git(repo, &["fast-import", "--quiet"], &import);
    git(repo, &["reset", "-q", "--hard"], b"");

    let pairs: String = (0..ROUNDS)
        .map(|i| format!("ours{i} theirs{i}\n"))
        .collect();
    let args = ["merge-tree", "--stdin", "--name-only", "--no-messages"];
    let merged = String::from_utf8(git(repo, &args, pairs.as_bytes())).unwrap();
    let mut parts = merged.split('\0');

    let (mut clean, mut conflicts, mut wrong) = (0, 0, Vec::new());
    for (i, story) in stories.iter().enumerate() {
        // Whether it is clean, the tree, and the files that conflict up to an empty name.
        let is_clean = parts.next().unwrap() == "1";
        let tree = parts.next().unwrap();
        let files: Vec<&str> = parts.by_ref().take_while(|name| !name.is_empty()).collect();

        let out = Command::new(env!("CARGO_BIN_EXE_fit"))
            .current_dir(repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["--json", "merge", &format!("theirs{i}")])
            .args(["--into", &format!("ours{i}")])
            .output()
            .unwrap();
        let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
        let code = out.status.code().unwrap();
        if is_clean {
            clean += 1;
            let rev = format!("ours{i}^{{tree}}");
            let got = String::from_utf8(git(repo, &["rev-parse", &rev], b"")).unwrap();
            if code != 0 || got.trim() != tree {
                wrong.push(format!(
                    "{i}: {story:?}\n  git merges it, fit: {code} {answer}"
                ));
            }
            continue;
        }
        conflicts += 1;
        let ours: BTreeSet<&str> = answer["error"]["details"]["files"]
            .as_array()
            .map_or(BTreeSet::new(), |all| {
                all.iter().filter_map(Value::as_str).collect()
            });
        // Git also renames what the other side did in a directory that one side moved, and fit does
        // not. Then the names differ, but it has to be about the same files.
        if code == 3 && story.iter().flatten().any(|what| what.starts_with("move")) {
            let plain = |name: &&str| {
                let last = name.rsplit('/').next().unwrap_or_default();
                last.split('~').next().unwrap_or_default().to_string()
            };
            let both: [BTreeSet<String>; 2] = [
                files.iter().map(plain).collect(),
                ours.iter().map(plain).collect(),
            ];
            if both[0] != both[1] {
                wrong.push(format!("{i}: {story:?}\n  git: {files:?}\n  fit: {ours:?}"));
            }
            continue;
        }
        // Git makes up a name for a file that is a directory on the other side. fit has no
        // such names, and may name the file as it is.
        let (made_up, real): (BTreeSet<&str>, BTreeSet<&str>) =
            files.iter().partition(|name| name.contains('~'));
        let as_is: BTreeSet<&str> = made_up.iter().filter_map(|n| n.split('~').next()).collect();
        let more = ours.difference(&real).all(|name| as_is.contains(name));
        if code != 3 || !real.is_subset(&ours) || !more {
            wrong.push(format!(
                "{i}: {story:?}\n  git: {files:?}\n  fit: {code} {answer}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(clean > 20 && conflicts > 10, "{clean} and {conflicts}");
}

#[test]
fn a_binary_file_can_change_while_the_other_side_makes_it_runnable() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    git(repo, &["init", "-q", "-b", "main"], b"");
    git(repo, &["config", "user.name", "Tester"], b"");
    git(repo, &["config", "user.email", "t@example.com"], b"");
    let file = |mode, text: &[u8]| Files::from([("tool".into(), (mode, text.to_vec()))]);
    let mut import = Vec::new();
    commit(&mut import, "main", true, &file(PLAIN, b"\0one"));
    commit(&mut import, "ours", false, &file(RUNS, b"\0one"));
    commit(&mut import, "theirs", false, &file(PLAIN, b"\0two"));
    git(repo, &["fast-import", "--quiet"], &import);
    git(repo, &["reset", "-q", "--hard"], b"");
    let out = Command::new(env!("CARGO_BIN_EXE_fit"))
        .current_dir(repo)
        .args(["merge", "theirs", "--into", "ours"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let entry = String::from_utf8(git(repo, &["ls-tree", "ours", "tool"], b"")).unwrap();
    assert!(entry.starts_with(RUNS), "{entry}");
    assert_eq!(git(repo, &["show", "ours:tool"], b""), b"\0two");
}
