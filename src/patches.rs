//! The patch between two commits, in the usual case: only files that were edited.
//!
//! libgit2 looks for attributes again for each file, checks each content for forged ids, and does
//! one file after the other. Here the contents come from `objects`, several threads compare them,
//! and libgit2 only says which lines differ.
//!
//! Whatever is not usual gives `None`, and is left to libgit2: files that came or went, as they
//! may have been renamed, other kinds of files, binary ones, and settings or attributes that say
//! how to show a file.

use crate::crash::note;
use crate::git::{self, Change};
use crate::index::IndexFile;
use crate::objects::Objects;
use crate::plain;
use crate::store::{DiffOptions, ObjectType, Oid, Patch, Repository};
use crate::sys::OsStrExt;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

const FILE: u32 = 0o100644;
const PROGRAM: u32 = 0o100755;

/// From so many files on, several threads compare them.
const FEW: usize = 8;
/// So many are compared at a time.
const PART: usize = 4;

/// Settings that libgit2 heeds in a patch.
const SETTINGS: &[&str] = &[
    "core.abbrev",
    "diff.context",
    "diff.interhunkcontext",
    "diff.mnemonicprefix",
    "diff.noprefix",
];

/// Whether rules in this text can change how a file is shown. The name of a macro could be
/// anything, so if there is one, they might.
fn shows_otherwise(text: &[u8]) -> bool {
    let has = |word: &[u8]| text.windows(word.len()).any(|w| w == word);
    has(b"diff") || has(b"binary") || has(b"[attr]")
}

/// Whether nothing says how to show one of these files. `None` if that cannot be told.
fn are_plain(repo: &Repository, top: &Path, changes: &[Change]) -> Option<bool> {
    let config = repo.config().ok()?;
    if SETTINGS.iter().any(|name| config.get_entry(name).is_ok()) {
        return Some(false);
    }
    let mut files = plain::rules_everywhere(repo)?;
    let mut seen = HashSet::new();
    for change in changes {
        for dir in Path::new(OsStr::from_bytes(&change.path))
            .ancestors()
            .skip(1)
        {
            if !seen.insert(dir) {
                break; // and so were those above it
            }
            files.push(top.join(dir).join(".gitattributes"));
        }
    }
    for file in files {
        match fs::read(file) {
            Ok(text) if shows_otherwise(&text) => return Some(false),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(_) => return None,
        }
    }
    // Where there is none on disk, one in the index counts.
    let index = IndexFile::read(&repo.path().join("index"), repo.object_format())?;
    let mut rules = index
        .entries()
        .filter(|entry| entry.path.ends_with(b".gitattributes"));
    Some(rules.all(|entry| {
        let file = top.join(Path::new(OsStr::from_bytes(entry.path)));
        fs::symlink_metadata(file).is_ok()
    }))
}

/// Whether git shows this name as it is, and not in quotes.
fn is_plain(path: &[u8]) -> bool {
    path.iter()
        .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\'))
}

/// Add the patch of one file.
fn add(objects: &Objects, change: &Change, out: &mut Vec<u8>) -> Option<()> {
    let ((old, mode), (new, _)) = (change.old?, change.new?);
    let content = |id| {
        let found = objects.read(id).ok();
        found.filter(|(kind, _)| *kind == ObjectType::Blob)
    };
    let (before, after) = (content(old)?.1, content(new)?.1);
    let path = std::str::from_utf8(&change.path).ok()?;
    let short = |id: Oid| id.to_string()[..7].to_string();
    out.extend(
        format!(
            "diff --git a/{path} b/{path}\nindex {}..{} {mode:o}\n--- a/{path}\n+++ b/{path}\n",
            short(old),
            short(new)
        )
        .bytes(),
    );
    let mut options = DiffOptions::new();
    options.indent_heuristic(true);
    let name = Some(Path::new(path));
    let mut patch = Patch::from_buffers(&before, name, &after, name, Some(&mut options)).ok()?;
    let mut usual = true;
    let printed = patch.print(&mut |_, _, line| {
        match line.origin() {
            'F' => {} // the lines above
            'B' => usual = false,
            _ => git::add_line(out, &line),
        }
        true
    });
    (printed.is_ok() && usual).then_some(())
}

/// The whole patch of these changes, in the order they have.
pub fn of(repo: &Repository, changes: &[Change]) -> Option<Vec<u8>> {
    let edited = |change: &Change| match (change.old, change.new) {
        (Some((_, old)), Some((_, new))) => {
            old == new && matches!(old, FILE | PROGRAM) && is_plain(&change.path)
        }
        _ => false,
    };
    if changes.is_empty() || !changes.iter().all(edited) {
        return None;
    }
    let (top, objects) = (repo.workdir()?, plain::objects_of(repo)?);
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let parts: Vec<&[Change]> = changes.chunks(PART).collect();
    let next = AtomicUsize::new(0);
    // Each part with its place.
    let work = || -> Option<Vec<(usize, Vec<u8>)>> {
        let mut done = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(part) = parts.get(i) else {
                return Some(done);
            };
            let mut out = Vec::new();
            for change in *part {
                if add(&objects, change, &mut out).is_none() {
                    next.store(parts.len(), Ordering::Relaxed);
                    return None;
                }
            }
            done.push((i, out));
        }
    };
    let threads = match changes.len() < FEW {
        true => 1,
        false => cores.min(parts.len()),
    };
    let mut done = std::thread::scope(|scope| {
        let others: Vec<_> = (1..threads).map(|_| scope.spawn(work)).collect();
        // Mostly they are, so the others need not wait to hear it.
        let mut all = match are_plain(repo, top, changes) {
            Some(true) => work(),
            _ => {
                next.store(parts.len(), Ordering::Relaxed);
                None
            }
        };
        for other in others {
            let found = other
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            all = all.zip(found).map(|(mut all, found)| {
                all.extend(found);
                all
            });
        }
        all
    })?;
    done.sort_by_key(|(i, _)| *i);
    note("quick patch");
    Some(done.into_iter().flat_map(|(_, out)| out).collect())
}
