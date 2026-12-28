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
use std::path::Path;
use std::process::{Child, Command};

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

/// A path as git writes it down.
pub fn git_path(path: &Path) -> Vec<u8> {
    with_slashes(path.as_os_str().as_bytes()).into_owned()
}
