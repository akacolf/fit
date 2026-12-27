//! `why`: which agent, prompt and test run are behind a line.
//!
//! Git's blame does the tracking. Checkpoints are commits too, so once a line
//! leads to a landed commit, blame goes on through the checkpoints behind it.

use crate::commands::{Report, report, short};
use crate::error::{Error, Result};
use crate::git::{Blame, By, Git};
use crate::names;
use crate::repo::{Checkpoint, Kind, Repo, Verify};
use serde_json::json;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

struct Trail {
    /// The ordinary commit that brought the line in, and its landing record.
    commit: Option<String>,
    landing: Option<Checkpoint>,
    /// The checkpoint where the line first appears.
    checkpoint: Option<Checkpoint>,
    /// Newest checkpoint of the work the line belongs to.
    end: Option<String>,
}

pub fn why(repo: &Repo, cwd: &Path, spot: &str) -> Result<Report> {
    let usage = || {
        Error::new(
            "bad_location",
            "say which line, as in: fit why src/main.rs:42",
        )
    };
    let (file, line) = spot.rsplit_once(':').ok_or_else(usage)?;
    let line: usize = line.parse().map_err(|_| usage())?;
    if line == 0 {
        return Err(usage());
    }
    let full = match fs::canonicalize(cwd.join(names::path(file))) {
        Ok(full) => full,
        Err(_) => absent(repo, cwd, file)?
            .ok_or_else(|| Error::new("unknown_file", format!("{file} does not exist")))?,
    };
    let path = full.strip_prefix(&repo.cwd_top).map_err(|_| {
        Error::new(
            "unknown_file",
            format!("{file} is outside this working tree"),
        )
    })?;
    let path = names::shown(path.as_os_str().as_bytes());

    let (found, trail) = trace(repo, &path, line)?;
    let commit_message = match &trail.commit {
        Some(id) => repo
            .git
            .first_parents(id, 1)?
            .pop()
            .map(|c| c.message.trim_end().to_string()),
        None => None,
    };

    // Agents often save first and explain later, so take the explanation from
    // the first checkpoint that has one, from the line's appearance onwards.
    let since: Vec<Checkpoint> = match (&trail.checkpoint, &trail.end) {
        (Some(c), Some(end)) => {
            let mut all = repo.read_checkpoints(end, 10_000)?;
            match all.iter().position(|x| x.id == c.id) {
                Some(i) => all.truncate(i + 1),
                None => all = vec![c.clone()],
            }
            all.reverse();
            all
        }
        _ => Vec::new(),
    };
    let told = since
        .iter()
        .map(|c| &c.meta)
        .find(|m| m.message.is_some() || m.prompt.is_some() || m.model.is_some());
    let tested: Option<&Verify> = trail
        .landing
        .as_ref()
        .and_then(|l| l.meta.verify.as_ref())
        .or_else(|| since.iter().find_map(|c| c.meta.verify.as_ref()));
    let source = trail.checkpoint.as_ref().or(trail.landing.as_ref());
    let agent = told
        .and_then(|m| m.agent.clone())
        .or_else(|| source.and_then(|c| c.meta.agent.clone()));
    let status = match (&trail.commit, &trail.checkpoint) {
        (Some(_), _) if trail.landing.is_some() => "landed",
        (Some(_), _) => "committed",
        (None, Some(_)) => "checkpointed",
        (None, None) => "unsaved",
    };

    let mut text = format!("{path}:{line}  {}\n", found.text.trim());
    let mut row = |name: &str, value: Option<String>| {
        if let Some(v) = value {
            text += &format!("  {name:<11}{}\n", v.replace('\n', "\n             "));
        }
    };
    let subject = commit_message.as_deref().and_then(|m| m.lines().next());
    row(
        "commit",
        trail
            .commit
            .as_ref()
            .map(|c| format!("{} {}", short(c), subject.unwrap_or_default())),
    );
    row("workspace", source.map(|c| c.meta.workspace.clone()));
    row("agent", agent.clone());
    row("model", told.and_then(|m| m.model.clone()));
    row(
        "checkpoint",
        trail.checkpoint.as_ref().map(|c| short(&c.id).to_string()),
    );
    row("message", told.and_then(|m| m.message.clone()));
    row("prompt", told.and_then(|m| m.prompt.clone()));
    row(
        "tested",
        tested.map(|v| format!("`{}` exited with {}", v.command, v.exit_code)),
    );
    match status {
        "unsaved" => text += "  not saved in any checkpoint or commit yet\n",
        "committed" => text += "  not landed by fit, so nothing more is known\n",
        _ => {}
    }
    report(
        json!({
            "file": path,
            "line": line,
            "text": found.text,
            "status": status,
            "commit": trail.commit,
            "commit_message": commit_message,
            "workspace": source.map(|c| &c.meta.workspace),
            "agent": agent,
            "checkpoint": trail.checkpoint.as_ref().map(|c| &c.id),
            "model": told.and_then(|m| m.model.as_ref()),
            "message": told.and_then(|m| m.message.as_ref()),
            "prompt": told.and_then(|m| m.prompt.as_ref()),
            "verify": tested,
        }),
        text,
    )
}

/// Where a file would be that the workspace has, but that `spawn --only` left out.
fn absent(repo: &Repo, cwd: &Path, file: &str) -> Result<Option<PathBuf>> {
    let Some(ws) = repo.current()?.filter(|ws| !ws.only.is_empty()) else {
        return Ok(None);
    };
    let mut full = fs::canonicalize(cwd)?;
    for part in names::path(file).components() {
        match part {
            Component::ParentDir => drop(full.pop()),
            Component::CurDir => {}
            other => full.push(other),
        }
    }
    let Ok(path) = full.strip_prefix(&repo.cwd_top) else {
        return Ok(None);
    };
    let _lock = repo.lock(&ws.name)?;
    let tree = repo.snapshot(&ws)?;
    let known = repo
        .git
        .entry(&tree, &names::shown(path.as_os_str().as_bytes()))?
        .is_some();
    Ok(known.then_some(full))
}

fn trace(repo: &Repo, path: &str, line: usize) -> Result<(Blame, Trail)> {
    let mut trail = Trail {
        commit: None,
        landing: None,
        checkpoint: None,
        end: None,
    };
    let current = repo.current()?;
    let start = match &current {
        Some(ws) => {
            let _lock = repo.lock(&ws.name)?;
            let head = repo.head(ws)?;
            let tree = repo.snapshot(ws)?;
            // First ask the base, so that landed lines are found as such.
            let rev = repo.as_change(&tree, &head.meta.base)?;
            Some((rev, tree, head))
        }
        None => None,
    };
    let here = Git::at(&repo.cwd_top);
    let rev = start.as_ref().map(|(rev, _, _)| rev.as_str());
    let found = here.blame(rev, path, line).map_err(|e| {
        Error::new(
            "unknown_line",
            format!("cannot trace {path}:{line}: {}", e.message),
        )
    })?;

    let mine = match &start {
        Some((rev, _, _)) => found.commit == *rev,
        // Git's way to say "not committed yet".
        None => found.commit.bytes().all(|b| b == b'0'),
    };
    if mine {
        if let Some((_, tree, head)) = &start {
            let rev = repo.as_change(tree, &head.id)?;
            trail.checkpoint = through_checkpoints(repo, &rev, path, line)?;
            trail.end = Some(head.id.clone());
        }
        return Ok((found, trail));
    }

    let found = through_merges(repo, found)?;
    trail.commit = Some(found.commit.clone());
    if let Ok(landing) = repo.checkpoint(&Repo::landed_ref(&found.commit)) {
        trail.checkpoint = through_checkpoints(repo, &landing.id, &found.path, found.line)?;
        trail.end = Some(landing.id.clone());
        trail.landing = Some(landing);
    }
    Ok((found, trail))
}

/// Blame follows first parents, so a line from the other side of a merge, such as
/// a pull, seems to come from the merge itself. Find the commit it is really from.
fn through_merges(repo: &Repo, mut found: Blame) -> Result<Blame> {
    while let Ok(other) = repo.git.commit_id(&format!("{}^2", found.commit)) {
        let rev = repo.as_change(&repo.git.tree_of(&found.commit)?, &other)?;
        let at = repo.git.blame(Some(&rev), &found.path, found.line)?;
        if at.commit == rev {
            break; // written while merging
        }
        found = at;
    }
    Ok(found)
}

/// The checkpoint a line first appears in, going back from `rev`. `None` if
/// that is `rev` itself, or if the line came from the target branch.
fn through_checkpoints(
    repo: &Repo,
    rev: &str,
    path: &str,
    line: usize,
) -> Result<Option<Checkpoint>> {
    let mut rev = rev.to_string();
    let (mut path, mut line) = (path.to_string(), line);
    loop {
        let at = repo.git.blame(Some(&rev), &path, line)?;
        if at.commit == rev {
            return Ok(None);
        }
        let Ok(c) = repo.checkpoint(&at.commit) else {
            return Ok(None);
        };
        match (&c.meta.restored, c.meta.kind) {
            // An undo only brought it back. Hang a commit with the same files
            // on what was restored, so that the search moves strictly back.
            (Some(restored), _) => {
                let message = "fit: temporary\n";
                rev = repo
                    .git
                    .commit_tree(&c.tree, &[restored], message, By::Fit)?;
                (path, line) = (at.path, at.line);
            }
            // These bring in what others landed.
            (None, Kind::Sync | Kind::Land) => {
                let rev = repo.as_change(&c.tree, &c.meta.base)?;
                let merged_here = repo.git.blame(Some(&rev), &at.path, at.line)?.commit == rev;
                return Ok(merged_here.then_some(c));
            }
            _ => return Ok(Some(c)),
        }
    }
}
