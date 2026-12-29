//! New working trees made of clones instead of files that git writes one by one.
//!
//! Creating files is what makes a working tree of a big repository slow. APFS can
//! clone a whole directory at once, sharing its disk blocks, many times faster. So
//! directories of the main working tree that hold exactly the files of the wanted
//! commit are cloned, and the rest is written. Cloning single files gains nothing there.
//!
//! Btrfs, XFS and the ReFS of a Windows Dev Drive only know clones of single files. Those take
//! about as long as writing, but neither space nor unpacking.
//!
//! Which files are unchanged is known the way git knows it: by the size and times in
//! the index. Whenever anything is unusual, all files are written.

use crate::crash::may_fail;
use crate::error::Result;
use crate::git::{Git, index_entry};
use crate::store::{self, IndexEntry, Repository};
use crate::sys::{self, MetadataExt, OsStrExt};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Below this many files, looking for directories to clone costs more than it saves.
const MANY: usize = 2000;

/// A directory with this many files is worth cloning on its own.
const WORTH_IT: usize = 8;

/// The files of a commit that are also in the main working tree, unchanged.
struct Source {
    root: PathBuf,
    /// By directory: the names of its tracked files with their entries, and of its
    /// subdirectories with `None`.
    dirs: HashMap<PathBuf, HashMap<OsString, Option<IndexEntry>>>,
}

/// What to clone for a new working tree of a commit.
pub struct Plan {
    source: Source,
    whole: Vec<PathBuf>,
}

impl Plan {
    /// `None` if all files had better be written.
    pub fn new(from: &Path, commit: &str) -> Option<Self> {
        if !cfg!(target_os = "macos") {
            return None;
        }
        let source = Git::at(from).fast(|r| Source::read(r, commit))?;
        let mut whole = Vec::new();
        // Never the top itself: it holds .git.
        source.find_whole(Path::new(""), &mut whole).ok()?;
        (!whole.is_empty()).then_some(Self { source, whole })
    }

    /// Clone into the empty working tree at `to`. Returns the index entries of all files
    /// that are there then.
    pub fn clone_to(&self, to: &Path) -> Result<Vec<IndexEntry>> {
        let mut cloned = Vec::new();
        for dir in &self.whole {
            let new = to.join(dir);
            fs::create_dir_all(new.parent().unwrap_or(to))?;
            clone_whole(&self.source.root.join(dir), &new)?;
            self.source.check(to, dir, &mut cloned)?;
            may_fail("clone")?;
        }
        Ok(cloned)
    }
}

/// Files that need not be written, as they can share the disk blocks of the main working tree.
pub struct Shared {
    source: Source,
    works: AtomicBool,
}

impl Shared {
    /// `None` if files at `to` had better be written.
    pub fn new(from: &Path, to: &Path, commit: &str) -> Option<Self> {
        if cfg!(target_os = "macos") {
            return None;
        }
        // Most file systems cannot do it. Find out before looking at every file.
        let source = Git::at(from).fast(|r| {
            let index = r.path().join("index");
            if !can_share(&index, to) {
                return Err(store::Error::from_str("cannot share"));
            }
            Source::read(r, commit)
        })?;
        Some(Self {
            source,
            works: AtomicBool::new(true),
        })
    }

    /// Make the file at `full` if it can share its blocks. It is a new file, with a new time.
    pub fn make(&self, entry: &IndexEntry, full: &Path) -> Option<Metadata> {
        if !self.works.load(Ordering::Relaxed) || entry.mode == 0o120000 {
            return None;
        }
        let path = Path::new(OsStr::from_bytes(&entry.path));
        let known = self.source.entry(path)?;
        if known.id != entry.id || known.mode != entry.mode || known.file_size == 0 {
            return None;
        }
        let original = self.source.root.join(path);
        let unchanged = || fs::symlink_metadata(&original).is_ok_and(|m| same(known, &m, true));
        if !unchanged() {
            return None;
        }
        let from = File::open(&original).ok()?;
        let mut options = OpenOptions::new();
        // Windows only shares with what can also be read.
        options.read(true).write(true).create_new(true);
        let new = sys::runnable(&mut options, entry.mode == 0o100755)
            .open(full)
            .ok()?;
        let shared = sys::share_blocks(&from, &new);
        if shared.is_err() {
            self.works.store(false, Ordering::Relaxed);
        }
        // Someone may have written to it meanwhile.
        if shared.is_ok()
            && unchanged()
            && let Ok(meta) = new.metadata()
        {
            return Some(meta);
        }
        drop(new);
        let _ = fs::remove_file(full);
        None
    }

    pub fn works(&self) -> bool {
        self.works.load(Ordering::Relaxed)
    }
}

/// Whether a file in the directory `to` can share blocks with `file`.
fn can_share(file: &Path, to: &Path) -> bool {
    let probe = to.join(".fit-probe");
    let shared = || -> io::Result<()> {
        let from = File::open(file)?;
        let new = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&probe)?;
        sys::share_blocks(&from, &new)
    };
    let can = shared().is_ok();
    let _ = fs::remove_file(probe);
    can
}

impl Source {
    /// What is known about an unchanged file.
    fn entry(&self, path: &Path) -> Option<&IndexEntry> {
        self.dirs
            .get(path.parent()?)?
            .get(path.file_name()?)?
            .as_ref()
    }

    fn read(repo: &Repository, commit: &str) -> std::result::Result<Self, store::Error> {
        let odd = |why: &str| store::Error::from_str(why);
        let root = repo.workdir().ok_or_else(|| odd("bare"))?.to_path_buf();
        // Before reading the index: a newer one would vouch for files that this one
        // has not seen.
        let written = fs::metadata(repo.path().join("index")).map_err(|e| odd(&e.to_string()))?;
        let written = (written.mtime(), written.mtime_nsec());
        let index = repo.index()?;
        if index.len() < MANY {
            return Err(odd("not worth it"));
        }
        if repo.config()?.get_bool("core.sparsecheckout") == Ok(true) {
            return Err(odd("sparse"));
        }
        let tree = repo.find_commit(store::Oid::from_str(commit)?)?.tree()?;
        // Whatever differs is left to git, which here means: is not known.
        let mut differs = HashSet::new();
        for delta in repo
            .diff_tree_to_index(Some(&tree), Some(&index), None)?
            .deltas()
        {
            for file in [delta.old_file(), delta.new_file()] {
                let path = file.path_bytes().ok_or_else(|| odd("no path"))?;
                // The same file can look different on disk under other attributes.
                if path.ends_with(b".gitattributes") {
                    return Err(odd("other attributes"));
                }
                differs.insert(path.to_vec());
            }
        }
        let mut dirs: HashMap<PathBuf, HashMap<OsString, Option<IndexEntry>>> = HashMap::new();
        for entry in index.iter() {
            if entry.mode == 0o160000 {
                return Err(odd("submodules"));
            }
            // Git reads files as new as the index again: they may have changed
            // right after it looked.
            let time = (
                i64::from(entry.mtime.seconds()),
                i64::from(entry.mtime.nanoseconds()),
            );
            let usable = !differs.contains(&entry.path)
                && entry.flags & 0xb000 == 0 // assumed unchanged, or in conflict
                && entry.flags_extended & 0x6000 == 0 // not here on purpose, or not added yet
                && time < written;
            let path = PathBuf::from(OsStr::from_bytes(&entry.path));
            let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
                return Err(odd("no path"));
            };
            let mut below = path.as_path();
            for up in dir.ancestors().skip(1) {
                below = below.parent().unwrap_or(below);
                let known = dirs.entry(up.to_path_buf()).or_default();
                let name = below.file_name().unwrap_or_default().to_os_string();
                if known.insert(name, None).is_some() {
                    break; // and so are all above
                }
            }
            // An unusable file stays unknown, so its directory is not whole.
            let known = dirs.entry(dir.to_path_buf()).or_default();
            if usable {
                known.insert(name.to_os_string(), Some(entry));
            }
        }
        Ok(Self { root, dirs })
    }

    /// If `dir` holds nothing but unchanged files of the commit, say how many. If not, add the directories in it for which that is true to `whole`.
    fn find_whole(&self, dir: &Path, whole: &mut Vec<PathBuf>) -> io::Result<Option<usize>> {
        let Some(known) = self.dirs.get(dir) else {
            return Ok(None);
        };
        let mut files = 0;
        let mut pure = true;
        let mut below = Vec::new();
        for found in fs::read_dir(self.root.join(dir))? {
            let found = found?;
            let name = found.file_name();
            match known.get(&name) {
                Some(Some(entry)) => {
                    files += 1;
                    // Not worth a look once the directory is out anyway.
                    pure = pure && same(entry, &found.metadata()?, true);
                }
                Some(None) if found.file_type()?.is_dir() => {
                    let path = dir.join(&name);
                    match self.find_whole(&path, whole)? {
                        Some(n) => {
                            files += n;
                            below.push((path, n));
                        }
                        None => pure = false,
                    }
                }
                _ => pure = false,
            }
        }
        if pure {
            return Ok(Some(files));
        }
        let worth_it = below.into_iter().filter(|(_, n)| *n >= WORTH_IT);
        whole.extend(worth_it.map(|(path, _)| path));
        Ok(None)
    }

    /// Collect the index entries of a cloned directory. Someone may have worked in
    /// the source just now, so whatever is not as expected is removed again.
    fn check(&self, to: &Path, dir: &Path, cloned: &mut Vec<IndexEntry>) -> io::Result<()> {
        let known = self.dirs.get(dir);
        for found in fs::read_dir(to.join(dir))? {
            let found = found?;
            let path = found.path();
            let meta = found.metadata()?;
            match known.and_then(|k| k.get(&found.file_name())) {
                Some(None) if meta.is_dir() => {
                    self.check(to, &dir.join(found.file_name()), cloned)?;
                }
                Some(Some(entry)) if same(entry, &meta, false) => {
                    cloned.push(index_entry(entry, &meta));
                }
                _ if meta.is_dir() => fs::remove_dir_all(path)?,
                _ => fs::remove_file(path)?,
            }
        }
        Ok(())
    }
}

/// Whether a file is what the index says, going by size and times. A clone keeps the
/// time of the last change, but has a number and a time of creation of its own.
fn same(entry: &IndexEntry, found: &Metadata, original: bool) -> bool {
    let now = index_entry(entry, found);
    let kind = match entry.mode {
        0o120000 => found.file_type().is_symlink(),
        mode => found.is_file() && crate::sys::runs_as(mode == 0o100755, found),
    };
    kind && now.mtime == entry.mtime
        && now.file_size == entry.file_size
        && (!original || (now.ctime == entry.ctime && now.ino == entry.ino))
}

/// Clone a file, or a directory with all that is in it, to where there is nothing yet. Files keep their
/// times.
#[cfg(target_os = "macos")]
pub fn clone_whole(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::{CString, c_char, c_int};
    unsafe extern "C" {
        fn clonefile(from: *const c_char, to: *const c_char, flags: c_int) -> c_int;
    }
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both are valid C strings that outlive the call.
    match unsafe { clonefile(from.as_ptr(), to.as_ptr(), 0) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(not(target_os = "macos"))]
pub fn clone_whole(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
