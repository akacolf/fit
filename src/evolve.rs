//! `evolve`: from what keeps going wrong to a change that is meant to end it, and later to
//! whether it did.
//!
//! fit starts no agent and changes no code. It chooses what to do next, prepares the place
//! and says what counts. What has to stay as it is while things evolve, above all what judges
//! the changes, is listed in a file of the repository. It is read from the branch that the
//! change is for, so a change cannot free itself.

use crate::claims::{self, Take};
use crate::commands::{self, Report, Spawn, report, short};
use crate::env::now;
use crate::error::{Error, Result};
use crate::repo::{Checkpoint, Repo, Workspace};
use crate::retro::{self, About, ENOUGH, Finding, Seen};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const RULES: &str = ".fit/evolve.json";
const LOCK: &str = "_evolve";
/// How far back to look for what goes wrong.
const DAYS: u64 = 30;
/// How often something would have to have happened again, had nothing changed, before its
/// absence says anything.
const EXPECTED: f64 = 5.0;

/// What a repository says about changes to itself.
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Rules {
    /// This is the source of fit, so what is wrong with fit can be repaired here.
    builds_fit: bool,
    /// Files and directories that stay as they are.
    protected: Vec<String>,
    /// Files and directories where lines may be added, but none changed or removed.
    add_only: Vec<String>,
    /// What else to tell whoever makes the change.
    advice: Vec<String>,
}

impl Rules {
    fn of(repo: &Repo, commit: &str) -> Result<Self> {
        let Some(text) = content(repo, commit, RULES)? else {
            return Ok(Self::default());
        };
        serde_json::from_slice(&text)
            .map_err(|e| Error::new("bad_rules", format!("{RULES} cannot be read: {e}")))
    }
}

fn content(repo: &Repo, commit: &str, path: &str) -> Result<Option<Vec<u8>>> {
    match repo.git.entry(commit, path)? {
        Some((_, id)) => repo.git.blob(&id).map(Some),
        None => Ok(None),
    }
}

/// Whether `file` is `place` or in it.
fn within(file: &str, place: &str) -> bool {
    let place = place.trim_end_matches('/');
    file.strip_prefix(place)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether all lines of `old` are still there, in the same order.
fn only_added(old: &[u8], new: &[u8]) -> bool {
    let mut new = new.split_inclusive(|b| *b == b'\n');
    old.split_inclusive(|b| *b == b'\n')
        .all(|line| new.any(|other| other == line))
}

#[derive(Serialize, Deserialize, Clone)]
struct Change {
    /// Of the finding.
    id: String,
    kind: String,
    about: About,
    workspace: String,
    /// The branch that it is for in the end.
    onto: String,
    begun_unix: u64,
    /// The fit that had the problem.
    fit: String,
    /// On how many occasions it went wrong, in how many commands.
    occasions: usize,
    commands: usize,
    /// Other repositories where it was seen.
    others: Vec<PathBuf>,
    /// The newest commit that landed from the workspace.
    #[serde(default)]
    commit: Option<String>,
}

fn file(repo: &Repo) -> PathBuf {
    repo.state.join("evolve.json")
}

fn all(repo: &Repo) -> Result<Vec<Change>> {
    match crate::sys::read(file(repo)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

/// The caller holds the lock.
fn save(repo: &Repo, changes: &[Change]) -> Result<()> {
    let tmp = repo.state.join("evolve.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(changes)?)?;
    Ok(crate::sys::replace(tmp, file(repo))?)
}

/// The change that a workspace was made for. One that landed and whose workspace was dropped
/// has nothing to do with a new workspace of that name.
fn position(changes: &[Change], workspace: &str) -> Option<usize> {
    changes.iter().rposition(|c| c.workspace == workspace)
}

/// Refuse what `evolve` must not change. For all other workspaces everything is allowed.
pub fn may_land(repo: &Repo, ws: &Workspace, head: &Checkpoint) -> Result<()> {
    let changes = all(repo)?;
    let Some(change) = position(&changes, &ws.name).map(|i| &changes[i]) else {
        return Ok(());
    };
    // The branch of the workspace may have been changed along with it.
    let tip = repo
        .branch_tip(&change.onto)
        .or_else(|_| repo.branch_tip(&ws.target))?;
    let rules = Rules::of(repo, &tip)?;
    let base = &head.meta.base;
    let mut refused = Vec::new();
    for file in repo.git.changed_files(base, &head.tree)? {
        let is_in = |places: &[String]| places.iter().any(|place| within(&file, place));
        let kept = || -> Result<bool> {
            let Some(old) = content(repo, base, &file)? else {
                return Ok(true);
            };
            let new = content(repo, &head.tree, &file)?;
            Ok(new.is_some_and(|new| only_added(&old, &new)))
        };
        if file == RULES || is_in(&rules.protected) || (is_in(&rules.add_only) && !kept()?) {
            refused.push(file);
        }
    }
    if refused.is_empty() {
        return Ok(());
    }
    Err(Error::new(
        "protected",
        format!(
            "nothing was landed: {RULES} says that a change made by evolve must leave these as \
             they are: {}; take that back with fit restore, or if it is needed, leave it to a \
             person",
            refused.join(", ")
        ),
    )
    .with(json!({ "files": refused })))
}

/// Remember what landed. This is no reason for a landing to fail.
pub fn landed(repo: &Repo, ws: &Workspace, commit: &str) {
    let note = || -> Result<()> {
        if position(&all(repo)?, &ws.name).is_none() {
            return Ok(());
        }
        let _lock = repo.lock(LOCK)?;
        let mut changes = all(repo)?;
        if let Some(i) = position(&changes, &ws.name) {
            changes[i].commit = Some(commit.into());
            save(repo, &changes)?;
        }
        Ok(())
    };
    let _ = note();
}

// --- whether a change did what it was meant to

#[derive(Serialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
enum State {
    /// Someone works on it, or should.
    Open,
    /// The workspace is gone and nothing landed.
    GivenUp,
    /// It landed on its own branch only.
    NotMerged,
    /// It has not been in use for long enough to tell.
    TooEarly,
    Helped,
    NoHelp,
    /// It counts as an answer now, so nobody can tell.
    NotCounted,
}

#[derive(Serialize)]
struct Outcome {
    #[serde(flatten)]
    change: Change,
    state: State,
    merged_unix: Option<u64>,
    /// How often it went wrong since, and how often it would have if nothing had changed.
    since: Option<usize>,
    expected: Option<f64>,
}

/// How many commands someone ran.
fn commands_in(seen: &[Seen]) -> usize {
    seen.iter().filter(|s| s.event.test.is_none()).count()
}

fn occasions_of(seen: &[Seen], id: &str) -> usize {
    let found = retro::findings(seen).into_iter().find(|f| f.id == id);
    found.map_or(0, |f| f.occasions)
}

fn judge(expected: f64, since: usize) -> State {
    match since as f64 {
        // Too much is wrong already, however short the time was.
        n if n >= EXPECTED && n > expected / 2.0 => State::NoHelp,
        _ if expected < EXPECTED => State::TooEarly,
        n if n <= expected / 2.0 => State::Helped,
        _ => State::NoHelp,
    }
}

/// When a branch got `commit`. The commit itself can be much older than that.
fn merged_at(repo: &Repo, commit: &str, branch: &str) -> Result<Option<u64>> {
    let Ok(tip) = repo.branch_tip(branch) else {
        return Ok(None);
    };
    if !repo.git.is_ancestor(commit, &tip)? {
        return Ok(None);
    }
    let mut since = None;
    for (id, moved) in repo.git.moves(branch)? {
        // What the branch lost may be gone.
        if !repo.git.is_ancestor(commit, &id).unwrap_or(false) {
            return Ok(since.or(Some(moved)));
        }
        since = Some(moved);
    }
    // Nobody knows where the branch has been, so it has to be as old as it says.
    since
        .map_or_else(|| repo.git.committed_unix(&tip), Ok)
        .map(Some)
}

fn outcome(repo: &Repo, change: Change) -> Result<Outcome> {
    let state = |state, change| {
        Ok(Outcome {
            change,
            state,
            merged_unix: None,
            since: None,
            expected: None,
        })
    };
    let Some(commit) = &change.commit else {
        return match repo.has_workspace(&change.workspace) {
            true => state(State::Open, change),
            false => state(State::GivenUp, change),
        };
    };
    let Some(merged) = merged_at(repo, commit, &change.onto)? else {
        return state(State::NotMerged, change);
    };
    // That it is not found any more would pass for a success.
    if retro::no_longer_counts(&change.id) {
        return state(State::NotCounted, change);
    }
    let others: Vec<_> = change
        .others
        .iter()
        .filter(|dir| dir.exists())
        .cloned()
        .collect();
    let mut seen = retro::occasions(retro::records(repo, &others)?);
    // A change to fit does nothing before people have that fit.
    // What happened in the same second may have been before.
    seen.retain(|s| {
        s.event.at_unix > merged && (change.about == About::Project || s.event.fit != change.fit)
    });
    let since = occasions_of(&seen, &change.id);
    let rate = change.occasions as f64 / change.commands.max(1) as f64;
    let expected = rate * commands_in(&seen) as f64;
    Ok(Outcome {
        state: judge(expected, since),
        merged_unix: Some(merged),
        since: Some(since),
        expected: Some((expected * 10.0).round() / 10.0),
        change,
    })
}

pub fn review(repo: &Repo) -> Result<Report> {
    let outcomes = all(repo)?.into_iter().map(|c| outcome(repo, c));
    let outcomes: Vec<Outcome> = outcomes.collect::<Result<_>>()?;
    let mut text = String::new();
    // By kind, so that people can see which kinds they need not look at closely any more.
    let mut kinds: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for o in &outcomes {
        let c = &o.change;
        let numbers = match (o.since, o.expected) {
            (Some(since), Some(expected)) => {
                format!("{since} times since, {expected} would be as before")
            }
            _ => String::new(),
        };
        let says = match o.state {
            State::Open => format!("being worked on in {}", c.workspace),
            State::GivenUp => "given up".into(),
            State::NotMerged => format!("landed, but not merged into {}", c.onto),
            State::NotCounted => "no longer counted: it is an answer, not trouble".into(),
            State::TooEarly => format!("too early to tell: {numbers}"),
            State::Helped => format!("helped: {numbers}"),
            State::NoHelp => format!(
                "did not help: {numbers}; to take it back, in a workspace: fit revert {}",
                short(c.commit.as_deref().unwrap_or_default())
            ),
        };
        text += &format!("{}  {says}\n", c.id);
        let count = kinds.entry(c.kind.clone()).or_default();
        count.0 += usize::from(o.state == State::Helped);
        count.1 += usize::from(o.state == State::NoHelp);
    }
    kinds.retain(|_, (helped, not)| *helped + *not > 0);
    for (kind, (helped, not)) in &kinds {
        text += &format!("of kind {kind}: {helped} of {} helped\n", helped + not);
    }
    if outcomes.is_empty() {
        text = "nothing has evolved yet; to begin: fit evolve".into();
    }
    let kinds: BTreeMap<_, _> = kinds
        .into_iter()
        .map(|(kind, (helped, not))| (kind, json!({ "helped": helped, "no_help": not })))
        .collect();
    report(json!({ "changes": outcomes, "kinds": kinds }), text)
}

// --- choosing what to do

pub struct Args {
    /// The finding to work on, or the most frequent one.
    pub finding: Option<String>,
    pub others: Vec<PathBuf>,
    pub agent: Option<String>,
    pub warm: Vec<PathBuf>,
    pub setup: Option<String>,
}

/// A name for a workspace and branch that says what it is about.
fn name_for(id: &str, is_taken: impl Fn(&str) -> bool) -> String {
    let mut name = String::from("evolve");
    for word in id.split(|c: char| !c.is_ascii_alphanumeric()) {
        if !word.is_empty() && name.len() + word.len() < 48 {
            name += &format!("-{}", word.to_ascii_lowercase());
        }
    }
    let numbered = (2..).map(|n| format!("{name}-{n}"));
    let mut names = std::iter::once(name.clone()).chain(numbered);
    names.find(|n| !is_taken(n)).unwrap_or(name)
}

pub fn evolve(repo: &Repo, cwd: &Path, args: Args) -> Result<Report> {
    let onto = repo
        .default_branch(cwd)?
        .ok_or_else(|| Error::new("no_branch", "HEAD is detached; switch to a branch first"))?;
    let rules = Rules::of(repo, &repo.branch_tip(&onto)?)?;
    let others: Vec<PathBuf> = args
        .others
        .iter()
        .map(|dir| crate::sys::canonicalize(cwd.join(dir)))
        .collect::<std::io::Result<_>>()?;
    let since = now().saturating_sub(DAYS * 86400);
    let mut seen = retro::occasions(retro::records(repo, &others)?);
    seen.retain(|s| s.event.at_unix >= since);

    let mut changes = all(repo)?;
    let found: Vec<Finding> = retro::findings(&seen)
        .into_iter()
        .filter(|f| f.occasions >= ENOUGH)
        .collect();
    let can_repair = |f: &Finding| f.about == About::Project || rules.builds_fit;
    let chosen = match &args.finding {
        Some(id) => {
            let known = || {
                let ids: Vec<&str> = found.iter().map(|f| f.id.as_str()).collect();
                format!(
                    "'{id}' is not what keeps going wrong here; that is: {}",
                    ids.join(", ")
                )
            };
            let chosen = found.iter().find(|f| f.id == *id);
            Some(chosen.ok_or_else(|| Error::new("unknown_finding", known()))?)
        }
        None => {
            let mut chosen = None;
            for f in found.iter().filter(|f| can_repair(f)) {
                let last = changes.iter().rfind(|c| c.id == f.id).cloned();
                let last = last.map(|c| outcome(repo, c)).transpose()?;
                // What was seen before the last change says nothing about it.
                let is_due = last.is_none_or(|o| match o.state {
                    State::Open | State::NotMerged | State::TooEarly => false,
                    State::GivenUp | State::NotCounted => true,
                    State::Helped | State::NoHelp => o.since.is_some_and(|n| n >= ENOUGH),
                });
                if is_due {
                    chosen = Some(f);
                    break;
                }
            }
            chosen
        }
    };
    let Some(finding) = chosen else {
        let of_fit = found.iter().filter(|f| !can_repair(f)).count();
        let text = match of_fit {
            0 => "nothing to do: nothing keeps going wrong that is not being worked on".into(),
            n => format!(
                "nothing to do here, but {n} things about fit itself keep going wrong; fit retro \
                 shows them. If you tell the makers of fit, leave out private names: \
                 https://github.com/akacolf/fit/issues"
            ),
        };
        return report(json!({ "begun": false, "about_fit": of_fit }), text);
    };
    if !can_repair(finding) {
        return Err(Error::new(
            "not_here",
            format!(
                "{} is about fit itself, which cannot be repaired in this repository",
                finding.id
            ),
        ));
    }

    let taken = |name: &str| {
        repo.has_workspace(name)
            || repo.branch_tip(name).is_ok()
            || changes.iter().any(|c| c.workspace == name)
    };
    let name = name_for(&finding.id, taken);
    // Before the workspace, so that nothing can land from it unchecked.
    {
        let _lock = repo.lock(LOCK)?;
        changes = all(repo)?;
        changes.push(Change {
            id: finding.id.clone(),
            kind: finding.kind.into(),
            about: finding.about,
            workspace: name.clone(),
            onto: onto.clone(),
            begun_unix: now(),
            fit: env!("CARGO_PKG_VERSION").into(),
            occasions: finding.occasions,
            commands: commands_in(&seen),
            others,
            commit: None,
        });
        save(repo, &changes)?;
    }
    let spawn = Spawn {
        name: name.clone(),
        onto: None,
        from: None,
        path: None,
        warm: args.warm,
        only: Vec::new(),
        agent: args.agent,
        setup: args.setup,
    };
    let forget = || -> Result<()> {
        let _lock = repo.lock(LOCK)?;
        let mut changes = all(repo)?;
        changes.retain(|c| c.workspace != name);
        save(repo, &changes)
    };
    let started = commands::start(repo, cwd, Some(onto.clone()), spawn).inspect_err(|_| {
        let _ = forget();
    })?;
    let ws = repo
        .find(&name)?
        .ok_or_else(|| Error::new("io", "the new workspace disappeared"))?;
    // Two that begin at the same moment would do the same.
    if let Err(e) = claims::claim(repo, &ws, &[format!("evolve {}", finding.id)], Take::Never) {
        let _ = commands::drop_workspace(repo, &ws, false);
        let _ = crate::remote::delete_branch(
            repo,
            &name,
            crate::remote::Delete {
                force: false,
                push: false,
                remote: None,
            },
        );
        let _ = forget();
        return Err(e);
    }
    let brief = brief(finding, &ws, &onto, &rules);
    report(
        json!({
            "begun": true,
            "finding": finding,
            "evidence": finding.last,
            "workspace": started.json["workspace"],
            "onto": onto,
            "protected": rules.protected,
            "add_only": rules.add_only,
            "brief": brief,
        }),
        brief,
    )
}

/// What to tell whoever makes the change, as a text that can be given to an agent as it is.
fn brief(finding: &Finding, ws: &Workspace, onto: &str, rules: &Rules) -> String {
    let mut text = format!(
        "Something keeps going wrong, and your task is to end that.\n\n\
         What: {}, on {} separate occasions in {DAYS} days ({} times in all).\n\
         Where to begin: {}.\n\
         Work only in {}, on the branch {}.\n\nIt last happened here:\n",
        finding.what,
        finding.occasions,
        finding.times,
        finding.next,
        ws.path.display(),
        ws.target,
    );
    for e in &finding.last {
        let command = match e.command.as_str() {
            "" => "an unknown command".to_string(),
            "_test" => "a test of land".to_string(),
            name => format!("fit {name}"),
        };
        text += &format!("- {command}, with fit {}", e.fit);
        if let Some(code) = &e.error {
            text += &format!(", error {code}");
        }
        text += "\n";
    }
    text += "\n1. Find the cause. If there is nothing to repair, say so and change nothing.\n\
             2. Write a test that fails because of it.\n\
             3. Make the smallest change that ends it, and see the test pass.\n\
             4. Land it with fit land, tested. Then offer it for review, but do not merge it: \
             that is for a person to decide.\n\n\
             In the description, say what should become rarer. fit evolve --review will tell \
             later whether it did. Leave out names of workspaces, files and repositories that \
             may be private.\n";
    let list = |places: &[String]| places.join(", ");
    if !rules.protected.is_empty() {
        text += &format!("\nDo not change: {}\n", list(&rules.protected));
    }
    if !rules.add_only.is_empty() {
        text += &format!(
            "\nOnly add to these, and change or remove nothing that is there: {}\n",
            list(&rules.add_only)
        );
    }
    for advice in &rules.advice {
        text += &format!("\n{advice}\n");
    }
    text += &format!("\nThe change is for the branch {onto}.");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_are_whole_directories() {
        assert!(within("tests/cli.rs", "tests"));
        assert!(within("tests/cli.rs", "tests/"));
        assert!(within("tests", "tests"));
        assert!(!within("tests2/cli.rs", "tests"));
    }

    #[test]
    fn what_was_there_has_to_stay() {
        let old = b"a\nb\nb\n";
        assert!(only_added(old, b"new\na\nb\nnew\nb\nnew"));
        assert!(!only_added(old, b"a\nb\n"));
        assert!(!only_added(old, b"b\na\nb\n"));
        assert!(!only_added(old, b"a\nB\nb\n"));
    }

    #[test]
    fn it_takes_time_to_tell_whether_something_helped() {
        assert_eq!(judge(2.0, 0), State::TooEarly);
        assert_eq!(judge(6.0, 3), State::Helped);
        assert_eq!(judge(6.0, 4), State::NoHelp);
        assert_eq!(judge(4.0, 5), State::NoHelp);
    }

    #[test]
    fn names_say_what_a_change_is_about() {
        let name = name_for("option:diff --name_only", |_| false);
        assert_eq!(name, "evolve-option-diff-name-only");
        crate::repo::validate_name(&name).unwrap();
        let long = name_for(&"conflicts:src/".repeat(20), |n| !n.ends_with("-3"));
        assert!(long.len() < 60 && long.ends_with("-3"), "{long}");
        crate::repo::validate_name(&long).unwrap();
    }
}
