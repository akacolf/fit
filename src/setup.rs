//! Starting repositories, their settings and remotes, and a way to all of git.

use crate::commands::{Report, report, short};
use crate::error::{Error, Result};
use crate::files;
use crate::git::{By, Expect, Git};
use crate::net;
use crate::repo::{Kind, Repo};
use crate::signoff::SignOff;
use crate::store;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

pub struct Init {
    pub branch: String,
    pub message: String,
    pub signoff: SignOff,
    pub allow_secrets: bool,
}

/// Make `dir` a repository that fit can work with, which takes a first commit.
pub fn init(cwd: &Path, dir: Option<&Path>, args: Init) -> Result<Report> {
    let dir = dir.map_or(cwd.to_path_buf(), |d| cwd.join(d));
    fs::create_dir_all(&dir)?;
    let dir = crate::sys::canonicalize(dir)?;
    let git = Git::at(&dir);
    if let Ok(Some(top)) = git.with(|r| Ok(r.workdir().map(Path::to_path_buf)))
        && crate::sys::canonicalize(&top)? != dir
    {
        return Err(Error::new(
            "inside_repo",
            format!(
                "{} is inside the repository {}; make a workspace there with fit spawn, or choose \
                 a directory outside of it",
                dir.display(),
                top.display()
            ),
        ));
    }
    if git.commit_id("HEAD").is_ok() {
        return report(
            json!({ "path": dir, "created": false }),
            format!("{} already is a repository with commits", dir.display()),
        );
    }
    if git.open().is_err() {
        let mut options = store::RepositoryInitOptions::new();
        options.initial_head(&args.branch)?.external_template(true);
        store::Repository::init_opts(&dir, &options)?;
    }
    let repo = git.open()?;
    // Nothing of this is kept before the index is written.
    files::add_all(&repo)?;
    let mut index = repo.index()?;
    let mut secrets: Vec<String> = index.iter().map(|e| crate::names::shown(&e.path)).collect();
    secrets.retain(|path| looks_secret(path));
    if !secrets.is_empty() && !args.allow_secrets {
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
    let tree = index.write_tree_to(&repo)?.to_string();
    let message = args.signoff.apply(&git, &args.message)?;
    let commit = git.commit_tree(&tree, &[], &message, By::User)?;
    index.write()?;
    let head = repo.find_reference("HEAD")?;
    let head = head.symbolic_target()?.unwrap_or("HEAD").to_string();
    git.update_ref(&head, &commit, Expect::Missing)?;
    let files = git.files_under(&commit, "")?.len();
    let branch = git.current_branch();
    report(
        json!({
            "path": dir, "created": true, "branch": branch, "commit": commit, "files": files,
        }),
        format!(
            "created a repository at {} with {} in its first commit",
            dir.display(),
            crate::names::count(files as u64, "file")
        ),
    )
}

/// Whether a file usually holds something that must not be shared, by its name.
pub fn looks_secret(path: &str) -> bool {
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
    let path = cwd.join(dir);
    net::clone(cwd, &args.url, &path, args.branch.as_deref(), args.depth)?;
    let path = crate::sys::canonicalize(path)?;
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
    if unset || value.is_some() {
        if value.is_some() {
            crate::settings::check_key(key)?;
        }
        if global {
            crate::git::set_config(&mut store::Config::open(&global_config()?)?, key, value)?;
        } else {
            git.set_config(key, value)?;
        }
        return report(
            json!({ "key": key, "value": value }),
            match value {
                Some(value) => format!("{key} = {value}"),
                None => format!("{key} is not set"),
            },
        );
    }
    let found = if global {
        store::Config::open(&global_config()?)?.get_string(key).ok()
    } else {
        git.config(key)?
    };
    let shown = found.clone().unwrap_or(format!("{key} is not set"));
    report(json!({ "key": key, "value": found }), shown)
}

/// The file with the settings for all repositories, which need not exist yet.
fn global_config() -> Result<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    if let Some(file) = var("GIT_CONFIG_GLOBAL") {
        return Ok(file.into());
    }
    let home =
        PathBuf::from(crate::sys::home().ok_or_else(|| Error::new("io", "HOME is not set"))?);
    let usual = home.join(".gitconfig");
    let other = var("XDG_CONFIG_HOME")
        .map_or(home.join(".config"), PathBuf::from)
        .join("git/config");
    Ok(if !usual.exists() && other.exists() {
        other
    } else {
        usual
    })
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
    let known = repo.git.remotes()?;
    let needed = |name: &String| match known.contains(name) {
        true => Ok(()),
        false => Err(Error::new(
            "unknown_remote",
            format!("no remote named '{name}'"),
        )),
    };
    let free = |name: &String| match known.contains(name) {
        false if crate::rules::is_remote_name(name) => Ok(()),
        false => Err(Error::new(
            "invalid_name",
            format!("'{name}' is not a valid name for a remote"),
        )),
        true => Err(Error::new(
            "remote_exists",
            format!("remote '{name}' already exists"),
        )),
    };
    repo.git.with(|r| {
        match &what {
            Remote::List => {}
            Remote::Add(name, url) => {
                free(name)?;
                r.remote(name, url)?;
            }
            Remote::Remove(name) => {
                needed(name)?;
                r.remote_delete(name)?;
            }
            Remote::Rename(old, new) => {
                needed(old)?;
                free(new)?;
                r.remote_rename(old, new)?;
            }
            Remote::SetUrl(name, url) => {
                needed(name)?;
                r.remote_set_url(name, url)?;
            }
        }
        Ok(())
    })?;
    let mut rows = Vec::new();
    let mut shown = String::new();
    for name in repo.git.remotes()? {
        let url = |push| -> Result<String> {
            let url = repo.git.remote_url(&name, push)?;
            Ok(without_password(&url.unwrap_or_default()))
        };
        let (fetch, push) = (url(false)?, url(true)?);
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
    crate::remote::check_branch_name(branch)?;
    let commit = repo.branch_tip(branch).map_err(|_| {
        let get = match repo.git.remotes() {
            Ok(remotes) if !remotes.is_empty() => format!("get it with fit pull {branch}, or "),
            _ => String::new(),
        };
        Error::new(
            "unknown_branch",
            format!("there is no branch '{branch}' here; {get}create it with fit branch {branch}"),
        )
    })?;
    let saved = save_first(repo)?;
    let here = Git::at(&repo.cwd_top);
    let from = here.current_branch();
    let _lock = repo.lock_repo()?;
    repo.check_out(&repo.cwd_top, branch, &commit)?;
    report(
        json!({ "branch": branch, "from": from, "commit": commit, "saved": saved }),
        format!("on {branch} at {}", short(&commit)),
    )
}

/// Save the working tree we are in. `None` if fit does not look after it.
pub fn save_first(repo: &Repo) -> Result<Option<String>> {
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

#[cfg(test)]
mod tests {
    use super::{directory_for, looks_secret, without_password};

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
