//! Getting commits from other repositories, and sending them there.

use crate::crash::note;
use crate::error::{Error, Result};
use crate::git::{Git, oid, when_free};
use crate::objects::{self, Objects};
use crate::store::{
    self, AutotagOption, FetchOptions, FetchPrune, ObjectType, Oid, PushOptions, RemoteCallbacks,
    Repository,
};
use crate::{files, hooks, transport};
use sha1::{Digest, Sha1};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashSet};
use std::io::{ErrorKind, Read, Write};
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
    if depth == 0 {
        match local(&String::from_utf8_lossy(remote.url_bytes())) {
            // If it fails, libgit2 tries it in its own way, and says what is wrong.
            Some(dir) => drop(take_new(&r, &dir, &remote, refspecs)),
            None => download(&r, &mut remote, refspecs)?,
        }
    }
    get(&r, &mut remote, refspecs, prune, depth)
}

/// `download`, from a repository on this computer. Also does nothing if anything is unusual.
fn take_new(r: &Repository, dir: &Path, remote: &store::Remote, refspecs: &[&str]) -> Result<()> {
    let (Some(wanted), Ok(there)) = (wanted_names(r, remote, refspecs), Repository::open(dir))
    else {
        return Ok(());
    };
    if r.object_format() != there.object_format() {
        return Ok(());
    }
    let odb = r.odb()?;
    let mut tips = Vec::new();
    for reference in there.references()? {
        let reference = reference?;
        let Some(id) = reference.target() else {
            continue;
        };
        if !String::from_utf8(reference.name_bytes().to_vec()).is_ok_and(|name| wanted(&name))
            || odb.exists(id)
        {
            continue;
        }
        // Such as a tag with a message.
        if there.find_commit(id).is_err() {
            return Ok(());
        }
        tips.push(id);
    }
    if tips.is_empty() {
        return Ok(());
    }
    let mut known = Vec::new();
    for reference in r.references()? {
        if let Ok(commit) = reference.and_then(|found| found.peel_to_commit())
            && there.find_commit(commit.id()).is_ok()
        {
            known.push(commit.id());
        }
    }
    store(&mut new_objects(&there, r, &tips, &known, MANY)?, r)?;
    note("took what is new");
    Ok(())
}

/// How many commits to tell a server about, at most.
const TOLD: usize = 256;
/// So many of the newest are told one by one, and older ones with growing gaps.
const NEWEST: usize = 64;
/// Older ones than this are not looked at.
const FAR: usize = 1000;

/// Get what is new on a server in a single request, so that nothing is left to ask for when
/// libgit2 then updates the refs. By itself it would offer the server the newest commits of
/// all refs, 20 with each request. In a repository with many checkpoints those are commits
/// that no server knows, and after 256 of them it gets the whole history again.
///
/// Does nothing if anything is unusual. libgit2 then does it all, in its own way.
fn download(r: &Repository, remote: &mut store::Remote, refspecs: &[&str]) -> Result<()> {
    if local(&String::from_utf8_lossy(remote.url_bytes())).is_some()
        || r.object_format() != store::ObjectFormat::Sha1
        || r.is_shallow()
    {
        return Ok(());
    }
    let Some(wanted) = wanted_names(r, remote, refspecs) else {
        return Ok(());
    };
    let told = told(r, remote)?;
    if told.is_empty() {
        return Ok(());
    }
    // It stays open for libgit2, so that the server is asked for its list only once.
    remote
        .connect(store::Direction::Fetch)
        .map_err(unreachable_remote)?;
    let Some(server) = transport::server() else {
        return Ok(());
    };
    let able = server.abilities();
    if !able.iter().any(|a| a == "side-band-64k") {
        return Ok(());
    }
    let odb = r.odb()?;
    let heads = remote.list().map_err(unreachable_remote)?;
    let wants: BTreeSet<Oid> = heads
        .iter()
        .filter(|head| wanted(head.name()) && !odb.exists(head.oid()))
        .map(|head| head.oid())
        .collect();
    if wants.is_empty() {
        return Ok(());
    }

    let packet = |line: String| format!("{:04x}{line}", line.len() + 4);
    // As libgit2 asks for them.
    let mut asked = String::new();
    for ability in [
        "multi_ack_detailed",
        "side-band-64k",
        "include-tag",
        "thin-pack",
        "ofs-delta",
    ] {
        if able.iter().any(|a| a == ability) {
            asked += &format!(" {ability}");
        }
    }
    if able.iter().any(|a| a.starts_with("agent=")) {
        asked += concat!(" agent=git/fit-", env!("CARGO_PKG_VERSION"));
    }
    let mut request = String::new();
    for id in &wants {
        request += &packet(format!("want {id}{asked}\n"));
        asked.clear(); // only once
    }
    request += "0000";
    for id in told {
        request += &packet(format!("have {id}\n"));
    }
    request += &packet("done\n".into());
    let answer = server
        .ask(request.into_bytes())
        .map_err(unreachable_remote)?;
    // The same checks as when libgit2 receives a pack: it is the one that reads it.
    let mut pack = odb.packwriter()?;
    receive(answer, |data| {
        pack.write_all(data).map_err(unreachable_remote)
    })?;
    pack.commit().map_err(unreachable_remote)?;
    if wants.iter().any(|id| !odb.exists(*id)) {
        return Err(unreachable_remote("the server did not send all commits"));
    }
    Ok(())
}

/// Which refs of a remote are to be fetched. `None` if that is not easy to say.
fn wanted_names(
    r: &Repository,
    remote: &store::Remote,
    refspecs: &[&str],
) -> Option<impl Fn(&str) -> bool + use<>> {
    let own: Vec<String>;
    let mut all: Vec<&str> = refspecs.to_vec();
    if all.is_empty() {
        // Not only the tags that belong to what is fetched.
        let tags = format!("remote.{}.tagopt", remote.name().ok()??);
        if r.config().ok()?.get_string(&tags).is_ok() {
            return None;
        }
        let configured = remote.fetch_refspecs().ok()?;
        own = configured
            .iter_bytes()
            .map(|spec| String::from_utf8(spec.to_vec()).ok())
            .collect::<Option<_>>()?;
        all = own.iter().map(String::as_str).collect();
    }
    let mut from = Vec::new();
    for spec in all {
        let name = spec.strip_prefix('+').unwrap_or(spec).split(':').next()?;
        let (before, after) = match name.split_once('*') {
            Some((before, after)) => (before, Some(after.to_string())),
            None => (name, None),
        };
        // Others are short names, or say what not to fetch.
        if !before.starts_with("refs/") || after.as_ref().is_some_and(|a| a.contains('*')) {
            return None;
        }
        from.push((before.to_string(), after));
    }
    (!from.is_empty()).then_some(move |name: &str| {
        let matches = |(before, after): &(String, Option<String>)| match after {
            Some(after) => {
                let rest = name.strip_prefix(before.as_str());
                rest.is_some_and(|rest| rest.ends_with(after.as_str()))
            }
            None => name == before,
        };
        // A list also has names such as refs/tags/v1^{}.
        crate::rules::is_ref_name(name) && from.iter().any(matches)
    })
}

/// The commits to tell a server about: those that it most likely has, first of all what
/// it had the last time. Those of fit's own refs are not on any server.
fn told(r: &Repository, remote: &store::Remote) -> Result<Vec<Oid>> {
    let name = remote.name().ok().flatten().unwrap_or_default();
    let (mut told, mut seen) = (Vec::new(), HashSet::new());
    let mut walk = r.revwalk()?;
    walk.set_sorting(store::Sort::TIME)?;
    for (i, prefix) in [
        &*format!("refs/remotes/{name}/"),
        "refs/remotes/",
        "refs/heads/",
        "refs/tags/",
    ]
    .into_iter()
    .enumerate()
    {
        for reference in r.references_glob(&format!("{prefix}*"))? {
            // One that is broken is no help, but no reason to stop either.
            let Ok(commit) = reference.and_then(|found| found.peel_to_commit()) else {
                continue;
            };
            walk.push(commit.id())?;
            if i == 0 && told.len() < TOLD / 2 && seen.insert(commit.id()) {
                told.push(commit.id());
            }
        }
    }
    let mut next = 0;
    for (i, id) in walk.enumerate().take(FAR) {
        // What is missing is found out when it matters.
        let Ok(id) = id else { break };
        if told.len() == TOLD {
            break;
        }
        if i < next {
            continue;
        }
        next = i + 1 + i.saturating_sub(NEWEST) / 8;
        if seen.insert(id) {
            told.push(id);
        }
    }
    Ok(told)
}

/// Read the answer of a server, which has the pack in packets.
fn receive(mut from: impl Read, mut store: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    let mut packet = Vec::new();
    let mut started = false;
    let bad = |_| unreachable_remote("the server sent something that makes no sense");
    loop {
        let mut length = [0; 4];
        from.read_exact(&mut length).map_err(|e| match e.kind() {
            ErrorKind::UnexpectedEof => unreachable_remote("the connection ended too early"),
            _ => unreachable_remote(e),
        })?;
        let length = std::str::from_utf8(&length).map_err(|_| bad(()))?;
        let length = usize::from_str_radix(length, 16).map_err(|_| bad(()))?;
        if length == 0 && started {
            break;
        }
        packet.resize(length.checked_sub(4).ok_or(()).map_err(bad)?, 0);
        from.read_exact(&mut packet).map_err(unreachable_remote)?;
        let shown = |text: &[u8]| String::from_utf8_lossy(text).trim().to_string();
        match packet.split_first() {
            // Which of the commits it has.
            _ if !started && (packet.starts_with(b"ACK ") || packet.starts_with(b"NAK")) => {}
            Some((1, data)) => {
                started = true;
                store(data)?;
            }
            Some((2, _)) => started = true, // how far it is
            Some((3, why)) => return Err(unreachable_remote(shown(why))),
            _ => match packet.strip_prefix(b"ERR ") {
                Some(why) => return Err(unreachable_remote(shown(why))),
                None => return Err(bad(())),
            },
        }
    }
    // Only at the end does curl say whether all went well.
    std::io::copy(&mut from, &mut std::io::sink()).map_err(unreachable_remote)?;
    Ok(())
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

/// Take over the packs of another repository on this computer into one that is new. By itself
/// libgit2 would look for the smallest form of each object again, which takes longer than all
/// else. Like git, share the files if they are on the same disk.
///
/// Unlike git, check that no byte of them was damaged, by the checksums they end with, and that
/// nothing is missing. The id of each object was compared with its content when it came in there.
///
/// An error only says that this cannot be done in this way, and that what is here is not all.
fn copy_packs(from: &Path, to: &Repository) -> Result<()> {
    let from = Repository::open(from)?;
    let odd = |why: &str| Err(Error::new("git_failed", why));
    let dir = from.commondir().join("objects");
    if from.is_shallow()
        || from.object_format() != store::ObjectFormat::Sha1
        || dir.join("info/alternates").exists()
    {
        return odd("not all of it is there");
    }
    let mut packs = Vec::new();
    for file in std::fs::read_dir(dir.join("pack"))? {
        let path = file?.path();
        let end = path.extension().unwrap_or_default();
        if end == "promisor" {
            return odd("a part of it is elsewhere");
        } else if end == "pack" && path.with_extension("idx").exists() {
            packs.push(path);
        }
    }
    let here = to.commondir().join("objects");
    std::fs::create_dir_all(here.join("pack"))?;
    crate::commands::in_parallel(&packs, |pack| take_pack(pack, &here.join("pack")))?;
    let [theirs, ours] = [&dir, &here].map(|dir| Objects::at(dir, from.object_format()));
    let Some(others) = not_packed(&from, &theirs, &ours)? else {
        return odd("something is missing");
    };
    let mut pack = from.packbuilder()?;
    pack.set_threads(0); // one for each core
    for id in others {
        pack.insert_object(id, None)?;
    }
    store(&mut pack, to)?;
    note("took the packs");
    Ok(())
}

/// Have a pack in `dir`, with its index, and check both.
fn take_pack(pack: &Path, dir: &Path) -> Result<()> {
    let damaged = || Error::new("git_failed", format!("{} is damaged", pack.display()));
    let take = |file: &Path| -> Result<PathBuf> {
        let new = dir.join(file.file_name().unwrap_or_default());
        // Git never changes such a file, it only removes it. Windows does not remove one that is
        // read-only, and to allow that would also change the other.
        if cfg!(windows) || std::fs::hard_link(file, &new).is_err() {
            std::fs::copy(file, &new)?;
        }
        Ok(new)
    };
    // Whoever finds an index looks for its pack.
    let new = take(pack)?;
    let index = take(&pack.with_extension("idx"))?;
    let sum = ending(&new)?.ok_or_else(damaged)?;
    // An index ends with the checksum of its pack, and then its own.
    let whole = ending(&index)?.is_some();
    let index = std::fs::read(index)?;
    let about = index.len().checked_sub(40).map(|at| &index[at..at + 20]);
    match whole && about == Some(&sum[..]) {
        true => Ok(()),
        false => Err(damaged()),
    }
}

/// The checksum at the end of a file, if it is that of all before.
fn ending(file: &Path) -> Result<Option<[u8; 20]>> {
    let mut file = std::fs::File::open(file)?;
    let Some(mut left) = file.metadata()?.len().checked_sub(20) else {
        return Ok(None);
    };
    let (mut hash, mut part) = (Sha1::new(), vec![0; 1 << 20]);
    while left > 0 {
        let most = usize::try_from(left).map_or(part.len(), |left| left.min(part.len()));
        file.read_exact(&mut part[..most])?;
        hash.update(&part[..most]);
        left -= most as u64;
    }
    let mut sum = [0; 20];
    file.read_exact(&mut sum)?;
    Ok((hash.finalize()[..] == sum).then_some(sum))
}

/// Of all that belongs to the branches and tags of `from`, what is not in the packs that were
/// taken. Loose objects that belong to none, such as old checkpoints, are not needed: there can
/// be thousands. `None` if something is nowhere.
fn not_packed(from: &Repository, theirs: &Objects, ours: &Objects) -> Result<Option<Vec<Oid>>> {
    const MODULE: u32 = 0o160000;
    let mut next = Vec::new();
    for prefix in ["refs/heads/*", "refs/tags/*"] {
        for reference in from.references_glob(prefix)? {
            next.extend(reference?.target());
        }
    }
    let mut seen: HashSet<Oid> = next.iter().copied().collect();
    let mut others = Vec::new();
    while let Some(id) = next.pop() {
        let found = if ours.has(id) {
            ours.read(id)
        } else {
            others.push(id);
            theirs.read(id)
        };
        let Ok((kind, content)) = found else {
            return Ok(None);
        };
        match kind {
            ObjectType::Commit => {
                let tree = objects::first_id(&content, "tree");
                let all = tree.into_iter().chain(objects::ids(&content, "parent"));
                next.extend(all.filter(|id| seen.insert(*id)));
            }
            ObjectType::Tag => {
                let inner = objects::first_id(&content, "object");
                next.extend(inner.filter(|id| seen.insert(*id)));
            }
            ObjectType::Tree => {
                let Ok(items) = objects::items(&content, id.as_bytes().len()) else {
                    return Ok(None);
                };
                for item in items.iter().filter(|item| item.mode != MODULE) {
                    if !seen.insert(item.id) {
                        continue;
                    }
                    if item.is_dir() {
                        next.push(item.id);
                    } else if !ours.has(item.id) {
                        if !theirs.has(item.id) {
                            return Ok(None);
                        }
                        others.push(item.id);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(Some(others))
}

/// With more new objects than this, as if a big directory got another name, it pays to look for
/// those that are only somewhere else now.
const MANY: usize = 10_000;

/// What `to`, which has the `known` commits, lacks of others. For that, libgit2 reads all
/// directories of the known ones, which in a big repository takes longer than all else. This
/// compares each new commit with its parents instead, and so only reads what differs.
fn new_objects<'a>(
    from: &'a Repository,
    to: &Repository,
    tips: &[Oid],
    known: &[Oid],
    many: usize,
) -> Result<store::PackBuilder<'a>> {
    let walk = || -> Result<_> {
        let mut walk = from.revwalk()?;
        for id in tips {
            walk.push(*id)?;
        }
        for id in known {
            walk.hide(*id)?;
        }
        Ok(walk)
    };
    let mut pack = from.packbuilder()?;
    pack.set_threads(0); // one for each core
    let mut seen = HashSet::new();
    // Where the history is cut off, the parents of a commit may be missing.
    let mut quick = !from.is_shallow() && !to.is_shallow();
    if quick {
        for id in walk()? {
            let commit = from.find_commit(id?)?;
            let parents = commit.parents().map(|parent| parent.tree());
            let parents: Vec<_> = parents.collect::<std::result::Result<_, _>>()?;
            pack.insert_object(commit.id(), None)?;
            insert_changed(from, &mut pack, &commit.tree()?, &parents, &mut seen)?;
            if seen.len() > many {
                quick = false;
                break;
            }
        }
    }
    if !quick {
        pack = from.packbuilder()?;
        pack.set_threads(0);
        pack.insert_walk(&mut walk()?)?;
    }
    Ok(pack)
}

/// Add a directory, without what one of `others`, the same directory in other commits, has at the
/// same place.
fn insert_changed(
    from: &Repository,
    pack: &mut store::PackBuilder,
    tree: &store::Tree,
    others: &[store::Tree],
    seen: &mut HashSet<Oid>,
) -> Result<()> {
    // What was left out of one that was seen is in a commit that is known, or is sent too.
    if others.iter().any(|other| other.id() == tree.id()) || !seen.insert(tree.id()) {
        return Ok(());
    }
    pack.insert_object(tree.id(), None)?;
    for entry in tree {
        let same: Vec<_> = others
            .iter()
            .filter_map(|other| other.get_name_bytes(entry.name_bytes()))
            .collect();
        if same.iter().any(|other| other.id() == entry.id()) {
            continue;
        }
        match entry.kind() {
            Some(ObjectType::Tree) => {
                let others: Vec<_> = same
                    .iter()
                    .filter(|other| other.kind() == Some(ObjectType::Tree))
                    .map(|other| from.find_tree(other.id()))
                    .collect::<std::result::Result<_, _>>()?;
                insert_changed(from, pack, &from.find_tree(entry.id())?, &others, seen)?;
            }
            Some(ObjectType::Blob) if seen.insert(entry.id()) => {
                pack.insert_object(entry.id(), None)?;
            }
            _ => {} // a submodule, whose commits are elsewhere
        }
    }
    Ok(())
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
                // Nothing to send, so stop here and spare the server a second request.
                Ok(false) => {
                    *same.borrow_mut() = true;
                    return Err(store::Error::from_str("it is there already"));
                }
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
    let same = same.into_inner();
    if !same {
        result.map_err(unreachable_remote)?;
    }
    track(&r, &remote, change.name, new)?;
    Ok(!same)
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
                when_free(|| r.reference(&ours, new, true, "update by push").map(drop))?;
            }
            None => match r.find_reference(&ours) {
                Err(e) if e.code() == store::ErrorCode::NotFound => {}
                other => {
                    let mut found = other?;
                    when_free(|| found.delete())?;
                }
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
        let object = r.find_object(new, None)?;
        let tip = object.peel_to_commit()?.id();
        let mut known = Vec::new();
        for reference in there.references()? {
            if let Ok(commit) = reference?.peel_to_commit()
                && r.find_commit(commit.id()).is_ok()
            {
                known.push(commit.id());
            }
        }
        let mut pack = new_objects(r, &there, &[tip], &known, MANY)?;
        if object.as_tag().is_some() {
            pack.insert_object(new, None)?;
        }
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
            when_free(|| {
                there
                    .reference_matching(name, new, true, old, "push")
                    .map(drop)
            })?;
        }
        (Some(new), None) => {
            when_free(|| there.reference(name, new, false, "push").map(drop))?;
        }
        (None, _) => {
            let mut found = there.find_reference(name)?;
            when_free(|| found.delete())?;
        }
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
    if depth == 0
        && let Some(dir) = local(url)
    {
        let own = git.open()?;
        if copy_packs(&dir, &own).is_err() {
            // Start anew below, which also says what is wrong. With some of the objects here,
            // it would not look for the others.
            drop(own);
            empty(&r.commondir().join("objects/pack"))?;
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let mut command = Command::new("git");
        for role in ["AUTHOR", "COMMITTER"] {
            command.env(format!("GIT_{role}_NAME"), "Tester");
            command.env(format!("GIT_{role}_EMAIL"), "tester@example.com");
        }
        let out = command.arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// Files and directories come, go and move, with merges. Git finds nothing missing in a
    /// repository that only gets what is said to be new.
    #[test]
    fn nothing_is_missing_after_sending_what_is_new() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, other) = (tmp.path().join("one"), tmp.path().join("other"));
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        git(tmp.path(), &["init", "-q", "--bare", "other"]);
        let mut seed = 11u64;
        let mut random = move |below: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % below
        };
        let places = ["a", "a/b", "a/b/c", "d", "d/b", "e/f"];
        let mut known: Vec<Oid> = Vec::new();
        for round in 0..24 {
            for step in 0..=random(3) {
                let aside = round > 0 && random(3) == 0;
                if aside {
                    git(&dir, &["checkout", "-q", "-b", "side"]);
                }
                let place = dir.join(places[random(places.len())]);
                let to = dir.join(places[random(places.len())]);
                // What cannot be done, as there is something else in the way, is left out.
                let _ = match random(5) {
                    0 => fs::remove_dir_all(&place),
                    1 => fs::rename(&place, &to),
                    _ => Ok(()),
                };
                fs::create_dir_all(&place).unwrap();
                // Often the same contents as somewhere else, or as before.
                let text = format!("{}\n", random(6));
                fs::write(place.join(format!("f{}", random(4))), text).unwrap();
                git(&dir, &["add", "-A"]);
                let message = format!("{round} {step}");
                git(&dir, &["commit", "-q", "--allow-empty", "-m", &message]);
                if aside {
                    git(&dir, &["checkout", "-q", "main"]);
                    fs::write(dir.join("top"), &message).unwrap();
                    git(&dir, &["add", "-A"]);
                    git(&dir, &["commit", "-q", "-m", "main"]);
                    git(&dir, &["merge", "-q", "-m", "merge", "side"]);
                    git(&dir, &["branch", "-q", "-D", "side"]);
                }
            }
            let tip = oid(&git(&dir, &["rev-parse", "HEAD"])).unwrap();
            let from = Repository::open(&dir).unwrap();
            let to = Repository::open(&other).unwrap();
            // Every third time there are too many of them.
            let many = if round % 3 == 2 { 1 } else { MANY };
            let mut pack = new_objects(&from, &to, &[tip], &known, many).unwrap();
            store(&mut pack, &to).unwrap();
            git(&other, &["update-ref", "refs/heads/main", &tip.to_string()]);
            git(&other, &["fsck", "--strict"]);
            known = vec![tip];
        }
    }

    /// One edit in a big tree takes its commit, the directories above it, and itself.
    #[test]
    fn only_what_differs_is_sent() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "-q", "-b", "main"]);
        for i in 0..30 {
            let place = dir.join(format!("p{}/m{i}", i % 3));
            fs::create_dir_all(&place).unwrap();
            fs::write(place.join("file"), format!("{i}\n")).unwrap();
        }
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "one"]);
        let before = oid(&git(dir, &["rev-parse", "HEAD"])).unwrap();
        fs::write(dir.join("p1/m4/file"), "edited\n").unwrap();
        git(dir, &["commit", "-q", "-a", "-m", "two"]);
        let after = oid(&git(dir, &["rev-parse", "HEAD"])).unwrap();
        let repo = Repository::open(dir).unwrap();
        let pack = new_objects(&repo, &repo, &[after], &[before], MANY).unwrap();
        assert_eq!(pack.object_count(), 5);
        // All of it, if nothing is known.
        let pack = new_objects(&repo, &repo, &[after], &[], MANY).unwrap();
        let all = git(dir, &["rev-list", "--objects", "HEAD"]);
        assert_eq!(pack.object_count(), all.lines().count());
    }
}
