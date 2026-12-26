//! Saving work without being asked.

use crate::commands::{Report, in_parallel, report, short};
use crate::error::{Error, Result};
use crate::repo::{Checkpoint, Kind, MAIN, Repo, Workspace};
use serde_json::json;
use std::io::Write;
use std::time::{Duration, Instant};

/// Save one working tree, if anything changed.
pub fn save(repo: &Repo, ws: &Workspace) -> Result<Report> {
    let _lock = repo.lock(&ws.name)?;
    let (head, saved) = repo.save_as(ws, Kind::Watch)?;
    let text = if saved {
        format!("saved {}", short(&head.id))
    } else {
        format!("no changes since {}", short(&head.id))
    };
    report(json!({ "checkpoint": head, "saved": saved }), text)
}

/// Keep saving all workspaces and the main working tree until killed.
pub fn watch(repo: &Repo, interval: Duration, as_json: bool) -> Result<Report> {
    let _only = repo
        .try_lock("_watch")?
        .ok_or_else(|| Error::new("already_watching", "another fit watch is running here"))?;
    if !as_json {
        println!("watching {}", repo.root.display());
    }
    loop {
        let start = Instant::now();
        // Whatever goes wrong may be over by the next look. Giving up would
        // leave everybody unprotected without them knowing.
        let mut trees = repo.workspaces().unwrap_or_else(|e| {
            eprintln!("workspaces: not saved: {}", e.message);
            Vec::new()
        });
        match repo.main_tree() {
            Ok(main) => trees.extend(main),
            Err(e) => eprintln!("{MAIN}: not saved: {}", e.message),
        }
        let saved = in_parallel(&trees, |ws| Ok((ws.name.clone(), save_quietly(repo, ws))))?;
        for (name, result) in saved {
            let line = match (result, as_json) {
                (Ok(None), _) => continue,
                (Ok(Some(c)), true) => json!({ "workspace": name, "checkpoint": c }).to_string(),
                (Ok(Some(c)), false) => format!("{name}: saved {}", short(&c.id)),
                // One broken workspace must not leave the others unprotected.
                (Err(e), _) => {
                    eprintln!("{name}: not saved: {}", e.message);
                    continue;
                }
            };
            if writeln!(std::io::stdout(), "{line}").is_err() {
                return report(json!({}), ""); // nobody is listening any more
            }
        }
        // Looking takes time in big repositories; never keep a machine busy.
        std::thread::sleep(interval.max(start.elapsed() * 3));
    }
}

fn save_quietly(repo: &Repo, ws: &Workspace) -> Result<Option<Checkpoint>> {
    let _lock = repo.lock(&ws.name)?;
    if !ws.is_main() && (repo.find(&ws.name)?.is_none() || !ws.path.exists()) {
        return Ok(None); // dropped
    }
    let (head, saved) = repo.save_as(ws, Kind::Watch)?;
    Ok(saved.then_some(head))
}
