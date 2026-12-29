//! Reading an index file, and noting edits in it, without libgit2.
//!
//! Commands start all the time, and each has to know what fit knew about the files. libgit2
//! takes several milliseconds for that with 10,000 files: it copies every entry, and computes a
//! checksum of the whole file when it reads it and again when it writes it. Here the file stays
//! as it is, and an edit changes the few bytes that are about it.
//!
//! Whatever is not usual gives `None`, and is left to libgit2: another version or kind of
//! index, a merge that is not finished, files that are absent on purpose.

use crate::error::Result;
use crate::files::{self, Look, Noted, Suspects};
use crate::git::{Git, SKIP_WORKTREE};
use crate::listings::Listings;
use crate::store::{Index, ObjectFormat, Oid, Repository, Tree};
use crate::sys::{self, Mapped, OsStrExt};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::ops::Range;
use std::path::Path;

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

/// Bytes to put in the place of those that are there, and where.
pub type Edits = Vec<(usize, Vec<u8>)>;

/// Where an entry is, what to note about its file, and what is in that.
type Edit = (usize, [u32; 10], Oid);

/// From so many files on, storing them is shared out. A command that only looks has less, and
/// keeps them in the memory of one repository.
const SEVERAL: usize = 20;

pub struct IndexFile {
    data: Bytes,
    /// Where each entry begins.
    entries: Vec<u32>,
    /// Where the trees of the directories are, if they are there.
    trees: Option<Range<usize>>,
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
        let end = data.len().checked_sub(ID)?;
        let mut trees = None;
        while at + 8 <= end {
            let (kind, size) = (data.get(at..at + 4)?, number(&data, at + 4)? as usize);
            let body = at + 8..(at + 8).checked_add(size)?;
            data.get(body.clone())?;
            // One whose name starts in lower case changes what the entries mean.
            if !kind[0].is_ascii_uppercase() {
                return None;
            }
            if kind == b"TREE" {
                trees = Some(body.clone());
            }
            at = body.end;
        }
        (at == end).then_some(Self {
            data,
            entries,
            trees,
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

    /// Where the ids of all directories are, by path.
    fn places(&self) -> Option<BTreeMap<Vec<u8>, usize>> {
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
                all.insert(path.clone(), id);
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

    /// Store what is now in some files, and say what the index has to note about each. `None` if
    /// libgit2 has to do it.
    fn store(&self, repo: &Repository, top: &Path, paths: &[Vec<u8>]) -> Option<Vec<Edit>> {
        let one = |path: &Vec<u8>| {
            let found = |at: &u32| self.path(*at as usize).cmp(path);
            let i = self.entries.binary_search_by(found).ok()?;
            let at = self.entries[i] as usize;
            let mode = self.number(at + 24);
            let full = top.join(Path::new(OsStr::from_bytes(path)));
            // First what the file is, then what is in it: if it changes in between, the times
            // that are noted are too old, and the next one looks again.
            let meta = fs::symlink_metadata(&full).ok()?;
            if !matches!(mode, FILE | PROGRAM)
                || !meta.is_file()
                || !sys::runs_as(mode == PROGRAM, &meta)
            {
                return None;
            }
            // How line endings are converted can depend on the index.
            if fs::read(&full).ok()?.contains(&b'\r') {
                return None;
            }
            let id = repo.blob_path(&full).ok()?;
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
            Some((at, numbers, id))
        };
        paths.iter().map(one).collect()
    }

    /// Store what is now in some files that the index has already, and return the tree with
    /// them, and how the index has to change for it. `None` if libgit2 has to do it.
    pub fn take_in(
        &self,
        repo: &Repository,
        top: &Path,
        paths: &[Vec<u8>],
    ) -> Result<Option<(Oid, Edits)>> {
        let Some(old) = self.tree().and_then(|id| repo.find_tree(id).ok()) else {
            return Ok(None);
        };
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let edits = if paths.len() < SEVERAL || threads == 1 {
            self.store(repo, top, paths)
        } else {
            // Files on their own take long to make, above all on macOS.
            let parts = paths.chunks(paths.len().div_ceil(threads));
            std::thread::scope(|scope| {
                let running: Vec<_> = parts
                    .map(|part| {
                        scope.spawn(|| {
                            let repo = Git::at(top).open().ok()?;
                            // As with the one that we were given: nothing is missing.
                            repo.set_index(&mut Index::new().ok()?).ok()?;
                            self.store(&repo, top, part)
                        })
                    })
                    .collect();
                let done = running.into_iter().map(|t| match t.join() {
                    Ok(done) => done,
                    Err(panic) => std::panic::resume_unwind(panic),
                });
                let done: Vec<Option<Vec<Edit>>> = done.collect();
                let done: Option<Vec<Vec<Edit>>> = done.into_iter().collect();
                done.map(|parts| parts.concat())
            })
        };
        let Some(edits) = edits else {
            return Ok(None);
        };
        let mut changed: Vec<(&[u8], Oid)> = Vec::new();
        for (path, (at, _, id)) in paths.iter().zip(&edits) {
            if id.as_bytes() != &self.data[at + 40..at + 40 + ID] {
                changed.push((path, *id));
            }
        }

        let mut dirs = Vec::new();
        let mut tree = old.id();
        let mut all = Edits::new();
        if !changed.is_empty() {
            let Some(places) = self.places() else {
                return Ok(None);
            };
            changed.sort();
            let Some(new) = replaced(repo, &old, b"", &changed, &mut dirs)? else {
                return Ok(None);
            };
            tree = new;
            for (dir, id) in &dirs {
                let Some(place) = places.get(dir) else {
                    return Ok(None);
                };
                all.push((*place, id.as_bytes().to_vec()));
            }
        }
        for (at, numbers, id) in edits {
            let mut entry: Vec<u8> = numbers.iter().flat_map(|n| n.to_be_bytes()).collect();
            entry.extend(id.as_bytes());
            all.push((at, entry));
        }
        Ok(Some((tree, all)))
    }

    /// Put it in the place of `path`, with some edits. The caller holds the lock on it.
    pub fn write(&self, edits: &Edits, path: &Path) -> Result<()> {
        let mut data = self.data.to_vec();
        for (at, bytes) in edits {
            data[*at..at + bytes.len()].copy_from_slice(bytes);
        }
        // Zeros say that there is no checksum, as with git's own `index.skipHash`.
        let end = data.len() - ID;
        data[end..].fill(0);
        let mut new = path.as_os_str().to_owned();
        new.push(".lock");
        let mut file = fs::File::create(&new)?;
        file.write_all(&data)?;
        drop(file);
        Ok(fs::rename(&new, path)?)
    }
}

fn joined(dir: &[u8], name: &[u8]) -> Vec<u8> {
    match dir.is_empty() {
        true => name.to_vec(),
        false => [dir, b"/", name].concat(),
    }
}

/// `tree` with other contents for some of its files, given in order and by their path in it.
/// Lists the directories that change. `None` if it does not have them all.
fn replaced(
    repo: &Repository,
    tree: &Tree,
    dir: &[u8],
    files: &[(&[u8], Oid)],
    dirs: &mut Vec<(Vec<u8>, Oid)>,
) -> Result<Option<Oid>> {
    let mut builder = repo.treebuilder(Some(tree))?;
    let first = |path: &[u8]| path.iter().position(|b| *b == b'/');
    let mut rest = files;
    while let Some((path, id)) = rest.first() {
        let end = first(path);
        let name = &path[..end.unwrap_or(path.len())];
        let Some(entry) = tree.iter().find(|e| e.name_bytes() == name) else {
            return Ok(None);
        };
        let (count, id) = match end {
            None => (1, *id),
            Some(end) => {
                let below = |f: &&(&[u8], Oid)| f.0.starts_with(&path[..=end]);
                let count = rest.iter().take_while(below).count();
                let inner: Vec<_> = rest[..count]
                    .iter()
                    .map(|(path, id)| (&path[end + 1..], *id))
                    .collect();
                let Ok(old) = repo.find_tree(entry.id()) else {
                    return Ok(None);
                };
                match replaced(repo, &old, &joined(dir, name), &inner, dirs)? {
                    Some(id) => (count, id),
                    None => return Ok(None),
                }
            }
        };
        builder.insert(name, id, entry.filemode())?;
        rest = &rest[count..];
    }
    let new = builder.write()?;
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
            let paths: Vec<Vec<u8>> = names.iter().map(|n| n.as_bytes().to_vec()).collect();
            let (tree, edits) = index.take_in(&repo, dir, &paths).unwrap().unwrap();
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
        let mut paths: Vec<Vec<u8>> = names.iter().map(|n| n.as_bytes().to_vec()).collect();
        let (tree, edits) = read().take_in(&repo, dir, &paths).unwrap().unwrap();
        read().write(&edits, &file).unwrap();
        assert_eq!(git(dir, &["diff-files"]), "");
        fs::remove_file(&file).unwrap();
        git(dir, &["add", "."]);
        assert_eq!(git(dir, &["write-tree"]), tree.to_string());
        git(dir, &["fsck", "--strict"]);
        // One that is not usual is enough to leave them all.
        paths.push(b"new".to_vec());
        assert!(read().take_in(&repo, dir, &paths).unwrap().is_none());
    }

    #[test]
    fn what_is_not_usual_is_left_to_libgit2() {
        let tmp = sample();
        let dir = tmp.path();
        let file = dir.join(".git/index");
        let read = || IndexFile::read(&file, ObjectFormat::Sha1);
        let repo = Repository::open(dir).unwrap();
        let take = |name: &str| {
            let taken = read().unwrap().take_in(&repo, dir, &[name.into()]);
            taken.unwrap().is_some()
        };
        assert!(take("a"));
        fs::write(dir.join("a"), "one\r\n").unwrap();
        assert!(!take("a"));
        fs::write(dir.join("new"), "new").unwrap();
        assert!(!take("new"));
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
        // One that is cut off never says which tree it holds, and nothing crashes.
        let whole = fs::read(&file).unwrap();
        for length in 0..whole.len() {
            let cut = IndexFile::parse(Bytes::Given(whole[..length].to_vec()), (0, 0));
            assert!(cut.is_none_or(|index| index.tree().is_none()), "{length}");
        }
        // Nor does one that is damaged.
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
            }
        }
    }
}
