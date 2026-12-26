//! Access to git, by the cheapest route that gives git's own answer.
//!
//! Starting a git process costs far more than most of the questions we ask it,
//! so small jobs run in-process through libgit2. Whatever libgit2 cannot do, or
//! might do differently, goes to the git command, which stays the authority:
//! every in-process call falls back to it on any error.

use crate::error::{Error, Result};
use git2::{DiffOptions, ObjectType, Oid, Repository, Signature};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, OnceLock};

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
    /// Opened on first use; `None` if this repository needs the git command.
    lib: OnceLock<Option<Mutex<Repository>>>,
}

/// What a ref must hold for an update to go ahead.
#[derive(Clone, Copy)]
pub enum Expect<'a> {
    Anything,
    Missing,
    Id(&'a str),
}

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
            lib: OnceLock::new(),
        }
    }

    /// Use a private index, so the agent's own staging area is never touched.
    pub fn with_index(mut self, index: PathBuf) -> Self {
        self.index = Some(index);
        self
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
        // These are set when fit runs inside a git hook and would redirect us.
        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_PREFIX",
            "GIT_OBJECT_DIRECTORY",
        ] {
            cmd.env_remove(var);
        }
        cmd.env("LC_ALL", "C").env("GIT_TERMINAL_PROMPT", "0");
        if let Some(index) = &self.index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        cmd
    }

    /// Run git and return the output whatever the exit status.
    pub fn output(&self, args: &[&str]) -> Result<Output> {
        self.command(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| Error::new("git_missing", format!("could not run git: {e}")))
    }

    /// Run git, require success and return stdout without the final newline.
    pub fn run(&self, args: &[&str]) -> Result<String> {
        let out = self.output(args)?;
        check(args, &out)?;
        Ok(text(&out.stdout))
    }

    pub fn succeeds(&self, args: &[&str]) -> Result<bool> {
        Ok(self.output(args)?.status.success())
    }

    /// Resolve a revision to a full commit id.
    pub fn commit_id(&self, rev: &str) -> Result<String> {
        let spec = format!("{rev}^{{commit}}");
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

    /// Create a commit object. With `as_fit`, it is authored by fit itself.
    pub fn commit_tree(
        &self,
        tree: &str,
        parents: &[&str],
        message: &str,
        as_fit: bool,
    ) -> Result<String> {
        if as_fit {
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
        if !as_fit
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
        if as_fit {
            for role in ["AUTHOR", "COMMITTER"] {
                cmd.env(format!("GIT_{role}_NAME"), "fit")
                    .env(format!("GIT_{role}_EMAIL"), "fit@localhost");
            }
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        // Dropping stdin at the end of the statement closes the pipe. A write
        // error means git exited early, which the status check reports better.
        let _ = child
            .stdin
            .take()
            .expect("stdin is piped")
            .write_all(message.as_bytes());
        let out = child.wait_with_output()?;
        check(&args, &out)?;
        Ok(text(&out.stdout))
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
            conflicts: fields.collect(),
        })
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
    let hooks = match config.get_path("core.hookspath") {
        Ok(path) => repo.workdir().unwrap_or(repo.path()).join(path),
        Err(_) => repo.commondir().join("hooks"),
    };
    if hooks.join("reference-transaction").exists() {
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

/// Flush refs to disk before they take effect, so that a power cut cannot leave
/// a workspace pointing at nothing. libgit2 does not do this by default.
fn with_fsync<T>(f: impl FnOnce() -> T) -> T {
    let set = |on: std::ffi::c_int| {
        // SAFETY: the option takes one int. libgit2 is initialised, because a
        // repository is open, and fit never updates refs from several threads.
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

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim_end().to_string()
}

fn split_nul(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}
