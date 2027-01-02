//! Talking to servers over HTTP and ssh, against those that come with git.

#![cfg(unix)] // the stand-ins for curl and ssh are scripts

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// "me:s3cret"
const LOGIN: &str = "Basic bWU6czNjcmV0";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

struct Site {
    _dir: tempfile::TempDir,
    home: PathBuf,
    /// The PATH, with a `git` in front that fails.
    path: std::ffi::OsString,
}

fn script(file: &Path, text: &str) {
    fs::write(file, text).unwrap();
    fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Site {
    /// A place with a repository `hub.git` of three commits.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(dir.path()).unwrap();
        let bin = home.join("bin");
        fs::create_dir(&bin).unwrap();
        script(
            &bin.join("git"),
            "#!/bin/sh\necho git was run >&2\nexit 97\n",
        );
        script(&bin.join("gh"), "#!/bin/sh\nexit 1\n");
        let old = std::env::var_os("PATH").unwrap();
        let all = std::iter::once(bin).chain(std::env::split_paths(&old));
        let path = std::env::join_paths(all).unwrap();
        fs::write(
            home.join("gitconfig"),
            "[user]\n\tname = T\n\temail = t@example.com\n[init]\n\tdefaultBranch = main\n\
             [credential]\n\thelper = \"!false\"\n",
        )
        .unwrap();
        let s = Self {
            _dir: dir,
            home,
            path,
        };
        let work = s.home.join("work");
        fs::create_dir(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        git(&work, &["config", "user.name", "T"]);
        git(&work, &["config", "user.email", "t@example.com"]);
        for i in 0..3 {
            fs::write(work.join("n.txt"), i.to_string()).unwrap();
            git(&work, &["add", "."]);
            git(&work, &["commit", "-q", "-m", &format!("n {i}")]);
        }
        git(&s.home, &["clone", "-q", "--bare", "work", "hub.git"]);
        s
    }

    fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fit"));
        cmd.current_dir(dir)
            .arg("--json")
            .args(args)
            .env("PATH", &self.path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_GLOBAL", self.home.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GIT_SSH");
        cmd
    }

    fn hub(&self) -> PathBuf {
        self.home.join("hub.git")
    }

    /// Everything that can be done with a remote.
    fn try_all(&self, url: &str, with: &dyn Fn(&mut Command)) {
        let run = |dir: &Path, args: &[&str]| {
            let mut cmd = self.command(dir, args);
            with(&mut cmd);
            let out = cmd.output().unwrap();
            let json: Value = serde_json::from_slice(&out.stdout).unwrap();
            (json, String::from_utf8_lossy(&out.stderr).into_owned())
        };
        let ok = |dir: &Path, args: &[&str]| {
            let (json, said) = run(dir, args);
            assert_eq!(json["ok"], true, "fit {args:?}: {json} {said}");
            json
        };
        ok(&self.home, &["clone", url, "whole"]);
        let whole = self.home.join("whole");
        assert_eq!(fs::read_to_string(whole.join("n.txt")).unwrap(), "2");
        assert_eq!(
            git(&whole, &["status", "--porcelain", "-b"]),
            "## main...origin/main"
        );
        assert_eq!(git(&whole, &["rev-list", "--count", "main"]), "3");

        ok(&self.home, &["clone", url, "part", "--depth", "1"]);
        let part = self.home.join("part");
        assert_eq!(git(&part, &["rev-list", "--count", "main"]), "1");
        ok(&part, &["fetch", "--unshallow"]);
        assert_eq!(git(&part, &["rev-list", "--count", "main"]), "3");
        git(&part, &["fsck", "--strict"]);

        // More than fits into one buffer.
        let mut big = String::new();
        for i in 0..200_000u64 {
            big += &format!("{:x}\n", i.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        }
        ok(&whole, &["spawn", "one"]);
        let one = self.home.join("whole.fit/one");
        fs::write(one.join("big.txt"), big).unwrap();
        let landed = ok(&one, &["land", "-m", "big"]);
        assert_eq!(ok(&whole, &["push"])["pushed"], true);
        assert_eq!(git(&self.hub(), &["rev-parse", "main"]), landed["commit"]);
        assert_eq!(ok(&whole, &["push"])["pushed"], false);
        git(&self.hub(), &["fsck", "--strict"]);

        // Someone who is behind.
        ok(&part, &["spawn", "two"]);
        let two = self.home.join("part.fit/two");
        fs::write(two.join("two.txt"), "two").unwrap();
        ok(&two, &["land", "-m", "two"]);
        assert_eq!(run(&part, &["push"]).0["error"]["code"], "behind_remote");
        assert_eq!(ok(&part, &["pull"])["result"], "merged");
        ok(&part, &["push"]);
        ok(&whole, &["pull"]);
        assert!(whole.join("two.txt").exists());

        // Branches and tags.
        ok(&whole, &["branch", "topic"]);
        ok(&whole, &["push", "topic"]);
        ok(&part, &["fetch"]);
        ok(&whole, &["tag", "v1", "-m", "one", "--push"]);
        assert_eq!(git(&self.hub(), &["cat-file", "-t", "v1"]), "tag");
        ok(
            &whole,
            &["tag", "v1", "--delete", "--push", "--remote", "origin"],
        );
        assert_eq!(git(&self.hub(), &["tag"]), "");
        ok(
            &whole,
            &[
                "branch", "topic", "--delete", "--push", "--remote", "origin",
            ],
        );
        assert_eq!(git(&self.hub(), &["branch", "--list", "topic"]), "");
        ok(&self.home.join("whole"), &["fetch", "--prune"]);

        // What the server says about a refusal gets through.
        let hook = self.hub().join("hooks/pre-receive");
        script(&hook, "#!/bin/sh\necho not on fridays >&2\nexit 1\n");
        ok(&whole, &["branch", "other"]);
        let (json, _) = run(&whole, &["push", "other"]);
        assert_eq!(json["error"]["code"], "push_rejected", "{json}");
        let message = json["error"]["message"].as_str().unwrap();
        assert!(message.contains("not on fridays"), "{message}");
    }
}

#[test]
fn remotes_work_over_ssh() {
    let s = Site::new();
    // Runs here what it was asked to run there. The hidden git is for fit only.
    let real = std::env::var("PATH").unwrap();
    let ssh = s.home.join("ssh.sh");
    script(
        &ssh,
        &format!("#!/bin/sh\nfor last; do :; done\nPATH='{real}'\nexec sh -c \"$last\"\n"),
    );
    let url = format!("me@example.com:{}", s.hub().display());
    s.try_all(&url, &|cmd| {
        cmd.env("GIT_SSH_COMMAND", &ssh);
    });
    // What ssh says when it cannot connect.
    script(&ssh, "#!/bin/sh\necho host key is unknown >&2\nexit 255\n");
    let out = s
        .command(&s.home, &["clone", &url, "x"])
        .env("GIT_SSH_COMMAND", &ssh)
        .output()
        .unwrap();
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["error"]["code"], "remote_failed");
    let message = json["error"]["message"].as_str().unwrap();
    assert!(message.contains("host key is unknown"), "{message}");
    assert!(!s.home.join("x").exists());
}

/// Serve `root` with git's own program for that, to those who sign in.
fn serve(root: PathBuf, private: bool) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (root, log) = (root.clone(), log.clone());
            std::thread::spawn(move || answer(stream.unwrap(), &root, private, &log));
        }
    });
    (url, seen)
}

fn answer(stream: TcpStream, root: &Path, private: bool, log: &Mutex<Vec<String>>) {
    let mut to = stream.try_clone().unwrap();
    let mut from = BufReader::new(stream);
    let mut first = String::new();
    from.read_line(&mut first).unwrap();
    let mut words = first.split(' ');
    let (method, target) = (words.next().unwrap(), words.next().unwrap());
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (mut length, mut kind, mut login) = (0, String::new(), String::new());
    loop {
        let mut line = String::new();
        from.read_line(&mut line).unwrap();
        let Some((name, value)) = line.trim_end().split_once(": ") else {
            break;
        };
        match name.to_lowercase().as_str() {
            "content-length" => length = value.parse().unwrap(),
            "content-type" => kind = value.to_string(),
            "authorization" => login = value.to_string(),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    from.read_exact(&mut body).unwrap();
    log.lock().unwrap().push(format!("{method} {path} {login}"));
    if private && login != LOGIN {
        let _ = to.write_all(
            b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\n\
              Content-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    }
    let mut child = Command::new("git")
        .arg("http-backend")
        .env("GIT_PROJECT_ROOT", root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("REMOTE_USER", "me")
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("REQUEST_METHOD", method)
        .env("CONTENT_TYPE", kind)
        .env("CONTENT_LENGTH", length.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let feed = std::thread::spawn(move || drop(stdin.write_all(&body)));
    let out = child.wait_with_output().unwrap().stdout;
    feed.join().unwrap();
    let head = String::from_utf8_lossy(&out[..out.len().min(200)]).into_owned();
    let status = match head.strip_prefix("Status: ") {
        Some(rest) => rest.lines().next().unwrap().trim().to_string(),
        None => "200 OK".into(),
    };
    let _ = to.write_all(format!("HTTP/1.1 {status}\r\nConnection: close\r\n").as_bytes());
    let _ = to.write_all(&out);
}

#[test]
fn remotes_work_over_http() {
    let s = Site::new();
    let (url, _) = serve(s.home.clone(), false);
    s.try_all(&format!("{url}/hub.git"), &|_| {});
}

#[test]
fn a_server_that_is_not_found_at_first_is_tried_again() {
    let s = Site::new();
    let (url, seen) = serve(s.home.clone(), false);
    let url = format!("{url}/hub.git");
    let real = std::env::var("PATH").unwrap();
    let left = s.home.join("left");
    script(
        &s.home.join("bin/curl"),
        &format!(
            "#!/bin/sh\nPATH='{real}'\nleft=$(cat '{0}')\nif [ \"$left\" -gt 0 ]; then\n\
             echo $((left - 1)) > '{0}'\necho 'Could not resolve host' >&2\nexit 6\nfi\n\
             exec curl \"$@\"\n",
            left.display()
        ),
    );
    fs::write(&left, "1000").unwrap();
    let clone = || s.command(&s.home, &["clone", &url, "x"]).output().unwrap();
    let out = clone();
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["error"]["code"], "remote_failed", "{json}");
    assert!(seen.lock().unwrap().is_empty());
    fs::write(&left, "2").unwrap();
    let out = clone();
    assert!(out.status.success(), "{out:?}");
    assert!(s.home.join("x/n.txt").exists());
}

/// Commits of agents, which no server knows, and newer than all others.
fn many_checkpoints(dir: &Path) {
    let mut all = String::new();
    for i in 0..300 {
        all += &format!(
            "commit refs/fit/ws/x\ncommitter T <t@example.com> {} +0000\ndata 2\nc\n",
            4_000_000_000u64 + i
        );
        if i == 0 {
            all += "from refs/heads/main^0\n";
        }
        all += &format!("M 100644 inline c\ndata 4\n{i:03}\n\n");
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(all.as_bytes()).unwrap();
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

/// The objects in the newest pack.
fn received(dir: &Path) -> usize {
    let packs = fs::read_dir(dir.join(".git/objects/pack")).unwrap();
    let packs = packs.map(|p| p.unwrap().path());
    let newest = packs
        .filter(|p| p.extension().is_some_and(|e| e == "idx"))
        .max_by_key(|p| p.metadata().unwrap().modified().unwrap())
        .unwrap();
    let shown = git(dir, &["verify-pack", "-v", newest.to_str().unwrap()]);
    let object = |line: &&str| line.len() > 41 && line.as_bytes()[40] == b' ';
    shown.lines().filter(object).count()
}

#[test]
fn only_what_is_new_is_asked_for_and_only_once() {
    let s = Site::new();
    let work = s.home.join("work");
    // A big file that changes a little comes as a difference to what is here.
    let mut text: String = (0..5000).map(|i| format!("line {}\n", i * 7919)).collect();
    fs::write(work.join("big.txt"), &text).unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "big"]);
    let hub = s.hub();
    git(&work, &["push", "-q", hub.to_str().unwrap(), "main"]);
    let (url, seen) = serve(s.home.clone(), false);
    let url = format!("{url}/hub.git");
    let ok = |dir: &Path, args: &[&str]| {
        let before = seen.lock().unwrap().len();
        let out = s.command(dir, args).output().unwrap();
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["ok"], true, "fit {args:?}: {json}");
        let asked = seen.lock().unwrap()[before..].to_vec();
        (json, asked)
    };
    ok(&s.home, &["clone", &url, "ours"]);
    git(&s.home, &["clone", "-q", &url, "theirs"]);
    let (ours, theirs) = (s.home.join("ours"), s.home.join("theirs"));
    many_checkpoints(&ours);

    text += "one more\n";
    fs::write(work.join("big.txt"), &text).unwrap();
    git(&work, &["commit", "-qam", "more"]);
    git(&work, &["tag", "light"]);
    git(&work, &["tag", "-a", "-m", "v1", "v1"]);
    git(&work, &["branch", "topic", "HEAD~2"]);
    git(&work, &["push", "-q", "--all", hub.to_str().unwrap()]);
    git(&work, &["push", "-q", "--tags", hub.to_str().unwrap()]);
    let (_, asked) = ok(&ours, &["fetch"]);
    assert_eq!(
        asked,
        ["GET /hub.git/info/refs ", "POST /hub.git/git-upload-pack "]
    );
    // A commit, its tree, the file, the tag, and at most what the file is made from.
    assert!(received(&ours) <= 5, "{}", received(&ours));
    git(&ours, &["fsck", "--strict"]);
    git(&theirs, &["fetch", "-q"]);
    let refs = |dir: &Path| {
        let places = ["refs/remotes", "refs/tags", "refs/heads"];
        git(dir, &[&["for-each-ref"], &places[..]].concat())
    };
    assert_eq!(refs(&ours), refs(&theirs));

    // Nothing new needs no more than the list, in both directions.
    let (_, asked) = ok(&ours, &["fetch"]);
    assert_eq!(asked, ["GET /hub.git/info/refs "]);
    ok(&ours, &["pull"]);
    let (json, asked) = ok(&ours, &["push"]);
    assert_eq!(json["pushed"], false);
    assert_eq!(asked, ["GET /hub.git/info/refs "]);

    // The branch was written anew there, so that its newest commit here is not in it.
    git(&work, &["checkout", "-q", "topic"]);
    fs::write(work.join("n.txt"), "other").unwrap();
    git(&work, &["commit", "-qam", "other"]);
    git(&work, &["push", "-qf", hub.to_str().unwrap(), "topic:main"]);
    ok(&ours, &["fetch"]);
    git(&theirs, &["fetch", "-q"]);
    let there = |dir: &Path| git(dir, &["for-each-ref", "refs/remotes", "refs/tags"]);
    assert_eq!(there(&ours), there(&theirs));
}

#[test]
fn a_clone_on_the_same_computer_takes_the_packs() {
    let s = Site::new();
    let work = s.home.join("work");
    git(&work, &["gc", "-q"]);
    fs::write(work.join("loose.txt"), "loose").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "loose"]);
    git(&work, &["tag", "-a", "-m", "v1", "v1"]);
    let clone = |to: &str| {
        let trace = s.home.join(format!("trace-{to}"));
        let mut cmd = s.command(&s.home, &["clone", "work", to]);
        let out = cmd.env("FIT_TRACE", &trace).output().unwrap();
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        let quick = fs::read_to_string(trace).is_ok_and(|t| t.contains("took the packs"));
        (json, quick)
    };
    let same = |to: &str| {
        let new = s.home.join(to);
        git(&new, &["fsck", "--strict"]);
        for name in ["HEAD", "v1", "HEAD~3"] {
            assert_eq!(
                git(&new, &["rev-parse", name]),
                git(&work, &["rev-parse", name])
            );
        }
        assert_eq!(git(&new, &["status", "--porcelain"]), "");
    };
    let (json, quick) = clone("one");
    assert!(json["ok"] == true && quick, "{json}");
    same("one");

    // Checkpoints are no branches, so the clone does not have them as any.
    many_checkpoints(&work);
    let (json, quick) = clone("two");
    assert!(json["ok"] == true && quick, "{json}");
    same("two");
    assert_eq!(git(&s.home.join("two"), &["for-each-ref", "refs/fit"]), "");
    // Nor those of them that are in no pack.
    fs::write(work.join("unused"), "unused").unwrap();
    let unused = git(&work, &["hash-object", "-w", "unused"]);
    fs::remove_file(work.join("unused")).unwrap();
    let (json, quick) = clone("without");
    assert!(json["ok"] == true && quick, "{json}");
    same("without");
    let all = ["cat-file", "--batch-all-objects", "--batch-check"];
    assert!(git(&work, &all).contains(&unused));
    assert!(!git(&s.home.join("without"), &all).contains(&unused));
    git(&work, &["update-ref", "-d", "refs/fit/ws/x"]);

    // A damaged byte is noticed, and the original stays as it is.
    git(&work, &["gc", "-q", "--prune=now"]);
    let pack = || {
        let all = fs::read_dir(work.join(".git/objects/pack")).unwrap();
        let mut all = all.map(|p| p.unwrap().path());
        all.find(|p| p.extension().is_some_and(|e| e == "pack"))
            .unwrap()
    };
    let (path, aside) = (pack(), s.home.join("aside"));
    let good = fs::read(&path).unwrap();
    for at in [good.len() / 2, good.len() - 5] {
        let mut bad = good.clone();
        bad[at] ^= 0x10;
        fs::rename(&path, &aside).unwrap();
        fs::write(&path, bad).unwrap();
        let (_, quick) = clone("damaged");
        assert!(!quick, "{at}");
        let _ = fs::remove_dir_all(s.home.join("damaged"));
        fs::remove_file(&path).unwrap();
        fs::rename(&aside, &path).unwrap();
    }
    let (json, quick) = clone("again");
    assert!(json["ok"] == true && quick, "{json}");
    same("again");
    fs::remove_dir_all(s.home.join("again")).unwrap();
    assert!(fs::read(pack()).unwrap() == good);

    // An object that is missing there is noticed, although nothing here needs it yet.
    let old = git(&work, &["rev-parse", "HEAD~1^{tree}"]);
    git(&work, &["gc", "-q", "--prune=now"]);
    let pack = fs::read_dir(work.join(".git/objects/pack")).unwrap();
    let packs: Vec<_> = pack.map(|p| p.unwrap().path()).collect();
    for path in packs {
        let moved = s.home.join(path.file_name().unwrap());
        fs::rename(&path, &moved).unwrap();
        if moved.extension().is_some_and(|e| e == "pack") {
            let input = fs::File::open(&moved).unwrap();
            let mut unpack = Command::new("git");
            unpack.arg("-C").arg(&work).args(["unpack-objects", "-q"]);
            assert!(unpack.stdin(input).status().unwrap().success());
        }
    }
    let (json, quick) = clone("three");
    assert!(json["ok"] == true && quick, "{json}");
    same("three");
    fs::remove_file(work.join(".git/objects").join(&old[..2]).join(&old[2..])).unwrap();
    let (json, _) = clone("four");
    assert_eq!(json["ok"], false, "{json}");
    assert!(!s.home.join("four").exists());
}

#[test]
fn passwords_come_from_helpers_and_stay_secret() {
    let s = Site::new();
    let (url, seen) = serve(s.home.clone(), true);
    let url = format!("{url}/hub.git");
    let clone = |to: &str| {
        let out = s.command(&s.home, &["clone", &url, to]).output().unwrap();
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let json = clone("x");
    assert_eq!(json["error"]["code"], "remote_failed", "{json}");
    let message = json["error"]["message"].as_str().unwrap();
    assert!(message.contains("sign-in"), "{message}");

    // The first helper is wrong, and is told so. The second one is right.
    let told = s.home.join("told");
    for (name, password) in [("bad", "wrong"), ("good", "s3cret")] {
        script(
            &s.home.join(name),
            &format!(
                "#!/bin/sh\necho {name} $1 >> '{}'\ntest $1 = get && \
                 printf 'username=me\\npassword={password}\\n'\n",
                told.display()
            ),
        );
    }
    let config = s.home.join("gitconfig");
    let helpers = format!(
        "[credential]\n\thelper =\n\thelper = {0}/bad\n\thelper = {0}/good\n",
        s.home.display()
    );
    fs::write(&config, fs::read_to_string(&config).unwrap() + &helpers).unwrap();
    // A curl that writes down its arguments.
    let curl = s.home.join("bin/curl");
    let args = s.home.join("args");
    let real = std::env::var("PATH").unwrap();
    script(
        &curl,
        &format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\nPATH='{real}'\nexec curl \"$@\"\n",
            args.display()
        ),
    );
    let json = clone("y");
    assert_eq!(json["ok"], true, "{json}");
    assert_eq!(
        fs::read_to_string(told).unwrap(),
        "bad get\nbad erase\ngood get\ngood store\n"
    );
    let args = fs::read_to_string(args).unwrap();
    assert!(!args.is_empty() && !args.contains("s3cret"), "{args}");
    assert!(seen.lock().unwrap().last().unwrap().ends_with(LOGIN));
}
