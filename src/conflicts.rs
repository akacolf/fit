//! Showing and settling conflicts with the target branch.
//!
//! Both sides of `resolve` are pinned: it names the target commit whose
//! versions the agent looked at. Work landed after that is not covered by the
//! resolution, and is merged by the next `sync` or `land` like any other.

use crate::commands::{Report, conflict, move_to, report, short};
use crate::error::{Error, Result};
use crate::git::Stage;
use crate::repo::{Repo, Workspace};
use serde_json::{Value, json};
use std::collections::BTreeMap;

// How conflict markers begin in the text that `conflicts` hands out.
const OPENING: &str = "<<<<<<< target";
const CLOSING: &str = ">>>>>>> workspace";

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

pub fn show(repo: &Repo, ws: &Workspace) -> Result<Report> {
    let _lock = repo.lock(&ws.name)?;
    let tip = repo.branch_tip(&ws.target)?;
    let base = repo.head(ws)?.meta.base;
    let tree = repo.snapshot(ws)?;
    let change = repo.as_change(&tree, &base)?;
    let merge = repo.git.merge(&tip, &change)?;

    let mut versions: BTreeMap<String, [Option<Stage>; 3]> = merge
        .conflicts
        .iter()
        .map(|path| (path.clone(), [None, None, None]))
        .collect();
    if !versions.is_empty() {
        for s in repo.git.conflict_stages(&tip, &change)? {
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
    let mut text = String::new();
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
        let [base, target, workspace] = contents;
        let clash = file_and_directory(repo, &merge.tree, &tree, path)?;
        // With a side missing there is nothing to mark up.
        let merged = match repo.git.entry(&merge.tree, path)? {
            Some((_, blob)) if !binary && !target.is_null() && !workspace.is_null() => {
                read(&blob)?.map(|t| label(&t, &tip, &change))
            }
            _ => None,
        };
        text += &format!("== {path}\n");
        text += match &merged {
            Some(m) => m,
            None if clash => "(a file on one side and a directory on the other: move one)\n",
            None if binary => "(binary)\n",
            None if target.is_null() => "(deleted or renamed on the target)\n",
            None => "(deleted or renamed in the workspace)\n",
        };
        files.push(json!({
            "path": path, "binary": binary, "file_and_directory": clash, "base": base,
            "target": target, "workspace": workspace, "merged": merged,
        }));
    }
    if files.is_empty() {
        text = format!("no conflicts with {}", ws.target);
    } else {
        text += &format!(
            "\nedit these files in the workspace, then: fit resolve --at {} <files>",
            short(&tip)
        );
    }
    report(
        json!({ "target": ws.target, "target_commit": tip, "files": files }),
        text,
    )
}

/// Name the sides in conflict markers, where git puts commit ids.
fn label(text: &str, target: &str, workspace: &str) -> String {
    text.replace(&format!("<<<<<<< {target}"), OPENING)
        .replace(&format!(">>>>>>> {workspace}"), CLOSING)
}

pub fn resolve(repo: &Repo, ws: &Workspace, at: &str, files: &[String]) -> Result<Report> {
    let _lock = repo.lock(&ws.name)?;
    let at = repo.git.commit_id(at)?;
    let (head, _) = repo.autosave(ws)?;
    let base = &head.meta.base;
    let tip = repo.branch_tip(&ws.target)?;
    if !repo.git.is_ancestor(base, &at)? || !repo.git.is_ancestor(&at, &tip)? {
        return Err(Error::new(
            "wrong_target_commit",
            format!(
                "{} is not between this workspace's base and {}; use target_commit from `fit conflicts`",
                short(&at),
                ws.target
            ),
        )
        .with(json!({ "target_commit": tip })));
    }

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
        return Err(conflict("nothing was changed: there are still", open, &at));
    }

    // Take the workspace's version of the named files, or their absence.
    let stages = if merge.conflicts.is_empty() {
        Vec::new()
    } else {
        repo.git
            .conflict_stages(&at, &repo.as_change(&head.tree, base)?)?
    };
    let mut updates = Vec::new();
    for file in files {
        if file_and_directory(repo, &merge.tree, &head.tree, file)? {
            return Err(Error::new(
                "file_and_directory",
                format!(
                    "nothing was changed: {file} is a file on one side and a directory on the \
                     other; move yours in the workspace, then run sync"
                ),
            ));
        }
        updates.extend(format!("0 {}\t{file}\0", "0".repeat(at.len())).bytes());
        let entry = repo.git.entry(&head.tree, file)?;
        // Renamed on the target: the workspace has it under its old name. Only
        // if the workspace deleted it does its absence mean anything.
        if entry.is_none() && stages.iter().any(|s| s.stage == 3 && s.path == *file) {
            return Err(Error::new(
                "missing_file",
                format!(
                    "nothing was changed: the target renamed a file you edited to {file}; \
                     write the merged version there first"
                ),
            ));
        }
        if let Some((mode, id)) = entry {
            let marked = mode != SUBMODULE
                && String::from_utf8_lossy(&repo.git.blob(&id)?)
                    .lines()
                    .any(|l| l.starts_with(OPENING) || l.starts_with(CLOSING));
            if marked {
                return Err(Error::new(
                    "unresolved_markers",
                    format!("nothing was changed: {file} still has conflict markers"),
                ));
            }
            updates.extend(format!("{mode} {id}\t{file}\0").bytes());
        }
    }
    let tree = if files.is_empty() {
        merge.tree
    } else {
        repo.edit_tree(ws, &merge.tree, &updates)?
    };

    let new = move_to(repo, ws, &head, &tree, &at)?;
    let behind = repo.git.count_ahead(&at, &tip)?;
    let mut text = format!("resolved; now based on {}", short(&at));
    if behind > 0 {
        text += &format!("\n{} has moved on since: run fit sync", ws.target);
    }
    report(
        json!({ "base": at, "head": new.id, "resolved": files, "behind": behind }),
        text,
    )
}
