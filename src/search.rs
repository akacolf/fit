//! Finding files and lines, as they are now or as they were in any commit.

use crate::commands::{Report, in_parallel, report};
use crate::error::{Error, Result};
use crate::git::{Git, is_binary};
use crate::history::Pattern;
use crate::names;
use crate::repo::Repo;
use serde_json::{Value, json};
use std::fs;

/// More than this only fills the context of whoever asked.
const MATCHES: usize = 200;
/// A line of generated code can be as long as a book.
const WIDTH: usize = 400;

struct Found {
    /// Where the files are on disk, unless they are those of a commit.
    top: Option<std::path::PathBuf>,
    /// Id and path.
    files: Vec<(String, String)>,
}

/// The files at `paths`: those here that are not ignored, or those of a commit.
fn find(repo: &Repo, at: Option<&str>, paths: &[String]) -> Result<Found> {
    let here = Git::at(&repo.cwd_top);
    let (tree, top) = match at {
        Some(rev) => (here.commit_id(rev)?, None),
        None => {
            let ws = match repo.current()? {
                Some(ws) => Some(ws),
                None if repo.cwd_top == repo.root => repo.main_tree()?,
                None => None,
            };
            match ws {
                Some(ws) => {
                    let _lock = repo.lock(&ws.name)?;
                    (repo.snapshot(&ws)?, Some(repo.cwd_top.clone()))
                }
                None => (here.commit_id("HEAD")?, None),
            }
        }
    };
    let mut files = Vec::new();
    let everything = [String::new()];
    let places = if paths.is_empty() {
        &everything[..]
    } else {
        paths
    };
    for path in places {
        let path = match path.trim_start_matches("./").trim_end_matches('/') {
            "." => "",
            path => path,
        };
        let below = here.files_under(&tree, path)?;
        if below.is_empty() && !path.is_empty() {
            return Err(Error::new(
                "unknown_file",
                format!("there is nothing at {path}"),
            ));
        }
        // What is in a submodule is not here.
        let below = below.into_iter().filter(|(mode, ..)| mode != "160000");
        files.extend(below.map(|(_, id, path)| (id, path)));
    }
    files.sort_by(|a, b| a.1.cmp(&b.1));
    files.dedup();
    Ok(Found { top, files })
}

pub fn files(repo: &Repo, at: Option<&str>, paths: &[String]) -> Result<Report> {
    let found = find(repo, at, paths)?;
    let names: Vec<String> = found.files.into_iter().map(|(_, path)| path).collect();
    report(json!({ "files": names }), names.join("\n"))
}

pub struct Grep {
    pub pattern: String,
    pub at: Option<String>,
    pub paths: Vec<String>,
    pub ignore_case: bool,
    /// Only say which files.
    pub names: bool,
}

pub fn grep(repo: &Repo, args: Grep) -> Result<Report> {
    // Not once for each file, but before any is read: it may be wrong.
    Pattern::extended(&args.pattern, args.ignore_case)?;
    let found = find(repo, args.at.as_deref(), &args.paths)?;
    let parts: Vec<&[(String, String)]> = found.files.chunks(64).collect();
    let all = in_parallel(&parts, |part| {
        let pattern = Pattern::extended(&args.pattern, args.ignore_case)?;
        let mut hits = Vec::new();
        for (id, path) in *part {
            let content = match &found.top {
                // Absent on purpose, or a link to nowhere: then take what is saved.
                Some(top) => {
                    fs::read(top.join(names::path(path))).or_else(|_| repo.git.blob(id))?
                }
                None => repo.git.blob(id)?,
            };
            if is_binary(&content) {
                continue;
            }
            for (i, line) in content.split(|b| *b == b'\n').enumerate() {
                if pattern.matches(line) {
                    let text = String::from_utf8_lossy(line);
                    let text = text.trim_end_matches('\r');
                    let short: String = text.chars().take(WIDTH).collect();
                    hits.push((path.clone(), i + 1, short));
                    if args.names {
                        break;
                    }
                }
            }
        }
        Ok(hits)
    })?;
    let all: Vec<_> = all.into_iter().flatten().collect();
    let count = all.len();
    if args.names {
        let names: Vec<&str> = all.iter().map(|(path, ..)| path.as_str()).collect();
        return report(json!({ "files": names }), names.join("\n"));
    }
    let shown = &all[..count.min(MATCHES)];
    let mut text: String = shown
        .iter()
        .map(|(path, line, text)| format!("{path}:{line}:{text}\n"))
        .collect();
    if count > MATCHES {
        text += &format!(
            "({} more; name some paths, or add --names for just the files)\n",
            count - MATCHES
        );
    }
    let rows: Vec<Value> = shown
        .iter()
        .map(|(path, line, text)| json!({ "path": path, "line": line, "text": text }))
        .collect();
    report(
        json!({ "matches": rows, "count": count, "truncated": count > MATCHES }),
        text,
    )
}
