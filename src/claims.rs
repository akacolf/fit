//! Who works on what, so that no two agents do the same task.
//!
//! A task is any text that agents agree on, such as an issue number. A claim is held by a
//! workspace and goes away with it. It never runs out by itself: a test run or a long thought
//! looks the same as a dead agent from here. Whoever finds a task taken is told when the
//! holder last saved anything, and may take it over.

use crate::commands::{Report, report};
use crate::error::{Error, Result};
use crate::repo::{Repo, Workspace};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io::ErrorKind;
use std::time::{SystemTime, UNIX_EPOCH};

const LOCK: &str = "_claims";

#[derive(Serialize, Deserialize, Clone)]
pub struct Claim {
    pub task: String,
    pub workspace: String,
    agent: Option<String>,
    since_unix: u64,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The claims of all workspaces that are still there.
pub fn all(repo: &Repo) -> Result<Vec<Claim>> {
    let mut all: Vec<Claim> = match fs::read(repo.state.join("claims.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let there: Vec<String> = repo.workspaces()?.into_iter().map(|w| w.name).collect();
    all.retain(|c| there.contains(&c.workspace));
    Ok(all)
}

/// The caller holds the lock.
fn save(repo: &Repo, claims: &[Claim]) -> Result<()> {
    let tmp = repo.state.join("claims.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(claims)?)?;
    Ok(fs::rename(tmp, repo.state.join("claims.json"))?)
}

/// Agents write the same thing with other spaces and capitals.
fn same(a: &str, b: &str) -> bool {
    let plain = |s: &str| {
        let words: Vec<_> = s.split_whitespace().map(str::to_lowercase).collect();
        words.join(" ")
    };
    plain(a) == plain(b)
}

fn ago(then: u64) -> String {
    match now().saturating_sub(then) {
        s @ 0..120 => format!("{s} seconds ago"),
        s @ 120..7200 => format!("{} minutes ago", s / 60),
        s @ 7200..172_800 => format!("{} hours ago", s / 3600),
        s => format!("{} days ago", s / 86400),
    }
}

/// A claim with what tells whether someone still works on it.
fn describe(repo: &Repo, c: &Claim) -> (Value, String) {
    // Without the lock of that workspace, which may be busy.
    let last = repo.checkpoint(&Repo::ws_ref(&c.workspace));
    let last = last.map_or(c.since_unix, |h| h.meta.created_unix.max(c.since_unix));
    let mut row = json!(c);
    row["last_active_unix"] = last.into();
    let agent = c.agent.as_ref().map(|a| format!(" ({a})"));
    let text = format!(
        "'{}' is claimed by {}{}, claimed {}, last active {}",
        c.task,
        c.workspace,
        agent.unwrap_or_default(),
        ago(c.since_unix),
        ago(last)
    );
    (row, text)
}

pub fn list(repo: &Repo) -> Result<Report> {
    let (rows, texts): (Vec<_>, Vec<_>) = all(repo)?.iter().map(|c| describe(repo, c)).unzip();
    let text = match rows.is_empty() {
        true => "nothing is claimed; in a workspace: fit claim <task>".into(),
        false => texts.join("\n"),
    };
    report(json!({ "claims": rows }), text)
}

/// Claim all of the tasks for a workspace, or none if someone else has one of them.
pub fn claim(repo: &Repo, ws: &Workspace, tasks: &[String], take: bool) -> Result<Report> {
    if tasks.iter().any(|t| t.trim().is_empty()) {
        return Err(Error::new("bad_arguments", "a task needs a name"));
    }
    let _lock = repo.lock(LOCK)?;
    let mut claims = all(repo)?;
    let wanted = |c: &Claim| tasks.iter().any(|t| same(t, &c.task));
    let (taken, kept): (Vec<_>, Vec<_>) = claims
        .into_iter()
        .partition(|c| c.workspace != ws.name && wanted(c));
    let (rows, texts): (Vec<_>, Vec<_>) = taken.iter().map(|c| describe(repo, c)).unzip();
    if !taken.is_empty() && !take {
        return Err(Error::new(
            "claimed",
            format!(
                "nothing was claimed: {}; do something else, or if nobody works on it any more, \
                 add --take",
                texts.join("; ")
            ),
        )
        .with(json!({ "claims": rows })));
    }
    claims = kept;
    for task in tasks {
        let mine = |c: &Claim| c.workspace == ws.name && same(task, &c.task);
        if !claims.iter().any(mine) {
            claims.push(Claim {
                task: task.trim().to_string(),
                workspace: ws.name.clone(),
                agent: ws.agent.clone(),
                since_unix: now(),
            });
        }
    }
    save(repo, &claims)?;
    let mut text = format!("claimed for {}: {}", ws.name, tasks.join(", "));
    for c in &taken {
        text += &format!("\ntaken from {}: {}", c.workspace, c.task);
    }
    report(
        json!({ "workspace": ws.name, "claimed": tasks, "taken_from": rows }),
        text,
    )
}

/// Give up some tasks of a workspace, or all of them if none are named.
pub fn release(repo: &Repo, ws: &Workspace, tasks: &[String]) -> Result<Report> {
    let _lock = repo.lock(LOCK)?;
    let (gone, kept): (Vec<_>, Vec<_>) = all(repo)?.into_iter().partition(|c| {
        c.workspace == ws.name && (tasks.is_empty() || tasks.iter().any(|t| same(t, &c.task)))
    });
    if !gone.is_empty() {
        save(repo, &kept)?;
    }
    let names: Vec<&str> = gone.iter().map(|c| c.task.as_str()).collect();
    let text = match names.is_empty() {
        true => format!("{} has no such claim", ws.name),
        false => format!("released: {}", names.join(", ")),
    };
    report(json!({ "workspace": ws.name, "released": names }), text)
}
