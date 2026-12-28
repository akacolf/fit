//! What `fit` sets by itself, from what it remembers, within limits that someone gave it.
//!
//! Without a limit nothing is tuned, and what is given as an option or in a setting always
//! counts. Nothing is stored: it follows from the record each time, so when the reason is
//! gone, so is the change.

use crate::env::now;
use crate::error::Result;
use crate::journal;
use crate::repo::{Repo, Workspace};
use crate::retro::{self, ENOUGH, Seen};
use crate::settings;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// How far back to look.
const DAYS: u64 = 30;

/// What to use for a landing, and why if that was not said.
pub struct Tuned {
    pub reruns: u32,
    pub jobs: usize,
    pub why: Vec<String>,
}

fn recent(repo: &Repo) -> Result<Vec<Seen>> {
    let since = now().saturating_sub(DAYS * 86400);
    let mut seen = retro::occasions(vec![journal::read(&repo.state)?]);
    seen.retain(|s| s.event.at_unix >= since);
    Ok(seen)
}

/// `reruns` and `jobs` are what was asked for.
pub fn landing(
    repo: &Repo,
    command: &str,
    reruns: Option<u32>,
    jobs: Option<usize>,
) -> Result<Tuned> {
    let limit = |given: bool, key| match given {
        true => Ok(None),
        false => settings::number(&repo.git, key),
    };
    let max_reruns = limit(reruns.is_some(), settings::MAX_RERUNS)?;
    let max_jobs = limit(jobs.is_some(), settings::MAX_JOBS)?;
    let mut tuned = Tuned {
        reruns: reruns.unwrap_or(0),
        jobs: jobs.unwrap_or(1),
        why: Vec::new(),
    };
    if max_reruns.is_none() && max_jobs.is_none() {
        return Ok(tuned);
    }
    // Without a readable record there is nothing to go by.
    let seen = recent(repo).unwrap_or_default();
    let command = journal::digest(command);
    if let Some(max) = max_reruns
        && let Some((most, occasions)) = failed_for_nothing(&seen, &command)
    {
        tuned.reruns = most.min(u32::try_from(max).unwrap_or(u32::MAX));
        tuned.why.push(format!(
            "reruns {}, as these tests failed and then passed on the same files on {occasions} \
             occasions",
            tuned.reruns
        ));
    }
    if let Some(max) = max_jobs {
        if get_in_each_others_way(&seen, &command) {
            tuned
                .why
                .push("jobs 1, as these tests failed next to others and passed alone".to_string());
        } else {
            tuned.jobs = max.min(free_cores()).max(1);
            if tuned.jobs < max {
                let jobs = tuned.jobs;
                let why = format!("jobs {jobs} instead of {max}, as the computer is busy");
                tuned.why.push(why);
            }
        }
    }
    Ok(tuned)
}

/// The runs of each test, which is a command on certain files, that was not cut short.
fn runs<'a>(seen: &'a [Seen], command: &str) -> BTreeMap<&'a str, Vec<&'a Seen>> {
    let mut runs: BTreeMap<&str, Vec<&Seen>> = BTreeMap::new();
    for s in seen {
        if let Some(test) = &s.event.test
            && test.command == command
            && !test.timed_out
        {
            runs.entry(&test.id).or_default().push(s);
        }
    }
    runs
}

/// How often at most a test failed on its own before it passed, and on how many occasions
/// that happened, if it was more than chance.
fn failed_for_nothing(seen: &[Seen], command: &str) -> Option<(u32, usize)> {
    let (mut most, mut occasions) = (0, BTreeSet::new());
    for runs in runs(seen, command).values() {
        let alone = runs.iter().filter_map(|s| {
            let test = s.event.test.as_ref()?;
            (test.jobs <= 1).then_some((s, test.passed))
        });
        let mut failed = Vec::new();
        for (s, passed) in alone {
            if !passed {
                failed.push(s.occasion());
            } else if !failed.is_empty() {
                most = most.max(u32::try_from(failed.len()).unwrap_or(u32::MAX));
                occasions.extend(failed.drain(..));
            }
        }
    }
    (occasions.len() >= ENOUGH).then_some((most, occasions.len()))
}

/// Whether a test failed next to others and passed alone. Once is enough to stop that, as
/// it can refuse good changes.
fn get_in_each_others_way(seen: &[Seen], command: &str) -> bool {
    let has = |runs: &[&Seen], wanted: fn(&journal::Test) -> bool| {
        runs.iter()
            .any(|s| s.event.test.as_ref().is_some_and(wanted))
    };
    runs(seen, command).values().any(|runs| {
        has(runs, |t| t.jobs > 1 && !t.passed)
            && has(runs, |t| t.jobs <= 1 && t.passed)
            && !has(runs, |t| t.jobs <= 1 && !t.passed)
    })
}

/// How many cores have nothing to do.
fn free_cores() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut load = [0_f64];
    // SAFETY: there is room for the one number that is asked for.
    if unsafe { libc::getloadavg(load.as_mut_ptr(), 1) } != 1 {
        return cores;
    }
    cores.saturating_sub(load[0].round() as usize)
}

/// A file that is often in conflict and that others are changing.
#[derive(Serialize)]
pub struct Contested {
    pub file: String,
    pub occasions: usize,
    pub workspaces: Vec<String>,
}

/// What to stay out of when beginning something in `ws`. This goes by what was saved, so that
/// nobody has to wait for it.
pub fn contested(repo: &Repo, ws: &Workspace) -> Result<Vec<Contested>> {
    let mut hot: Vec<Contested> = retro::findings(&recent(repo)?)
        .into_iter()
        .filter(|f| f.occasions >= ENOUGH)
        .filter_map(|f| {
            Some(Contested {
                file: f.id.strip_prefix("conflicts:")?.into(),
                occasions: f.occasions,
                workspaces: Vec::new(),
            })
        })
        .collect();
    if hot.is_empty() {
        return Ok(hot);
    }
    for other in repo.workspaces()?.iter().filter(|w| w.name != ws.name) {
        let head = repo.checkpoint(&Repo::ws_ref(&other.name))?;
        let files = repo.git.changed_files(&head.meta.base, &head.tree)?;
        for h in hot.iter_mut().filter(|h| files.contains(&h.file)) {
            h.workspaces.push(other.name.clone());
        }
    }
    hot.retain(|h| !h.workspaces.is_empty());
    Ok(hot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{Event, Test};

    /// Tests an hour apart, each given by its files, how many ran at once and whether it passed.
    fn seen(tests: &[(&str, usize, bool)]) -> Vec<Seen> {
        let event = |(i, (id, jobs, passed)): (usize, &(&str, usize, bool))| Event {
            at_unix: i as u64 * 3600,
            test: Some(Test {
                id: (*id).into(),
                command: "c".into(),
                passed: *passed,
                timed_out: false,
                jobs: *jobs,
            }),
            ..Event::default()
        };
        retro::occasions(vec![tests.iter().enumerate().map(event).collect()])
    }

    #[test]
    fn failing_for_nothing_has_to_happen_often() {
        let once = [("a", 1, false), ("a", 1, false), ("a", 1, true)];
        assert_eq!(failed_for_nothing(&seen(&once), "c"), None);
        let mut often = once.to_vec();
        often.extend([("b", 1, false), ("b", 1, true)]);
        assert_eq!(failed_for_nothing(&seen(&often), "c"), Some((2, 3)));
        assert_eq!(failed_for_nothing(&seen(&often), "other"), None);
        // These were just broken, and that something passed before does not excuse it.
        let broken = [
            ("a", 1, true),
            ("a", 1, false),
            ("b", 1, false),
            ("c", 1, false),
        ];
        assert_eq!(failed_for_nothing(&seen(&broken), "c"), None);
    }

    #[test]
    fn tests_that_only_fail_next_to_others_are_run_alone() {
        let crowded = [("a", 4, false), ("a", 1, true)];
        assert!(get_in_each_others_way(&seen(&crowded), "c"));
        let flaky = [("a", 4, false), ("a", 1, false), ("a", 1, true)];
        assert!(!get_in_each_others_way(&seen(&flaky), "c"));
        assert!(!get_in_each_others_way(&seen(&[("a", 4, false)]), "c"));
    }
}
