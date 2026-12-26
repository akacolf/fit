//! Thin wrapper around git plumbing commands.

use crate::error::{Error, Result};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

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
        }
    }

    /// Use a private index, so the agent's own staging area is never touched.
    pub fn with_index(mut self, index: PathBuf) -> Self {
        self.index = Some(index);
        self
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
        self.run(&["rev-parse", "--verify", &format!("{commit}^{{tree}}")])
    }

    /// Create a commit object. With `as_fit`, it is authored by fit itself.
    pub fn commit_tree(
        &self,
        tree: &str,
        parents: &[&str],
        message: &str,
        as_fit: bool,
    ) -> Result<String> {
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
