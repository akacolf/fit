//! `check`: test a branch after landing, and find the commit that broke it.
//!
//! Testing before landing makes everybody wait for the tests. With very many
//! changes it can be better to land at once and test the branch over and over.
//! The newest commit that passed is remembered, so if a later one fails, the
//! culprit is in between, and halving finds it in a few runs.

use crate::commands::{Report, check_warm, report, short};
use crate::deps;
use crate::env::Env;
use crate::error::{Error, Result};
use crate::git::{By, Expect};
use crate::queue::TestSite;
use crate::repo::Repo;
use crate::signoff::SignOff;
use crate::store::{ObjectType, Oid};
use crate::verify::{Outcome, run_logged};
use serde_json::{Value, json};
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
    /// Take the culprit back, if the branch passes without it.
    pub revert: Option<SignOff>,
}

/// A run that did not pass.
struct Failure {
    outcome: Outcome,
    /// Tracked files that the command changed. If it repairs what it tests, then
    /// passing says nothing about the commit.
    changed: Vec<String>,
    /// Dependencies that are installed elsewhere, but not where it ran.
    missing: Vec<String>,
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
                &Env::at(self.repo, &site.path)?,
                Duration::from_secs(self.args.timeout_secs),
                &self.repo.state.join("logs"),
            )?;
            let changed = site.changed_files(commit)?;
            let passed = outcome.exit_code == 0 && !outcome.timed_out;
            let missing = if passed {
                Vec::new()
            } else {
                deps::missing(&site.path, &[&self.repo.cwd_top, &self.repo.root])
            };
            // What it left running could disturb the next run.
            if quiet && outcome.quiet {
                site.quiet = true;
                self.site = Some(site);
            }
            if passed && changed.is_empty() {
                return Ok(None);
            }
            failures += 1;
            // Changing files is no accident, and running out of time again would
            // take as long again.
            if passed || outcome.timed_out || failures > self.args.reruns {
                return Ok(Some(Failure {
                    outcome,
                    changed,
                    missing,
                }));
            }
        }
    }
}

/// What came of taking a commit back.
enum Undone {
    /// The new commit, and whether it has exactly the files that passed.
    Landed(String, bool),
    /// The branch is as it was.
    No(String, Value),
}

/// Take `culprit` back on the branch, if it passes without it. `tip` is what was tested.
fn take_back(
    tester: &mut Tester,
    signoff: SignOff,
    tip: &str,
    culprit: &str,
    subject: &str,
) -> Result<Undone> {
    let (repo, args) = (tester.repo, tester.args);
    let no = |why: String, details| Ok(Undone::No(why, details));
    let after = repo.git.tree_of(culprit)?;
    let before = repo.git.tree_before(culprit)?;
    let merge = repo.merge_trees(&after, &repo.git.tree_of(tip)?, &before)?;
    if !merge.conflicts.is_empty() {
        let files = merge.conflicts;
        let why = format!(
            "later commits changed the same places in {}",
            files.join(", ")
        );
        return no(why, json!({ "files": files }));
    }
    let message = format!(
        "Revert \"{subject}\"\n\nThis reverts commit {culprit}.\nSince then, this failed: {}\n",
        args.command
    );
    let message = signoff.apply(&repo.git, &message)?;
    let tested = repo
        .git
        .commit_tree(&merge.tree, &[tip], &message, By::User)?;
    if let Some(failure) = tester.test(&tested)? {
        let outcome = failure.outcome;
        return no(
            "it does not pass without that commit either".into(),
            json!({ "output": outcome.output, "log": outcome.log, "files": failure.changed }),
        );
    }

    let _lock = repo.lock_repo()?;
    let newest = repo.branch_tip(&args.branch)?;
    let commit = if newest == tip {
        tested.clone()
    } else {
        // Landings went on during the tests, without tests of their own. To wait until there
        // are none could take forever, and the branch would stay broken.
        if !repo.git.is_ancestor(tip, &newest)? {
            return no("the branch was reset meanwhile".into(), json!({}));
        }
        let merge = repo.merge_change(&newest, &merge.tree, tip)?;
        if !merge.conflicts.is_empty() {
            let files = merge.conflicts;
            let why = format!(
                "newer landings changed the same places in {}",
                files.join(", ")
            );
            return no(why, json!({ "files": files }));
        }
        if merge.tree == repo.git.tree_of(&newest)? {
            return no("someone else has just done it".into(), json!({}));
        }
        repo.git
            .commit_tree(&merge.tree, &[&newest], &message, By::User)?
    };
    match repo.advance_branch(&args.branch, &newest, &commit) {
        Ok(()) => Ok(Undone::Landed(commit, newest == tip)),
        Err(e) => no(e.message, e.details),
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

    let Failure {
        outcome,
        changed,
        missing,
    } = failure;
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
    let (mut culprit, mut revert) = (json!(null), json!(null));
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
        if let Some(signoff) = args.revert {
            match take_back(&mut tester, signoff, &tip, id, &subject)? {
                Undone::Landed(commit, exact) => {
                    if exact {
                        remember(&commit)?;
                    }
                    let rest = match exact {
                        true => "it passes now",
                        false => "it passed, but not yet with what landed meanwhile: check again",
                    };
                    message += &format!("\nreverted it as {}; {rest}", short(&commit));
                    return report(
                        json!({
                            "branch": branch,
                            "commit": commit,
                            "passed": exact,
                            "reverted": culprit,
                            "runs": tester.runs,
                            "command": args.command,
                            "output": outcome.output,
                            "log": outcome.log,
                        }),
                        message,
                    );
                }
                Undone::No(why, details) => {
                    message += &format!("\n  not reverted: {why}");
                    revert = json!({ "reason": why, "details": details });
                }
            }
        }
    } else {
        message += "\n  no commit is known to pass; name one with --good to find the culprit";
    }
    message += &deps::hint(&missing, "add");
    Err(Error::new(code, message).with(json!({
        "branch": branch,
        "commit": tip,
        "culprit": culprit,
        "not_reverted": revert,
        "last_good": good,
        "runs": tester.runs,
        "command": args.command,
        "exit_code": outcome.exit_code,
        "timed_out": outcome.timed_out,
        "left_running": outcome.left_running,
        "files": changed,
        "missing_dependencies": missing,
        "output": outcome.output,
        "log": outcome.log,
    })))
}
