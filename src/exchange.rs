//! Changing the files of a working tree from one commit to another, in the usual case.
//!
//! `files::switch` can do this for every working tree. But libgit2 reads and checks the whole
//! index, writes it anew, and looks for attributes again for each file, which takes longer than
//! all the rest. Here the index stays as it is but for the entries of the files that differ.
//!
//! Whatever is not usual gives `None` while nothing has changed yet, and is left to
//! `files::switch`. It then also says what is wrong: edits that are in the way, a file that
//! cannot be written, names that are not allowed.

use crate::crash::note;
use crate::error::{Error, Result};
use crate::files;
use crate::fresh::{self, Converted};
use crate::git::{self, Change};
use crate::index::{IndexFile, Stored};
use crate::names;
use crate::objects::Objects;
use crate::sparse::Sparse;
use crate::store::{IndexEntry, IndexTime, ObjectType, Oid, Repository};
use crate::sys::{self, OsStrExt};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const FILE: u32 = 0o100644;
const PROGRAM: u32 = 0o100755;

/// From so many files on, several threads write them.
const FEW: usize = 64;
/// So many are written at a time.
const PART: usize = 16;

/// What was done, for each index that has to know.
pub struct Exchange {
    pub from: Oid,
    pub to: Oid,
    /// The files that differ, each with what to note about it if it is there now.
    pub files: Vec<(Change, Option<Stored>)>,
    /// The directories that differ, as they are now. Those that are gone have no id.
    pub dirs: Vec<(Vec<u8>, Option<Oid>)>,
}

fn as_path(path: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(path))
}

impl Exchange {
    /// Have an index of libgit2 know it, and write that.
    pub fn note_in(&self, repo: &Repository) -> Result<()> {
        let mut index = repo.index()?;
        for (change, stored) in &self.files {
            let Some((numbers, id)) = stored else {
                index.remove(as_path(&change.path), 0)?;
                continue;
            };
            let time = |at: usize| IndexTime::new(numbers[at] as i32, numbers[at + 1]);
            index.add(&IndexEntry {
                ctime: time(0),
                mtime: time(2),
                dev: numbers[4],
                ino: numbers[5],
                uid: numbers[7],
                gid: numbers[8],
                file_size: numbers[9],
                ..files::new_entry(change.path.clone(), *id, numbers[6])
            })?;
        }
        index.write_tree_to(repo)?; // which the index then keeps
        Ok(index.write()?)
    }
}

/// The directories above a file, as far as they were looked at: whether they are there.
#[derive(Default)]
struct Above<'a>(HashMap<&'a Path, bool>);

impl<'a> Above<'a> {
    /// `None` if something else is in the place of one, such as a link.
    fn is_there(&mut self, top: &Path, dir: &'a Path) -> Option<bool> {
        if dir == Path::new("") {
            return Some(true);
        }
        if let Some(known) = self.0.get(dir) {
            return Some(*known);
        }
        let there = self.is_there(top, dir.parent()?)?
            && match fs::symlink_metadata(top.join(dir)) {
                Ok(meta) if meta.is_dir() => true,
                Err(e) if e.kind() == ErrorKind::NotFound => false,
                _ => return None,
            };
        self.0.insert(dir, there);
        Some(there)
    }
}

/// Whether the files that are to be written look on disk as they are stored.
fn are_plain(
    repo: &Repository,
    top: &Path,
    objects: &Objects,
    index: &IndexFile,
    changes: &[Change],
) -> Option<bool> {
    let mut converted: Converted = fresh::converted_everywhere(repo)?;
    let mut seen = HashSet::new();
    let written = || changes.iter().filter(|change| change.new.is_some());
    for change in written() {
        for dir in as_path(&change.path).ancestors().skip(1) {
            if !seen.insert(dir) {
                break; // and so were those above it
            }
            // What is on disk counts, and what is in the index if nothing is there.
            let rules = dir.join(".gitattributes");
            match fs::read(top.join(&rules)) {
                Ok(text) => converted.add(&text),
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
                Err(_) => return None,
            }
            if let Some((id, _)) = index.version(rules.as_os_str().as_bytes()) {
                let (kind, text) = objects.read(id).ok()?;
                if kind != ObjectType::Blob {
                    return None;
                }
                converted.add(&text);
            }
        }
    }
    let name = |change: &Change| {
        let name = as_path(&change.path).file_name();
        name.map_or(Vec::new(), |name| name.as_bytes().to_vec())
    };
    Some(!written().any(|change| converted.has(&name(change))))
}

/// Whether every file that differs is on disk as the index has it, or can be put there.
fn can_start(
    repo: &Repository,
    top: &Path,
    objects: &Objects,
    index: &IndexFile,
    changes: &[Change],
) -> Result<bool> {
    let mut above = Above::default();
    for change in changes {
        let path = as_path(&change.path);
        let versions = [change.old, change.new];
        let usual = |(_, mode): &(Oid, u32)| matches!(*mode, FILE | PROGRAM);
        let is_rules = path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(".gitattributes"));
        // An entry that says something else can be staged, or of an attempt that was interrupted.
        if is_rules
            || !versions.iter().flatten().all(usual)
            || index.version(&change.path) != change.old
        {
            return Ok(false);
        }
        let Some(there) = above.is_there(top, path.parent().unwrap_or(Path::new(""))) else {
            return Ok(false);
        };
        let fine = match index.entry(&change.path) {
            Some(entry) => there && files::is_as_noted(repo, top, &entry, index.stamp)?,
            None => match fs::symlink_metadata(top.join(path)) {
                Err(e) => e.kind() == ErrorKind::NotFound,
                Ok(_) => false,
            },
        };
        // Not all objects have to be here, as in a partial clone.
        if !fine || !change.new.is_none_or(|(id, _)| objects.has(id)) {
            return Ok(false);
        }
    }
    let new = changes.iter().filter(|change| change.old.is_none());
    let new: Vec<_> = new
        .filter_map(|change| {
            let (id, mode) = change.new?;
            Some(files::new_entry(change.path.clone(), id, mode))
        })
        .collect();
    Ok(files::check_names(repo, new.iter()).is_ok())
}

fn content_of(objects: &Objects, id: Oid) -> Result<Arc<Vec<u8>>> {
    match objects.read(id) {
        Ok((ObjectType::Blob, content)) => Ok(content),
        _ => Err(Error::new("git_failed", format!("{id} cannot be read"))),
    }
}

/// Write a file where there is none. `made` is set once it is there.
fn write(full: &Path, mode: u32, content: &[u8], made: &AtomicBool) -> Result<Metadata> {
    // `create_new` also refuses to follow a link that someone puts there now.
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = sys::runnable(&mut options, mode == PROGRAM).open(full)?;
    made.store(true, Ordering::Relaxed);
    file.write_all(content)?;
    Ok(file.metadata()?)
}

/// Put the new version in the place of the old one. `touched` is set once something changed.
fn replace(
    top: &Path,
    objects: &Objects,
    change: &Change,
    touched: &AtomicBool,
) -> Result<Option<Stored>> {
    let path = as_path(&change.path);
    let Some((id, mode)) = change.new else {
        files::remove_file(top, path)?;
        touched.store(true, Ordering::Relaxed);
        return Ok(None);
    };
    // Before the old file goes, as this can fail.
    let content = content_of(objects, id)?;
    let full = top.join(path);
    if change.old.is_some() {
        let meta = fs::symlink_metadata(&full)?;
        sys::remove(&full, &meta)?;
        touched.store(true, Ordering::Relaxed);
    } else {
        files::make_parents(top, path)?;
    }
    let meta = write(&full, mode, &content, touched)?;
    Ok(Some((fresh::numbers(mode, &meta), id)))
}

/// Take back what was done before something went wrong.
fn put_back<'a>(
    top: &Path,
    objects: &Objects,
    touched: impl Iterator<Item = &'a Change>,
) -> Result<()> {
    for change in touched {
        let path = as_path(&change.path);
        files::remove_file(top, path)?;
        if let Some(old) = change.old {
            files::make_parents(top, path)?;
            let content = content_of(objects, old.0)?;
            write(&top.join(path), old.1, &content, &AtomicBool::new(false))?;
        }
    }
    Ok(())
}

/// Change the files from those of the tree `from` to those of `to`, for a working tree with this
/// index, whose lock the caller holds. The index stays as it is. `None` if nothing was changed,
/// and `files::switch` has to do it. With `spare`, files that go may have to stay, which is left
/// to it, too.
pub fn switch(
    repo: &Repository,
    index: &IndexFile,
    from: Oid,
    to: Oid,
    spare: bool,
) -> Result<Option<Exchange>> {
    let (Some(top), Some(objects)) = (repo.workdir(), fresh::objects_of(repo)) else {
        return Ok(None);
    };
    if Sparse::of(repo)?.is_some() {
        return Ok(None);
    }
    let read = |id| {
        let found = objects.read(id).ok();
        let tree = found.filter(|(kind, _)| *kind == ObjectType::Tree);
        tree.map(|(_, content)| content)
            .ok_or_else(|| Error::new("git_failed", format!("{id} cannot be read")))
    };
    let mut dirs = Vec::new();
    let Ok(Some(changes)) = git::differing_in(&read, from, to, &mut dirs) else {
        return Ok(None);
    };
    if (spare && changes.iter().any(|change| change.new.is_none()))
        || !can_start(repo, top, &objects, index, &changes)?
        || are_plain(repo, top, &objects, index, &changes) != Some(true)
    {
        return Ok(None);
    }

    // From here on, files change. Those that go come first, as others can need their place.
    let (gone, written): (Vec<&Change>, Vec<&Change>) =
        changes.iter().partition(|change| change.new.is_none());
    let order: Vec<&Change> = gone.iter().chain(&written).copied().collect();
    let touched: Vec<AtomicBool> = order.iter().map(|_| AtomicBool::new(false)).collect();
    let one = |i: usize| replace(top, &objects, order[i], &touched[i]);
    let mut noted: Vec<Option<Stored>> = Vec::with_capacity(order.len());
    let mut failed = None;
    let threads = files::workers(repo).min(written.len());
    let alone = match threads <= 1 || written.len() < FEW {
        true => order.len(),
        false => gone.len(),
    };
    for i in 0..alone {
        match one(i) {
            Ok(stored) => noted.push(stored),
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
    }
    if failed.is_none() && alone < order.len() {
        note(format_args!("writers {threads}"));
        let next = AtomicUsize::new(alone);
        let (done, wrong) = (Mutex::new(Vec::new()), Mutex::new(None));
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let start = next.fetch_add(PART, Ordering::Relaxed);
                        if start >= order.len() {
                            break;
                        }
                        for i in start..order.len().min(start + PART) {
                            match one(i) {
                                Ok(stored) => mine.push((i, stored)),
                                Err(e) => {
                                    // The others stop, too.
                                    next.store(order.len(), Ordering::Relaxed);
                                    *wrong.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
                                    return;
                                }
                            }
                        }
                    }
                    done.lock().unwrap_or_else(|e| e.into_inner()).extend(mine);
                });
            }
        });
        failed = wrong.into_inner().unwrap_or_else(|e| e.into_inner());
        let mut done = done.into_inner().unwrap_or_else(|e| e.into_inner());
        done.sort_by_key(|(i, _)| *i);
        noted.extend(done.into_iter().map(|(_, stored)| stored));
    }
    if let Some(mut e) = failed {
        let touched = order.iter().zip(&touched);
        let touched = touched.filter(|(_, touched)| touched.load(Ordering::Relaxed));
        if let Err(why) = put_back(top, &objects, touched.map(|(change, _)| *change)) {
            e.message += &format!("; and not all files could be put back: {}", why.message);
            return Err(e);
        }
        // Done the other way, it either works or is explained.
        note(format_args!(
            "switch undone: {}",
            names::shown(e.message.as_bytes())
        ));
        return Ok(None);
    }

    let noted: HashMap<&[u8], Stored> = order
        .iter()
        .zip(noted)
        .filter_map(|(change, stored)| Some((change.path.as_slice(), stored?)))
        .collect();
    let stored: Vec<Option<Stored>> = changes
        .iter()
        .map(|change| noted.get(change.path.as_slice()).copied())
        .collect();
    note("switched");
    Ok(Some(Exchange {
        from,
        to,
        files: changes.into_iter().zip(stored).collect(),
        dirs,
    }))
}
