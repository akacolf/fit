//! Bringing changes from history into a workspace, or taking them out again.
//!
//! These only change files, as an edit would, and `undo` goes back. `land` turns
//! the result into a commit.

use crate::commands::{Report, report, short};
use crate::conflicts::{Choice, INCOMING, WORKSPACE, settle, versions};
use crate::error::{Error, Result};
use crate::git::{By, Git};
use crate::history;
use crate::limit;
use crate::names;
use crate::repo::{Kind, Meta, Repo, Workspace};
use crate::sys::OsStrExt;
use serde_json::json;
use std::path::Component;

#[derive(Clone, Copy, PartialEq)]
pub enum Way {
    /// Make the changes of a commit again.
    Pick,
    /// Take the changes of a commit back.
    Revert,
}

pub fn transfer(
    repo: &Repo,
    ws: &Workspace,
    way: Way,
    commits: &[String],
    choice: &Choice,
) -> Result<Report> {
    if commits.len() > 1 && !choice.is_empty() {
        return Err(Error::new(
            "bad_arguments",
            "--resolved and --delete are about a single commit; give them one by one",
        ));
    }
    let (verb, code) = match way {
        Way::Pick => ("pick", "pick_conflict"),
        Way::Revert => ("revert", "revert_conflict"),
    };
    let _lock = repo.lock(&ws.name)?;
    let (head, _) = repo.autosave(ws)?;
    let here = Git::at(&ws.path);
    let mut tree = head.tree.clone();
    let mut ids = Vec::new();
    let mut messages = Vec::new();
    for rev in commits {
        let id = here.commit_id(rev)?;
        let (before, after) = (repo.git.tree_before(&id)?, repo.git.tree_of(&id)?);
        let (from, to) = match way {
            Way::Pick => (before, after),
            Way::Revert => (after, before),
        };
        let root = repo
            .git
            .commit_tree(&from, &[], "fit: temporary\n", By::Fit)?;
        let ours = repo.as_change(&tree, &root)?;
        let theirs = repo.as_change(&to, &root)?;
        let merge = repo.git.merge(&ours, &theirs)?;
        tree = match settle(repo, &merge, &tree, choice, true)? {
            Ok(tree) => tree,
            Err(open) => {
                let (mut files, _) =
                    versions(repo, None, (&ours, WORKSPACE), (&theirs, INCOMING), &open)?;
                let omitted = limit::versions(&mut files, [WORKSPACE, INCOMING]);
                let mut details = json!({ "commit": id, "files": open, "versions": files });
                limit::note(
                    &mut details,
                    omitted,
                    "the files in `omitted` are too long to show here: the workspace has your \
                     version, fit show <commit>:<path> gives the one after the commit, and \
                     fit show <commit>^:<path> the one before it",
                );
                return Err(Error::new(
                    code,
                    format!(
                        "nothing was changed: {} conflicts in: {} (write the merged versions into \
                         the workspace, then: fit {verb}{} {} --resolved {})",
                        short(&id),
                        open.join(", "),
                        repo.flag(ws),
                        short(&id),
                        open.join(" "),
                    ),
                )
                .with(details));
            }
        };
        let message = repo.git.message(&id)?;
        messages.push(match way {
            Way::Pick => message,
            Way::Revert => format!(
                "Revert \"{}\"\n\nThis reverts commit {id}.",
                message.lines().next().unwrap_or_default()
            ),
        });
        ids.push(id);
    }

    let files = repo.git.changed_files(&head.tree, &tree)?;
    if files.is_empty() {
        return report(
            json!({ "changed": false, "commits": ids, "files": files, "head": head.id }),
            "nothing to change: the workspace already is like that",
        );
    }
    let mut meta = Meta::new(ws, Kind::Manual, &head.meta.base);
    let shown: Vec<&str> = ids.iter().map(|id| short(id)).collect();
    meta.message = Some(format!("{verb} {}", shown.join(" ")));
    let new = repo.replace_files(ws, &head, &tree, meta)?;
    report(
        json!({
            "changed": true,
            "commits": ids,
            "files": files,
            "head": new.id,
            "previous": head.id,
            "message": messages.join("\n\n"),
        }),
        format!(
            "{} {}, not landed yet; changed: {}",
            if way == Way::Pick {
                "picked"
            } else {
                "reverted"
            },
            shown.join(" "),
            files.join(", ")
        ),
    )
}

/// A path as git has it, from the top of the workspace. Empty for all of it.
pub fn from_top(ws: &Workspace, given: &str) -> Result<String> {
    let path = names::path(given);
    let inside = path.strip_prefix(&ws.path).unwrap_or(&path);
    let mut parts = Vec::new();
    for part in inside.components() {
        match part {
            Component::Normal(name) => parts.push(name.as_bytes()),
            Component::CurDir => {}
            _ => {
                return Err(Error::new(
                    "unknown_file",
                    format!("nothing was changed: {given} is not in the workspace"),
                ));
            }
        }
    }
    Ok(names::shown(&parts.join(&b'/')))
}

/// Give files or directories the contents they have elsewhere in history.
pub fn restore(
    repo: &Repo,
    ws: &Workspace,
    paths: &[String],
    from: Option<&str>,
) -> Result<Report> {
    let _lock = repo.lock(&ws.name)?;
    let (head, _) = repo.autosave(ws)?;
    let source = match from {
        Some(rev) => Git::at(&ws.path).commit_id(rev)?,
        None => head.meta.base.clone(),
    };
    let mut updates = Vec::new();
    for path in paths {
        let path = &from_top(ws, path)?;
        let old = repo.git.files_under(&head.tree, path)?;
        let new = repo.git.files_under(&source, path)?;
        if old.is_empty() && new.is_empty() {
            let last = repo.git.with(|r| history::last_with(r, &source, path));
            let last = last.ok().flatten();
            let how = match &last {
                Some(commit) => {
                    let commit = short(commit);
                    format!("; the last commit with it: fit restore {path} --from {commit}")
                }
                None => " (give paths from the top of the workspace)".into(),
            };
            let why = format!(
                "nothing was changed: {path} is neither in the workspace nor in {}{how}",
                short(&source)
            );
            return Err(Error::new("unknown_file", why).with(json!({ "last_commit": last })));
        }
        let none = "0".repeat(source.len());
        for (_, _, file) in &old {
            updates.extend(format!("0 {none}\t{file}\0").bytes());
        }
        for (mode, id, file) in &new {
            updates.extend(format!("{mode} {id}\t{file}\0").bytes());
        }
    }
    let tree = repo.git.edit_tree(&head.tree, &updates)?;
    let files = repo.git.changed_files(&head.tree, &tree)?;
    let facts = json!({ "from": source, "files": files, "previous": head.id });
    if files.is_empty() {
        return report(facts, format!("already as in {}", short(&source)));
    }
    let mut meta = Meta::new(ws, Kind::Manual, &head.meta.base);
    meta.message = Some(format!("restore from {}", short(&source)));
    repo.replace_files(ws, &head, &tree, meta)?;
    report(
        facts,
        format!("restored from {}: {}", short(&source), files.join(", ")),
    )
}
