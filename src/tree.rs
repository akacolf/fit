//! Work on branches and working trees that is not about a workspace's changes: committing
//! in the main working tree, moving a branch back, and which directories are there.

use crate::commands::{Report, report, short};
use crate::error::{Error, Result};
use crate::git::{By, Expect, Git, text};
use crate::remote::{branch_or_default, default_branch};
use crate::repo::{Repo, SharedIndex, Workspace};
use crate::setup::{looks_secret, save_first};
use crate::signoff::SignOff;
use crate::store;
use crate::sys::OsStrExt;
use crate::{files, habits, hooks, inspect, sparse};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

/// Commit everything that changed in the main working tree.
pub fn commit(repo: &Repo, message: &str, signoff: SignOff, allow_secrets: bool) -> Result<Report> {
    if message.trim().is_empty() {
        return Err(Error::new("empty_message", "the commit message is empty"));
    }
    if let Some(ws) = repo.current()? {
        return Err(Error::new(
            "in_workspace",
            format!(
                "workspace '{}' delivers its work with: fit land -m <message>",
                ws.name
            ),
        ));
    }
    let dir = &repo.cwd_top;
    let here = Git::at(dir);
    let message = signoff.apply(&here, message)?;
    if let Some(what) = inspect::in_progress(&here)? {
        return Err(Error::new(
            "in_progress",
            format!("a {what} is in progress here; to give it up: fit abort"),
        ));
    }
    let branch = here.current_branch().ok_or_else(|| {
        Error::new(
            "no_branch",
            "no branch is checked out here; choose one with fit switch",
        )
    })?;
    let _lock = repo.lock_repo()?;
    // A repository can be without commits, and a branch too.
    let tip = repo.branch_tip(&branch).ok();
    let before = match &tip {
        Some(tip) => tip.clone(),
        None => here.empty_tree()?,
    };

    let shared = SharedIndex::take(dir)?;
    files::add_all(&shared.repo)?;
    let tree = shared
        .repo
        .index()?
        .write_tree_to(&shared.repo)?
        .to_string();
    let changed = here.changes(&before, &tree)?;
    if changed.is_empty() {
        return report(
            json!({ "created": false, "branch": branch, "commit": tip }),
            "nothing to commit",
        );
    }
    let secrets: Vec<&String> = changed
        .iter()
        .filter(|(how, path)| how == "A" && looks_secret(path))
        .map(|(_, path)| path)
        .collect();
    if !secrets.is_empty() && !allow_secrets {
        let list: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
        return Err(Error::new(
            "likely_secrets",
            format!(
                "nothing was committed, as these may hold keys or passwords: {}; list them in \
                 .gitignore, or add --allow-secrets",
                list.join(", ")
            ),
        )
        .with(json!({ "files": secrets })));
    }
    // Hooks look at the index, and some of them change it.
    shared.repo.index()?.write()?;
    shared.finish()?;
    let r = here.open()?;
    let proposal = hooks::Proposal {
        verb: "committed",
        index: None,
        main: dir,
    };
    let message = proposal.check(&r, &message)?;
    if message.trim().is_empty() {
        return Err(Error::new("empty_message", "a hook emptied the message"));
    }
    let mut index = r.index()?;
    index.read(true)?;
    let tree = index.write_tree_to(&r)?.to_string();
    let parents: Vec<&str> = tip.as_deref().into_iter().collect();
    let id = here.commit_tree(&tree, &parents, &message, By::User)?;
    let expected = tip.as_deref().map_or(Expect::Missing, Expect::Id);
    here.update_ref(&format!("refs/heads/{branch}"), &id, expected)?;
    hooks::tell_later(dir, "post-commit", &[]);
    let names: Vec<String> = here
        .changes(&before, &id)?
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    report(
        json!({ "created": true, "branch": branch, "commit": id, "files": names }),
        format!(
            "committed {} to {branch}: {}",
            short(&id),
            crate::names::count(names.len() as u64, "file")
        ),
    )
}

/// Move a branch to another commit, and the files where it is checked out.
pub fn reset(repo: &Repo, cwd: &Path, to: &str, branch: Option<String>) -> Result<Report> {
    let branch = match branch {
        Some(branch) => branch,
        None => default_branch(repo, cwd, "say which with --branch <branch>")?,
    };
    let new = Git::at(&repo.cwd_top).commit_id(to)?;
    let saved = save_first(repo)?;
    let _lock = repo.lock_repo()?;
    let old = repo.branch_tip(&branch)?;
    let left = repo.git.count_ahead(&new, &old)?;
    if old != new {
        repo.advance_branch(&branch, &old, &new)?;
    }
    let without = match left {
        0 => String::new(),
        _ => format!(", without {} it had", crate::names::count(left, "commit")),
    };
    report(
        json!({
            "branch": branch, "from": old, "commit": new, "commits_left": left, "saved": saved,
        }),
        format!(
            "{branch} is at {} now{without}\n  to reverse this: fit reset {} --branch {branch}",
            short(&new),
            short(&old)
        ),
    )
}

/// Where a branch has been, the newest first. Also finds commits that no branch has now.
pub fn moves(repo: &Repo, cwd: &Path, branch: Option<String>, limit: usize) -> Result<Report> {
    let branch = branch_or_default(repo, cwd, branch)?;
    let rows = repo.git.with(|r| {
        let log = r.reflog(&format!("refs/heads/{branch}"))?;
        let mut rows = Vec::new();
        for entry in log.iter().take(limit) {
            let id = entry.id_new();
            let commit = r.find_commit(id).ok();
            let subject = commit.as_ref().map(|c| {
                let message = text(c.message_bytes());
                message.lines().next().unwrap_or_default().to_string()
            });
            rows.push(json!({
                "commit": id.to_string(),
                "from": Some(entry.id_old()).filter(|id| !id.is_zero()).map(|id| id.to_string()),
                "moved_unix": entry.committer().when().seconds(),
                "by": entry.message_bytes().map(text),
                "subject": subject,
            }));
        }
        Ok(rows)
    })?;
    let mut shown = String::new();
    for row in &rows {
        shown += &format!(
            "{}  {}\n",
            short(row["commit"].as_str().unwrap_or_default()),
            row["subject"].as_str().unwrap_or("(gone)")
        );
    }
    if rows.is_empty() {
        shown = format!("nothing is known about where {branch} has been");
    }
    report(json!({ "branch": branch, "moves": rows }), shown)
}

/// Give up a merge or the like that git, or another program, began here.
pub fn abort(repo: &Repo) -> Result<Report> {
    let here = Git::at(&repo.cwd_top);
    let Some(what) = inspect::in_progress(&here)? else {
        return Err(Error::new(
            "nothing_in_progress",
            "no merge, rebase, cherry-pick or revert is in progress here",
        ));
    };
    let saved = save_first(repo)?;
    let _lock = repo.lock_repo()?;
    let r = here.open()?;
    let mut stashed = None;
    let read = |name: &str| {
        ["rebase-merge", "rebase-apply"].iter().find_map(|dir| {
            let text = fs::read_to_string(r.path().join(dir).join(name)).ok()?;
            Some(text.trim().to_string()).filter(|t| !t.is_empty())
        })
    };
    let commit = match read("orig-head") {
        Some(start) if what == "rebase" => {
            stashed = read("autostash");
            // Until a rebase is done, the branch stays where it was.
            match read("head-name").filter(|name| name.starts_with("refs/heads/")) {
                Some(branch) => r.set_head(&branch)?,
                None => r.set_head_detached(crate::git::oid(&start)?)?,
            }
            start
        }
        _ => match before_picks(&r)?.filter(|_| what != "merge") {
            Some(start) => start,
            None => here.commit_id("HEAD")?,
        },
    };
    if what == "rebase" {
        let target = r.find_object(crate::git::oid(&commit)?, None)?;
        r.reset(&target, store::ResetType::Hard, None)?;
    } else {
        take_back(&r, &commit, saved.is_some())?;
    }
    r.cleanup_state()?;
    // libgit2 does not find these where git has them in a linked working tree.
    for name in ["CHERRY_PICK_HEAD", "REVERT_HEAD"] {
        match fs::remove_file(r.path().join(name)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    let mut shown = format!("gave up the {what}; back at {}", short(&commit));
    if saved.is_some() {
        shown += "\n  to get back what was here: fit undo --main";
    }
    if let Some(id) = &stashed {
        shown += &format!("\n  git had put edits aside before the rebase; they are in {id}");
    }
    report(
        json!({ "aborted": what, "commit": commit, "saved": saved, "put_aside": stashed }),
        shown,
    )
}

/// Where a row of cherry-picks or reverts began, if there is one that was not finished.
fn before_picks(r: &store::Repository) -> Result<Option<String>> {
    let read = |name: &str| {
        let text = fs::read_to_string(r.path().join("sequencer").join(name)).ok()?;
        crate::git::oid(text.trim()).ok()
    };
    let head = r.head()?.peel_to_commit()?.id();
    // Like git, do not go back over commits that something else made meanwhile.
    let safe = read("abort-safety") == Some(head);
    Ok(read("head").filter(|_| safe).map(|id| id.to_string()))
}

/// Go back to `target`, changing only the files that a merge changed. Edits to others were
/// there before it, and like git's `reset --merge` this keeps them.
fn take_back(r: &store::Repository, commit: &str, saved: bool) -> Result<()> {
    let target = r.find_object(crate::git::oid(commit)?, None)?;
    let tree = target.peel_to_tree()?;
    let index = r.index()?;
    let paths = |diff: store::Diff| -> Vec<PathBuf> {
        let found = diff.deltas().filter_map(|d| {
            let path = d.new_file().path_bytes().or(d.old_file().path_bytes())?;
            Some(PathBuf::from(OsStr::from_bytes(path)))
        });
        found.collect()
    };
    let merged: BTreeSet<PathBuf> = paths(r.diff_tree_to_index(Some(&tree), Some(&index), None)?)
        .into_iter()
        .collect();
    // A file in conflict holds nothing but the merge, but others can have been edited since.
    let edited: Vec<String> = paths(r.diff_index_to_workdir(Some(&index), None)?)
        .into_iter()
        .filter(|path| merged.contains(path) && index.get_path(path, 0).is_some())
        .map(|path| path.display().to_string())
        .collect();
    if !saved && !edited.is_empty() {
        return Err(Error::new(
            "target_busy",
            format!(
                "nothing was changed: these have edits that are not saved: {}",
                edited.join(", ")
            ),
        )
        .with(json!({ "files": edited })));
    }
    drop(index);
    r.reset(&target, store::ResetType::Mixed, None)?;
    let top = r.workdir().unwrap_or(r.path());
    let mut there = Vec::new();
    for path in merged {
        if tree.get_path(&path).is_ok() {
            there.push(path);
        } else {
            files::remove_file(top, &path)?;
        }
    }
    files::bring(r, &there)
}

pub struct Only {
    pub add: Vec<String>,
    pub remove: Vec<String>,
    pub all: bool,
}

/// Choose which directories a workspace has. Files with changes stay in any case.
pub fn only(repo: &Repo, ws: &Workspace, args: Only) -> Result<Report> {
    if ws.is_main() {
        return Err(Error::new(
            "bad_arguments",
            "the main working tree has all directories; this is for workspaces",
        ));
    }
    let _lock = repo.lock(&ws.name)?;
    let (head, _) = repo.autosave(ws)?;
    let mut ws = ws.clone();
    let tidy = |dir: &String| {
        dir.trim_start_matches("./")
            .trim_end_matches('/')
            .to_string()
    };
    let mut dirs = ws.only.clone();
    for dir in args.remove.iter().map(tidy) {
        let Some(at) = dirs.iter().position(|d| *d == dir) else {
            return Err(Error::new(
                "unknown_directory",
                format!(
                    "{dir} is not among the chosen directories: {}",
                    dirs.join(", ")
                ),
            ));
        };
        dirs.remove(at);
    }
    for dir in &args.add {
        let dir = crate::commands::check_only(repo, &head.meta.base, dir)?;
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    if args.all {
        dirs.clear();
    } else if dirs.is_empty() && !ws.only.is_empty() {
        return Err(Error::new(
            "bad_arguments",
            "that would leave no directory; for all of them, use --all",
        ));
    }
    if dirs != ws.only {
        let own = Git::at(&ws.path).open()?;
        if dirs.is_empty() {
            sparse::everything(&own)?;
        } else {
            sparse::choose(&own, &dirs)?;
        }
        let shared = SharedIndex::take(&ws.path)?;
        files::follow_choice(&shared.repo)?;
        shared.finish()?;
        ws.only = dirs.clone();
        repo.save(&ws)?;
        // The index for checkpoints has to agree.
        repo.snapshot(&ws)?;
    }
    let shown = if dirs.is_empty() {
        format!("'{}' has all directories", ws.name)
    } else {
        format!("'{}' has only: {}", ws.name, dirs.join(", "))
    };
    let dirs = if dirs.is_empty() {
        Value::Null
    } else {
        json!(dirs)
    };
    report(json!({ "workspace": ws.name, "only": dirs }), shown)
}

/// Commands of git, those that fit replaces and those that it does not.
pub const GIT_COMMANDS: &[&str] = &[
    "add",
    "am",
    "annotate",
    "apply",
    "archive",
    "bisect",
    "blame",
    "branch",
    "bundle",
    "cat-file",
    "check-attr",
    "check-ignore",
    "check-mailmap",
    "check-ref-format",
    "checkout",
    "checkout-index",
    "cherry",
    "cherry-pick",
    "clean",
    "clone",
    "commit",
    "commit-tree",
    "config",
    "count-objects",
    "credential",
    "describe",
    "diff",
    "diff-files",
    "diff-index",
    "diff-tree",
    "difftool",
    "fast-export",
    "fast-import",
    "fetch",
    "fetch-pack",
    "filter-branch",
    "filter-repo",
    "for-each-ref",
    "format-patch",
    "fsck",
    "gc",
    "grep",
    "hash-object",
    "help",
    "init",
    "init-db",
    "interpret-trailers",
    "lfs",
    "log",
    "ls-files",
    "ls-remote",
    "ls-tree",
    "maintenance",
    "merge",
    "merge-file",
    "merge-tree",
    "mergetool",
    "mktag",
    "mktree",
    "mv",
    "name-rev",
    "notes",
    "pack-objects",
    "pack-refs",
    "patch-id",
    "prune",
    "prune-packed",
    "pull",
    "push",
    "range-diff",
    "read-tree",
    "rebase",
    "reflog",
    "remote",
    "repack",
    "replace",
    "request-pull",
    "rerere",
    "reset",
    "restore",
    "rev-list",
    "rev-parse",
    "revert",
    "rm",
    "shortlog",
    "show",
    "show-branch",
    "show-ref",
    "sparse-checkout",
    "stage",
    "stash",
    "status",
    "submodule",
    "subtree",
    "switch",
    "symbolic-ref",
    "tag",
    "unpack-objects",
    "update-index",
    "update-ref",
    "var",
    "verify-commit",
    "verify-pack",
    "verify-tag",
    "version",
    "whatchanged",
    "worktree",
    "write-tree",
];

/// What fit has for a command of git.
pub enum Known {
    Use(&'static str),
    /// It is one of git, and fit has nothing that does the same.
    Nothing,
    NotGit,
}

pub fn instead_of(name: &str) -> Known {
    Known::Use(match name {
        "add" | "stash" => "fit checkpoint",
        "am" | "apply" => "the patch program, then fit checkpoint",
        "bisect" => "fit bisect",
        "blame" | "annotate" => "fit why <file>:<line>, or <file>:<first>-<last>",
        "branch" => "fit branch",
        "cat-file" => "fit show <commit>:<path>, with --output <file> for binary files",
        "checkout" => "fit switch or fit restore",
        "cherry-pick" => "fit pick",
        "clone" => "fit clone",
        "commit" => "fit land in a workspace, or fit commit in the main working tree",
        "config" => "fit config",
        "diff" => "fit diff",
        "fetch" => "fit fetch",
        "gc" | "repack" | "maintenance" => "fit gc",
        "grep" => "fit grep",
        "init" => "fit init",
        "log" | "rev-list" | "shortlog" => "fit history",
        "ls-files" | "ls-tree" => "fit files",
        "merge-base" => "fit base <commit> <commit>",
        "merge" => "fit merge, or fit abort to give one up",
        "pull" => "fit pull",
        "push" => "fit push, with --replacing <commit> instead of --force-with-lease",
        "rebase" => "fit sync, or fit abort to give one up",
        "reflog" => "fit moves",
        "remote" | "ls-remote" => "fit remote and fit fetch",
        "reset" => "fit reset for a branch, or fit undo for files",
        "restore" => "fit restore",
        "revert" => "fit revert",
        "rev-parse" => "fit show <commit>",
        "show" => "fit show",
        "sparse-checkout" => "fit only",
        "status" => "fit status",
        "switch" => "fit switch",
        "tag" | "describe" => "fit tag",
        "worktree" => "fit spawn, fit list or fit drop",
        "stage" => "fit checkpoint",
        "rm" | "mv" => "the programs rm and mv",
        "clean" => "fit undo, which also takes back new files, but not ignored ones",
        "format-patch" => "fit show <commit> --all, or fit diff --all",
        "difftool" => "fit diff",
        "mergetool" => "fit conflicts",
        "whatchanged" | "cherry" => "fit history",
        "for-each-ref" | "show-ref" | "show-branch" => "fit branch or fit tag",
        "symbolic-ref" => "fit status",
        "update-ref" => "fit reset, or fit branch for a new one",
        "prune" | "pack-refs" | "pack-objects" | "prune-packed" => "fit gc",
        "request-pull" => "fit pr open",
        "check-ref-format" => "fit branch, which refuses bad names",
        "init-db" => "fit init",
        "help" => "fit --help",
        "version" => "fit --version",
        // Of GitHub's `gh`.
        "workflow" => "fit run list, or fit run start <workflow>",
        _ if GIT_COMMANDS.contains(&name) => return Known::Nothing,
        _ => return Known::NotGit,
    })
}

/// The fit command for something people know from git.
pub fn instead_of_git(args: &[String]) -> Error {
    let mut rest = args.iter();
    let mut name = "";
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            // Options of git itself that have a value.
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => drop(rest.next()),
            _ if arg.starts_with('-') => {}
            _ => {
                name = arg;
                break;
            }
        }
    }
    let use_ = match instead_of(name) {
        Known::Use(use_) => Some(use_),
        Known::Nothing => None,
        Known::NotGit => Some("one of the commands in fit --help"),
    };
    let what = use_.map_or("fit has no command for this".into(), |use_| {
        format!("use {use_}")
    });
    let rest: Vec<String> = rest.cloned().collect();
    let more = habits::about_any(name, &rest).map_or(String::new(), |more| format!("; {more}"));
    Error::new(
        "no_git",
        format!("fit does not run git any more, so nothing was done; {what}{more}"),
    )
    .with(json!({ "use": use_ }))
}
