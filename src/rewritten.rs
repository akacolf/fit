//! What a workspace did itself, when its target lost commits that it was based on.
//!
//! Someone resets a branch, or force-pushes it and others follow. The base of a workspace then
//! has commits that the target has not. They are not the workspace's work, so only what differs
//! from the base may land, and not what differs from where the two histories parted. The
//! commits that landed from the workspace itself are the exception: to take one back, change
//! it and land it again is how people amend.

use crate::commands::short;
use crate::error::{Error, Result};
use crate::git::{Git, oid};
use crate::repo::{Checkpoint, Repo, Workspace};
use crate::store::{ObjectType, Sort};
use serde_json::{Value, json};
use std::collections::HashSet;

/// More are only counted in JSON, and in the text even fewer are named.
const LISTED: usize = 100;
const SHOWN: usize = 5;

/// Takes the place of a file of which nobody can say what it was without the workspace's
/// commits. It is like no version of the file, so all of them conflict.
const UNKNOWN: &[u8] =
    b"(fit: later commits changed the same lines, so there is no common version)\n";

/// A commit that the base has and the target has not.
struct Lost {
    commit: String,
    subject: String,
    /// It landed from this workspace, whose own work it is again.
    kept: bool,
}

/// Where the workspace's own changes start.
pub struct Start {
    /// The commit or tree to compare the workspace's files with.
    pub from: String,
    target: String,
    base: String,
    /// Newest first.
    lost: Vec<Lost>,
}

impl Start {
    /// For a workspace whose newest checkpoint is `head`, and its target at `tip`.
    pub fn of(repo: &Repo, target: &str, head: (&str, &str), tip: &str) -> Result<Self> {
        let (head, base) = head;
        let mut start = Self {
            from: base.to_string(),
            target: target.to_string(),
            base: base.to_string(),
            lost: Vec::new(),
        };
        if tip == base {
            return Ok(start);
        }
        match repo.git.is_ancestor(base, tip) {
            Ok(true) => return Ok(start),
            Err(_) if repo.git.commit_id(base).is_err() => return Err(missing(base, head)),
            other => other?,
        };
        let mut chain = None;
        for (commit, subject) in lost(&repo.git, base, tip)? {
            let kept = match repo.checkpoint(&Repo::landed_ref(&commit)) {
                Ok(landing) => {
                    if chain.is_none() {
                        let all = repo.read_checkpoints(head, usize::MAX)?;
                        chain = Some(all.into_iter().map(|c| c.id).collect::<HashSet<_>>());
                    }
                    let from = repo.git.commit_id(&format!("{}^1", landing.id))?;
                    chain.as_ref().is_some_and(|chain| chain.contains(&from))
                }
                Err(_) => false,
            };
            if kept {
                start.from = without(repo, &start.from, &commit)?;
            }
            start.lost.push(Lost {
                commit,
                subject,
                kept,
            });
        }
        Ok(start)
    }

    /// For a workspace as it is now. Without a target, there is only the base.
    pub fn now(repo: &Repo, ws: &Workspace, head: &Checkpoint) -> Result<Self> {
        let base = &head.meta.base;
        let tip = repo.branch_tip(&ws.target).unwrap_or_else(|_| base.clone());
        Self::of(repo, &ws.target, (&head.id, base), &tip)
    }

    pub fn is_rewritten(&self) -> bool {
        !self.lost.is_empty()
    }

    /// `null` if nothing was rewritten.
    pub fn json(&self) -> Value {
        if !self.is_rewritten() {
            return Value::Null;
        }
        let listed = self.lost.iter().take(LISTED);
        let commits: Vec<Value> = listed
            .map(|l| json!({ "commit": l.commit, "subject": l.subject, "kept": l.kept }))
            .collect();
        json!({ "base": self.base, "count": self.lost.len(), "commits": commits })
    }

    /// To go after the text of an answer. Empty if nothing was rewritten.
    pub fn text(&self) -> String {
        if !self.is_rewritten() {
            return String::new();
        }
        let mut text = format!(
            "\nthe base was rewritten; {} does not have these commits of it:",
            self.target
        );
        // What is kept comes back to the target, so it is never left out.
        let (kept, gone): (Vec<&Lost>, Vec<&Lost>) = self.lost.iter().partition(|l| l.kept);
        for l in &kept {
            let (commit, subject) = (short(&l.commit), &l.subject);
            text += &format!("\n  {commit} {subject} (landed from here, so kept)");
        }
        for l in gone.iter().take(SHOWN) {
            text += &format!("\n  {} {} (left out)", short(&l.commit), l.subject);
        }
        if gone.len() > SHOWN {
            text += &format!("\n  and {} more (left out)", gone.len() - SHOWN);
        }
        text
    }

    /// Say it along with an error, too.
    pub fn explain(&self, mut e: Error) -> Error {
        if self.is_rewritten() {
            e.message += &self.text();
            e.details["rewritten"] = self.json();
        }
        e
    }
}

fn missing(base: &str, head: &str) -> Error {
    let why = format!(
        "nothing was changed: the commit {} that this workspace is based on is gone, so nobody can \
         tell its changes from those of others; its files are safe: to go on with them, make a \
         new workspace, and there run fit restore <files> --from {}",
        short(base),
        short(head)
    );
    Error::new("base_missing", why).with(json!({ "base": base, "checkpoint": head }))
}

/// The commits that `base` has and `tip` has not, each before those it is based on.
fn lost(git: &Git, base: &str, tip: &str) -> Result<Vec<(String, String)>> {
    git.with(|r| {
        let mut walk = r.revwalk()?;
        walk.set_sorting(Sort::TOPOLOGICAL)?;
        walk.push(oid(base)?)?;
        walk.hide(oid(tip)?)?;
        let mut all = Vec::new();
        for id in walk {
            let id = id?;
            let commit = r.find_commit(id)?;
            let message = String::from_utf8_lossy(commit.message_bytes()).into_owned();
            let subject = message.lines().next().unwrap_or_default().to_string();
            all.push((id.to_string(), subject));
        }
        Ok(all)
    })
}

/// The files `from` as if `commit` had never been. What later commits made of the same lines
/// belongs to no one alone, so such a file is to conflict.
fn without(repo: &Repo, from: &str, commit: &str) -> Result<String> {
    let before = repo.git.tree_of(&format!("{commit}^1"))?;
    let after = repo.git.tree_of(commit)?;
    if repo.git.tree_of(from)? == after {
        return Ok(before);
    }
    let merge = repo.merge_trees(&after, from, &before)?;
    let mut unknown = Vec::new();
    for file in &merge.conflicts {
        if let Some((mode, _)) = repo.git.entry(&merge.tree, file)?
            && mode != "040000"
        {
            unknown.push(file);
        }
    }
    if unknown.is_empty() {
        return Ok(merge.tree);
    }
    let blob = (repo.git).with(|r| Ok(r.odb()?.write(ObjectType::Blob, UNKNOWN)?.to_string()))?;
    let updates: String = unknown
        .iter()
        .map(|file| format!("100644 {blob}\t{file}\0"))
        .collect();
    repo.git.edit_tree(&merge.tree, updates.as_bytes())
}
