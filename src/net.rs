//! Getting commits from other repositories, and sending them there.

use crate::error::{Error, Result};
use crate::git::{Git, oid};
use crate::store::{
    self, AutotagOption, FetchOptions, FetchPrune, Oid, PushOptions, RemoteCallbacks, Repository,
};
use crate::{files, hooks, transport};
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// As a depth: everything, also what a shallow clone left out.
pub const ALL: i32 = i32::MAX;

fn unreachable_remote(e: impl std::fmt::Display) -> Error {
    Error::new("remote_failed", e.to_string())
}

/// The directory of a remote that is on this computer.
fn local(url: &str) -> Option<PathBuf> {
    let path = url.strip_prefix("file://").unwrap_or(url);
    // As in file:///C:/dir.
    let drive = path.strip_prefix('/').filter(|p| p.get(1..2) == Some(":"));
    let path = drive.filter(|_| cfg!(windows)).unwrap_or(path);
    let is_dir = !path.contains("://") && Path::new(path).is_dir();
    is_dir.then(|| PathBuf::from(path))
}

fn ready(git: &Git) {
    transport::register();
    transport::use_settings_of(git.dir());
}

/// Fetch from a remote: `refspecs`, or what it is configured to if there are none.
/// A `depth` of 0 changes nothing about how much of the history is here.
pub fn fetch(git: &Git, remote: &str, refspecs: &[&str], prune: bool, depth: i32) -> Result<()> {
    ready(git);
    let r = git.open()?;
    let mut remote = r.find_remote(remote)?;
    get(&r, &mut remote, refspecs, prune, depth)
}

/// The same, also over a connection that is open already.
fn get(
    r: &Repository,
    remote: &mut store::Remote,
    refspecs: &[&str],
    prune: bool,
    depth: i32,
) -> Result<()> {
    if depth != 0
        && let Some(dir) = local(&String::from_utf8_lossy(remote.url_bytes()))
    {
        // libgit2 cannot do this part, and finds the commits already here afterwards.
        copy_history(&dir, r, depth)?;
    }
    let on_disk = local(&String::from_utf8_lossy(remote.url_bytes())).is_some();
    let mut options = FetchOptions::new();
    options
        .update_fetchhead(false)
        .depth(if on_disk { 0 } else { depth })
        .prune(if prune {
            FetchPrune::On
        } else {
            FetchPrune::Unspecified
        });
    if !refspecs.is_empty() {
        options.download_tags(AutotagOption::None);
    }
    remote
        .fetch(refspecs, Some(&mut options), Some("fetch"))
        .map_err(unreachable_remote)
}

/// Copy commits from another repository on this computer, up to `depth` from its
/// branches, and note where the history ends.
fn copy_history(from: &Path, to: &Repository, depth: i32) -> Result<()> {
    let from = Repository::open(from)?;
    let mut next: Vec<Oid> = Vec::new();
    for reference in from.references()? {
        if let Ok(commit) = reference?.peel_to_commit() {
            next.push(commit.id());
        }
    }
    next.extend(from.head().and_then(|h| h.peel_to_commit()).map(|c| c.id()));
    let mut seen: HashSet<Oid> = next.iter().copied().collect();
    let mut ends = Vec::new();
    let mut pack = from.packbuilder()?;
    let mut level = 1;
    while !next.is_empty() {
        let mut parents = Vec::new();
        for id in std::mem::take(&mut next) {
            pack.insert_commit(id)?;
            let commit = from.find_commit(id)?;
            if level == depth && commit.parent_count() > 0 {
                ends.push(id);
                continue;
            }
            parents.extend(commit.parent_ids().filter(|id| seen.insert(*id)));
        }
        next = parents;
        level += 1;
    }
    store(&mut pack, to)?;
    // A commit is not an end if a longer way to it found its parents.
    ends.retain(|id| {
        let parents = from
            .find_commit(*id)
            .map(|c| c.parent_ids().collect::<Vec<_>>());
        !parents.is_ok_and(|all| all.iter().all(|p| seen.contains(p)))
    });
    let file = to.commondir().join("shallow");
    if ends.is_empty() {
        match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => return Ok(()),
        }
    }
    let ends: String = ends.iter().map(|id| format!("{id}\n")).collect();
    Ok(std::fs::write(file, ends)?)
}

fn store(pack: &mut store::PackBuilder, to: &Repository) -> Result<()> {
    if pack.object_count() == 0 {
        return Ok(());
    }
    let odb = to.odb()?;
    let mut writer = odb.packwriter()?;
    let mut failed = None;
    pack.foreach(|data| {
        failed = std::io::Write::write_all(&mut writer, data).err();
        failed.is_none()
    })?;
    if let Some(e) = failed {
        return Err(e.into());
    }
    writer.commit()?;
    Ok(())
}

/// A change to one ref of a remote.
pub struct Change<'a> {
    /// The new commit or tag object. `None` deletes the ref.
    pub new: Option<&'a str>,
    pub name: &'a str,
    /// Only if it is this there now.
    pub lease: Option<&'a str>,
}

/// An id for a hook, where zeros stand for none. They are as many as an id has here.
fn or_zeros(id: Option<Oid>, r: &Repository) -> String {
    let width = match r.object_format() {
        store::ObjectFormat::Sha256 => 64,
        _ => 40,
    };
    id.map_or_else(|| "0".repeat(width), |id| id.to_string())
}

/// Send a change. Says whether there was anything to change. Fails with
/// `behind_remote` if commits there would be lost, and with `push_rejected` if the
/// remote does not want it.
pub fn push(git: &Git, remote_name: &str, change: &Change) -> Result<bool> {
    ready(git);
    let r = git.open()?;
    let mut remote = r.find_remote(remote_name)?;
    let url = remote.pushurl_bytes().unwrap_or(remote.url_bytes());
    let url = String::from_utf8_lossy(url).into_owned();
    let new = change.new.map(oid).transpose()?;
    let allowed = |old: Option<Oid>| -> Result<bool> {
        if let Some(lease) = change.lease
            && old != Some(oid(lease)?)
        {
            return Err(Error::new(
                "push_rejected",
                "it was changed there meanwhile",
            ));
        }
        if old == new {
            return Ok(false);
        }
        if let (Some(old), Some(new)) = (old, new)
            && change.lease.is_none()
        {
            if change.name.starts_with("refs/tags/") {
                return Err(Error::new("push_rejected", "it already exists there"));
            }
            if !r.graph_descendant_of(new, old).unwrap_or(false) {
                return Err(Error::new(
                    "behind_remote",
                    "it has commits that are not here",
                ));
            }
        }
        let (new, old) = (or_zeros(new, &r), or_zeros(old, &r));
        let from = if change.new.is_some() {
            change.name
        } else {
            "(delete)"
        };
        let line = format!("{from} {new} {} {old}\n", change.name);
        if !hooks::run(&r, "pre-push", &[remote_name, &url], &line)? {
            return Err(Error::new("push_rejected", "the pre-push hook refused it"));
        }
        Ok(true)
    };
    if let Some(dir) = local(&url) {
        let pushed = push_here(&r, &dir, change.name, new, allowed)?;
        track(&r, &remote, change.name, new)?;
        return Ok(pushed);
    }

    let refused = RefCell::new(None);
    let same = RefCell::new(false);
    let said = RefCell::new(Vec::new());
    let mut callbacks = RemoteCallbacks::new();
    callbacks.push_negotiation(|updates| {
        for update in updates {
            match allowed(Some(update.src()).filter(|id| !id.is_zero())) {
                Ok(true) => {}
                Ok(false) => *same.borrow_mut() = true,
                Err(e) => {
                    let error = store::Error::from_str(&e.message);
                    *refused.borrow_mut() = Some(e);
                    return Err(error);
                }
            }
        }
        Ok(())
    });
    callbacks.push_update_reference(|_, status| {
        if let Some(why) = status {
            *refused.borrow_mut() = Some(Error::new("push_rejected", why));
        }
        Ok(())
    });
    callbacks.sideband_progress(|data| {
        said.borrow_mut().extend_from_slice(data);
        true
    });
    let mut options = PushOptions::new();
    options.remote_callbacks(callbacks);
    // Whether it may be overwritten was decided above, with a better message.
    let spec = match change.new {
        Some(new) => format!("+{new}:{}", change.name),
        None => format!(":{}", change.name),
    };
    let result = remote.push(&[&spec], Some(&mut options));
    drop(options);
    if let Some(mut e) = refused.into_inner() {
        let said = String::from_utf8_lossy(&said.borrow()).trim().to_string();
        if !said.is_empty() {
            e.message = format!("{}\n{said}", e.message);
        }
        return Err(e);
    }
    result.map_err(unreachable_remote)?;
    track(&r, &remote, change.name, new)?;
    Ok(!same.into_inner())
}

/// Note what a ref of a remote is now, in the refs that fetching from there updates.
fn track(r: &Repository, remote: &store::Remote, name: &str, new: Option<Oid>) -> Result<()> {
    for spec in remote.refspecs() {
        if spec.direction() != store::Direction::Fetch || !spec.src_matches(name) {
            continue;
        }
        let ours = String::from_utf8_lossy(&spec.transform(name)?).into_owned();
        match new {
            Some(new) => {
                r.reference(&ours, new, true, "update by push")?;
            }
            None => match r.find_reference(&ours) {
                Err(e) if e.code() == store::ErrorCode::NotFound => {}
                other => other?.delete()?,
            },
        }
    }
    Ok(())
}

/// Do what a server does: take the commits, ask its hooks, and move the ref.
fn push_here(
    r: &Repository,
    dir: &Path,
    name: &str,
    new: Option<Oid>,
    allowed: impl Fn(Option<Oid>) -> Result<bool>,
) -> Result<bool> {
    let there = Repository::open(dir).map_err(unreachable_remote)?;
    let old = there.refname_to_id(name).ok();
    if !allowed(old)? {
        return Ok(false);
    }
    let refuse = |why: &str| Err(Error::new("push_rejected", why));
    let config = there.config()?.snapshot()?;
    // These are on unless the repository says otherwise.
    let let_through = |key: &str| {
        let setting = config.get_string(key);
        matches!(setting.as_deref(), Ok("ignore" | "warn" | "false"))
    };
    let is_current = there
        .find_reference("HEAD")
        .is_ok_and(|head| head.symbolic_target().ok().flatten() == Some(name));
    if is_current && !there.is_bare() && !let_through("receive.denycurrentbranch") {
        return refuse("the branch is checked out there");
    }
    if is_current && new.is_none() && !let_through("receive.denydeletecurrent") {
        return refuse("it is the main branch there, which a clone checks out");
    }
    if let (Some(new), Some(old)) = (new, old)
        && name.starts_with("refs/heads/")
        && config
            .get_bool("receive.denynonfastforwards")
            .unwrap_or(false)
        && !r.graph_descendant_of(new, old).unwrap_or(false)
    {
        return refuse("it does not allow commits to be dropped");
    }
    if new.is_none() && config.get_bool("receive.denydeletes").unwrap_or(false) {
        return refuse("it does not allow deletions");
    }
    if let Some(new) = new {
        let mut pack = r.packbuilder()?;
        let object = r.find_object(new, None)?;
        if object.as_tag().is_some() {
            pack.insert_object(new, None)?;
        }
        let mut walk = r.revwalk()?;
        walk.push(object.peel_to_commit()?.id())?;
        for reference in there.references()? {
            if let Ok(commit) = reference?.peel_to_commit()
                && r.find_commit(commit.id()).is_ok()
            {
                walk.hide(commit.id())?;
            }
        }
        pack.insert_walk(&mut walk)?;
        store(&mut pack, &there)?;
    }
    let (from, to) = (or_zeros(old, r), or_zeros(new, r));
    let line = format!("{from} {to} {name}\n");
    for (hook, args, input) in [
        ("pre-receive", &[][..], line.as_str()),
        ("update", &[name, &from, &to][..], ""),
    ] {
        let (passed, said) = hooks::ask(&there, hook, args, input)?;
        if !passed {
            return refuse(&format!("its {hook} hook refused it: {said}"));
        }
    }
    match (new, old) {
        // Not if someone else moved it since we looked.
        (Some(new), Some(old)) => {
            there.reference_matching(name, new, true, old, "push")?;
        }
        (Some(new), None) => {
            there.reference(name, new, false, "push")?;
        }
        (None, _) => there.find_reference(name)?.delete()?,
    }
    hooks::tell(&there, "post-receive", &[], &line);
    hooks::tell(&there, "post-update", &[name], "");
    Ok(true)
}

/// Copy a repository to the new directory `path`.
pub fn clone(
    cwd: &Path,
    url: &str,
    path: &Path,
    branch: Option<&str>,
    depth: Option<u32>,
) -> Result<()> {
    let created = !path.exists();
    if !created && std::fs::read_dir(path)?.next().is_some() {
        return Err(Error::new(
            "path_exists",
            format!("{} already exists and is not empty", path.display()),
        ));
    }
    // Relative to here, and not to the clone.
    let here = cwd.join(url);
    let url = match local(&here.to_string_lossy()) {
        Some(dir) if !url.contains("://") => git_url(dir)?,
        _ => url.to_string(),
    };
    let depth = depth.map_or(0, |d| i32::try_from(d).unwrap_or(ALL));
    let result = fill(&url, path, branch, depth);
    if result.is_err() {
        // Leave nothing half-made, so the same command can be retried.
        let _ = if created {
            std::fs::remove_dir_all(path)
        } else {
            empty(path)
        };
    }
    result
}

/// A repository on this computer, as git writes it down.
fn git_url(dir: PathBuf) -> std::io::Result<String> {
    let real = crate::sys::git_path(&crate::sys::canonicalize(dir)?);
    Ok(String::from_utf8_lossy(&real).into_owned())
}

/// Remove everything in a directory that was empty before.
fn empty(dir: &Path) -> std::io::Result<()> {
    for found in std::fs::read_dir(dir)? {
        let found = found?;
        if found.file_type()?.is_dir() {
            std::fs::remove_dir_all(found.path())?;
        } else {
            std::fs::remove_file(found.path())?;
        }
    }
    Ok(())
}

fn fill(url: &str, path: &Path, branch: Option<&str>, depth: i32) -> Result<()> {
    let mut options = store::RepositoryInitOptions::new();
    options.external_template(true).no_reinit(true);
    let r = Repository::init_opts(path, &options)?;
    r.remote("origin", url)?;
    let git = Git::at(path);
    ready(&git);
    let mut remote = r.find_remote("origin")?;
    // It stays open for the fetch below, so that the server is asked only once.
    remote
        .connect(store::Direction::Fetch)
        .map_err(unreachable_remote)?;
    let usual = remote.default_branch().ok();
    let usual = usual.and_then(|name| name.as_str().ok().map(String::from));
    let heads: Vec<String> = remote
        .list()
        .map_err(unreachable_remote)?
        .iter()
        .map(|head| head.name().to_string())
        .collect();
    let has = |name: &str| heads.iter().any(|head| head == name);
    let full = match branch {
        Some(name) => [format!("refs/heads/{name}"), format!("refs/tags/{name}")]
            .into_iter()
            .find(|full| has(full))
            .ok_or_else(|| {
                Error::new(
                    "unknown_branch",
                    format!("{url} has no branch or tag '{name}'"),
                )
            })?,
        None => match usual {
            Some(name) => name,
            None if heads.is_empty() => return Ok(()), // nothing there yet
            None => {
                return Err(Error::new(
                    "unknown_branch",
                    "the remote does not say which branch is its main one; use --branch",
                ));
            }
        },
    };
    let name = full.strip_prefix("refs/heads/");
    let one;
    let mut wanted: Vec<&str> = Vec::new();
    if depth != 0 {
        // Like git, get just this branch, now and later.
        one = match name {
            Some(name) => format!("+{full}:refs/remotes/origin/{name}"),
            None => format!("+{full}:{full}"),
        };
        let mut config = r.config()?;
        config.remove_multivar("remote.origin.fetch", ".*")?;
        config.set_str("remote.origin.fetch", &one)?;
        wanted.push(&one);
    }
    get(&r, &mut remote, &wanted, false, depth)?;
    let r = git.open()?;
    let commit = match name {
        Some(name) => {
            let theirs = format!("refs/remotes/origin/{name}");
            let id = r.refname_to_id(&theirs)?;
            r.reference(&full, id, true, "clone")?;
            r.set_head(&full)?;
            git.set_config(&format!("branch.{name}.remote"), Some("origin"))?;
            git.set_config(&format!("branch.{name}.merge"), Some(&full))?;
            if branch.is_none() {
                r.reference_symbolic("refs/remotes/origin/HEAD", &theirs, true, "clone")?;
            }
            id
        }
        None => {
            let id = r.find_reference(&full)?.peel_to_commit()?.id();
            r.set_head_detached(id)?;
            id
        }
    };
    files::fill(&r, commit, &[], None)?;
    let new = commit.to_string();
    let nothing = "0".repeat(new.len());
    hooks::tell(&r, "post-checkout", &[&nothing, &new, "1"], "");
    Ok(())
}
