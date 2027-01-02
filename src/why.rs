//! `why`: which agent, prompt and test run are behind a line.
//!
//! Git's blame does the tracking. Checkpoints are commits too, so once a line
//! leads to a landed commit, blame goes on through the checkpoints behind it.

use crate::commands::{Report, report, short};
use crate::error::{Error, Result};
use crate::git::{Blame, By, tree_at};
use crate::repo::{Checkpoint, Kind, Repo, Verify, Workspace};
use crate::{files, index, names};
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};

/// Each line is traced on its own, through all of the history if need be.
const LINES: usize = 100;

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
            "say which line, as in: fit why src/main.rs:42, or which lines: src/main.rs:42-50",
        )
    };
    let (file, lines) = spot.rsplit_once(':').ok_or_else(usage)?;
    let number = |text: &str| text.parse::<usize>().map_err(|_| usage());
    let (first, last) = match lines.split_once('-') {
        Some((first, last)) => (number(first)?, number(last)?),
        None => (number(lines)?, number(lines)?),
    };
    if first == 0 || last < first {
        return Err(usage());
    }
    if last - first >= LINES {
        return Err(Error::new(
            "bad_location",
            format!("that is more than {LINES} lines: ask for fewer at once"),
        ));
    }
    let full = match crate::sys::canonicalize(cwd.join(names::path(file))) {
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
    let path = names::shown(&crate::sys::git_path(path));

    let mut found = trace(repo, &path, first, last)?.into_iter();
    if !lines.contains('-') {
        let (blame, trail) = found.next().ok_or_else(usage)?;
        let Origin { text, facts, rows } = origin(repo, blame, trail)?;
        let mut all = json!({ "file": path, "line": first, "text": text });
        if let (Some(all), Value::Object(facts)) = (all.as_object_mut(), facts) {
            all.extend(facts);
        }
        return report(all, format!("{path}:{first}  {}\n{rows}", text.trim()));
    }

    // Lines that came in together are explained together.
    let mut parts: Vec<(usize, Vec<String>, Value, String)> = Vec::new();
    for (line, (blame, trail)) in (first..=last).zip(found) {
        let Origin { text, facts, rows } = origin(repo, blame, trail)?;
        match parts.last_mut() {
            Some((_, texts, same, _)) if *same == facts => texts.push(text),
            _ => parts.push((line, vec![text], facts, rows)),
        }
    }
    let mut text = String::new();
    let mut ranges = Vec::new();
    for (from, texts, mut facts, rows) in parts {
        let to = from + texts.len() - 1;
        text += &match from == to {
            true => format!("{path}:{from}\n"),
            false => format!("{path}:{from}-{to}\n"),
        };
        for line in &texts {
            text += format!("  | {line}").trim_end();
            text.push('\n');
        }
        text += &rows;
        facts["from"] = json!(from);
        facts["to"] = json!(to);
        facts["lines"] = json!(texts);
        ranges.push(facts);
    }
    report(json!({ "file": path, "ranges": ranges }), text)
}

/// All that is known about one line.
struct Origin {
    text: String,
    /// The same for all lines that came in together.
    facts: Value,
    /// The facts, for people.
    rows: String,
}

fn origin(repo: &Repo, found: Blame, trail: Trail) -> Result<Origin> {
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

    let mut text = String::new();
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
    Ok(Origin {
        facts: json!({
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
        text: found.text,
        rows: text,
    })
}

/// Where a file would be that the workspace has, but that `spawn --only` left out.
fn absent(repo: &Repo, cwd: &Path, file: &str) -> Result<Option<PathBuf>> {
    let Some(ws) = repo.current()?.filter(|ws| !ws.only.is_empty()) else {
        return Ok(None);
    };
    let mut full = crate::sys::canonicalize(cwd)?;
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
        .entry(&tree, &names::shown(&crate::sys::git_path(path)))?
        .is_some();
    Ok(known.then_some(full))
}

/// Find out about these lines. The working tree is looked at once for all of them.
fn trace(repo: &Repo, path: &str, first: usize, last: usize) -> Result<Vec<(Blame, Trail)>> {
    let current = repo.current()?;
    let start = match &current {
        Some(ws) => {
            let _lock = repo.lock(&ws.name)?;
            let head = repo.head(ws)?;
            let tree = match with_file_now(repo, ws, &head, path) {
                Ok(Some(tree)) => tree,
                _ => repo.snapshot(ws)?,
            };
            // First ask the base, so that landed lines are found as such.
            let rev = repo.as_change(&tree, &head.meta.base)?;
            Some((rev, tree, head))
        }
        None => None,
    };
    let here = repo.git_here();
    let rev = start.as_ref().map(|(rev, _, _)| rev.as_str());
    let found = here.blame_all(rev, path, first..=last).map_err(|e| {
        let lines = match first == last {
            true => first.to_string(),
            false => format!("{first}-{last}"),
        };
        Error::new(
            "unknown_line",
            format!("cannot trace {path}:{lines}: {}", e.message),
        )
    })?;
    (first..)
        .zip(found)
        .map(|(line, found)| follow(repo, start.as_ref(), path, line, found))
        .collect()
}

/// The files of the newest checkpoint, with one as it is on disk now: the others do not matter for
/// where its lines are from, and to look at all of them takes long if there are many. `None` if
/// the checkpoint does not have it, as it may have had another name then.
fn with_file_now(
    repo: &Repo,
    ws: &Workspace,
    head: &Checkpoint,
    path: &str,
) -> Result<Option<String>> {
    let Some((mode, old)) = repo.git.entry(&head.tree, path)? else {
        return Ok(None);
    };
    let mode = match &*mode {
        "100644" => 0o100644,
        "100755" => 0o100755,
        _ => return Ok(None),
    };
    let full = ws.path.join(names::path(path));
    if !std::fs::symlink_metadata(&full)?.is_file() {
        return Ok(None);
    }
    repo.git_here().with(|r| {
        files::spare_index(r)?;
        let new = r.blob_path(&full)?;
        if new.to_string() == old {
            return Ok(Some(head.tree.clone()));
        }
        let tree = index::with_file(r, &tree_at(r, &head.tree)?, &names::bytes(path), mode, new)?;
        Ok(tree.map(|id| id.to_string()))
    })
}

/// Go on from the commit that a line is from. `start` is the workspace we are in: a commit
/// with its files, their tree, and its newest checkpoint.
fn follow(
    repo: &Repo,
    start: Option<&(String, String, Checkpoint)>,
    path: &str,
    line: usize,
    found: Blame,
) -> Result<(Blame, Trail)> {
    let mut trail = Trail {
        commit: None,
        landing: None,
        checkpoint: None,
        end: None,
    };
    let mine = match start {
        Some((rev, _, _)) => found.commit == *rev,
        // Git's way to say "not committed yet".
        None => found.commit.bytes().all(|b| b == b'0'),
    };
    if mine {
        if let Some((_, tree, head)) = start {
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
