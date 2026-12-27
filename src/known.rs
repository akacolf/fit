//! Merge results that `overlaps` remembers between runs.
//!
//! What a merge conflicts on depends only on trees and commits, which never
//! change, so a result stays right for good. The rest that git looks at,
//! settings and attributes, goes into a stamp: when that differs, everything
//! is forgotten.

use crate::error::Result;
use crate::repo::Repo;
use crate::store::{ObjectType, Oid};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[derive(Serialize, Deserialize, Default)]
struct Stored {
    stamp: String,
    /// Conflicting files by what was merged.
    conflicts: BTreeMap<String, Vec<String>>,
}

pub struct Known<'a> {
    repo: &'a Repo,
    /// Those whose merges will be asked for.
    files: Vec<&'a String>,
    /// Read when first needed: often there is nothing to merge at all.
    old: OnceLock<Stored>,
    /// What this run asked for. Only that is kept, so the file stays small.
    used: Mutex<BTreeMap<String, Vec<String>>>,
}

impl<'a> Known<'a> {
    pub fn new(repo: &'a Repo, files: impl Iterator<Item = &'a String>) -> Self {
        Self {
            repo,
            files: files.collect(),
            old: OnceLock::new(),
            used: Mutex::default(),
        }
    }

    fn file(&self) -> PathBuf {
        self.repo.state.join("merges.json")
    }

    fn old(&self) -> Result<&Stored> {
        if let Some(old) = self.old.get() {
            return Ok(old);
        }
        let stamp = stamp(self.repo, self.files.iter().copied())?;
        // Without a readable file everything is just merged again.
        let old = fs::read(self.file())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Stored>(&bytes).ok())
            .filter(|old| old.stamp == stamp)
            .unwrap_or_else(|| Stored {
                stamp,
                conflicts: BTreeMap::new(),
            });
        Ok(self.old.get_or_init(|| old))
    }

    /// The conflicts of the merge that `key` stands for.
    pub fn conflicts(
        &self,
        key: &[&str],
        merge: impl FnOnce() -> Result<Vec<String>>,
    ) -> Result<Vec<String>> {
        let key = key.join(" ");
        let found = match self.old()?.conflicts.get(&key) {
            Some(found) => found.clone(),
            None => merge()?,
        };
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        used.insert(key, found.clone());
        Ok(found)
    }

    /// Remember this run's results. Failing to only makes the next run slower.
    pub fn save(self) {
        let file = self.file();
        let Some(old) = self.old.into_inner() else {
            return; // nothing was asked
        };
        let conflicts = self.used.into_inner().unwrap_or_else(|e| e.into_inner());
        if conflicts == old.conflicts {
            return;
        }
        let stored = Stored {
            stamp: old.stamp,
            conflicts,
        };
        // Another run may be saving too: whole files only, and the last one wins.
        let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
        let saved = serde_json::to_vec(&stored).is_ok_and(|bytes| fs::write(&tmp, bytes).is_ok())
            && fs::rename(&tmp, &file).is_ok();
        if !saved {
            let _ = fs::remove_file(tmp);
        }
    }
}

/// A hash of whatever else can change how `files` are merged.
fn stamp<'a>(repo: &Repo, files: impl Iterator<Item = &'a String>) -> Result<String> {
    // Attributes come from the main working tree.
    let files: Vec<PathBuf> = files.map(|f| crate::names::path(f)).collect();
    let dirs: BTreeSet<&Path> = files.iter().flat_map(|f| f.ancestors().skip(1)).collect();
    let mut all = format!(
        "{} in-process\n{}",
        env!("CARGO_PKG_VERSION"),
        repo.git.settings()?
    )
    .into_bytes();
    let info = repo.state.with_file_name("info").join("attributes");
    let per_dir = dirs
        .into_iter()
        .map(|d| repo.root.join(d).join(".gitattributes"));
    for path in std::iter::once(info).chain(per_dir) {
        if let Ok(text) = fs::read(&path) {
            all.extend(path.as_os_str().as_encoded_bytes());
            all.push(0);
            all.extend(text);
            all.push(0);
        }
    }
    // A hash, because settings can hold passwords.
    let hash = Oid::hash_object(ObjectType::Blob, &all)
        .map_err(|e| crate::error::Error::new("git_failed", e.message()))?;
    Ok(hash.to_string())
}
