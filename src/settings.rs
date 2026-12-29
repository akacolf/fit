//! Defaults for options that are the same every time, from git's own settings.
//!
//! They are not read from a file in the repository: a verify command is run, so
//! whoever could change such a file could run anything on your computer.

use crate::error::{Error, Result};
use crate::git::Git;
use crate::repo::Repo;
use std::path::PathBuf;

/// The command that `land` and `check` run.
pub const VERIFY: &str = "fit.verify";
/// Git-ignored paths to copy, separated by commas.
pub const WARM: &str = "fit.warm";
/// Whether to sign off the commits that you give a message for.
pub const SIGNOFF: &str = "fit.signoff";
pub const AUTHOR_EMAIL: &str = "fit.authorEmail";
pub const DELETE_BRANCH: &str = "fit.deleteBranch";

/// How many tests `land` may run at once.
pub const JOBS: &str = "fit.jobs";
/// The command that prepares a new workspace.
pub const SETUP: &str = "fit.setup";
/// The command that cleans up before a workspace is removed.
pub const TEARDOWN: &str = "fit.teardown";
/// Whether to keep a record of what came of each command, which is on unless turned off.
pub const JOURNAL: &str = "fit.journal";
/// Up to how many tests fit may run at once if nobody says how many.
pub const MAX_JOBS: &str = "fit.maxJobs";
/// Up to how often fit may run a failing test again if nobody says how often.
pub const MAX_RERUNS: &str = "fit.maxReruns";
/// How many runs of fit may have commands going at once on this computer.
pub const MAX_RUNNING: &str = "fit.maxRunning";

/// Whether to say that there is a newer fit, which is on unless turned off.
pub const UPDATE_NOTICE: &str = "fit.updateNotice";

const ALL: [&str; 13] = [
    VERIFY,
    WARM,
    SETUP,
    TEARDOWN,
    JOBS,
    SIGNOFF,
    AUTHOR_EMAIL,
    DELETE_BRANCH,
    JOURNAL,
    MAX_JOBS,
    MAX_RERUNS,
    MAX_RUNNING,
    UPDATE_NOTICE,
];

/// A misspelled setting would be ignored, and work would land untested.
pub fn check_key(key: &str) -> Result<()> {
    let ours = key.to_ascii_lowercase().starts_with("fit.");
    if ours && !ALL.iter().any(|known| known.eq_ignore_ascii_case(key)) {
        return Err(Error::new(
            "bad_arguments",
            format!("fit has no setting {key}, only {}", ALL.join(", ")),
        ));
    }
    Ok(())
}

pub fn is_on(git: &Git, key: &str) -> Result<bool> {
    let Some(value) = git.config(key)? else {
        return Ok(false);
    };
    match value.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => Err(Error::new(
            "bad_setting",
            format!("{key} is '{value}'; it must be true or false"),
        )),
    }
}

/// How many tests may run at once, if someone said that they do not get in each other's way.
pub fn jobs(git: &Git) -> Result<Option<usize>> {
    number(git, JOBS)
}

/// A setting that is a number from 1, if there is one.
pub fn number(git: &Git, key: &str) -> Result<Option<usize>> {
    let Some(value) = git.config(key)? else {
        return Ok(None);
    };
    let number = value.parse().ok().filter(|n| *n > 0);
    number.map(Some).ok_or_else(|| {
        Error::new(
            "bad_setting",
            format!("{key} is '{value}'; it must be a number from 1"),
        )
    })
}

/// The paths to copy: those given, or else those of the setting that exist. A setting
/// is there before the first build is.
pub fn warm(repo: &Repo, given: Vec<PathBuf>, none: bool) -> Result<Vec<PathBuf>> {
    if none || !given.is_empty() {
        return Ok(given);
    }
    let value = repo.git.config(WARM)?.unwrap_or_default();
    let (there, missing): (Vec<_>, Vec<_>) = value
        .split(',')
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .partition(|path| repo.root.join(path).exists());
    for path in missing {
        eprintln!(
            "warning: not copied, as {} is not in {} (setting {WARM})",
            path.display(),
            repo.root.display()
        );
    }
    Ok(there)
}
