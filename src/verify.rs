//! Running a test command.

use crate::env::Env;
use crate::error::Result;
use crate::git::REDIRECTING_VARS;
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
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(dir)
        .stdin(Stdio::null());
    for var in REDIRECTING_VARS {
        cmd.env_remove(var);
    }
    env.give(&mut cmd);
    cmd
}

fn code(status: ExitStatus) -> i32 {
    // No code means the command was killed by a signal.
    status.code().unwrap_or(-1)
}

/// Run a command, showing its output on stderr so that stdout stays
/// machine-readable.
pub fn run_shown(dir: &Path, command: &str, env: &Env) -> Result<i32> {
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
    file.lock()?;
    let mut child = shell(dir, command, env)
        .stdout(Stdio::from(file.try_clone()?))
        .stderr(Stdio::from(file))
        .spawn()?;
    let start = Instant::now();
    let mut pause = Duration::from_millis(5);
    let mut all_stopped = true;
    let (status, timed_out) = loop {
        if let Some(status) = child.try_wait()? {
            break (Some(status), false);
        }
        if start.elapsed() >= limit {
            all_stopped = kill_tree(child.id());
            // Not for longer: if it may not be killed, it ends whenever it wants to.
            let mut status = None;
            soon(|| {
                status = child.try_wait()?;
                Ok(status.is_some())
            })?;
            break (status, true);
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(100));
    };
    let output = tail(log)?;
    let left_running = timed_out
        && !(all_stopped && status.is_some() && soon(|| Ok(File::open(log)?.try_lock().is_ok()))?);
    let quiet = !timed_out && File::open(log)?.try_lock().is_ok();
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
    })
}

/// Whether something becomes true. Killed processes take a moment to go.
fn soon(mut check: impl FnMut() -> Result<bool>) -> Result<bool> {
    let start = Instant::now();
    loop {
        if check()? {
            return Ok(true);
        }
        if start.elapsed() >= Duration::from_secs(2) {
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
        if File::open(old).is_ok_and(|f| f.try_lock().is_ok()) {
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

/// How long to go after processes that keep starting others.
const CHASE: Duration = Duration::from_secs(5);

/// Kill a process and everything it started, and tell whether all of them could be
/// stopped. The command is not put in a process group of its own, because then Ctrl-C
/// would no longer reach it.
fn kill_tree(root: u32) -> bool {
    let start = Instant::now();
    let mut doomed = vec![root];
    // If a process dies before one that it has just started is seen, no one can tell
    // any more where that came from. So first keep all of them from starting others.
    // Each is stopped as soon as it is seen: by the time a list of all processes is
    // made, the last of them could have started the next one.
    let mut all = signal(root, libc::SIGSTOP);
    let (mut again, mut first) = (true, true);
    while again {
        again = first;
        first = false;
        let mut i = 0;
        while i < doomed.len() && start.elapsed() < CHASE {
            for child in children(doomed[i]) {
                if !doomed.contains(&child) {
                    // It is no use to wait for those of other users, as with sudo.
                    let stopped = signal(child, libc::SIGSTOP);
                    again |= stopped;
                    all &= stopped;
                    doomed.push(child);
                }
            }
            i += 1;
        }
        if start.elapsed() >= CHASE {
            all = false;
            break;
        }
        // One may have been in the middle of starting another when it was stopped. So the
        // last pass is always one that began a moment later and found nothing.
        std::thread::sleep(Duration::from_millis(10));
    }
    for process in doomed {
        signal(process, libc::SIGKILL);
    }
    all
}

/// Returns whether this was allowed. It is no failure if the process is gone.
fn signal(process: u32, which: libc::c_int) -> bool {
    // 0 and negative numbers stand for groups of processes, and 1 starts all others.
    let pid = match libc::pid_t::try_from(process) {
        Ok(pid) if pid > 1 && process != std::process::id() => pid,
        _ => return false,
    };
    // SAFETY: only takes numbers.
    let failed = unsafe { libc::kill(pid, which) } != 0;
    !(failed && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

#[cfg(target_os = "macos")]
fn children(parent: u32) -> Vec<u32> {
    let mut found = vec![0_u32; 256];
    loop {
        let size = std::mem::size_of_val(found.as_slice());
        // SAFETY: writes at most `size` bytes to the buffer.
        let n = unsafe {
            libc::proc_listchildpids(
                parent as libc::pid_t,
                found.as_mut_ptr().cast(),
                size as libc::c_int,
            )
        };
        let n = usize::try_from(n).unwrap_or(0);
        if n < found.len() {
            found.truncate(n);
            return found;
        }
        // There may be more than fit.
        found = vec![0; found.len() * 4];
    }
}

#[cfg(not(target_os = "macos"))]
fn children(parent: u32) -> Vec<u32> {
    if Path::new("/proc/thread-self/children").exists() {
        listed_children(parent)
    } else {
        searched_children(parent)
    }
}

/// Each thread has a list of the processes it started.
#[cfg(not(target_os = "macos"))]
fn listed_children(parent: u32) -> Vec<u32> {
    let threads = fs::read_dir(format!("/proc/{parent}/task"));
    let lists = threads.into_iter().flatten().flatten();
    let mut found = Vec::new();
    for thread in lists {
        let list = fs::read_to_string(thread.path().join("children")).unwrap_or_default();
        found.extend(
            list.split_whitespace()
                .filter_map(|p| p.parse::<u32>().ok()),
        );
    }
    found
}

/// For kernels built without those lists.
#[cfg(not(target_os = "macos"))]
fn searched_children(parent: u32) -> Vec<u32> {
    let all = fs::read_dir("/proc").into_iter().flatten().flatten();
    all.filter_map(|entry| {
        let pid = entry.file_name().to_str()?.parse().ok()?;
        let stat = fs::read(entry.path().join("stat")).ok()?;
        // The name, in parentheses, can contain anything. The state and the parent follow.
        let end = stat.iter().rposition(|&b| b == b')')?;
        let rest = std::str::from_utf8(&stat[end + 1..]).ok()?;
        let of: u32 = rest.split_whitespace().nth(1)?.parse().ok()?;
        (of == parent).then_some(pid)
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_signals_groups_or_itself() {
        for process in [0, 1, std::process::id(), u32::MAX] {
            // Would only ask whether it exists.
            assert!(!signal(process, 0));
        }
    }

    #[test]
    fn finds_what_a_process_started() {
        let me = std::process::id();
        let mut started: Vec<_> = (0..3)
            .map(|_| Command::new("sleep").arg("60").spawn().unwrap())
            .collect();
        #[cfg(target_os = "macos")]
        let ways = [children(me)];
        #[cfg(not(target_os = "macos"))]
        let ways = [listed_children(me), searched_children(me)];
        for child in &mut started {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        for found in ways {
            assert!(started.iter().all(|c| found.contains(&c.id())), "{found:?}");
        }
        let gone = started[0].id();
        assert!(children(gone).is_empty());
    }
}
