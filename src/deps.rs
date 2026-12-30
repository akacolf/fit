//! Installed dependencies that a checkout for tests does not have.
//!
//! They are git-ignored, so a clean checkout lacks them, and what the tests then print
//! seldom says why they work in the workspace and not there.

use crate::git::Git;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Files that name dependencies, and where these are installed next to them.
const INSTALLED: [(&str, &[&str]); 6] = [
    ("package.json", &["node_modules"]),
    ("pyproject.toml", &[".venv", "venv"]),
    ("requirements.txt", &[".venv", "venv"]),
    ("setup.py", &[".venv", "venv"]),
    ("composer.json", &["vendor"]),
    ("Gemfile", &["vendor/bundle"]),
];

/// How many to name. A repository can have hundreds of packages.
const NAMED: usize = 3;

/// Directories with dependencies that one of `others` has and the checkout at `site` lacks.
/// Look before it is cleaned: the command may have installed them.
pub fn missing(site: &Path, others: &[&Path]) -> Vec<String> {
    let Ok(index) = Git::at(site).open().and_then(|r| Ok(r.index()?)) else {
        return Vec::new(); // only a hint
    };
    let mut found = BTreeSet::new();
    for entry in index.iter() {
        let file = PathBuf::from(String::from_utf8_lossy(&entry.path).into_owned());
        let Some((_, dirs)) = INSTALLED
            .iter()
            .find(|(name, _)| file.file_name().is_some_and(|f| f == *name))
        else {
            continue;
        };
        for dir in *dirs {
            let dir = file.with_file_name(dir);
            if !site.join(&dir).exists() && others.iter().any(|o| o.join(&dir).is_dir()) {
                found.insert(dir.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    found.into_iter().collect()
}

/// What to add to the message about a failed command. `warm` says how to have them copied.
pub fn hint(missing: &[String], warm: &str) -> String {
    let Some(first) = missing.first() else {
        return String::new();
    };
    let mut names = missing[..missing.len().min(NAMED)].join(", ");
    if missing.len() > NAMED {
        names += &format!(" and {} more", missing.len() - NAMED);
    }
    format!(
        "\n  dependencies are not installed in the checkout it ran in, which has no {names}; if \
         it needs them, let the command install them first, as in \"npm ci && npm test\", or \
         {warm} `--warm {first}`, which copies from the main working tree"
    )
}
