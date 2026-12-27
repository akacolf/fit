//! Branches, and exchanging them with other repositories.
//!
//! Nothing here can lose commits: `push` never forces, and `pull` only ever moves
//! a branch to a descendant. Work that exists on one side only is merged and not
//! rebased, because workspaces and `why` refer to landed commits by their id.
//!
//! The network is slow, so no lock that other commands need is held during it.

use crate::commands::{Report, in_parallel, report, short};
use crate::error::{Error, Result};
use crate::git::By;
use crate::repo::Repo;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

/// Held while talking to a remote: git updates its remote-tracking branches then,
/// and fails if two processes do so at once.
const REMOTE_LOCK: &str = "_remote";

/// The branch a command is about if none is named: the one this workspace lands
/// on, or the one that is checked out.
pub fn branch_or_default(repo: &Repo, cwd: &Path, name: Option<String>) -> Result<String> {
    match name {
        Some(name) => Ok(name),
        None => repo
            .default_branch(cwd)?
            .ok_or_else(|| Error::new("no_branch", "HEAD is detached; name a branch")),
    }
}

fn check_branch_name(repo: &Repo, name: &str) -> Result<()> {
    let full = format!("refs/heads/{name}");
    if name.starts_with('-')
        || name == "HEAD"
        || !repo.git.succeeds(&["check-ref-format", &full])?
    {
        return Err(Error::new(
            "invalid_name",
            format!("'{name}' is not a valid branch name"),
        ));
    }
    Ok(())
}

/// The remote to use: the one asked for, else the first of `keys` that is
/// configured, else the only one there is, else `origin`.
fn pick_remote(repo: &Repo, asked: Option<String>, keys: &[String]) -> Result<String> {
    let list = repo.git.run(&["remote"])?;
    let known: Vec<&str> = list.lines().collect();
    if known.is_empty() {
        return Err(Error::new(
            "no_remote",
            "this repository has no remote; add one with: git remote add origin <url>",
        ));
    }
    if let Some(name) = asked {
        if known.contains(&name.as_str()) {
            return Ok(name);
        }
        return Err(
            Error::new("unknown_remote", format!("no remote named '{name}'"))
                .with(json!({ "remotes": known })),
        );
    }
    for key in keys {
        // Git also allows a URL here, or `.` for this repository.
        if let Some(name) = repo
            .git
            .config(key)?
            .filter(|n| known.contains(&n.as_str()))
        {
            return Ok(name);
        }
    }
    match known[..] {
        [only] => Ok(only.into()),
        _ if known.contains(&"origin") => Ok("origin".into()),
        _ => Err(
            Error::new("unknown_remote", "several remotes; choose with --remote")
                .with(json!({ "remotes": known })),
        ),
    }
}

/// Remember where a branch came from or went to, unless git already knows.
fn set_upstream(repo: &Repo, branch: &str, remote: &str) -> Result<()> {
    let key = format!("branch.{branch}.remote");
    if repo.git.config(&key)?.is_none() {
        let theirs = format!("refs/heads/{branch}");
        repo.git
            .run(&["config", &format!("branch.{branch}.merge"), &theirs])?;
        repo.git.run(&["config", &key, remote])?;
    }
    Ok(())
}

pub fn create_branch(repo: &Repo, cwd: &Path, name: &str, from: Option<String>) -> Result<Report> {
    check_branch_name(repo, name)?;
    let _lock = repo.lock_repo()?;
    if let Ok(tip) = repo.branch_tip(name) {
        return Err(
            Error::new("branch_exists", format!("branch '{name}' already exists"))
                .with(json!({ "commit": tip })),
        );
    }
    let start = match &from {
        Some(rev) => repo.git.commit_id(rev)?,
        None => repo.branch_tip(&branch_or_default(repo, cwd, None)?)?,
    };
    repo.git
        .run(&["branch", "--no-track", "--", name, &start])?;
    report(
        json!({ "branch": name, "commit": start, "created": true }),
        format!(
            "created {name} at {}\n  to work on it: fit spawn <workspace> --onto {name}",
            short(&start)
        ),
    )
}

/// Delete a local branch that nothing needs any more. Its commits must be on
/// another branch, here or as last seen on a remote.
pub fn delete_branch(repo: &Repo, name: &str) -> Result<Report> {
    check_branch_name(repo, name)?;
    let _lock = repo.lock_repo()?;
    let tip = repo
        .branch_tip(name)
        .map_err(|_| Error::new("unknown_branch", format!("there is no branch '{name}'")))?;
    let landing: Vec<String> = repo
        .workspaces()?
        .into_iter()
        .filter(|w| w.target == name)
        .map(|w| w.name)
        .collect();
    let checkout = repo.checkout_of(name)?;
    if checkout.is_some() || !landing.is_empty() {
        let why = match &checkout {
            Some(dir) => format!("is checked out at {}", dir.display()),
            None => format!("is where these workspaces land: {}", landing.join(", ")),
        };
        return Err(Error::new("branch_in_use", format!("'{name}' {why}"))
            .with(json!({ "checked_out_at": checkout, "workspaces": landing })));
    }
    let own = format!("refs/heads/{name}");
    let holders = repo.git.run(&[
        "for-each-ref",
        "--format=%(refname)",
        &format!("--contains={tip}"),
        "refs/heads/",
        "refs/remotes/",
    ])?;
    if !holders.lines().any(|holder| holder != own) {
        return Err(Error::new(
            "branch_not_merged",
            format!(
                "nothing was deleted: no other branch has the commits of '{name}' \
                 (to delete it anyway: git branch -D {name})"
            ),
        )
        .with(json!({ "commit": tip })));
    }
    repo.git.run(&["branch", "-D", "--quiet", "--", name])?;
    report(
        json!({ "branch": name, "commit": tip, "deleted": true }),
        format!("deleted {name} (was {})", short(&tip)),
    )
}

pub fn list_branches(repo: &Repo) -> Result<Report> {
    let out = repo.git.run(&[
        "for-each-ref",
        "--format=%(refname:strip=2)%09%(objectname)%09%(upstream:short)%09%(upstream)",
        "refs/heads/",
    ])?;
    let workspaces = repo.workspaces()?;
    let lines: Vec<&str> = out.lines().collect();
    let found = in_parallel(&lines, |line| {
        let mut fields = line.split('\t');
        let mut next = || fields.next().unwrap_or_default();
        let (name, commit, upstream, upstream_ref) = (next(), next(), next(), next());
        let checkout = repo.checkout_of(name)?;
        let landing: Vec<&str> = workspaces
            .iter()
            .filter(|w| w.target == name)
            .map(|w| w.name.as_str())
            .collect();

        let mut text = format!("{name}  {}", short(commit));
        let (mut ahead, mut behind) = (None, None);
        if !upstream.is_empty() {
            match repo.git.commit_id(upstream_ref) {
                Ok(theirs) => {
                    let (a, b) = (
                        repo.git.count_ahead(&theirs, commit)?,
                        repo.git.count_ahead(commit, &theirs)?,
                    );
                    text += &format!("  {a} ahead, {b} behind {upstream}");
                    (ahead, behind) = (Some(a), Some(b));
                }
                Err(_) => text += &format!("  ({upstream} is gone)"),
            }
        }
        if !landing.is_empty() {
            text += &format!("  workspaces: {}", landing.join(", "));
        }
        text.push('\n');
        let row = json!({
            "name": name,
            "commit": commit,
            "upstream": Some(upstream).filter(|u| !u.is_empty()),
            "ahead": ahead,
            "behind": behind,
            "checked_out_at": checkout,
            "workspaces": landing,
        });
        Ok((row, text))
    })?;
    let (rows, texts): (Vec<Value>, Vec<String>) = found.into_iter().unzip();
    report(json!({ "branches": rows }), texts.concat())
}

fn tracked(repo: &Repo, remote: &str) -> Result<BTreeMap<String, String>> {
    let found = repo.git.fast(|r| {
        let mut all = BTreeMap::new();
        for reference in r.references_glob(&format!("refs/remotes/{remote}/*"))? {
            let reference = reference?;
            let id = reference.resolve()?.target();
            let name = reference.name()?.strip_prefix("refs/remotes/");
            let (Some(id), Some(name)) = (id, name) else {
                return Err(git2::Error::from_str("not an ordinary ref"));
            };
            all.insert(name.to_string(), id.to_string());
        }
        all.remove(&format!("{remote}/HEAD"));
        Ok(all)
    });
    if let Some(all) = found {
        return Ok(all);
    }
    let out = repo.git.run(&[
        "for-each-ref",
        "--format=%(refname:strip=2)%09%(objectname)",
        &format!("refs/remotes/{remote}/"),
    ])?;
    Ok(out
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter(|(name, _)| *name != format!("{remote}/HEAD"))
        .map(|(name, id)| (name.to_string(), id.to_string()))
        .collect())
}

pub fn fetch(repo: &Repo, remote: Option<String>, prune: bool) -> Result<Report> {
    let remote = pick_remote(repo, remote, &[])?;
    let _lock = repo.lock(REMOTE_LOCK)?;
    let before = tracked(repo, &remote)?;
    let mut args = vec!["fetch", "--quiet", "--no-write-fetch-head"];
    if prune {
        args.push("--prune");
    }
    args.extend(["--", &remote]);
    repo.git.remote(&args)?;
    let after = tracked(repo, &remote)?;

    let mut text = String::new();
    let mut updated = Vec::new();
    for (name, id) in &after {
        let old = before.get(name);
        if old != Some(id) {
            text += &format!(
                "{name}  {} -> {}\n",
                old.map_or("new", |o| short(o)),
                short(id)
            );
            updated.push(json!({ "branch": name, "from": old, "to": id }));
        }
    }
    // Also without `prune`, because git can be configured to always do it.
    let mut removed = Vec::new();
    for (name, id) in before.iter().filter(|(name, _)| !after.contains_key(*name)) {
        text += &format!("{name}  deleted there (was {})\n", short(id));
        removed.push(json!({ "branch": name, "commit": id }));
    }
    if text.is_empty() {
        text = format!("nothing new on {remote}");
    }
    report(
        json!({ "remote": remote, "updated": updated, "removed": removed }),
        text,
    )
}

pub fn pull(
    repo: &Repo,
    cwd: &Path,
    branch: Option<String>,
    remote: Option<String>,
) -> Result<Report> {
    let branch = branch_or_default(repo, cwd, branch)?;
    check_branch_name(repo, &branch)?;
    let upstream_key = format!("branch.{branch}.remote");
    let remote = pick_remote(repo, remote, std::slice::from_ref(&upstream_key))?;
    let mut upstream = None;
    if repo.git.config(&upstream_key)?.as_ref() == Some(&remote) {
        upstream = repo.git.config(&format!("branch.{branch}.merge"))?;
    }

    // The same name first, because that is where `push` sends it. The upstream can
    // be another branch, such as the main one that this branch started from.
    let mut theirs_name = branch.clone();
    let same_name = format!("refs/heads/{branch}");
    let theirs = match (fetch_one(repo, &remote, &same_name, &branch), upstream) {
        (Err(e), Some(other)) if e.code == "unknown_branch" && other != same_name => {
            theirs_name = other.trim_start_matches("refs/heads/").to_string();
            fetch_one(repo, &remote, &other, &theirs_name)?
        }
        (found, _) => found?,
    };
    let _lock = repo.lock_repo()?;
    let done = |how: &str, commit: &str, new: u64, text: String| {
        report(
            json!({
                "branch": branch,
                "remote": remote,
                "commit": commit,
                "result": how,
                "new_commits": new,
            }),
            text,
        )
    };

    let Ok(tip) = repo.branch_tip(&branch) else {
        if repo.checkout_of(&branch)?.is_some() {
            return Err(Error::new(
                "unknown_branch",
                format!("'{branch}' is checked out but has no commits yet; use git pull"),
            ));
        }
        repo.git
            .run(&["branch", "--no-track", "--", &branch, &theirs])?;
        set_upstream(repo, &branch, &remote)?;
        let text = format!(
            "created {branch} from {remote} at {}\n  to work on it: fit spawn <workspace> --onto {branch}",
            short(&theirs)
        );
        return done("created", &theirs, 0, text);
    };
    if repo.git.is_ancestor(&theirs, &tip)? {
        let text = format!("{branch} already has everything on {remote}");
        return done("up_to_date", &tip, 0, text);
    }
    let new = repo.git.count_ahead(&tip, &theirs)?;
    let (how, commit) = if repo.git.is_ancestor(&tip, &theirs)? {
        ("fast_forward", theirs)
    } else {
        let merge = repo.git.merge(&tip, &theirs)?;
        if !merge.conflicts.is_empty() {
            return Err(pull_conflict(
                repo,
                &branch,
                &remote,
                &theirs,
                merge.conflicts,
            )?);
        }
        let message = format!("Merge branch '{theirs_name}' of {remote}\n");
        let commit = repo
            .git
            .commit_tree(&merge.tree, &[&tip, &theirs], &message, By::User)?;
        ("merged", commit)
    };
    repo.advance_branch(&branch, &tip, &commit)?;
    let text = format!(
        "{branch} is now at {}, with {new} new commits from {remote}{}\n  to bring them into a workspace: fit sync",
        short(&commit),
        if how == "merged" { " merged in" } else { "" },
    );
    done(how, &commit, new, text)
}

/// Not the usual `conflict`: that one is between a workspace and its target, and
/// `fit conflicts` and `fit resolve` know how to settle it.
fn pull_conflict(
    repo: &Repo,
    branch: &str,
    remote: &str,
    theirs: &str,
    files: Vec<String>,
) -> Result<Error> {
    let place = repo.checkout_of(branch)?;
    let how = match &place {
        Some(dir) => format!("run `git merge {}` in {}", short(theirs), dir.display()),
        None => format!("check out {branch} and run `git merge {}`", short(theirs)),
    };
    let message = format!(
        "nothing was changed: {branch} and {remote} conflict in: {} (to settle it, {how})",
        files.join(", ")
    );
    Ok(Error::new("pull_conflict", message).with(json!({
        "files": files, "branch": branch, "remote_commit": theirs, "checked_out_at": place,
    })))
}

/// Fetch one branch and return its commit.
fn fetch_one(repo: &Repo, remote: &str, theirs: &str, name: &str) -> Result<String> {
    // Which remote-tracking branch git updates, if any, depends on configuration,
    // and FETCH_HEAD is shared with everyone. So fetch into a ref of our own.
    let temporary = format!("refs/fit/fetch/{}", std::process::id());
    let _lock = repo.lock(REMOTE_LOCK)?;
    repo.git
        .remote(&[
            "fetch",
            "--quiet",
            "--no-write-fetch-head",
            "--",
            remote,
            &format!("+{theirs}:{temporary}"),
        ])
        .map_err(|e| {
            if e.message.contains("couldn't find remote ref") {
                Error::new("unknown_branch", format!("{remote} has no branch '{name}'"))
            } else {
                e
            }
        })?;
    let id = repo.git.commit_id(&temporary);
    let deleted = repo.git.fast(|r| r.find_reference(&temporary)?.delete());
    if deleted.is_none() {
        repo.git.run(&["update-ref", "-d", &temporary])?;
    }
    id
}

pub fn push(
    repo: &Repo,
    cwd: &Path,
    branch: Option<String>,
    to: Option<String>,
    remote: Option<String>,
) -> Result<Report> {
    let branch = branch_or_default(repo, cwd, branch)?;
    let tip = repo
        .branch_tip(&branch)
        .map_err(|_| Error::new("unknown_branch", format!("there is no branch '{branch}'")))?;
    let keys = [
        format!("branch.{branch}.pushRemote"),
        "remote.pushDefault".into(),
        format!("branch.{branch}.remote"),
    ];
    let remote = pick_remote(repo, remote, &keys)?;

    // To the same name unless told otherwise. The upstream can be another branch,
    // such as the main one that this branch started from. And push the commit, not
    // the branch, which may move meanwhile: then we know what was sent.
    let to = to.unwrap_or_else(|| branch.clone());
    check_branch_name(repo, &to)?;
    let renamed = to != branch;
    let theirs = format!("refs/heads/{to}");
    let lock = repo.lock(REMOTE_LOCK)?;
    let args = [
        "push",
        "--porcelain",
        "--",
        &remote,
        &format!("{tip}:{theirs}"),
    ];
    let out = repo.git.remote_output(&args)?;
    // "<flag>\t<from>:<to>\t<summary>", possibly among the output of hooks.
    let stdout = String::from_utf8_lossy(&out.stdout);
    let sent = format!("{tip}:{theirs}");
    let status = stdout.lines().find_map(|line| {
        let mut fields = line.splitn(3, '\t');
        let flag = fields.next()?;
        (fields.next()? == sent).then(|| (flag, fields.next().unwrap_or_default()))
    });
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim_end().to_string();
        let details = json!({ "branch": branch, "to": to, "remote": remote, "output": stderr });
        // `pull` gets the branch's upstream, which is not where this was going.
        let advice = if renamed {
            format!("choose another name, or push {to} itself")
        } else {
            format!("run fit pull {branch}")
        };
        return Err(match status {
            Some(("!", why)) if why.contains("(fetch first)") || why.contains("(non-fast-forward)") => {
                Error::new(
                    "behind_remote",
                    format!(
                        "nothing was pushed: {to} on {remote} has commits that {branch} lacks; {advice}"
                    ),
                )
            }
            Some(("!", why)) => Error::new(
                "push_rejected",
                format!("nothing was pushed: {why}\n{stderr}"),
            ),
            _ => Error::new("remote_failed", format!("nothing was pushed: {stderr}")),
        }
        .with(details));
    }
    if !renamed {
        set_upstream(repo, &branch, &remote)?;
    }
    drop(lock);

    let pushed = status.is_none_or(|(flag, _)| flag != "=");
    let mut text = if renamed {
        let done = if pushed { "pushed" } else { "already there:" };
        format!("{done} {branch} as {to} on {remote} at {}", short(&tip))
    } else if pushed {
        format!("pushed {branch} to {remote} at {}", short(&tip))
    } else {
        format!("{remote} already has {branch} at {}", short(&tip))
    };
    // Easy to forget, and otherwise nothing would tell.
    let unlanded = unlanded_files(repo, &branch).unwrap_or_default();
    if !unlanded.is_empty() {
        text += &format!(
            "\nnot included, because this workspace has not landed them: {}",
            unlanded.join(", ")
        );
    }
    report(
        json!({
            "pushed": pushed,
            "branch": branch,
            "to": to,
            "remote": remote,
            "commit": tip,
            "unlanded_files": unlanded,
        }),
        text,
    )
}

/// What the workspace we are in, if it lands on `branch`, has yet to land.
fn unlanded_files(repo: &Repo, branch: &str) -> Result<Vec<String>> {
    let Some(ws) = repo.current()?.filter(|ws| ws.target == branch) else {
        return Ok(Vec::new());
    };
    let _lock = repo.lock(&ws.name)?;
    let base = repo.head(&ws)?.meta.base;
    let tree = repo.snapshot(&ws)?;
    repo.git.changed_files(&base, &tree)
}
