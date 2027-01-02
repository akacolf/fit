//! Looking at the repository: where you are, and what is in its history.

use crate::claims;
use crate::commands::{Report, report, short};
use crate::error::{Error, Result};
use crate::files;
use crate::git::{Git, letters, patch};
use crate::habits;
use crate::history;
use crate::index::IndexFile;
use crate::limit;
use crate::listings::Listings;
use crate::names;
use crate::remote::{branch_or_default, distance};
use crate::repo::{MAIN, Repo, Workspace, workspace_name};
use crate::rewritten::Start;
use crate::store;
use serde_json::{Value, json};
use std::path::Path;

fn as_rows(changes: &[(String, String)]) -> Vec<Value> {
    changes
        .iter()
        .map(|(status, path)| {
            let status = match status.as_str() {
                "A" | "??" => "added",
                "D" => "deleted",
                "T" => "type_changed",
                "U" => "unmerged",
                _ => "modified",
            };
            json!({ "path": path, "status": status })
        })
        .collect()
}

/// Only the paths, to print one on each line for use in other commands.
fn names_of(changes: Vec<(String, String)>) -> Vec<String> {
    changes.into_iter().map(|(_, path)| path).collect()
}

fn list_changes(rows: &[Value]) -> String {
    rows.iter()
        .map(|row| {
            format!(
                "  {:<13}{}\n",
                row["status"].as_str().unwrap_or_default(),
                row["path"].as_str().unwrap_or_default()
            )
        })
        .collect()
}

/// Of a workspace, or else of the working tree we are in.
pub fn status(repo: &Repo, ws: Option<Workspace>) -> Result<Report> {
    if let Some(ws) = ws {
        let _lock = repo.lock(&ws.name)?;
        let head = repo.head(&ws)?;
        let tree = repo.look(&ws)?;
        let start = Start::now(repo, &ws, &head)?;
        let rows = as_rows(&repo.git_for(&ws).changes(&start.from, &tree)?);
        let tip = repo.branch_tip(&ws.target).ok();
        let behind = match &tip {
            Some(tip) => Some(repo.git.count_ahead(&head.meta.base, tip)?),
            None => None,
        };
        let remote = distance(repo, &ws.target)?;
        let unsaved = tree != head.tree;
        let mut text = format!(
            "workspace {}, lands on {} ({} behind{})\n",
            ws.name,
            ws.target,
            behind.map_or("?".into(), |n| n.to_string()),
            if unsaved {
                ", edited since the last checkpoint"
            } else {
                ""
            }
        );
        text += &remote.text(&ws.target);
        text += &list_changes(&rows);
        if rows.is_empty() {
            text += "nothing to land\n";
        }
        if start.is_rewritten() {
            text += &format!("{}\n", start.text().trim_start());
        }
        return report(
            json!({
                "workspace": ws.name, "branch": ws.target, "base": head.meta.base,
                "head": head.id, "behind": behind, "unsaved": unsaved, "remote": remote.json(),
                "changes": rows, "in_progress": null, "rewritten": start.json(),
            }),
            text,
        );
    }

    let here = repo.git_here();
    let branch = here.current_branch();
    let head = here.commit_id("HEAD").ok();
    // Of a working tree that git made, fit keeps nothing.
    let is_root = repo.cwd_top == repo.root;
    let listings = is_root.then(|| repo.listings(MAIN, &repo.root)).flatten();
    let changes = here.with(|r| uncommitted(r, listings))?;
    let rows = as_rows(&changes);
    let busy = in_progress(here)?;
    let mut text = match &branch {
        Some(branch) => format!("on {branch}\n"),
        None => "HEAD is detached\n".to_string(),
    };
    let mut remote = Value::Null;
    if let (Some(branch), Some(_)) = (&branch, &head) {
        let found = distance(repo, branch)?;
        text += &found.text(branch);
        remote = found.json();
    }
    if let Some(what) = busy {
        text += &format!("a {what} is in progress: finish it with git, or give it up: fit abort\n");
    }
    text += &list_changes(&rows);
    if rows.is_empty() {
        text += "no changes\n";
    }
    let recent = recent(here, head.as_deref())?;
    if !recent.is_empty() {
        text += "newest commits:\n";
    }
    for commit in &recent {
        let id = commit["id"].as_str().unwrap_or_default();
        text += &format!("  {}  {}\n", short(id), subject(commit));
    }
    let (workspaces, lines) = who_is_here(repo)?;
    text += &lines;
    report(
        json!({
            "workspace": null, "branch": branch, "head": head, "remote": remote,
            "changes": rows, "in_progress": busy, "recent": recent, "workspaces": workspaces,
        }),
        text,
    )
}

/// How many commits and workspaces `status` names. It is to say where one is, not everything.
const RECENT: usize = 3;
const WORKSPACES: usize = 10;

fn recent(here: &Git, head: Option<&str>) -> Result<Vec<Value>> {
    let Some(head) = head else {
        return Ok(Vec::new());
    };
    let wanted = history::Wanted {
        limit: RECENT,
        paths: Vec::new(),
        author: None,
        grep: None,
        since: None,
        until: None,
    };
    here.with(|r| {
        let found = history::find(r, head, &wanted)?;
        let row = |id: &store::Oid| {
            let commit = history::describe(r, &id.to_string())?;
            Ok(json!({ "id": commit["id"], "message": commit["message"] }))
        };
        found.iter().map(row).collect()
    })
}

/// The workspaces and what they claim. Unlike `list`, this does not look at their files, which
/// takes longer.
fn who_is_here(repo: &Repo) -> Result<(Vec<Value>, String)> {
    let all = repo.workspaces()?;
    if all.is_empty() {
        return Ok((Vec::new(), String::new()));
    }
    let claims = claims::all(repo)?;
    let mut text = "workspaces:\n".to_string();
    let mut rows = Vec::new();
    for (i, ws) in all.iter().enumerate() {
        let of_this = claims.iter().filter(|c| c.workspace == ws.name);
        let claimed: Vec<&str> = of_this.map(|c| c.task.as_str()).collect();
        if i < WORKSPACES {
            text += &format!("  {}, lands on {}", ws.name, ws.target);
            if !claimed.is_empty() {
                text += &format!("  (claimed: {})", claimed.join(", "));
            }
            text.push('\n');
        }
        rows.push(json!({ "name": ws.name, "target": ws.target, "claims": claimed }));
    }
    if all.len() > WORKSPACES {
        text += &format!("  and {} more: fit list\n", all.len() - WORKSPACES);
    }
    Ok((rows, text))
}

/// The files that differ from the newest commit, each with a letter for how.
fn uncommitted(r: &store::Repository, listings: Option<Listings>) -> Result<Vec<(String, String)>> {
    let file = r.path().join("index");
    // To compare the index with the newest commit, libgit2 reads every directory of it. If
    // the index itself says that it holds the very tree of that commit, leave that out.
    let clean_index = || {
        let tree = r.head().and_then(|head| head.peel_to_tree()).ok()?;
        let index = IndexFile::read(&file, r.object_format())?;
        (index.tree() == Some(tree.id())).then_some(index)
    };
    if let (Some(index), Some(top)) = (clean_index(), r.workdir()) {
        // Then only the files can differ, and libgit2 has to look at just those that may.
        let how = files::Look::Closely(index.stamp);
        let ignored = |path: &Path| Ok(r.is_path_ignored(path)?);
        let places = index.scan(top, how, listings, ignored)?;
        let plain = match &places {
            Some(places) => plain_states(r, top, &index, places, ignored)?,
            None => None,
        };
        // The one we have may do without its index now.
        let again = || Git::at(top).open();
        let found = match plain {
            Some(found) => found,
            None => {
                let again = again()?;
                let index = files::index_of(&again)?;
                let places = places.map(files::Suspects::all);
                let show = store::StatusShow::Workdir;
                states(&again, &index, show, places.as_deref())?
            }
        };
        // Someone may have staged something in the meantime.
        if clean_index().is_some() {
            return Ok(found);
        }
        let again = again()?;
        let index = files::index_of(&again)?;
        return states(&again, &index, store::StatusShow::IndexAndWorkdir, None);
    }
    let index = files::index_of(r)?;
    states(r, &index, store::StatusShow::IndexAndWorkdir, None)
}

/// `states` at some places, without having libgit2 read the index. `None` if it has to.
fn plain_states(
    r: &store::Repository,
    top: &Path,
    index: &IndexFile,
    places: &files::Suspects,
    ignored: impl Fn(&Path) -> Result<bool>,
) -> Result<Option<Vec<(String, String)>>> {
    let Some(found) = places.by_file(top, ignored)? else {
        return Ok(None);
    };
    if !found.changed.is_empty() {
        // It would read all of it for attributes that are not on disk, but these all are.
        r.set_index(&mut store::Index::new()?)?;
    }
    // A file that only has a new time is left to libgit2, which notes that.
    let edited = |path: &Vec<u8>| index.is_edited(r, top, path) == Some(true);
    if !found.changed.iter().all(edited) || !found.gone.iter().all(|path| index.has_file(path)) {
        return Ok(None);
    }
    let named = |letter: &'static str| {
        move |path: &Vec<u8>| (letter.to_string(), crate::names::shown(path))
    };
    let mut all: Vec<_> = found.changed.iter().map(named("M")).collect();
    all.extend(found.new.iter().map(named("A")));
    all.extend(found.gone.iter().map(named("D")));
    all.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(Some(all))
}

/// What libgit2 finds at some places, or anywhere.
fn states(
    r: &store::Repository,
    index: &store::Index,
    show: store::StatusShow,
    places: Option<&[Vec<u8>]>,
) -> Result<Vec<(String, String)>> {
    let mut options = store::StatusOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .update_index(crate::access::scratch().is_none())
        .show(show);
    if let Some(places) = places {
        if places.is_empty() {
            return Ok(Vec::new()); // naming nothing would mean everything
        }
        options.disable_pathspec_match(true);
        for path in places {
            options.pathspec(path.as_slice())?;
        }
    }
    let mut all: Vec<_> = r
        .statuses(Some(&mut options))?
        .iter()
        .filter_map(|entry| {
            use crate::store::Status as S;
            let s = entry.status();
            let any = |of: S| s.intersects(of);
            if s == S::WT_DELETED && files::left_out(index, entry.path_bytes()) {
                return None;
            }
            // Staged, and gone again: the commit never had it.
            if s == S::INDEX_NEW | S::WT_DELETED {
                return None;
            }
            let letter = if any(S::CONFLICTED) {
                "U"
            } else if any(S::WT_DELETED | S::INDEX_DELETED) && !any(S::WT_NEW) {
                "D"
            } else if any(S::INDEX_NEW) || s == S::WT_NEW {
                "A"
            } else if any(S::WT_TYPECHANGE | S::INDEX_TYPECHANGE) {
                "T"
            } else if s.is_empty() || any(S::IGNORED) {
                return None;
            } else {
                "M"
            };
            let path = crate::names::shown(entry.path_bytes());
            Some((letter.to_string(), path))
        })
        .collect();
    all.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(all)
}

/// What git was told to do here and has not finished.
pub fn in_progress(git: &Git) -> Result<Option<&'static str>> {
    git.with(|r| {
        Ok([
            ("MERGE_HEAD", "merge"),
            ("CHERRY_PICK_HEAD", "cherry-pick"),
            ("REVERT_HEAD", "revert"),
            ("rebase-merge", "rebase"),
            ("rebase-apply", "rebase"),
        ]
        .into_iter()
        .find(|(name, _)| r.path().join(name).exists())
        .map(|(_, what)| what))
    })
}

/// Take the paths out of what was typed where up to `most` commits can come first, as in
/// `git diff main src`. What is both a commit and a path is a commit, as before.
pub fn without_paths(
    repo: &Repo,
    mut typed: Vec<String>,
    most: usize,
    paths: &mut Vec<String>,
) -> Result<Vec<String>> {
    let is_rev = |given: &str| -> Result<bool> {
        Ok(repo.git_here().commit_id(given).is_ok() || repo.instead_of_commit(given)?.is_some())
    };
    let is_path =
        |given: &str| std::fs::symlink_metadata(repo.cwd_top.join(names::path(given))).is_ok();
    let mut revs = 0;
    // What is neither is left where a commit can be, to say that there is none.
    while revs < most.min(typed.len()) && (is_rev(&typed[revs])? || !is_path(&typed[revs])) {
        revs += 1;
    }
    let after = typed.split_off(revs);
    for given in &after {
        // Else it would seem that nothing changed there. A path can also be one of the past.
        if !is_path(given) && is_rev(given)? {
            let why = match most {
                0 => format!("one commit at a time: fit show {given}"),
                _ => format!("'{given}' is a commit, but only paths can follow here"),
            };
            return Err(Error::new("bad_arguments", why));
        }
    }
    paths.extend(after);
    Ok(typed)
}

pub struct History {
    pub range: Option<String>,
    pub limit: usize,
    pub paths: Vec<String>,
    pub author: Option<String>,
    pub grep: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
}

fn subject(commit: &Value) -> &str {
    let message = commit["message"].as_str().unwrap_or_default();
    message.lines().next().unwrap_or_default()
}

fn not_an_option(rev: &str) -> Result<()> {
    if rev.starts_with('-') {
        return Err(Error::new(
            "unknown_revision",
            format!("not a commit: {rev}"),
        ));
    }
    Ok(())
}

/// Put the branch that a workspace lands on where a range names the workspace.
fn with_targets(repo: &Repo, range: &str) -> Result<(String, Vec<Workspace>)> {
    let mut named = Vec::new();
    // A search such as `:/a..b` is not a range.
    if range.starts_with(":/") {
        return Ok((range.into(), named));
    }
    let mut end = |rev: &str| match repo.instead_of_commit(rev)? {
        Some(ws) => {
            let tip = repo.branch_tip(&ws.target)?;
            named.push(ws);
            Ok::<_, Error>(tip)
        }
        None => Ok(rev.to_string()),
    };
    for dots in ["...", ".."] {
        if let Some((from, to)) = range.split_once(dots) {
            let range = format!("{}{dots}{}", end(from)?, end(to)?);
            return Ok((range, named));
        }
    }
    Ok((end(range)?, named))
}

pub fn history(repo: &Repo, cwd: &Path, args: History) -> Result<Report> {
    let here = repo.git_here();
    let range = match args.range {
        Some(range) => range,
        None => match branch_or_default(repo, cwd, None) {
            // As `branch_tip`, but without opening the main working tree as well.
            Ok(branch) => here.commit_id(&format!("refs/heads/{branch}"))?,
            Err(_) => here.commit_id("HEAD")?,
        },
    };
    not_an_option(&range)?;
    let (commits_of, named) = with_targets(repo, &range)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let read = |text: Option<String>| text.map(|t| history::date(&t, now)).transpose();
    let wanted = history::Wanted {
        limit: args.limit,
        paths: args.paths,
        author: args.author,
        grep: args.grep,
        since: read(args.since)?,
        until: read(args.until)?,
    };
    let commits = here.with(|r| {
        history::find(r, &commits_of, &wanted)?
            .iter()
            .map(|id| history::describe(r, &id.to_string()))
            .collect::<Result<Vec<_>>>()
    });
    let commits = match commits {
        // Of a range, either end can be the one that is wrong.
        Err(e) if !range.contains("..") => return Err(habits::not_a_commit(repo, e, &range)),
        found => found?,
    };
    let text: String = commits
        .iter()
        .map(|c| {
            format!(
                "{}  {}  ({})\n",
                short(c["id"].as_str().unwrap_or_default()),
                subject(c),
                c["author"]["name"].as_str().unwrap_or_default()
            )
        })
        .collect();
    let mut text = if text.is_empty() {
        "no such commits\n".into()
    } else {
        text
    };
    let mut facts = json!({ "range": range, "commits": commits });
    for ws in &named {
        text += &format!(
            "(workspace {0} lands on {1}; for its checkpoints: fit log {0})\n",
            ws.name, ws.target
        );
    }
    if !named.is_empty() {
        let row = |ws: &Workspace| json!({ "workspace": ws.name, "target": ws.target });
        facts["workspaces"] = named.iter().map(row).collect();
    }
    report(facts, text)
}

/// Where two lines of history parted. Prints nothing but the id, to use in other commands.
pub fn base(
    repo: &Repo,
    cwd: &Path,
    one: &str,
    other: Option<String>,
    all: bool,
) -> Result<Report> {
    let here = Git::at(&repo.cwd_top);
    not_an_option(one)?;
    let other = branch_or_default(repo, cwd, other)?;
    not_an_option(&other)?;
    let ids = [here.commit_id(one)?, here.commit_id(&other)?];
    let bases = here.merge_bases(&ids[0], &ids[1])?;
    let Some(newest) = bases.first() else {
        let hint = if here.is_shallow()? {
            " in this shallow clone; to get the rest of the history: fit fetch --unshallow"
        } else {
            ""
        };
        return Err(Error::new(
            "unrelated_histories",
            format!("{one} and {other} have no commit in common{hint}"),
        )
        .with(json!({ "commits": ids })));
    };
    let text = if all {
        bases.join("\n")
    } else {
        newest.clone()
    };
    report(
        json!({ "commit": newest, "all": bases, "commits": ids }),
        text,
    )
}

/// A patch between two trees or commits, and the part of it to show: without files that
/// would make it too long, unless `all` of it was asked for. Also says what was left out.
/// `stored` says that both are in the repository, and not only in memory.
fn patches(
    git: &Git,
    (from, to): (&str, &str),
    all: bool,
    paths: &[String],
    named: &[String],
    stored: bool,
) -> Result<(String, String, Vec<Value>)> {
    let shortened = |whole: String, letters: &dyn Fn() -> Result<Vec<(String, String)>>| {
        if all || !limit::is_long(&whole) {
            return Ok((whole.clone(), whole, Vec::new()));
        }
        let (kept, omitted) = limit::patch(&whole, &letters()?, named);
        Ok((whole, kept, omitted))
    };
    if paths.is_empty()
        && stored
        && let Some((whole, letters)) = git.quick_patch(from, to)?
    {
        return shortened(whole, &|| Ok(letters.clone()));
    }
    git.with(files::spare_index)?;
    git.compare(from, to, paths, true, |diff| {
        shortened(patch(diff)?, &|| letters(diff))
    })
}

/// The commit and the path in `<commit>:<path>`. A search such as `HEAD^{/fix: x}` or
/// `:/text` has a colon of its own, and a path can have braces.
fn split_file(what: &str) -> Option<(&str, &str)> {
    let mut from = 0;
    loop {
        let colon = from + what[from..].find(':')?;
        let braces = ["^{", "@{"].iter().filter_map(|b| what[from..].find(b));
        match braces.min().map(|at| from + at) {
            Some(open) if open < colon => from = open + what[open..].find('}')? + 1,
            _ => return (colon > 0).then(|| (&what[..colon], &what[colon + 1..])),
        }
    }
}

/// Say that a commit lacks a file, and which one had it last.
fn not_there(git: &Git, rev: &str, commit: &str, path: &str) -> Error {
    let last = git.with(|r| history::last_with(r, commit, path));
    let last = last.ok().flatten();
    let how = match &last {
        Some(commit) => format!(
            "; the last commit with it: fit show {}:{path}",
            short(commit)
        ),
        None => " (give its path from the top)".into(),
    };
    let why = format!("{path} is not in {rev}{how}");
    Error::new("unknown_file", why).with(json!({ "last_commit": last }))
}

/// Write a file as it was in a commit to `output`, whatever it contains.
pub fn write_file(repo: &Repo, cwd: &Path, what: &str, output: &Path) -> Result<Report> {
    let bad = |why: &str| Error::new("bad_arguments", why);
    let (rev, path) = split_file(what)
        .filter(|(_, path)| !path.is_empty())
        .ok_or_else(|| bad("--output is for one file: fit show <commit>:<path> --output <file>"))?;
    not_an_option(rev)?;
    let git = Git::at(&repo.cwd_top);
    let commit = git
        .commit_id(rev)
        .map_err(|e| habits::not_a_commit(repo, e, rev))?;
    let id = match git.entry(&commit, path)? {
        Some((mode, id)) if mode.starts_with("10") || mode == "120000" => id,
        Some(_) => return Err(bad(&format!("{path} is not a file"))),
        None => {
            return Err(not_there(&git, rev, &commit, path));
        }
    };
    let content = git.blob(&id)?;
    let to = cwd.join(output);
    let file = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(&to);
    file.and_then(|mut file| std::io::Write::write_all(&mut file, &content))
        .map_err(|e| Error::new("not_written", format!("{}: {e}", to.display())))?;
    report(
        json!({ "commit": commit, "path": path, "output": to, "bytes": content.len() }),
        format!("wrote {} bytes to {}", content.len(), to.display()),
    )
}

/// What of a commit to show.
pub struct Part {
    /// Only what changed at these, unless there are none.
    pub paths: Vec<String>,
    /// Only count the lines.
    pub stat: bool,
    /// Only list the files.
    pub name_only: bool,
    pub all: bool,
}

/// A commit with its changes or, as `<commit>:<path>`, a file or directory in it.
pub fn show(repo: &Repo, what: &str, part: Part) -> Result<Report> {
    let Part {
        paths,
        stat,
        name_only,
        all,
    } = part;
    let here = repo.git_here();
    not_an_option(what)?;
    if what.contains(':') && here.commit_id(what).is_err() {
        let (rev, path) = split_file(what)
            .ok_or_else(|| Error::new("unknown_revision", format!("no such commit: {what}")))?;
        if stat || name_only || !paths.is_empty() {
            return Err(Error::new(
                "bad_arguments",
                format!(
                    "--stat, --name-only and --path are about the changes of a commit: fit show {rev}"
                ),
            ));
        }
        return show_file(repo, rev, path.trim_end_matches('/'));
    }
    let id = here
        .commit_id(what)
        .map_err(|e| habits::not_a_commit(repo, e, what))?;
    let mut commit = here.with(|r| history::describe(r, &id))?;
    // A merge is shown as what it brought to the branch.
    let before = here.tree_before(&id)?;
    let files = here.compare(&before, &id, &paths, false, letters)?;
    let nothing = files.is_empty() && !paths.is_empty();
    commit["files"] = as_rows(&files).into();
    if name_only {
        return report(json!({ "commit": commit }), names_of(files).join("\n"));
    }
    let mut omitted = Vec::new();
    let shown;
    if stat {
        shown = here.compare(&before, &id, &paths, true, crate::git::stat)?;
        commit["stat"] = shown.clone().into();
    } else {
        let (patch, kept, left_out) = patches(here, (&before, &id), all, &paths, &paths, true)?;
        omitted = left_out;
        shown = if limit::limits_text() {
            limit::marked(&kept, &omitted)
        } else {
            patch
        };
        commit["patch"] = kept.into();
    }
    let landing = repo.checkpoint(&Repo::landed_ref(&id)).ok();
    commit["landing"] = json!(landing);

    let person = |who: &Value| {
        format!(
            "{} <{}>",
            who["name"].as_str().unwrap_or_default(),
            who["email"].as_str().unwrap_or_default()
        )
    };
    let mut text = format!("commit {id}\nauthor {}\n", person(&commit["author"]));
    if let Some(landing) = landing {
        text += &format!("landed from workspace {}", landing.meta.workspace);
        if let Some(agent) = landing.meta.agent {
            text += &format!(" by {agent}");
        }
        text.push('\n');
    }
    text += &format!(
        "\n{}\n\n{shown}",
        commit["message"].as_str().unwrap_or_default()
    );
    if nothing {
        text += &format!(
            "(it changed nothing at {}; for a file as it was then: fit show {what}:<path>)\n",
            paths.join(", ")
        );
    }
    let mut facts = json!({ "commit": commit });
    limit::note(
        &mut facts,
        omitted,
        "the patch leaves out long files: run fit show <commit>:<path> for the \
         full contents of one, or add --all for the whole patch",
    );
    report(facts, text)
}

fn show_file(repo: &Repo, rev: &str, path: &str) -> Result<Report> {
    let git = repo.git_here();
    let commit = git
        .commit_id(rev)
        .map_err(|e| habits::not_a_commit(repo, e, rev))?;
    let missing = || not_there(git, rev, &commit, path);
    let entry = if path.is_empty() {
        Some(("040000".to_string(), git.tree_of(&commit)?))
    } else {
        git.entry(&commit, path)?
    };
    let (mode, id) = entry.ok_or_else(missing)?;
    if mode == "040000" {
        let names = git.names_in(&id)?;
        let text = names.join("\n");
        return report(
            json!({ "commit": commit, "path": path, "mode": mode, "entries": names }),
            text,
        );
    }
    if mode == "160000" {
        return report(
            json!({ "commit": commit, "path": path, "mode": mode, "submodule_commit": id }),
            format!("submodule at {id}"),
        );
    }
    let content = String::from_utf8(git.blob(&id)?)
        .ok()
        .filter(|text| !text.contains('\0'));
    let text = content.clone().unwrap_or_else(|| {
        format!("(binary; to write it to a file: fit show {rev}:{path} --output <file>)")
    });
    report(
        json!({
            "commit": commit, "path": path, "mode": mode,
            "binary": content.is_none(), "content": content,
        }),
        text,
    )
}

pub struct Diff {
    pub from: Option<String>,
    pub to: Option<String>,
    pub paths: Vec<String>,
    pub stat: bool,
    pub name_only: bool,
    pub all: bool,
}

/// Say so if `rev` was taken for a commit, but is also a workspace with work that the
/// commit lacks. `instead` shows that work.
fn also_a_workspace(repo: &Repo, rev: &str, instead: &str) -> Option<String> {
    let name = workspace_name(rev).ok()?;
    if !repo.has_workspace(&name) || repo.git_here().commit_id(rev).is_err() {
        return None;
    }
    let ws = repo.find(&name).ok()??;
    // It can be busy for long, as with tests, and this is not worth the wait.
    let has = match repo.try_lock(&ws.name).ok()? {
        Some(_lock) => {
            let base = repo.git.tree_of(&repo.head(&ws).ok()?.meta.base).ok()?;
            if repo.snapshot(&ws).ok()? == base {
                return None;
            }
            "has"
        }
        None => "may have",
    };
    Some(format!(
        "'{rev}' was taken for the branch or commit; the workspace {name} {has} changes that did \
         not land: {instead}"
    ))
}

/// `place` is the working tree to compare, if two commits are not given.
pub fn diff(repo: &Repo, place: impl FnOnce() -> Result<Workspace>, args: Diff) -> Result<Report> {
    let here = repo.git_here();
    // Of a workspace, the files as they are now.
    let state = |rev: &str| {
        if let Some(ws) = repo.instead_of_commit(rev)? {
            let _lock = repo.lock(&ws.name)?;
            repo.head(&ws)?; // finishes a move that was interrupted
            return repo.snapshot(&ws);
        }
        here.commit_id(rev)
            .map_err(|e| habits::not_a_commit(repo, e, rev))
    };
    let from = match &args.from {
        Some(rev) => Some(state(rev)?),
        None => None,
    };
    let (mut place_name, mut own) = (None, None);
    let mut git = &repo.git;
    let (base, new) = match (from, &args.to) {
        (Some(from), Some(to)) => (from, state(to)?),
        (from, _) => {
            let ws = place()?;
            let _lock = repo.lock(&ws.name)?;
            let head = repo.head(&ws)?;
            let base = match from {
                Some(from) => from,
                None if ws.is_main() => repo.git.commit_id("HEAD")?,
                None => {
                    let start = Start::now(repo, &ws, &head)?;
                    own = Some(start.from);
                    head.meta.base
                }
            };
            let new = repo.look(&ws)?;
            git = repo.git_for(&ws);
            place_name = Some(ws.name);
            (base, new)
        }
    };
    let mut notes = Vec::new();
    match (&args.from, &args.to) {
        (Some(from), Some(to)) => {
            for (rev, other) in [(from, to), (to, from)] {
                let instead = format!("fit diff {other} -w {rev}");
                notes.extend(also_a_workspace(repo, rev, &instead));
            }
        }
        // Its own files are what is compared with the branch.
        (Some(from), None) if place_name.as_ref() != Some(from) => {
            notes.extend(also_a_workspace(repo, from, &format!("fit diff -w {from}")));
        }
        _ => {}
    }
    // What a workspace did itself can be more than what differs from its base.
    let ends = (own.as_deref().unwrap_or(&base), new.as_str());
    if args.stat || !args.paths.is_empty() {
        git.with(files::spare_index)?;
    }
    let files = match args.paths.is_empty() {
        true => git.changes(ends.0, ends.1)?,
        false => git.compare(ends.0, ends.1, &args.paths, false, letters)?,
    };
    let files = names_of(files);
    let mut facts = json!({ "base": base, "files": &files });
    if !notes.is_empty() {
        facts["notes"] = notes.into();
    }
    let shown;
    if args.name_only {
        shown = files.join("\n");
    } else if args.stat {
        shown = git.compare(ends.0, ends.1, &args.paths, true, crate::git::stat)?;
        facts["stat"] = shown.clone().into();
    } else {
        // A directory does not name the files in it.
        let named = args
            .paths
            .iter()
            .map(|p| p.trim_start_matches("./").to_string());
        let named: Vec<String> = named.collect();
        let stored = args.from.is_some() && args.to.is_some();
        let (whole, kept, omitted) = patches(git, ends, args.all, &args.paths, &named, stored)?;
        shown = if limit::limits_text() {
            limit::marked(&kept, &omitted)
        } else {
            whole
        };
        facts["patch"] = kept.into();
        limit::note(
            &mut facts,
            omitted,
            "the patch leaves out long files: add --path <file> for all of one, \
             or --all for everything",
        );
    }
    report(facts, shown)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// What `status` finds, after a look at the likely places only, after one that leaves out
    /// directories that are remembered, and after one everywhere.
    pub fn all_ways(r: &store::Repository) -> [Vec<(String, String)>; 3] {
        let index = files::index_of(r).unwrap();
        // Without this, both would look everywhere.
        assert!(files::staged_tree(&r.path().join("index")).is_some());
        let everywhere = states(r, &index, store::StatusShow::IndexAndWorkdir, None);
        let listings = Listings::eager(r.path().join("listings"), r.workdir().unwrap());
        // Each may leave its repository without an index.
        let fresh = || Git::at(r.workdir().unwrap()).open().unwrap();
        let [none, some] = [None, listings].map(|l| uncommitted(&fresh(), l).unwrap());
        [none, some, everywhere.unwrap()]
    }
}
