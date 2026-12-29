//! Saying that there is a newer fit.
//!
//! No command waits for this. At most once a day, a command starts another fit that looks up
//! the latest release and writes it down for the commands after it. GitHub learns no more
//! from it than from `fit update --check`.
//!
//! No command fails or says anything because this did not work.

use crate::env::now;
use crate::git::Git;
use crate::update::{self, CURRENT, is_newer};
use crate::{rules, settings};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What the fit that looks is started with. It is no command, so that nobody finds it.
pub const LOOK: &str = "--look-for-update";

/// How long to wait before looking, or saying it, again.
const DAY: u64 = 24 * 60 * 60;

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Known {
    looked_unix: u64,
    said_unix: u64,
    latest: Option<String>,
}

/// After a command: say that there is a newer version, and look for one if it is time.
pub fn after_command() {
    // Nobody reads it there, and each machine is a new one.
    let not_here = ["FIT_NO_UPDATE_NOTICE", "CI"];
    if not_here.into_iter().any(|name| var(name).is_some()) {
        return;
    }
    let Some(file) = file() else { return };
    let mut known = read(&file);
    let now = now();
    // A time to come is from a clock that was wrong.
    let due = |then: u64| then > now || now - then >= DAY;
    let newer = known
        .latest
        .clone()
        .filter(|latest| is_newer(latest, CURRENT) == Some(true) && due(known.said_unix));
    let look = due(known.looked_unix);
    if (newer.is_none() && !look) || !wanted() {
        return;
    }
    if newer.is_some() {
        known.said_unix = now;
    }
    if look {
        known.looked_unix = now;
    }
    // Where this cannot be kept, as in a sandbox, it would be said after every command.
    if write(&file, &known).is_none() {
        return;
    }
    if let Some(latest) = newer {
        eprintln!(
            "\nfit {latest} is available, you have {CURRENT}. Run \"{}\" to update fit to the \
             latest version.",
            update::command(&latest)
        );
    }
    if look {
        start_looking(&file);
    }
}

/// Look up the latest version, and write it down.
pub fn look() {
    if let Some(file) = file()
        && let Ok(latest) = update::latest()
    {
        let known = Known {
            latest: Some(latest),
            ..read(&file)
        };
        write(&file, &known);
    }
}

fn start_looking(file: &Path) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.arg(LOOK)
        // Not in a workspace, which someone may remove meanwhile.
        .current_dir(file.parent().unwrap_or(file))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Ctrl-C is not meant for it.
    crate::sys::detach(&mut cmd);
    // Not waited for: it goes on after this command.
    let _ = cmd.spawn();
}

fn wanted() -> bool {
    let value = std::env::current_dir()
        .ok()
        .and_then(|cwd| Git::at(&cwd).config(settings::UPDATE_NOTICE).ok().flatten());
    // A value that makes no sense was most likely meant to turn it off.
    value.is_none_or(|v| rules::parse_bool(&v) == Some(true))
}

fn var(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

/// Where fit keeps what is not about one repository, and can be lost.
pub fn caches() -> Option<PathBuf> {
    let own = if cfg!(windows) {
        "LOCALAPPDATA"
    } else {
        "XDG_CACHE_HOME"
    };
    let caches = var(own)
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(crate::sys::home()?).join(".cache")))?;
    Some(caches.join("fit"))
}

/// One for all repositories.
fn file() -> Option<PathBuf> {
    Some(caches()?.join("update.json"))
}

fn read(file: &Path) -> Known {
    let bytes = fs::read(file).unwrap_or_default();
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn write(file: &Path, known: &Known) -> Option<()> {
    fs::create_dir_all(file.parent()?).ok()?;
    // In one step, as other commands may be reading it.
    let new = file.with_extension(format!("{}.new", std::process::id()));
    let done =
        fs::write(&new, serde_json::to_vec(known).ok()?).and_then(|()| fs::rename(&new, file));
    if done.is_err() {
        let _ = fs::remove_file(&new);
    }
    done.ok()
}
