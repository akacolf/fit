//! Copying what git ignores, such as build output, into a new working tree.
//!
//! Without help from other programs, as Windows has no `cp`. Where the file system can, the
//! copies share their disk blocks with the original until one of them changes.

use crate::clone;
use crate::commands::in_parallel;
use crate::crash::note;
use crate::error::{Error, Result};
use crate::sys;
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// So many files are one piece of work for a thread.
const PIECE: usize = 32;

/// Copy a file, or a directory with all that is in it. Files keep their times, by which build
/// tools know what is up to date.
pub fn copy(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    let meta = fs::symlink_metadata(from)?;
    // One step for all of it. A build has thousands of files.
    if !meta.is_symlink() && fs::symlink_metadata(to).is_err() {
        if clone::clone_whole(from, to).is_ok() {
            note("cloned whole");
            return Ok(());
        }
        // It may have stopped halfway.
        match fs::symlink_metadata(to) {
            Ok(left) if left.is_dir() => fs::remove_dir_all(to)?,
            Ok(_) => fs::remove_file(to)?,
            Err(_) => {}
        }
    }
    let job = Job {
        from,
        to,
        shares: AtomicBool::new(true),
    };
    let (mut dirs, mut files) = (Vec::new(), Vec::new());
    job.look(PathBuf::new(), meta, &mut dirs, &mut files)?;
    let pieces: Vec<_> = files.chunks(PIECE).collect();
    in_parallel(&pieces, |piece| {
        piece
            .iter()
            .try_for_each(|(path, meta)| job.one(path, meta))
    })?;
    if !files.is_empty() && job.shares.load(Ordering::Relaxed) {
        note("copies share blocks");
    }
    // From the inside out, and only now: making files changes the time, and a directory can
    // be protected.
    for (path, meta) in dirs.iter().rev() {
        let _ = sys::finish_dir(&under(to, path), meta);
    }
    Ok(())
}

struct Job<'a> {
    from: &'a Path,
    to: &'a Path,
    /// Whether nothing has shown yet that these places cannot share blocks.
    shares: AtomicBool,
}

type Found = Vec<(PathBuf, Metadata)>;

/// `join` would add a separator for an empty path, which files do not allow.
fn under(top: &Path, path: &Path) -> PathBuf {
    match path.as_os_str().is_empty() {
        true => top.to_path_buf(),
        false => top.join(path),
    }
}

/// Someone may be building there. What is gone by now does not have to be copied.
fn unless_gone<T>(result: io::Result<T>, path: &Path) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failed(path, &e)),
    }
}

fn failed(path: &Path, e: &io::Error) -> Error {
    Error::new("copy_failed", format!("{}: {e}", path.display()))
}

impl Job<'_> {
    /// Make all directories, and collect what is to be put into them.
    fn look(
        &self,
        path: PathBuf,
        meta: Metadata,
        dirs: &mut Found,
        files: &mut Found,
    ) -> Result<()> {
        if !meta.is_dir() {
            // Pipes and sockets belong to a program that runs.
            if meta.is_file() || meta.is_symlink() {
                files.push((path, meta));
            }
            return Ok(());
        }
        let (dir, new) = (under(self.from, &path), under(self.to, &path));
        let Some(entries) = unless_gone(fs::read_dir(&dir), &dir)? else {
            return Ok(());
        };
        match fs::create_dir(&new) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists && new.is_dir() => {}
            other => other.map_err(|e| failed(&new, &e))?,
        }
        dirs.push((path.clone(), meta));
        for entry in entries {
            let entry = entry.map_err(|e| failed(&dir, &e))?;
            if let Some(meta) = unless_gone(entry.metadata(), &entry.path())? {
                self.look(path.join(entry.file_name()), meta, dirs, files)?;
            }
        }
        Ok(())
    }

    fn one(&self, path: &Path, meta: &Metadata) -> Result<()> {
        let (from, to) = (under(self.from, path), under(self.to, path));
        if let Ok(old) = fs::symlink_metadata(&to) {
            sys::remove(&to, &old).map_err(|e| failed(&to, &e))?;
        }
        if meta.is_symlink() {
            let made = sys::copy_link(&from, &to, (self.from, self.to));
            return made.map_err(|e| failed(&from, &e));
        }
        let Some(original) = unless_gone(File::open(&from), &from)? else {
            return Ok(());
        };
        self.fill(&original, (&from, &to), meta)
            .map_err(|e| failed(&from, &e))
    }

    fn fill(&self, original: &File, (from, to): (&Path, &Path), meta: &Metadata) -> io::Result<()> {
        let mut new = File::options()
            .write(true)
            .read(true)
            .create_new(true)
            .open(to)?;
        if self.shares.load(Ordering::Relaxed) && meta.len() > 0 {
            if sys::share_blocks(original, &new).is_ok() {
                new.set_modified(meta.modified()?)?;
                return new.set_permissions(meta.permissions());
            }
            self.shares.store(false, Ordering::Relaxed);
            new.set_len(0)?;
        }
        if cfg!(windows) {
            // The system's own way is faster there, and keeps the time and the attributes.
            drop(new);
            return fs::copy(from, to).map(drop);
        }
        io::copy(&mut &*original, &mut new)?;
        new.set_modified(meta.modified()?)?;
        new.set_permissions(meta.permissions())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_has_everything_with_its_times() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("new/to"));
        fs::create_dir_all(from.join("a/empty")).unwrap();
        let long_ago = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        for i in 0..100 {
            let path = from.join(format!("a/{i}"));
            fs::write(&path, vec![i as u8; i * 100]).unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            file.set_modified(long_ago).unwrap();
        }
        // Not the way that is only there on macOS.
        fs::create_dir_all(&to).unwrap();
        fs::create_dir_all(to.join("a")).unwrap();
        fs::write(to.join("a/7"), "old").unwrap();
        copy(&from, &to).unwrap();
        assert!(to.join("a/empty").is_dir());
        for i in 0..100 {
            let path = to.join(format!("a/{i}"));
            assert_eq!(fs::read(&path).unwrap(), vec![i as u8; i * 100]);
            assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), long_ago);
        }
        fs::write(to.join("a/50"), "changed").unwrap();
        assert_eq!(fs::read(from.join("a/50")).unwrap().len(), 5000);
        // A single file.
        copy(&from.join("a/9"), &dir.path().join("deep/9")).unwrap();
        assert_eq!(fs::read(dir.path().join("deep/9")).unwrap().len(), 900);
    }

    #[cfg(unix)]
    #[test]
    fn links_and_protected_files_stay_what_they_are() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        fs::create_dir_all(&from).unwrap();
        fs::create_dir_all(&to).unwrap();
        fs::write(from.join("tool"), "x").unwrap();
        let mode = |mode| fs::Permissions::from_mode(mode);
        fs::set_permissions(from.join("tool"), mode(0o555)).unwrap();
        std::os::unix::fs::symlink("nowhere", from.join("link")).unwrap();
        copy(&from, &to).unwrap();
        let found = fs::metadata(to.join("tool")).unwrap().permissions().mode();
        assert_eq!(found & 0o777, 0o555);
        assert_eq!(
            fs::read_link(to.join("link")).unwrap(),
            Path::new("nowhere")
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_leads_into_the_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        fs::create_dir_all(from.join("store/pkg")).unwrap();
        fs::write(from.join("store/pkg/index.js"), "x").unwrap();
        sys::junction(&from.join("store/pkg"), &from.join("pkg")).unwrap();
        assert_eq!(fs::read(from.join("pkg/index.js")).unwrap(), b"x");
        copy(&from, &to).unwrap();
        assert!(fs::symlink_metadata(to.join("pkg")).unwrap().is_symlink());
        fs::remove_dir_all(&from).unwrap();
        assert_eq!(fs::read(to.join("pkg/index.js")).unwrap(), b"x");
    }
}
