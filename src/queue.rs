//! `land --verify`: only ever move the target branch to files that passed.
//!
//! There is no server. Every `land --verify` files a request and then waits for
//! the lock of its target branch. Whoever gets it serves the oldest request for
//! that branch together with all others that can share a test run. The rest leave
//! as soon as they find their answer, also while tests for others still run. Other
//! branches have their own lock and never wait for this one.
//!
//! A batch is merged into one candidate and tested once, in a checkout of its
//! own. If that fails, the first half is tried, and so on, which singles out the
//! bad change in a few runs. Then all that are left are tried together again. With `jobs`, several beginnings
//! of the batch are tried at once, each in a checkout of its own.
//!
//! A request file stays locked while its process lives, so requests of killed
//! processes are recognised and thrown away.

use crate::commands::{check_warm, conflict, short};
use crate::copy::copy;
use crate::crash::step;
use crate::env::Env;
use crate::error::{Error, Result};
use crate::git::{By, Git, oid, renew_file};
use crate::repo::{Lock, Repo, Verify, Workspace};
use crate::store;
use crate::verify::{Outcome, run_logged};
use crate::{deps, files, journal, worktree};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How often to test again because someone else moved the target meanwhile.
const ATTEMPTS: usize = 10;

/// How long an answer may lie there before the one who waits for it looks.
const LOOK_AGAIN: Duration = Duration::from_millis(200);

#[derive(Serialize, Deserialize, Clone)]
pub struct Request {
    pub ws: Workspace,
    /// The checkpoint to land, with its files and base.
    pub head: String,
    pub tree: String,
    pub base: String,
    pub message: String,
    pub command: String,
    pub timeout_secs: u64,
    /// How often to run a failing command again before believing it.
    #[serde(default)]
    pub reruns: u32,
    /// How many tests may run at once while looking for what fails.
    #[serde(default = "one")]
    pub jobs: usize,
    pub author: String,
    pub committer: String,
}

/// What requests of older versions mean.
fn one() -> usize {
    1
}

impl Request {
    fn shares_a_run_with(&self, other: &Request) -> bool {
        self.ws.target == other.ws.target
            && self.command == other.command
            && self.timeout_secs == other.timeout_secs
            && self.reruns == other.reruns
            && self.ws.warm == other.ws.warm
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum Answer {
    Landed {
        commit: String,
        tree: String,
        /// How many changes were tested together.
        batch: usize,
        /// How often the tests failed on these files before they passed.
        #[serde(default)]
        failed_before: u32,
    },
    Nothing,
    Refused {
        code: String,
        message: String,
        details: Value,
    },
}

impl Answer {
    fn refuse(e: Error) -> Self {
        Answer::Refused {
            code: e.code.into(),
            message: e.message,
            details: e.details,
        }
    }

    /// Turn a refusal back into the error it was.
    pub fn into_error(code: &str, message: String, details: Value) -> Error {
        let code = ["conflict", "verify_failed", "changed_during_verify"]
            .into_iter()
            .find(|c| *c == code)
            .unwrap_or("target_busy");
        Error::new(code, message).with(details)
    }
}

/// A filed request. Its files go away with it.
struct Ticket {
    path: PathBuf,
    _alive: File,
}

impl Ticket {
    fn file(repo: &Repo, request: &Request) -> Result<Self> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let id = format!("{now:024}-{}-{}", std::process::id(), request.ws.name);
        let queue = repo.state.join("queue");
        let path = queue.join(format!("{id}.json"));
        let tmp = queue.join(format!("{id}.tmp"));
        // Lock it before it can be seen, or it would look abandoned.
        let alive = File::create(&tmp)?;
        crate::sys::lock(&alive)?;
        fs::write(&tmp, serde_json::to_vec(request)?)?;
        crate::sys::replace(&tmp, &path)?;
        Ok(Self {
            path,
            _alive: alive,
        })
    }

    fn answer(&self) -> Result<Option<Answer>> {
        match crate::sys::read(self.path.with_extension("answer")) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let _ = crate::sys::delete(&self.path);
        let _ = crate::sys::delete(self.path.with_extension("answer"));
    }
}

/// Queue a request and return once it has been decided.
pub fn submit(repo: &Repo, request: &Request) -> Result<Answer> {
    let ticket = Ticket::file(repo, request)?;
    step("filed");
    let turn = turn(&request.ws.target)?;
    let mut held = repo.try_lock(&turn)?;
    if held.is_none() {
        // Whoever has the turn may answer us and then go on testing for others.
        let coming = repo.lock_later(&turn)?;
        let mut pause = Duration::from_millis(10);
        while held.is_none() {
            if let Some(answer) = ticket.answer()? {
                return Ok(answer);
            }
            held = match coming.recv_timeout(pause) {
                Ok(lock) => Some(lock?),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => Some(repo.lock(&turn)?),
            };
            pause = (pause * 2).min(LOOK_AGAIN);
        }
    }
    loop {
        if let Some(answer) = ticket.answer()? {
            return Ok(answer);
        }
        serve(repo, &request.ws.target)?;
    }
}

/// Name of the lock for landing on `target`. Branch names can have slashes and
/// be as long as a file name may be, or differ only in case, so use a hash.
fn turn(target: &str) -> Result<String> {
    let hash = store::Oid::hash_object(store::ObjectType::Blob, target.as_bytes())
        .map_err(|e| Error::new("git_failed", e.message()))?;
    Ok(format!("_queue-{hash}"))
}

struct Waiting {
    path: PathBuf,
    request: Request,
}

impl Waiting {
    fn reply(&self, answer: &Answer) -> Result<()> {
        let tmp = self.path.with_extension("answer-tmp");
        fs::write(&tmp, serde_json::to_vec(answer)?)?;
        crate::sys::replace(tmp, self.path.with_extension("answer"))?;
        Ok(())
    }

    fn answered(&self) -> bool {
        self.path.with_extension("answer").exists()
    }
}

/// Undecided requests of living processes to land on `target`, oldest first.
fn waiting(repo: &Repo, target: &str) -> Result<Vec<Waiting>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(repo.state.join("queue"))? {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Ok(file) = crate::sys::open(&path) else {
            continue; // withdrawn just now
        };
        if crate::sys::try_lock(&file).unwrap_or(false) {
            let _ = fs::remove_file(path.with_extension("answer"));
            let _ = fs::remove_file(&path);
            continue;
        }
        let Ok(bytes) = crate::sys::read(&path) else {
            continue;
        };
        let request: Request = serde_json::from_slice(&bytes)?;
        let w = Waiting { path, request };
        if w.request.ws.target == target && !w.answered() {
            found.push(w);
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

/// Decide the oldest request and all that can be tested along with it.
fn serve(repo: &Repo, target: &str) -> Result<()> {
    let mut all = waiting(repo, target)?.into_iter();
    let first = all
        .next()
        .ok_or_else(|| Error::new("io", "the landing request disappeared"))?;
    let mut request = first.request.clone();
    let mut batch = vec![first];
    batch.extend(all.filter(|w| w.request.shares_a_run_with(&request)));
    // Whoever allows fewer may know that these tests get in each other's way.
    let fewest = batch.iter().map(|w| w.request.jobs).min();
    request.jobs = fewest.unwrap_or(1).max(1);
    let tip = repo.branch_tip(&request.ws.target)?;
    let mut round = Round {
        repo,
        sites: vec![TestSite::open(repo, &tip)?],
        request,
        known: HashMap::new(),
        failed: false,
        decided: 0,
        refused: 0,
    };
    round.settle(batch)
}

/// One change on its way into the target.
struct Candidate {
    waiting: Waiting,
    tree: String,
}

enum Advance {
    /// The commits, one per candidate.
    Done(Vec<String>),
    /// Someone else moved the target; the test result is for the wrong files.
    Outdated,
    Blocked(Error),
}

struct Round<'a> {
    repo: &'a Repo,
    /// At least one, and more once tests ran at the same time.
    sites: Vec<TestSite<'a>>,
    /// Target, command and so on, which the whole batch has in common.
    request: Request,
    /// Results by tree, so that splitting never repeats a run.
    known: HashMap<String, Tested>,
    /// Something failed, so more may.
    failed: bool,
    /// How many were landed or refused after tests, and how many of them were refused.
    decided: usize,
    refused: usize,
}

/// Why the tests did not pass, if they did not.
type Verdict = std::result::Result<(), Error>;

/// What came of testing one tree.
#[derive(Clone)]
struct Tested {
    verdict: Verdict,
    /// How many runs failed.
    failures: u32,
}

/// Up to `count` numbers between 0 and `end`, without these two, evenly spread.
fn spread(count: usize, end: usize) -> Vec<usize> {
    let count = count.min(end - 1);
    (1..=count).map(|i| i * end / (count + 1)).collect()
}

impl Round<'_> {
    /// Land or refuse every request in `list`.
    fn settle(&mut self, mut list: Vec<Waiting>) -> Result<()> {
        let mut outdated = 0;
        // How many of them, from the first, are known to fail together.
        let mut suspects = None;
        loop {
            list.retain(|w| !w.answered());
            if list.is_empty() {
                return Ok(());
            }
            let size = suspects.take().unwrap_or_else(|| self.promising());
            let untouched = list.split_off(size.min(list.len()));
            let tip = self.repo.branch_tip(&self.request.ws.target)?;
            let (mut chosen, later) = self.combine(&tip, list)?;
            if chosen.is_empty() {
                list = untouched; // each was answered without a test
                continue;
            }

            // How many of them, from the first, pass together, and with how many they fail.
            let (passed, failing) = self.search(&tip, &chosen)?;
            let alone = chosen.len() == 1;
            let mut rest = chosen.split_off(passed);
            if let Some(last) = chosen.last() {
                let failed_before = self.known.get(&last.tree).map_or(0, |t| t.failures);
                match self.advance(&tip, &chosen, failed_before)? {
                    Advance::Done(commits) => {
                        let batch = chosen.len();
                        self.decided += batch;
                        for (c, commit) in chosen.into_iter().zip(commits) {
                            c.waiting.reply(&Answer::Landed {
                                commit,
                                tree: c.tree,
                                batch,
                                failed_before,
                            })?;
                        }
                    }
                    Advance::Outdated => {
                        outdated += 1;
                        list = requests(chosen);
                        list.extend(requests(rest));
                        list.extend(later);
                        if outdated == ATTEMPTS {
                            self.give_up(&list)?;
                            list.clear();
                            outdated = 0;
                        } else {
                            suspects = Some(list.len());
                        }
                        list.extend(untouched);
                        continue;
                    }
                    Advance::Blocked(e) if passed == 1 => {
                        chosen.remove(0).waiting.reply(&Answer::refuse(e))?;
                    }
                    Advance::Blocked(_) => {
                        let second = chosen.split_off(passed / 2);
                        self.settle(requests(chosen))?;
                        self.settle(requests(second))?;
                    }
                }
            } else if alone {
                // On its own, on top of the real target: this one is to blame.
                let first = rest.remove(0);
                let verdict = self.known.get(&first.tree).map(|t| t.verdict.clone());
                let Some(Err(e)) = verdict else {
                    return Err(Error::new("io", "the result of a test disappeared"));
                };
                first.waiting.reply(&Answer::refuse(e))?;
                self.decided += 1;
                self.refused += 1;
            }
            outdated = 0;
            // Look for the culprit among those up to the failure. Once it is refused, the
            // others there are no more likely to fail than those that come after.
            suspects = Some(failing - passed).filter(|_| !rest.is_empty());
            list = requests(rest);
            // They are older than those not looked at yet.
            list.extend(later);
            list.extend(untouched);
        }
    }

    /// How many to test together if nothing is known about them: at first all, as mostly none
    /// is bad, and later as many as had one bad change among them so far. The 5 stands for
    /// good ones seen before, as one culprit alone says little about the others. This is meant
    /// for few culprits: if about half of a small batch is bad, it takes a run more than halving.
    fn promising(&self) -> usize {
        match self.refused {
            0 => usize::MAX,
            n => ((self.decided + 5) / n).max(1),
        }
    }

    fn give_up(&self, list: &[Waiting]) -> Result<()> {
        for w in list {
            w.reply(&Answer::refuse(Error::new(
                "target_busy",
                format!(
                    "nothing was landed: {} kept moving during the tests; try again",
                    self.request.ws.target
                ),
            )))?;
        }
        Ok(())
    }

    /// Merge requests on top of each other. What does not fit on top of the
    /// others is returned for later: they may yet fail and not land at all.
    fn combine(&self, tip: &str, list: Vec<Waiting>) -> Result<(Vec<Candidate>, Vec<Waiting>)> {
        let repo = self.repo;
        let mut at = tip.to_string();
        let mut at_tree = repo.git.tree_of(tip)?;
        let (mut chosen, mut later) = (Vec::new(), Vec::new());
        for w in list {
            let merge = repo.merge_change(&at, &w.request.tree, &w.request.base)?;
            if merge.conflicts.is_empty() && merge.tree != at_tree {
                at = repo.as_change(&merge.tree, &at)?;
                at_tree = merge.tree.clone();
                chosen.push(Candidate {
                    waiting: w,
                    tree: merge.tree,
                });
            } else if !chosen.is_empty() {
                later.push(w);
            } else if merge.conflicts.is_empty() {
                w.reply(&Answer::Nothing)?;
            } else {
                let what = format!(
                    "nothing was landed: merging into {}",
                    self.request.ws.target
                );
                w.reply(&Answer::refuse(conflict(&what, merge.conflicts, tip)))?;
            }
        }
        Ok((chosen, later))
    }

    /// Test the changes together, and if they fail, some of their beginnings. Returns the
    /// most that passed, and the fewest above that which failed, or all if none did.
    fn search(&mut self, tip: &str, chosen: &[Candidate]) -> Result<(usize, usize)> {
        let (all, jobs) = (chosen.len(), self.request.jobs);
        if all == 1 {
            let passed = self.test_alone(tip, &chosen[0].tree)?;
            return Ok((usize::from(passed), 1));
        }
        // Where one failed there are often more, so do not wait to be told.
        let mut sizes = match self.failed {
            true => spread(jobs - 1, all),
            false => Vec::new(),
        };
        sizes.push(all);
        // If all are known to fail, only the beginnings are of interest, which come next.
        if !self.known.contains_key(&chosen[all - 1].tree) {
            self.test(tip, chosen, &sizes)?;
        }
        if self.passes(&chosen[all - 1]) == Some(false)
            && !chosen[..all - 1].iter().any(|c| self.passes(c).is_some())
        {
            self.test(tip, chosen, &spread(jobs, all))?;
        }
        let with = |size: &usize, result| self.passes(&chosen[size - 1]) == Some(result);
        let passed = (1..=all).rev().find(|n| with(n, true)).unwrap_or(0);
        let failing = (passed + 1..=all).find(|n| with(n, false)).unwrap_or(all);
        Ok((passed, failing))
    }

    /// What is known about a candidate along with all before it.
    fn passes(&self, candidate: &Candidate) -> Option<bool> {
        self.known
            .get(&candidate.tree)
            .map(|tested| tested.verdict.is_ok())
    }

    /// Test the first `sizes` changes, each number of them at the same time as the others.
    fn test(&mut self, tip: &str, chosen: &[Candidate], sizes: &[usize]) -> Result<()> {
        let mut trees: Vec<&str> = Vec::new();
        for size in sizes {
            let tree = chosen[size - 1].tree.as_str();
            if !self.known.contains_key(tree) && !trees.contains(&tree) {
                trees.push(tree);
            }
        }
        while self.sites.len() < trees.len() {
            self.sites.push(TestSite::open(self.repo, tip)?);
        }
        let (repo, request, at_once) = (self.repo, &self.request, trees.len());
        let verdicts: Vec<Result<Verdict>> = std::thread::scope(|scope| {
            let runs: Vec<_> = trees
                .iter()
                .zip(&mut self.sites)
                .map(|(tree, site)| {
                    scope.spawn(move || run(repo, request, site, (tip, tree), at_once))
                })
                .collect();
            runs.into_iter()
                .map(|r| r.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                .collect()
        });
        for (tree, verdict) in trees.into_iter().zip(verdicts) {
            self.learn(tree, verdict?);
        }
        Ok(())
    }

    fn learn(&mut self, tree: &str, verdict: Verdict) {
        self.failed |= verdict.is_err();
        let before = self.known.get(tree).map_or(0, |t| t.failures);
        let failures = before + u32::from(verdict.is_err());
        let tested = Tested { verdict, failures };
        self.known.insert(tree.to_string(), tested);
    }

    /// Whether one change passes on top of the target. Failing is only believed after
    /// `reruns` more runs, also if it was seen in an earlier batch: this is the change that
    /// would be blamed. More of them are split instead, which tests them again anyway.
    fn test_alone(&mut self, tip: &str, tree: &str) -> Result<bool> {
        loop {
            if let Some(t) = self.known.get(tree) {
                match &t.verdict {
                    // Running out of time again would take as long again.
                    Err(e)
                        if t.failures <= self.request.reruns
                            && e.code == "verify_failed"
                            && e.details["timed_out"] != true => {}
                    verdict => return Ok(verdict.is_ok()),
                }
            }
            let verdict = run(self.repo, &self.request, &mut self.sites[0], (tip, tree), 1)?;
            self.learn(tree, verdict);
        }
    }

    /// Commit the tested candidates and move the target to the last of them.
    fn advance(&self, tip: &str, chosen: &[Candidate], failed_before: u32) -> Result<Advance> {
        let repo = self.repo;
        let target = &self.request.ws.target;
        step("tested");
        let _lock = repo.lock_repo()?;
        if repo.branch_tip(target)? != tip {
            return Ok(Advance::Outdated);
        }
        let mut commits: Vec<String> = Vec::new();
        for c in chosen {
            let r = &c.waiting.request;
            let parent = commits.last().map_or(tip, String::as_str);
            let by = By::Someone(&r.author, &r.committer);
            commits.push(repo.git.commit_tree(&c.tree, &[parent], &r.message, by)?);
        }
        for (c, commit) in chosen.iter().zip(&commits) {
            let r = &c.waiting.request;
            let verify = Verify {
                command: r.command.clone(),
                exit_code: 0,
                failed_before,
            };
            repo.record_landing(&r.ws, &r.head, commit, &c.tree, &r.message, Some(verify))?;
        }
        step("recorded");
        let last = commits.last().expect("a batch is never empty");
        if let Err(e) = repo.advance_branch(target, tip, last) {
            commits.iter().for_each(|c| repo.forget_landing(c));
            return Ok(Advance::Blocked(e));
        }
        step("moved");
        Ok(Advance::Done(commits))
    }
}

fn requests(candidates: Vec<Candidate>) -> Vec<Waiting> {
    candidates.into_iter().map(|c| c.waiting).collect()
}

/// Test the files `tree` as they would be on the target, while `at_once - 1` other tests run.
fn run<'a>(
    repo: &'a Repo,
    request: &Request,
    site: &mut TestSite<'a>,
    (tip, tree): (&str, &str),
    at_once: usize,
) -> Result<Verdict> {
    let commit = repo.as_change(tree, tip)?;
    if site.left_running {
        // It could change files during the next tests.
        *site = TestSite::open(repo, tip)?;
    }
    site.check_out(&commit, &request.ws.warm)?;
    step("checked-out");
    let command = &request.command;
    let quiet = std::mem::replace(&mut site.quiet, false);
    let since = Instant::now();
    let outcome = run_logged(
        &site.path,
        command,
        &Env::at(repo, &site.path)?,
        Duration::from_secs(request.timeout_secs),
        &repo.state.join("logs"),
    )?;
    site.quiet = quiet && outcome.quiet;
    site.left_running = outcome.left_running;
    let changed = site.changed_files(&commit)?;
    let took = since.elapsed().saturating_sub(outcome.waited);
    let missing = if outcome.exit_code == 0 {
        Vec::new()
    } else {
        deps::missing(&site.path, &[&request.ws.path])
    };
    let verdict = judge(command, &outcome, changed, missing, tip);
    let test = journal::Test {
        passed: verdict.is_ok(),
        timed_out: outcome.timed_out,
        jobs: at_once,
        ..journal::Test::default()
    };
    journal::tested(repo, &request.ws.name, tree, command, took, test);
    Ok(verdict)
}

fn judge(
    command: &str,
    outcome: &Outcome,
    changed: Vec<String>,
    missing: Vec<String>,
    tip: &str,
) -> Verdict {
    let details = json!({
        "command": command,
        "exit_code": outcome.exit_code,
        "timed_out": outcome.timed_out,
        "left_running": outcome.left_running,
        "output": outcome.output,
        "log": outcome.log,
        "target_commit": tip,
        "files": changed,
        "missing_dependencies": missing,
    });
    if outcome.exit_code != 0 || outcome.timed_out {
        let how = if outcome.timed_out {
            format!("took too long{}", outcome.leftovers())
        } else {
            format!("exited with {}", outcome.exit_code)
        };
        let message = format!(
            "nothing was landed: merged onto {}, `{command}` {how}{}",
            short(tip),
            deps::hint(&missing, "start the next workspace with")
        );
        return Err(Error::new("verify_failed", message).with(details));
    }
    if !changed.is_empty() {
        let message = format!(
            "nothing was landed: `{command}` passed, but changed the files it was testing: {}",
            changed.join(", ")
        );
        return Err(Error::new("changed_during_verify", message).with(details));
    }
    Ok(())
}

/// A checkout to run tests in, next to the workspaces. Writing all files of a
/// big repository takes long, so one is kept for the next landing, on whatever
/// branch that is.
///
/// Only an idle one is reused: a file in `idle_dir` names it once its tests are
/// known to be over, and is deleted before it is used again. If fit is killed
/// there is no such file, and the tests may still be running in there, so it is
/// replaced. While in use it is locked, so that landings on other branches can
/// tell it from one left by a killed fit.
pub struct TestSite<'a> {
    repo: &'a Repo,
    pub path: PathBuf,
    /// Something was tested here before.
    used: bool,
    /// It was made from clones, which have old times.
    cloned: bool,
    /// Every command that ran here is over, along with all it started.
    pub quiet: bool,
    /// Something that ran here could not be stopped.
    left_running: bool,
    _in_use: Lock,
}

const SITE_PREFIX: &str = "_verify-";

fn idle_dir(repo: &Repo) -> PathBuf {
    repo.state.join("idle-sites")
}

/// Names of the idle checkouts.
pub fn idle(repo: &Repo) -> Vec<String> {
    let Ok(entries) = fs::read_dir(idle_dir(repo)) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with(SITE_PREFIX))
        .collect()
}

/// Take an idle checkout, if there is one, so that nobody else will use it.
fn take_idle(repo: &Repo) -> Option<(PathBuf, Lock)> {
    idle(repo).into_iter().find_map(|name| {
        // Never wait here: whoever was faster keeps it locked during its tests,
        // and our caller may hold the lock on the repository, which they need.
        let in_use = repo.try_lock(&name).ok()??;
        // Of all that try, one succeeds in deleting the file.
        fs::remove_file(idle_dir(repo).join(&name)).ok()?;
        let path = repo.workspace_home().join(&name);
        path.join(".git").exists().then_some((path, in_use))
    })
}

/// Remove checkouts that are neither idle nor in use: a killed fit left them. The caller
/// holds the lock on the repository.
fn remove_abandoned(repo: &Repo) -> Result<()> {
    let Ok(entries) = fs::read_dir(repo.workspace_home()) else {
        return Ok(()); // there are none yet
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(SITE_PREFIX)
            && let Some(_abandoned) = repo.try_lock(&name)?
            && !idle(repo).contains(&name)
        {
            remove(repo, &entry.path());
        }
    }
    Ok(())
}

/// Remove the checkouts that nobody uses. The caller holds the lock on the repository.
pub fn tidy(repo: &Repo) {
    let _ = remove_abandoned(repo);
    while let Some((path, _in_use)) = take_idle(repo) {
        remove(repo, &path);
    }
}

impl<'a> TestSite<'a> {
    pub fn open(repo: &'a Repo, commit: &str) -> Result<Self> {
        let Some((path, in_use)) = take_idle(repo) else {
            return Self::create(repo, commit);
        };
        // Otherwise they would stay for as long as there is an idle one to use.
        if let Ok(_lock) = repo.lock_repo() {
            let _ = remove_abandoned(repo);
        }
        Ok(Self {
            repo,
            path,
            used: true,
            cloned: false,
            quiet: true,
            left_running: false,
            _in_use: in_use,
        })
    }

    fn create(repo: &'a Repo, commit: &str) -> Result<Self> {
        let lock = repo.lock_repo()?;
        let home = repo.make_home()?;
        remove_abandoned(repo)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        // Never the same path twice: old tests may still be writing to it.
        let name = format!("{SITE_PREFIX}{}-{now}", std::process::id());
        let in_use = repo.lock(&name)?;
        let path = home.join(name);
        let cloned = match worktree::add(&repo.git, &path, commit, &repo.root, &[], lock) {
            Ok(cloned) => cloned,
            Err(e) => {
                remove_mine(repo, &path);
                return Err(e);
            }
        };
        Ok(Self {
            repo,
            path,
            used: false,
            cloned,
            quiet: true,
            left_running: false,
            _in_use: in_use,
        })
    }

    /// Hold exactly the files of `commit` plus fresh copies of warm paths.
    pub fn check_out(&mut self, commit: &str, warm: &[PathBuf]) -> Result<()> {
        if self.used && self.reset(commit).is_err() {
            // Whatever is wrong with it, a new one will do.
            let new = Self::create(self.repo, commit)?;
            *self = new;
        }
        if !self.used {
            self.reset(commit)?;
        }
        self.used = true;
        for path in warm {
            // It may be gone from the main tree, or no longer be ignored.
            if check_warm(self.repo, path).is_ok() {
                copy(&self.repo.root.join(path), &self.path.join(path))?;
            }
        }
        Ok(())
    }

    fn reset(&self, commit: &str) -> Result<()> {
        files::reset(&Git::at(&self.path).open()?, oid(commit)?, true, &[])?;
        // Files that stay the same were left alone. In a new checkout, all of them have just
        // been written.
        if self.used || self.cloned {
            renew_all(&self.path)?;
        }
        Ok(())
    }

    /// Tracked files that differ from `commit`.
    pub fn changed_files(&self, commit: &str) -> Result<Vec<String>> {
        Git::at(&self.path).edited(commit)
    }
}

impl Drop for TestSite<'_> {
    fn drop(&mut self) {
        // Build output can be big, and the next tests may not use it anyway.
        let tidy = || {
            let git = Git::at(&self.path);
            git.open()
                .and_then(|r| files::clean(&r, &r.index()?, true, &[]))
                .is_ok()
        };
        // One is enough to keep, however many branches were landed on at once.
        // Look again after tidying, which takes a while, and let nobody else in between.
        if self.quiet
            && idle(self.repo).is_empty()
            && tidy()
            && let Ok(_choosing) = self.repo.lock("_idle")
            && idle(self.repo).is_empty()
            && let Some(name) = self.path.file_name()
            && fs::create_dir_all(idle_dir(self.repo)).is_ok()
            && fs::write(idle_dir(self.repo).join(name), "").is_ok()
        {
            return;
        }
        remove_mine(self.repo, &self.path);
        let _lock = self.repo.lock_repo();
        // Only works if there are no workspaces in it.
        let _ = fs::remove_dir(self.repo.workspace_home());
    }
}

/// Give every tracked file of a checkout a new time. Build tools compare times, and would
/// take what was built from other versions of these files, in a warm path or a shared
/// cache, for up to date. Files that are clones have the times of the main working tree.
pub fn renew_all(path: &Path) -> Result<()> {
    let now = SystemTime::now();
    // Files with a new time would seem changed, and all of them would be read during the
    // next steps, unless the index knows the new times.
    if Git::at(path).renew_files(now).is_err() {
        renew(path, now)?;
    }
    Ok(())
}

/// Set the time of every file in `dir`, except git's own.
fn renew(dir: &Path, now: SystemTime) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if entry.file_name() == ".git" {
            continue;
        }
        if kind.is_dir() {
            renew(&entry.path(), now)?;
        } else if kind.is_file() {
            renew_file(&entry.path(), now)?;
        }
    }
    Ok(())
}

/// Remove a checkout that the caller has locked, so that nobody else will. This can take
/// long, so do it without the lock on the repository.
pub fn remove_mine(repo: &Repo, path: &Path) {
    if worktree::remove(&repo.git, path).is_ok() {
        forget_lock(repo, path);
    } else {
        let _lock = repo.lock_repo();
        remove(repo, path);
    }
}

/// Remove a checkout that is only used once, with its lock. The caller holds the lock on
/// the repository.
pub fn remove(repo: &Repo, path: &Path) {
    if worktree::remove(&repo.git, path).is_err() {
        let _ = fs::remove_dir_all(path);
        let _ = worktree::prune(&repo.git);
    }
    forget_lock(repo, path);
}

/// The path is never used again, so neither is its lock.
fn forget_lock(repo: &Repo, path: &Path) {
    if let Some(name) = path.file_name() {
        let _ = fs::remove_file(repo.state.join("locks").join(name));
    }
}
