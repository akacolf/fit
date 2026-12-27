//! New working trees made of clones instead of files that git writes one by one.
//!
//! Creating files is what makes a working tree of a big repository slow. APFS can
//! clone a whole directory at once, sharing its disk blocks, many times faster. So
//! directories of the main working tree that hold exactly the files of the wanted
//! commit are cloned, and git writes the rest. Cloning single files gains nothing.
//!
//! Which files are unchanged is known the way git knows it: by the size and times in
//! the index. Whenever anything is unusual, git writes all of the files.

use crate::crash::may_fail;
use crate::error::{Error, Result};
use crate::git::{Git, index_entry};
use git2::{IndexEntry, Repository};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Below this many files, starting the extra git processes costs more than it saves.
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
    /// `None` if git had better write all files.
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

    /// Fill the empty working tree at `to`, whose HEAD is `commit`.
    pub fn fill(&self, to: &Path, commit: &str) -> Result<()> {
        let mut cloned = Vec::new();
        for dir in &self.whole {
            let new = to.join(dir);
            fs::create_dir_all(new.parent().unwrap_or(to))?;
            clone_dir(&self.source.root.join(dir), &new)?;
            self.source.check(to, dir, &mut cloned)?;
            may_fail("clone")?;
        }
        let git = Git::at(to);
        git.run(&["read-tree", commit])?;
        git.fast(|r| {
            let mut index = r.index()?;
            for entry in &cloned {
                index.add(entry)?;
            }
            index.write()
        })
        .ok_or_else(|| Error::new("git_failed", "could not write the index"))?;
        // Writes what is missing, and leaves alone what the index knows.
        git.run_parallel(&["read-tree", "--reset", "-u", commit])?;
        git.after_checkout(commit)
    }
}

impl Source {
    fn read(repo: &Repository, commit: &str) -> std::result::Result<Self, git2::Error> {
        let odd = |why: &str| git2::Error::from_str(why);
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
        let tree = repo.find_commit(git2::Oid::from_str(commit)?)?.tree()?;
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
        mode => found.is_file() && (mode == 0o100755) == (found.mode() & 0o100 != 0),
    };
    kind && now.mtime == entry.mtime
        && now.file_size == entry.file_size
        && (!original || (now.ctime == entry.ctime && now.ino == entry.ino))
}

#[cfg(target_os = "macos")]
fn clone_dir(from: &Path, to: &Path) -> io::Result<()> {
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
fn clone_dir(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
