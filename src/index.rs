//! Reading an index file, and noting edits in it, without libgit2.
//!
//! Commands start all the time, and each has to know what fit knew about the files. libgit2
//! takes several milliseconds for that with 10,000 files: it copies every entry, and computes a
//! checksum of the whole file when it reads it and again when it writes it. Here the file stays
//! as it is, and an edit changes the few bytes that are about it. For a file that is new or gone,
//! its entry comes in or out, and the list of the trees is made anew.
//!
//! Whatever is not usual gives `None`, and is left to libgit2: another version or kind of
//! index, a merge that is not finished, files that are absent on purpose.

use crate::error::Result;
use crate::exchange::Exchange;
use crate::files::{self, Differing, Look, Noted, Suspects};
use crate::git::{Change, Git, SKIP_WORKTREE};
use crate::listings::Listings;
use crate::store::{self, Index, IndexEntry, IndexTime, ObjectFormat, Oid, Repository, Tree};
use crate::sys::{self, Mapped, OsStrExt};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// Only repositories with SHA-1 ids are read here.
const ID: usize = 20;
/// Ten numbers about the file, the id, and the flags.
const FIXED: usize = 40 + ID + 2;

const FILE: u32 = 0o100644;
const PROGRAM: u32 = 0o100755;

/// What the file holds. Git never changes one that is there: it puts another in its place.
enum Bytes {
    Mapped(Mapped),
    #[cfg(test)]
    Given(Vec<u8>),
}

impl std::ops::Deref for Bytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Mapped(bytes) => bytes,
            #[cfg(test)]
            Self::Given(bytes) => bytes,
        }
    }
}

/// Bytes to put in the place of those that are there, in order. Where a file is new, that place
/// is empty.
pub type Edits = Vec<(Range<usize>, Vec<u8>)>;

/// What to note about a file, and what is in it.
pub type Stored = ([u32; 10], Oid);

/// A file, and its mode and contents now, or `None` if it is gone.
type Version<'a> = (&'a [u8], Option<(u32, Oid)>);

/// The mode of a directory in a tree.
const DIR: i32 = 0o040000;

/// From so many files on, storing them is shared out. A command that only looks has less, and
/// keeps them in the memory of one repository.
const SEVERAL: usize = 20;

/// Where the ids of the directories come from once files have changed.
enum Trees<'a> {
    /// They are made, out of the tree that the index has now.
    Before(&'a Tree<'a>),
    /// They are there: the new tree, and all directories in it that are not as before.
    After(Oid, &'a [(Vec<u8>, Option<Oid>)]),
}

pub struct IndexFile {
    data: Bytes,
    /// Where each entry begins.
    entries: Vec<u32>,
    /// Where the last one ends.
    end: usize,
    /// Where the trees of the directories are, if they are there.
    trees: Option<Range<usize>>,
    /// Whether it has nothing else, such as something that counts the entries.
    plain: bool,
    /// When it was written.
    pub stamp: (i32, u32),
}

/// One file in it.
#[derive(Clone, Copy)]
pub struct Entry<'a> {
    pub path: &'a [u8],
    pub mode: u32,
    id: &'a [u8],
}

impl Entry<'_> {
    pub fn id(&self) -> Result<Oid> {
        Ok(Oid::from_bytes(self.id)?)
    }
}

fn number(data: &[u8], at: usize) -> Option<u32> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

/// The path of the entry that begins here.
fn path_at(data: &[u8], entry: usize) -> Option<&[u8]> {
    let name = entry + FIXED;
    let flags = data.get(name - 2..name)?;
    let length = match usize::from(u16::from_be_bytes([flags[0], flags[1]]) & 0x0fff) {
        // It does not fit in there.
        0x0fff => data.get(name..)?.iter().position(|b| *b == 0)?,
        length => length,
    };
    data.get(name..name + length)
}

/// The tree of one directory, as the index keeps it.
struct Kept {
    /// Where its id is. `None` if it was forgotten, as something below was staged.
    id: Option<usize>,
    /// How many files are in it and below.
    files: usize,
    children: usize,
    name: Range<usize>,
}

impl IndexFile {
    pub fn read(path: &Path, format: ObjectFormat) -> Option<Self> {
        if format != ObjectFormat::Sha1 {
            return None;
        }
        // The time first: if it is replaced meanwhile, more files seem to be too new.
        let stamp = files::stamp_at(path)?;
        Self::parse(Bytes::Mapped(Mapped::open_replaceable(path)?), stamp)
    }

    fn parse(data: Bytes, stamp: (i32, u32)) -> Option<Self> {
        // Version 4 shortens the names, and is rare.
        if data.get(..4)? != b"DIRC" || !matches!(number(&data, 4)?, 2 | 3) {
            return None;
        }
        let count = number(&data, 8)? as usize;
        let mut entries = Vec::with_capacity(count.min(data.len() / FIXED));
        let mut at = 12;
        for _ in 0..count {
            let flags = data.get(at + FIXED - 2..at + FIXED)?;
            let flags = u16::from_be_bytes([flags[0], flags[1]]);
            // In the middle of a merge, or with more flags: absent, or only announced.
            if flags & 0x7000 != 0 {
                return None;
            }
            let name = path_at(&data, at)?;
            entries.push(u32::try_from(at).ok()?);
            // One to eight zero bytes make the entry a multiple of eight long.
            at += (FIXED + name.len() + 8) & !7;
        }
        // What follows are extensions, and then the checksum.
        let entries_end = at;
        let end = data.len().checked_sub(ID)?;
        let (mut trees, mut plain) = (None, true);
        while at + 8 <= end {
            let (kind, size) = (data.get(at..at + 4)?, number(&data, at + 4)? as usize);
            let body = at + 8..(at + 8).checked_add(size)?;
            data.get(body.clone())?;
            // One whose name starts in lower case changes what the entries mean.
            if !kind[0].is_ascii_uppercase() {
                return None;
            }
            if kind == b"TREE" && trees.is_none() {
                trees = Some(body.clone());
            } else {
                plain = false;
            }
            at = body.end;
        }
        (at == end).then_some(Self {
            data,
            entries,
            end: entries_end,
            trees,
            plain,
            stamp,
        })
    }

    pub fn entries(&self) -> impl Iterator<Item = Entry<'_>> {
        self.paths().map(|(path, at)| Entry {
            path,
            mode: self.number(at + 24),
            id: &self.data[at + 40..at + 40 + ID],
        })
    }

    fn path(&self, entry: usize) -> &[u8] {
        path_at(&self.data, entry).unwrap_or_default()
    }

    /// Which entry is about a file, or else before which one it belongs.
    fn find(&self, path: &[u8]) -> std::result::Result<usize, usize> {
        let found = |at: &u32| self.path(*at as usize).cmp(path);
        self.entries.binary_search_by(found)
    }

    /// Where an entry is, or where the last one ends.
    fn place(&self, i: usize) -> usize {
        self.entries.get(i).map_or(self.end, |at| *at as usize)
    }

    /// Whether this is a file or link that the index has, and not another repository.
    pub fn has_file(&self, path: &[u8]) -> bool {
        let mode = |i| self.number(self.place(i) + 24);
        self.find(path)
            .is_ok_and(|i| matches!(mode(i), FILE | PROGRAM | files::LINK))
    }

    /// Every path, and what to ask `noted` for.
    fn paths(&self) -> impl Iterator<Item = (&[u8], usize)> {
        let one = |at: &u32| (self.path(*at as usize), *at as usize);
        self.entries.iter().map(one)
    }

    /// What was noted about a file.
    #[inline]
    fn noted(&self, entry: usize) -> Noted {
        let n = |i: usize| self.number(entry + 4 * i);
        Noted {
            ctime: (n(0) as i32, n(1)),
            mtime: (n(2) as i32, n(3)),
            ino: n(5),
            mode: n(6),
            uid: n(7),
            gid: n(8),
            size: n(9),
            absent: false,
        }
    }

    /// `files::scan`, for the files that are in here.
    pub fn scan(
        &self,
        top: &Path,
        how: Look,
        listings: Option<Listings>,
        ignored: impl Fn(&Path) -> Result<bool>,
    ) -> Result<Option<Suspects>> {
        let noted = |entry: &usize| self.noted(*entry);
        files::scan(top, self.paths(), noted, how, listings, ignored)
    }

    /// `parse` has checked that all entries are there.
    #[inline]
    fn number(&self, at: usize) -> u32 {
        number(&self.data, at).unwrap_or_default()
    }

    /// The next directory in the list of trees, and where the one after it begins.
    fn kept(&self, at: usize) -> Option<(Kept, usize)> {
        let end = self.trees.as_ref()?.end;
        let rest = self.data.get(at..end)?;
        let name = rest.iter().position(|b| *b == 0)?;
        let line = name + 1 + rest[name + 1..].iter().position(|b| *b == b'\n')?;
        let text = std::str::from_utf8(&rest[name + 1..line]).ok()?;
        let (files, children) = text.split_once(' ')?;
        let known = !files.starts_with('-');
        let next = at + line + 1 + if known { ID } else { 0 };
        let kept = Kept {
            id: known.then_some(at + line + 1),
            files: if known { files.parse().ok()? } else { 0 },
            children: children.parse().ok()?,
            name: at..at + name,
        };
        (next <= end).then_some((kept, next))
    }

    /// The tree with all the files, if the index says which it is.
    pub fn tree(&self) -> Option<Oid> {
        let (top, _) = self.kept(self.trees.as_ref()?.start)?;
        let id = top.id.filter(|_| top.name.is_empty())?;
        Oid::from_bytes(&self.data[id..id + ID]).ok()
    }

    /// Where the ids of all directories are, by path, and how many files each has.
    fn places(&self) -> Option<BTreeMap<Vec<u8>, (usize, usize)>> {
        let mut all = BTreeMap::new();
        let mut at = self.trees.as_ref()?.start;
        // The directories we are in, each with how many more it has.
        let mut within: Vec<(Vec<u8>, usize)> = Vec::new();
        loop {
            let (kept, next) = self.kept(at)?;
            at = next;
            let name = &self.data[kept.name];
            let path = match within.last_mut() {
                None => Vec::new(),
                Some((above, left)) => {
                    *left -= 1;
                    joined(above, name)
                }
            };
            if let Some(id) = kept.id {
                all.insert(path.clone(), (id, kept.files));
            }
            within.push((path, kept.children));
            while within.last().is_some_and(|(_, left)| *left == 0) {
                within.pop();
            }
            if within.is_empty() {
                return Some(all);
            }
        }
    }

    /// The contents and the mode of a file.
    pub fn version(&self, path: &[u8]) -> Option<(Oid, u32)> {
        let at = self.place(self.find(path).ok()?);
        let id = Oid::from_bytes(&self.data[at + 40..at + 40 + ID]).ok()?;
        Some((id, self.number(at + 24)))
    }

    /// An entry in the form of libgit2.
    pub fn entry(&self, path: &[u8]) -> Option<IndexEntry> {
        let (id, mode) = self.version(path)?;
        let at = self.place(self.find(path).ok()?);
        let n = |i: usize| self.number(at + 4 * i);
        Some(IndexEntry {
            ctime: IndexTime::new(n(0) as i32, n(1)),
            mtime: IndexTime::new(n(2) as i32, n(3)),
            dev: n(4),
            ino: n(5),
            uid: n(7),
            gid: n(8),
            file_size: n(9),
            ..files::new_entry(path.to_vec(), id, mode)
        })
    }

    /// How the index has to change after the files of its working tree were exchanged. `None` if
    /// it is not as it was before that, or if libgit2 has to do it.
    pub fn exchanged(&self, repo: &Repository, done: &Exchange) -> Result<Option<Edits>> {
        let as_before = |(change, _): &(Change, _)| self.version(&change.path) == change.old;
        let (Some(tree), true) = (self.tree(), done.files.iter().all(as_before)) else {
            return Ok(None);
        };
        let (mut files, mut stored, mut gone) = (Vec::new(), Vec::new(), Vec::new());
        for (change, now) in &done.files {
            match now {
                Some(now) => {
                    files.push((change.path.as_slice(), change.old.is_none()));
                    stored.push(*now);
                }
                None => gone.push(change.path.clone()),
            }
        }
        let old;
        let trees = if tree == done.from {
            Trees::After(done.to, &done.dirs)
        } else {
            // With edits that were kept, its directories are in neither of the two.
            old = repo.find_tree(tree)?;
            Trees::Before(&old)
        };
        let new = self.with_changes(repo, trees, &files, stored, &gone)?;
        Ok(new.map(|(_, edits)| edits))
    }

    /// The numbers about a file that is as the index has it, but for its contents. `None` if
    /// libgit2 has to look at it.
    fn edited(&self, top: &Path, path: &[u8]) -> Option<(PathBuf, [u32; 10])> {
        let at = self.place(self.find(path).ok()?);
        let mode = self.number(at + 24);
        let full = top.join(Path::new(OsStr::from_bytes(path)));
        let meta = fs::symlink_metadata(&full).ok()?;
        if !matches!(mode, FILE | PROGRAM)
            || !meta.is_file()
            || !sys::runs_as(mode == PROGRAM, &meta)
        {
            return None;
        }
        let now = Noted::of(mode, &meta);
        let numbers = [
            now.ctime.0 as u32,
            now.ctime.1,
            now.mtime.0 as u32,
            now.mtime.1,
            files::device(&meta),
            now.ino,
            mode,
            now.uid,
            now.gid,
            now.size,
        ];
        Some((full, numbers))
    }

    /// Whether a file that is in here has other contents now. `None` if libgit2 has to tell, as
    /// for one that only has a new time, which it notes.
    pub fn is_edited(&self, repo: &Repository, top: &Path, path: &[u8]) -> Option<bool> {
        let (full, numbers) = self.edited(top, path)?;
        // libgit2 does not read those that have another size.
        if numbers[9] > 1 << 20 || fs::read(&full).ok()?.contains(&b'\r') {
            return None;
        }
        let id = files::id_on_disk(repo, &full, path).ok()?;
        let at = self.place(self.find(path).ok()?);
        (id.as_bytes() != &self.data[at + 40..at + 40 + ID]).then_some(true)
    }

    /// Store what is now in some files, each with whether it is new, and say what the index has
    /// to note about it. `None` if libgit2 has to do it.
    fn store(&self, repo: &Repository, top: &Path, files: &[(&[u8], bool)]) -> Option<Vec<Stored>> {
        let one = |(path, new): &(&[u8], bool)| {
            if *new {
                return add_new(repo, path);
            }
            // First what the file is, then what is in it: if it changes in between, the times
            // that are noted are too old, and the next one looks again.
            let (full, numbers) = self.edited(top, path)?;
            // How line endings are converted can depend on the index.
            if fs::read(&full).ok()?.contains(&b'\r') {
                return None;
            }
            Some((numbers, repo.blob_path(&full).ok()?))
        };
        files.iter().map(one).collect()
    }

    /// Store what is now in the files that differ, and return the tree with them, and how the
    /// index has to change for it. `None` if libgit2 has to do it. The repository needs an index
    /// of its own that is empty, see `store::use_index`.
    pub fn take_in(
        &self,
        repo: &Repository,
        top: &Path,
        found: &Differing,
    ) -> Result<Option<(Oid, Edits)>> {
        let Some(old) = self.tree().and_then(|id| repo.find_tree(id).ok()) else {
            return Ok(None);
        };
        let one = |new: bool| move |path| (Vec::as_slice(path), new);
        let files: Vec<(&[u8], bool)> = found
            .changed
            .iter()
            .map(one(false))
            .chain(found.new.iter().map(one(true)))
            .collect();
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let stored = if files.len() < SEVERAL || threads == 1 {
            self.store(repo, top, &files)
        } else {
            // Files on their own take long to make, above all on macOS.
            let parts = files.chunks(files.len().div_ceil(threads));
            std::thread::scope(|scope| {
                let running: Vec<_> = parts
                    .map(|part| {
                        scope.spawn(|| {
                            let repo = Git::at(top).open().ok()?;
                            // As with the one that we were given: nothing is missing.
                            store::use_index(&repo, &mut Index::new().ok()?).ok()?;
                            self.store(&repo, top, part)
                        })
                    })
                    .collect();
                let done = running.into_iter().map(|t| match t.join() {
                    Ok(done) => done,
                    Err(panic) => std::panic::resume_unwind(panic),
                });
                let done: Vec<Option<Vec<Stored>>> = done.collect();
                let done: Option<Vec<Vec<Stored>>> = done.into_iter().collect();
                done.map(|parts| parts.concat())
            })
        };
        let Some(stored) = stored else {
            return Ok(None);
        };
        self.with_changes(repo, Trees::Before(&old), &files, stored, &found.gone)
    }

    /// Of the edits of `take_in`, those for files that have what they had, and only other times.
    /// `None` if there are none, or if the others would be overlooked without theirs.
    pub fn only_times(&self, edits: &Edits) -> Option<Edits> {
        const NUMBERS: usize = 40;
        let mut times = Edits::new();
        for (place, bytes) in edits {
            // One that is new or gone, or the trees.
            if place.end > self.end || place.len() != NUMBERS + ID || bytes.len() != place.len() {
                continue;
            }
            let old = &self.data[place.clone()];
            let mode = 24..28;
            if old[NUMBERS..] == bytes[NUMBERS..] && old[mode.clone()] == bytes[mode] {
                times.push((place.clone(), bytes.clone()));
            } else if old[..NUMBERS] == bytes[..NUMBERS] {
                // It was edited so soon after it was noted that only the time of the index tells
                // that one has to look. That must not change.
                return None;
            }
        }
        (!times.is_empty()).then_some(times)
    }

    /// The tree and the index with these files, whose contents are stored, and without others.
    fn with_changes(
        &self,
        repo: &Repository,
        trees: Trees,
        files: &[(&[u8], bool)],
        stored: Vec<Stored>,
        gone: &[Vec<u8>],
    ) -> Result<Option<(Oid, Edits)>> {
        let other_names = !gone.is_empty() || files.iter().any(|(_, new)| *new);
        // To put an entry in or take one out, the others have to be in order, and nothing may
        // depend on where they are.
        if other_names && !(self.plain && self.paths().is_sorted_by(|a, b| a.0 < b.0)) {
            return Ok(None);
        }
        let mut changes: Vec<Version> = Vec::new();
        let mut edits = Edits::new();
        for ((path, new), (numbers, id)) in files.iter().zip(stored) {
            let mut bytes: Vec<u8> = numbers.iter().flat_map(|n| n.to_be_bytes()).collect();
            bytes.extend(id.as_bytes());
            let change = (*path, Some((numbers[6], id)));
            match self.find(path) {
                Ok(i) if !new => {
                    let at = self.place(i);
                    if id.as_bytes() != &self.data[at + 40..at + 40 + ID]
                        || numbers[6] != self.number(at + 24)
                    {
                        changes.push(change);
                    }
                    edits.push((at..at + bytes.len(), bytes));
                }
                Err(i) if *new => {
                    // The flags are the length of the name, as far as it fits in there.
                    bytes.extend((path.len().min(0x0fff) as u16).to_be_bytes());
                    bytes.extend(*path);
                    bytes.resize((bytes.len() + 8) & !7, 0);
                    changes.push(change);
                    edits.push((self.place(i)..self.place(i), bytes));
                }
                _ => return Ok(None),
            }
        }
        for path in gone {
            let (Ok(i), true) = (self.find(path), self.has_file(path)) else {
                return Ok(None);
            };
            changes.push((path, None));
            edits.push((self.place(i)..self.place(i + 1), Vec::new()));
        }

        let mut tree = match trees {
            Trees::Before(old) => old.id(),
            Trees::After(new, _) => new,
        };
        if !changes.is_empty() {
            let Some(mut places) = self.places() else {
                return Ok(None);
            };
            let mut made = Vec::new();
            let dirs = match trees {
                Trees::After(_, dirs) => dirs,
                Trees::Before(old) => {
                    changes.sort_by_key(|(path, _)| *path);
                    let Some(new) = replaced(repo, Some(old), b"", &changes, &mut made)? else {
                        return Ok(None);
                    };
                    tree = new.unwrap_or(tree);
                    &made[..]
                }
            };
            if other_names {
                let count = self.entries.len() + files.iter().filter(|(_, new)| *new).count();
                let count = (count - gone.len()) as u32;
                edits.push((8..12, count.to_be_bytes().to_vec()));
                let new = files.iter().filter(|(_, new)| *new).map(|(path, _)| *path);
                let gone = gone.iter().map(Vec::as_slice);
                let (Some(all), Some(body)) =
                    (&self.trees, self.list_trees(&mut places, new, gone, dirs))
                else {
                    return Ok(None);
                };
                let size = (body.len() as u32).to_be_bytes().to_vec();
                edits.push((all.start - 4..all.end, [size, body].concat()));
            } else {
                for (dir, id) in dirs {
                    let (Some((at, _)), Some(id)) = (places.get(dir), id) else {
                        return Ok(None);
                    };
                    edits.push((*at..*at + ID, id.as_bytes().to_vec()));
                }
            }
        }
        // What is new comes before the entry whose place it takes. More than one there keep
        // their order, which is that of their names.
        edits.sort_by_key(|(place, _)| (place.start, place.end));
        let apart = edits.is_sorted_by(|(one, _), (next, _)| one.end <= next.start);
        Ok(apart.then_some((tree, edits)))
    }

    /// The list of the trees after some files came and went, and with other ids for some.
    fn list_trees<'a>(
        &self,
        places: &mut BTreeMap<Vec<u8>, (usize, usize)>,
        new: impl Iterator<Item = &'a [u8]>,
        gone: impl Iterator<Item = &'a [u8]>,
        dirs: &[(Vec<u8>, Option<Oid>)],
    ) -> Option<Vec<u8>> {
        // With this between the names, a directory comes right before what is in it.
        let key = |path: &[u8]| -> Vec<u8> {
            let zero = |b: &u8| if *b == b'/' { 0 } else { *b };
            path.iter().map(zero).collect()
        };
        let mut all: BTreeMap<Vec<u8>, (usize, [u8; ID])> = BTreeMap::new();
        for (dir, (at, files)) in std::mem::take(places) {
            let id = self.data[at..at + ID].try_into().ok()?;
            all.insert(key(&dir), (files, id));
        }
        for path in new {
            let mut dir = above(path);
            while let Some(path) = dir {
                all.entry(key(path)).or_insert((0, [0; ID])).0 += 1;
                dir = above(path);
            }
        }
        for path in gone {
            let mut dir = above(path);
            while let Some(path) = dir {
                let files = &mut all.get_mut(&key(path))?.0;
                *files = files.checked_sub(1)?;
                dir = above(path);
            }
        }
        for (dir, id) in dirs {
            match id {
                Some(id) => all.get_mut(&key(dir))?.1 = id.as_bytes().try_into().ok()?,
                None => drop(all.remove(&key(dir)).filter(|(files, _)| *files == 0)?),
            }
        }
        let parent = |dir: &[u8]| dir.iter().rposition(|b| *b == 0).unwrap_or(0);
        let mut children: HashMap<&[u8], usize> = HashMap::new();
        for dir in all.keys().filter(|dir| !dir.is_empty()) {
            *children.entry(&dir[..parent(dir)]).or_default() += 1;
        }
        // Each is counted by one that is in here.
        if !children.keys().all(|dir| all.contains_key(*dir)) {
            return None;
        }
        let mut body = Vec::new();
        for (dir, (files, id)) in &all {
            // One that is new and got no id, or that should be gone.
            if *id == [0; ID] || (*files == 0 && !dir.is_empty()) {
                return None;
            }
            let name = dir.rsplit(|b| *b == 0).next().unwrap_or_default();
            let children = children.get(dir.as_slice()).unwrap_or(&0);
            body.extend(name);
            body.extend(format!("\0{files} {children}\n").bytes());
            body.extend(id);
        }
        Some(body)
    }

    /// Put it in the place of `path`, with some edits. The caller holds the lock on it.
    pub fn write(&self, edits: &Edits, path: &Path) -> Result<()> {
        // Zeros say that there is no checksum, as with git's own `index.skipHash`.
        self.write_with(edits, path, |_| [0; ID])
    }

    /// `write`, with the checksum that other programs want to see in an index they use too.
    pub fn write_shared(&self, edits: &Edits, path: &Path) -> Result<()> {
        self.write_with(edits, path, |data| Sha1::digest(data).into())
    }

    fn write_with(
        &self,
        edits: &Edits,
        path: &Path,
        sum: impl Fn(&[u8]) -> [u8; ID],
    ) -> Result<()> {
        let more: usize = edits.iter().map(|(_, bytes)| bytes.len()).sum();
        let mut data = Vec::with_capacity(self.data.len() + more);
        let mut at = 0;
        for (place, bytes) in edits {
            data.extend_from_slice(&self.data[at..place.start]);
            data.extend_from_slice(bytes);
            at = place.end;
        }
        data.extend_from_slice(&self.data[at..self.data.len() - ID]);
        data.extend(sum(&data));
        let mut new = path.as_os_str().to_owned();
        new.push(".lock");
        let mut file = fs::File::create(&new)?;
        file.write_all(&data)?;
        drop(file);
        Ok(fs::rename(&new, path)?)
    }
}

/// Store a file or link that the index does not have. libgit2 knows which names are allowed,
/// what the settings say about modes, and which filters apply.
fn add_new(repo: &Repository, path: &[u8]) -> Option<Stored> {
    let path = Path::new(OsStr::from_bytes(path));
    let mut index = repo.index().ok()?;
    index.add_path(path).ok()?;
    let entry = index.get_path(path, 0)?;
    let numbers = [
        entry.ctime.seconds() as u32,
        entry.ctime.nanoseconds(),
        entry.mtime.seconds() as u32,
        entry.mtime.nanoseconds(),
        entry.dev,
        entry.ino,
        entry.mode,
        entry.uid,
        entry.gid,
        entry.file_size,
    ];
    matches!(entry.mode, FILE | PROGRAM | files::LINK).then_some((numbers, entry.id))
}

/// The directory that something is in, which is empty for the top. That itself is in none.
fn above(path: &[u8]) -> Option<&[u8]> {
    match path.iter().rposition(|b| *b == b'/') {
        Some(at) => Some(&path[..at]),
        None => (!path.is_empty()).then_some(b""),
    }
}

fn joined(dir: &[u8], name: &[u8]) -> Vec<u8> {
    match dir.is_empty() {
        true => name.to_vec(),
        false => [dir, b"/", name].concat(),
    }
}

/// `tree` with other contents for one file that it has. `None` if libgit2 has to do it.
pub fn with_file(
    repo: &Repository,
    tree: &Tree,
    path: &[u8],
    mode: u32,
    id: Oid,
) -> Result<Option<Oid>> {
    let change = (path, Some((mode, id)));
    Ok(replaced(repo, Some(tree), b"", &[change], &mut Vec::new())?.flatten())
}

/// `tree` with some changes, given in order and by their path in it. Lists the directories that
/// change, those without files with no id. Inside, this is `None` if nothing is left of it, and
/// outside if libgit2 has to do it.
fn replaced(
    repo: &Repository,
    tree: Option<&Tree>,
    dir: &[u8],
    files: &[Version],
    dirs: &mut Vec<(Vec<u8>, Option<Oid>)>,
) -> Result<Option<Option<Oid>>> {
    let mut builder = repo.treebuilder(tree)?;
    let first = |path: &[u8]| path.iter().position(|b| *b == b'/');
    let mut rest = files;
    while let Some((path, change)) = rest.first() {
        let end = first(path);
        let name = &path[..end.unwrap_or(path.len())];
        let old = tree.and_then(|tree| tree.iter().find(|e| e.name_bytes() == name));
        let was_dir = old.as_ref().is_some_and(|e| e.filemode() == DIR);
        let (count, new) = match end {
            // A file in the place of a directory, or gone without having been there.
            None if was_dir || (old.is_none() && change.is_none()) => return Ok(None),
            None => (1, change.map(|(mode, id)| (mode as i32, id))),
            Some(end) => {
                let below = |f: &&Version| f.0.starts_with(&path[..=end]);
                let count = rest.iter().take_while(below).count();
                let inner: Vec<_> = rest[..count]
                    .iter()
                    .map(|(path, change)| (&path[end + 1..], *change))
                    .collect();
                let old = match &old {
                    None => None,
                    Some(entry) if was_dir => match repo.find_tree(entry.id()) {
                        Ok(tree) => Some(tree),
                        Err(_) => return Ok(None),
                    },
                    Some(_) => return Ok(None),
                };
                match replaced(repo, old.as_ref(), &joined(dir, name), &inner, dirs)? {
                    Some(id) => (count, id.map(|id| (DIR, id))),
                    None => return Ok(None),
                }
            }
        };
        match new {
            Some((mode, id)) => {
                if builder.insert(name, id, mode).is_err() {
                    return Ok(None);
                }
            }
            None if old.is_some() => builder.remove(name)?,
            None => return Ok(None),
        }
        rest = &rest[count..];
    }
    let new = match builder.is_empty() && !dir.is_empty() {
        true => None,
        false => Some(builder.write()?),
    };
    dirs.push((dir.to_vec(), new));
    Ok(Some(new))
}

/// Kept in step with what `parse` refuses.
const _: () = assert!(SKIP_WORKTREE == 1 << 14);

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim_end().into()
    }

    fn edited(names: &[impl AsRef<str>]) -> Differing {
        let path = |name: &_| AsRef::<str>::as_ref(name).as_bytes().to_vec();
        Differing {
            changed: names.iter().map(path).collect(),
            ..Differing::default()
        }
    }

    fn sample() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "-q"]);
        // Names whose order depends on whether the slash counts.
        for name in ["a", "d/b", "d/e/f", "d/e/g", "d-x/y", "d.txt", "z/z/z/z"] {
            let file = dir.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, name).unwrap();
        }
        git(dir, &["add", "."]);
        git(dir, &["commit", "-qm", "one"]);
        tmp
    }

    /// Git has to find in the file that we write just what it would have written.
    #[test]
    fn edits_are_noted_as_git_does_it() {
        let tmp = sample();
        let dir = tmp.path();
        let file = dir.join(".git/index");
        let read = || IndexFile::read(&file, ObjectFormat::Sha1).unwrap();
        assert_eq!(
            read().tree().unwrap().to_string(),
            git(dir, &["write-tree"])
        );
        let sets: [&[&str]; 6] = [
            &["a"],
            &["d/b", "d/e/g"],
            &["d-x/y", "d/e/f", "d.txt"],
            &["z/z/z/z"],
            &["a", "d/b", "d/e/f", "d/e/g", "d-x/y", "d.txt", "z/z/z/z"],
            &["d/e/f"],
        ];
        for (round, names) in sets.iter().enumerate() {
            for name in *names {
                fs::write(dir.join(name), format!("{name} {round}\n")).unwrap();
            }
            let repo = Repository::open(dir).unwrap();
            let index = read();
            let (tree, edits) = index.take_in(&repo, dir, &edited(names)).unwrap().unwrap();
            index.write(&edits, &file).unwrap();
            assert_eq!(read().tree(), Some(tree));
            // Git trusts the times and the trees that are noted.
            assert_eq!(git(dir, &["diff-files"]), "", "{round}");
            assert_eq!(git(dir, &["write-tree"]), tree.to_string());
            // And without any of that, it comes to the same.
            fs::remove_file(&file).unwrap();
            git(dir, &["add", "."]);
            assert_eq!(git(dir, &["write-tree"]), tree.to_string(), "{round}");
        }
        git(dir, &["fsck", "--strict"]);
    }

    #[test]
    fn many_edits_are_stored_by_several_threads() {
        let tmp = sample();
        let dir = tmp.path();
        let names: Vec<String> = (10..75).map(|i| format!("d/{}/{i}", i % 7)).collect();
        let write_all = |what: &str| {
            for name in &names {
                fs::create_dir_all(dir.join(name).parent().unwrap()).unwrap();
                fs::write(dir.join(name), format!("{name} {what}\n")).unwrap();
            }
        };
        write_all("old");
        git(dir, &["add", "."]);
        git(dir, &["commit", "-qm", "two"]);
        git(dir, &["write-tree"]);
        write_all("new");
        let file = dir.join(".git/index");
        let read = || IndexFile::read(&file, ObjectFormat::Sha1).unwrap();
        let repo = Repository::open(dir).unwrap();
        let mut found = edited(&names);
        let (tree, edits) = read().take_in(&repo, dir, &found).unwrap().unwrap();
        read().write(&edits, &file).unwrap();
        assert_eq!(git(dir, &["diff-files"]), "");
        fs::remove_file(&file).unwrap();
        git(dir, &["add", "."]);
        assert_eq!(git(dir, &["write-tree"]), tree.to_string());
        git(dir, &["fsck", "--strict"]);
        // One that is not usual is enough to leave them all.
        found.changed.push(b"new".to_vec());
        assert!(read().take_in(&repo, dir, &found).unwrap().is_none());
    }

    #[test]
    fn what_is_not_usual_is_left_to_libgit2() {
        let tmp = sample();
        let dir = tmp.path();
        let file = dir.join(".git/index");
        let read = || IndexFile::read(&file, ObjectFormat::Sha1);
        let repo = Repository::open(dir).unwrap();
        let take = |name: &str| {
            let taken = read().unwrap().take_in(&repo, dir, &edited(&[name]));
            taken.unwrap().is_some()
        };
        assert!(take("a"));
        fs::write(dir.join("a"), "one\r\n").unwrap();
        assert!(!take("a"));
        fs::write(dir.join("new"), "new").unwrap();
        assert!(!take("new"));
        // As files that are new or gone, they are usual.
        let found = |new: &[&str], gone: &[&str]| Suspects {
            new: edited(new).changed,
            gone: edited(gone).changed,
            ..Suspects::default()
        };
        let by_file = |found: Suspects| found.by_file(dir, |_| Ok(false)).unwrap();
        assert!(by_file(found(&["new"], &["a"])).is_some());
        assert!(by_file(found(&["not there"], &[])).is_none());
        // What a `.gitattributes` said still counts while it is gone.
        assert!(by_file(found(&["new"], &["d/.gitattributes"])).is_none());
        let renamed = Suspects {
            renamed: true,
            ..found(&["new"], &[])
        };
        assert!(by_file(renamed).is_none());
        // Another repository in a new directory.
        fs::create_dir_all(dir.join("more/x/.git")).unwrap();
        assert!(by_file(found(&["more"], &[])).is_none());
        fs::remove_dir(dir.join("more/x/.git")).unwrap();
        assert!(by_file(found(&["more"], &[])).unwrap().is_empty());
        // A name that is there cannot be new, nor one be gone that is not.
        let take_all = |new: &[&str], gone: &[&str]| {
            let repo = Repository::open(dir).unwrap();
            store::use_index(&repo, &mut Index::new().unwrap()).unwrap();
            let found = Differing {
                new: edited(new).changed,
                gone: edited(gone).changed,
                ..Differing::default()
            };
            let taken = read().unwrap().take_in(&repo, dir, &found);
            taken.unwrap().is_some()
        };
        assert!(take_all(&["new"], &["z/z/z/z"]));
        assert!(!take_all(&["a"], &[]) && !take_all(&[], &["new"]));
        // Nor can one be below a file.
        assert!(!take_all(&["a/b"], &[]));
        fs::remove_file(dir.join("d/b")).unwrap();
        assert!(!take("d/b"));
        fs::create_dir(dir.join("d/b")).unwrap();
        assert!(!take("d/b"));

        assert!(IndexFile::read(&file, ObjectFormat::Sha256).is_none());
        git(dir, &["update-index", "--skip-worktree", "a"]);
        assert!(read().is_none());
        git(dir, &["update-index", "--no-skip-worktree", "a"]);
        assert!(read().is_some());
        git(dir, &["update-index", "--index-version", "4"]);
        assert!(read().is_none());
        git(dir, &["update-index", "--index-version", "2"]);
        // The trees are forgotten by now, and are to be damaged too.
        git(dir, &["write-tree"]);
        assert!(read().unwrap().tree().is_some());
        // One that is cut off never says which tree it holds, and nothing crashes.
        let whole = fs::read(&file).unwrap();
        for length in 0..whole.len() {
            let cut = IndexFile::parse(Bytes::Given(whole[..length].to_vec()), (0, 0));
            assert!(cut.is_none_or(|index| index.tree().is_none()), "{length}");
        }
        // Nor does one that is damaged.
        let id = repo.blob(b"new").unwrap();
        let old = repo.find_tree(read().unwrap().tree().unwrap()).unwrap();
        let out = dir.join(".git/index-of-a-test");
        for at in 0..whole.len() {
            let mut bad = whole.clone();
            bad[at] ^= 0x55;
            if let Some(index) = IndexFile::parse(Bytes::Given(bad), (0, 0)) {
                index.tree();
                index.places();
                index.entries().count();
                for (_, at) in index.paths() {
                    index.noted(at);
                }
                let (new, gone) = ([(&b"d/new"[..], true)], [b"a".to_vec()]);
                let stored = vec![([FILE; 10], id)];
                let trees = Trees::Before(&old);
                if let Ok(Some((_, edits))) = index.with_changes(&repo, trees, &new, stored, &gone)
                {
                    index.write(&edits, &out).unwrap();
                }
            }
        }
    }

    /// What git finds changed when it goes by this index and reads every file again, as it does
    /// with those that are as new as the index. Most builds of it compare whole seconds. By then
    /// other rules may hold for line endings, so only the index of libgit2 tells what is right.
    #[cfg(unix)]
    fn judged(dir: &Path, index: &Path) -> String {
        let old = index.with_extension("old");
        fs::copy(index, &old).unwrap();
        let file = fs::File::options().write(true).open(&old).unwrap();
        let long_ago = std::time::Duration::from_secs(1_000_000_000);
        file.set_modified(std::time::UNIX_EPOCH + long_ago).unwrap();
        let mut command = Command::new("git");
        command.arg("-C").arg(dir).arg("diff-files");
        let out = command.env("GIT_INDEX_FILE", &old).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim_end().into()
    }

    #[cfg(unix)]
    #[test]
    fn new_rules_for_line_endings_count_as_with_libgit2() {
        let tmp = sample();
        let dir = tmp.path();
        fs::write(dir.join("a"), "70\r\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["write-tree"]);
        let side = tempfile::tempdir().unwrap();
        let (own, slow) = (side.path().join("own"), side.path().join("slow"));
        fs::copy(dir.join(".git/index"), &own).unwrap();
        fs::copy(&own, &slow).unwrap();
        assert_eq!(judged(dir, &own), "");
        fs::write(dir.join(".gitattributes"), "a text eol=crlf\n").unwrap();

        let guard = fs::File::create(side.path().join("lock")).unwrap();
        let repo = Git::at(dir).with_index(slow.clone(), guard).unwrap();
        let repo = repo.open().unwrap();
        files::add_all(&repo).unwrap();
        let mut index = repo.index().unwrap();
        let expected = index.write_tree_to(&repo).unwrap();
        index.write().unwrap();

        let repo = Repository::open(dir).unwrap();
        store::use_index(&repo, &mut Index::new().unwrap()).unwrap();
        let index = IndexFile::read(&own, ObjectFormat::Sha1).unwrap();
        let found = Differing {
            new: vec![b".gitattributes".to_vec()],
            ..Differing::default()
        };
        let (tree, edits) = index.take_in(&repo, dir, &found).unwrap().unwrap();
        index.write(&edits, &own).unwrap();
        assert_eq!(tree, expected);
        let ours = judged(dir, &own);
        assert!(ours.ends_with(" M\ta"), "{ours}");
        assert_eq!(ours, judged(dir, &slow));
    }

    /// Files that were written anew with what they had are noted, and edits still found.
    #[test]
    fn new_times_are_noted_without_hiding_an_edit() {
        let tmp = sample();
        let dir = tmp.path();
        let file = dir.join(".git/index");
        let index = IndexFile::read(&file, ObjectFormat::Sha1).unwrap();
        let names: Vec<Vec<u8>> = index.entries().map(|e| e.path.to_vec()).collect();
        let usual = |name: &&Vec<u8>| index.version(name).is_some_and(|(_, mode)| mode == FILE);
        let names: Vec<&Vec<u8>> = names.iter().filter(usual).take(2).collect();
        let [same, other] = names[..] else {
            panic!("{names:?}")
        };
        let edit = |name: &[u8], new_times: bool, new_id: bool| {
            let at = index.place(index.find(name).unwrap());
            let mut bytes = index.data[at..at + 40 + ID].to_vec();
            if new_times {
                bytes[11] ^= 1;
            }
            if new_id {
                bytes[40] ^= 1;
            }
            (at..at + bytes.len(), bytes)
        };
        let noted = edit(same, true, false);
        let usual = vec![noted.clone(), edit(other, true, true)];
        assert_eq!(index.only_times(&usual), Some(vec![noted.clone()]));
        // As when it is edited within the same tick of the clock.
        assert_eq!(
            index.only_times(&vec![noted, edit(other, false, true)]),
            None
        );
        assert_eq!(index.only_times(&vec![edit(other, true, true)]), None);
    }

    /// Files come and go in all ways, under all kinds of rules. What is found without libgit2 is
    /// what it finds when it looks everywhere, and git takes the index and the trees.
    #[cfg(unix)]
    #[test]
    fn whatever_comes_and_goes_the_tree_is_that_of_libgit2() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let (dir, side) = (tmp.path().join("top"), tmp.path().join("side"));
        fs::create_dir_all(&side).unwrap();
        fs::create_dir_all(&dir).unwrap();
        let dir = dir.as_path();
        git(dir, &["init", "-q"]);
        let everywhere = side.join("ignore-everywhere");
        fs::write(&everywhere, "*.tmp\n!kept.tmp\n").unwrap();
        let everywhere = everywhere.to_str().unwrap();
        git(dir, &["config", "core.excludesFile", everywhere]);
        git(dir, &["config", "filter.up.clean", "tr a-z A-Z"]);
        fs::write(dir.join(".git/info/exclude"), "*.bak\n/a/only-here\n").unwrap();
        fs::write(dir.join(".gitignore"), "*.log\nbuilt/\nhalf/*\n!half/f1\n").unwrap();
        fs::write(dir.join(".gitattributes"), "*.up filter=up\n*.txt text\n").unwrap();
        let dirs = [
            "",
            "a",
            "a/b",
            "a-b",
            "a.b",
            "deep/x/y/z",
            "deep/x",
            "half",
            "\u{fc}n",
        ];
        let names = [
            "f0",
            "f1",
            "f2",
            "f3.txt",
            "f4.up",
            "a",
            "b",
            "x.log",
            "f.bak",
            "f.tmp",
            "kept.tmp",
            "only-here",
            "built/f",
        ];
        for (i, below) in dirs.iter().enumerate() {
            fs::create_dir_all(dir.join(below)).unwrap();
            for name in &names[..3 + i % 3] {
                fs::write(dir.join(below).join(name), format!("{below} {name}\n")).unwrap();
            }
        }
        git(dir, &["add", "."]);
        git(dir, &["commit", "-qm", "one"]);
        // As that of a workspace, it is not the one of git.
        let own = side.join("own");
        fs::copy(dir.join(".git/index"), &own).unwrap();
        let read = |file: &Path| IndexFile::read(file, ObjectFormat::Sha1).unwrap();
        let private = |file: &Path| {
            let guard = fs::File::create(side.join("lock")).unwrap();
            Git::at(dir).with_index(file.to_path_buf(), guard).unwrap()
        };
        let entries = |file: &Path| -> Vec<(Vec<u8>, u32, Oid)> {
            let index = Index::open(file).unwrap();
            index.iter().map(|e| (e.path, e.mode, e.id)).collect()
        };
        let with_index = |file: &Path, args: &[&str]| {
            let mut command = Command::new("git");
            command.arg("-C").arg(dir).args(args);
            let out = command.env("GIT_INDEX_FILE", file).output().unwrap();
            assert!(out.status.success(), "git {args:?} {out:?}");
            String::from_utf8(out.stdout)
                .unwrap()
                .trim_end()
                .to_string()
        };

        let mut seed = 7u64;
        let mut random = move |below: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % below
        };
        let rounds = 80;
        let mut quick = 0;
        for round in 0..rounds {
            let mut done = Vec::new();
            for _ in 0..=random(3) {
                let below = dir.join(dirs[random(dirs.len())]);
                let file = below.join(names[random(names.len())]);
                let to = dir
                    .join(dirs[random(dirs.len())])
                    .join(names[random(names.len())]);
                let what = random(18);
                done.push((what, file.clone(), to.clone()));
                // What cannot be done, as there is something else in the way, is left out.
                let _ = fs::create_dir_all(file.parent().unwrap());
                let _ = match what {
                    0..=3 => fs::write(&file, format!("{round}\n")),
                    4..=6 => fs::remove_file(&file),
                    7 | 8 => {
                        let _ = fs::create_dir_all(to.parent().unwrap());
                        fs::rename(&file, &to)
                    }
                    9 if below != dir => fs::remove_dir_all(&below),
                    10 => {
                        let more = below.join(format!("more{round}/in/here"));
                        let _ = fs::create_dir_all(&more);
                        let _ = fs::create_dir_all(more.join("empty"));
                        let _ = fs::write(more.join("../x.log"), "ignored");
                        let _ = fs::write(more.join("../.gitignore"), "f*\n!f1\n");
                        names[..5]
                            .iter()
                            .try_for_each(|name| fs::write(more.join(name), name))
                    }
                    11 => {
                        let to = ["f0", "a", "nowhere", "../a"][random(4)];
                        symlink(to, below.join(format!("link{}", random(3))))
                    }
                    12 => fs::set_permissions(
                        &file,
                        fs::Permissions::from_mode([0o755, 0o644][random(2)]),
                    ),
                    13 => fs::write(&file, format!("{round}\r\n")),
                    14 => {
                        let rules = ["f2\n", "*\n!f*\n", "/b\n!x.log\n", "**/f1\nb/\n", ""];
                        fs::write(below.join(".gitignore"), rules[random(5)])
                    }
                    15 => match file.is_dir() {
                        // Each in the place of the other.
                        true => fs::remove_dir_all(&file).and_then(|()| fs::write(&file, "file\n")),
                        false => fs::remove_file(&file)
                            .and_then(|()| fs::create_dir(&file))
                            .and_then(|()| fs::write(file.join("in"), "in\n")),
                    },
                    16 => fs::rename(&file, file.with_file_name("F1")),
                    _ => match random(2) {
                        0 => fs::write(below.join(".gitattributes"), "f* text eol=crlf\n"),
                        _ => fs::remove_file(below.join(".gitattributes")),
                    },
                };
            }

            let slow = side.join("slow");
            fs::copy(&own, &slow).unwrap();
            let repo = private(&slow).open().unwrap();
            files::add_all(&repo).unwrap();
            let mut index = repo.index().unwrap();
            let expected = index.write_tree_to(&repo).unwrap();
            index.write().unwrap();

            let index = read(&own);
            let repo = Git::at(dir).open().unwrap();
            let ignored = |path: &Path| Ok(repo.is_path_ignored(path)?);
            let listings = Listings::eager(side.join("listings"), dir).filter(|_| round % 2 == 0);
            let how = Look::Closely(index.stamp);
            let found = index.scan(dir, how, listings, ignored).unwrap();
            let found = found.and_then(|found| found.by_file(dir, ignored).unwrap());
            store::use_index(&repo, &mut Index::new().unwrap()).unwrap();
            let taken = found.and_then(|found| index.take_in(&repo, dir, &found).unwrap());
            match taken {
                Some((tree, edits)) => {
                    quick += 1;
                    index.write(&edits, &own).unwrap();
                    assert_eq!(tree, expected, "round {round}: {done:?}");
                    assert_eq!(read(&own).tree(), Some(tree), "round {round}");
                    assert_eq!(entries(&own), entries(&slow), "round {round}: {done:?}");
                    // Git trusts the trees that are noted, and how many files each has.
                    assert_eq!(with_index(&own, &["write-tree"]), tree.to_string());
                    let names = ["--name-status", "HEAD"];
                    let staged =
                        with_index(&own, &[&["diff-index", "--cached"], &names[..]].concat());
                    let tree = tree.to_string();
                    let tree = [&["diff-tree", "-r"], &names[..], &[tree.as_str()]].concat();
                    assert_eq!(staged, git(dir, &tree), "round {round}");
                    assert_eq!(
                        judged(dir, &own),
                        judged(dir, &slow),
                        "round {round}: {done:?}"
                    );
                }
                None => drop(fs::copy(&slow, &own).unwrap()),
            }
            // libgit2 forgets the trees when it notes that a file only has a new time.
            git(dir, &["write-tree"]);
            let [narrow, remembered, all] =
                crate::inspect::tests::all_ways(&Git::at(dir).open().unwrap());
            assert_eq!(narrow, all, "round {round}: {done:?}");
            assert_eq!(remembered, all, "round {round}: {done:?}");
            // So that what changes next has another time than what was seen now.
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(quick > rounds / 4, "{quick}");
        git(dir, &["fsck", "--strict"]);
    }
}
