//! Merging one branch into another, also when they conflict.

use crate::commands::{Report, report, short};
use crate::conflicts::{Choice, settle};
use crate::error::{Error, Result};
use crate::git::Git;
use crate::remote::{combine, default_branch};
use crate::repo::{Repo, Workspace};
use crate::signoff::SignOff;
use serde_json::json;
use std::path::Path;

pub struct Args {
    pub from: String,
    pub into: Option<String>,
    pub message: Option<String>,
    pub signoff: SignOff,
    /// The tip of the branch that the conflicts were looked at with.
    pub at: Option<String>,
    pub choice: Choice,
    pub workspace: Option<Workspace>,
}

pub fn merge(repo: &Repo, cwd: &Path, args: Args) -> Result<Report> {
    let branch = match (args.into, &args.workspace) {
        (Some(name), _) => name,
        (None, Some(ws)) => ws.target.clone(),
        (None, None) => default_branch(repo, cwd, "say which with --into <branch>")?,
    };
    let theirs = Git::at(&repo.cwd_top).commit_id(&args.from)?;
    // The workspace first, then the repo: that is the order of locks.
    let mine = match &args.workspace {
        Some(ws) if !args.choice.is_empty() => {
            let lock = repo.lock(&ws.name)?;
            Some((ws, repo.autosave(ws)?.0.tree, lock))
        }
        _ => None,
    };
    let _lock = repo.lock_repo()?;
    let tip = repo.branch_tip(&branch).map_err(|_| {
        Error::new(
            "unknown_branch",
            format!("there is no branch '{branch}' with commits"),
        )
    })?;
    if repo.git.is_ancestor(&theirs, &tip)? {
        return report(
            json!({ "branch": branch, "commit": tip, "result": "up_to_date", "new_commits": 0 }),
            format!("{branch} already has everything in {}", args.from),
        );
    }
    if let Some(at) = &args.at
        && repo.git.commit_id(at)? != tip
    {
        // Files merged by hand would undo what was landed on them since.
        return Err(Error::new(
            "target_moved",
            format!(
                "nothing was changed: {branch} has moved on; run fit conflicts{} --with {} again",
                args.workspace
                    .as_ref()
                    .map_or("".into(), |ws| repo.flag(ws)),
                short(&theirs)
            ),
        )
        .with(json!({ "target_commit": tip })));
    }
    let message = match args.message {
        Some(message) => format!("{}\n", message.trim_end()),
        None if repo.branch_tip(&args.from).is_ok() => {
            format!("Merge branch '{}' into {branch}\n", args.from)
        }
        None => format!("Merge {} into {branch}\n", args.from),
    };
    let message = args.signoff.apply(&repo.git, &message)?;
    let done = combine(repo, &branch, &tip, &theirs, &message, |m| match &mine {
        Some((_, tree, _)) => settle(repo, m, tree, &args.choice, false),
        None if m.conflicts.is_empty() => Ok(Ok(m.tree.clone())),
        None => Ok(Err(m.conflicts.clone())),
    })?;
    let (how, commit, new) = match done {
        Ok(done) => done,
        Err(files) => {
            return Err(Error::new(
                "merge_conflict",
                format!(
                    "nothing was changed: {branch} and {} conflict in: {} (to settle it, in a \
                     workspace that lands on {branch}, such as a new one from fit spawn <name> \
                     --onto {branch}: fit conflicts --with {})",
                    args.from,
                    files.join(", "),
                    short(&theirs)
                ),
            )
            .with(json!({
                "files": files, "branch": branch, "target_commit": tip, "incoming_commit": theirs,
            })));
        }
    };
    report(
        json!({ "branch": branch, "commit": commit, "result": how, "new_commits": new }),
        format!(
            "{branch} is now at {}, with {} from {}\n  to bring them into a workspace: fit sync",
            short(&commit),
            crate::names::count(new, "new commit"),
            args.from
        ),
    )
}
