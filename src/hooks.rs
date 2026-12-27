//! The hooks that people have set up for git, run the way git runs them.

use crate::error::{Error, Result};
use crate::git::text;
use crate::store::Repository;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// The file of a hook, if there is one that can run.
pub fn find(repo: &Repository, name: &str) -> Option<PathBuf> {
    find_from(repo, name, top(repo))
}

/// The same, where a relative `core.hooksPath` begins at `start`.
fn find_from(repo: &Repository, name: &str, start: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let configured = repo
        .config()
        .and_then(|c| c.get_path("core.hookspath"))
        .ok();
    let dir = match configured {
        Some(path) => start.join(path),
        None => repo.commondir().join("hooks"),
    };
    let hook = dir.join(name);
    let meta = std::fs::metadata(&hook).ok()?;
    (meta.is_file() && meta.permissions().mode() & 0o111 != 0).then_some(hook)
}

/// Where hooks run: the top of the working tree, or the repository if it has none.
fn top(repo: &Repository) -> &Path {
    repo.workdir().unwrap_or(repo.path())
}

/// Run a hook with `input`. `true` if it passed, or if there is none.
/// What it prints goes to standard error, as our own output is for programs to read.
pub fn run(repo: &Repository, name: &str, args: &[&str], input: &str) -> Result<bool> {
    let Some(hook) = find(repo, name) else {
        return Ok(true);
    };
    call(repo, &hook, args, input, None, false).map(|(passed, _)| passed)
}

/// Run a hook that is only told what was done. Like git, go on if it cannot run: failing now
/// would say that nothing was done.
pub fn tell(repo: &Repository, name: &str, args: &[&str], input: &str) {
    if let Err(e) = run(repo, name, args, input) {
        eprintln!("warning: {}", e.message);
    }
}

/// Run a hook, and also return what it said.
pub fn ask(repo: &Repository, name: &str, args: &[&str], input: &str) -> Result<(bool, String)> {
    let Some(hook) = find(repo, name) else {
        return Ok((true, String::new()));
    };
    call(repo, &hook, args, input, None, true)
}

/// Whose work the hooks for a new commit look at.
pub struct Proposal<'a> {
    /// What to say was not done if a hook refuses it, such as "committed".
    pub verb: &'a str,
    /// An index with the files, if it is not that of the working tree.
    pub index: Option<&'a Path>,
    /// The main working tree. Tools such as husky keep hooks in a directory that git
    /// ignores, which other working trees then lack.
    pub main: &'a Path,
}

const BEFORE_COMMIT: [&str; 3] = ["pre-commit", "prepare-commit-msg", "commit-msg"];

impl Proposal<'_> {
    fn find(&self, repo: &Repository, name: &str) -> Option<PathBuf> {
        let configured = repo.config().and_then(|c| c.get_path("core.hookspath"));
        // If the directory is there, a hook that it lacks was left out on purpose.
        let here = configured.is_ok_and(|path| top(repo).join(path).is_dir());
        find_from(repo, name, if here { top(repo) } else { self.main })
    }

    /// Whether any hook would run.
    pub fn has_hooks(&self, repo: &Repository) -> bool {
        BEFORE_COMMIT.iter().any(|n| self.find(repo, n).is_some())
    }

    /// Run the hooks that may refuse a commit, and return its message, which they may change.
    pub fn check(&self, repo: &Repository, message: &str) -> Result<String> {
        let file = repo.path().join("COMMIT_EDITMSG");
        fs::write(&file, format!("{}\n", message.trim_end()))?;
        let path = file.to_string_lossy().into_owned();
        let args: [&[&str]; 3] = [&[], &[&path, "message"], &[&path]];
        for (name, args) in BEFORE_COMMIT.into_iter().zip(args) {
            let Some(hook) = self.find(repo, name) else {
                continue;
            };
            let (passed, said) = call(repo, &hook, args, "", self.index, true)?;
            if !passed {
                return Err(Error::new(
                    "hook_failed",
                    format!(
                        "nothing was {}: the {name} hook refused it\n{said}",
                        self.verb
                    ),
                ));
            }
        }
        Ok(text(&fs::read(&file)?))
    }
}

fn call(
    repo: &Repository,
    hook: &Path,
    args: &[&str],
    input: &str,
    index: Option<&Path>,
    listen: bool,
) -> Result<(bool, String)> {
    let start = |mut cmd: Command| -> std::io::Result<Child> {
        if let Some(index) = index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        cmd.args(args)
            .current_dir(top(repo))
            .stdin(Stdio::piped())
            .stdout(std::io::stderr())
            .stderr(if listen {
                Stdio::piped()
            } else {
                Stdio::inherit()
            })
            .spawn()
    };
    let mut child = match start(Command::new(hook)) {
        // A script without a first line that says what runs it.
        Err(e) if e.raw_os_error() == Some(libc::ENOEXEC) => {
            let mut shell = Command::new("sh");
            shell.arg(hook);
            start(shell)
        }
        other => other,
    }
    .map_err(|e| {
        let why = format!("could not run the hook {}: {e}", hook.display());
        Error::new("hook_failed", why)
    })?;
    // It need not read what it is told.
    let told = child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes());
    match told {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => return Err(e.into()),
        _ => {}
    }
    let out = child.wait_with_output()?;
    Ok((out.status.success(), text(&out.stderr)))
}

/// Change refs, telling the hook that wants to know. Each change is the name with
/// the old and the new id, where all zeros stand for none.
pub fn around_refs<T>(
    repo: &Repository,
    changes: &[(&str, String, String)],
    change: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let name = "reference-transaction";
    if find(repo, name).is_none() {
        return change();
    }
    let lines: String = changes
        .iter()
        .map(|(name, old, new)| format!("{old} {new} {name}\n"))
        .collect();
    if !run(repo, name, &["prepared"], &lines)? {
        tell(repo, name, &["aborted"], &lines);
        return Err(Error::new(
            "hook_failed",
            "the hook reference-transaction did not allow the change",
        ));
    }
    let done = change();
    let state = if done.is_ok() { "committed" } else { "aborted" };
    tell(repo, name, &[state], &lines);
    done
}
