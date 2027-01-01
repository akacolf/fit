//! Branches, and exchanging them with other repositories.
//!
//! Nothing here can lose commits: `push` never forces, and `pull` only ever moves
//! a branch to a descendant. Work that exists on one side only is merged and not
//! rebased, because workspaces and `why` refer to landed commits by their id.
//!
//! The network is slow, so no lock that other commands need is held during it.

use crate::commands::{Report, in_parallel, report, short};
use crate::conflicts::Settled;
use crate::error::{Error, Result};
use crate::git::{By, Merge};
use crate::net;
use crate::repo::Repo;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

/// Held while talking to a remote: git updates its remote-tracking branches then,
/// and fails if two processes do so at once.
pub const REMOTE_LOCK: &str = "_remote";

/// The branch a command is about if none is named: the one this workspace lands
/// on, or the one that is checked out.
pub fn branch_or_default(repo: &Repo, cwd: &Path, name: Option<String>) -> Result<String> {
    match name {
        Some(name) => Ok(name),
        None => default_branch(repo, cwd, "name a branch"),
    }
}

/// The same, for commands that take the branch in another way than as an argument: `how`
/// says what to do if there is none.
pub fn default_branch(repo: &Repo, cwd: &Path, how: &str) -> Result<String> {
    repo.default_branch(cwd)?
        .ok_or_else(|| Error::new("no_branch", format!("HEAD is detached; {how}")))
}

pub fn check_branch_name(name: &str) -> Result<()> {
    let full = format!("refs/heads/{name}");
    if name.starts_with('-') || name == "HEAD" || !crate::rules::is_ref_name(&full) {
        return Err(Error::new(
            "invalid_name",
            format!("'{name}' is not a valid branch name"),
        ));
    }
    Ok(())
}

/// The remote to use: the one asked for, else the first of `keys` that is
/// configured, else the only one there is, else `origin`.
pub fn pick_remote(repo: &Repo, asked: Option<String>, keys: &[String]) -> Result<String> {
    let list = repo.git.remotes()?;
    let known: Vec<&str> = list.iter().map(String::as_str).collect();
    if known.is_empty() {
        return Err(Error::new(
            "no_remote",
            "this repository has no remote; add one with: fit remote add origin <url>",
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
            .set_config(&format!("branch.{branch}.merge"), Some(&theirs))?;
        repo.git.set_config(&key, Some(remote))?;
    }
    Ok(())
}

pub fn create_branch(repo: &Repo, cwd: &Path, name: &str, from: Option<String>) -> Result<Report> {
    let _lock = repo.lock_repo()?;
    let start = make_branch(repo, cwd, name, from)?;
    report(
        json!({ "branch": name, "commit": start, "created": true }),
        format!(
            "created {name} at {}\n  to work on it: fit spawn <workspace> --onto {name}",
            short(&start)
        ),
    )
}

/// Create a branch and return the commit it is at. The caller holds the repo lock.
pub fn make_branch(repo: &Repo, cwd: &Path, name: &str, from: Option<String>) -> Result<String> {
    check_branch_name(name)?;
    if let Ok(tip) = repo.branch_tip(name) {
        return Err(
            Error::new("branch_exists", format!("branch '{name}' already exists"))
                .with(json!({ "commit": tip })),
        );
    }
    let start = match &from {
        Some(rev) => repo.git.commit_id(rev)?,
        None => {
            let how = "say where the branch starts with --from <commit>";
            repo.branch_tip(&default_branch(repo, cwd, how)?)?
        }
    };
    repo.git.create_branch(name, &start)?;
    Ok(start)
}

pub struct Delete {
    /// Also if no other branch has its commits.
    pub force: bool,
    /// Also on the remote.
    pub push: bool,
    pub remote: Option<String>,
}

/// Delete a branch that nothing needs any more. Its commits must be on another
/// branch, here or as last seen on a remote.
pub fn delete_branch(repo: &Repo, name: &str, args: Delete) -> Result<Report> {
    check_branch_name(name)?;
    {
        let _lock = repo.lock_repo()?;
        check_unused(repo, name)?;
    }
    // The remote first: if that fails, the branch is still here to try again.
    let mut there = None;
    if args.push {
        let key = format!("branch.{name}.remote");
        let remote = pick_remote(repo, args.remote, &[key])?;
        let commit = delete_there(repo, &remote, name, args.force)?;
        there = Some((remote, commit));
    }

    let _lock = repo.lock_repo()?;
    let mut facts = json!({ "branch": name, "deleted": false, "commit": null });
    let mut text = String::new();
    match repo.branch_tip(name) {
        Ok(tip) => {
            check_unused(repo, name)?;
            // Deleting it on the remote has checked the same commits already.
            let checked = there.as_ref().is_some_and(|(_, id)| *id == tip);
            let own = format!("refs/heads/{name}");
            if !args.force && !checked && !held_elsewhere(repo, &tip, &[&own])? {
                return Err(not_merged(name, &tip, "here"));
            }
            repo.git.delete_branch(name)?;
            text = format!("deleted {name} (was {})", short(&tip));
            facts["deleted"] = true.into();
            facts["commit"] = tip.into();
        }
        Err(_) if there.is_some() => {}
        Err(_) => return Err(unknown_branch(name)),
    }
    if let Some((remote, commit)) = there {
        if !text.is_empty() {
            text.push('\n');
        }
        text += &format!("deleted {name} on {remote} (was {})", short(&commit));
        facts["remote"] = remote.into();
        facts["remote_commit"] = commit.into();
    }
    report(facts, text)
}

/// Delete the local branch of a merged pull request whose newest commit was `head`, and say
/// where it was. `None` if there is no such branch.
pub fn delete_merged(repo: &Repo, name: &str, head: &str) -> Result<Option<String>> {
    let _lock = repo.lock_repo()?;
    let Ok(tip) = repo.branch_tip(name) else {
        return Ok(None);
    };
    // After a squash no branch has these commits, but the pull request had them. If its
    // newest one is not here, there is no telling.
    if tip != head && !repo.git.is_ancestor(&tip, head).unwrap_or(false) {
        return Err(Error::new(
            "branch_not_merged",
            format!("'{name}' has commits that were not merged"),
        ));
    }
    check_unused(repo, name)?;
    repo.git.delete_branch(name)?;
    Ok(Some(tip))
}

fn unknown_branch(name: &str) -> Error {
    Error::new("unknown_branch", format!("there is no branch '{name}'"))
}

fn not_merged(name: &str, tip: &str, place: &str) -> Error {
    Error::new(
        "branch_not_merged",
        format!(
            "nothing was deleted {place}: no other branch has the commits of '{name}' \
             (to delete it anyway, add --force)"
        ),
    )
    .with(json!({ "commit": tip }))
}

/// Whether a branch other than those in `except` has this commit.
fn held_elsewhere(repo: &Repo, commit: &str, except: &[&str]) -> Result<bool> {
    for prefix in ["refs/heads/", "refs/remotes/"] {
        for (name, tip) in repo.git.refs(prefix)? {
            if !except.contains(&&*format!("{prefix}{name}"))
                && repo.git.is_ancestor(commit, &tip)?
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn check_unused(repo: &Repo, name: &str) -> Result<()> {
    let landing = landing_on(repo, name)?;
    let checkout = repo.checkout_of(name)?;
    if checkout.is_none() && landing.is_empty() {
        return Ok(());
    }
    let why = match &checkout {
        Some(dir) => format!("is checked out at {}", dir.display()),
        None => format!("is where these workspaces land: {}", landing.join(", ")),
    };
    Err(Error::new("branch_in_use", format!("'{name}' {why}"))
        .with(json!({ "checked_out_at": checkout, "workspaces": landing })))
}

fn landing_on(repo: &Repo, name: &str) -> Result<Vec<String>> {
    Ok(repo
        .workspaces()?
        .into_iter()
        .filter(|w| w.target == name)
        .map(|w| w.name)
        .collect())
}

/// Delete a branch on a remote, and return the commit it was at.
fn delete_there(repo: &Repo, remote: &str, name: &str, force: bool) -> Result<String> {
    let theirs = format!("refs/heads/{name}");
    let tip = fetch_one(repo, remote, &theirs, name)?;
    let own = [
        theirs.clone(),
        format!("refs/remotes/{remote}/{name}"),
        format!("refs/remotes/{remote}/HEAD"),
    ];
    let own: Vec<&str> = own.iter().map(String::as_str).collect();
    if !force && !held_elsewhere(repo, &tip, &own)? {
        return Err(not_merged(name, &tip, &format!("on {remote}")));
    }
    let _lock = repo.lock(REMOTE_LOCK)?;
    // Not if someone has pushed to it since we looked.
    let change = net::Change {
        new: None,
        name: &theirs,
        lease: Some(&tip),
    };
    net::push(&repo.git, remote, &change).map_err(|e| {
        let message = format!("'{name}' was not deleted on {remote}: {}", e.message);
        Error::new(e.code, message)
    })?;
    Ok(tip)
}

pub fn rename_branch(repo: &Repo, name: &str, new: &str) -> Result<Report> {
    check_branch_name(name)?;
    check_branch_name(new)?;
    let _lock = repo.lock_repo()?;
    let tip = repo.branch_tip(name).map_err(|_| unknown_branch(name))?;
    if repo.branch_tip(new).is_ok() {
        return Err(Error::new(
            "branch_exists",
            format!("branch '{new}' already exists"),
        ));
    }
    let landing = landing_on(repo, name)?;
    if !landing.is_empty() {
        return Err(Error::new(
            "branch_in_use",
            format!(
                "'{name}' is where these workspaces land: {}",
                landing.join(", ")
            ),
        )
        .with(json!({ "workspaces": landing })));
    }
    repo.git.rename_branch(name, new)?;
    report(
        json!({ "branch": new, "renamed_from": name, "commit": tip }),
        format!("renamed {name} to {new}; a copy on a remote keeps its old name"),
    )
}

/// How far a branch is from its upstream.
pub struct Distance {
    upstream: Option<String>,
    counts: Option<(u64, u64)>,
}

impl Distance {
    pub fn json(&self) -> Value {
        json!({
            "upstream": self.upstream,
            "ahead": self.counts.map(|c| c.0),
            "behind": self.counts.map(|c| c.1),
        })
    }

    pub fn text(&self, branch: &str) -> String {
        match (&self.upstream, self.counts) {
            (Some(upstream), Some((ahead, behind))) => {
                format!("{branch} is {ahead} ahead, {behind} behind {upstream}\n")
            }
            (Some(upstream), None) => format!("{upstream} is gone\n"),
            _ => String::new(),
        }
    }
}

pub fn distance(repo: &Repo, branch: &str) -> Result<Distance> {
    let Some(full) = repo.git.upstream(branch) else {
        return Ok(Distance {
            upstream: None,
            counts: None,
        });
    };
    let counts = match (repo.branch_tip(branch), repo.git.commit_id(&full)) {
        (Ok(ours), Ok(theirs)) => Some((
            repo.git.count_ahead(&theirs, &ours)?,
            repo.git.count_ahead(&ours, &theirs)?,
        )),
        _ => None,
    };
    Ok(Distance {
        upstream: Some(short_ref(&full).to_string()),
        counts,
    })
}

/// `origin/main` for `refs/remotes/origin/main`.
fn short_ref(full: &str) -> &str {
    full.strip_prefix("refs/remotes/")
        .or(full.strip_prefix("refs/heads/"))
        .unwrap_or(full)
}

pub fn list_branches(repo: &Repo) -> Result<Report> {
    let workspaces = repo.workspaces()?;
    let found = in_parallel(&repo.git.branches()?, |(name, commit)| {
        let upstream_ref = repo.git.upstream(name);
        let upstream = upstream_ref.as_deref().map(short_ref);
        let checkout = repo.checkout_of(name)?;
        let landing: Vec<&str> = workspaces
            .iter()
            .filter(|w| w.target == *name)
            .map(|w| w.name.as_str())
            .collect();

        let mut text = format!("{name}  {}", short(commit));
        let (mut ahead, mut behind) = (None, None);
        if let (Some(upstream), Some(full)) = (upstream, &upstream_ref) {
            match repo.git.commit_id(full) {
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
            "upstream": upstream,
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
    let all = repo.git.refs(&format!("refs/remotes/{remote}/"))?;
    Ok(all
        .into_iter()
        .filter(|(name, _)| name != "HEAD")
        .map(|(name, id)| (format!("{remote}/{name}"), id))
        .collect())
}

pub fn fetch(repo: &Repo, remote: Option<String>, prune: bool, unshallow: bool) -> Result<Report> {
    let remote = pick_remote(repo, remote, &[])?;
    let _lock = repo.lock(REMOTE_LOCK)?;
    let before = tracked(repo, &remote)?;
    let depth = if unshallow { net::ALL } else { 0 };
    net::fetch(&repo.git, &remote, &[], prune, depth)?;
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
    check_branch_name(&branch)?;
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
                format!(
                    "'{branch}' is checked out but has no commits yet; get it with fit clone, in a new directory"
                ),
            ));
        }
        repo.git.create_branch(&branch, &theirs)?;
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
    let message = format!("Merge branch '{theirs_name}' of {remote}\n");
    let (how, commit, new) = match combine(repo, &branch, &tip, &theirs, &message, |m| {
        Ok(if m.conflicts.is_empty() {
            Ok(m.tree.clone())
        } else {
            Err(m.conflicts.clone())
        })
    })? {
        Ok(done) => done,
        Err(files) => return Err(pull_conflict(repo, &branch, &remote, &theirs, files)?),
    };
    let text = format!(
        "{branch} is now at {}, with {} from {remote}{}\n  to bring them into a workspace: fit sync",
        short(&commit),
        crate::names::count(new, "new commit"),
        if how == "merged" { " merged in" } else { "" },
    );
    done(how, &commit, new, text)
}

/// Move a branch from `tip` on to a commit that also has `theirs`: that commit
/// itself, or else a merge. `settle` gives the files of the merge, or those that
/// are in conflict. The caller holds the repo lock.
///
/// Returns how it was done, the new tip and the number of new commits.
pub fn combine(
    repo: &Repo,
    branch: &str,
    tip: &str,
    theirs: &str,
    message: &str,
    settle: impl FnOnce(&Merge) -> Result<Settled<String>>,
) -> Result<Settled<(&'static str, String, u64)>> {
    let new = repo.git.count_ahead(tip, theirs)?;
    let (how, commit) = if repo.git.is_ancestor(tip, theirs)? {
        ("fast_forward", theirs.to_string())
    } else {
        let tree = match settle(&repo.git.merge(tip, theirs)?)? {
            Ok(tree) => tree,
            Err(files) => return Ok(Err(files)),
        };
        let commit = repo
            .git
            .commit_tree(&tree, &[tip, theirs], message, By::User)?;
        ("merged", commit)
    };
    repo.advance_branch(branch, tip, &commit)?;
    Ok(Ok((how, commit, new)))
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
    let message = format!(
        "nothing was changed: {branch} and {remote} conflict in: {} (to settle it, in a workspace \
         that lands on {branch}, such as a new one from fit spawn <name> --onto {branch}: \
         fit conflicts --with {})",
        files.join(", "),
        short(theirs)
    );
    Ok(Error::new("pull_conflict", message).with(json!({
        "files": files, "branch": branch, "remote_commit": theirs, "checked_out_at": place,
    })))
}

/// Fetch one branch and return its commit.
pub fn fetch_one(repo: &Repo, remote: &str, theirs: &str, name: &str) -> Result<String> {
    // Which remote-tracking branch git updates, if any, depends on configuration,
    // and FETCH_HEAD is shared with everyone. So fetch into a ref of our own.
    let temporary = format!("refs/fit/fetch/{}", std::process::id());
    let _lock = repo.lock(REMOTE_LOCK)?;
    net::fetch(
        &repo.git,
        remote,
        &[&format!("+{theirs}:{temporary}")],
        false,
        0,
    )?;
    let id = repo
        .git
        .commit_id(&temporary)
        .map_err(|_| Error::new("unknown_branch", format!("{remote} has no branch '{name}'")))?;
    repo.git.delete_ref(&temporary, None)?;
    Ok(id)
}

/// The settings that say where a branch is pushed to.
pub fn push_keys(branch: &str) -> [String; 3] {
    [
        format!("branch.{branch}.pushRemote"),
        "remote.pushDefault".into(),
        format!("branch.{branch}.remote"),
    ]
}

pub fn push(
    repo: &Repo,
    cwd: &Path,
    branch: Option<String>,
    to: Option<String>,
    remote: Option<String>,
    replacing: Option<String>,
) -> Result<Report> {
    let branch = branch_or_default(repo, cwd, branch)?;
    let replacing = replacing.map(|rev| repo.git.commit_id(&rev)).transpose()?;
    let tip = repo
        .branch_tip(&branch)
        .map_err(|_| unknown_branch(&branch))?;
    let remote = pick_remote(repo, remote, &push_keys(&branch))?;

    // To the same name unless told otherwise. The upstream can be another branch,
    // such as the main one that this branch started from. And push the commit, not
    // the branch, which may move meanwhile: then we know what was sent.
    let to = to.unwrap_or_else(|| branch.clone());
    check_branch_name(&to)?;
    let renamed = to != branch;
    let theirs = format!("refs/heads/{to}");
    let lock = repo.lock(REMOTE_LOCK)?;
    let change = net::Change {
        new: Some(&tip),
        name: &theirs,
        lease: replacing.as_deref(),
    };
    let pushed = net::push(&repo.git, &remote, &change).map_err(|e| {
        let details = json!({
            "branch": branch, "to": to, "remote": remote, "output": e.message,
        });
        // `pull` gets the branch's upstream, which is not where this was going.
        let advice = if renamed {
            format!("choose another name, or push {to} itself")
        } else {
            format!("run fit pull {branch}")
        };
        let message = match e.code {
            "behind_remote" => format!(
                "nothing was pushed: {to} on {remote} has commits that {branch} lacks; {advice}"
            ),
            _ => format!("nothing was pushed: {}", e.message),
        };
        Error::new(e.code, message).with(details)
    })?;
    if !renamed {
        set_upstream(repo, &branch, &remote)?;
    }
    drop(lock);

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
            "replaced": replacing.filter(|_| pushed),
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
