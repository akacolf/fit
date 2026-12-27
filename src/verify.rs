//! Running a test command.

use crate::error::Result;
use crate::git::REDIRECTING_VARS;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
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
}

fn shell(dir: &Path, command: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(dir)
        .stdin(Stdio::null());
    for var in REDIRECTING_VARS {
        cmd.env_remove(var);
    }
    cmd
}

fn code(status: ExitStatus) -> i32 {
    // No code means the command was killed by a signal.
    status.code().unwrap_or(-1)
}

/// Run a command, showing its output on stderr so that stdout stays
/// machine-readable.
pub fn run_shown(dir: &Path, command: &str) -> Result<i32> {
    let status = shell(dir, command)
        .stdout(Stdio::from(std::io::stderr()))
        .status()?;
    Ok(code(status))
}

/// Run a command, collecting its output in a file in `logs`. Only the end of it is
/// returned, because all of it could fill an agent's context.
pub fn run_logged(dir: &Path, command: &str, limit: Duration, logs: &Path) -> Result<Outcome> {
    fs::create_dir_all(logs)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let log = &logs.join(format!("{now:024}-{}.log", std::process::id()));
    let file = File::create(log)?;
    // Everything the command starts inherits the log, and the lock with it.
    file.lock()?;
    let mut child = shell(dir, command)
        .stdout(Stdio::from(file.try_clone()?))
        .stderr(Stdio::from(file))
        .spawn()?;
    let start = Instant::now();
    let mut pause = Duration::from_millis(5);
    let (status, timed_out) = loop {
        if let Some(status) = child.try_wait()? {
            break (status, false);
        }
        if start.elapsed() >= limit {
            kill_tree(child.id());
            break (child.wait()?, true);
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(100));
    };
    let output = tail(log)?;
    let quiet = !timed_out && File::open(log)?.try_lock().is_ok();
    let failed = timed_out || !status.success();
    if failed {
        forget_old(logs);
    } else {
        let _ = fs::remove_file(log);
    }
    Ok(Outcome {
        exit_code: code(status),
        timed_out,
        output,
        log: failed.then(|| log.clone()),
        quiet,
    })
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

/// Kill a process and everything it started. The command is not put in a
/// process group of its own, because then Ctrl-C would no longer reach it.
fn kill_tree(root: u32) {
    // A process that is started after we looked would escape, and live on. So
    // first stop all of them, until looking again shows no more. The number of
    // rounds is limited in case something keeps being continued.
    let mut doomed = vec![root];
    signal("-STOP", &doomed);
    for _ in 0..100 {
        let new = descendants(&doomed);
        if new.is_empty() {
            break;
        }
        signal("-STOP", &new);
        doomed.extend(new);
    }
    signal("-KILL", &doomed);
}

/// Everything that was started by `known`, directly or not, and is not in it.
fn descendants(known: &[u32]) -> Vec<u32> {
    let listing = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid="])
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default();
    let pairs: Vec<(u32, u32)> = listing
        .lines()
        .filter_map(|l| {
            let mut n = l.split_whitespace().map(str::parse);
            Some((n.next()?.ok()?, n.next()?.ok()?))
        })
        .collect();
    let mut all = known.to_vec();
    let mut i = 0;
    while let Some(&parent) = all.get(i) {
        for &(pid, of) in &pairs {
            if of == parent && !all.contains(&pid) {
                all.push(pid);
            }
        }
        i += 1;
    }
    all.split_off(known.len())
}

fn signal(name: &str, pids: &[u32]) {
    let _ = Command::new("kill")
        .arg(name)
        .args(pids.iter().map(u32::to_string))
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_that_keeps_starting_others_is_killed_with_all_of_them() {
        let dir = tempfile::tempdir().unwrap();
        // A name of its own, so that other runs of this test are not mistaken for it.
        let mark = format!(
            "{}.{}",
            90000 + std::process::id() % 9999,
            std::process::id()
        );
        let command = format!("while :; do sleep {mark} & sleep 0.01; done");
        let limit = Duration::from_millis(300);
        let outcome = run_logged(dir.path(), &command, limit, &dir.path().join("logs")).unwrap();
        assert!(outcome.timed_out);
        let left = Command::new("pgrep")
            .args(["-f", &format!("^sleep {mark}")])
            .output()
            .unwrap();
        let left = String::from_utf8_lossy(&left.stdout).into_owned();
        for pid in left.split_whitespace() {
            let _ = Command::new("kill").args(["-KILL", pid]).status();
        }
        assert_eq!(left, "", "these lived on");
    }
}
