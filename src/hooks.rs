//! The hooks that people have set up for git, run the way git runs them.

use crate::error::{Error, Result};
use crate::git::text;
use git2::Repository;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// The file of a hook, if there is one that can run.
pub fn find(repo: &Repository, name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let configured = repo
        .config()
        .and_then(|c| c.get_path("core.hookspath"))
        .ok();
    let dir = match configured {
        Some(path) => top(repo).join(path),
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
    call(repo, name, args, input, false).map(|(passed, _)| passed)
}

/// Run a hook, and also return what it said.
pub fn ask(repo: &Repository, name: &str, args: &[&str], input: &str) -> Result<(bool, String)> {
    call(repo, name, args, input, true)
}

fn call(
    repo: &Repository,
    name: &str,
    args: &[&str],
    input: &str,
    listen: bool,
) -> Result<(bool, String)> {
    let Some(hook) = find(repo, name) else {
        return Ok((true, String::new()));
    };
    let start = |mut cmd: Command| -> std::io::Result<Child> {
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
    let mut child = match start(Command::new(&hook)) {
        // A script without a first line that says what runs it.
        Err(e) if e.raw_os_error() == Some(libc::ENOEXEC) => {
            let mut shell = Command::new("sh");
            shell.arg(&hook);
            start(shell)
        }
        other => other,
    }
    .map_err(|e| Error::new("hook_failed", format!("could not run the hook {name}: {e}")))?;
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
        run(repo, name, &["aborted"], &lines)?;
        return Err(Error::new(
            "hook_failed",
            "the hook reference-transaction did not allow the change",
        ));
    }
    let done = change();
    let state = if done.is_ok() { "committed" } else { "aborted" };
    run(repo, name, &[state], &lines)?;
    done
}
