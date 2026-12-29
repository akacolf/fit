//! Finding the commit that broke something.

use crate::commands::{Report, check_warm, report, short};
use crate::copy::copy;
use crate::env::Env;
use crate::error::{Error, Result};
use crate::git::{Git, oid};
use crate::queue::{remove, remove_mine, renew_all};
use crate::repo::{Lock, Repo};
use crate::store;
use crate::verify::{Outcome, run_logged};
use crate::{files, worktree};
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

const PREFIX: &str = "_bisect-";

/// A checkout of its own, so that no one's files change meanwhile. It is locked
/// while in use, to tell it from one left by a killed fit.
struct Site<'a> {
    repo: &'a Repo,
    path: PathBuf,
    /// Copies that every commit is tested with, also one that does not ignore them.
    warm: &'a [PathBuf],
    _in_use: Lock,
}

impl<'a> Site<'a> {
    fn create(repo: &'a Repo, commit: &str, warm: &'a [PathBuf]) -> Result<Self> {
        let lock = repo.lock_repo()?;
        let home = repo.make_home()?;
        for entry in fs::read_dir(&home)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(PREFIX)
                && let Some(_abandoned) = repo.try_lock(&name)?
            {
                remove(repo, &entry.path());
            }
        }
        let name = format!("{PREFIX}{}", std::process::id());
        let site = Self {
            repo,
            path: home.join(&name),
            warm,
            _in_use: repo.lock(&name)?,
        };
        if worktree::add(&repo.git, &site.path, commit, &repo.root, &[], lock)? {
            // Only now: from here on, just the files that differ between commits get a new
            // time, and what was built from the others can be used again.
            renew_all(&site.path)?;
        }
        Ok(site)
    }

    /// Run the command on exactly the files of `commit`, plus ignored ones such as
    /// build output, which would take long to make again.
    fn test(&self, commit: &str, command: &str, limit: Duration) -> Result<Outcome> {
        let git = Git::at(&self.path);
        // By force: the command may have changed files, such as a lock file.
        files::reset(&git.open()?, oid(commit)?, false, self.warm)?;
        let env = Env::at(self.repo, &self.path)?;
        let logs = self.repo.state.join("logs");
        let outcome = run_logged(&self.path, command, &env, limit, &logs)?;
        if outcome.timed_out {
            return Err(Error::new(
                "bisect_failed",
                format!(
                    "`{command}` took over {} seconds on {}{}; allow more with --timeout",
                    limit.as_secs(),
                    short(commit),
                    outcome.leftovers()
                ),
            )
            .with(json!({
                "commit": commit,
                "output": outcome.output,
                "left_running": outcome.left_running,
            })));
        }
        Ok(outcome)
    }
}

impl Drop for Site<'_> {
    fn drop(&mut self) {
        remove_mine(self.repo, &self.path);
        let _lock = self.repo.lock_repo();
        // Only works if there are no workspaces in it.
        let _ = fs::remove_dir(self.repo.workspace_home());
    }
}

pub struct Args {
    pub good: String,
    pub bad: Option<String>,
    pub command: String,
    pub warm: Vec<PathBuf>,
    pub limit: Duration,
}

/// Whether the command passed. `None` if it cannot tell.
fn verdict(outcome: &Outcome) -> std::result::Result<Option<bool>, i32> {
    // The same meanings as in `git bisect run`.
    match outcome.exit_code {
        0 => Ok(Some(true)),
        125 => Ok(None),
        1..=124 => Ok(Some(false)),
        code => Err(code),
    }
}

pub fn bisect(repo: &Repo, args: Args) -> Result<Report> {
    let command = args.command.as_str();
    let here = Git::at(&repo.cwd_top);
    let good = here.commit_id(&args.good)?;
    let bad = match (&args.bad, repo.current()?) {
        (Some(rev), _) => here.commit_id(rev)?,
        (None, Some(ws)) => repo.branch_tip(&ws.target)?,
        (None, None) => here.commit_id("HEAD")?,
    };
    if good == bad || !repo.git.is_ancestor(&good, &bad)? {
        return Err(Error::new(
            "bad_arguments",
            format!(
                "the good commit {} must come before the bad one {}",
                short(&good),
                short(&bad)
            ),
        ));
    }
    for path in &args.warm {
        check_warm(repo, path)?;
    }
    let site = Site::create(repo, &bad, &args.warm)?;
    for dir in &args.warm {
        copy(&repo.root.join(dir), &site.path.join(dir))?;
    }

    // Otherwise a command that never works would blame the first commit after
    // the good one, and one that always does would blame the bad one.
    for (commit, passes) in [(&good, true), (&bad, false)] {
        let outcome = site.test(commit, command, args.limit)?;
        if verdict(&outcome) != Ok(Some(passes)) {
            return Err(Error::new(
                "bad_arguments",
                format!(
                    "`{command}` exited with {} on {}, which was said to be {}",
                    outcome.exit_code,
                    short(commit),
                    if passes { "good" } else { "bad" }
                ),
            )
            .with(json!({
                "commit": commit, "exit_code": outcome.exit_code, "output": outcome.output,
            })));
        }
    }

    let mut suspects = Suspects::new(&repo.git, &good, &bad)?;
    let mut steps = Vec::new();
    while let Some(commit) = suspects.next() {
        let outcome = site.test(&commit, command, args.limit)?;
        let word = match verdict(&outcome) {
            Ok(Some(passed)) => {
                suspects.learn(&commit, passed);
                if passed { "good" } else { "bad" }
            }
            Ok(None) => {
                suspects.skip(&commit);
                "skip"
            }
            Err(code) => {
                return Err(Error::new(
                    "bisect_failed",
                    format!(
                        "`{command}` could not run on {}: it exited with {code}",
                        short(&commit)
                    ),
                )
                .with(json!({ "commit": commit, "output": outcome.output, "steps": steps })));
            }
        };
        steps.push(json!({ "commit": commit, "result": word }));
    }
    let left = suspects.left();
    let [first] = &left[..] else {
        return Err(Error::new(
            "bisect_failed",
            format!(
                "the command could not tell for the commits that are left; it is one of: {}",
                left.join(" ")
            ),
        )
        .with(json!({ "steps": steps, "commits": left })));
    };
    let message = repo.git.message(first)?;
    let author = repo.git.author(first)?;
    report(
        json!({ "first_bad": first, "message": message, "author": author, "steps": steps }),
        format!(
            "{} is the first bad commit: {}\n  by {author}\n  to see it: fit show {}; to take it back in a workspace: fit revert {}",
            short(first),
            message.lines().next().unwrap_or_default(),
            short(first),
            short(first)
        ),
    )
}

/// The commits that may be the first bad one, and what each brings along.
struct Suspects {
    /// Parents come before their children. The last one is known to be bad.
    ids: Vec<String>,
    /// For each commit, the suspects that it includes, as a set of bits. Itself, too.
    includes: Vec<Vec<u64>>,
    /// Which are still suspects.
    open: Vec<u64>,
    skipped: Vec<u64>,
}

fn has(set: &[u64], i: usize) -> bool {
    set[i / 64] >> (i % 64) & 1 == 1
}

fn put(set: &mut [u64], i: usize) {
    set[i / 64] |= 1 << (i % 64);
}

impl Suspects {
    fn new(git: &Git, good: &str, bad: &str) -> Result<Self> {
        let history = git.with(|r| {
            let mut walk = r.revwalk()?;
            walk.set_sorting(store::Sort::TOPOLOGICAL | store::Sort::REVERSE)?;
            walk.push(oid(bad)?)?;
            walk.hide(oid(good)?)?;
            let mut all = Vec::new();
            for id in walk {
                let commit = r.find_commit(id?)?;
                let parents: Vec<_> = commit.parent_ids().collect();
                all.push((commit.id(), parents));
            }
            Ok(all)
        })?;
        Ok(Self::from(&history))
    }

    fn from<T: Eq + std::hash::Hash + ToString>(history: &[(T, Vec<T>)]) -> Self {
        let words = history.len().div_ceil(64);
        let place: HashMap<&T, usize> = history
            .iter()
            .enumerate()
            .map(|(i, (id, _))| (id, i))
            .collect();
        let mut includes: Vec<Vec<u64>> = Vec::with_capacity(history.len());
        let mut open = vec![0; words];
        for (i, (_, parents)) in history.iter().enumerate() {
            let mut set = vec![0; words];
            for parent in parents.iter().filter_map(|p| place.get(p)) {
                for (word, more) in set.iter_mut().zip(&includes[*parent]) {
                    *word |= more;
                }
            }
            put(&mut set, i);
            put(&mut open, i);
            includes.push(set);
        }
        Self {
            ids: history.iter().map(|(id, _)| id.to_string()).collect(),
            includes,
            open,
            skipped: vec![0; words],
        }
    }

    fn place(&self, commit: &str) -> usize {
        let found = self.ids.iter().position(|id| id == commit);
        found.expect("only suspects are tested")
    }

    /// The commit whose test rules out the most, whatever comes out.
    fn next(&self) -> Option<String> {
        let total: u32 = self.open.iter().map(|w| w.count_ones()).sum();
        (0..self.ids.len())
            .filter(|i| has(&self.open, *i) && !has(&self.skipped, *i))
            .map(|i| {
                let both = self.includes[i].iter().zip(&self.open);
                let within: u32 = both.map(|(a, b)| (a & b).count_ones()).sum();
                (within.min(total - within), i)
            })
            // Zero for the one that includes all of them, which is known to be bad.
            .filter(|(gain, _)| *gain > 0)
            .max_by_key(|(gain, i)| (*gain, std::cmp::Reverse(*i)))
            .map(|(_, i)| self.ids[i].clone())
    }

    fn learn(&mut self, commit: &str, passed: bool) {
        let includes = &self.includes[self.place(commit)];
        for (word, inside) in self.open.iter_mut().zip(includes) {
            *word &= if passed { !inside } else { *inside };
        }
    }

    fn skip(&mut self, commit: &str) {
        let i = self.place(commit);
        put(&mut self.skipped, i);
    }

    fn left(&self) -> Vec<String> {
        (0..self.ids.len())
            .filter(|i| has(&self.open, *i))
            .map(|i| self.ids[i].clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::Suspects;

    /// Search a history in which `broken` is to blame. Returns what is left, and the tests.
    fn search(history: &[(u32, Vec<u32>)], broken: u32, skip: &[u32]) -> (Vec<String>, usize) {
        let has_it = |commit: u32| {
            let mut todo = vec![commit];
            while let Some(c) = todo.pop() {
                if c == broken {
                    return true;
                }
                let found = history.iter().find(|(id, _)| *id == c);
                todo.extend(found.into_iter().flat_map(|(_, parents)| parents));
            }
            false
        };
        let mut suspects = Suspects::from(history);
        let mut tests = 0;
        while let Some(commit) = suspects.next() {
            tests += 1;
            let id = commit.parse().unwrap();
            if skip.contains(&id) {
                suspects.skip(&commit);
            } else {
                suspects.learn(&commit, !has_it(id));
            }
        }
        (suspects.left(), tests)
    }

    #[test]
    fn the_first_bad_commit_is_found_in_few_steps() {
        let line: Vec<(u32, Vec<u32>)> = (1..=1000).map(|i| (i, vec![i - 1])).collect();
        for broken in [1, 2, 499, 500, 999, 1000] {
            let (left, tests) = search(&line, broken, &[]);
            assert_eq!(left, [broken.to_string()]);
            assert!(tests <= 10, "{tests} tests for {broken}");
        }
        // Two branches from the good commit 0, merged by 6.
        let merged = [
            (1, vec![0]),
            (2, vec![1]),
            (3, vec![0]),
            (4, vec![3]),
            (5, vec![4]),
            (6, vec![2, 5]),
        ];
        for broken in 1..=6 {
            assert_eq!(search(&merged, broken, &[]).0, [broken.to_string()]);
        }
    }

    #[test]
    fn commits_that_cannot_be_tested_are_passed_over() {
        let line: Vec<(u32, Vec<u32>)> = (1..=8).map(|i| (i, vec![i - 1])).collect();
        assert_eq!(search(&line, 6, &[4, 3]).0, ["6"]);
        assert_eq!(search(&line, 5, &[4, 5]).0, ["4", "5", "6"]);
    }
}
