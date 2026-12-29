//! Working trees that share one repository, stored the way git stores them.

use crate::clone;
use crate::crash::note;
use crate::error::{Error, Result};
use crate::git::{Git, oid};
use crate::repo::Lock;
use crate::store::Repository;
use crate::sys::{self, OsStringExt};
use crate::{files, hooks, sparse};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// The main working tree of a repository, also if it is somewhere else than usual.
pub fn main_of(repo: &Repository) -> Result<PathBuf> {
    let common = repo.commondir();
    if !repo.is_worktree() {
        // This is the one, wherever its repository is kept, unless there is none.
        let main = repo.workdir().unwrap_or(common).to_path_buf();
        if !common.ends_with(".git") && repo.workdir().is_some() {
            remember(common, &main)?;
        }
        return Ok(main);
    }
    if common.ends_with(".git")
        && let Some(parent) = common.parent()
    {
        return Ok(parent.to_path_buf());
    }
    // Bare repositories, submodules, which say where they are used, and --separate-git-dir,
    // where nothing does.
    let main = Repository::open(common)?;
    if main.is_bare() {
        return Ok(common.to_path_buf());
    }
    if main.config()?.get_path("core.worktree").is_ok()
        && let Some(top) = main.workdir()
    {
        return Ok(top.to_path_buf());
    }
    let known =
        fs::read(common.join(MAIN_FILE)).map(|path| PathBuf::from(OsString::from_vec(path)));
    match known {
        Ok(path) if leads_to(&path, common) => Ok(path),
        _ => Err(Error::new(
            "no_main_tree",
            format!(
                "the repository at {} does not say where its main working tree is; run fit status \
                 there once",
                common.display()
            ),
        )),
    }
}

/// Where we note the main working tree of a repository that does not know it.
const MAIN_FILE: &str = "fit/main";

fn remember(common: &Path, main: &Path) -> Result<()> {
    let file = common.join(MAIN_FILE);
    let main = crate::sys::git_path(main);
    if fs::read(&file).is_ok_and(|known| known == main) {
        return Ok(());
    }
    fs::create_dir_all(common.join("fit"))?;
    Ok(fs::write(file, main)?)
}

/// Whether a working tree still belongs to this repository.
fn leads_to(tree: &Path, common: &Path) -> bool {
    let same = |a: &Path| crate::sys::canonicalize(a).ok() == crate::sys::canonicalize(common).ok();
    Repository::open(tree).is_ok_and(|r| !r.is_worktree() && same(r.commondir()))
}

/// Create a working tree with the files of `commit`, or only those in the directories
/// `only` unless there are none. `from` is one that may have many of them already.
/// Says whether files were cloned from there: if so, they have the times they have there,
/// and not new ones.
///
/// `lock` is the one on the repository. It is only held until others can see the working
/// tree: writing the files can take long, and nobody else needs to wait for that.
pub fn add(
    git: &Git,
    path: &Path,
    commit: &str,
    from: &Path,
    only: &[String],
    lock: Lock,
) -> Result<bool> {
    let created = !path.exists();
    if !created && fs::read_dir(path)?.next().is_some() {
        return Err(Error::new(
            "path_exists",
            format!("{} already exists and is not empty", path.display()),
        ));
    }
    // `prune` must not see it half-made.
    let admin = git.with(|r| register(r, path, commit))?;
    drop(lock);
    let filled = || -> Result<bool> {
        let new = Git::at(path).open()?;
        if !only.is_empty() {
            sparse::choose(&new, only)?;
        }
        // Again, now that the choice counts.
        let new = Git::at(path).open()?;
        let plan = only.is_empty().then(|| clone::Plan::new(from, commit));
        let known = match plan.flatten().map(|plan| plan.clone_to(path)) {
            Some(Ok(known)) => {
                note("cloned");
                known
            }
            Some(Err(_)) => {
                note("clone undone");
                empty(path)?;
                Vec::new()
            }
            None => Vec::new(),
        };
        let shared = clone::Shared::new(from, path, commit);
        files::fill(&new, oid(commit)?, &known, shared.as_ref())?;
        // Like git, keep the files even if this hook fails.
        let nothing = "0".repeat(commit.len());
        hooks::tell(&new, "post-checkout", &[&nothing, commit, "1"], "");
        Ok(!known.is_empty())
    };
    filled().inspect_err(|_| {
        let _ = fs::remove_dir_all(&admin);
        if created {
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = empty(path);
            let _ = fs::remove_file(path.join(".git"));
        }
    })
}

/// Write down that there is a working tree at `path`.
fn register(repo: &Repository, path: &Path, commit: &str) -> Result<PathBuf> {
    fs::create_dir_all(path)?;
    let path = crate::sys::canonicalize(path)?;
    let home = repo.commondir().join("worktrees");
    fs::create_dir_all(&home)?;
    let name = path.file_name().unwrap_or(OsStr::new("worktree"));
    // The directories of a workspace and of an unrelated tree can have the same name.
    let mut admin = home.join(name);
    let mut n = 0;
    while let Err(e) = fs::create_dir(&admin) {
        if e.kind() == ErrorKind::NotFound {
            // Someone removed the last of the others just now, and this directory with it.
            fs::create_dir_all(&home)?;
            continue;
        }
        if e.kind() != ErrorKind::AlreadyExists {
            return Err(e.into());
        }
        n += 1;
        let mut other = name.to_os_string();
        other.push(n.to_string());
        admin = home.join(other);
    }
    let link = path.join(".git");
    let line = |path: &Path| [crate::sys::git_path(path).as_slice(), b"\n"].concat();
    // Git takes it for abandoned while this is missing, so it comes first.
    fs::write(admin.join("gitdir"), line(&link))?;
    fs::write(admin.join("commondir"), "../..\n")?;
    let tables = repo.commondir().join("reftable").is_dir();
    if tables {
        // Its HEAD is in a table of its own, and the file only there for old programs.
        fs::create_dir_all(admin.join("reftable"))?;
        fs::write(admin.join("reftable/tables.list"), "")?;
        fs::write(admin.join("HEAD"), "ref: refs/heads/.invalid\n")?;
    } else {
        fs::write(admin.join("HEAD"), format!("{commit}\n"))?;
    }
    let admin = crate::sys::canonicalize(admin)?;
    fs::write(link, [b"gitdir: ".as_slice(), &line(&admin)].concat())?;
    if tables {
        let id = oid(commit)?;
        // libgit2 reads the old HEAD before it writes one, except for a symbolic one.
        let new = Git::at(&path).open()?;
        let made = new
            .reference_symbolic("HEAD", "refs/heads/unborn", true, "spawn")
            .and_then(|_| new.reference("HEAD", id, true, "spawn"));
        if let Err(e) = made {
            let _ = fs::remove_dir_all(&admin);
            return Err(e.into());
        }
    }
    Ok(admin)
}

/// Remove everything in a new working tree but its link to the repository.
fn empty(dir: &Path) -> Result<()> {
    for found in fs::read_dir(dir)? {
        let found = found?;
        if found.file_name() == ".git" {
            continue;
        }
        if found.file_type()?.is_dir() {
            fs::remove_dir_all(found.path())?;
        } else {
            fs::remove_file(found.path())?;
        }
    }
    Ok(())
}

/// What is known about each working tree but the main one: the directory with its facts, and
/// where it is, if that can be read.
fn all(repo: &Repository) -> Result<Vec<(PathBuf, Option<PathBuf>)>> {
    let entries = match fs::read_dir(repo.commondir().join("worktrees")) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    let mut all = Vec::new();
    for entry in entries {
        let admin = entry?.path();
        let link = fs::read(admin.join("gitdir")).ok().and_then(|mut line| {
            line.truncate(line.trim_ascii_end().len());
            // It can be relative to where it is written down.
            let link = admin.join(PathBuf::from(OsString::from_vec(line)));
            link.parent().map(Path::to_path_buf)
        });
        all.push((admin, link));
    }
    Ok(all)
}

/// The working tree that has `branch` checked out, if any.
pub fn with_branch(git: &Git, main: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let wanted = format!("refs/heads/{branch}");
    git.with(|r| {
        let on_branch = |dir: &Path| -> bool {
            if let Ok(target) = fs::read_link(dir.join("HEAD")) {
                return target == Path::new(&wanted); // in very old repositories
            }
            let head = fs::read_to_string(dir.join("HEAD")).unwrap_or_default();
            match head.trim_end().strip_prefix("ref: ") {
                // With reftables, the file is only there for old programs.
                Some("refs/heads/.invalid") => Repository::open(dir)
                    .and_then(
                        |r| Ok(r.find_reference("HEAD")?.symbolic_target()? == Some(&*wanted)),
                    )
                    .unwrap_or(false),
                found => found == Some(&*wanted),
            }
        };
        // Nothing is checked out in a bare repository, whatever its HEAD says.
        let bare = r.config()?.get_bool("core.bare").unwrap_or(false);
        if !bare && on_branch(r.commondir()) {
            return Ok(Some(main.to_path_buf()));
        }
        Ok(all(r)?
            .into_iter()
            .find(|(admin, _)| on_branch(admin))
            .and_then(|(_, path)| path))
    })
}

/// Remove a working tree with all that is in it, unless someone has locked it.
pub fn remove(git: &Git, path: &Path) -> Result<()> {
    let real = crate::sys::canonicalize(path).unwrap_or(path.to_path_buf());
    git.with(|r| {
        let same = |p: &Path| {
            p == path || p == real || crate::sys::canonicalize(p).is_ok_and(|p| p == real)
        };
        let (admin, _) = all(r)?
            .into_iter()
            .find(|(_, found)| found.as_ref().is_some_and(|p| same(p)))
            .ok_or_else(|| {
                Error::new(
                    "git_failed",
                    format!(
                        "{} is not a working tree of this repository",
                        path.display()
                    ),
                )
            })?;
        if let Ok(why) = fs::read_to_string(admin.join("locked")) {
            return Err(Error::new(
                "worktree_locked",
                format!("{} is locked: {}", path.display(), why.trim_end()),
            ));
        }
        sys::leave(path, r.commondir());
        remove_all(path)?;
        remove_all(&admin)?;
        let _ = fs::remove_dir(r.commondir().join("worktrees")); // if it was the last
        Ok(())
    })
}

/// Tests may still be writing to a directory when it is to go, so try more than once.
fn remove_all(path: &Path) -> Result<()> {
    let mut tries = 0;
    loop {
        match fs::remove_dir_all(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty && tries < 5 => tries += 1,
            // On Windows, what a program has open stays until a moment after its end.
            Err(_) if cfg!(windows) && tries < 10 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            // Windows keeps a directory that a shell is in. Empty, it is in nobody's way.
            Err(_) if cfg!(windows) && is_empty(path) => return Ok(()),
            other => return Ok(other?),
        }
    }
}

fn is_empty(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|mut found| found.next().is_none())
}

/// Forget the working trees whose directories are gone.
pub fn prune(git: &Git) -> Result<()> {
    git.with(|r| {
        for (admin, path) in all(r)? {
            let gone = path.is_none_or(|p| !p.join(".git").exists());
            if gone && !admin.join("locked").exists() {
                remove_all(&admin)?;
            }
        }
        Ok(())
    })
}
