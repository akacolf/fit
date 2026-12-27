//! Finding the commit that broke something.

use crate::commands::{Report, check_warm, clone_path, report, short};
use crate::error::{Error, Result};
use crate::git::{Git, text};
use crate::queue::{remove, renew_all};
use crate::repo::{Lock, Repo};
use crate::verify::{Outcome, run_logged};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

const PREFIX: &str = "_bisect-";

/// A checkout of its own, so that no one's files change meanwhile. It is locked
/// while in use, to tell it from one left by a killed fit.
struct Site<'a> {
    repo: &'a Repo,
    path: PathBuf,
    _in_use: Lock,
}

impl<'a> Site<'a> {
    fn create(repo: &'a Repo, commit: &str) -> Result<Self> {
        let home = repo.workspace_home();
        fs::create_dir_all(&home)?;
        let _lock = repo.lock_repo()?;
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
            _in_use: repo.lock(&name)?,
        };
        let shown = site.path.to_string_lossy();
        if repo.git.add_worktree(&shown, commit, &repo.root)? {
            // Only now: from here on, git gives a new time to the files that differ
            // between commits, and what was built from the others can be used again.
            renew_all(&site.path)?;
        }
        Ok(site)
    }

    /// Run the command on exactly the files of `commit`, plus ignored ones such as
    /// build output, which would take long to make again.
    fn test(&self, commit: &str, command: &str, limit: Duration) -> Result<Outcome> {
        let git = Git::at(&self.path);
        // By force: the command may have changed files, such as a lock file.
        git.run(&["checkout", "--quiet", "--force", "--detach", commit])?;
        git.run(&["clean", "-ffdq"])?;
        let outcome = run_logged(&self.path, command, limit, &self.repo.state.join("logs"))?;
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
        let _lock = self.repo.lock_repo();
        remove(self.repo, &self.path);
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
    let site = Site::create(repo, &bad)?;
    for dir in &args.warm {
        clone_path(&repo.root.join(dir), &site.path.join(dir))?;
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

    // Git chooses what to try next, and leaves the files to us.
    let git = Git::at(&site.path);
    let mut out = git.output(&["bisect", "start", "--no-checkout", &bad, &good])?;
    let mut steps = Vec::new();
    let mut tested = vec![good, bad];
    // What git says at the end differs between versions, so go by what it does: once
    // it knows, it leaves BISECT_HEAD at a commit that was tested. This also ends for
    // certain, as no commit is tested twice.
    loop {
        if !out.status.success() {
            return Err(Error::new(
                "bisect_failed",
                format!(
                    "the command could not tell for the commits that are left\n{}{}",
                    text(&out.stdout),
                    text(&out.stderr)
                ),
            )
            .with(json!({ "steps": steps })));
        }
        let commit = git.commit_id("BISECT_HEAD")?;
        if tested.contains(&commit) {
            break;
        }
        let outcome = site.test(&commit, command, args.limit)?;
        let word = match verdict(&outcome) {
            Ok(Some(true)) => "good",
            Ok(Some(false)) => "bad",
            Ok(None) => "skip",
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
        out = git.output(&["bisect", word, &commit])?;
        tested.push(commit);
    }
    let first = git.commit_id("refs/bisect/bad")?;
    let message = git.run(&["log", "-1", "--format=%B", &first])?;
    let author = git.run(&["log", "-1", "--format=%an <%ae>", &first])?;
    report(
        json!({ "first_bad": first, "message": message, "author": author, "steps": steps }),
        format!(
            "{} is the first bad commit: {}\n  by {author}\n  to see it: fit show {}; to take it back in a workspace: fit revert {}",
            short(&first),
            message.lines().next().unwrap_or_default(),
            short(&first),
            short(&first)
        ),
    )
}
