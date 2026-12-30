//! Showing and settling conflicts with the target branch.
//!
//! Both sides of `resolve` are pinned: it names the target commit whose
//! versions the agent looked at. Work landed after that is not covered by the
//! resolution, and is merged by the next `sync` or `land` like any other.

use crate::commands::{Report, conflict, move_to, report, see_conflicts, short};
use crate::error::{Error, Result};
use crate::git::{Git, Merge, Stage};
use crate::limit;
use crate::names::Name;
use crate::repo::{Repo, Workspace};
use crate::rewritten::Start;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// What comes of a merge, or the files that are still in conflict.
pub type Settled<T> = std::result::Result<T, Vec<String>>;

// The sides of a conflict, as named in the text and the JSON that fit hands out.
pub const TARGET: &str = "target";
pub const WORKSPACE: &str = "workspace";
/// Whatever is merged, picked or reverted.
pub const INCOMING: &str = "incoming";

/// Whether a line is a conflict marker that fit wrote.
fn is_marker(line: &str) -> bool {
    let side = |rest: &str| [TARGET, WORKSPACE, INCOMING].contains(&rest.trim_end());
    line.strip_prefix("<<<<<<< ").is_some_and(side)
        || line.strip_prefix(">>>>>>> ").is_some_and(side)
}

/// The mode of a submodule, whose id is not that of a file.
const SUBMODULE: &str = "160000";
const DIRECTORY: &str = "040000";

fn file_and_directory(repo: &Repo, merged: &str, workspace: &str, path: &str) -> Result<bool> {
    for tree in [merged, workspace] {
        if (repo.git.entry(tree, path)?).is_some_and(|(mode, _)| mode == DIRECTORY) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Show the conflicts of a workspace with its target, or those of the target with
/// another branch that is to be merged into it. If `only` names files, just those.
pub fn show(
    repo: &Repo,
    ws: &Workspace,
    with: Option<&str>,
    only: &[String],
    all: bool,
) -> Result<Report> {
    let finish =
        |mut facts: Value, mut files: Vec<Value>, sides, parts: Vec<String>, end: String| {
            let omitted = if all || !only.is_empty() {
                Vec::new()
            } else {
                limit::versions(&mut files, sides)
            };
            let mut text = String::new();
            for (file, part) in files.iter().zip(parts) {
                if file["omitted"] == true && limit::limits_text() {
                    let path = file["path"].as_str().unwrap_or_default();
                    text += &format!("== {path}\n(left out: too long)\n");
                } else {
                    text += &part;
                }
            }
            text += &end;
            limit::note(
                &mut facts,
                omitted,
                "the files left out are in conflict too, but too long to show here: run \
             fit conflicts <path> for all versions of one, or add --all for everything",
            );
            facts["files"] = files.into();
            report(facts, text)
        };
    let _lock = repo.lock(&ws.name)?;
    let tip = repo.branch_tip(&ws.target)?;
    if let Some(rev) = with {
        let theirs = Git::at(&ws.path).commit_id(rev)?;
        let (files, parts) = versions(repo, None, (&tip, TARGET), (&theirs, INCOMING), only)?;
        let end = if files.is_empty() {
            format!("no conflicts between {} and {rev}", ws.target)
        } else {
            format!(
                "\nwrite the merged versions into the workspace, then: fit merge{} {} --at {} --resolved <files>",
                repo.flag(ws),
                short(&theirs),
                short(&tip)
            )
        };
        return finish(
            json!({ "target": ws.target, "target_commit": tip, "incoming_commit": theirs }),
            files,
            [TARGET, INCOMING],
            parts,
            end,
        );
    }
    let start = Start::now(repo, ws, &repo.head(ws)?)?;
    let tree = repo.snapshot(ws)?;
    let base = Some(start.from.as_str());
    let (files, parts) = versions(repo, base, (&tip, TARGET), (&tree, WORKSPACE), only)?;
    let mut end = if files.is_empty() {
        format!("no conflicts with {}", ws.target)
    } else {
        format!(
            "\nedit these files in the workspace, then: fit resolve{} --at {} <files>",
            repo.flag(ws),
            short(&tip)
        )
    };
    end += &start.text();
    finish(
        json!({ "target": ws.target, "target_commit": tip, "rewritten": start.json() }),
        files,
        [TARGET, WORKSPACE],
        parts,
        end,
    )
}

/// How much of a conflict to show to someone who did not ask for it.
const UNASKED: usize = 8000;

/// Add both sides to an error about a conflict, as `show` has them, unless that is long: it is
/// what whoever ran the command has to look at next.
pub fn with_sides(repo: &Repo, ws: &Workspace, mut e: Error, as_json: bool) -> Error {
    let with = match e.code {
        "conflict" => None,
        "merge_conflict" => e.details["incoming_commit"].as_str(),
        _ => return e,
    };
    let Ok(sides) = show(repo, ws, with, &[], false) else {
        return e;
    };
    let any = (sides.json["files"].as_array()).is_some_and(|files| !files.is_empty());
    if any && sides.text.len() <= UNASKED {
        match as_json {
            true => e.details["sides"] = sides.json,
            false => e.message += &format!("\n{}", sides.text),
        }
    }
    e
}

/// Every version of the files that conflict between two commits, each given with
/// the name of its side, and as text. If `only` names files, just those. With a
/// `base`, that is what both are compared with, and they can be trees.
pub fn versions(
    repo: &Repo,
    base: Option<&str>,
    (ours, our_name): (&str, &str),
    (theirs, their_name): (&str, &str),
    only: &[String],
) -> Result<(Vec<Value>, Vec<String>)> {
    let merge = match base {
        Some(base) => repo.merge_change(ours, theirs, base)?,
        None => repo.git.merge(ours, theirs)?,
    };
    if let Some(file) = only.iter().find(|f| !merge.conflicts.contains(f)) {
        return Err(
            Error::new("not_in_conflict", format!("{file} is not in conflict"))
                .with(json!({ "conflicts": merge.conflicts })),
        );
    }
    let mut versions: BTreeMap<String, [Option<Stage>; 3]> = merge
        .conflicts
        .iter()
        .filter(|path| only.is_empty() || only.contains(path))
        .map(|path| (path.clone(), [None, None, None]))
        .collect();
    if !versions.is_empty() {
        for s in repo.git.conflict_stages(base, ours, theirs)? {
            if let Some(slot) = versions.get_mut(&s.path)
                && (1..=3).contains(&s.stage)
            {
                let i = usize::from(s.stage) - 1;
                slot[i] = Some(s);
            }
        }
    }

    // A file that is not text is reported as such, without its contents.
    let read = |blob: &str| -> Result<Option<String>> {
        let bytes = repo.git.blob(blob)?;
        Ok(String::from_utf8(bytes)
            .ok()
            .filter(|text| !text.contains('\0')))
    };
    let mut files = Vec::new();
    let mut parts = Vec::new();
    for (path, blobs) in &versions {
        let mut binary = false;
        let mut contents = [Value::Null, Value::Null, Value::Null];
        for (slot, blob) in contents.iter_mut().zip(blobs) {
            if let Some(s) = blob {
                let content = if s.mode == SUBMODULE {
                    None
                } else {
                    read(&s.blob)?
                };
                match content {
                    Some(content) => *slot = content.into(),
                    None => binary = true,
                }
            }
        }
        let [base, our, their] = contents;
        let clash = file_and_directory(repo, &merge.tree, theirs, path)?;
        // With a side missing there is nothing to mark up.
        let merged = match repo.git.entry(&merge.tree, path)? {
            Some((_, blob)) if !binary && !our.is_null() && !their.is_null() => {
                read(&blob)?.map(|t| {
                    t.replace(&format!("<<<<<<< {ours}"), &format!("<<<<<<< {our_name}"))
                        .replace(
                            &format!(">>>>>>> {theirs}"),
                            &format!(">>>>>>> {their_name}"),
                        )
                })
            }
            _ => None,
        };
        let place = |name: &str| match name {
            TARGET => "on the target",
            WORKSPACE => "in the workspace",
            _ => "in what is coming in",
        };
        let mut text = format!("== {path}\n");
        text += &match &merged {
            Some(m) => m.clone(),
            None if clash => "(a file on one side and a directory on the other: move one)\n".into(),
            None if binary => "(binary)\n".into(),
            None if our.is_null() => format!("(deleted or renamed {})\n", place(our_name)),
            None => format!("(deleted or renamed {})\n", place(their_name)),
        };
        let mut row = json!({
            "path": path, "binary": binary, "file_and_directory": clash, "base": base,
            "merged": merged,
        });
        row[our_name] = our;
        row[their_name] = their;
        files.push(row);
        parts.push(text);
    }
    Ok((files, parts))
}

/// The change, for `edit_tree`, that gives a file in `merged` the version it has in
/// `mine`, or removes it there if `mine` does not have it.
fn take(repo: &Repo, merged: &str, mine: &str, file: &str) -> Result<Vec<u8>> {
    if file_and_directory(repo, merged, mine, file)? {
        return Err(Error::new(
            "file_and_directory",
            format!(
                "nothing was changed: {file} is a file on one side and a directory on the \
                 other; move yours in the workspace, then run sync"
            ),
        ));
    }
    let mut update = format!("0 {}\t{file}\0", "0".repeat(merged.len())).into_bytes();
    if let Some((mode, id)) = repo.git.entry(mine, file)? {
        let marked = mode != SUBMODULE
            && String::from_utf8_lossy(&repo.git.blob(&id)?)
                .lines()
                .any(is_marker);
        if marked {
            return Err(Error::new(
                "unresolved_markers",
                format!("nothing was changed: {file} still has conflict markers"),
            ));
        }
        update.extend(format!("{mode} {id}\t{file}\0").bytes());
    }
    Ok(update)
}

// How conflicts were settled by hand.
#[derive(clap::Args)]
pub struct Choice {
    /// Take the workspace's version of this file, which you have merged by hand
    #[arg(long, value_name = "FILE", num_args = 1.., value_parser = Name)]
    pub resolved: Vec<String>,
    /// Settle the conflict in this file by leaving the file out
    #[arg(long, value_name = "FILE", num_args = 1.., value_parser = Name)]
    pub delete: Vec<String>,
}

impl Choice {
    pub fn is_empty(&self) -> bool {
        self.resolved.is_empty() && self.delete.is_empty()
    }

    fn files(&self) -> impl Iterator<Item = &String> {
        self.resolved.iter().chain(&self.delete)
    }
}

/// Settle a merge that was tried, taking what `choice` names from the workspace's
/// files `mine`. What is still open is returned as an error. `own` tells that
/// `mine` is itself a side of the merge.
pub fn settle(
    repo: &Repo,
    merge: &Merge,
    mine: &str,
    choice: &Choice,
    own: bool,
) -> Result<Settled<String>> {
    let open: Vec<String> = merge
        .conflicts
        .iter()
        .filter(|f| !choice.files().any(|named| named == *f))
        .cloned()
        .collect();
    if !open.is_empty() {
        return Ok(Err(open));
    }
    // Taking the workspace's version of any other file would undo a side of it. In
    // the workspace's own files, writing the merged version can end the conflict.
    let mistake = |f: &&String| !own && !merge.conflicts.contains(f);
    if let Some(file) = choice.files().find(mistake) {
        return Err(
            Error::new("not_in_conflict", format!("{file} is not in conflict"))
                .with(json!({ "conflicts": merge.conflicts })),
        );
    }
    if choice.is_empty() {
        return Ok(Ok(merge.tree.clone()));
    }
    let mut updates = Vec::new();
    for file in &choice.resolved {
        // It may be missing because the other side renamed or added it, and then
        // nobody has decided to delete it.
        if repo.git.entry(mine, file)?.is_none() {
            return Err(Error::new(
                "missing_file",
                format!(
                    "nothing was changed: the workspace has no {file}; write the merged version \
                     there first, or leave the file out with --delete {file}"
                ),
            ));
        }
        updates.extend(take(repo, &merge.tree, mine, file)?);
    }
    for file in &choice.delete {
        let none = "0".repeat(merge.tree.len());
        updates.extend(format!("0 {none}\t{file}\0").bytes());
    }
    Ok(Ok(repo.git.edit_tree(&merge.tree, &updates)?))
}

pub fn resolve(repo: &Repo, ws: &Workspace, at: &str, files: &[String]) -> Result<Report> {
    let _lock = repo.lock(&ws.name)?;
    let at = repo.git.commit_id(at)?;
    let (head, _) = repo.autosave(ws)?;
    let base = &head.meta.base;
    let tip = repo.branch_tip(&ws.target)?;
    let start = Start::now(repo, ws, &head)?;
    // If the target was rewritten, it has only a part of what the base has.
    let mut shared = match start.is_rewritten() {
        true => repo.git.merge_bases(base, &tip)?,
        false => vec![base.clone()],
    };
    let mut fits = repo.git.is_ancestor(&at, &tip)?;
    while let Some(commit) = shared.pop().filter(|_| fits) {
        fits = repo.git.is_ancestor(&commit, &at)?;
    }
    if !fits {
        return Err(Error::new(
            "wrong_target_commit",
            format!(
                "{} is not between this workspace's base and {}; use target_commit from `fit conflicts{}`",
                short(&at),
                ws.target,
                repo.flag(ws)
            ),
        )
        .with(json!({ "target_commit": tip })));
    }

    let base = &start.from;
    let merge = repo.merge_change(&at, &head.tree, base)?;
    for file in files.iter().filter(|f| !merge.conflicts.contains(f)) {
        // Settling a conflict can make it vanish, for example by taking the
        // target's version. Otherwise the name is a mistake, and going along
        // with it could undo what the target did to that file.
        let merged = repo.git.entry(&merge.tree, file)?;
        let settled = merged == repo.git.entry(&head.tree, file)?
            && (merged.is_some() || repo.git.entry(base, file)?.is_some());
        if !settled {
            return Err(Error::new(
                "not_in_conflict",
                format!("{file} has no conflict with {}", short(&at)),
            )
            .with(json!({ "conflicts": merge.conflicts })));
        }
    }
    let open: Vec<String> = merge
        .conflicts
        .iter()
        .filter(|f| !files.contains(f))
        .cloned()
        .collect();
    if !open.is_empty() {
        let found = conflict("nothing was changed: there are still", open, &at);
        return Err(see_conflicts(repo, ws, found));
    }

    // Take the workspace's version of the named files, or their absence.
    let stages = if merge.conflicts.is_empty() {
        Vec::new()
    } else {
        repo.git.conflict_stages(Some(base), &at, &head.tree)?
    };
    let mut updates = Vec::new();
    for file in files {
        let update = take(repo, &merge.tree, &head.tree, file)?;
        // Renamed on the target: the workspace has it under its old name. Only
        // if the workspace deleted it does its absence mean anything.
        if repo.git.entry(&head.tree, file)?.is_none()
            && stages.iter().any(|s| s.stage == 3 && s.path == *file)
        {
            return Err(Error::new(
                "missing_file",
                format!(
                    "nothing was changed: the target renamed a file you edited to {file}; \
                     write the merged version there first"
                ),
            ));
        }
        updates.extend(update);
    }
    let tree = if files.is_empty() {
        merge.tree
    } else {
        repo.git.edit_tree(&merge.tree, &updates)?
    };

    let new = move_to(repo, ws, &head, &tree, &at)?;
    let behind = repo.git.count_ahead(&at, &tip)?;
    let mut text = format!("resolved; now based on {}", short(&at));
    if behind > 0 {
        text += &format!(
            "\n{} has moved on since: run fit sync{}",
            ws.target,
            repo.flag(ws)
        );
    }
    text += &start.text();
    report(
        json!({
            "base": at, "head": new.id, "resolved": files, "behind": behind,
            "rewritten": start.json(),
        }),
        text,
    )
}
