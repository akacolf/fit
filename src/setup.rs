//! Starting repositories, their settings and remotes, and a way to all of git.

use crate::commands::{Report, report, short};
use crate::error::{Error, Result};
use crate::git::{Git, split_nul, text};
use crate::repo::{Kind, Repo};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// Make `dir` a repository that fit can work with, which takes a first commit.
pub fn init(
    cwd: &Path,
    dir: Option<&Path>,
    branch: &str,
    message: &str,
    allow_secrets: bool,
) -> Result<Report> {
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
    let args = [
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ];
    let mut secrets = split_nul(&git.output(&args)?.stdout);
    secrets.retain(|path| looks_secret(path));
    if !secrets.is_empty() && !allow_secrets {
        // Once committed, they would stay in the history for everyone to read.
        return Err(Error::new(
            "likely_secrets",
            format!(
                "nothing was committed: these look like keys or passwords: {} (add them to \
                 .gitignore, or if they are harmless, use --allow-secrets)",
                secrets.join(", ")
            ),
        )
        .with(json!({ "files": secrets })));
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

/// Whether a file usually holds something that must not be shared, by its name.
fn looks_secret(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    let example = [".example", ".sample", ".template", ".dist"]
        .iter()
        .any(|end| name.ends_with(end));
    let known = [
        ".env",
        ".envrc",
        ".netrc",
        ".npmrc",
        ".pypirc",
        ".pgpass",
        ".htpasswd",
        ".git-credentials",
        "credentials",
        "credentials.json",
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
    ];
    let ends = [
        ".pem",
        ".key",
        ".p12",
        ".pfx",
        ".jks",
        ".keystore",
        ".tfstate",
        ".env",
    ];
    !example
        && (known.contains(&name.as_str())
            || name.starts_with(".env.")
            || ends.iter().any(|end| name.ends_with(end)))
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
        crate::settings::check_key(key)?;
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

/// What there is to know about a git command before it runs.
struct Plan {
    /// Where it works.
    dir: PathBuf,
    /// Its name, such as `log`.
    name: String,
    /// It works on files elsewhere, so nothing can be saved first.
    elsewhere: bool,
    harmless: bool,
}

fn plan(cwd: &Path, args: &[String]) -> Plan {
    let mut plan = Plan {
        dir: cwd.to_path_buf(),
        name: String::new(),
        elsewhere: false,
        harmless: false,
    };
    // Options before the command are about git itself.
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let takes_dir = |name: &str| arg == name || arg.starts_with(&format!("{name}="));
        match arg.as_str() {
            "-C" => plan.dir.extend(rest.next()),
            "-c" | "--config-env" | "--namespace" | "--super-prefix" => {
                rest.next();
            }
            _ if takes_dir("--git-dir") || takes_dir("--work-tree") => {
                plan.elsewhere = true;
                if !arg.contains('=') {
                    rest.next();
                }
            }
            _ if arg.starts_with('-') => {}
            _ => {
                plan.name = arg.clone();
                break;
            }
        }
    }
    // Some of those that only look can still write to a file.
    let writes = |arg: &String| arg.starts_with("--output") || arg.starts_with("-O");
    plan.harmless =
        plan.name.is_empty() || (HARMLESS.contains(&plan.name.as_str()) && !rest.any(writes));
    plan
}

/// Run any git command, after saving the files it might change.
pub fn git(cwd: &Path, args: &[String], as_json: bool) -> Result<Report> {
    let plan = plan(cwd, args);
    let mut saved = None;
    let mut warning = None;
    if !plan.harmless {
        match Repo::discover(&plan.dir) {
            Ok(repo) if !plan.elsewhere => {
                saved = save_first(&repo)?;
                // With no commits yet there is nothing to go back to either.
                if saved.is_none() && repo.git.commit_id("HEAD").is_ok() {
                    warning = Some("fit does not look after this working tree");
                }
            }
            Ok(_) => warning = Some("with --git-dir or --work-tree, fit cannot tell what to save"),
            Err(e) if e.code == "not_a_repo" => {}
            Err(e) => return Err(e),
        }
    }
    if let Some(why) = warning {
        eprintln!("warning: nothing was saved first: {why}");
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
            "warning": warning,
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
        let mut message = format!("git {} exited with {code}", plan.name);
        if !why.is_empty() {
            message += &format!(": {why}");
        }
        return Err(Error::new("git_failed", message).with(facts));
    }
    report(if as_json { facts } else { json!({}) }, "")
}

#[cfg(test)]
mod tests {
    use super::{directory_for, looks_secret, plan, without_password};
    use std::path::Path;

    #[test]
    fn options_of_git_itself_are_not_the_command() {
        let of = |line: &str| {
            let args: Vec<String> = line.split(' ').map(String::from).collect();
            let plan = plan(Path::new("/x"), &args);
            (plan.name, plan.dir, plan.harmless, plan.elsewhere)
        };
        let x = Path::new("/x");
        assert_eq!(of("log -3"), ("log".into(), x.into(), true, false));
        assert_eq!(
            of("-C log -c a=b reset --hard"),
            ("reset".into(), x.join("log"), false, false)
        );
        assert_eq!(
            of("diff --output=f"),
            ("diff".into(), x.into(), false, false)
        );
        assert_eq!(
            of("--work-tree /y clean"),
            ("clean".into(), x.into(), false, true)
        );
        assert_eq!(of("--version"), (String::new(), x.into(), true, false));
    }

    #[test]
    fn files_with_secrets_are_recognised() {
        for path in [
            ".env",
            "a/.env.local",
            "server.KEY",
            "prod.env",
            "x/id_ed25519",
        ] {
            assert!(looks_secret(path), "{path}");
        }
        for path in [
            ".env.example",
            "keys.rs",
            "id_rsa.pub",
            "environment",
            "a.env/b",
        ] {
            assert!(!looks_secret(path), "{path}");
        }
    }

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
