//! What fit still takes from libgit2, and the only place that names it.
//!
//! The rest of fit gets repositories, objects and settings from here. To do without
//! libgit2 for one of them, put a type of our own in its place, with the same results on
//! real repositories. The lists below are what is left.

/// Functions that `git2` has no safe version of.
pub use libgit2_sys as raw;

// Objects and refs.
pub use git2::{
    Binding, BranchType, Commit, ObjectFormat, ObjectType, Oid, Repository, RepositoryInitOptions,
    RepositoryOpenFlags, ResetType, Revwalk, Signature, Sort, Tree, TreeEntry,
};

// The index and the working tree.
pub use git2::{Index, IndexEntry, IndexTime, Status, StatusOptions, StatusShow};

// Comparing and merging.
pub use git2::{
    Delta, Diff, DiffFile, DiffFindOptions, DiffFormat, DiffOptions, DiffStatsFormat,
    MergeFileInput, MergeFileOptions, MergeOptions, merge_file,
};

// Settings and errors.
pub use git2::{Config, ConfigLevel, Error, ErrorCode};

// Remotes.
pub use git2::{
    AutotagOption, Direction, FetchOptions, FetchPrune, PackBuilder, PushOptions, Remote,
    RemoteCallbacks, transport,
};

/// Let `repo` put new objects in `dir`, and also look for them there, as long as it is open.
pub fn write_objects_to(repo: &Repository, dir: &std::path::Path) -> Result<(), Error> {
    let dir = std::ffi::CString::new(crate::sys::git_path(dir))
        .map_err(|_| Error::from_str("the path of the temporary directory has a NUL in it"))?;
    let odb = repo.odb()?;
    let check = |code| match code {
        0 => Ok(()),
        _ => Err(Error::last_error(code)),
    };
    // SAFETY: the pointers are valid for these calls. The database takes over the backend,
    // and the repository keeps the database that `odb` refers to.
    unsafe {
        let mut backend = std::ptr::null_mut();
        check(raw::git_odb_backend_loose(
            &mut backend,
            dir.as_ptr(),
            std::ptr::null_mut(),
        ))?;
        // Before those of the repository, as the first that can write is the one that does.
        check(raw::git_odb_add_backend(odb.raw(), backend, 1000))
    }
}

/// Let `repo` keep new objects in memory only, as long as it is open.
pub fn keep_objects_in_memory(repo: &Repository) -> Result<(), Error> {
    // It belongs to the database, which the repository keeps.
    repo.odb()?.add_new_mempack_backend(1000).map(drop)
}

/// Have `repo` use this index. It then heeds the settings about modes and links, which say that
/// what the disk cannot hold, as on Windows, is to stay as it was. It does not heed the one
/// about case: a file whose name changes only in that would keep the old name.
pub fn use_index(repo: &Repository, index: &mut Index) -> Result<(), Error> {
    use std::ffi::c_int;
    unsafe extern "C" {
        fn git_index_caps(index: *const raw::git_index) -> c_int;
        fn git_index_set_caps(index: *mut raw::git_index, caps: c_int) -> c_int;
    }
    const FROM_OWNER: c_int = -1;
    const IGNORE_CASE: c_int = 1;
    repo.set_index(index)?;
    let index = index.raw();
    // SAFETY: the index is valid, and now belongs to the repository.
    let code = unsafe {
        match git_index_set_caps(index, FROM_OWNER) {
            0 => git_index_set_caps(index, git_index_caps(index) & !IGNORE_CASE),
            code => code,
        }
    };
    match code {
        0 => Ok(()),
        code => Err(Error::last_error(code)),
    }
}

/// Where libgit2 looks for the settings and attributes of this kind.
#[cfg(unix)]
pub fn places(level: ConfigLevel) -> Result<Vec<std::path::PathBuf>, Error> {
    // SAFETY: nothing here ever changes these.
    let all = unsafe { git2::opts::get_search_path(level) }?;
    let all = std::ffi::OsString::from(all.to_string_lossy().into_owned());
    Ok(std::env::split_paths(&all).collect())
}

/// The checksum that ends the files of git, over all before it.
#[cfg(unix)]
pub fn sha1(data: &[u8]) -> Option<[u8; 20]> {
    use std::ffi::{c_int, c_uchar, c_void};
    unsafe extern "C" {
        fn git_hash_buf(out: *mut c_uchar, data: *const c_void, len: usize, kind: c_int) -> c_int;
    }
    const SHA1: c_int = 1;
    raw::init();
    let mut out = [0; 20];
    // SAFETY: the data has this length, and a SHA-1 fits in `out`.
    let code = unsafe { git_hash_buf(out.as_mut_ptr(), data.as_ptr().cast(), data.len(), SHA1) };
    (code == 0).then_some(out)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    fn check(dir: &Path) {
        for file in std::fs::read_dir(dir).unwrap() {
            let path = file.unwrap().path();
            if path.is_dir() {
                check(&path);
                continue;
            }
            // The tests of `rules` compare it with libgit2.
            if path.extension().is_none_or(|e| e != "rs")
                || path.ends_with("src/store.rs")
                || path.ends_with("src/rules.rs")
            {
                continue;
            }
            let content = std::fs::read_to_string(&path).unwrap();
            for name in ["git2::", "libgit2_sys"] {
                let found = content.lines().position(|line| line.contains(name));
                assert_eq!(found, None, "{} uses {name}", path.display());
            }
        }
    }

    #[test]
    fn nothing_else_names_libgit2() {
        check(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
    }
}
