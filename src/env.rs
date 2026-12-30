//! What a workspace has besides its files: ports of its own, a command that prepares it, and
//! signs that someone works in it.

use crate::commands::show_failure;
use crate::error::{Error, Result};
use crate::names;
use crate::queue;
use crate::repo::{Lock, Repo, Workspace, write_state};
use crate::settings;
use crate::turns::{self, Turn};
use crate::verify::{Outcome, run_logged};
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::ErrorKind;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How many ports each workspace has.
pub const PORTS: u16 = 10;
/// Systems hand out ports from 32768 or 49152 by themselves, so stay below.
const FIRST: u16 = 20000;
const BLOCKS: u16 = 1000;

const SETUP_LIMIT: Duration = Duration::from_secs(1800);
const TEARDOWN_LIMIT: Duration = Duration::from_secs(300);

/// Told to every command that fit runs in a checkout.
pub struct Env {
    name: String,
    root: PathBuf,
    port: Option<u16>,
    /// How many may run at once on this computer, if this one has to wait for that.
    at_once: Option<usize>,
}

impl Env {
    /// For a workspace, or for a checkout for tests, which is locked under its name.
    pub fn of(repo: &Repo, name: &str) -> Result<Self> {
        Ok(Self {
            name: name.into(),
            root: repo.root.clone(),
            port: port(repo, name)?,
            at_once: Some(turns::at_once(&repo.git)?),
        })
    }

    /// For a checkout that is named after its directory.
    pub fn at(repo: &Repo, path: &Path) -> Result<Self> {
        let name = path.file_name().unwrap_or_default();
        Self::of(repo, &name.to_string_lossy())
    }

    /// Wait until the computer has room for one more command.
    pub fn turn(&self) -> Option<Turn> {
        self.at_once.map(turns::take)
    }

    pub fn give(&self, command: &mut Command) {
        command
            .env("FIT_WORKSPACE", &self.name)
            .env("FIT_ROOT", &self.root)
            .env(turns::HAS_TURN, "1");
        match self.port {
            Some(port) => command.env("FIT_PORT", port.to_string()),
            // One from around us belongs to another workspace.
            None => command.env_remove("FIT_PORT"),
        };
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// --- ports

/// Who has which block, by its first port.
type Blocks = BTreeMap<u16, String>;

fn blocks(repo: &Repo) -> Result<Blocks> {
    match crate::sys::read(repo.state.join("ports.json")) {
        // They can be given out again, which nobody has to be asked for.
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Blocks::new()),
        Err(e) => Err(e.into()),
    }
}

/// The first port of a workspace that has been given some.
pub fn known_port(repo: &Repo, name: &str) -> Result<Option<u16>> {
    let found = blocks(repo)?.into_iter().find(|(_, owner)| owner == name);
    Ok(found.map(|(port, _)| port))
}

/// The first of the ports that `name` has to itself among all workspaces and checkouts of
/// this repository. `None` if there are none left.
pub fn port(repo: &Repo, name: &str) -> Result<Option<u16>> {
    let _lock = repo.lock("_ports")?;
    let mut blocks = blocks(repo)?;
    if let Some((port, _)) = blocks.iter().find(|(_, owner)| *owner == name) {
        return Ok(Some(*port));
    }
    let mut gone = Vec::new();
    for (port, owner) in &blocks {
        if !in_use(repo, owner)? {
            gone.push(*port);
        }
    }
    gone.iter().for_each(|port| drop(blocks.remove(port)));

    // Other repositories have lists of their own, so begin somewhere else in each, and
    // pass over what is taken right now.
    let mut hasher = DefaultHasher::new();
    repo.state.hash(&mut hasher);
    let start = (hasher.finish() % u64::from(BLOCKS)) as u16;
    let free = (0..BLOCKS)
        .map(|i| FIRST + (start + i) % BLOCKS * PORTS)
        .find(|port| !blocks.contains_key(port) && (*port..port + PORTS).all(is_free));
    let Some(port) = free else {
        return Ok(None);
    };
    blocks.insert(port, name.into());
    write_state(&repo.state.join("ports.json"), &blocks)?;
    Ok(Some(port))
}

fn is_free(port: u16) -> bool {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
}

/// Whether a workspace or checkout is still there. One that is being made is locked.
fn in_use(repo: &Repo, owner: &str) -> Result<bool> {
    let there = || repo.has_workspace(owner) || queue::idle(repo).iter().any(|n| n == owner);
    if there() {
        return Ok(true);
    }
    let Some(_lock) = repo.try_lock(owner)? else {
        return Ok(true);
    };
    // It may have been finished just before we had the lock.
    Ok(there())
}

// --- preparing a workspace, and cleaning up after it

/// The command to use: the one given, or else that of the setting.
pub fn command(
    repo: &Repo,
    given: Option<String>,
    none: bool,
    key: &str,
) -> Result<Option<String>> {
    match given {
        None if !none => repo.git.config(key),
        given => Ok(given),
    }
}

/// Prepare a new workspace. The caller does not hold its lock, as the command may use fit.
pub fn set_up(repo: &Repo, ws: &Workspace, command: &str) -> Result<()> {
    let _busy = busy(repo, &ws.name)?;
    let env = Env::of(repo, &ws.name)?;
    let outcome = run(repo, ws, command, &env, SETUP_LIMIT)?;
    let Some(how) = failure(&outcome) else {
        return Ok(());
    };
    show_failure(
        &outcome.output,
        outcome.log.as_deref().and_then(Path::to_str),
    );
    Err(Error::new(
        "setup_failed",
        format!(
            "the workspace was not made: `{command}` {how} (setting {}; to go without it: \
             --no-setup)",
            settings::SETUP
        ),
    )
    .with(json!({
        "command": command,
        "exit_code": outcome.exit_code,
        "timed_out": outcome.timed_out,
        "output": outcome.output,
        "log": outcome.log,
    })))
}

/// Clean up before a workspace is removed. Trouble is no reason to keep it, so this returns
/// a warning.
pub fn tear_down(repo: &Repo, ws: &Workspace) -> Result<Option<String>> {
    let Some(command) = repo.git.config(settings::TEARDOWN)? else {
        return Ok(None);
    };
    if !ws.path.exists() {
        return Ok(Some(format!(
            "`{command}` was not run: the directory is gone"
        )));
    }
    // It is short, and makes room for others.
    let env = Env {
        at_once: None,
        ..Env::of(repo, &ws.name)?
    };
    let outcome = run(repo, ws, &command, &env, TEARDOWN_LIMIT)?;
    Ok(failure(&outcome).map(|how| {
        let log = outcome
            .log
            .map(|l| format!("; its output: {}", l.display()));
        format!("`{command}` {how}{}", log.unwrap_or_default())
    }))
}

fn run(repo: &Repo, ws: &Workspace, command: &str, env: &Env, limit: Duration) -> Result<Outcome> {
    run_logged(&ws.path, command, env, limit, &repo.state.join("logs"))
}

fn failure(outcome: &Outcome) -> Option<String> {
    if outcome.timed_out {
        return Some(format!("took too long{}", outcome.leftovers()));
    }
    (outcome.exit_code != 0).then(|| format!("exited with {}", outcome.exit_code))
}

// --- whether someone works there

/// Held while a command works for a workspace without its lock, such as a long test.
pub fn busy(repo: &Repo, name: &str) -> Result<Lock> {
    repo.share_lock(&busy_lock(name))
}

fn busy_lock(name: &str) -> String {
    format!("_busy-{name}")
}

/// When something last happened in a workspace: now if fit is working for it, or else the
/// last checkpoint or the last edit since. The caller does not hold its lock.
pub fn last_active(repo: &Repo, ws: &Workspace) -> Result<u64> {
    let busy = {
        // One at a time, or two who look would take each other for someone at work.
        let _looking = repo.lock("_looking")?;
        // Let go of at once, as a command that begins now waits for it.
        repo.try_lock(&busy_lock(&ws.name))?.is_none()
    };
    if busy {
        return Ok(now());
    }
    // Whoever has it only takes a moment, and may just look, as `fit list` does.
    let _lock = repo.lock(&ws.name)?;
    if !repo.has_workspace(&ws.name) {
        return Ok(now()); // dropped just now, and perhaps made again
    }
    let head = repo.head(ws)?;
    let mut last = head.meta.created_unix;
    if ws.path.exists() {
        let tree = repo.snapshot(ws)?;
        for file in repo.git.changed_files(&head.tree, &tree)? {
            let path = ws.path.join(names::path(&file));
            // Of a deleted file, only its directory can tell.
            let dir = path.ancestors().skip(1).find_map(|d| fs::metadata(d).ok());
            let time = fs::symlink_metadata(&path).ok().or(dir);
            let time = time.and_then(|m| m.modified().ok()?.duration_since(UNIX_EPOCH).ok());
            last = last.max(time.map_or(0, |t| t.as_secs()));
        }
    }
    Ok(last)
}
