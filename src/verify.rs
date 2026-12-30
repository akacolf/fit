//! Running a test command.

use crate::env::Env;
use crate::error::Result;
use crate::git::REDIRECTING_VARS;
use crate::sys;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How much of the output to keep for whoever has to fix the failure.
const TAIL: u64 = 4000;

/// How many logs of failed runs to keep.
const LOGS: usize = 50;

#[derive(Clone)]
pub struct Outcome {
    pub exit_code: i32,
    pub timed_out: bool,
    /// The end of what the command printed.
    pub output: String,
    /// Where all of it is, if the command failed.
    pub log: Option<PathBuf>,
    /// Nothing the command started is still running, as far as we can tell.
    pub quiet: bool,
    /// Its time was up, but something it started could not be stopped.
    pub left_running: bool,
    /// How long it took until it could begin.
    pub waited: Duration,
}

impl Outcome {
    /// To say after a message that the time was up.
    pub fn leftovers(&self) -> &'static str {
        if self.left_running {
            ", and something it started is still running"
        } else {
            ""
        }
    }
}

fn shell(dir: &Path, command: &str, env: &Env) -> Command {
    let mut cmd = sys::shell(command);
    cmd.current_dir(dir).stdin(Stdio::null());
    for var in REDIRECTING_VARS {
        cmd.env_remove(var);
    }
    env.give(&mut cmd);
    sys::yielding(&mut cmd);
    cmd
}

fn code(status: ExitStatus) -> i32 {
    // No code means the command was killed by a signal.
    status.code().unwrap_or(-1)
}

/// Run a command, showing its output on stderr so that stdout stays
/// machine-readable.
pub fn run_shown(dir: &Path, command: &str, env: &Env) -> Result<i32> {
    let _turn = env.turn();
    let status = shell(dir, command, env)
        .stdout(Stdio::from(std::io::stderr()))
        .status()?;
    Ok(code(status))
}

/// Run a command, collecting its output in a file in `logs`. Only the end of it is
/// returned, because all of it could fill an agent's context.
pub fn run_logged(
    dir: &Path,
    command: &str,
    env: &Env,
    limit: Duration,
    logs: &Path,
) -> Result<Outcome> {
    let began = Instant::now();
    let _turn = env.turn();
    let waited = began.elapsed();
    fs::create_dir_all(logs)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    // Several can start at the same moment, also in this process.
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    let log = &logs.join(format!("{now:024}-{}-{n}.log", std::process::id()));
    let file = File::create(log)?;
    // Everything the command starts inherits the log, and the lock with it.
    sys::lock(&file)?;
    let (mut child, family) = {
        let mut cmd = shell(dir, command, env);
        cmd.stdout(Stdio::from(file.try_clone()?))
            .stderr(Stdio::from(file));
        // The command goes at the end of this, and with it our hold on the log.
        sys::start(&mut cmd)?
    };
    let start = Instant::now();
    let ended = sys::ended(&child);
    let mut all_stopped = true;
    let (status, timed_out) = loop {
        if let Some(status) = child.try_wait()? {
            break (Some(status), false);
        }
        if start.elapsed() >= limit {
            all_stopped = family.kill();
            // Not for longer: if it may not be killed, it ends whenever it wants to.
            let mut status = None;
            soon(PROMPT, || {
                status = child.try_wait()?;
                Ok(status.is_some())
            })?;
            break (status, true);
        }
        ended.wait(&child, limit.saturating_sub(start.elapsed()));
    };
    let output = tail(log)?;
    let left_running = timed_out
        && !(all_stopped && status.is_some() && soon(PROMPT, || Ok(family.is_gone(log)?))?);
    // Helpers of build tools often end a moment after the command.
    let quiet = !timed_out && soon(MOMENT, || Ok(family.is_gone(log)?))?;
    let failed = timed_out || !status.is_some_and(|s| s.success());
    if failed {
        forget_old(logs);
    } else {
        let _ = fs::remove_file(log);
    }
    Ok(Outcome {
        exit_code: status.map_or(-1, code),
        timed_out,
        output,
        log: failed.then(|| log.clone()),
        quiet,
        left_running,
        waited,
    })
}

/// How long killed processes may take to go.
const PROMPT: Duration = Duration::from_secs(2);

/// How long to wait for what a command left behind, before its checkout is given up.
const MOMENT: Duration = Duration::from_millis(100);

/// Whether something becomes true within `limit`.
fn soon(limit: Duration, mut check: impl FnMut() -> Result<bool>) -> Result<bool> {
    let start = Instant::now();
    loop {
        if check()? {
            return Ok(true);
        }
        if start.elapsed() >= limit {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Remove all but the newest logs, and never one that is being written.
fn forget_old(logs: &Path) {
    let Ok(entries) = fs::read_dir(logs) else {
        return;
    };
    let mut all: Vec<PathBuf> = entries.filter_map(|e| Some(e.ok()?.path())).collect();
    all.sort();
    for old in all.iter().rev().skip(LOGS) {
        if File::open(old).is_ok_and(|f| sys::try_lock(&f).unwrap_or(false)) {
            let _ = fs::remove_file(old);
        }
    }
}

fn tail(log: &Path) -> Result<String> {
    let mut file = File::open(log)?;
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(TAIL)))?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_of_a_command_is_told_and_its_exit_code_is_left() {
        let (mut child, _family) = sys::start(&mut sys::shell("exit 3")).unwrap();
        let ended = sys::ended(&child);
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            ended.wait(&child, Duration::from_secs(600));
        }
        assert!(start.elapsed() < Duration::from_secs(300));
        assert_eq!(code(child.wait().unwrap()), 3);
        // It can be asked again, and comes back in time.
        ended.wait(&child, Duration::from_secs(1));
    }

    #[test]
    fn waiting_for_a_command_has_a_limit() {
        let (mut child, family) = sys::start(&mut sys::shell("sleep 600")).unwrap();
        sys::ended(&child).wait(&child, Duration::from_millis(20));
        assert!(child.try_wait().unwrap().is_none());
        family.kill();
        child.wait().unwrap();
    }
}
