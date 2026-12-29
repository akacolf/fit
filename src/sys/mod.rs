//! What differs between operating systems. Both files offer the same, so that the rest of fit
//! need not know which one it runs on.
//!
//! Git writes the names of files as bytes, with `/` between directories. On Unix a path is
//! just that. On Windows it is text, and `\` separates directories too.

#[cfg(any(windows, test))]
mod regex;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
pub use windows::*;

use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::io;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// What the system says about a file, as far as an index notes it.
pub struct Facts {
    pub file: bool,
    pub link: bool,
    /// Whether it can be run. On Windows, nothing says so.
    pub runs: bool,
    pub ctime: (i32, u32),
    pub mtime: (i32, u32),
    pub ino: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u32,
}

impl Facts {
    pub fn of(meta: &Metadata) -> Self {
        Self {
            file: meta.is_file(),
            link: meta.is_symlink(),
            runs: runs_as(true, meta),
            ctime: (meta.ctime() as i32, meta.ctime_nsec() as u32),
            mtime: (meta.mtime() as i32, meta.mtime_nsec() as u32),
            ino: meta.ino() as u32,
            uid: meta.uid(),
            gid: meta.gid(),
            size: meta.len() as u32,
        }
    }
}

/// Where the user's own files are.
pub fn home() -> Option<OsString> {
    HOME.iter()
        .filter_map(std::env::var_os)
        .find(|home| !home.is_empty())
}

/// Start a command, and keep hold of all that it starts in turn.
pub fn start(cmd: &mut Command) -> std::io::Result<(Child, Family)> {
    let child = prepare(cmd).spawn()?;
    let family = Family::of(&child)?;
    Ok((child, family))
}

/// How long to wait for a file that another program has in use.
const PATIENCE: Duration = Duration::from_secs(2);

/// Do something with a file that several processes share. Windows refuses for a moment what
/// others have open, or have just deleted: other runs of fit, or a virus scanner. So try again
/// for a while. If that does not help, the error names the file.
fn patiently<T>(path: &Path, mut action: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let start = Instant::now();
    let mut pause = Duration::from_millis(1);
    loop {
        match action() {
            Err(e) if in_use(&e) => {
                if start.elapsed() >= PATIENCE {
                    return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display())));
                }
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(50));
            }
            done => return done,
        }
    }
}

/// Give a file the name of another, which it replaces.
pub fn replace(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    patiently(to, || fs::rename(from, to))
}

/// Read a file that others may be replacing.
pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let path = path.as_ref();
    patiently(path, || fs::read(path))
}

/// Open a file that others may be replacing or deleting.
pub fn open(path: impl AsRef<Path>) -> io::Result<File> {
    let path = path.as_ref();
    patiently(path, || File::open(path))
}

/// Create or empty a file that others may be deleting.
pub fn create(path: impl AsRef<Path>) -> io::Result<File> {
    let path = path.as_ref();
    patiently(path, || File::create(path))
}

/// Delete a file that others may be reading.
pub fn delete(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    patiently(path, || fs::remove_file(path))
}

/// A path as git writes it down.
pub fn git_path(path: &Path) -> Vec<u8> {
    with_slashes(path.as_os_str().as_bytes()).into_owned()
}
