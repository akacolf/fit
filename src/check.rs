//! `check`: test a branch after landing, and find the commit that broke it.
//!
//! Testing before landing makes everybody wait for the tests. With very many
//! changes it can be better to land at once and test the branch over and over.
//! The newest commit that passed is remembered, so if a later one fails, the
//! culprit is in between, and halving finds it in a few runs.

use crate::commands::{Report, check_warm, report, short};
use crate::error::{Error, Result};
use crate::git::Expect;
use crate::queue::TestSite;
use crate::repo::Repo;
use crate::store::{ObjectType, Oid};
use crate::verify::{Outcome, run_logged};
use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;

pub struct Check {
    pub branch: String,
    pub command: String,
    /// A commit that is known to pass.
    pub good: Option<String>,
    pub warm: Vec<PathBuf>,
    pub timeout_secs: u64,
    pub reruns: u32,
}

/// A run that did not pass.
struct Failure {
    outcome: Outcome,
    /// Tracked files that the command changed. If it repairs what it tests, then
    /// passing says nothing about the commit.
    changed: Vec<String>,
}

struct Tester<'a> {
    repo: &'a Repo,
    args: &'a Check,
    site: Option<TestSite<'a>>,
    runs: usize,
}

impl Tester<'_> {
    /// `None` if the commit passes.
    fn test(&mut self, commit: &str) -> Result<Option<Failure>> {
        let mut failures = 0;
        loop {
            let mut site = match self.site.take() {
                Some(site) => site,
                None => TestSite::open(self.repo, commit)?,
            };
            site.check_out(commit, &self.args.warm)?;
            self.runs += 1;
            // Not to be used again if we do not learn how this ends.
            let quiet = std::mem::replace(&mut site.quiet, false);
            let outcome = run_logged(
                &site.path,
                &self.args.command,
                Duration::from_secs(self.args.timeout_secs),
                &self.repo.state.join("logs"),
            )?;
            let changed = site.changed_files(commit)?;
            // What it left running could disturb the next run.
            if quiet && outcome.quiet {
                site.quiet = true;
                self.site = Some(site);
            }
            let passed = outcome.exit_code == 0 && !outcome.timed_out;
            if passed && changed.is_empty() {
                return Ok(None);
            }
            failures += 1;
            // Changing files is no accident, and running out of time again would
            // take as long again.
            if passed || outcome.timed_out || failures > self.args.reruns {
                return Ok(Some(Failure { outcome, changed }));
            }
        }
    }
}

pub fn check(repo: &Repo, args: &Check) -> Result<Report> {
    for path in &args.warm {
        check_warm(repo, path)?;
    }
    let branch = &args.branch;
    // Passing one command says nothing about another.
    let key = Oid::hash_object(
        ObjectType::Blob,
        format!("{branch}\0{}", args.command).as_bytes(),
    )
    .map_err(|e| Error::new("git_failed", e.message()))?;
    let known = format!("refs/fit/good/{key}");
    // A second one would only repeat the runs of the first.
    let _turn = repo.lock(&format!("_check-{key}"))?;

    let tip = repo.branch_tip(branch)?;
    let on_branch = |id: &String| repo.git.is_ancestor(id, &tip);
    let mut good = match &args.good {
        Some(rev) => {
            let id = repo.git.commit_id(rev)?;
            if !on_branch(&id)? {
                let message = format!("{rev} is not in the history of {branch}");
                return Err(Error::new("not_an_ancestor", message));
            }
            Some(id)
        }
        // It may be gone from the branch, after a reset.
        None => match repo.git.commit_id(&known) {
            Ok(id) if on_branch(&id)? => Some(id),
            _ => None,
        },
    };
    let remember = |id: &str| repo.git.update_ref(&known, id, Expect::Anything);
    if good.as_ref() == Some(&tip) {
        return report(
            json!({ "branch": branch, "commit": tip, "passed": true, "runs": 0 }),
            format!("{branch} is still at {}, which passed", short(&tip)),
        );
    }

    let mut tester = Tester {
        repo,
        args,
        site: None,
        runs: 0,
    };
    let Some(mut failure) = tester.test(&tip)? else {
        remember(&tip)?;
        return report(
            json!({ "branch": branch, "commit": tip, "passed": true, "runs": tester.runs }),
            format!("{branch} passes at {}", short(&tip)),
        );
    };

    // The commits since then, oldest first. The last of them fails.
    let mut suspects = match &good {
        Some(good) => repo.git.landed_since(good, &tip)?,
        None => Vec::new(),
    };
    while suspects.len() > 1 {
        let middle = suspects.len() / 2 - 1;
        match tester.test(&suspects[middle])? {
            None => {
                let passed = suspects.drain(..=middle).next_back();
                if let Some(id) = &passed {
                    remember(id)?;
                }
                good = passed;
            }
            Some(earlier) => {
                failure = earlier;
                suspects.truncate(middle + 1);
            }
        }
    }

    let Failure { outcome, changed } = failure;
    let mut code = "verify_failed";
    let how = if outcome.timed_out {
        format!("takes too long{}", outcome.leftovers())
    } else if outcome.exit_code != 0 {
        format!("exits with {}", outcome.exit_code)
    } else {
        code = "changed_during_verify";
        format!(
            "passes, but changes the files it is testing: {}",
            changed.join(", ")
        )
    };
    let mut message = format!(
        "{branch} fails at {}: `{}` {how}",
        short(&tip),
        args.command
    );
    let mut culprit = json!(null);
    if let Some(id) = suspects.first() {
        let subject = repo
            .git
            .first_parents(id, 1)?
            .pop()
            .and_then(|c| c.message.lines().next().map(String::from))
            .unwrap_or_default();
        // Only known if it was landed with fit.
        let landing = repo.checkpoint(&Repo::landed_ref(id)).ok();
        message += &format!("\n  since {} {subject}", short(id));
        if let Some(l) = &landing {
            message += &format!("\n  from workspace {}", l.meta.workspace);
        }
        culprit = json!({
            "commit": id,
            "message": subject,
            "workspace": landing.as_ref().map(|l| &l.meta.workspace),
            "agent": landing.as_ref().and_then(|l| l.meta.agent.as_ref()),
        });
    } else {
        message += "\n  no commit is known to pass; name one with --good to find the culprit";
    }
    Err(Error::new(code, message).with(json!({
        "branch": branch,
        "commit": tip,
        "culprit": culprit,
        "last_good": good,
        "runs": tester.runs,
        "command": args.command,
        "exit_code": outcome.exit_code,
        "timed_out": outcome.timed_out,
        "left_running": outcome.left_running,
        "files": changed,
        "output": outcome.output,
        "log": outcome.log,
    })))
}
