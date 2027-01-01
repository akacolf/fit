//! Keeping the repository fast: many small files are put into one.
//!
//! Nothing is ever dropped, not even what no branch has any more. An undone step or a
//! deleted branch can be wanted back at any time.

use crate::commands::{Report, report};
use crate::error::{Error, Result};
use crate::repo::Repo;
use crate::store::{Oid, Repository};
use serde_json::json;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const LOCK: &str = "_gc";

/// Objects that have a file of their own.
fn loose(r: &Repository) -> Result<Vec<(Oid, PathBuf)>> {
    let mut all = Vec::new();
    for dir in fs::read_dir(r.commondir().join("objects"))? {
        let dir = dir?;
        let start = dir.file_name().to_string_lossy().into_owned();
        if start.len() != 2 || !start.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let files = match fs::read_dir(dir.path()) {
            // Git removes one that is empty.
            Err(e) if e.kind() == ErrorKind::NotFound || crate::sys::in_use(&e) => continue,
            other => other?,
        };
        for file in files {
            let file = file?;
            let name = format!("{start}{}", file.file_name().to_string_lossy());
            // Others are being written right now.
            if let Ok(id) = Oid::from_str_ext(&name, r.object_format()) {
                all.push((id, file.path()));
            }
        }
    }
    Ok(all)
}

pub fn run(repo: &Repo) -> Result<Report> {
    let Some(_lock) = repo.try_lock(LOCK)? else {
        return Err(Error::new("busy", "fit gc is running already"));
    };
    let r = repo.git.open()?;
    let all = loose(&r)?;
    if !all.is_empty() {
        let mut pack = r.packbuilder()?;
        pack.set_threads(0); // as many as there are cores
        for (id, _) in &all {
            pack.insert_object(*id, None)?;
        }
        let dir = r.commondir().join("objects/pack");
        fs::create_dir_all(&dir)?;
        // libgit2 checks everything as it writes the index of the pack.
        crate::git::with_fsync(|| pack.write(&dir, 0o444))?;
        let name = pack
            .name()?
            .ok_or_else(|| Error::new("git_failed", "the pack has no name"))?;
        let file = dir.join(format!("pack-{name}.pack"));
        for written in [&file, &file.with_extension("idx"), &dir] {
            crate::sys::flush(written)?;
        }
        if pack.written() < all.len() {
            return Err(Error::new("git_failed", "the pack lacks objects"));
        }
        // They are safe in the pack now. Windows does not delete what someone is reading: that
        // stays until the next time.
        for (_, path) in &all {
            match fs::remove_file(path) {
                Err(e) if e.kind() != ErrorKind::NotFound && !crate::sys::in_use(&e) => {
                    return Err(e.into());
                }
                _ => {}
            }
        }
    }
    let refs = repo.git.pack_refs().unwrap_or(false);
    report(
        json!({ "packed": all.len(), "refs_packed": refs }),
        format!(
            "put {} into one file",
            crate::names::count(all.len() as u64, "object")
        ),
    )
}

/// Start `fit gc` in the background if there are many loose objects. The limit is that of
/// git, `gc.auto`, and is estimated in the same way: from one of the 256 directories.
pub fn if_needed(repo: &Repo) {
    let limit = match repo.git.config("gc.auto") {
        Ok(Some(value)) => value.parse().unwrap_or(6700),
        _ => 6700,
    };
    let sample = repo.git.with(|r| Ok(r.commondir().join("objects/17")));
    let count = sample
        .ok()
        .and_then(|dir| fs::read_dir(dir).ok())
        .map_or(0, Iterator::count);
    if limit == 0 || count <= limit / 256 {
        return;
    }
    if let Ok(fit) = std::env::current_exe() {
        // It goes on when we are done. If it cannot start, the next landing tries again.
        let _ = crate::sys::detach(&mut Command::new(fit))
            .arg("gc")
            .current_dir(&repo.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}
