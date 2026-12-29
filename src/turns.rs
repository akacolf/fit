//! Taking turns, so that many agents do not bring down the computer they share.
//!
//! A workspace by itself is only files. What fills memory and keeps every core busy is what
//! runs in many of them at the same moment: installs, builds and tests. So only a few runs of
//! fit, over all repositories of a user, have such commands going at once. The others wait.
//!
//! This is a courtesy and nothing depends on it: whoever cannot take part, or has waited for
//! long, goes ahead.

use crate::error::Result;
use crate::git::Git;
use crate::{notice, settings, sys};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// Set for what runs during a turn. If that uses fit, it must not wait for the turn to end.
pub const HAS_TURN: &str = "FIT_HAS_TURN";

/// How long to wait before going ahead all the same. Someone may be running a server.
const PATIENCE: Duration = Duration::from_secs(600);

/// The turn of this process. Tests that `land` runs next to each other share it, as someone
/// decided that they may.
static OURS: Mutex<Weak<Option<File>>> = Mutex::new(Weak::new());

/// Held while a command runs. Without a file, there was no need or no way to wait.
pub struct Turn {
    _file: Arc<Option<File>>,
}

/// How many may have a turn at once.
pub fn at_once(git: &Git) -> Result<usize> {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    Ok(settings::number(git, settings::MAX_RUNNING)?.unwrap_or(by_cores(cores)))
}

/// Most builds and test suites use several cores by themselves.
fn by_cores(cores: usize) -> usize {
    (cores / 2).max(2)
}

/// Wait until fewer than `at_once` others have a turn.
pub fn take(at_once: usize) -> Turn {
    let mut ours = OURS.lock().unwrap_or_else(|e| e.into_inner());
    let file = ours.upgrade().unwrap_or_else(|| {
        let nested = std::env::var_os(HAS_TURN).is_some();
        let dir = home().filter(|_| !nested);
        Arc::new(dir.and_then(|dir| wait(&dir, at_once, PATIENCE)))
    });
    *ours = Arc::downgrade(&file);
    Turn { _file: file }
}

/// One for all repositories. Debug builds only take turns where a test says so, or else tests
/// of fit would wait for each other, and for the work of whoever runs them.
fn home() -> Option<PathBuf> {
    if cfg!(debug_assertions) {
        return std::env::var_os("FIT_TURNS").map(PathBuf::from);
    }
    Some(notice::caches()?.join("turns"))
}

fn wait(dir: &Path, at_once: usize, patience: Duration) -> Option<File> {
    fs::create_dir_all(dir).ok()?;
    let start = Instant::now();
    let mut pause = Duration::from_millis(50);
    let mut said = false;
    loop {
        for n in 0..at_once {
            // The system lets go of it when we end, however that happens.
            let file = sys::create(dir.join(n.to_string())).ok()?;
            if sys::try_lock(&file).ok()? {
                return Some(file);
            }
        }
        if start.elapsed() >= patience {
            eprintln!(
                "going ahead: waited {} seconds for a turn",
                patience.as_secs()
            );
            return None;
        }
        if !said {
            eprintln!(
                "waiting for a turn: {at_once} runs of fit are busy with commands on this \
                 computer (setting {})",
                settings::MAX_RUNNING
            );
            said = true;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_is_free_again_once_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let soon = Duration::from_millis(1);
        let first = wait(dir.path(), 2, soon);
        let second = wait(dir.path(), 2, soon);
        assert!(first.is_some() && second.is_some());
        // Nobody waits forever.
        assert!(wait(dir.path(), 2, soon).is_none());
        drop(first);
        assert!(wait(dir.path(), 2, soon).is_some());
    }

    #[test]
    fn small_computers_still_run_two() {
        assert_eq!([1, 4, 12].map(by_cores), [2, 2, 6]);
    }
}
