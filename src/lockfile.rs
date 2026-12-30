//! Lock files as git makes them: whoever creates `<file>.lock` may change `<file>`.
//!
//! Ours say who made them, so that one left by a fit that was killed can be told from others.

use crate::sys::{self, MetadataExt};
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Most programs only take a moment.
pub const PATIENCE: Duration = Duration::from_secs(2);
const PAUSE: Duration = Duration::from_millis(10);

/// The lock file goes away with it.
pub struct LockFile(PathBuf);

impl LockFile {
    /// `None` if someone else kept it for so long.
    pub fn take(path: PathBuf, patience: Duration) -> io::Result<Option<Self>> {
        let start = Instant::now();
        loop {
            match File::options().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    let lock = Self(path);
                    let said = write!(file, "fit {}", std::process::id());
                    drop(file); // Windows keeps what is open
                    return said.map(|()| Some(lock));
                }
                Err(e) if e.kind() != ErrorKind::AlreadyExists && !sys::in_use(&e) => {
                    return Err(e);
                }
                Err(_) if remove_abandoned(&path) => {}
                Err(_) if start.elapsed() >= patience => return Ok(None),
                Err(_) => std::thread::sleep(PAUSE),
            }
        }
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = sys::delete(&self.0);
    }
}

/// Remove a lock that was left by a fit that was killed.
fn remove_abandoned(path: &Path) -> bool {
    // Others may want to do the same. If the first of them has removed it, the next must not
    // remove the lock that someone has taken since. So only who has locked the file itself may
    // remove it, and only while it is still the one with this name.
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    if !sys::try_lock(&file).unwrap_or(false) {
        return false;
    }
    let mut owner = String::new();
    let gone = file.read_to_string(&mut owner).is_ok()
        && owner
            .strip_prefix("fit ")
            .and_then(|pid| pid.parse().ok())
            .is_some_and(|pid| !sys::is_running(pid));
    let stamp = |m: Metadata| (m.ino(), m.len(), m.mtime(), m.mtime_nsec());
    let same = || Some(stamp(file.metadata().ok()?) == stamp(fs::metadata(path).ok()?));
    gone && same() == Some(true) && fs::remove_file(path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn only_one_has_a_lock_that_a_killed_fit_left() {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.lock");
        let (inside, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        for _ in 0..200 {
            fs::write(&path, format!("fit {}", child.id())).unwrap();
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        let lock = LockFile::take(path.clone(), Duration::from_secs(60));
                        let _lock = lock.unwrap().unwrap();
                        let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                        most.fetch_max(now, Ordering::SeqCst);
                        std::thread::yield_now();
                        inside.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            });
        }
        assert_eq!(most.into_inner(), 1);
        assert!(!path.exists());
    }

    #[test]
    fn the_lock_of_another_program_stays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.lock");
        for content in ["", "0123", &format!("fit {}", std::process::id())] {
            fs::write(&path, content).unwrap();
            let lock = LockFile::take(path.clone(), Duration::from_millis(30));
            assert!(lock.unwrap().is_none());
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
    }
}
