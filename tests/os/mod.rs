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

/// Make a directory look as if it was last changed so many days ago.
pub fn age_dir(dir: &Path, days: u64) {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_WRITE_ATTRIBUTES, and FILE_FLAG_BACKUP_SEMANTICS, without which no directory opens
        options.access_mode(0x100).custom_flags(0x0200_0000);
    }
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86400);
    options.open(dir).unwrap().set_modified(then).unwrap();
}
