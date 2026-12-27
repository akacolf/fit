//! Starting repositories, their settings and remotes, and a way to all of git.

use crate::commands::{Report, report, short};
use crate::error::{Error, Result};
use crate::git::{Git, text};
use crate::repo::{Kind, Repo};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

/// Make `dir` a repository that fit can work with, which takes a first commit.
pub fn init(cwd: &Path, dir: Option<&Path>, branch: &str, message: &str) -> Result<Report> {
    let dir = dir.map_or(cwd.to_path_buf(), |d| cwd.join(d));
    fs::create_dir_all(&dir)?;
    let dir = fs::canonicalize(dir)?;
    let git = Git::at(&dir);
    if let Ok(top) = git.run(&["rev-parse", "--show-toplevel"])
        && fs::canonicalize(&top)? != dir
    {
        return Err(Error::new(
            "inside_repo",
            format!(
                "{} is inside the repository {top}; to nest them anyway: fit git init",
                dir.display()
            ),
        ));
    }
    if git.commit_id("HEAD").is_ok() {
        return report(
            json!({ "path": dir, "created": false }),
            format!("{} already is a repository with commits", dir.display()),
        );
    }
    if !git.succeeds(&["rev-parse", "--git-dir"])? {
        git.run(&["init", "--quiet", "-b", branch])?;
    }
    git.run(&["add", "-A"])?;
    git.run(&["commit", "--quiet", "--allow-empty", "-m", message])?;
    let git = Git::at(&dir);
    let commit = git.commit_id("HEAD")?;
    let files = git.files_under(&commit, "")?.len();
    let branch = git.current_branch();
    report(
        json!({
            "path": dir, "created": true, "branch": branch, "commit": commit, "files": files,
        }),
        format!(
            "created a repository at {} with {files} files in its first commit",
            dir.display()
        ),
    )
}

pub struct Clone {
    pub url: String,
    pub dir: Option<String>,
    pub branch: Option<String>,
    pub depth: Option<u32>,
}

pub fn clone(cwd: &Path, args: Clone) -> Result<Report> {
    let dir = match args.dir {
        Some(dir) => dir,
        None => directory_for(&args.url)
            .ok_or_else(|| Error::new("bad_arguments", "say which directory to clone into"))?,
    };
    let mut all = vec!["clone".to_string(), "--quiet".into()];
    all.extend(args.branch.map(|b| format!("--branch={b}")));
    all.extend(args.depth.map(|d| format!("--depth={d}")));
    all.extend(["--".into(), args.url.clone(), dir.clone()]);
    let all: Vec<&str> = all.iter().map(String::as_str).collect();
    Git::at(cwd).remote(&all)?;
    let path = fs::canonicalize(cwd.join(dir))?;
    let git = Git::at(&path);
    let commit = git.commit_id("HEAD").ok();
    let mut shown = format!("cloned into {}", path.display());
    if commit.is_none() {
        shown += "\n  it has no commits yet; to make the first one, run fit init there";
    }
    report(
        json!({ "path": path, "branch": git.current_branch(), "commit": commit }),
        shown,
    )
}

fn directory_for(url: &str) -> Option<String> {
    let url = url.trim_end_matches('/');
    let name = url.rsplit(['/', ':']).next()?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    (!name.is_empty() && !name.starts_with('.')).then(|| name.to_string())
}

/// Read or change a setting. Works outside a repository with `global`.
pub fn config(
    cwd: &Path,
    key: &str,
    value: Option<&str>,
    unset: bool,
    global: bool,
) -> Result<Report> {
    if key.starts_with('-') || !key.contains('.') {
        return Err(Error::new(
            "bad_arguments",
            format!("'{key}' is not a setting; they look like user.name"),
        ));
    }
    let git = Git::at(cwd);
    let mut args = vec!["config"];
    if global {
        args.push("--global");
    }
    if unset {
        args.extend(["--unset-all", key]);
        let out = git.output(&args)?;
        // 5 means that there was nothing to remove.
        if !matches!(out.status.code(), Some(0 | 5)) {
            return Err(Error::new("git_failed", text(&out.stderr)));
        }
        return report(
            json!({ "key": key, "value": null }),
            format!("{key} is not set"),
        );
    }
    if let Some(value) = value {
        // Without this, a value that begins with a dash would be an option.
        args.extend(["--replace-all", key, value]);
        if value.starts_with('-') {
            return Err(Error::new(
                "bad_arguments",
                format!("for a value with a leading dash, use: fit git config {key} ..."),
            ));
        }
        git.run(&args)?;
        return report(
            json!({ "key": key, "value": value }),
            format!("{key} = {value}"),
        );
    }
    args.extend(["--get", key]);
    let out = git.output(&args)?;
    match out.status.code() {
        Some(0) => {
            let value = text(&out.stdout);
            report(json!({ "key": key, "value": value }), value)
        }
        Some(1) => report(
            json!({ "key": key, "value": null }),
            format!("{key} is not set"),
        ),
        _ => Err(Error::new("git_failed", text(&out.stderr))),
    }
}

pub enum Remote {
    List,
    Add(String, String),
    Remove(String),
    Rename(String, String),
    SetUrl(String, String),
}

pub fn remote(repo: &Repo, what: Remote) -> Result<Report> {
    let _lock = repo.lock(crate::remote::REMOTE_LOCK)?;
    let args: Vec<&str> = match &what {
        Remote::List => Vec::new(),
        Remote::Add(name, url) => vec!["add", "--", name, url],
        Remote::Remove(name) => vec!["remove", "--", name],
        Remote::Rename(old, new) => vec!["rename", "--", old, new],
        Remote::SetUrl(name, url) => vec!["set-url", "--", name, url],
    };
    if !args.is_empty() {
        let mut all = vec!["remote"];
        all.extend(args);
        let out = repo.git.output(&all)?;
        if !out.status.success() {
            let why = text(&out.stderr);
            let code = if why.contains("No such remote") {
                "unknown_remote"
            } else if why.contains("already exists") {
                "remote_exists"
            } else {
                "git_failed"
            };
            return Err(Error::new(code, why));
        }
    }
    let names = repo.git.run(&["remote"])?;
    let mut rows = Vec::new();
    let mut shown = String::new();
    for name in names.lines() {
        let fetch = without_password(&repo.git.run(&["remote", "get-url", "--", name])?);
        let push = without_password(&repo.git.run(&["remote", "get-url", "--push", "--", name])?);
        shown += &format!("{name}  {fetch}");
        if push != fetch {
            shown += &format!("  (push: {push})");
        }
        shown.push('\n');
        rows.push(json!({ "name": name, "url": fetch, "push_url": push }));
    }
    if rows.is_empty() {
        shown = "no remotes; add one with: fit remote add origin <url>".into();
    }
    report(json!({ "remotes": rows }), shown)
}

/// URLs can hold a password or token, which must not end up in logs.
fn without_password(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let end = rest.find('/').unwrap_or(rest.len());
    match rest[..end].rfind('@') {
        Some(at) if scheme.starts_with("http") || rest[..at].contains(':') => {
            format!("{scheme}://***@{}", &rest[at + 1..])
        }
        _ => url.to_string(),
    }
}

/// Check out another branch in the main working tree.
pub fn switch(repo: &Repo, branch: &str) -> Result<Report> {
    if let Some(ws) = repo.current()? {
        return Err(Error::new(
            "in_workspace",
            format!(
                "workspace '{}' stays on {}; for work on another branch: fit spawn <name> --onto {branch}",
                ws.name, ws.target
            ),
        ));
    }
    crate::remote::check_branch_name(repo, branch)?;
    let commit = repo.branch_tip(branch).map_err(|_| {
        Error::new(
            "unknown_branch",
            format!(
                "there is no branch '{branch}' here; get it with fit pull {branch}, or create it \
                 with fit branch {branch}"
            ),
        )
    })?;
    let saved = save_first(repo)?;
    let here = Git::at(&repo.cwd_top);
    let from = here.current_branch();
    let _lock = repo.lock_repo()?;
    here.run(&["switch", "--quiet", "--no-guess", branch])
        .map_err(|e| Error::new("target_busy", e.message))?;
    report(
        json!({ "branch": branch, "from": from, "commit": commit, "saved": saved }),
        format!("on {branch} at {}", short(&commit)),
    )
}

/// Save the working tree we are in. `None` if fit does not look after it.
fn save_first(repo: &Repo) -> Result<Option<String>> {
    let here = match repo.current()? {
        Some(ws) => ws,
        None if repo.cwd_top == repo.root => match repo.main_tree()? {
            Some(main) => main,
            None => return Ok(None),
        },
        None => return Ok(None),
    };
    let _lock = repo.lock(&here.name)?;
    // Not a background save: `undo` has to come back to this.
    Ok(Some(repo.save_as(&here, Kind::Auto)?.0.id))
}

/// Git commands that only look, so that there is nothing to save before them.
const HARMLESS: [&str; 25] = [
    "blame",
    "cat-file",
    "check-ignore",
    "count-objects",
    "describe",
    "diff",
    "for-each-ref",
    "fsck",
    "grep",
    "help",
    "log",
    "ls-files",
    "ls-remote",
    "ls-tree",
    "merge-base",
    "name-rev",
    "rev-list",
    "rev-parse",
    "shortlog",
    "show",
    "show-branch",
    "show-ref",
    "status",
    "var",
    "version",
];

/// Run any git command, after saving the files it might change.
pub fn git(cwd: &Path, args: &[String], as_json: bool) -> Result<Report> {
    let mut saved = None;
    if !HARMLESS.contains(&args[0].as_str()) {
        match Repo::discover(cwd) {
            Ok(repo) => saved = save_first(&repo)?,
            Err(e) if e.code == "not_a_repo" => {}
            Err(e) => return Err(e),
        }
    }
    let all: Vec<&str> = args.iter().map(String::as_str).collect();
    let git = Git::at(cwd);
    let (code, facts) = if as_json {
        let out = git.pass_through(&all)?;
        let facts = json!({
            "exit_code": out.status.code(),
            "stdout": String::from_utf8_lossy(&out.stdout),
            "stderr": String::from_utf8_lossy(&out.stderr),
            "saved": saved,
        });
        (out.status.code(), facts)
    } else {
        // Straight through, so that it can be of any size and need not be text.
        let status = git.pass_through_shown(&all)?;
        (status.code(), Value::Null)
    };
    if code != Some(0) {
        let why = facts["stderr"].as_str().unwrap_or_default().trim();
        let code = code.map_or("a signal".into(), |c| c.to_string());
        let mut message = format!("git {} exited with {code}", args[0]);
        if !why.is_empty() {
            message += &format!(": {why}");
        }
        return Err(Error::new("git_failed", message).with(facts));
    }
    report(if as_json { facts } else { json!({}) }, "")
}

#[cfg(test)]
mod tests {
    use super::{directory_for, without_password};

    #[test]
    fn clones_go_where_git_would_put_them() {
        for (url, dir) in [
            ("https://github.com/o/name.git", Some("name")),
            ("git@github.com:o/name", Some("name")),
            ("host:name.git/", Some("name")),
            ("/a/b/c", Some("c")),
            ("..", None),
        ] {
            assert_eq!(directory_for(url).as_deref(), dir, "{url}");
        }
    }

    #[test]
    fn passwords_are_not_shown() {
        for (url, shown) in [
            ("https://u:secret@h/o/n", "https://***@h/o/n"),
            ("https://token@h/o/n", "https://***@h/o/n"),
            ("https://h/o/n@2", "https://h/o/n@2"),
            ("ssh://git@h/o/n", "ssh://git@h/o/n"),
            ("git@h:o/n", "git@h:o/n"),
        ] {
            assert_eq!(without_password(url), shown);
        }
    }
}
