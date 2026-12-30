//! Answers for people who type what they know from git.
//!
//! What git calls something else, or does with an option that fit does not have, is never
//! run as something similar. It fails as before, but says what to use.

use crate::access::READING;
use crate::error::Error;
use crate::names;
use crate::repo::Repo;
use crate::tree::{Known, instead_of};
use clap::error::{ContextKind, ContextValue, ErrorKind};
use serde_json::json;

/// Commands that people know from GitHub's `gh`, and not from git.
pub const OF_GH: [&str; 6] = ["api", "issue", "pr", "release", "repo", "run"];

/// Any argument that is not an option, where a command takes no more of them.
const MORE: &str = "<more>";
/// The advice about options that change nothing.
const ANYWAY: &str = "leave it out: this is what fit does anyway";
/// A count such as `-5`.
const COUNT: &str = "-<number>";

/// What to do about options and arguments of git, with the command they belong to.
pub fn advice() -> impl Iterator<Item = (&'static str, Vec<&'static str>, &'static str)> {
    let mut lines = include_str!("habits.txt")
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    std::iter::from_fn(move || {
        let mut words = lines.next()?.split(' ');
        Some((words.next()?, words.collect(), lines.next()?.trim()))
    })
}

/// What there is to say about one argument of a git command.
fn about(command: &str, arg: &str) -> Option<&'static str> {
    // `--format=x` is about --format, and `-n5` about -n.
    let name = arg.split('=').next().unwrap_or(arg);
    let count = name
        .strip_prefix('-')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let names = match name {
        _ if name.starts_with("--") => vec![name],
        _ if count => vec![COUNT],
        _ if name.starts_with('-') => vec![name, name.get(..2).unwrap_or(name)],
        _ => vec![name, MORE],
    };
    names.into_iter().find_map(|name| {
        advice()
            .find(|(of, options, _)| *of == command && options.contains(&name))
            .map(|(.., advice)| advice)
    })
}

/// What there is to say about the options of a command that fit does not have at all.
pub fn about_any(command: &str, args: &[String]) -> Option<&'static str> {
    args.iter()
        .take_while(|arg| *arg != "--")
        .filter(|arg| arg.starts_with('-') || matches!(command, "stash" | "worktree"))
        .find_map(|arg| about(command, arg))
}

/// Take out the option that fit could not read, if it asks for what fit does anyway and the
/// command only looks. Returns whether there was one, so that it is worth to read the rest.
///
/// To refuse it would teach nothing, and cost whoever typed it another command.
pub fn drop_needless(args: &mut Vec<String>, error: &clap::Error) -> bool {
    let Some(culprit) = unknown(error).filter(|_| error.kind() == ErrorKind::UnknownArgument)
    else {
        return false;
    };
    let Some(command) = args.iter().find(|arg| !arg.starts_with('-')).cloned() else {
        return false;
    };
    if !READING.contains(&command.as_str()) && command != "show" {
        return false;
    }
    // The option itself, and not one that only begins like it, such as -uno.
    let needless = |name: &str| {
        advice().any(|(of, options, advice)| {
            of == command && advice == ANYWAY && options.contains(&name)
        })
    };
    if !needless(culprit) {
        return false;
    }
    let end = args.iter().position(|arg| arg == "--");
    let mut before = args[..end.unwrap_or(args.len())].iter();
    if let Some(at) = before.position(|arg| arg == culprit) {
        args.remove(at);
        return true;
    }
    // One of several letters, as in -rn. All have to be plain, as the rest could be a value.
    let mut before = args[..end.unwrap_or(args.len())].iter();
    let Some(at) = before.position(|arg| {
        let letters = arg.strip_prefix('-').unwrap_or_default();
        letters.len() > 1
            && letters.chars().any(|c| culprit == format!("-{c}"))
            && letters
                .chars()
                .all(|c| c == 'i' || needless(&format!("-{c}")))
    }) else {
        return false;
    };
    args[at].retain(|c| matches!(c, '-' | 'i'));
    if args[at] == "-" {
        args.remove(at);
    }
    true
}

/// The option or argument that fit could not read, if that was the trouble.
pub fn unknown(error: &clap::Error) -> Option<&str> {
    match (error.kind(), error.get(ContextKind::InvalidArg)) {
        (ErrorKind::UnknownArgument, Some(ContextValue::String(text))) => Some(text),
        _ => None,
    }
}

/// What was typed where a command such as `fit run` takes another word, if there is advice about
/// it. Anything else could be a value, which is nobody's business.
pub fn known_word(args: &[String], error: &clap::Error) -> Option<&'static str> {
    let command = args.iter().find(|arg| !arg.starts_with('-'))?;
    let Some(ContextValue::String(typed)) = error.get(ContextKind::InvalidSubcommand) else {
        return None;
    };
    let (_, words, _) = advice().find(|(of, words, _)| {
        OF_GH.contains(of) && of == command && words.contains(&typed.as_str())
    })?;
    words.into_iter().find(|word| word == typed)
}

/// Explain a command line that fit could not read, if it is one that git could.
pub fn explain(args: &[String], error: &clap::Error) -> Option<Error> {
    let at = args.iter().position(|arg| !arg.starts_with('-'))?;
    let (command, rest) = (args[at].as_str(), &args[at + 1..]);
    let culprit = |kind| match error.get(kind) {
        Some(ContextValue::String(text)) => Some(text.as_str()),
        _ => None,
    };
    let unknown = match error.kind() {
        ErrorKind::InvalidSubcommand => culprit(ContextKind::InvalidSubcommand)?,
        ErrorKind::UnknownArgument => culprit(ContextKind::InvalidArg)?,
        ErrorKind::MissingRequiredArgument if command == "resolve" => {
            let why = "name the files, and with --at the target commit whose version you merged; \
                       fit conflicts shows both sides, and the command with that commit";
            return Some(usage(why.into()).with(json!({ "use": "fit conflicts" })));
        }
        ErrorKind::MissingRequiredArgument if command == "show" => {
            let why = "say which commit: fit show HEAD, or fit show <commit>:<path> for a file";
            return Some(usage(why.into()).with(json!({ "use": "fit show HEAD" })));
        }
        _ => return None,
    };
    if unknown != command || error.kind() != ErrorKind::InvalidSubcommand {
        let Some(advice) = about(command, unknown) else {
            if error.kind() != ErrorKind::InvalidSubcommand {
                return None;
            }
            let all = commands_of(command)?;
            return Some(usage(format!(
                "fit {command} has no '{unknown}', but: {all}"
            )));
        };
        let why = format!("fit {command} does not take '{unknown}': {advice}");
        return Some(Error::new("unknown_option", why).with(json!({ "use": advice })));
    }
    let (why, use_) = match instead_of(command) {
        Known::Use(use_) => (
            format!("fit has no command '{command}'; use {use_}"),
            Some(use_),
        ),
        Known::Nothing => (
            format!(
                "fit has no command '{command}', nor another one that does what it does in git"
            ),
            None,
        ),
        // Perhaps a slip, for which there are other suggestions.
        Known::NotGit => return None,
    };
    let more = about_any(command, rest).map_or(String::new(), |advice| format!("; {advice}"));
    Some(Error::new("unknown_command", why + &more).with(json!({ "use": use_ })))
}

/// A command takes the name of a workspace, but was given something else, as git allows.
pub fn not_a_workspace(command: &str, given: &str, error: Error) -> Error {
    let Some(advice) = about(command, MORE) else {
        return error;
    };
    let why = format!("fit {command} does not take '{given}': {advice}");
    let mut found = Error::new("unknown_option", why).with(json!({ "use": advice }));
    if error.code == "unknown_workspace" {
        found.message += &format!(" ({})", error.message);
    }
    found
}

/// A command line that makes no sense to fit.
pub fn usage(why: String) -> Error {
    Error::new("bad_usage", why)
}

/// What to add to the message if what was given is not a commit but a range of them, a branch
/// that only a remote has, a workspace or a file.
pub fn not_a_commit(repo: &Repo, mut error: Error, given: &str) -> Error {
    if error.code != "unknown_revision" {
        return error;
    }
    let there = |remote: &String| {
        let name = format!("refs/remotes/{remote}/{given}");
        repo.git.commit_id(&name).is_ok()
    };
    let remotes = repo.git.remotes().unwrap_or_default();
    error.message += &if let Some((from, to)) = given.split_once("...").or(given.split_once("..")) {
        let or_head = |rev: &str| if rev.is_empty() { "HEAD" } else { rev }.to_string();
        format!(
            "; to compare two: fit diff {} {}",
            or_head(from),
            or_head(to)
        )
    } else if let Some(remote) = remotes.iter().find(|remote| there(remote)) {
        format!("; only {remote} has that branch: write {remote}/{given}")
    } else if repo.instead_of_commit(given).is_ok_and(|ws| ws.is_some()) {
        format!("; it is a workspace: fit diff -w {given}, or for its checkpoints: fit log {given}")
    } else if repo.cwd_top.join(names::path(given)).is_file() {
        format!("; for that file: fit show HEAD:{given}, or fit history --path {given}")
    } else {
        String::new()
    };
    error
}

/// Commands of which to see a list if nothing comes after them.
const LISTED: [&str; 4] = ["pr", "issue", "run", "release"];

/// `fit pr` lists, and `fit pr 12` shows: neither could ask for anything else. Returns the
/// arguments with that word, if it was what fit could not read.
pub fn with_look(args: &[String], error: &clap::Error) -> Option<Vec<String>> {
    let at = args.iter().position(|arg| !arg.starts_with('-'))?;
    if !LISTED.contains(&args[at].as_str()) {
        return None;
    }
    let word = match error.kind() {
        ErrorKind::MissingSubcommand | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            "list"
        }
        ErrorKind::InvalidSubcommand if args[at] != "release" => {
            let next = args.get(at + 1)?;
            let is_number = !next.is_empty() && next.bytes().all(|b| b.is_ascii_digit());
            is_number.then_some("show")?
        }
        _ => return None,
    };
    let mut all = args.to_vec();
    all.insert(at + 1, word.into());
    Some(all)
}

/// The commands that belong to one such as `fit run`.
fn commands_of(command: &str) -> Option<String> {
    let all = <crate::Cli as clap::CommandFactory>::command();
    let mut command = all.find_subcommand(command)?.clone();
    command.build();
    let names = command.get_subcommands().filter(|c| !c.is_hide_set());
    let names: Vec<&str> = names.map(|c| c.get_name()).collect();
    Some(
        names
            .into_iter()
            .filter(|n| *n != "help")
            .collect::<Vec<_>>()
            .join(", "),
    )
}

/// Write a count such as `-5` out, where it can only be how many commits to list.
pub fn with_limit(args: &[String]) -> Vec<String> {
    let mut all = args.to_vec();
    let command = args.iter().find(|arg| !arg.starts_with('-'));
    if command.is_none_or(|command| command != "history") {
        return all;
    }
    let mut before = args.iter().take_while(|arg| *arg != "--");
    let is_count = |arg: &String| {
        arg.strip_prefix('-')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    if let Some(at) = before.position(is_count) {
        let count = all[at][1..].to_string();
        all.splice(at..=at, ["-n".to_string(), count]);
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{Command, CommandFactory};

    /// The commands of fit in a text, each with the words after it.
    fn commands(text: &str) -> Vec<Vec<&str>> {
        text.split("fit ")
            .skip(1)
            // What follows that is an option of git.
            .map(|part| part.split(" instead of ").next().unwrap_or(part))
            .map(|part| part.split([' ', ',', ';', ':', '`']).collect())
            .collect()
    }

    fn has_option(command: &Command, option: &str) -> bool {
        command.get_arguments().any(|arg| {
            arg.get_long()
                .is_some_and(|long| option == format!("--{long}"))
                || arg
                    .get_short()
                    .is_some_and(|short| option == format!("-{short}"))
        })
    }

    #[test]
    fn advice_is_about_commands_and_options_that_exist() {
        let mut fit = crate::Cli::command();
        fit.build();
        let mut seen = 0;
        let mut check = |text: &str, own: Option<&str>| {
            for words in commands(text) {
                // As in "fit has no staging area".
                let Some(command) = fit.find_subcommand(words[0]) else {
                    let says = [
                        "has",
                        "does",
                        "only",
                        "makes",
                        "runs",
                        "never",
                        "takes",
                        "--help",
                        "--version",
                    ];
                    assert!(says.contains(&words[0]), "{text}");
                    continue;
                };
                // As in "fit pr open".
                let inner = words.get(1).and_then(|word| command.find_subcommand(word));
                let command = inner.unwrap_or(command);
                seen += 1;
                for option in words.iter().filter(|w| w.starts_with('-')) {
                    assert!(has_option(command, option), "{option} in: {text}");
                }
            }
            // An option on its own is one of the command that was typed.
            if let Some(own) = own.and_then(|name| fit.find_subcommand(name)) {
                let first = text.split("fit ").next().unwrap_or_default();
                for option in first.split([' ', ',']).filter(|w| w.starts_with('-')) {
                    assert!(has_option(own, option), "{option} in: {text}");
                }
            }
        };
        for (command, options, advice) in advice() {
            check(advice, Some(command));
            // It would never be shown if fit had the option.
            if let Some(command) = crate::Cli::command().find_subcommand(command) {
                for option in options.iter().filter(|o| o.starts_with('-')) {
                    assert!(
                        !has_option(command, option),
                        "{} has {option}",
                        command.get_name()
                    );
                }
            }
        }
        for name in crate::tree::GIT_COMMANDS {
            if let Known::Use(advice) = instead_of(name) {
                check(advice, None);
            }
        }
        assert!(seen > 100, "{seen}");
    }
}
