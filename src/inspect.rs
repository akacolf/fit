//! Looking at the repository: where you are, and what is in its history.

use crate::commands::{Report, report, short};
use crate::error::{Error, Result};
use crate::git::{Git, split_nul};
use crate::limit;
use crate::remote::{branch_or_default, distance};
use crate::repo::Repo;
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

pub fn status(repo: &Repo) -> Result<Report> {
    if let Some(ws) = repo.current()? {
        let _lock = repo.lock(&ws.name)?;
        let head = repo.head(&ws)?;
        let tree = repo.snapshot(&ws)?;
        let rows = as_rows(&repo.git.changes(&head.meta.base, &tree)?);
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
            if unsaved { ", unsaved edits" } else { "" }
        );
        text += &remote.text(&ws.target);
        text += &list_changes(&rows);
        if rows.is_empty() {
            text += "nothing to land\n";
        }
        return report(
            json!({
                "workspace": ws.name, "branch": ws.target, "base": head.meta.base,
                "head": head.id, "behind": behind, "unsaved": unsaved, "remote": remote.json(),
                "changes": rows, "in_progress": null,
            }),
            text,
        );
    }

    let here = Git::at(&repo.cwd_top);
    let branch = here.current_branch();
    let head = here.commit_id("HEAD").ok();
    let out = here.output(&[
        "status",
        "--porcelain",
        "-z",
        "--untracked-files=all",
        "--no-renames",
    ])?;
    if !out.status.success() {
        return Err(Error::new(
            "git_failed",
            crate::git::text(&out.stderr).to_string(),
        ));
    }
    let changes: Vec<(String, String)> = split_nul(&out.stdout)
        .iter()
        .filter_map(|line| {
            let (code, path) = (line.get(..2)?, line.get(3..)?);
            let status = match code {
                "DD" | "AA" => "U",
                _ if code.contains('U') => "U",
                "??" => "A",
                _ if code.contains('D') => "D",
                _ if code.contains('A') => "A",
                _ if code.contains('T') => "T",
                _ => "M",
            };
            Some((status.to_string(), path.to_string()))
        })
        .collect();
    let rows = as_rows(&changes);
    let busy = in_progress(&here)?;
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
        text += &format!("a {what} is in progress: finish it, or run: fit git {what} --abort\n");
    }
    text += &list_changes(&rows);
    if rows.is_empty() {
        text += "no changes\n";
    }
    report(
        json!({
            "workspace": null, "branch": branch, "head": head, "remote": remote,
            "changes": rows, "in_progress": busy,
        }),
        text,
    )
}

/// What git was told to do here and has not finished.
fn in_progress(git: &Git) -> Result<Option<&'static str>> {
    for (name, what) in [
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase"),
    ] {
        let path = git.run(&["rev-parse", "--path-format=absolute", "--git-path", name])?;
        if Path::new(&path).exists() {
            return Ok(Some(what));
        }
    }
    Ok(None)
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

/// Read commits with `git log`, given its arguments.
fn read_commits(git: &Git, args: &[&str]) -> Result<Vec<Value>> {
    let format = "--format=%H%x1f%P%x1f%an%x1f%ae%x1f%cn%x1f%ce%x1f%at%x1f%ct%x1f%B";
    let mut all = vec!["log", "-z", "--no-show-signature", format];
    all.extend(args);
    let out = git.run(&all)?;
    Ok(out
        .split('\0')
        .filter_map(|record| {
            let f: Vec<&str> = record.splitn(9, '\u{1f}').collect();
            let [id, parents, an, ae, cn, ce, at, ct, message] = f[..] else {
                return None;
            };
            let parents: Vec<&str> = parents.split_whitespace().collect();
            Some(json!({
                "id": id,
                "parents": parents,
                "author": { "name": an, "email": ae },
                "committer": { "name": cn, "email": ce },
                "authored_unix": at.parse::<i64>().ok(),
                "committed_unix": ct.parse::<i64>().ok(),
                "message": message.trim_end(),
            }))
        })
        .collect())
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

pub fn history(repo: &Repo, cwd: &Path, args: History) -> Result<Report> {
    let here = Git::at(&repo.cwd_top);
    let range = match args.range {
        Some(range) => range,
        None => match branch_or_default(repo, cwd, None) {
            Ok(branch) => repo.branch_tip(&branch)?,
            Err(_) => here.commit_id("HEAD")?,
        },
    };
    not_an_option(&range)?;
    let mut options = vec![format!("--max-count={}", args.limit)];
    for (name, value) in [
        ("author", args.author),
        ("grep", args.grep),
        ("since", args.since),
        ("until", args.until),
    ] {
        options.extend(value.map(|v| format!("--{name}={v}")));
    }
    let mut all: Vec<&str> = options.iter().map(String::as_str).collect();
    all.extend([range.as_str(), "--"]);
    all.extend(args.paths.iter().map(String::as_str));
    let commits = read_commits(&here, &all)?;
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
    let text = if text.is_empty() {
        "no such commits".into()
    } else {
        text
    };
    report(json!({ "range": range, "commits": commits }), text)
}

/// The part of a patch to show, without files that would make it too long unless `all`
/// of it was asked for, and what was left out. `options` are those that
/// `git diff-tree` made it with.
fn short_patch(
    git: &Git,
    patch: &str,
    all: bool,
    options: &[&str],
    named: &[String],
) -> Result<(String, Vec<Value>)> {
    if all || !limit::is_long(patch) {
        return Ok((patch.to_string(), Vec::new()));
    }
    let mut args = vec!["diff-tree", "-r", "-M", "--name-status", "-z"];
    args.extend(options);
    let out = git.output(&args)?;
    if !out.status.success() {
        return Err(Error::new("git_failed", crate::git::text(&out.stderr)));
    }
    let mut fields = split_nul(&out.stdout).into_iter();
    let mut changes = Vec::new();
    while let (Some(status), Some(mut path)) = (fields.next(), fields.next()) {
        // Renamed: the old name comes first.
        if status.starts_with(['R', 'C']) {
            path = fields.next().unwrap_or(path);
        }
        changes.push((status, path));
    }
    Ok(limit::patch(patch, &changes, named))
}

/// A commit with its changes or, as `<commit>:<path>`, a file or directory in it.
pub fn show(repo: &Repo, what: &str, all: bool) -> Result<Report> {
    let here = Git::at(&repo.cwd_top);
    not_an_option(what)?;
    // A search such as `HEAD^{/fix: x}` or `:/text` has a colon of its own.
    if what.contains(':') && here.commit_id(what).is_err() {
        let braces = what.rfind('}').map_or(0, |end| end + 1);
        let (rev, path) = what[braces..]
            .split_once(':')
            .map(|(rest, path)| (&what[..braces + rest.len()], path))
            .filter(|(rev, _)| !rev.is_empty())
            .ok_or_else(|| Error::new("unknown_revision", format!("no such commit: {what}")))?;
        return show_file(&here, rev, path.trim_end_matches('/'));
    }
    let id = here.commit_id(what)?;
    let mut commit = read_commits(&here, &["-1", &id, "--"])?
        .pop()
        .ok_or_else(|| Error::new("git_failed", "git log gave no answer"))?;
    // A merge is shown as what it brought to the branch.
    let before = here.tree_before(&id)?;
    let patch = here.run(&["diff-tree", "-r", "-p", "-M", "--no-ext-diff", &before, &id])?;
    commit["files"] = as_rows(&here.changes(&before, &id)?).into();
    let (kept, omitted) = short_patch(&here, &patch, all, &[&before, &id], &[])?;
    let shown = if limit::limits_text() {
        limit::marked(&kept, &omitted)
    } else {
        patch
    };
    commit["patch"] = kept.into();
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
    let mut facts = json!({ "commit": commit });
    limit::note(
        &mut facts,
        omitted,
        "the patch leaves out long files: run fit show <commit>:<path> for the \
         full contents of one, or add --all for the whole patch",
    );
    report(facts, text)
}

fn show_file(git: &Git, rev: &str, path: &str) -> Result<Report> {
    let commit = git.commit_id(rev)?;
    let missing = || {
        Error::new(
            "unknown_file",
            format!("{path} is not in {rev} (give its path from the top)"),
        )
    };
    let entry = if path.is_empty() {
        Some(("040000".to_string(), git.tree_of(&commit)?))
    } else {
        git.entry(&commit, path)?
    };
    let (mode, id) = entry.ok_or_else(missing)?;
    if mode == "040000" {
        let out = git.output(&["ls-tree", "--name-only", "-z", &id])?;
        let names = split_nul(&out.stdout);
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
        format!("(binary; to write it to a file: fit git cat-file blob {id} > <file>)")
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
    pub all: bool,
}

/// `place` is the working tree to compare, if two commits are not given.
pub fn diff(
    repo: &Repo,
    place: impl FnOnce() -> Result<crate::repo::Workspace>,
    args: Diff,
) -> Result<Report> {
    let here = Git::at(&repo.cwd_top);
    let from = match &args.from {
        Some(rev) => Some(here.commit_id(rev)?),
        None => None,
    };
    let (base, new) = match (from, &args.to) {
        (Some(from), Some(to)) => (from, here.commit_id(to)?),
        (from, _) => {
            let ws = place()?;
            let _lock = repo.lock(&ws.name)?;
            let head = repo.head(&ws)?;
            let base = match from {
                Some(from) => from,
                None if ws.is_main() => repo.git.commit_id("HEAD")?,
                None => head.meta.base,
            };
            (base, repo.snapshot(&ws)?)
        }
    };
    let limited = |options: &[&'static str]| {
        let mut all = vec!["diff-tree", "-r"];
        all.extend(options);
        all.extend([base.as_str(), new.as_str(), "--"]);
        all.extend(args.paths.iter().map(String::as_str));
        repo.git.output(&all)
    };
    let files = if args.paths.is_empty() {
        repo.git.changed_files(&base, &new)?
    } else {
        split_nul(&limited(&["--name-only", "--no-renames", "-z"])?.stdout)
    };
    let form = if args.stat { "--stat" } else { "-p" };
    let out = limited(&[form, "-M", "--no-ext-diff"])?;
    if !out.status.success() {
        return Err(Error::new("git_failed", crate::git::text(&out.stderr)));
    }
    let mut shown = crate::git::text(&out.stdout);
    let mut facts = json!({ "base": base, "files": files });
    if args.stat {
        facts["stat"] = shown.clone().into();
    } else {
        let mut options = vec![base.as_str(), new.as_str(), "--"];
        options.extend(args.paths.iter().map(String::as_str));
        // A directory does not name the files in it.
        let named = args
            .paths
            .iter()
            .map(|p| p.trim_start_matches("./").to_string());
        let named: Vec<String> = named.collect();
        let (kept, omitted) = short_patch(&repo.git, &shown, args.all, &options, &named)?;
        if limit::limits_text() {
            shown = limit::marked(&kept, &omitted);
        }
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
