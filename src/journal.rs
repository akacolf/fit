//! What came of each command, so that fit can tell what keeps going wrong.
//!
//! This stays in the repository's own `.git/fit` and is never sent anywhere. It has the names
//! of commands, options, error codes, workspaces and files in conflict, but nothing that
//! someone typed as a value: that can be a message, a prompt or a password.
//!
//! No command fails or says anything because this could not be written.

use crate::env::now;
use crate::error::{Error, Result};
use crate::git::Git;
use crate::repo::Repo;
use crate::store::{ObjectType, Oid};
use crate::{rules, settings};
use clap::CommandFactory;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// When the file gets this big it becomes the old one, and the one before that goes.
const FULL: u64 = 1_000_000;
/// How many files in conflict to write down.
const FILES: usize = 20;

#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default)]
pub struct Event {
    pub at_unix: u64,
    /// The version of fit.
    pub fit: String,
    /// Such as `land` or `pr open`. `_test` is a test that `land` ran.
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub ms: u64,
    /// The code of the error, if it failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// An option or command that fit does not have. `<more>` is an argument too many.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown: Option<String>,
    /// The files in conflict.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// Whether `land` landed something.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub landed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test: Option<Test>,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default)]
pub struct Test {
    /// Stands for the files and the command: the same again is the same test.
    pub id: String,
    /// Stands for the command alone.
    pub command: String,
    pub passed: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// How many tests ran at once.
    pub jobs: usize,
}

/// Where to write, once a repository was found; `None` in it if the user wants no record.
static PLACE: OnceLock<Option<Place>> = OnceLock::new();

struct Place {
    state: PathBuf,
    workspace: Option<String>,
}

fn wanted(git: &Git) -> bool {
    let value = git.config(settings::JOURNAL).ok().flatten();
    // A value that makes no sense was most likely meant to turn it off.
    value.is_none_or(|v| rules::parse_bool(&v) == Some(true))
}

/// Write into this repository from now on.
pub fn open(repo: &Repo) {
    PLACE.get_or_init(|| {
        wanted(repo.git_here()).then(|| Place {
            state: repo.state.clone(),
            workspace: repo.current().ok().flatten().map(|w| w.name),
        })
    });
}

/// The same for commands that did not need the repository, if fit was used in it before.
fn find() -> Option<&'static Place> {
    if PLACE.get().is_none() {
        let cwd = std::env::current_dir().ok()?;
        let state = Git::at(&cwd).open().ok()?.commondir().join("fit");
        if !state.is_dir() {
            return None;
        }
        open(&Repo::discover(&cwd).ok()?);
    }
    PLACE.get()?.as_ref()
}

fn append(state: &Path, event: &Event) -> std::io::Result<()> {
    let path = state.join("journal.jsonl");
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    let mut file = File::options().append(true).create(true).open(&path)?;
    // In one piece, as others may be writing too.
    file.write_all(&line)?;
    if file.metadata()?.len() > FULL {
        let lock = File::create(state.join("locks").join("_journal"))?;
        // Someone may have done it since.
        if crate::sys::try_lock(&lock).unwrap_or(false) && fs::metadata(&path)?.len() > FULL {
            fs::rename(&path, state.join("journal.old.jsonl"))?;
        }
    }
    Ok(())
}

/// All that is known, oldest first. Lines that make no sense are left out: a newer fit may
/// have written them, or one that was killed.
pub fn read(state: &Path) -> Result<Vec<Event>> {
    let mut events: Vec<Event> = Vec::new();
    for name in ["journal.old.jsonl", "journal.jsonl"] {
        match fs::read(state.join(name)) {
            Ok(bytes) => events.extend(
                bytes
                    .split(|b| *b == b'\n')
                    .filter_map(|line| serde_json::from_slice(line).ok()),
            ),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    // Each is written when it is over, but counts from when it began.
    events.sort_by_key(|e| e.at_unix);
    Ok(events)
}

/// A command from its beginning.
pub struct Running {
    since: Instant,
    at_unix: u64,
    command: String,
    unknown: Option<String>,
}

impl Running {
    /// `fit` describes all commands. It may have read the arguments already, since `since`.
    pub fn new(args: &[String], fit: &mut clap::Command, since: Instant) -> Self {
        let (command, unknown) = name(args, fit);
        crate::access::begin(&command, args);
        Self {
            since,
            at_unix: now(),
            command,
            unknown,
        }
    }

    /// `unknown` is what clap could not read, if that was the trouble, and `word` a command of
    /// another program that fit knows.
    pub fn misread(mut self, unknown: Option<&str>, word: Option<&str>, error: &Error) {
        self.unknown = self
            .unknown
            .or(unknown.map(option))
            .or(word.map(String::from));
        self.over(Err(error));
    }

    /// Write down what came of it.
    pub fn over(self, outcome: std::result::Result<&Value, &Error>) {
        let Some(place) = find() else {
            return;
        };
        let _ = append(&place.state, &self.event(place, outcome));
    }

    fn event(self, place: &Place, outcome: std::result::Result<&Value, &Error>) -> Event {
        let files = |e: &Error| -> Vec<String> {
            let found = match e.exit_code() {
                3 => e.details["files"]
                    .as_array()
                    .or(e.details["conflicts"].as_array()),
                _ => None,
            };
            let names = found.into_iter().flatten().filter_map(Value::as_str);
            names.take(FILES).map(String::from).collect()
        };
        Event {
            at_unix: self.at_unix,
            fit: env!("CARGO_PKG_VERSION").into(),
            workspace: place.workspace.clone(),
            ms: millis(self.since.elapsed()),
            error: outcome.err().map(|e| e.code.into()),
            unknown: self.unknown,
            files: outcome.err().map(files).unwrap_or_default(),
            landed: match outcome {
                Ok(v) => matches!(&*self.command, "land" | "deliver") && v["landed"] == true,
                // `deliver` can stop after it has landed something.
                Err(e) => e.details["done"]["landed"] == true,
            },
            command: self.command,
            test: None,
        }
    }
}

/// A test that `land` ran on `tree`, next to `jobs - 1` others.
pub fn tested(repo: &Repo, ws: &str, tree: &str, command: &str, took: Duration, mut test: Test) {
    if PLACE.get().is_none_or(Option::is_none) {
        return;
    }
    test.command = digest(command);
    test.id = digest(&format!("{tree} {command}"));
    let event = Event {
        at_unix: now().saturating_sub(took.as_secs()),
        fit: env!("CARGO_PKG_VERSION").into(),
        command: "_test".into(),
        workspace: Some(ws.into()),
        ms: millis(took),
        test: Some(test),
        ..Event::default()
    };
    let _ = append(&repo.state, &event);
}

fn millis(time: Duration) -> u64 {
    time.as_millis().try_into().unwrap_or(u64::MAX)
}

/// Commands can have passwords in them, so they are not written down.
pub fn digest(text: &str) -> String {
    Oid::hash_object(ObjectType::Blob, text.as_bytes())
        .map_or(String::new(), |id| id.to_string()[..12].into())
}

/// The command that was typed, and the word in its place if fit has no such command.
fn name(args: &[String], fit: &mut clap::Command) -> (String, Option<String>) {
    let mut words = args.iter().filter(|a| !a.starts_with('-'));
    let Some(first) = words.next() else {
        return (String::new(), None);
    };
    // This runs before every command, so build only the one that it is about.
    match fit.find_subcommand_mut(first) {
        Some(command) if first != "help" => command.build(),
        // Only a new one gets a `help` that knows all commands.
        _ => {
            *fit = crate::Cli::command();
            fit.build();
        }
    }
    let Some(command) = fit.find_subcommand(first) else {
        return (String::new(), Some(word(first)));
    };
    let mut name = command.get_name().to_string();
    // As in `pr open`. An option before it could have a value, which is not its name.
    if command.has_subcommands()
        && let Some(next) = words.next()
        && let Some(sub) = command.find_subcommand(next)
    {
        name += &format!(" {}", sub.get_name());
    }
    (name, None)
}

/// What someone took for a command, if it looks like one.
fn word(text: &str) -> String {
    let plain = text.len() <= 20 && text.bytes().all(|b| b.is_ascii_lowercase() || b == b'-');
    match plain {
        true => text.into(),
        false => "<other>".into(),
    }
}

/// The name of an option without its value, or that there was an argument too many.
fn option(text: &str) -> String {
    let name = text.split('=').next().unwrap_or(text);
    match name.strip_prefix("--") {
        Some(long) if word(long) == long => name.into(),
        Some(_) => "<other>".into(),
        // `-n5` is about -n.
        None if name.starts_with('-') => name.chars().take(2).collect(),
        None => "<more>".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(line: &str) -> (String, Option<String>) {
        let args: Vec<_> = line.split(' ').map(String::from).collect();
        let name_with = |fit: &mut clap::Command| name(&args, fit);
        let found = name_with(&mut crate::Cli::command());
        // It is the same after the arguments were read.
        let mut used = crate::Cli::command();
        let _ = used.try_get_matches_from_mut(std::iter::once("fit").chain(line.split(' ')));
        assert_eq!(name_with(&mut used), found);
        found
    }

    #[test]
    fn only_names_are_written_down() {
        assert_eq!(named("--json land -m secret"), ("land".into(), None));
        assert_eq!(named("pr open x --title secret"), ("pr open".into(), None));
        assert_eq!(named("pr secret"), ("pr".into(), None));
        assert_eq!(named("merge-base a b"), ("base".into(), None));
        assert_eq!(named("help land"), ("help land".into(), None));
        assert_eq!(named("pr view 1"), ("pr show".into(), None));
        assert_eq!(named("ls"), (String::new(), Some("ls".into())));
        assert_eq!(named("s3cret"), (String::new(), Some("<other>".into())));
        assert_eq!(option("--token=secret"), "--token");
        assert_eq!(option("-psecret"), "-p");
        assert_eq!(option("--S3cret"), "<other>");
        assert_eq!(option("secret"), "<more>");
    }

    #[test]
    fn a_full_record_makes_room_and_odd_lines_do_not_matter() {
        let tmp = tempfile::TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("locks")).unwrap();
        let event = |at_unix| Event {
            at_unix,
            ..Event::default()
        };
        append(tmp.path(), &event(2)).unwrap();
        let path = tmp.path().join("journal.jsonl");
        let mut file = File::options().append(true).open(&path).unwrap();
        file.write_all(b"{\"half\n").unwrap();
        file.write_all(" ".repeat(FULL as usize).as_bytes())
            .unwrap();
        file.write_all(b"\n").unwrap();
        append(tmp.path(), &event(1)).unwrap();
        assert!(!path.exists());
        append(tmp.path(), &event(3)).unwrap();
        let times: Vec<u64> = read(tmp.path())
            .unwrap()
            .iter()
            .map(|e| e.at_unix)
            .collect();
        assert_eq!(times, [1, 2, 3]);
    }
}
