//! Who works on what, so that no two agents do the same task.
//!
//! A task is any text that agents agree on, such as an issue number. A claim is held by a
//! workspace and goes away with it. It never runs out by itself: a test run or a long thought
//! looks the same as a dead agent from here. Whoever finds a task taken is told when the
//! holder last saved anything, and may take it over.

use crate::commands::{Report, report};
use crate::env::{self, now};
use crate::error::{Error, Result};
use crate::repo::{Repo, Workspace, dropped_meanwhile, read_state, write_state};
use crate::tune;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::ErrorKind;

const LOCK: &str = "_claims";

#[derive(Serialize, Deserialize, Clone)]
pub struct Claim {
    pub task: String,
    pub workspace: String,
    agent: Option<String>,
    since_unix: u64,
}

/// The claims of all workspaces that are still there.
pub fn all(repo: &Repo) -> Result<Vec<Claim>> {
    let file = repo.state.join("claims.json");
    let mut all: Vec<Claim> = match crate::sys::read(&file) {
        Ok(bytes) => {
            let advice = "to begin with no claims, remove it, and have everyone claim again";
            read_state(&file, &bytes, advice)?
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    all.retain(|c| repo.has_workspace(&c.workspace));
    Ok(all)
}

/// The caller holds the lock.
fn save(repo: &Repo, claims: &[Claim]) -> Result<()> {
    write_state(&repo.state.join("claims.json"), &claims)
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

/// A claim with what tells whether someone still works on it. `active` is when they last did
/// something, if we have looked closely.
fn describe(repo: &Repo, c: &Claim, active: Option<u64>) -> (Value, String) {
    // Without the lock of that workspace, which may be busy.
    let last = repo.checkpoint(&Repo::ws_ref(&c.workspace));
    let last = last.map_or(c.since_unix, |h| h.meta.created_unix.max(c.since_unix));
    let last = last.max(active.unwrap_or(0));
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
    let (rows, texts): (Vec<_>, Vec<_>) =
        all(repo)?.iter().map(|c| describe(repo, c, None)).unzip();
    let text = match rows.is_empty() {
        true => "nothing is claimed; in a workspace: fit claim <task>".into(),
        false => texts.join("\n"),
    };
    report(json!({ "claims": rows }), text)
}

/// When to claim what someone else has.
#[derive(Clone, Copy, PartialEq)]
pub enum Take {
    Never,
    Always,
    /// If they have done nothing for this many seconds.
    Idle(u64),
}

/// When the holders of these tasks last did something.
fn activity(repo: &Repo, ws: &Workspace, tasks: &[String]) -> Result<HashMap<String, u64>> {
    let mut found = HashMap::new();
    for c in all(repo)? {
        if c.workspace != ws.name
            && tasks.iter().any(|t| same(t, &c.task))
            && let Some(holder) = repo.find(&c.workspace)?
        {
            let last = env::last_active(repo, &holder)?;
            found.insert(c.workspace, last.max(c.since_unix));
        }
    }
    Ok(found)
}

/// Claim all of the tasks for a workspace, or none if someone else has one of them.
pub fn claim(repo: &Repo, ws: &Workspace, tasks: &[String], take: Take) -> Result<Report> {
    if tasks.iter().any(|t| t.trim().is_empty()) {
        return Err(Error::new("bad_arguments", "a task needs a name"));
    }
    // Before the lock on claims, which `drop` takes while it holds that of a workspace.
    let active = match take {
        Take::Idle(_) => activity(repo, ws, tasks)?,
        _ => HashMap::new(),
    };
    let _lock = repo.lock(LOCK)?;
    if !repo.has_workspace(&ws.name) {
        return Err(dropped_meanwhile(&ws.name));
    }
    let mut claims = all(repo)?;
    let wanted = |c: &Claim| tasks.iter().any(|t| same(t, &c.task));
    let (taken, kept): (Vec<_>, Vec<_>) = claims
        .into_iter()
        .partition(|c| c.workspace != ws.name && wanted(c));
    let (rows, texts): (Vec<_>, Vec<_>) = taken
        .iter()
        .map(|c| describe(repo, c, active.get(&c.workspace).copied()))
        .unzip();
    let may_take = |c: &Claim| match take {
        Take::Never => false,
        Take::Always => true,
        // Whoever claimed it since we looked is not idle.
        Take::Idle(secs) => active
            .get(&c.workspace)
            .is_some_and(|last| (*last).max(c.since_unix) + secs <= now()),
    };
    if !taken.iter().all(may_take) {
        let hint = match take {
            Take::Idle(secs) => format!("not idle for {} minutes yet", secs / 60),
            _ => "or if nobody works on it any more, add --take, or --take --idle <minutes> to \
                  let fit judge"
                .into(),
        };
        return Err(Error::new(
            "claimed",
            format!(
                "nothing was claimed: {}; do something else, {hint}",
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
    // Good to know, but no reason to fail.
    let contested = tune::contested(repo, ws).unwrap_or_default();
    let mut text = format!("claimed for {}: {}", ws.name, tasks.join(", "));
    for c in &taken {
        text += &format!("\ntaken from {}: {}", c.workspace, c.task);
    }
    for c in &contested {
        text += &format!(
            "\n{} is often in conflict, and being changed in {}: stay out of it if you can",
            c.file,
            c.workspaces.join(", ")
        );
    }
    report(
        json!({
            "workspace": ws.name, "claimed": tasks, "taken_from": rows, "contested": contested,
        }),
        text,
    )
}

/// Release all that a workspace has as it goes away with `forget`, and let it claim nothing in
/// between: the next one of this name would have it.
pub fn forget_with(repo: &Repo, name: &str, forget: impl FnOnce() -> Result<()>) -> Result<()> {
    let _lock = repo.lock(LOCK)?;
    let mut claims = all(repo)?;
    let before = claims.len();
    claims.retain(|c| c.workspace != name);
    if claims.len() != before {
        save(repo, &claims)?;
    }
    forget()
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
