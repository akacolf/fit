//! Finding files and lines, as they are now or as they were in any commit.

use crate::commands::{Report, in_parallel, report};
use crate::error::{Error, Result};
use crate::git::{is_binary, oid};
use crate::history::Pattern;
use crate::index::IndexFile;
use crate::names;
use crate::repo::{Repo, Workspace};
use crate::store::Oid;
use serde_json::{Value, json};
use std::fs;

/// More than this only fills the context of whoever asked.
const MATCHES: usize = 200;
/// A line of generated code can be as long as a book.
const WIDTH: usize = 400;

struct Found {
    /// Where the files are on disk, unless they are those of a commit.
    top: Option<std::path::PathBuf>,
    /// Id and path. Of files on disk, the id can be that of an older version.
    files: Vec<(Oid, String)>,
}

/// What fit saves of the working tree we are in, unless git made it.
fn place(repo: &Repo) -> Result<Option<Workspace>> {
    match repo.current()? {
        None if repo.cwd_top == repo.root => repo.main_tree(),
        found => Ok(found),
    }
}

/// The names of all files there that are not ignored: in an index if possible, and in a tree.
fn names_in(repo: &Repo, ws: &Workspace) -> Result<(Option<IndexFile>, String)> {
    let _lock = repo.lock(&ws.name)?;
    // Only their names matter, so look at their times only if there are others.
    let index = repo.names_in(ws)?;
    if let Some(tree) = index.as_ref().and_then(IndexFile::tree) {
        return Ok((index, tree.to_string()));
    }
    let tree = repo.snapshot(ws)?;
    Ok((repo.saved_index(ws), tree))
}

/// The names in an index, one on each line. `None` if there are some that have to be written in
/// another way, or are in another order.
fn as_text(index: &IndexFile) -> Option<String> {
    // Once, as it can be long, and to make it longer again and again takes more than the rest.
    let length = index.entries().map(|entry| entry.path.len() + 1).sum();
    let mut text = Vec::with_capacity(length);
    let mut last: &[u8] = b"";
    for entry in index.entries() {
        if entry.path <= last || entry.path[0] == b'"' {
            return None;
        }
        last = entry.path;
        if entry.mode != 0o160000 {
            text.extend_from_slice(entry.path);
            text.push(b'\n');
        }
    }
    // All at once, which is much faster. No name can end in the middle of a letter and be
    // text together with the line break after it.
    String::from_utf8(text).ok()
}

/// The files at `paths`: those here that are not ignored, or those of a commit.
fn find(repo: &Repo, at: Option<&str>, paths: &[String]) -> Result<Found> {
    let here = repo.git_here();
    // The files of a commit are in its trees. Those here are in the index of the snapshot.
    let (mut index, mut top) = (None, None);
    let tree = match at {
        Some(rev) => here.commit_id(rev)?,
        None => match place(repo)? {
            Some(ws) => {
                top = Some(repo.cwd_top.clone());
                let (found, tree) = names_in(repo, &ws)?;
                index = found;
                tree
            }
            None => here.commit_id("HEAD")?,
        },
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
        let before = files.len();
        if let Some(index) = &index {
            let wanted = names::bytes(path);
            let below = |path: &[u8]| {
                let rest = path.strip_prefix(&*wanted);
                wanted.is_empty() || rest.is_some_and(|r| r.is_empty() || r[0] == b'/')
            };
            for entry in index.entries().filter(|e| below(e.path)) {
                // What is in a submodule is not here.
                if entry.mode != 0o160000 {
                    files.push((entry.id()?, names::shown(entry.path)));
                }
            }
        }
        // Without an index, or if it has nothing there, the tree says what to answer.
        if files.len() == before {
            let below = here.files_under(&tree, path)?;
            if below.is_empty() && !path.is_empty() {
                return Err(Error::new(
                    "unknown_file",
                    format!("there is nothing at {path}"),
                ));
            }
            for (mode, id, path) in below {
                if mode != "160000" {
                    files.push((oid(&id)?, path));
                }
            }
        }
    }
    files.sort_by(|a, b| a.1.cmp(&b.1));
    files.dedup();
    Ok(Found { top, files })
}

/// `as_json` says that the facts will be wanted, and not only the text.
pub fn files(repo: &Repo, at: Option<&str>, paths: &[String], as_json: bool) -> Result<Report> {
    // What is asked most is answered without a copy of every name.
    if !as_json
        && at.is_none()
        && paths.is_empty()
        && let Some(ws) = place(repo)?
        && let (Some(index), _) = names_in(repo, &ws)?
        && let Some(text) = as_text(&index)
    {
        return report(json!({}), text);
    }
    let found = find(repo, at, paths)?;
    let names: Vec<String> = found.files.into_iter().map(|(_, path)| path).collect();
    let text = names.join("\n");
    // Moved into it, as `json!` would make a copy of every name.
    let mut facts = json!({});
    facts["files"] = names.into();
    report(facts, text)
}

pub struct Grep {
    pub pattern: String,
    pub at: Option<String>,
    pub paths: Vec<String>,
    pub ignore_case: bool,
    /// Only say which files.
    pub names: bool,
    /// Only say how many lines in each file.
    pub count: bool,
    /// How many lines to show around each match.
    pub before: usize,
    pub after: usize,
}

/// The lines of one file that match, and those around them, by number.
struct Hits {
    path: String,
    count: usize,
    /// Number, whether it matches, and text.
    lines: Vec<(usize, bool, String)>,
}

/// What of a line to show.
fn shortened(line: &[u8]) -> String {
    let text = String::from_utf8_lossy(line);
    text.trim_end_matches('\r').chars().take(WIDTH).collect()
}

/// Find the matches in one file.
fn hits_in(path: &str, content: &[u8], pattern: &Pattern, args: &Grep) -> Hits {
    let mut lines: Vec<&[u8]> = content.split(|b| *b == b'\n').collect();
    // What follows the last line break is no line.
    if lines.last().is_some_and(|last| last.is_empty()) {
        lines.pop();
    }
    let mut hits = Hits {
        path: path.to_string(),
        count: 0,
        lines: Vec::new(),
    };
    // The first line that is not shown yet, and where the lines after a match end.
    let (mut next, mut until) = (0, 0);
    for (i, line) in lines.iter().enumerate() {
        let matches = pattern.matches(line);
        if matches {
            hits.count += 1;
            if args.names {
                break;
            }
        }
        // No more than this many matches are ever shown.
        if args.count || hits.count > MATCHES {
            continue;
        }
        if matches {
            let start = next.max(i.saturating_sub(args.before));
            for (number, before) in (start + 1..).zip(&lines[start..i]) {
                hits.lines.push((number, false, shortened(before)));
            }
            until = i.saturating_add(args.after);
        }
        if matches || (until > 0 && i <= until) {
            hits.lines.push((i + 1, matches, shortened(line)));
            next = i + 1;
        }
    }
    hits
}

pub fn grep(repo: &Repo, args: Grep) -> Result<Report> {
    // Not once for each file, but before any is read: it may be wrong.
    Pattern::extended(&args.pattern, args.ignore_case)?;
    let found = find(repo, args.at.as_deref(), &args.paths)?;
    let parts: Vec<&[(Oid, String)]> = found.files.chunks(64).collect();
    let all = in_parallel(&parts, |part| {
        let pattern = Pattern::extended(&args.pattern, args.ignore_case)?;
        let mut all = Vec::new();
        for (id, path) in *part {
            let content = match &found.top {
                // Absent on purpose, or a link to nowhere: then take what is saved.
                Some(top) => fs::read(top.join(names::path(path)))
                    .or_else(|_| repo.git.blob(&id.to_string()))?,
                None => repo.git.blob(&id.to_string())?,
            };
            if !pattern.may_match(&content) || is_binary(&content) {
                continue;
            }
            let hits = hits_in(path, &content, &pattern, &args);
            if hits.count > 0 {
                all.push(hits);
            }
        }
        Ok(all)
    })?;
    let all: Vec<Hits> = all.into_iter().flatten().collect();
    if args.names {
        let names: Vec<&str> = all.iter().map(|hits| hits.path.as_str()).collect();
        return report(json!({ "files": names }), names.join("\n"));
    }
    let count: usize = all.iter().map(|hits| hits.count).sum();
    if args.count {
        let rows: Vec<Value> = all
            .iter()
            .map(|hits| json!({ "path": hits.path, "count": hits.count }))
            .collect();
        let text: String = all
            .iter()
            .map(|hits| format!("{}:{}\n", hits.path, hits.count))
            .collect();
        return report(json!({ "files": rows, "count": count }), text);
    }

    let around = args.before > 0 || args.after > 0;
    let mut text = String::new();
    let mut rows: Vec<Value> = Vec::new();
    // The lines around matches fill the context just as matches do.
    let (mut shown, mut lines) = (0, 0);
    let mut last: Option<(&str, usize)> = None;
    'files: for hits in &all {
        for (line, matches, content) in &hits.lines {
            if lines == MATCHES {
                break 'files;
            }
            lines += 1;
            let path = hits.path.as_str();
            if around && last.is_some_and(|last| last != (path, line - 1)) {
                text += "--\n";
            }
            last = Some((path, *line));
            let mut row = json!({ "path": path, "line": line, "text": content });
            // As grep does it, so that matches can be told from what is around them.
            if *matches {
                shown += 1;
                text += &format!("{path}:{line}:{content}\n");
            } else {
                text += &format!("{path}-{line}-{content}\n");
            }
            if around {
                row["match"] = json!(matches);
            }
            rows.push(row);
        }
    }
    if count > shown {
        text += &format!(
            "({} more; name some paths, or add --names for just the files)\n",
            count - shown
        );
    }
    report(
        json!({ "matches": rows, "count": count, "truncated": count > shown }),
        text,
    )
}
