//! What tests need that differs between operating systems.
#![allow(dead_code)] // not every test file needs all of it

use std::path::Path;

/// A repository on this computer as a URL.
pub fn file_url(dir: &Path) -> String {
    let path = dir.to_str().unwrap().replace('\\', "/");
    let root = if cfg!(windows) { "/" } else { "" };
    format!("file://{root}{path}")
}

/// The real path, as fit writes it.
pub fn real(path: &Path) -> String {
    let path = std::fs::canonicalize(path).unwrap();
    let path = path.to_str().unwrap();
    path.strip_prefix(r"\\?\").unwrap_or(path).into()
}

/// Let a file be run. On Windows its first line is enough.
pub fn make_runnable(file: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file, PermissionsExt::from_mode(0o755)).unwrap();
    }
    #[cfg(windows)]
    let _ = file;
}

#[cfg(unix)]
pub fn symlink(target: impl AsRef<Path>, link: impl AsRef<Path>) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}
