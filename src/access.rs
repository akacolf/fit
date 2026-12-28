//! Which commands only look, and how they do that where nothing can be written.
//!
//! To look, fit saves objects, locks and what it found out about files, all of it in `.git`.
//! In a sandbox that protects `.git`, the commands that only look do so in a temporary
//! directory instead, with a copy of fit's own small files. All others stop before they
//! change anything: half of their work may be allowed, and without locks it is not safe.

use crate::error::{Error, Result};
use serde_json::json;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// These only look, whatever their options and arguments are. The rules that `fit guide
/// permissions` prints are made from this, so nothing may be in it that changes files,
/// branches or anything on GitHub, or that runs a command it is given.
pub const READING: &[&str] = &[
    "status",
    "list",
    "log",
    "diff",
    "history",
    "base",
    "files",
    "grep",
    "why",
    "conflicts",
    "overlaps",
    "moves",
    "retro",
    "guide",
    "agents list",
    "remote list",
    "pr list",
    "pr show",
    "pr diff",
    "pr comments",
    "pr checks",
    "issue list",
    "issue show",
    "run list",
    "run show",
    "run watch",
    "release list",
    "release show",
    "repo show",
];

/// These change only a workspace or what fit knows on this computer. They run no command that
/// they are given, and `fit undo` or the same command takes them back.
pub const LOCAL: &[&str] = &[
    "save", "undo", "sync", "restore", "pick", "revert", "resolve", "only", "claim", "fetch",
];

/// These run whatever command they are given, as with `--verify`, `--setup` or `--run`.
pub const RUNNING: &[&str] = &[
    "start",
    "spawn",
    "checkpoint",
    "land",
    "deliver",
    "check",
    "bisect",
];

/// These only look if nothing comes after them.
const LISTING: &[&str] = &["branch", "tag", "claim", "remote", "agents"];

static LOOKING: OnceLock<bool> = OnceLock::new();
static SCRATCH: OnceLock<PathBuf> = OnceLock::new();

/// Say what is about to run: the name of the command, and all that was typed.
pub fn begin(command: &str, args: &[String]) {
    let _ = LOOKING.set(only_looks(command, args));
}

fn only_looks(command: &str, args: &[String]) -> bool {
    let alone = || args.iter().filter(|a| *a != "--json").count() == 1;
    // `show --output` writes a file, but where the user says, and never over another.
    READING.contains(&command) || command == "show" || (LISTING.contains(&command) && alone())
}

/// The temporary directory, if this command has to do with one.
pub fn scratch() -> Option<&'static Path> {
    SCRATCH.get().map(PathBuf::as_path)
}

/// Where objects go then.
pub fn scratch_objects() -> Option<PathBuf> {
    scratch().map(|dir| dir.join("objects"))
}

/// Make sure that fit can keep its files in `state`, or give another place for them.
pub fn state(state: PathBuf) -> Result<PathBuf> {
    match prepare(&state) {
        Ok(()) => Ok(state),
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            if LOOKING.get() != Some(&true) {
                return Err(Error::new(
                    "read_only",
                    format!(
                        "nothing was changed: fit may not write to {}; if you are in a sandbox, ask \
                         to run this command outside of it, as it also needs ../<repo>.fit; \
                         commands that only look, such as fit status and fit diff, work here",
                        state.parent().unwrap_or(&state).display()
                    ),
                )
                .with(json!({ "path": state })));
            }
            copy(&state)
        }
        Err(e) => Err(e.into()),
    }
}

const DIRS: [&str; 5] = ["workspaces", "index", "locks", "guards", "queue"];

fn prepare(state: &Path) -> std::io::Result<()> {
    for dir in DIRS {
        fs::create_dir_all(state.join(dir))?;
    }
    // That they exist does not mean that we may write there. Only trying tells: some
    // sandboxes are not known to the permissions of files.
    let probe = state.join("locks/_repo");
    fs::File::options().append(true).create(true).open(probe)?;
    Ok(())
}

/// A copy of fit's files for this command alone. Others may write to the originals
/// meanwhile, but they replace whole files.
fn copy(state: &Path) -> Result<PathBuf> {
    let root = match SCRATCH.get() {
        Some(root) => root,
        None => {
            let new = make_private()?;
            SCRATCH.get_or_init(|| new)
        }
    };
    // `retro --in` looks at several repositories.
    let to = (0..)
        .map(|n| root.join(format!("state-{n}")))
        .find(|dir| !dir.exists())
        .unwrap_or_else(|| root.join("state"));
    for dir in DIRS {
        fs::create_dir_all(to.join(dir))?;
    }
    for dir in ["", "workspaces", "index"] {
        let entries = match fs::read_dir(state.join(dir)) {
            Ok(entries) => entries,
            // fit was not used here yet.
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            match copy_file(&entry.path(), &to.join(dir).join(entry.file_name())) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
    }
    Ok(to)
}

/// Copy a file with its time. Git re-reads files as new as their index, since they may have
/// changed unnoticed. A later time on the copy would weaken that check.
pub fn copy_file(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut from = fs::File::open(from)?;
    let modified = from.metadata()?.modified()?;
    // Not `fs::copy`: a copy of a file that is protected would be protected too.
    let mut to = fs::File::create(to)?;
    std::io::copy(&mut from, &mut to)?;
    to.set_modified(modified)
}

/// It gets the contents of files, so nobody else may look.
fn make_private() -> Result<PathBuf> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    let mut n = 0;
    loop {
        let dir = base.join(format!("fit-look-{pid}-{n}"));
        match crate::sys::private_dir(&dir) {
            Ok(()) => {
                fs::create_dir(dir.join("objects"))?;
                return Ok(dir);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => n += 1,
            Err(e) => {
                return Err(Error::new(
                    "read_only",
                    format!(
                        "fit may write neither to .git nor to {}, and needs one of them to look \
                         at files ({e}); ask to run this command outside of the sandbox",
                        base.display()
                    ),
                ));
            }
        }
    }
}

/// Remove what was only for this command.
pub fn end() {
    if let Some(dir) = scratch() {
        let _ = fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{ArgAction, Command, CommandFactory};

    fn find(fit: &Command, name: &str) -> Command {
        name.split(' ').fold(fit.clone(), |command, word| {
            let found = command.find_subcommand(word);
            found.unwrap_or_else(|| panic!("no command {name}")).clone()
        })
    }

    #[test]
    fn what_may_always_run_neither_writes_nor_runs_commands() {
        let mut fit = crate::Cli::command();
        fit.build();
        // Every option with a value, so that a new one has to be looked at first.
        let harmless = [
            "workspace",
            "limit",
            "path",
            "author",
            "grep",
            "since",
            "until",
            "at",
            "with",
            "days",
            "in",
            "state",
            "base",
            "head",
            "label",
            "assignee",
            "timeout",
            "branch",
            "commit",
            "repo",
            "to",
            "from",
            "steps",
            "idle",
            "remove",
            "resolved",
            "delete",
            "remote",
            "after-context",
            "before-context",
            "context",
        ];
        for name in READING.iter().chain(LOCAL) {
            for arg in find(&fit, name).get_arguments() {
                if let Some(long) = arg.get_long()
                    && matches!(arg.get_action(), ArgAction::Set | ArgAction::Append)
                {
                    assert!(harmless.contains(&long), "{name} --{long}: is it harmless?");
                }
            }
        }
        for name in RUNNING {
            let command = find(&fit, name);
            let runs = |a: &clap::Arg| matches!(a.get_long(), Some("verify" | "setup" | "run"));
            assert!(command.get_arguments().any(runs), "{name}");
        }
    }

    #[test]
    fn every_command_that_runs_others_is_known() {
        fn check(command: &Command, parent: &str) {
            for inner in command.get_subcommands() {
                let name = format!("{parent}{}", inner.get_name());
                let mut args = inner.get_arguments();
                let runs = args.any(|a| {
                    let command = a.get_value_names().is_some_and(|v| v[0] == "COMMAND");
                    command && a.get_long().is_some()
                });
                // `evolve` takes --setup too, and is in none of the lists.
                assert!(
                    !runs || RUNNING.contains(&&*name) || name == "evolve",
                    "{name}"
                );
                check(inner, &format!("{name} "));
            }
        }
        let mut fit = crate::Cli::command();
        fit.build();
        check(&fit, "");
    }

    #[test]
    fn a_list_becomes_a_change_with_more_words() {
        let looks = |line: &str| {
            let args: Vec<String> = line.split(' ').map(String::from).collect();
            only_looks(line.split(' ').find(|w| *w != "--json").unwrap(), &args)
        };
        for line in [
            "status",
            "branch",
            "--json branch",
            "tag",
            "claim",
            "show HEAD",
        ] {
            assert!(looks(line), "{line}");
        }
        for line in [
            "branch x",
            "tag --delete x",
            "claim x",
            "land -m x",
            "undo",
            "push",
        ] {
            assert!(!looks(line), "{line}");
        }
    }
}
