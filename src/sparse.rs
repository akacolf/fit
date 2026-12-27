//! Working trees with only some directories, in the form that git calls cone mode.
//!
//! The choice is in `info/sparse-checkout` of the working tree. The files at the top, those
//! next to the directories that lead to a chosen one, and all below that are there.

use crate::error::{Error, Result};
use crate::store::{self, Repository};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

pub struct Sparse {
    /// Everything below these is there.
    whole: BTreeSet<Vec<u8>>,
    /// Only the files directly in these are. The top is always one of them.
    parents: BTreeSet<Vec<u8>>,
}

impl Sparse {
    /// `None` if the working tree has all files.
    pub fn of(repo: &Repository) -> Result<Option<Self>> {
        if !repo
            .config()?
            .get_bool("core.sparsecheckout")
            .unwrap_or(false)
        {
            return Ok(None);
        }
        match fs::read_to_string(repo.path().join("info/sparse-checkout")) {
            Ok(text) => Self::parse(&text).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn parse(text: &str) -> Result<Self> {
        let mut all = Self {
            whole: BTreeSet::new(),
            parents: BTreeSet::from([Vec::new()]),
        };
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if line.starts_with('#') || line == "/*" || line == "!/*/" {
                continue;
            }
            let name = |pattern: &str| {
                let inner = pattern.strip_prefix('/')?.strip_suffix('/')?;
                let mut plain = String::new();
                let mut chars = inner.chars();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => plain.push(chars.next()?),
                        '*' | '?' | '[' => return None,
                        c => plain.push(c),
                    }
                }
                (!plain.is_empty()).then(|| plain.into_bytes())
            };
            // "!/a/*/" after "/a/" means: only the files directly in it.
            let parent = line
                .strip_prefix('!')
                .and_then(|rest| rest.strip_suffix("*/"))
                .and_then(name);
            if let Some(dir) = parent {
                all.whole.remove(&dir);
                all.parents.insert(dir);
            } else if let Some(dir) = name(line) {
                all.whole.insert(dir);
            } else {
                return Err(Error::new(
                    "unsupported_sparse",
                    format!(
                        "the sparse checkout here uses the pattern '{line}'; fit only knows \
                         whole directories (cone mode)"
                    ),
                ));
            }
        }
        Ok(all)
    }

    pub fn includes(&self, path: &[u8]) -> bool {
        let mut end = path.iter().rposition(|b| *b == b'/').unwrap_or(0);
        if self.parents.contains(&path[..end]) {
            return true;
        }
        while end > 0 {
            if self.whole.contains(&path[..end]) {
                return true;
            }
            end = path[..end].iter().rposition(|b| *b == b'/').unwrap_or(0);
        }
        false
    }

    /// The text of the file for these directories.
    fn text(dirs: &[String]) -> String {
        let mut whole: BTreeSet<&str> = dirs.iter().map(String::as_str).collect();
        // One below another adds nothing.
        whole.retain(|dir| {
            !Path::new(dir)
                .ancestors()
                .skip(1)
                .any(|up| dirs.iter().any(|d| Path::new(d) == up))
        });
        let parents: BTreeSet<String> = whole
            .iter()
            .flat_map(|dir| Path::new(dir).ancestors().skip(1))
            .map(|up| up.to_string_lossy().into_owned())
            .filter(|up| !up.is_empty())
            .collect();
        let escaped = |dir: &str| {
            let special = |c: char| matches!(c, '*' | '?' | '[' | '\\');
            dir.chars().fold(String::new(), |mut all, c| {
                if special(c) {
                    all.push('\\');
                }
                all.push(c);
                all
            })
        };
        let mut text = String::from("/*\n!/*/\n");
        for dir in &parents {
            let dir = escaped(dir);
            text += &format!("/{dir}/\n!/{dir}/*/\n");
        }
        for dir in &whole {
            text += &format!("/{}/\n", escaped(dir));
        }
        text
    }
}

/// Have all directories again, without touching the files yet.
pub fn everything(repo: &Repository) -> Result<()> {
    let mut own = store::Config::open(&repo.path().join("config.worktree"))?;
    own.set_bool("core.sparseCheckout", false)?;
    Ok(())
}

/// Choose the directories of a working tree, without touching its files yet.
pub fn choose(repo: &Repository, dirs: &[String]) -> Result<()> {
    // This setting must not reach the other working trees, so they need files of their
    // own for settings, and the ones that are only about the main one have to move there.
    let common = repo.commondir().join("config");
    let mut shared = store::Config::open(&common)?;
    if !shared
        .get_bool("extensions.worktreeconfig")
        .unwrap_or(false)
    {
        let mut main = store::Config::open(&repo.commondir().join("config.worktree"))?;
        if shared.get_bool("core.bare").unwrap_or(false) {
            main.set_bool("core.bare", true)?;
            shared.remove("core.bare")?;
        }
        if let Ok(top) = shared.get_string("core.worktree") {
            main.set_str("core.worktree", &top)?;
            shared.remove("core.worktree")?;
        }
        shared.set_bool("extensions.worktreeConfig", true)?;
    }
    let mut own = store::Config::open(&repo.path().join("config.worktree"))?;
    own.set_bool("core.sparseCheckout", true)?;
    own.set_bool("core.sparseCheckoutCone", true)?;
    fs::create_dir_all(repo.path().join("info"))?;
    fs::write(repo.path().join("info/sparse-checkout"), Sparse::text(dirs))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Sparse;

    #[test]
    fn a_choice_of_directories_can_be_written_and_read() {
        let dirs: Vec<String> = ["a/b", "a/b/c", "x", "w [1]"].map(String::from).into();
        let text = Sparse::text(&dirs);
        assert_eq!(text, "/*\n!/*/\n/a/\n!/a/*/\n/a/b/\n/w \\[1]/\n/x/\n");
        let sparse = Sparse::parse(&text).unwrap_or_else(|e| panic!("{}", e.message));
        for here in [
            "top",
            "a/file",
            "a/b/file",
            "a/b/c/d/file",
            "x/y",
            "w [1]/f",
        ] {
            assert!(sparse.includes(here.as_bytes()), "{here}");
        }
        for absent in ["b/file", "a/c/file", "xy/file"] {
            assert!(!sparse.includes(absent.as_bytes()), "{absent}");
        }
        assert!(Sparse::parse("*.rs\n").is_err());
    }
}
