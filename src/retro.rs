//! `retro`: what keeps going wrong, by the record of what came of each command.
//!
//! Trying something ten times in a row is one problem, and so is a test of fit with commands
//! that are meant to fail. So this does not count failures but occasions: what happens in one
//! workspace without a longer break is one of them.

use crate::commands::{Report, report};
use crate::env::now;
use crate::error::{Error, Result};
use crate::journal::{self, Event};
use crate::repo::Repo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

/// A break this long begins a new occasion.
const BREAK_SECS: u64 = 30 * 60;
/// On how many occasions something must have happened to be more than chance.
pub const ENOUGH: usize = 3;
const DAY: u64 = 86400;
/// How many events to keep as examples.
const LAST: usize = 5;
/// How long nobody must have used a command to say so.
const UNUSED_DAYS: u64 = 30;

/// Errors that say how things are, and not that something went wrong with fit.
const ANSWERS: [&str; 9] = [
    "verify_failed",
    "changed_during_verify",
    "checks_failed",
    "run_failed",
    "run_pending",
    "no_checks",
    "claimed",
    "hook_failed",
    "setup_failed",
];

/// Whether an error of this command says how things are.
fn is_answer(command: &str, code: &str) -> bool {
    // People ask `api` whether something exists, and what it has no command for it cannot know.
    ANSWERS.contains(&code) || (command, code) == ("api", "not_found")
}

/// Whether a finding, by its `id`, was counted by an earlier fit and is none any more.
pub fn no_longer_counts(id: &str) -> bool {
    let error = id.strip_prefix("error:").and_then(|e| e.rsplit_once(' '));
    error.is_some_and(|(command, code)| is_answer(command, code))
}

/// Who can do something about it.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum About {
    /// Whoever works on this repository.
    Project,
    /// Whoever works on fit.
    Fit,
}

#[derive(Serialize, Clone, Debug)]
pub struct Finding {
    /// The same for the same problem at any time.
    pub id: String,
    /// `conflicts`, `flaky`, `option`, `command` or `error`.
    pub kind: &'static str,
    pub about: About,
    pub occasions: usize,
    pub times: usize,
    pub what: String,
    /// What to do about it.
    pub next: String,
    /// The last few times.
    #[serde(skip)]
    pub last: Vec<Event>,
}

/// An event with the occasion it belongs to.
#[derive(Clone)]
pub struct Seen {
    pub event: Event,
    occasion: usize,
}

impl Seen {
    pub fn occasion(&self) -> usize {
        self.occasion
    }
}

/// Put the events of several repositories together, each on its occasion.
pub fn occasions(records: Vec<Vec<Event>>) -> Vec<Seen> {
    let mut last: HashMap<(usize, Option<String>), (u64, usize)> = HashMap::new();
    let (mut seen, mut count) = (Vec::new(), 0);
    for (repo, events) in records.into_iter().enumerate() {
        for event in events {
            let end = event.at_unix + event.ms / 1000;
            let place = last
                .entry((repo, event.workspace.clone()))
                .or_insert_with(|| {
                    count += 1;
                    (end, count)
                });
            if event.at_unix > place.0 + BREAK_SECS {
                count += 1;
                place.1 = count;
            }
            place.0 = place.0.max(end);
            let occasion = place.1;
            seen.push(Seen { event, occasion });
        }
    }
    seen
}

/// Where something happened, to be counted.
#[derive(Default)]
struct Tally {
    occasions: BTreeSet<usize>,
    times: usize,
    last: Vec<Event>,
}

impl Tally {
    fn add(&mut self, seen: &Seen) {
        self.occasions.insert(seen.occasion);
        self.times += 1;
        if self.last.len() == LAST {
            self.last.remove(0);
        }
        self.last.push(seen.event.clone());
    }
}

/// What a kind of trouble is called, and what to do about it.
fn describe(key: &Key) -> (&'static str, About, String, String) {
    match key {
        Key::Conflicts(file) => (
            "conflicts",
            About::Project,
            format!("{file} was in conflict"),
            format!(
                "split {file} up so that changes meet less often, or claim it before editing it"
            ),
        ),
        Key::Flaky { command, crowded } => (
            "flaky",
            About::Project,
            format!("a test command ({command}) failed and passed on the same files"),
            match crowded {
                true => "it failed only next to other tests: give each its own $FIT_PORT and \
                         $FIT_WORKSPACE, or set fit.jobs to 1"
                    .into(),
                false => "find what the tests depend on besides the files, such as time, order \
                          or network; until then: fit land --reruns 1, or to \
                          have fit decide: fit config fit.maxReruns 2"
                    .into(),
            },
        ),
        Key::Option { command, option } => (
            "option",
            About::Fit,
            match option.as_str() {
                "<more>" => format!("fit {command} was given an argument too many"),
                option => format!("fit {command} has no {option}, but was given it"),
            },
            "have fit say what to use instead, or accept it".into(),
        ),
        Key::Command(name) => (
            "command",
            About::Fit,
            format!("fit has no command {name}, but was asked for it"),
            "have fit say what to use instead, or accept it".into(),
        ),
        Key::Error { command, code } => (
            "error",
            About::Fit,
            format!("fit {command} failed with {code}"),
            "see why it comes up again after it was explained: better words, a default that is \
             right, or no need for the step at all"
                .into(),
        ),
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Conflicts(String),
    Flaky {
        command: String,
        /// It only failed while other tests ran.
        crowded: bool,
    },
    Option {
        command: String,
        option: String,
    },
    Command(String),
    Error {
        command: String,
        code: String,
    },
}

impl Key {
    fn id(&self) -> String {
        match self {
            Key::Conflicts(file) => format!("conflicts:{file}"),
            Key::Flaky { command, .. } => format!("flaky:{command}"),
            Key::Option { command, option } => format!("option:{command} {option}"),
            Key::Command(name) => format!("command:{name}"),
            Key::Error { command, code } => format!("error:{command} {code}"),
        }
    }

    fn of(event: &Event) -> Vec<Key> {
        let command = event.command.clone();
        if let Some(unknown) = &event.unknown {
            return match (unknown.as_str(), command.as_str()) {
                ("<other>", _) => Vec::new(),
                (_, "") => vec![Key::Command(unknown.clone())],
                _ => vec![Key::Option {
                    command,
                    option: unknown.clone(),
                }],
            };
        }
        if !event.files.is_empty() {
            let files = event.files.iter().cloned();
            return files.map(Key::Conflicts).collect();
        }
        match &event.error {
            Some(code) if !is_answer(&command, code) => vec![Key::Error {
                command,
                code: code.clone(),
            }],
            _ => Vec::new(),
        }
    }
}

/// Tests that both passed and failed on the same files, by command.
fn flaky(seen: &[Seen]) -> Vec<(Key, Tally)> {
    let mut runs: BTreeMap<(&str, &str), Vec<&Seen>> = BTreeMap::new();
    for s in seen {
        // One that ran out of time may only have had a busy computer.
        if let Some(test) = s.event.test.as_ref().filter(|t| !t.timed_out) {
            let key = (test.command.as_str(), test.id.as_str());
            runs.entry(key).or_default().push(s);
        }
    }
    let mut found: BTreeMap<&str, (bool, Tally)> = BTreeMap::new();
    for ((command, _), runs) in runs {
        let passed = |s: &&&Seen| s.event.test.as_ref().is_some_and(|t| t.passed);
        if !runs.iter().any(|s| passed(&s)) {
            continue;
        }
        for s in runs.iter().filter(|s| !passed(s)) {
            let (crowded, tally) = found.entry(command).or_insert((true, Tally::default()));
            *crowded &= s.event.test.as_ref().is_some_and(|t| t.jobs > 1);
            tally.add(s);
        }
    }
    let key = |command: &str, crowded| Key::Flaky {
        command: command.into(),
        crowded,
    };
    found
        .into_iter()
        .map(|(command, (crowded, tally))| (key(command, crowded), tally))
        .collect()
}

/// Everything that went wrong, most often first.
pub fn findings(seen: &[Seen]) -> Vec<Finding> {
    let mut all: BTreeMap<Key, Tally> = BTreeMap::new();
    for s in seen {
        for key in Key::of(&s.event) {
            all.entry(key).or_default().add(s);
        }
    }
    all.extend(flaky(seen));
    let mut found: Vec<Finding> = all
        .into_iter()
        .map(|(key, tally)| {
            let (kind, about, what, next) = describe(&key);
            Finding {
                id: key.id(),
                kind,
                about,
                occasions: tally.occasions.len(),
                times: tally.times,
                last: tally.last,
                what,
                next,
            }
        })
        .collect();
    found.sort_by_key(|f| std::cmp::Reverse((f.occasions, f.times)));
    found
}

/// How many commands it took to land something: what fit is there to make small.
#[derive(Serialize)]
struct Effort {
    commands: usize,
    landed: usize,
    commands_per_landing: Option<f64>,
}

fn effort<'a>(events: impl Iterator<Item = &'a Event>) -> Effort {
    let (mut commands, mut landed) = (0, 0);
    for event in events.filter(|e| e.test.is_none()) {
        commands += 1;
        landed += usize::from(event.landed);
    }
    let each = (landed > 0).then(|| (commands as f64 / landed as f64 * 10.0).round() / 10.0);
    Effort {
        commands,
        landed,
        commands_per_landing: each,
    }
}

/// Commands that nobody has used, if the record is long enough to tell.
fn unused(events: &[Seen], now: u64) -> Option<Vec<String>> {
    use clap::CommandFactory;
    let first = events.iter().map(|s| s.event.at_unix).min()?;
    if first + UNUSED_DAYS * DAY > now {
        return None;
    }
    let used = |name: &str| {
        let words = events.iter().map(|s| s.event.command.split(' ').next());
        words.into_iter().any(|word| word == Some(name))
    };
    let names = crate::Cli::command();
    let names = names.get_subcommands().map(|c| c.get_name().to_string());
    Some(names.filter(|name| !used(name)).collect())
}

/// The record of this repository, and of others.
pub fn records(repo: &Repo, others: &[PathBuf]) -> Result<Vec<Vec<Event>>> {
    let mut states = vec![repo.state.clone()];
    for path in others {
        let other = Repo::discover(path).map_err(|mut e| {
            e.message = format!("{}: {}", path.display(), e.message);
            e
        })?;
        if !states.contains(&other.state) {
            states.push(other.state);
        }
    }
    states.iter().map(|state| journal::read(state)).collect()
}

pub fn retro(repo: &Repo, days: u32, others: &[PathBuf], all: bool) -> Result<Report> {
    if days == 0 {
        return Err(Error::new("bad_arguments", "--days must be at least 1"));
    }
    let (now, span) = (now(), u64::from(days) * DAY);
    let everything = occasions(records(repo, others)?);
    let since = now.saturating_sub(span);
    let recent: Vec<Seen> = everything
        .iter()
        .filter(|s| s.event.at_unix >= since)
        .cloned()
        .collect();
    let here = effort(recent.iter().map(|s| &s.event));
    let earlier = everything.iter().map(|s| &s.event);
    let earlier =
        effort(earlier.filter(|e| e.at_unix < since && e.at_unix >= since.saturating_sub(span)));
    let (often, rare): (Vec<_>, Vec<_>) = findings(&recent)
        .into_iter()
        .partition(|f| f.occasions >= ENOUGH);

    let mut text = format!(
        "in {days} days: {} commands, {} landed changes",
        here.commands, here.landed
    );
    if let Some(each) = here.commands_per_landing {
        text += &format!(", so {each} commands for each");
        if let Some(before) = earlier.commands_per_landing {
            text += &format!(" ({before} in the {days} days before)");
        }
    }
    text += match often.is_empty() {
        true => "\nnothing keeps going wrong",
        false => "\nwhat keeps going wrong:",
    };
    let line = |f: &Finding| {
        let on = match f.occasions {
            1 => "on 1 occasion".to_string(),
            n => format!("on {n} occasions"),
        };
        format!("\n  {}, {on}  [{}]\n    {}", f.what, f.id, f.next)
    };
    text.extend(often.iter().map(line));
    if all && !rare.is_empty() {
        text += "\nand less often:";
        text.extend(rare.iter().map(line));
    } else if !rare.is_empty() {
        let n = rare.len();
        text +=
            &format!("\n{n} more happened on fewer than {ENOUGH} occasions; see them with --all");
    }
    let unused = unused(&everything, now);
    if let Some(names) = unused.as_ref().filter(|names| !names.is_empty()) {
        text += &format!("\nnever used: {}", names.join(", "));
    }
    report(
        json!({
            "days": days,
            "effort": here,
            "effort_before": earlier,
            "findings": often,
            "rare": rare,
            "unused": unused,
        }),
        text,
    )
}

/// Something that has begun to go wrong too often and that nobody was told about yet. This
/// is said once, after a landing, as nobody would think of looking.
pub fn news(repo: &Repo) -> Result<Option<Finding>> {
    let path = repo.state.join("noticed.json");
    let mut told: Vec<String> = known(&path);
    let since = now().saturating_sub(30 * DAY);
    let events = journal::read(&repo.state)?;
    let recent = events.into_iter().filter(|e| e.at_unix >= since).collect();
    let found = findings(&occasions(vec![recent]));
    let new = found
        .into_iter()
        .find(|f| f.occasions >= ENOUGH && !told.contains(&f.id));
    if let Some(finding) = &new {
        told.push(finding.id.clone());
        let tmp = repo
            .state
            .join(format!("noticed-{}.tmp", std::process::id()));
        fs::write(&tmp, serde_json::to_vec(&told)?)?;
        crate::sys::replace(tmp, path)?;
    }
    Ok(new)
}

fn known(path: &Path) -> Vec<String> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Add the news to what a landing says.
pub fn tell(repo: &Repo, landed: &mut Report) {
    if landed.json["landed"] != true {
        return;
    }
    let new = news(repo).ok().flatten();
    if let Some(finding) = &new {
        landed.text += &format!(
            "\nnoticed: {}, on {} occasions (see fit retro)",
            finding.what, finding.occasions
        );
    }
    landed.json["noticed"] = new.map_or(Value::Null, |f| json!(f));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Test;

    fn at(minutes: u64, workspace: &str, command: &str) -> Event {
        Event {
            at_unix: minutes * 60,
            workspace: Some(workspace.into()),
            command: command.into(),
            ..Event::default()
        }
    }

    fn unknown(minutes: u64, workspace: &str) -> Event {
        Event {
            unknown: Some("--all".into()),
            error: Some("bad_usage".into()),
            ..at(minutes, workspace, "diff")
        }
    }

    #[test]
    fn trying_again_and_again_is_one_occasion() {
        // The commands in between keep it one occasion.
        let busy = [0, 1, 2, 25, 50, 75].map(|m| unknown(m, "one")).to_vec();
        let found = findings(&occasions(vec![busy]));
        assert_eq!((found[0].occasions, found[0].times), (1, 6));

        let apart = vec![unknown(0, "one"), unknown(5, "two"), unknown(40, "one")];
        let other_repo = vec![unknown(0, "one")];
        let found = findings(&occasions(vec![apart, other_repo]));
        assert_eq!((found[0].occasions, found[0].times), (4, 4));
        assert_eq!(found[0].id, "option:diff --all");
        assert_eq!(found[0].about, About::Fit);
    }

    #[test]
    fn a_long_command_is_not_a_break() {
        let mut long = unknown(0, "one");
        long.ms = 50 * 60 * 1000;
        let found = findings(&occasions(vec![vec![long, unknown(60, "one")]]));
        assert_eq!(found[0].occasions, 1);
    }

    #[test]
    fn answers_are_not_trouble() {
        let mut e = at(0, "one", "land");
        e.error = Some("verify_failed".into());
        assert!(findings(&occasions(vec![vec![e.clone()]])).is_empty());
        e.error = Some("target_busy".into());
        assert_eq!(
            findings(&occasions(vec![vec![e]]))[0].id,
            "error:land target_busy"
        );
    }

    #[test]
    fn that_something_does_not_exist_is_an_answer_of_api_only() {
        let find = |command: &str| {
            let mut e = at(0, "one", command);
            e.error = Some("not_found".into());
            findings(&occasions(vec![vec![e]]))
        };
        assert!(find("api").is_empty());
        assert_eq!(find("run start")[0].id, "error:run start not_found");
        assert!(no_longer_counts("error:api not_found"));
        assert!(!no_longer_counts("error:run start not_found"));
        assert!(!no_longer_counts("option:api --jq"));
    }

    #[test]
    fn only_the_same_files_tell_that_a_test_is_flaky() {
        let test = |id: &str, passed, jobs| Event {
            test: Some(Test {
                id: id.into(),
                command: "c".into(),
                passed,
                jobs,
                timed_out: false,
            }),
            ..at(0, "one", "_test")
        };
        let find = |events: Vec<Event>| findings(&occasions(vec![events]));
        assert!(find(vec![test("a", false, 1), test("b", true, 1)]).is_empty());
        let found = find(vec![test("a", false, 1), test("a", true, 1)]);
        assert_eq!(found[0].id, "flaky:c");
        assert!(found[0].next.contains("--reruns"));
        let crowded = find(vec![test("a", false, 4), test("a", true, 1)]);
        assert!(crowded[0].next.contains("FIT_PORT"));
        let mut slow = test("a", false, 1);
        slow.test.as_mut().unwrap().timed_out = true;
        assert!(find(vec![slow, test("a", true, 1)]).is_empty());
    }

    #[test]
    fn effort_counts_commands_but_not_tests() {
        let mut land = at(1, "one", "land");
        land.landed = true;
        let mut test = at(1, "one", "_test");
        test.test = Some(Test::default());
        let all = [at(0, "one", "spawn"), test, land, at(2, "one", "drop")];
        let e = effort(all.iter());
        assert_eq!((e.commands, e.landed), (3, 1));
        assert_eq!(e.commands_per_landing, Some(3.0));
    }
}
