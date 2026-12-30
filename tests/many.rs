//! Many agents in one repository at once, with git running too.

mod os;

use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {said}");
    String::from_utf8(out.stdout).unwrap().trim_end().into()
}

fn fit_raw(dir: &Path, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_fit"))
        .current_dir(dir)
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        let said = String::from_utf8_lossy(&out.stderr);
        panic!("fit {args:?}: {e}\n{said}")
    })
}

/// What it said, or `None` if it failed for a reason that is no fault.
fn fit(dir: &Path, args: &[&str], may_fail: &[&str]) -> Option<Value> {
    let said = fit_raw(dir, args);
    if said["ok"] == true {
        return Some(said);
    }
    let code = said["error"]["code"].as_str().unwrap();
    assert!(may_fail.contains(&code), "fit {args:?}: {said}");
    None
}

fn repository() -> (TempDir, PathBuf) {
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
    fs::write(repo.join("a.txt"), "a\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    (tmp, repo)
}

/// The same numbers for the same seed.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }
}

/// What agents were told, to compare with what is there in the end.
#[derive(Default)]
struct Told {
    saves: Vec<String>,
    /// The commit, its message, and the files that were in the workspace.
    landed: Vec<(String, String, Vec<String>)>,
}

/// One agent, in one workspace after the other.
fn work(repo: &Path, me: usize, steps: usize, holders: &Mutex<HashMap<String, usize>>) -> Told {
    let mut dice = Dice(0x9e37_79b9_7f4a_7c15 ^ (me as u64 + 1) << 20);
    let mut told = Told::default();
    let name = format!("agent{me}");
    let let_go = || holders.lock().unwrap().retain(|_, holder| *holder != me);
    let mut ws: Option<PathBuf> = None;
    for step in 0..steps {
        let Some(dir) = ws.clone() else {
            // The same name again: nothing may be left of the one before.
            let new = fit(repo, &["spawn", &name], &[]).unwrap();
            ws = Some(new["workspace"]["path"].as_str().unwrap().into());
            continue;
        };
        match dice.roll(12) {
            0..=3 => {
                fs::write(dir.join(format!("{me}-{step}.txt")), format!("{step}\n")).unwrap();
                let saved = fit(&dir, &["checkpoint", "-m", "work"], &[]).unwrap();
                let id = saved["checkpoint"]["id"].as_str().unwrap();
                told.saves.push(id.into());
            }
            4 => drop(fit(&dir, &["undo"], &["nothing_to_undo"])),
            5 => drop(fit(&dir, &["sync"], &[]).unwrap()),
            6 => {
                let task = format!("task {}", dice.roll(2));
                if fit(&dir, &["claim", &task], &["claimed"]).is_some() {
                    let before = holders.lock().unwrap().insert(task.clone(), me);
                    assert!(
                        before.is_none_or(|b| b == me),
                        "{task}: {before:?} and {me}"
                    );
                }
            }
            7 => {
                let_go();
                fit(&dir, &["claim", "--release"], &[]).unwrap();
            }
            8 | 9 => {
                let message = format!("landing {me} {step}");
                let mine = format!("{me}-");
                let files = fs::read_dir(&dir).unwrap();
                let files = files.map(|f| f.unwrap().file_name().into_string().unwrap());
                let files = files.filter(|f| f.starts_with(&mine)).collect();
                let mut args = vec!["land", "-m", &message];
                if dice.roll(2) == 0 {
                    args.extend(["--verify", "exit 0"]);
                }
                let landed = fit(&dir, &args, &[]).unwrap();
                assert_eq!(landed["warning"], Value::Null, "{landed}");
                if landed["landed"] == true {
                    let commit = landed["commit"].as_str().unwrap().into();
                    told.landed.push((commit, message, files));
                }
            }
            10 => {
                let_go();
                fit(&dir, &["drop"], &[]).unwrap();
                ws = None;
            }
            _ => drop(fit(repo, &["gc"], &["busy"])),
        }
    }
    let_go();
    told
}

fn leftovers(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            leftovers(&path, found);
        } else if path.extension().is_some_and(|e| e == "lock" || e == "tmp") {
            found.push(path);
        }
    }
}

#[test]
fn whatever_agents_do_at_once_all_that_they_were_told_is_true() {
    let var = |name: &str, or: usize| {
        let given = std::env::var(name).ok();
        given.map_or(or, |v| v.parse().unwrap())
    };
    // More of them by hand, to look for what is rare.
    let (agents, steps) = (var("FIT_TEST_AGENTS", 4), var("FIT_TEST_STEPS", 25));
    let (_tmp, repo) = repository();
    let holders = Mutex::default();
    let over = AtomicBool::new(false);
    let told: Vec<Told> = std::thread::scope(|scope| {
        let (repo, holders, over) = (&repo, &holders, &over);
        // What an editor or a person does meanwhile.
        let other = scope.spawn(move || {
            while !over.load(Ordering::Relaxed) {
                // It gives up after a second if someone has the lock.
                let mut pack = Command::new("git");
                pack.arg("-C").arg(repo).args(["pack-refs", "--all"]);
                pack.output().unwrap();
                git(repo, &["status", "--porcelain"]);
                fit(repo, &["list"], &[]).unwrap();
            }
        });
        let all: Vec<_> = (0..agents)
            .map(|me| scope.spawn(move || work(repo, me, steps, holders)))
            .collect();
        let told: Vec<_> = all.into_iter().map(|agent| agent.join()).collect();
        over.store(true, Ordering::Relaxed);
        other.join().unwrap();
        told.into_iter().map(|t| t.unwrap()).collect()
    });

    // Each save is still in the history of a workspace, or in that of one that was dropped.
    let kept = git(&repo, &["rev-list", "--glob=refs/fit/*"]);
    let kept: Vec<&str> = kept.lines().collect();
    let commits = git(&repo, &["log", "--format=%H %s", "main"]);
    let files = git(&repo, &["ls-tree", "--name-only", "main"]);
    let files: Vec<&str> = files.lines().collect();
    for told in &told {
        for save in &told.saves {
            assert!(kept.contains(&save.as_str()), "{save} is gone");
        }
        for (commit, message, theirs) in &told.landed {
            let line = format!("{commit} {message}");
            assert_eq!(commits.lines().filter(|l| *l == line).count(), 1, "{line}");
            let same = commits.lines().filter(|l| l.ends_with(message)).count();
            assert_eq!(same, 1, "{message}\n{commits}");
            for file in theirs {
                assert!(files.contains(&file.as_str()), "{file} of {line} is gone");
            }
        }
    }
    let landed: usize = told.iter().map(|t| t.landed.len()).sum();
    assert_eq!(commits.lines().count(), landed + 1, "{commits}");
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    git(&repo, &["fsck", "--no-dangling"]);
    let mut left = Vec::new();
    leftovers(&repo.join(".git"), &mut left);
    assert!(left.is_empty(), "{left:?}");
}

fn spawn(repo: &Path, name: &str) -> PathBuf {
    let new = fit(repo, &["spawn", name], &[]).unwrap();
    new["workspace"]["path"].as_str().unwrap().into()
}

/// Run `during` while `meanwhile` holds something, for long enough that it is noticed.
fn while_held<T: Send>(held: impl Send, during: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        let running = scope.spawn(during);
        std::thread::sleep(Duration::from_millis(500));
        drop(held);
        running.join().unwrap()
    })
}

struct Lock(PathBuf);

impl Lock {
    /// As git and libgit2 take one.
    fn new(file: PathBuf) -> Self {
        fs::File::create_new(&file).unwrap();
        Self(file)
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        fs::remove_file(&self.0).unwrap();
    }
}

/// One of fit's own locks.
fn own_lock(repo: &Path, name: &str) -> fs::File {
    let file = fs::File::create(repo.join(".git/fit/locks").join(name)).unwrap();
    file.lock().unwrap();
    file
}

#[test]
fn a_ref_that_git_is_changing_is_waited_for() {
    let (_tmp, repo) = repository();
    let ws = spawn(&repo, "one");
    let refs = repo.join(".git/refs");
    fs::write(ws.join("new.txt"), "new\n").unwrap();
    let lock = Lock::new(refs.join("fit/ws/one.lock"));
    while_held(lock, || fit(&ws, &["checkpoint"], &[]).unwrap());
    let lock = Lock::new(refs.join("heads/main.lock"));
    let landed = while_held(lock, || fit(&ws, &["land", "-m", "new"], &[]).unwrap());
    assert_eq!(landed["landed"], true);

    fit(&repo, &["gc"], &[]).unwrap();
    let lock = Lock::new(repo.join(".git/packed-refs.lock"));
    while_held(lock, || fit(&ws, &["drop"], &[]).unwrap());
    assert!(!ws.exists());
    spawn(&repo, "one");
}

#[test]
fn a_hook_that_hears_of_a_landing_can_use_fit() {
    let (_tmp, repo) = repository();
    let ws = spawn(&repo, "one");
    let hook = repo.join(".git/hooks/post-merge");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    let exe = env!("CARGO_BIN_EXE_fit").replace('\\', "/");
    // They need the locks on all workspaces and on the repository.
    let script =
        format!("#!/bin/sh\n'{exe}' list && '{exe}' branch \"seen-$(git rev-parse HEAD)\"\n");
    fs::write(&hook, script).unwrap();
    os::make_runnable(&hook);
    for verify in [&[][..], &["--verify", "exit 0"]] {
        fs::write(ws.join("new.txt"), format!("{verify:?}\n")).unwrap();
        let mut landing = Command::new(env!("CARGO_BIN_EXE_fit"))
            .current_dir(&ws)
            .args([&["land", "-m", "new"], verify].concat())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while landing.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(120) {
                landing.kill().unwrap();
                panic!("the hook and the landing wait for each other");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let tip = git(&repo, &["rev-parse", "main"]);
        git(&repo, &["rev-parse", "--verify", &format!("seen-{tip}")]);
    }
}

#[test]
fn two_landings_from_one_workspace_keep_their_messages() {
    let (_tmp, repo) = repository();
    let ws = spawn(&repo, "one");
    let hook = repo.join(".git/hooks/commit-msg");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    // Slow, and it says which files it was asked about.
    let script = "#!/bin/sh\nsleep 1\ngit diff --cached --name-only >> \"$1\"\nsleep 1\n";
    fs::write(&hook, script).unwrap();
    os::make_runnable(&hook);
    let names = ["one", "two"];
    for name in names {
        fs::write(ws.join(name), "x\n").unwrap();
    }
    std::thread::scope(|scope| {
        for name in names {
            let args = ["land", "-m", name, "--path", name];
            let ws = &ws;
            // Each lands its own file. The other one may have made the files newer.
            scope.spawn(move || fit(ws, &args, &["changed_during_hooks"]));
        }
    });
    let landed = git(&repo, &["log", "--format=%H", "main"]);
    assert!(landed.lines().count() > 1);
    for commit in landed.lines() {
        let message = git(&repo, &["log", "-1", "--format=%B", commit]);
        let files = git(&repo, &["show", "--format=", "--name-only", commit]);
        if message != "init" {
            assert_eq!(message, format!("{files}\n{files}"));
        }
    }
}

#[test]
fn whoever_only_looks_at_a_workspace_does_not_work_there() {
    let (_tmp, repo) = repository();
    let (one, two) = (spawn(&repo, "one"), spawn(&repo, "two"));
    fit(&one, &["claim", "x"], &[]).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    // As `fit list` holds it.
    let lock = own_lock(&repo, "one");
    while_held(lock, || {
        fit(&two, &["claim", "x", "--take", "--idle", "0"], &[]).unwrap()
    });
}

#[test]
fn a_workspace_that_is_gone_claims_nothing() {
    let (_tmp, repo) = repository();
    let one = spawn(&repo, "one");
    let lock = own_lock(&repo, "_claims");
    std::thread::scope(|scope| {
        let claim = scope.spawn(|| fit_raw(&one, &["claim", "x"]));
        std::thread::sleep(Duration::from_millis(500));
        // As at the end of `fit drop`.
        let file = repo.join(".git/fit/workspaces/one.json");
        let content = fs::read(&file).unwrap();
        fs::remove_file(&file).unwrap();
        drop(lock);
        let said = claim.join().unwrap();
        // If it is slow, it does not even find the workspace.
        assert_eq!(said["ok"], false, "{said}");
        fs::write(&file, content).unwrap();
    });
    let list = fit(&repo, &["claim"], &[]).unwrap();
    assert_eq!(list["claims"], serde_json::json!([]));
}
