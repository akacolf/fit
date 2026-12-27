//! Access to git, by the cheapest route that gives git's own answer.
//!
//! Starting a git process costs far more than most of the questions we ask it,
//! so small jobs run in-process through libgit2. Whatever libgit2 cannot do, or
//! might do differently, goes to the git command, which stays the authority:
//! every in-process call falls back to it on any error.

use crate::clone;
use crate::error::{Error, Result};
use git2::{DiffOptions, IndexEntry, IndexTime, ObjectType, Oid, Repository, Signature};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

/// The git to run. On macOS, `/usr/bin/git` is a launcher that looks up the real
/// binary on every call and can double the cost, so do that lookup just once.
fn program() -> &'static Path {
    static PROGRAM: OnceLock<PathBuf> = OnceLock::new();
    PROGRAM.get_or_init(|| real_apple_git().unwrap_or_else(|| "git".into()))
}

fn real_apple_git() -> Option<PathBuf> {
    // DEVELOPER_DIR changes what the launcher picks; leave that case to it.
    if !cfg!(target_os = "macos") || std::env::var_os("DEVELOPER_DIR").is_some() {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    let first = std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|git| git.is_file())?;
    if first != Path::new("/usr/bin/git") {
        return None;
    }
    let selected = Path::new("/var/db/xcode_select_link");
    let developer_dir = if selected.exists() {
        selected
    } else {
        Path::new("/Library/Developer/CommandLineTools")
    };
    let git = developer_dir.join("usr/bin/git");
    git.is_file().then_some(git)
}

pub struct Git {
    dir: PathBuf,
    index: Option<PathBuf>,
    /// Lock on the private index. Git processes inherit it, see `with_index`.
    guard: Option<File>,
    /// Opened on first use; `None` if this repository needs the git command.
    lib: OnceLock<Option<Mutex<Repository>>>,
    /// Read on first use, see `config`.
    config: OnceLock<HashMap<String, String>>,
}

/// What a ref must hold for an update to go ahead.
#[derive(Clone, Copy)]
pub enum Expect<'a> {
    Anything,
    Missing,
    Id(&'a str),
}

/// Who a new commit is by.
#[derive(Clone, Copy)]
pub enum By<'a> {
    /// fit itself, for its own bookkeeping.
    Fit,
    /// Whoever git says is running this command.
    User,
    /// `Name <email>` of the author and of the committer.
    Someone(&'a str, &'a str),
}

/// One version of a conflicting file. Stage 1 is the common base, 2 is ours and
/// 3 is theirs.
pub struct Stage {
    pub stage: u8,
    pub mode: String,
    pub blob: String,
    pub path: String,
}

/// A file as an index has it.
pub struct IndexFile {
    /// On purpose, because its directory is left out.
    pub absent: bool,
    /// `<mode> <id> <stage>`, as `update-index --index-info` wants it.
    pub id: Vec<u8>,
}

/// Where a line came from.
pub struct Blame {
    pub commit: String,
    pub path: String,
    pub line: usize,
    pub text: String,
}

/// Variables that are set when fit runs inside a git hook, and would redirect
/// any git started from here.
pub const REDIRECTING_VARS: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
    "GIT_OBJECT_DIRECTORY",
];

/// A commit as stored, without interpreting it.
pub struct RawCommit {
    pub id: String,
    pub tree: String,
    pub message: String,
}

pub struct Merge {
    pub tree: String,
    pub conflicts: Vec<String>,
}

impl Git {
    pub fn at(dir: impl AsRef<Path>) -> Self {
        Self {
            dir: dir.as_ref().to_path_buf(),
            index: None,
            guard: None,
            lib: OnceLock::new(),
            config: OnceLock::new(),
        }
    }

    /// Use a private index, so the agent's own staging area is never touched.
    ///
    /// If fit is killed, a git it started can live on and still be writing the
    /// index. Each git therefore holds `guard` open as its standard input, and
    /// the lock lasts until the last of them is gone. So once we have the lock,
    /// a leftover `.lock` file belongs to nobody and would only block us.
    pub fn with_index(mut self, index: PathBuf, guard: File) -> Result<Self> {
        guard.lock()?;
        let mut stale = index.clone().into_os_string();
        stale.push(".lock");
        match std::fs::remove_file(stale) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        self.index = Some(index);
        self.guard = Some(guard);
        Ok(self)
    }

    /// Run `f` in-process. `None` means: ask the git command instead.
    pub fn fast<T>(
        &self,
        f: impl FnOnce(&Repository) -> std::result::Result<T, git2::Error>,
    ) -> Option<T> {
        let lib = self
            .lib
            .get_or_init(|| open_in_process(&self.dir).map(Mutex::new));
        f(&*lib.as_ref()?.lock().ok()?).ok()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(program());
        cmd.arg("-C").arg(&self.dir).args(args);
        for var in REDIRECTING_VARS {
            cmd.env_remove(var);
        }
        // Nobody is there to answer a question or to close an editor.
        cmd.env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", "true");
        if let Some(index) = &self.index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        cmd
    }

    /// Run git and return the output whatever the exit status.
    pub fn output(&self, args: &[&str]) -> Result<Output> {
        let stdin = match &self.guard {
            Some(guard) => Stdio::from(guard.try_clone()?),
            None => Stdio::null(),
        };
        self.command(args)
            .stdin(stdin)
            .output()
            .map_err(|e| Error::new("git_missing", format!("could not run git: {e}")))
    }

    /// Run git, require success and return stdout without the final newline.
    pub fn run(&self, args: &[&str]) -> Result<String> {
        let out = self.output(args)?;
        check(args, &out)?;
        Ok(text(&out.stdout))
    }

    /// Like `run`, with `input` on standard input.
    pub fn run_with(&self, args: &[&str], input: &[u8]) -> Result<String> {
        feed(self.command(args), args, input)
    }

    /// A setting, if it has a value. All of them are read at once, the first time,
    /// and by git: libgit2 does not know every way to configure it.
    pub fn config(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .all_config()?
            .get(&config_key(key))
            .filter(|value| !value.is_empty())
            .cloned())
    }

    /// Every setting as text, to notice when any of them changes.
    pub fn settings(&self) -> Result<String> {
        let all: BTreeMap<_, _> = self.all_config()?.iter().collect();
        Ok(format!("{all:?}"))
    }

    fn all_config(&self) -> Result<&HashMap<String, String>> {
        Ok(match self.config.get() {
            Some(all) => all,
            None => {
                let args = ["config", "--list", "-z"];
                let out = self.output(&args)?;
                check(&args, &out)?;
                // "<key>\n<value>", where the last one of a key counts.
                let read = split_nul(&out.stdout)
                    .iter()
                    .filter_map(|entry| entry.split_once('\n'))
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect();
                self.config.get_or_init(|| read)
            }
        })
    }

    /// Set the time of all files in the index, and note the new times there for those
    /// that did not change since git last looked. `false` if that is not possible
    /// in-process; some files may have the new time then.
    pub fn renew_files(&self, now: SystemTime) -> Result<bool> {
        // A file as new as the index may have changed right after git looked, without
        // getting another time. Git reads those again, and notes what it finds.
        if self.fast(|r| Ok(!recent(r, &r.index()?)?.is_empty())) == Some(true) {
            // Clocks of file systems can be this coarse.
            std::thread::sleep(Duration::from_millis(10));
            // It fails if a file did change, which is not a problem here.
            self.output(&["update-index", "-q", "--refresh"])?;
        }
        let done = self.fast(|r| {
            let mut index = r.index()?;
            let recent = recent(r, &index)?;
            let top = r
                .workdir()
                .ok_or_else(|| git2::Error::from_str("no working tree"))?;
            let files: Vec<_> = index
                .iter()
                .filter(|e| matches!(e.mode, 0o100644 | 0o100755))
                .collect();
            let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
            let renewed = std::thread::scope(|scope| {
                let workers: Vec<_> = files
                    .chunks(files.len().div_ceil(threads).max(1))
                    .map(|part| scope.spawn(|| renew_entries(top, part, now)))
                    .collect();
                workers
                    .into_iter()
                    .map(|w| w.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                    .collect::<std::io::Result<Vec<_>>>()
            })
            .map_err(|e| git2::Error::from_str(&e.to_string()))?;
            for entry in renewed.iter().flatten() {
                if !recent.contains(&entry.path) {
                    index.add(entry)?;
                }
            }
            index.write()
        });
        Ok(done.is_some())
    }

    /// Create a working tree with the files of `commit`. `from` is one that may have
    /// many of them already. Says whether files were cloned from there: if so, they have
    /// the times they have there, and not new ones.
    pub fn add_worktree(&self, path: &str, commit: &str, from: &Path) -> Result<bool> {
        if let Some(plan) = clone::Plan::new(from, commit) {
            let empty = ["worktree", "add", "--quiet", "--detach", "--no-checkout"];
            self.run(&[&empty[..], &["--", path, commit]].concat())?;
            if plan.fill(&self.dir.join(path), commit).is_ok() {
                return Ok(true);
            }
            self.run(&["worktree", "remove", "--force", "--", path])?;
        }
        let whole = ["worktree", "add", "--quiet", "--detach", "--"];
        self.run_parallel(&[&whole[..], &[path, commit]].concat())?;
        Ok(false)
    }

    /// Run a git command that writes many files.
    pub fn run_parallel(&self, args: &[&str]) -> Result<()> {
        // By default git writes one file at a time. Zero means one worker per
        // core; git still uses a single one if there are few files.
        let key = "checkout.workers";
        let chosen = match self.fast(|r| Ok(r.config()?.get_string(key).is_ok())) {
            Some(chosen) => chosen,
            None => self.config(key)?.is_some(),
        };
        let workers: &[&str] = if chosen {
            &[]
        } else {
            &["-c", "checkout.workers=0"]
        };
        self.run(&[workers, args].concat()).map(drop)
    }

    /// Run the hook that `git worktree add` runs when it has written the files.
    pub fn after_checkout(&self, commit: &str) -> Result<()> {
        let name = "post-checkout";
        if self.fast(|r| Ok(has_hook(r, &r.config()?, name))) == Some(false) {
            return Ok(());
        }
        let nothing = "0".repeat(commit.len());
        // Like there, a hook that fails does not undo the checkout.
        self.output(&[
            "hook",
            "run",
            "--ignore-missing",
            name,
            "--",
            &nothing,
            commit,
            "1",
        ])
        .map(drop)
    }

    /// Create a working tree with only some directories of `commit`, and the files
    /// next to and above them.
    pub fn add_sparse_worktree(&self, path: &str, commit: &str, only: &[String]) -> Result<()> {
        let empty = ["worktree", "add", "--quiet", "--detach", "--no-checkout"];
        self.run(&[&empty[..], &["--", path, commit]].concat())?;
        let new = Git::at(self.dir.join(path));
        let dirs: Vec<&str> = only.iter().map(String::as_str).collect();
        let set = ["sparse-checkout", "set", "--cone", "--end-of-options"];
        new.run(&[&set[..], &dirs].concat())
            .and_then(|_| new.run(&["read-tree", "-m", "-u", commit]))
            .map(drop)
            .inspect_err(|_| {
                let _ = self.run(&["worktree", "remove", "--force", "--", path]);
            })
    }

    /// Every file in the index by path.
    pub fn index_entries(&self) -> Result<HashMap<Vec<u8>, IndexFile>> {
        let args = ["ls-files", "-t", "--stage", "-z"];
        let out = self.output(&args)?;
        check(&args, &out)?;
        // "<letter> <mode> <id> <stage>\t<path>", where S stands for skip-worktree.
        Ok(out
            .stdout
            .split(|b| *b == 0)
            .filter_map(|line| {
                let tab = line.iter().position(|b| *b == b'\t')?;
                let file = IndexFile {
                    absent: line[0] == b'S',
                    id: line.get(2..tab)?.to_vec(),
                };
                Some((line[tab + 1..].to_vec(), file))
            })
            .collect())
    }

    /// The branch that is checked out here. `None` if HEAD is detached.
    pub fn current_branch(&self) -> Option<String> {
        let found = self.fast(|r| {
            let head = r.find_reference("HEAD")?;
            // Let git deal with names that are unusual in any way.
            head.symbolic_target()
                .ok()
                .flatten()
                .and_then(|name| name.strip_prefix("refs/heads/"))
                .map(String::from)
                .ok_or_else(|| git2::Error::from_str("not on a branch"))
        });
        found.or_else(|| {
            self.run(&["symbolic-ref", "--short", "--quiet", "HEAD"])
                .ok()
        })
    }

    /// Like `output`, for commands that talk to a remote.
    pub fn remote_output(&self, args: &[&str]) -> Result<Output> {
        self.networked(args, Stdio::null())
    }

    /// Run any git command for the user, who may be piping something into it.
    pub fn pass_through(&self, args: &[&str]) -> Result<Output> {
        self.networked(args, Stdio::inherit())
    }

    /// The same, with the output going where that of fit goes.
    pub fn pass_through_shown(&self, args: &[&str]) -> Result<ExitStatus> {
        self.network_command(args)?
            .status()
            .map_err(|e| Error::new("git_missing", format!("could not run git: {e}")))
    }

    fn networked(&self, args: &[&str], stdin: Stdio) -> Result<Output> {
        self.network_command(args)?
            .stdin(stdin)
            .output()
            .map_err(|e| Error::new("git_missing", format!("could not run git: {e}")))
    }

    fn network_command(&self, args: &[&str]) -> Result<Command> {
        let mut cmd = self.command(args);
        // Like GIT_TERMINAL_PROMPT, but for ssh: fail instead of asking for a
        // passphrase or about an unknown host. Leave any ssh of the user's own.
        let chosen = ["GIT_SSH_COMMAND", "GIT_SSH"]
            .iter()
            .any(|var| std::env::var_os(var).is_some())
            || self.config("core.sshCommand")?.is_some();
        if !chosen {
            cmd.env("GIT_SSH_COMMAND", "ssh -oBatchMode=yes");
        }
        Ok(cmd)
    }

    /// Run a command that talks to a remote, and require success.
    pub fn remote(&self, args: &[&str]) -> Result<()> {
        let out = self.remote_output(args)?;
        check(args, &out).map_err(|e| Error::new("remote_failed", e.message))
    }

    /// Ask git's credential helpers for a sign-in, without letting any of them
    /// open a window or a browser.
    pub fn credential(&self, asked: &[u8]) -> Result<String> {
        let args = ["-c", "core.askPass=", "credential", "fill"];
        let mut cmd = self.command(&args);
        cmd.env("GCM_INTERACTIVE", "never")
            .env_remove("GIT_ASKPASS")
            .env_remove("SSH_ASKPASS");
        feed(cmd, &args, asked)
    }

    pub fn succeeds(&self, args: &[&str]) -> Result<bool> {
        Ok(self.output(args)?.status.success())
    }

    /// Resolve a revision to a full commit id.
    pub fn commit_id(&self, rev: &str) -> Result<String> {
        // In `:/text`, all that follows is searched for, and only commits are found.
        let spec = if rev.starts_with(":/") {
            rev.to_string()
        } else {
            format!("{rev}^{{commit}}")
        };
        if let Some(id) = self.fast(|r| Ok(r.revparse_single(&spec)?.id().to_string())) {
            return Ok(id);
        }
        self.run(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ])
        .map_err(|_| Error::new("unknown_revision", format!("no such commit: {rev}")))
    }

    pub fn tree_of(&self, commit: &str) -> Result<String> {
        let spec = format!("{commit}^{{tree}}");
        if let Some(id) = self.fast(|r| Ok(r.revparse_single(&spec)?.id().to_string())) {
            return Ok(id);
        }
        self.run(&["rev-parse", "--verify", &spec])
    }

    /// Up to `limit` commits from `rev` back along first parents.
    pub fn first_parents(&self, rev: &str, limit: usize) -> Result<Vec<RawCommit>> {
        let found = self.fast(|r| {
            let mut next = Some(
                r.revparse_single(rev)?
                    .peel(ObjectType::Commit)?
                    .into_commit()
                    .map_err(|_| git2::Error::from_str("not a commit"))?,
            );
            let mut all = Vec::new();
            while let Some(commit) = next.take().filter(|_| all.len() < limit) {
                let message = String::from_utf8_lossy(commit.message_bytes()).into_owned();
                // Checkpoints sit on top of ordinary history, which can be huge.
                let ours = message.starts_with(CHECKPOINT_PREFIX);
                all.push(RawCommit {
                    id: commit.id().to_string(),
                    tree: commit.tree_id().to_string(),
                    message,
                });
                if ours && commit.parent_count() > 0 {
                    next = Some(commit.parent(0)?);
                }
            }
            Ok(all)
        });
        if let Some(all) = found {
            return Ok(all);
        }
        let out = self.run(&[
            "rev-list",
            "--first-parent",
            "--no-commit-header",
            "--format=%x01%H%x02%T%x02%B",
            &format!("--max-count={limit}"),
            "--end-of-options",
            rev,
        ])?;
        // JSON escapes control characters, so \x01 and \x02 cannot appear in
        // a checkpoint.
        Ok(out
            .split('\u{1}')
            .skip(1)
            .map_while(|record| {
                let mut parts = record.splitn(3, '\u{2}');
                Some(RawCommit {
                    id: parts.next()?.to_string(),
                    tree: parts.next()?.to_string(),
                    message: parts.next()?.to_string(),
                })
            })
            .collect())
    }

    /// The commits that `tip` has and `base` does not, oldest first, taking each
    /// merge as a whole.
    pub fn landed_since(&self, base: &str, tip: &str) -> Result<Vec<String>> {
        let range = format!("{base}..{tip}");
        let list = self.run(&["rev-list", "--first-parent", "--reverse", &range])?;
        Ok(list.lines().map(String::from).collect())
    }

    pub fn is_ancestor(&self, ancestor: &str, of: &str) -> Result<bool> {
        if ancestor == of {
            return Ok(true);
        }
        let found =
            self.fast(|r| r.graph_descendant_of(Oid::from_str(of)?, Oid::from_str(ancestor)?));
        match found {
            Some(yes) => Ok(yes),
            None => self.succeeds(&["merge-base", "--is-ancestor", ancestor, of]),
        }
    }

    /// How many commits `tip` has that `base` does not.
    pub fn count_ahead(&self, base: &str, tip: &str) -> Result<u64> {
        if base == tip {
            return Ok(0);
        }
        let found = self.fast(|r| r.graph_ahead_behind(Oid::from_str(tip)?, Oid::from_str(base)?));
        if let Some((ahead, _)) = found {
            return Ok(ahead as u64);
        }
        self.run(&["rev-list", "--count", &format!("{base}..{tip}")])?
            .parse()
            .map_err(|_| Error::new("git_failed", "git rev-list did not return a number"))
    }

    /// Update one of fit's own refs, if it still holds what we expect.
    pub fn update_ref(&self, name: &str, id: &str, expect: Expect) -> Result<()> {
        let done = self.fast(|r| {
            let oid = Oid::from_str(id)?;
            with_fsync(|| match expect {
                Expect::Anything => r.reference(name, oid, true, "fit").map(drop),
                Expect::Missing => r.reference(name, oid, false, "fit").map(drop),
                Expect::Id(old) => r
                    .reference_matching(name, oid, true, Oid::from_str(old)?, "fit")
                    .map(drop),
            })
        });
        if done.is_some() {
            return Ok(());
        }
        let mut args = vec!["update-ref", name, id];
        match expect {
            Expect::Anything => {}
            // An empty old value means "must not exist yet".
            Expect::Missing => args.push(""),
            Expect::Id(old) => args.push(old),
        }
        self.run(&args).map(drop)
    }

    /// The tree for an index file, writing any tree objects that are missing.
    pub fn write_tree(&self) -> Result<String> {
        if let Some(index) = &self.index {
            let tree = self.fast(|r| git2::Index::open(index)?.write_tree_to(r));
            if let Some(tree) = tree {
                return Ok(tree.to_string());
            }
        }
        self.run(&["write-tree"])
    }

    /// Create a commit object.
    pub fn commit_tree(
        &self,
        tree: &str,
        parents: &[&str],
        message: &str,
        by: By,
    ) -> Result<String> {
        if let By::Fit = by {
            let id = self.fast(|r| {
                let fit = Signature::now("fit", "fit@localhost")?;
                let tree = r.find_tree(Oid::from_str(tree)?)?;
                let parents = parents
                    .iter()
                    .map(|p| r.find_commit(Oid::from_str(p)?))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let parents: Vec<_> = parents.iter().collect();
                r.commit(None, &fit, &fit, message, &tree, &parents)
            });
            if let Some(id) = id {
                return Ok(id.to_string());
            }
        }
        let mut args = vec!["commit-tree"];
        if !matches!(by, By::Fit)
            && self
                .output(&["config", "--type=bool", "--get", "commit.gpgsign"])?
                .stdout
                == b"true\n"
        {
            args.push("-S");
        }
        for parent in parents {
            args.extend(["-p", parent]);
        }
        args.extend(["-F", "-", tree]);

        let mut cmd = self.command(&args);
        let people = match by {
            By::User => None,
            By::Fit => Some(("fit <fit@localhost>", "fit <fit@localhost>")),
            By::Someone(author, committer) => Some((author, committer)),
        };
        if let Some((author, committer)) = people {
            for (role, person) in [("AUTHOR", author), ("COMMITTER", committer)] {
                let (name, email) = person
                    .trim_end_matches('>')
                    .rsplit_once(" <")
                    .unwrap_or((person, ""));
                cmd.env(format!("GIT_{role}_NAME"), name)
                    .env(format!("GIT_{role}_EMAIL"), email);
            }
        }
        feed(cmd, &args, message.as_bytes())
    }

    /// `Name <email>` that git would use for a role: `AUTHOR` or `COMMITTER`.
    pub fn identity(&self, role: &str) -> Result<String> {
        let ident = self.run(&["var", &format!("GIT_{role}_IDENT")])?;
        // It ends in a time and a time zone.
        let end = ident.rfind('>').map_or(ident.len(), |i| i + 1);
        Ok(ident[..end].to_string())
    }

    /// The contents of a file as stored.
    pub fn blob(&self, id: &str) -> Result<Vec<u8>> {
        if let Some(bytes) = self.fast(|r| Ok(r.find_blob(Oid::from_str(id)?)?.content().to_vec()))
        {
            return Ok(bytes);
        }
        let args = ["cat-file", "blob", id];
        let out = self.output(&args)?;
        check(&args, &out)?;
        Ok(out.stdout)
    }

    /// `mode` and object id of a path in a tree, if it is there.
    pub fn entry(&self, tree: &str, path: &str) -> Result<Option<(String, String)>> {
        let args = ["--literal-pathspecs", "ls-tree", "-z", tree, "--", path];
        let out = self.output(&args)?;
        check(&args, &out)?;
        Ok(split_nul(&out.stdout).first().and_then(|line| {
            let mut words = line.split('\t').next()?.split(' ');
            let mode = words.next()?.to_string();
            Some((mode, words.nth(1)?.to_string()))
        }))
    }

    /// Which commit last changed a line, following only first parents. Without
    /// `rev`, start from the file on disk.
    pub fn blame(&self, rev: Option<&str>, path: &str, line: usize) -> Result<Blame> {
        let range = format!("{line},{line}");
        let mut args = vec!["blame", "--porcelain", "--first-parent", "-L", &range];
        args.extend(rev);
        args.extend(["--", path]);
        let out = self.run(&args)?;
        let bad = || Error::new("git_failed", "git blame gave no answer");
        let mut lines = out.lines();
        let mut head = lines.next().ok_or_else(bad)?.split(' ');
        let commit = head.next().ok_or_else(bad)?.to_string();
        let line = head.next().and_then(|n| n.parse().ok()).ok_or_else(bad)?;
        let mut found = Blame {
            commit,
            line,
            path: path.to_string(),
            text: String::new(),
        };
        for l in lines {
            if let Some(name) = l.strip_prefix("filename ") {
                found.path = unquote(name);
            } else if let Some(text) = l.strip_prefix('\t') {
                found.text = text.to_string();
            }
        }
        Ok(found)
    }

    /// Three-way merge of two commits, without touching any working tree.
    pub fn merge(&self, ours: &str, theirs: &str) -> Result<Merge> {
        let args = [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            ours,
            theirs,
        ];
        let out = self.output(&args)?;
        // Exit status 1 means "merged with conflicts"; above that is an error.
        if !matches!(out.status.code(), Some(0 | 1)) {
            check(&args, &out)?;
        }
        let mut fields = split_nul(&out.stdout).into_iter();
        let tree = fields
            .next()
            .ok_or_else(|| Error::new("git_failed", "git merge-tree returned nothing"))?;
        Ok(Merge {
            tree,
            conflicts: fields
                .map(|path| real_name(&path, ours, theirs))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        })
    }

    /// Every stored version of the files that conflict when merging.
    pub fn conflict_stages(&self, ours: &str, theirs: &str) -> Result<Vec<Stage>> {
        let args = [
            "merge-tree",
            "--write-tree",
            "--no-messages",
            "-z",
            ours,
            theirs,
        ];
        let out = self.output(&args)?;
        if !matches!(out.status.code(), Some(0 | 1)) {
            check(&args, &out)?;
        }
        // After the tree: "<mode> <blob> <stage>\t<path>".
        Ok(split_nul(&out.stdout)
            .iter()
            .skip(1)
            .filter_map(|record| {
                let (info, path) = record.split_once('\t')?;
                let mut words = info.split(' ');
                Some(Stage {
                    mode: words.next()?.to_string(),
                    blob: words.next()?.to_string(),
                    stage: words.next()?.parse().ok()?,
                    path: real_name(path, ours, theirs),
                })
            })
            .collect())
    }

    /// Every file at or below a path in a tree, or in all of it, as mode, object id and path.
    pub fn files_under(&self, tree: &str, path: &str) -> Result<Vec<(String, String, String)>> {
        let mut args = vec![
            "--literal-pathspecs",
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            tree,
            "--",
        ];
        // An empty one, for everything, is not a path to git.
        args.extend(Some(path).filter(|p| !p.is_empty()));
        let out = self.output(&args)?;
        check(&args, &out)?;
        Ok(split_nul(&out.stdout)
            .iter()
            .filter_map(|line| {
                let (info, path) = line.split_once('\t')?;
                let mut words = info.split(' ');
                let mode = words.next()?.to_string();
                Some((mode, words.nth(1)?.to_string(), path.to_string()))
            })
            .collect())
    }

    /// The files that differ, each with git's letter for how: `A`, `M`, `D` or `T`.
    pub fn changes(&self, from: &str, to: &str) -> Result<Vec<(String, String)>> {
        let args = [
            "diff-tree",
            "-r",
            "--name-status",
            "--no-renames",
            "-z",
            from,
            to,
        ];
        let out = self.output(&args)?;
        check(&args, &out)?;
        Ok(split_nul(&out.stdout)
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[status, path]| (status.clone(), path.clone()))
            .collect())
    }

    /// The files of the commit before this one, or none for the very first.
    pub fn tree_before(&self, commit: &str) -> Result<String> {
        if let Ok(parent) = self.commit_id(&format!("{commit}^1")) {
            return self.tree_of(&parent);
        }
        // In a shallow clone, a commit can only seem to be the first.
        if self.run(&["rev-parse", "--is-shallow-repository"])? == "true" {
            return Err(Error::new(
                "shallow_clone",
                format!(
                    "the commit before {commit} is not in this shallow clone; run: fit git fetch --unshallow"
                ),
            ));
        }
        self.run_with(&["mktree"], b"")
    }

    pub fn changed_files(&self, from: &str, to: &str) -> Result<Vec<String>> {
        let found = self.fast(|r| {
            let tree = |rev: &str| r.find_object(Oid::from_str(rev)?, None)?.peel_to_tree();
            let mut options = DiffOptions::new();
            options.include_typechange(true);
            let diff =
                r.diff_tree_to_tree(Some(&tree(from)?), Some(&tree(to)?), Some(&mut options))?;
            Ok(diff
                .deltas()
                .filter_map(|d| {
                    let path = d.new_file().path_bytes().or(d.old_file().path_bytes())?;
                    Some(String::from_utf8_lossy(path).into_owned())
                })
                .collect())
        });
        if let Some(files) = found {
            return Ok(files);
        }
        let args = [
            "diff-tree",
            "-r",
            "--name-only",
            "--no-renames",
            "-z",
            from,
            to,
        ];
        let out = self.output(&args)?;
        check(&args, &out)?;
        Ok(split_nul(&out.stdout))
    }
}

/// How the message of every checkpoint begins.
pub const CHECKPOINT_PREFIX: &str = "fit: ";

/// Open a repository in-process, unless it uses something that git honours and
/// libgit2 ignores. Formats libgit2 does not know fail to open by themselves.
fn open_in_process(dir: &Path) -> Option<Repository> {
    // FIT_GIT_ONLY is a way out, and lets the tests cover the fallback.
    for var in [
        "FIT_GIT_ONLY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CEILING_DIRECTORIES",
    ] {
        if std::env::var_os(var).is_some() {
            return None;
        }
    }
    let none: [&str; 0] = [];
    let repo = Repository::open_ext(dir, git2::RepositoryOpenFlags::empty(), none).ok()?;
    let config = repo.config().ok()?.snapshot().ok()?;
    // Group-writable repositories, a chosen level of durability, and refs that
    // are not plain files: there, the HEAD file is only a placeholder.
    for key in [
        "core.sharedrepository",
        "core.fsync",
        "core.fsyncmethod",
        "extensions.refstorage",
    ] {
        if config.get_entry(key).is_ok() {
            return None;
        }
    }
    // libgit2 runs no hooks; this one is told about every ref update.
    if has_hook(&repo, &config, "reference-transaction") {
        return None;
    }
    if repo
        .references_glob("refs/replace/*")
        .ok()?
        .next()
        .is_some()
    {
        return None;
    }
    Some(repo)
}

pub fn renew_file(path: &Path, now: SystemTime) -> std::io::Result<Metadata> {
    let file = File::open(path)?;
    file.set_modified(now)?;
    file.metadata()
}

/// An index entry with the size and times of a file, as git would write it.
pub fn index_entry(entry: &IndexEntry, found: &Metadata) -> IndexEntry {
    // Git, too, keeps only the lower 32 bits of all of these.
    let time = |secs: i64, nanos: i64| IndexTime::new(secs as i32, nanos as u32);
    IndexEntry {
        ctime: time(found.ctime(), found.ctime_nsec()),
        mtime: time(found.mtime(), found.mtime_nsec()),
        dev: found.dev() as u32,
        ino: found.ino() as u32,
        mode: entry.mode,
        uid: found.uid(),
        gid: found.gid(),
        file_size: found.len() as u32,
        id: entry.id,
        flags: entry.flags,
        flags_extended: entry.flags_extended,
        path: entry.path.clone(),
    }
}

/// The files in the index that changed at the same time as it, or later.
fn recent(
    repo: &Repository,
    index: &git2::Index,
) -> std::result::Result<HashSet<Vec<u8>>, git2::Error> {
    let written = std::fs::metadata(repo.path().join("index"))
        .map_err(|e| git2::Error::from_str(&e.to_string()))?;
    let written = (written.mtime() as i32, written.mtime_nsec() as u32);
    Ok(index
        .iter()
        .filter(|e| (e.mtime.seconds(), e.mtime.nanoseconds()) >= written)
        .map(|e| e.path)
        .collect())
}

/// Give files a new time. Returns the index entries, as git would write them, of
/// those that were as the index says. Git has to read the others, which something
/// else changed, such as a hook.
fn renew_entries(
    top: &Path,
    entries: &[IndexEntry],
    now: SystemTime,
) -> std::io::Result<Vec<IndexEntry>> {
    entries
        .iter()
        .map(|e| {
            let path = top.join(OsStr::from_bytes(&e.path));
            let before = match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() => meta,
                _ => return Ok(None), // deleted or replaced: git will see that
            };
            let found = renew_file(&path, now)?;
            let known = index_entry(e, &before);
            let same = known.mtime == e.mtime
                && known.ctime == e.ctime
                && known.ino == e.ino
                && known.file_size == e.file_size
                && (e.mode == 0o100755) == (before.mode() & 0o100 != 0);
            Ok(same.then(|| index_entry(e, &found)))
        })
        .filter_map(std::io::Result::transpose)
        .collect()
}

fn has_hook(repo: &Repository, config: &git2::Config, name: &str) -> bool {
    let hooks = match config.get_path("core.hookspath") {
        Ok(path) => repo.workdir().unwrap_or(repo.path()).join(path),
        Err(_) => repo.commondir().join("hooks"),
    };
    hooks.join(name).exists()
}

/// Flush refs to disk before they take effect, so that a power cut cannot leave
/// a workspace pointing at nothing. libgit2 does not do this by default.
fn with_fsync<T>(f: impl FnOnce() -> T) -> T {
    // The setting is global, so only one thread at a time may rely on it.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let set = |on: std::ffi::c_int| {
        // SAFETY: the option takes one int. libgit2 is initialised, because a
        // repository is open, and the lock above keeps other threads out.
        unsafe {
            libgit2_sys::git_libgit2_opts(
                libgit2_sys::GIT_OPT_ENABLE_FSYNC_GITDIR as std::ffi::c_int,
                on,
            )
        };
    };
    set(1);
    let result = f();
    set(0);
    result
}

/// Run a git command with something to read.
fn feed(mut cmd: Command, args: &[&str], input: &[u8]) -> Result<String> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Dropping stdin at the end of the statement closes the pipe. A write error
    // means git exited early, which the status check reports better.
    let _ = child.stdin.take().expect("stdin is piped").write_all(input);
    let out = child.wait_with_output()?;
    check(args, &out)?;
    Ok(text(&out.stdout))
}

/// How git lists a setting: only the part between the first and the last dot,
/// such as a branch name, keeps its case.
fn config_key(key: &str) -> String {
    match (key.find('.'), key.rfind('.')) {
        (Some(first), Some(last)) => format!(
            "{}{}{}",
            key[..first].to_lowercase(),
            &key[first..last],
            key[last..].to_lowercase()
        ),
        _ => key.to_lowercase(),
    }
}

/// Where a file and a directory have the same name, git calls the file
/// `name~<commit>`. Our commits are temporary, so that would mean nothing.
fn real_name(path: &str, ours: &str, theirs: &str) -> String {
    match path.rsplit_once('~') {
        Some((name, id)) if id == ours || id == theirs => name.to_string(),
        _ => path.to_string(),
    }
}

/// Undo git's quoting of unusual file names, as in `"caf\\303\\251"`.
fn unquote(name: &str) -> String {
    let Some(inner) = name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) else {
        return name.to_string();
    };
    let mut out = Vec::new();
    let mut bytes = inner.bytes();
    while let Some(b) = bytes.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        out.push(match bytes.next() {
            Some(b'a') => 7,
            Some(b'b') => 8,
            Some(b't') => b'\t',
            Some(b'n') => b'\n',
            Some(b'v') => 11,
            Some(b'f') => 12,
            Some(b'r') => b'\r',
            // Three octal digits.
            Some(d @ b'0'..=b'3') => {
                let mut digit = || bytes.next().map_or(0, |d| d.wrapping_sub(b'0') & 7);
                ((d - b'0') << 6) | (digit() << 3) | digit()
            }
            Some(other) => other,
            None => break,
        });
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn check(args: &[&str], out: &Output) -> Result<()> {
    if out.status.success() {
        return Ok(());
    }
    let stderr = text(&out.stderr);
    Err(Error::new(
        "git_failed",
        format!("git {} failed: {stderr}", args[0]),
    ))
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim_end().to_string()
}

pub fn split_nul(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}
