//! Moving files between a working tree and the repository.
//!
//! Every change is checked in full before the first file is touched, so that a refusal
//! leaves everything as it was. Files are written by several threads, and the index
//! notes their size and times, so that nobody has to read them again.

use crate::clone::Shared;
use crate::crash::note;
use crate::error::{Error, Result};
use crate::filter;
use crate::git::{Git, SKIP_WORKTREE, index_entry, raw_repo};
use crate::hooks;
use crate::names;
use crate::sparse::Sparse;
use crate::store::{
    self, Delta, DiffOptions, Index, IndexEntry, IndexTime, ObjectType, Oid, Repository, Tree,
};
use crate::sys::{self, MetadataExt, OsStrExt};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CString, OsStr};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const LINK: u32 = 0o120000;
const MODULE: u32 = 0o160000;

/// Below this many files, more threads cost more than they save.
const FEW: usize = 64;

/// One version of a file: its id and mode.
type Version = Option<(Oid, u32)>;

struct Change {
    path: Vec<u8>,
    old: Version,
    new: Version,
}

/// An entry of which only the contents are known, not what is on disk.
pub fn new_entry(path: Vec<u8>, id: Oid, mode: u32) -> IndexEntry {
    IndexEntry {
        ctime: IndexTime::new(0, 0),
        mtime: IndexTime::new(0, 0),
        dev: 0,
        ino: 0,
        mode,
        uid: 0,
        gid: 0,
        file_size: 0,
        id,
        flags: 0,
        flags_extended: 0,
        path,
    }
}

fn as_path(path: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(path))
}

fn busy(path: &[u8], why: &str) -> Error {
    Error::new(
        "workspace_busy",
        format!("nothing was changed: {} {why}", names::shown(path)),
    )
}

fn top_of(repo: &Repository) -> Result<PathBuf> {
    let top = repo.workdir();
    Ok(top
        .ok_or_else(|| Error::new("no_working_tree", "this repository has no working tree"))?
        .to_path_buf())
}

fn changes(repo: &Repository, from: &Tree, to: &Tree) -> Result<Vec<Change>> {
    let mut options = DiffOptions::new();
    options.include_typechange(true);
    let diff = repo.diff_tree_to_tree(Some(from), Some(to), Some(&mut options))?;
    Ok(diff
        .deltas()
        .filter_map(|d| {
            let (old, new) = (d.old_file(), d.new_file());
            let version =
                |f: &store::DiffFile, there: bool| there.then(|| (f.id(), u32::from(f.mode())));
            Some(Change {
                path: new.path_bytes().or(old.path_bytes())?.to_vec(),
                old: version(&old, d.status() != Delta::Added),
                new: version(&new, d.status() != Delta::Deleted),
            })
        })
        .collect())
}

/// Whether a link stands where a directory above this file has to be. What is behind it is
/// not in the working tree, and not ours to change.
fn behind_link(top: &Path, path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .any(|dir| dir != Path::new("") && top.join(dir).is_symlink())
}

/// Whether the file on disk still is what the index says.
fn unchanged(repo: &Repository, top: &Path, entry: &IndexEntry, stamp: (i32, u32)) -> Result<bool> {
    if behind_link(top, as_path(&entry.path)) {
        return Ok(false);
    }
    let path = top.join(as_path(&entry.path));
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(false);
        }
        Err(e) => return Err(e.into()),
    };
    let kind = match entry.mode {
        // Without links, a file says where it would lead.
        LINK => meta.is_symlink() || (meta.is_file() && !sys::has_links(repo)),
        // What is inside is the business of that repository.
        MODULE => return Ok(meta.is_dir()),
        mode => meta.is_file() && sys::runs_as(mode == 0o100755, &meta),
    };
    if !kind {
        return Ok(false);
    }
    let now = index_entry(entry, &meta);
    let time = |t: &IndexTime| (t.seconds(), t.nanoseconds());
    // A file as new as the index may have changed right after we looked.
    if time(&now.mtime) == time(&entry.mtime)
        && time(&now.ctime) == time(&entry.ctime)
        && now.ino == entry.ino
        && now.file_size == entry.file_size
        && time(&entry.mtime) < stamp
    {
        return Ok(true);
    }
    Ok(id_on_disk(repo, &path, &entry.path)? == entry.id)
}

/// The id that a file would have if it were stored now.
fn id_on_disk(repo: &Repository, full: &Path, path: &[u8]) -> Result<Oid> {
    if fs::symlink_metadata(full)?.is_symlink() {
        let target = fs::read_link(full)?;
        let format = repo.object_format();
        return Ok(Oid::hash_object_ext(
            ObjectType::Blob,
            &sys::git_path(&target),
            format,
        )?);
    }
    unsafe extern "C" {
        fn git_repository_hashfile(
            out: *mut store::raw::git_oid,
            repo: *mut store::raw::git_repository,
            path: *const std::ffi::c_char,
            kind: store::raw::git_object_t,
            as_path: *const std::ffi::c_char,
        ) -> std::ffi::c_int;
    }
    let bad = |_| Error::new("io", "a path contains a zero byte");
    let full = CString::new(sys::git_path(full)).map_err(bad)?;
    let path = CString::new(path).map_err(bad)?;
    // SAFETY: an id of all zeros is valid, and the strings outlive the call.
    unsafe {
        let mut out: store::raw::git_oid = std::mem::zeroed();
        let code = git_repository_hashfile(
            &mut out,
            raw_repo(repo),
            full.as_ptr(),
            store::raw::GIT_OBJECT_BLOB,
            path.as_ptr(),
        );
        if code < 0 {
            return Err(store::Error::last_error(code).into());
        }
        Ok(store::Binding::from_raw(&out as *const _))
    }
}

/// When an index file was written, to compare with the times of files.
fn stamp_of(index: &Index) -> (i32, u32) {
    index
        .path()
        .and_then(|p| fs::metadata(p).ok())
        .map_or((0, 0), |m| (m.mtime() as i32, m.mtime_nsec() as u32))
}

/// The files that changed at the same time as the index was written, or later, and are not
/// what the index says.
pub fn doubtful(repo: &Repository, index: &Index) -> Result<HashSet<Vec<u8>>> {
    let (top, stamp) = (top_of(repo)?, stamp_of(index));
    let mut all = HashSet::new();
    for entry in index.iter() {
        if (entry.mtime.seconds(), entry.mtime.nanoseconds()) >= stamp
            && !unchanged(repo, &top, &entry, stamp)?
        {
            all.insert(entry.path);
        }
    }
    Ok(all)
}

/// The index of a working tree, read again if it changed. Like git, take a file that is
/// there for present, even if the index says that it is absent on purpose. Otherwise edits
/// to it would never be seen.
pub fn index_of(repo: &Repository) -> Result<Index> {
    let mut index = repo.index()?;
    index.read(false)?;
    if Sparse::of(repo)?.is_some() {
        let top = top_of(repo)?;
        let found: Vec<_> = index
            .iter()
            .filter(|e| is_absent(e) && fs::symlink_metadata(top.join(as_path(&e.path))).is_ok())
            .map(|e| new_entry(e.path, e.id, e.mode))
            .collect();
        for entry in found {
            index.add(&entry)?;
        }
    }
    Ok(index)
}

pub fn is_absent(entry: &IndexEntry) -> bool {
    entry.flags_extended & SKIP_WORKTREE != 0
}

/// Whether a file is absent on purpose. libgit2 takes such files for deleted.
pub fn left_out(index: &Index, path: &[u8]) -> bool {
    index
        .get_path(as_path(path), 0)
        .is_some_and(|e| is_absent(&e))
}

/// Every file at or below a path in an index, or all of them, as mode, object id and path.
/// The same as `Git::files_under` gives for the tree of the index.
pub fn files_in(index: &Index, path: &str) -> Vec<(String, String, String)> {
    let path = names::bytes(path.trim_end_matches('/'));
    // Only announced with `add -N`, and so not in the tree.
    const INTENT_TO_ADD: u16 = 1 << 13;
    index
        .iter()
        .filter(|e| e.flags_extended & INTENT_TO_ADD == 0)
        .filter(|e| {
            path.is_empty()
                || e.path
                    .strip_prefix(&*path)
                    .is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
        })
        .map(|e| {
            let path = names::shown(&e.path);
            (crate::git::mode(e.mode), e.id.to_string(), path)
        })
        .collect()
}

/// The id of the tree that the index file says it holds, without reading any object. Git and
/// libgit2 keep the trees of directories in the index, and forget those of a directory as
/// soon as something in it is staged. `None` if the index does not say, or is in a form
/// that is not read here.
pub fn staged_tree(index: &Path) -> Option<Vec<u8>> {
    tree_in(&fs::read(index).ok()?).map(<[u8]>::to_vec)
}

/// `staged_tree` of the contents of an index file of a repository with SHA-1 ids.
fn tree_in(data: &[u8]) -> Option<&[u8]> {
    const ID: usize = 20;
    let number = |at: usize| {
        let bytes = data.get(at..at + 4)?;
        Some(u32::from_be_bytes(bytes.try_into().ok()?) as usize)
    };
    // Version 4 shortens the names, and is rare.
    if data.get(..4)? != b"DIRC" || !matches!(number(4)?, 2 | 3) {
        return None;
    }
    let mut at = 12;
    for _ in 0..number(8)? {
        // Ten numbers about the file, the id, and the flags.
        let fixed = 40 + ID + 2;
        let flags = data.get(at + fixed - 2..at + fixed)?;
        let flags = u16::from_be_bytes([flags[0], flags[1]]);
        let mut name = at + fixed;
        if flags & 0x4000 != 0 {
            // Only announced with `add -N`: in the index, but not in its trees.
            if data.get(name)? & 0x20 != 0 {
                return None;
            }
            name += 2;
        }
        let length = match usize::from(flags & 0x0fff) {
            0x0fff => data.get(name..)?.iter().position(|b| *b == 0)?,
            length => length,
        };
        // One to eight zero bytes make the entry a multiple of eight long.
        at += (name - at + length + 8) & !7;
    }
    // What follows are extensions, and then the checksum.
    let end = data.len().checked_sub(ID)?;
    let mut found = None;
    while at + 8 <= end {
        let (kind, size) = (data.get(at..at + 4)?, number(at + 4)?);
        let body = data.get(at + 8..(at + 8).checked_add(size)?)?;
        at += 8 + size;
        // One whose name starts in lower case changes what the entries mean.
        if !kind[0].is_ascii_uppercase() {
            return None;
        }
        if kind == b"TREE" {
            // The top comes first: no name, how many entries and subtrees, and the id.
            let body = body.strip_prefix(b"\0")?;
            let line = body.iter().position(|b| *b == b'\n')?;
            if body.first()? == &b'-' {
                return None; // forgotten
            }
            found = Some(body.get(line + 1..line + 1 + ID)?);
        }
    }
    found.filter(|_| at == end)
}

/// Change the files of a working tree from those of one tree to those of another, as
/// far as they differ. Refuses, changing nothing, if a file that would change has edits
/// that the index does not have.
pub fn switch(repo: &Repository, from: &Tree, to: &Tree) -> Result<()> {
    let top = top_of(repo)?;
    let mut index = index_of(repo)?;
    let stamp = stamp_of(&index);
    let sparse = Sparse::of(repo)?;
    let all = changes(repo, from, to)?;
    let fold = repo.config()?.get_bool("core.ignorecase").unwrap_or(false);
    let folded = |path: &[u8]| {
        if fold {
            path.to_ascii_lowercase()
        } else {
            path.to_vec()
        }
    };
    let going: HashSet<Vec<u8>> = all
        .iter()
        .filter(|c| c.old.is_some())
        .map(|c| folded(&c.path))
        .collect();

    let (mut remove, mut write, mut note) = (Vec::new(), Vec::new(), Vec::new());
    let mut before = Before::default();
    for change in &all {
        let path = &change.path;
        let known = index.get_path(as_path(path), 0);
        let version = known.as_ref().map(|e| (e.id, e.mode));
        if version == change.new && change.new.is_some() {
            continue; // already there, as after an interrupted attempt
        }
        if version != change.old {
            return Err(busy(path, "is staged with other contents"));
        }
        let absent = known
            .as_ref()
            .is_some_and(|e| e.flags_extended & SKIP_WORKTREE != 0);
        if let Some(entry) = &known
            && !absent
        {
            let there = fs::symlink_metadata(top.join(as_path(path))).is_ok();
            // One that is gone already is no loss if it is to go.
            if (there || change.new.is_some()) && !unchanged(repo, &top, entry, stamp)? {
                return Err(busy(path, "has edits that are not saved"));
            }
            if there {
                before.there.extend(index.get_path(as_path(path), 0));
            }
        }
        let Some((id, mode)) = change.new else {
            remove.push((path.clone(), absent));
            continue;
        };
        let mut entry = new_entry(path.clone(), id, mode);
        let left_out = match &sparse {
            Some(sparse) => absent || (known.is_none() && !sparse.includes(path)),
            None => false,
        };
        if left_out {
            entry.flags_extended |= SKIP_WORKTREE;
            note.push(entry);
            continue;
        }
        if known.is_none() {
            check_free(repo, &top, path, id, &going, &folded)?;
            // Else it has the same contents already.
            if !fs::symlink_metadata(top.join(as_path(path))).is_ok_and(|m| !m.is_dir()) {
                before.free.push(path.clone());
            }
        }
        write.push(entry);
    }
    check_names(repo, write.iter().chain(&note))?;

    // From here on, files change.
    let mut gone = remove.iter().filter(|(_, absent)| !absent);
    let changed = gone
        .try_for_each(|(path, _)| remove_file(&top, as_path(path)))
        .and_then(|()| write_all(repo, &top, write));
    let written = match changed {
        Ok(written) => written,
        Err(mut e) => {
            // Otherwise what is half done would pass for edits, and be in the way next time.
            if let Err(why) = put_back(repo, &top, &mut index, stamp, before) {
                e.message += &format!("; and not all files could be put back: {}", why.message);
            }
            return Err(e);
        }
    };
    for (path, _) in &remove {
        index.remove(as_path(path), 0)?;
    }
    for entry in note.iter().chain(&written) {
        index.add(entry)?;
    }
    index.write_tree_to(repo)?; // which the index then keeps
    index.write()?;
    Ok(())
}

/// What `switch` found where it is going to change files.
#[derive(Default)]
struct Before {
    there: Vec<IndexEntry>,
    /// Paths where there was nothing.
    free: Vec<Vec<u8>>,
}

/// Take back what `switch` did to files before something went wrong.
fn put_back(
    repo: &Repository,
    top: &Path,
    index: &mut Index,
    stamp: (i32, u32),
    before: Before,
) -> Result<()> {
    for path in &before.free {
        remove_file(top, as_path(path))?;
    }
    let mut lost = Vec::new();
    for entry in before.there {
        if !unchanged(repo, top, &entry, stamp)? {
            lost.push(new_entry(entry.path, entry.id, entry.mode));
        }
    }
    for entry in write_all(repo, top, lost)? {
        index.add(&entry)?;
    }
    Ok(index.write()?)
}

/// Whether a new file can be put at `path` without overwriting anything.
fn check_free(
    repo: &Repository,
    top: &Path,
    path: &[u8],
    id: Oid,
    going: &HashSet<Vec<u8>>,
    folded: &impl Fn(&[u8]) -> Vec<u8>,
) -> Result<()> {
    let in_the_way = |path: &[u8]| busy(path, "is not saved and would be overwritten");
    let goes = |path: &[u8]| going.contains(&folded(path));
    // A file or a link where a directory has to be.
    let below = as_path(path);
    let mut parents: Vec<&Path> = below.ancestors().skip(1).collect();
    parents.pop(); // the top itself
    for dir in parents.into_iter().rev() {
        match fs::symlink_metadata(top.join(dir)) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) if goes(dir.as_os_str().as_bytes()) => return Ok(()),
            Ok(_) => return Err(in_the_way(dir.as_os_str().as_bytes())),
            Err(_) => return Ok(()),
        }
    }
    let full = top.join(below);
    let Ok(meta) = fs::symlink_metadata(&full) else {
        return Ok(());
    };
    if meta.is_dir() {
        // Fine if all that is in it goes away as well.
        let mut dirs = vec![full];
        while let Some(dir) = dirs.pop() {
            for found in fs::read_dir(dir)? {
                let found = found?;
                let inner = found.path();
                if found.file_type()?.is_dir() {
                    dirs.push(inner);
                    continue;
                }
                let inner = inner.strip_prefix(top).unwrap_or(&inner);
                if !goes(&sys::git_path(inner)) {
                    return Err(in_the_way(&sys::git_path(inner)));
                }
            }
        }
        return Ok(());
    }
    if goes(path) || id_on_disk(repo, &full, path)? == id {
        return Ok(());
    }
    Err(in_the_way(path))
}

/// Refuse names that would reach outside the working tree or into `.git`, which a commit
/// made on purpose can have. libgit2 knows all the disguises.
fn check_names<'a>(repo: &Repository, all: impl Iterator<Item = &'a IndexEntry>) -> Result<()> {
    let mut scratch = Index::new_ext(repo.object_format())?;
    for entry in all {
        if !sys::can_name(&entry.path) {
            return Err(Error::new(
                "impossible_name",
                format!(
                    "nothing was changed: this system cannot have a file called {}",
                    names::shown(&entry.path)
                ),
            ));
        }
        scratch.add(&new_entry(entry.path.clone(), entry.id, entry.mode))?;
    }
    Ok(())
}

/// Remove a file, and the directories that are empty then.
pub fn remove_file(top: &Path, path: &Path) -> Result<()> {
    let full = top.join(path);
    match fs::symlink_metadata(&full) {
        // A submodule. Git leaves its files, too.
        Ok(meta) if meta.is_dir() => drop(fs::remove_dir(&full)),
        Ok(meta) => sys::remove(&full, &meta)?,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
        Err(e) => return Err(e.into()),
    }
    let here = std::env::current_dir().ok();
    for dir in path.ancestors().skip(1) {
        let dir = top.join(dir);
        // The shell of an agent may be in there.
        if dir == top || here.as_ref().is_some_and(|h| h.starts_with(&dir)) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break; // not empty
        }
    }
    Ok(())
}

/// How many threads may write files. Zero or nothing means one for each core.
fn workers(repo: &Repository) -> usize {
    let chosen = repo
        .config()
        .and_then(|c| c.get_i32("checkout.workers"))
        .unwrap_or(0);
    match usize::try_from(chosen) {
        Ok(n) if n > 0 => n,
        _ => std::thread::available_parallelism().map_or(1, |n| n.get()),
    }
}

/// Write files, replacing what is there. Returns the entries with their sizes and times.
/// The caller has checked that nothing is lost.
fn write_all(repo: &Repository, top: &Path, all: Vec<IndexEntry>) -> Result<Vec<IndexEntry>> {
    write_or_share(repo, top, all, None)
}

fn write_or_share(
    repo: &Repository,
    top: &Path,
    mut all: Vec<IndexEntry>,
    shared: Option<&Shared>,
) -> Result<Vec<IndexEntry>> {
    // These say how others are to be written, so they come first.
    let rules = |e: &IndexEntry| e.path.ends_with(b".gitattributes");
    all.sort_by_key(|e| !rules(e));
    let first = all.iter().take_while(|e| rules(e)).count();
    let mut done = Vec::with_capacity(all.len());
    for entry in &all[..first] {
        done.push(write_one(repo, top, entry, shared)?);
    }
    let rest = &all[first..];
    let threads = workers(repo).min(rest.len());
    // libgit2 remembers the rules it has read, so start anew after writing some.
    if threads <= 1 || rest.len() < FEW {
        let again;
        let repo = if first > 0 {
            again = Git::at(top).open()?;
            &again
        } else {
            repo
        };
        for entry in rest {
            done.push(write_one(repo, top, entry, shared)?);
        }
        return Ok(done);
    }
    note(format_args!("writers {threads}"));
    // Small parts, as some files are much bigger than others.
    let parts = Mutex::new(rest.chunks(rest.len().div_ceil(threads * 8).max(16)));
    let written = std::thread::scope(|scope| {
        let running: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| -> Result<Vec<IndexEntry>> {
                    let repo = Git::at(top).open()?;
                    let mut mine = Vec::new();
                    loop {
                        let part = parts.lock().unwrap_or_else(|e| e.into_inner()).next();
                        let Some(part) = part else { return Ok(mine) };
                        for entry in part {
                            mine.push(write_one(&repo, top, entry, shared)?);
                        }
                    }
                })
            })
            .collect();
        running
            .into_iter()
            .map(|w| w.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .collect::<Result<Vec<_>>>()
    })?;
    done.extend(written.into_iter().flatten());
    Ok(done)
}

fn write_one(
    repo: &Repository,
    top: &Path,
    entry: &IndexEntry,
    shared: Option<&Shared>,
) -> Result<IndexEntry> {
    let path = as_path(&entry.path);
    let full = top.join(path);
    make_parents(top, path)?;
    if entry.mode == MODULE {
        fs::create_dir_all(&full)?;
        return Ok(new_entry(entry.path.clone(), entry.id, entry.mode));
    }
    if let Some(made) = shared.and_then(|s| s.make(entry, &full)) {
        return Ok(index_entry(entry, &made));
    }
    let blob = repo.find_blob(entry.id)?;
    // Before the old file goes, as a filter can fail.
    let made = if entry.mode == LINK {
        None
    } else {
        filter::smudge(repo, path, blob.content())?
    };
    match fs::symlink_metadata(&full) {
        // Only empty directories can be left by now.
        Ok(meta) if meta.is_dir() => remove_empty(&full)?,
        Ok(meta) => sys::remove(&full, &meta)?,
        Err(_) => {}
    }
    if entry.mode == LINK && sys::has_links(repo) {
        sys::symlink(blob.content(), &full)?;
        return Ok(index_entry(entry, &fs::symlink_metadata(&full)?));
    }
    // `create_new` also refuses to follow a link that someone puts there now.
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = sys::runnable(&mut options, entry.mode == 0o100755).open(&full)?;
    file.write_all(made.as_deref().unwrap_or(blob.content()))?;
    Ok(index_entry(entry, &file.metadata()?))
}

/// Create the directories above a file, never going through a link.
fn make_parents(top: &Path, path: &Path) -> Result<()> {
    let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) else {
        return Ok(());
    };
    let mut at = top.to_path_buf();
    for part in dir.components() {
        at.push(part);
        match fs::symlink_metadata(&at) {
            Ok(meta) if meta.is_dir() => continue,
            Ok(meta) => sys::remove(&at, &meta)?,
            Err(_) => {}
        }
        match fs::create_dir(&at) {
            // Another thread was faster.
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            other => other?,
        }
    }
    Ok(())
}

fn remove_empty(dir: &Path) -> std::io::Result<()> {
    for found in fs::read_dir(dir)? {
        remove_empty(&found?.path())?;
    }
    fs::remove_dir(dir)
}

/// The files and directories that git ignores. What is in such a directory is not listed.
pub fn ignored(repo: &Repository) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut options = DiffOptions::new();
    options
        .include_ignored(true)
        // They can also be in a directory that is new, with nothing else in it.
        .include_untracked(true)
        .recurse_untracked_dirs(true);
    let diff = repo.diff_index_to_workdir(None, Some(&mut options))?;
    let (mut files, mut dirs) = (Vec::new(), Vec::new());
    for delta in diff.deltas().filter(|d| d.status() == Delta::Ignored) {
        if let Some(path) = delta.new_file().path_bytes() {
            match path.strip_suffix(b"/") {
                Some(dir) => dirs.push(as_path(dir).to_path_buf()),
                None => files.push(as_path(path).to_path_buf()),
            }
        }
    }
    Ok((files, dirs))
}

/// If more places than this may have changed, it is as well to have libgit2 look everywhere.
const MANY: usize = 2000;

/// A directory with files in the index.
#[derive(Default)]
struct Known<'a> {
    files: HashMap<&'a [u8], &'a IndexEntry>,
    dirs: HashSet<&'a [u8]>,
}

/// What a look at one directory found.
#[derive(Default)]
struct Look {
    /// Files of the index that are not as they were, or gone.
    changed: Vec<Vec<u8>>,
    /// What the index does not have. It may be ignored.
    new: Vec<Vec<u8>>,
    missing: Vec<Vec<u8>>,
    /// There is something here that only libgit2 can judge.
    unclear: bool,
}

/// Compare one directory with what the index has of it, but not what is in others below.
fn look_at(
    top: &Path,
    dir: &[u8],
    known: &Known,
    stamp: (i32, u32),
    found: &mut Look,
) -> std::io::Result<()> {
    let at = |name: &[u8]| match dir.is_empty() {
        true => name.to_vec(),
        false => [dir, b"/", name].concat(),
    };
    let full = top.join(as_path(dir));
    let mut seen = 0;
    // A link to a directory is no directory of ours.
    let is_dir = fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir());
    if is_dir {
        for child in fs::read_dir(&full)? {
            let child = child?;
            let name = sys::git_path(Path::new(&child.file_name()));
            if name == b".git" {
                // Somewhere else than at the top, it makes this another repository.
                found.unclear |= !dir.is_empty();
            } else if known.dirs.contains(name.as_slice()) {
                if !child.file_type()?.is_dir() {
                    found.unclear = true;
                }
            } else if let Some(entry) = known.files.get(name.as_slice()) {
                seen += 1;
                if !surely_same(entry, &child.metadata()?, stamp) {
                    found.changed.push(at(&name));
                }
            } else {
                found.new.push(at(&name));
            }
        }
    }
    if seen < known.files.len() {
        for (name, entry) in &known.files {
            let gone = || fs::symlink_metadata(full.join(as_path(name))).is_err();
            if !is_absent(entry) && (!is_dir || gone()) {
                found.missing.push(at(name));
            }
        }
    }
    Ok(())
}

/// Whether a file has all that the index noted about it, and was not written so late that it
/// may have changed since without that showing.
fn surely_same(entry: &IndexEntry, meta: &fs::Metadata, stamp: (i32, u32)) -> bool {
    let kind = match entry.mode {
        LINK => meta.is_symlink(),
        MODULE => false, // libgit2 looks into it
        mode => meta.is_file() && sys::runs_as(mode == 0o100755, meta),
    };
    let now = index_entry(entry, meta);
    let time = |t: &IndexTime| (t.seconds(), t.nanoseconds());
    kind && time(&now.mtime) == time(&entry.mtime)
        && time(&now.ctime) == time(&entry.ctime)
        && now.ino == entry.ino
        && now.uid == entry.uid
        && now.gid == entry.gid
        && now.file_size == entry.file_size
        && time(&entry.mtime) < stamp
}

/// Where files may differ from the index: every file that does is at or below one of these
/// places, but not all that is there has to differ. `None` if this cannot be told.
///
/// libgit2 looks at one file after the other, and most of the time nothing or little has
/// changed. This does the same comparison of times and sizes on all cores, so that libgit2
/// only has to look where something may have happened. It alone decides what did.
pub fn suspects(repo: &Repository, index: &Index) -> Result<Option<Vec<Vec<u8>>>> {
    let (top, stamp) = (top_of(repo)?, stamp_of(index));
    let entries: Vec<IndexEntry> = index.iter().collect();
    let mut dirs: HashMap<&[u8], Known> = HashMap::from([(&b""[..], Known::default())]);
    for entry in &entries {
        if (entry.flags >> 12) & 3 != 0 {
            return Ok(None); // in the middle of a merge
        }
        let cut = |path: &[u8]| path.iter().rposition(|b| *b == b'/');
        let split = |path: &'_ [u8]| cut(path).map_or((0, 0), |at| (at, at + 1));
        let (end, start) = split(&entry.path);
        let mut dir = &entry.path[..end];
        let known = dirs.entry(dir).or_default();
        known.files.insert(&entry.path[start..], entry);
        // The directories above it, up to one that is known already.
        while !dir.is_empty() {
            let (end, start) = split(dir);
            if !dirs
                .entry(&dir[..end])
                .or_default()
                .dirs
                .insert(&dir[start..])
            {
                break;
            }
            dir = &dir[..end];
        }
    }

    let all: Vec<(&[u8], &Known)> = dirs.iter().map(|(dir, known)| (*dir, known)).collect();
    let threads = match entries.len() < FEW {
        true => 1,
        false => std::thread::available_parallelism().map_or(1, |n| n.get()),
    };
    note(format_args!("scanners {threads}"));
    let parts = Mutex::new(all.chunks(all.len().div_ceil(threads * 8).max(1)));
    let work = || -> std::io::Result<Look> {
        let mut found = Look::default();
        loop {
            let next = parts.lock().unwrap_or_else(|e| e.into_inner()).next();
            let Some(part) = next else {
                return Ok(found);
            };
            for (dir, known) in part {
                look_at(&top, dir, known, stamp, &mut found)?;
            }
        }
    };
    let looks = std::thread::scope(|scope| {
        let others: Vec<_> = (1..threads).map(|_| scope.spawn(work)).collect();
        let mut looks = vec![work()];
        looks.extend(others.into_iter().map(|t| match t.join() {
            Ok(look) => look,
            Err(panic) => std::panic::resume_unwind(panic),
        }));
        looks.into_iter().collect::<std::io::Result<Vec<Look>>>()
    });
    // Something cannot be read, or changes just now. libgit2 knows what to say about that.
    let Ok(looks) = looks else {
        return Ok(None);
    };

    let (mut places, mut new, mut missing) = (Vec::new(), Vec::new(), Vec::new());
    for look in looks {
        if look.unclear {
            return Ok(None);
        }
        missing.extend(look.missing);
        places.extend(look.changed);
        new.extend(look.new);
    }
    if places.len() + new.len() + missing.len() > MANY {
        return Ok(None);
    }
    for path in new {
        if !repo.is_path_ignored(as_path(&path))? {
            // Where names can be the same but for capitals or accents, this can be a file that
            // the index has under another name.
            if missing.iter().any(|old| may_be_called(old, &path)) {
                return Ok(None);
            }
            places.push(path);
        }
    }
    places.extend(missing);
    Ok(Some(places))
}

/// Whether some systems could take `new` for the file `old`, or for a directory above it.
fn may_be_called(old: &[u8], new: &[u8]) -> bool {
    if !new.is_ascii() {
        return !old.is_ascii();
    }
    old.len() >= new.len()
        && old[..new.len()].eq_ignore_ascii_case(new)
        && old.get(new.len()).is_none_or(|b| *b == b'/')
}

/// The files that differ from the index at some places, or anywhere, and whether they are gone.
fn differences(
    repo: &Repository,
    index: &Index,
    places: Option<&[Vec<u8>]>,
    update: bool,
) -> Result<Vec<(Vec<u8>, bool)>> {
    let mut options = DiffOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_typechange(true)
        // So that a file that only got a new time is read just once.
        .update_index(update);
    if let Some(places) = places {
        if places.is_empty() {
            return Ok(Vec::new()); // naming nothing would mean everything
        }
        options.disable_pathspec_match(true);
        for path in places {
            options.pathspec(path.as_slice())?;
        }
    }
    let mut found = Vec::new();
    let diff = repo.diff_index_to_workdir(None, Some(&mut options))?;
    for delta in diff.deltas() {
        let file = delta.new_file();
        let Some(path) = file.path_bytes().or(delta.old_file().path_bytes()) else {
            continue;
        };
        let deleted = delta.status() == Delta::Deleted;
        if deleted && left_out(index, path) {
            continue;
        }
        found.push((path.to_vec(), deleted));
    }
    Ok(found)
}

/// Bring the index up to date with all files, including untracked ones, and return
/// whether anything had changed.
pub fn add_all(repo: &Repository) -> Result<bool> {
    let top = top_of(repo)?;
    let mut index = index_of(repo)?;
    let places = suspects(repo, &index)?;
    let found = differences(repo, &index, places.as_deref(), true)?;
    for (path, deleted) in &found {
        // A repository in here is listed as a directory.
        let nested = path.ends_with(b"/");
        let path = as_path(path.strip_suffix(b"/").unwrap_or(path));
        if *deleted {
            index.remove_path(path)?;
            continue;
        }
        if nested && Repository::open(top.join(path)).is_ok_and(|r| r.head().is_err()) {
            return Err(Error::new(
                "nested_repo",
                format!(
                    "{} is a repository without commits, which cannot be saved: commit in it, or \
                     add it to .gitignore",
                    path.display()
                ),
            ));
        }
        match index.add_path(path) {
            Err(e) if e.code() == store::ErrorCode::NotFound && !top.join(path).exists() => {
                // Gone since we looked, as temporary files are.
                if index.get_path(path, 0).is_some() {
                    index.remove_path(path)?;
                }
            }
            other => other?,
        }
    }
    Ok(!found.is_empty())
}

/// Make a working tree hold exactly the files of `commit`, whatever was done to them, and
/// check it out there. Also removes untracked files other than those in `keep`, and with
/// `ignored` those that are ignored.
pub fn reset(repo: &Repository, commit: Oid, ignored: bool, keep: &[PathBuf]) -> Result<()> {
    let top = top_of(repo)?;
    let old = repo.head().and_then(|h| h.peel_to_commit());
    let old = old.map_or("0".repeat(commit.to_string().len()), |c| c.id().to_string());
    let mut index = repo.index()?;
    index.read(false)?;
    index.read_tree(&repo.find_commit(commit)?.tree()?)?;
    clean(repo, &index, ignored, keep)?;
    let mut options = DiffOptions::new();
    options.include_typechange(true);
    let mut wrong = Vec::new();
    {
        let diff = repo.diff_index_to_workdir(Some(&index), Some(&mut options))?;
        for path in diff.deltas().filter_map(|d| d.old_file().path_bytes()) {
            if let Some(e) = index.get_path(as_path(path), 0) {
                wrong.push(new_entry(e.path, e.id, e.mode));
            }
        }
    }
    check_names(repo, wrong.iter())?;
    for entry in write_all(repo, &top, wrong)? {
        index.add(&entry)?;
    }
    repo.set_head_detached(commit)?;
    index.write()?;
    hooks::tell(repo, "post-checkout", &[&old, &commit.to_string(), "1"], "");
    Ok(())
}

/// Remove what is not in the index, nor at one of the paths in `keep`.
pub fn clean(repo: &Repository, index: &Index, ignored: bool, keep: &[PathBuf]) -> Result<()> {
    let mut files = HashSet::new();
    let mut dirs = HashSet::new();
    for entry in index.iter() {
        let path = as_path(&entry.path).to_path_buf();
        for dir in path.ancestors().skip(1) {
            if !dirs.insert(dir.to_path_buf()) {
                break;
            }
        }
        files.insert(path);
    }
    fn go(
        repo: &Repository,
        top: &Path,
        dir: &Path,
        (files, dirs): (&HashSet<PathBuf>, &HashSet<PathBuf>),
        ignored: bool,
        keep: &[PathBuf],
    ) -> Result<()> {
        for found in fs::read_dir(top.join(dir))? {
            let found = found?;
            let path = dir.join(found.file_name());
            if (dir.as_os_str().is_empty() && found.file_name() == ".git") || files.contains(&path)
            {
                continue;
            }
            let is_dir = found.file_type()?.is_dir();
            if is_dir && dirs.contains(&path) {
                go(repo, top, &path, (files, dirs), ignored, keep)?;
                continue;
            }
            if keep.contains(&path) || (!ignored && repo.is_path_ignored(&path)?) {
                continue;
            }
            if !is_dir {
                fs::remove_file(found.path())?;
            } else if ignored {
                fs::remove_dir_all(found.path())?;
            } else {
                // Something in it may be ignored.
                go(repo, top, &path, (files, dirs), ignored, keep)?;
                let _ = fs::remove_dir(found.path());
            }
        }
        Ok(())
    }
    go(
        repo,
        &top_of(repo)?,
        Path::new(""),
        (&files, &dirs),
        ignored,
        keep,
    )
}

/// Fill an empty working tree with the files of `commit`. Those that `known` has are there
/// already.
pub fn fill(
    repo: &Repository,
    commit: Oid,
    known: &[IndexEntry],
    shared: Option<&Shared>,
) -> Result<()> {
    let top = top_of(repo)?;
    let sparse = Sparse::of(repo)?;
    let mut index = repo.index()?;
    index.read_tree(&repo.find_commit(commit)?.tree()?)?;
    let here: HashSet<&[u8]> = known.iter().map(|e| e.path.as_slice()).collect();
    let (mut write, mut absent) = (Vec::new(), Vec::new());
    for mut entry in index.iter() {
        if here.contains(entry.path.as_slice()) {
            continue;
        }
        if sparse.as_ref().is_some_and(|s| !s.includes(&entry.path)) {
            entry.flags_extended |= SKIP_WORKTREE;
            absent.push(entry);
        } else {
            write.push(entry);
        }
    }
    check_names(repo, write.iter())?;
    let written = write_or_share(repo, &top, write, shared)?;
    if shared.is_some_and(Shared::works) {
        note("files share blocks");
    }
    for entry in known.iter().chain(&absent).chain(&written) {
        index.add(entry)?;
    }
    index.write_tree_to(repo)?;
    index.write()?;
    Ok(())
}

/// Write files of the index that are absent on purpose, and note that they are here.
pub fn bring(repo: &Repository, paths: &[impl AsRef<Path>]) -> Result<()> {
    let top = top_of(repo)?;
    let mut index = repo.index()?;
    index.read(false)?;
    let wanted: Vec<_> = paths
        .iter()
        .filter_map(|p| index.get_path(p.as_ref(), 0))
        .map(|e| new_entry(e.path, e.id, e.mode))
        .collect();
    for entry in write_all(repo, &top, wanted)? {
        index.add(&entry)?;
    }
    index.write()?;
    Ok(())
}

/// Write the files of directories that were chosen since, and take away those of others,
/// unless they have changes.
pub fn follow_choice(repo: &Repository) -> Result<()> {
    let top = top_of(repo)?;
    let mut index = repo.index()?;
    let stamp = stamp_of(&index);
    let sparse = Sparse::of(repo)?;
    let (mut missing, mut extra) = (Vec::new(), Vec::new());
    for entry in index.iter() {
        let wanted = sparse.as_ref().is_none_or(|s| s.includes(&entry.path));
        let there = fs::symlink_metadata(top.join(as_path(&entry.path))).is_ok();
        if wanted && is_absent(&entry) {
            let entry = new_entry(entry.path, entry.id, entry.mode);
            if there {
                extra.push((entry, false));
            } else {
                missing.push(entry);
            }
        } else if !wanted && !is_absent(&entry) && there && unchanged(repo, &top, &entry, stamp)? {
            extra.push((entry, true));
        }
    }
    for entry in write_all(repo, &top, missing)? {
        index.add(&entry)?;
    }
    for (mut entry, leave) in extra {
        if leave {
            remove_file(&top, as_path(&entry.path))?;
            entry.flags_extended |= SKIP_WORKTREE;
        }
        index.add(&entry)?;
    }
    index.write()?;
    Ok(())
}

/// Make the index agree with `tree`, leaving the files alone. What `other` knows about
/// files that are the same there is taken over, which saves reading them.
pub fn read_tree(repo: &Repository, tree: &Tree, other: Option<&Index>) -> Result<()> {
    let top = top_of(repo)?;
    let mut index = repo.index()?;
    index.read(false)?;
    index.read_tree(tree)?;
    let sparse = Sparse::of(repo)?;
    let mut better: BTreeMap<Vec<u8>, IndexEntry> = BTreeMap::new();
    for mut entry in index.iter() {
        if is_absent(&entry) {
            continue;
        }
        if sparse.as_ref().is_some_and(|s| !s.includes(&entry.path))
            && fs::symlink_metadata(top.join(as_path(&entry.path))).is_err()
        {
            let path = entry.path.clone();
            // Reading a tree forgets this mark, also of a file that was here once.
            entry.flags_extended |= SKIP_WORKTREE;
            better.insert(path, entry);
        } else if entry.mtime.seconds() != 0 {
            // Nothing to add.
        } else if let Some(theirs) = other.and_then(|o| o.get_path(as_path(&entry.path), 0))
            && (theirs.id, theirs.mode) == (entry.id, entry.mode)
            && theirs.flags_extended & SKIP_WORKTREE == 0
            // One that may have changed since is better read again.
            && (theirs.mtime.seconds(), theirs.mtime.nanoseconds())
                < other.map_or((0, 0), stamp_of)
        {
            better.insert(entry.path, theirs);
        }
    }
    for entry in better.values() {
        index.add(entry)?;
    }
    index.write()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim_end().into()
    }

    /// Whatever happens to the files, looking at the suspects finds what looking at all finds.
    #[test]
    fn suspects_are_all_that_differs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "-q"]);
        fs::write(
            dir.join(".gitignore"),
            "*.log\nbuilt/\nhalf/*\n!half/kept\n",
        )
        .unwrap();
        for i in 0..120 {
            let below = dir.join(format!("d{}/e{}", i % 5, i % 3));
            fs::create_dir_all(&below).unwrap();
            fs::write(below.join(format!("f{i}")), format!("{i}\n")).unwrap();
        }
        git(dir, &["add", "."]);
        git(dir, &["add", "-f", "."]);
        git(dir, &["commit", "-qm", "files"]);
        // Files as new as the index are always suspects, and this is about the others.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        git(dir, &["update-index", "--really-refresh"]);
        git(dir, &["read-tree", "HEAD"]);
        git(dir, &["update-index", "-q", "--refresh"]);

        let mut seed = 5u64;
        let mut random = move |below: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % below
        };
        let look = || {
            let repo = Repository::open(dir).unwrap();
            let [narrow, everywhere] = crate::inspect::tests::both_ways(&repo);
            assert_eq!(narrow, everywhere);
            let index = index_of(&repo).unwrap();
            let places = suspects(&repo, &index).unwrap();
            let few = differences(&repo, &index, places.as_deref(), false).unwrap();
            let all = differences(&repo, &index, None, false).unwrap();
            (places, few, all)
        };
        let (places, _, all) = look();
        assert_eq!((places, all), (Some(Vec::new()), Vec::new()));
        let mut narrow = 0;
        for round in 0..60 {
            let i = random(120);
            let below = dir.join(format!("d{}/e{}", i % 5, i % 3));
            let file = below.join(format!("f{i}"));
            let _ = fs::create_dir_all(&below);
            let what = random(9);
            match what {
                0 => drop(fs::remove_file(&file)),
                1 => drop(fs::write(&file, format!("new {round}\n"))),
                2 => drop(fs::write(below.join(format!("new{round}")), "x")),
                3 => drop(fs::write(below.join("some.log"), "x")),
                4 => {
                    fs::create_dir_all(below.join("built/x")).unwrap();
                    fs::write(below.join("built/x/y"), "x").unwrap();
                }
                5 => {
                    fs::create_dir_all(dir.join("half")).unwrap();
                    let name = ["kept", "other"][random(2) as usize];
                    fs::write(dir.join("half").join(name), "x").unwrap();
                }
                6 => {
                    // A directory where a file was.
                    let _ = fs::remove_file(&file);
                    let _ = fs::create_dir(&file);
                    fs::write(file.join("in"), "x").unwrap_or_default();
                }
                7 if round % 4 == 0 => {
                    // A file where a directory was.
                    fs::remove_dir_all(&below).unwrap();
                    fs::write(&below, "x").unwrap();
                }
                _ => drop(fs::rename(&file, below.join(format!("moved{round}")))),
            }
            let (places, few, all) = look();
            assert_eq!(few, all, "round {round}, {what}");
            narrow += usize::from(places.is_some());
            if below.is_file() {
                fs::remove_file(&below).unwrap();
            }
        }
        assert!(narrow > 40, "{narrow}");
    }

    #[test]
    fn the_tree_that_an_index_says_it_holds() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "-q"]);
        fs::create_dir_all(dir.join("d/e")).unwrap();
        for name in ["a", "d/b", "d/e/a-name-that-is-longer"] {
            fs::write(dir.join(name), name).unwrap();
        }
        let said = || {
            let tree = staged_tree(&dir.join(".git/index"))?;
            Some(tree.iter().map(|b| format!("{b:02x}")).collect::<String>())
        };
        git(dir, &["add", "."]);
        git(dir, &["commit", "-qm", "one"]);
        assert_eq!(said(), Some(git(dir, &["rev-parse", "HEAD^{tree}"])));
        // With a flag that needs the longer form of an entry.
        git(dir, &["update-index", "--skip-worktree", "a"]);
        git(dir, &["write-tree"]);
        assert_eq!(said(), Some(git(dir, &["rev-parse", "HEAD^{tree}"])));
        // A name too long for the field that gives its length.
        let long = vec!["x".repeat(200); 25].join("/");
        let id = git(dir, &["rev-parse", "HEAD:d/b"]);
        git(
            dir,
            &["update-index", "--add", "--cacheinfo", "100644", &id, &long],
        );
        // Something was staged, so the trees are not all known.
        assert_eq!(said(), None);
        let written = git(dir, &["write-tree"]);
        assert_eq!(said(), Some(written));
        fs::write(dir.join("new"), "new").unwrap();
        git(dir, &["add", "-N", "new"]);
        git(dir, &["write-tree"]);
        assert_eq!(said(), None);
        git(dir, &["rm", "-q", "--cached", "new"]);
        git(dir, &["write-tree"]);
        assert!(said().is_some());
        git(dir, &["update-index", "--index-version", "4"]);
        assert_eq!(said(), None);
        // Nothing that is cut off is taken for an index.
        git(dir, &["update-index", "--index-version", "2"]);
        let whole = fs::read(dir.join(".git/index")).unwrap();
        for length in (0..whole.len()).step_by(7) {
            assert_eq!(tree_in(&whole[..length]), None, "{length}");
        }
    }
}
