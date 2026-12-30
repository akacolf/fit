//! macOS and Linux.

use super::Facts;
use crate::store::Repository;
use std::borrow::Cow;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

pub use std::os::unix::ffi::{OsStrExt, OsStringExt};
pub use std::os::unix::fs::MetadataExt;

pub const HOME: &[&str] = &["HOME"];
/// The name of a program's file.
pub const EXE: &str = "";

// --- files

pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    fs::canonicalize(path)
}

pub fn with_slashes(path: &[u8]) -> Cow<'_, [u8]> {
    Cow::Borrowed(path)
}

/// Whether git can have a file of this name here.
pub fn can_name(_: &[u8]) -> bool {
    true
}

/// Whether links can be made in a working tree. If not, git writes files that say where
/// they lead.
pub fn has_links(_: &Repository) -> bool {
    true
}

pub fn symlink(target: &[u8], link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(OsStr::from_bytes(target), link)
}

/// Whether this is a file system on this computer that is known to give a directory a new time
/// whenever a name in it comes or goes. Those on a network can be late with it, or leave it out.
#[cfg(target_os = "linux")]
pub fn keeps_times(top: &Path) -> bool {
    // As in linux/magic.h: ext2 to ext4, XFS, Btrfs, tmpfs, overlayfs, F2FS, and ZFS.
    const KNOWN: [i128; 7] = [
        0xef53,
        0x5846_5342,
        0x9123_683e,
        0x0102_1994,
        0x794c_7630,
        0xf2f5_2010,
        0x2fc1_2fc1,
    ];
    file_system(top).is_some_and(|found| KNOWN.contains(&i128::from(found.f_type)))
}

#[cfg(target_os = "macos")]
pub fn keeps_times(top: &Path) -> bool {
    file_system(top).is_some_and(|found| {
        let name = found.f_fstypename.iter().map(|c| *c as u8);
        let name: Vec<u8> = name.take_while(|c| *c != 0).collect();
        name == b"apfs" || name == b"hfs"
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn keeps_times(_: &Path) -> bool {
    false
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn file_system(path: &Path) -> Option<libc::statfs> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut found = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the path ends in a zero byte, and what is found is only used if there is some.
    unsafe { (libc::statfs(path.as_ptr(), found.as_mut_ptr()) == 0).then(|| found.assume_init()) }
}

/// A directory whose files are looked at by name.
pub struct Dir {
    file: File,
    /// The name with a zero byte, in the same memory each time.
    name: Vec<u8>,
}

impl Dir {
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            file: File::open(path)?,
            name: Vec::new(),
        })
    }

    /// About all ordinary files in it, which macOS can tell at once in little more than half the
    /// time. It may leave some out, or all.
    #[cfg(target_os = "macos")]
    pub fn all_facts(&mut self, mut each: impl FnMut(&[u8], Facts)) {
        const REGULAR: u32 = 1; // VREG
        const COMMON: u32 = libc::ATTR_CMN_RETURNED_ATTRS
            | libc::ATTR_CMN_NAME
            | libc::ATTR_CMN_OBJTYPE
            | libc::ATTR_CMN_MODTIME
            | libc::ATTR_CMN_CHGTIME
            | libc::ATTR_CMN_OWNERID
            | libc::ATTR_CMN_GRPID
            | libc::ATTR_CMN_ACCESSMASK
            | libc::ATTR_CMN_FILEID;
        let mut wanted = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: COMMON,
            volattr: 0,
            dirattr: 0,
            fileattr: libc::ATTR_FILE_DATALENGTH,
            forkattr: 0,
        };
        let mut all = vec![0u8; 32 << 10];
        loop {
            // SAFETY: the directory is open, and both buffers are as large as it says.
            let count = unsafe {
                libc::getattrlistbulk(
                    self.file.as_raw_fd(),
                    (&raw mut wanted).cast(),
                    all.as_mut_ptr().cast(),
                    all.len(),
                    0,
                )
            };
            if count <= 0 {
                return;
            }
            let mut rest = &all[..];
            for _ in 0..count {
                let n = |at: usize| {
                    let bytes = rest.get(at..at + 4)?;
                    Some(u32::from_ne_bytes(bytes.try_into().ok()?))
                };
                let Some(length) = n(0).map(|length| length as usize) else {
                    return;
                };
                // First the length, then which attributes there are, in five groups, and then
                // these, in the order of their bits. If one is missing, the others move up.
                let facts = || {
                    if (n(4)? | libc::ATTR_CMN_RETURNED_ATTRS) != COMMON
                        || n(16)? != libc::ATTR_FILE_DATALENGTH
                        || n(32)? != REGULAR
                    {
                        return None;
                    }
                    // Where it is, counted from here, and how long, with a zero byte.
                    let start = 24 + n(24)? as usize;
                    let name = rest.get(start..start + (n(28)? as usize).checked_sub(1)?)?;
                    // Seconds have eight bytes, of which an index keeps the lower four.
                    let time = |at: usize| Some((n(at)? as i32, n(at + 8)?));
                    let facts = Facts {
                        file: true,
                        link: false,
                        mtime: time(36)?,
                        ctime: time(52)?,
                        uid: n(68)?,
                        gid: n(72)?,
                        runs: n(76)? & 0o100 != 0,
                        ino: n(80)?,
                        size: n(88)?,
                    };
                    Some((name, facts))
                };
                if let Some((name, facts)) = facts() {
                    each(name, facts);
                }
                match rest.get(length..) {
                    Some(after) if length > 0 => rest = after,
                    _ => return,
                }
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn all_facts(&mut self, _: impl FnMut(&[u8], Facts)) {}

    /// Only a directory itself, and not what a link leads to.
    pub fn open_real(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let how = libc::O_DIRECTORY | libc::O_NOFOLLOW;
        Ok(Self {
            file: OpenOptions::new().read(true).custom_flags(how).open(path)?,
            name: Vec::new(),
        })
    }

    /// Make a new file in it, to write to.
    pub fn create(&mut self, name: &[u8], runs: bool) -> io::Result<File> {
        use std::os::fd::FromRawFd;
        self.name.clear();
        self.name.extend(name);
        self.name.push(0);
        let name = CStr::from_bytes_with_nul(&self.name).map_err(io::Error::other)?;
        let how =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let mode: libc::c_uint = if runs { 0o777 } else { 0o666 };
        loop {
            // SAFETY: the directory is open, and the name ends in a zero byte.
            let new = unsafe { libc::openat(self.file.as_raw_fd(), name.as_ptr(), how, mode) };
            if new >= 0 {
                // SAFETY: it was just opened, and nobody else has it.
                return Ok(unsafe { File::from_raw_fd(new) });
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    /// About the file itself, if it is a link.
    pub fn facts(&mut self, name: &[u8]) -> io::Result<Facts> {
        self.name.clear();
        self.name.extend(name);
        self.name.push(0);
        let name = CStr::from_bytes_with_nul(&self.name).map_err(io::Error::other)?;
        let mut found = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the directory is open, the name ends in a zero byte, and what is found is only
        // used if there is some.
        let found = unsafe {
            let at = self.file.as_raw_fd();
            let how = libc::AT_SYMLINK_NOFOLLOW;
            if libc::fstatat(at, name.as_ptr(), found.as_mut_ptr(), how) != 0 {
                return Err(io::Error::last_os_error());
            }
            found.assume_init()
        };
        let kind = found.st_mode & libc::S_IFMT;
        Ok(Facts {
            file: kind == libc::S_IFREG,
            link: kind == libc::S_IFLNK,
            runs: found.st_mode & 0o100 != 0,
            ctime: (found.st_ctime as i32, found.st_ctime_nsec as u32),
            mtime: (found.st_mtime as i32, found.st_mtime_nsec as u32),
            ino: found.st_ino as u32,
            uid: found.st_uid,
            gid: found.st_gid,
            size: found.st_size as u32,
        })
    }
}

/// Whether something failed only because another program has the file open. That stops nobody here.
pub fn in_use(_: &io::Error) -> bool {
    false
}

/// Make an empty file a clone of another one, if the file system can do that.
#[cfg(target_os = "linux")]
pub fn share_blocks(from: &File, to: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: both are open, and nothing else is passed.
    match unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// macOS clones by name, and whole directories at once.
#[cfg(not(target_os = "linux"))]
pub fn share_blocks(_: &File, _: &File) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Make a link that says the same as another one.
pub fn copy_link(from: &Path, to: &Path, _: (&Path, &Path)) -> io::Result<()> {
    std::os::unix::fs::symlink(fs::read_link(from)?, to)
}

/// Give a copied directory the time and the rights of the original.
pub fn finish_dir(dir: &Path, original: &Metadata) -> io::Result<()> {
    File::open(dir)?.set_modified(original.modified()?)?;
    fs::set_permissions(dir, original.permissions())
}

/// Remove a file or a link.
pub fn remove(path: &Path, _: &Metadata) -> io::Result<()> {
    fs::remove_file(path)
}

/// Have a file or directory that was written before reach the disk.
pub fn flush(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// Get out of a directory that is about to be removed, if that is needed.
pub fn leave(_dir: &Path, _to: &Path) {}

/// Whether a file can be run just if `wanted`.
pub fn runs_as(wanted: bool, meta: &Metadata) -> bool {
    wanted == (meta.mode() & 0o100 != 0)
}

/// Whether git would run this file as a hook.
pub fn is_hook(meta: &Metadata) -> bool {
    meta.is_file() && meta.mode() & 0o111 != 0
}

/// For a file that is to be made, which can be run or not.
pub fn runnable(options: &mut OpenOptions, yes: bool) -> &mut OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(if yes { 0o777 } else { 0o666 })
}

/// For a file that is to be made, which nobody else may read.
pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o600)
}

/// Make a directory that nobody else may look into.
pub fn private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(path)
}

/// Take a lock for ourselves, waiting for it. It goes with the file, or with this process.
pub fn lock(file: &File) -> io::Result<()> {
    file.lock()
}

pub fn lock_shared(file: &File) -> io::Result<()> {
    file.lock_shared()
}

/// Whether we have the lock now.
pub fn try_lock(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(fs::TryLockError::WouldBlock) => Ok(false),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

/// A file in memory, read as needed.
pub struct Mapped {
    start: *mut libc::c_void,
    len: usize,
}

// SAFETY: nobody writes to the memory, and it stays until the value is dropped.
unsafe impl Send for Mapped {}
unsafe impl Sync for Mapped {}

impl Mapped {
    pub fn open(path: &Path) -> Option<Self> {
        let file = File::open(path).ok()?;
        let meta = file.metadata().ok()?;
        let len = usize::try_from(meta.len()).ok()?;
        if !meta.is_file() || len == 0 {
            return None;
        }
        // SAFETY: a new mapping of an open file. Git never changes a pack that has its
        // name, and one that is deleted stays readable.
        let start = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        (start != libc::MAP_FAILED).then_some(Self { start, len })
    }

    /// For one that others replace while we have it.
    pub fn open_replaceable(path: &Path) -> Option<Self> {
        Self::open(path)
    }
}

impl std::ops::Deref for Mapped {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the mapping has this length and lives as long as `self`.
        unsafe { std::slice::from_raw_parts(self.start.cast(), self.len) }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: made by `open`, and nothing borrows from it any more.
        unsafe { libc::munmap(self.start, self.len) };
    }
}

// --- text and time

/// A regular expression as `grep` takes them, from the system's own library.
pub struct Regex(Box<libc::regex_t>);

impl Regex {
    pub fn new(text: &str, extended: bool, ignore_case: bool) -> Option<Self> {
        let pattern = CString::new(text).ok()?;
        let mut flags = libc::REG_NOSUB;
        flags |= if extended { libc::REG_EXTENDED } else { 0 };
        flags |= if ignore_case { libc::REG_ICASE } else { 0 };
        // SAFETY: `regcomp` fills it in, and it is only used if that worked.
        unsafe {
            let mut regex: Box<libc::regex_t> = Box::new(std::mem::zeroed());
            let failed = libc::regcomp(&mut *regex, pattern.as_ptr(), flags);
            (failed == 0).then_some(Self(regex))
        }
    }

    pub fn matches(&self, line: &[u8]) -> bool {
        let Ok(line) = CString::new(line) else {
            return false;
        };
        // SAFETY: both are valid, and no positions are asked for.
        unsafe { libc::regexec(&*self.0, line.as_ptr(), 0, std::ptr::null_mut(), 0) == 0 }
    }
}

impl Drop for Regex {
    fn drop(&mut self) {
        // SAFETY: made by `regcomp`, and freed once.
        unsafe { libc::regfree(&mut *self.0) }
    }
}

pub fn contains(all: &[u8], part: &[u8]) -> bool {
    // SAFETY: both are read for the lengths that are given.
    !unsafe {
        libc::memmem(
            all.as_ptr().cast(),
            all.len(),
            part.as_ptr().cast(),
            part.len(),
        )
    }
    .is_null()
}

/// Seconds since 1970 of a time in UTC.
pub fn from_utc(parts: &mut libc::tm) -> i64 {
    // SAFETY: it reads and tidies up the value it is given.
    unsafe { libc::timegm(parts) }
}

/// The same of a time here.
pub fn from_local(parts: &mut libc::tm) -> i64 {
    // SAFETY: it reads and tidies up the value it is given.
    unsafe { libc::mktime(parts) }
}

pub fn to_local(time: i64) -> libc::tm {
    // SAFETY: both point to values of ours.
    unsafe {
        let mut parts = std::mem::zeroed();
        libc::localtime_r(&time, &mut parts);
        parts
    }
}

// --- programs

/// A shell that runs what the user wrote.
pub fn shell(command: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", command]);
    cmd
}

/// `sh` itself, for scripts that are written for it.
pub fn sh() -> io::Result<Command> {
    Ok(Command::new("sh"))
}

/// Run a hook. A script without a first line that says what runs it is for `sh`.
pub fn start_hook(hook: &Path, start: impl Fn(Command) -> io::Result<Child>) -> io::Result<Child> {
    match start(Command::new(hook)) {
        Err(e) if e.raw_os_error() == Some(libc::ENOEXEC) => {
            let mut shell = sh()?;
            shell.arg(hook);
            start(shell)
        }
        other => other,
    }
}

/// Have a program go on when we are done, whatever is typed in the terminal.
pub fn detach(cmd: &mut Command) -> &mut Command {
    std::os::unix::process::CommandExt::process_group(cmd, 0)
}

/// Whether a process is there.
pub fn is_running(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only asks whether the process is there.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    // One that belongs to someone else is there too.
    found || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// How many programs are waiting for a core, on average. `None` if that is not known.
pub fn load() -> Option<f64> {
    let mut load = [0_f64];
    // SAFETY: there is room for the one number that is asked for.
    (unsafe { libc::getloadavg(load.as_mut_ptr(), 1) } == 1).then_some(load[0])
}

pub fn prepare(cmd: &mut Command) -> &mut Command {
    cmd
}

/// How far a command stands back behind what people are using. It still gets most of a core.
const NICE: libc::c_int = 5;

/// Let other programs go first when there is not enough for all.
pub fn yielding(cmd: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    let stand_back = || {
        // SAFETY: plain system calls without pointers, about this process alone. If they are
        // not allowed, it runs as always.
        unsafe {
            if libc::getpriority(libc::PRIO_PROCESS, 0) < NICE {
                libc::setpriority(libc::PRIO_PROCESS, 0, NICE);
            }
        }
        Ok(())
    };
    // SAFETY: it does nothing that is forbidden between fork and exec.
    unsafe { cmd.pre_exec(stand_back) }
}

/// Tells when a child has ended.
pub struct Ended(Option<std::sync::mpsc::Receiver<()>>);

/// Watch a child on a thread. That leaves it to be collected by whoever started it, so its
/// number cannot go to another process before.
pub fn ended(child: &Child) -> Ended {
    let id = child.id();
    let (tell, ended) = std::sync::mpsc::channel();
    let watch = move || {
        loop {
            // SAFETY: there is room for what it says, and it only looks.
            let failed = unsafe {
                let mut found: libc::siginfo_t = std::mem::zeroed();
                let how = libc::WEXITED | libc::WNOWAIT;
                libc::waitid(libc::P_PID, id as libc::id_t, &mut found, how) != 0
            };
            if !failed {
                let _ = tell.send(());
                return;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return;
            }
        }
    };
    let started = std::thread::Builder::new().spawn(watch);
    Ended(started.is_ok().then_some(ended))
}

impl Ended {
    /// Return once it has ended, or after `limit`. This can also be earlier, so look again.
    pub fn wait(&self, _: &Child, limit: Duration) {
        use std::sync::mpsc::RecvTimeoutError::Disconnected;
        let told = self.0.as_ref().map(|ended| ended.recv_timeout(limit));
        if matches!(told, None | Some(Err(Disconnected))) {
            // Nobody watches it, or it was told before.
            std::thread::sleep(limit.min(Duration::from_millis(20)));
        }
    }
}

/// A process and all that it started.
pub struct Family(u32);

/// How long to go after processes that keep starting others.
const CHASE: Duration = Duration::from_secs(5);

impl Family {
    pub fn of(child: &Child) -> io::Result<Self> {
        Ok(Self(child.id()))
    }

    /// Whether all are gone, after the first one ended. All of them have `log` open, which was
    /// locked for them.
    pub fn is_gone(&self, log: &Path) -> io::Result<bool> {
        try_lock(&File::open(log)?)
    }

    /// Kill all, and tell whether all of them could be stopped. The command is not put in a
    /// process group of its own, because then Ctrl-C would no longer reach it.
    pub fn kill(&self) -> bool {
        let root = self.0;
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
    fn a_process_of_someone_else_is_running_too() {
        // The first one, which is that of the system.
        assert!(is_running(1) && is_running(std::process::id()));
        let mut child = Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        assert!(!is_running(child.id()));
        assert!(!is_running(u32::MAX));
    }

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

#[cfg(all(test, target_os = "macos"))]
mod at_once {
    use super::*;

    #[test]
    fn all_at_once_says_the_same_as_one_by_one() {
        let tmp = tempfile::tempdir().unwrap();
        // More than fits in one answer, with names of all lengths.
        for i in 0..400 {
            let name = format!("{i}{}", "n".repeat(i % 200));
            fs::write(tmp.path().join(name), "x".repeat(i)).unwrap();
        }
        fs::write(tmp.path().join("caf\u{e9}"), "").unwrap();
        fs::create_dir(tmp.path().join("dir")).unwrap();
        symlink(b"dir", &tmp.path().join("link")).unwrap();
        let mut program = OpenOptions::new();
        let program = runnable(program.write(true).create_new(true), true);
        program.open(tmp.path().join("program")).unwrap();

        let told = |f: &Facts| {
            let kind = (f.file, f.link, f.runs);
            (kind, f.ctime, f.mtime, f.ino, f.uid, f.gid, f.size)
        };
        let mut dir = Dir::open(tmp.path()).unwrap();
        let mut all = Vec::new();
        dir.all_facts(|name, facts| all.push((name.to_vec(), told(&facts))));
        // All but the directory and the link.
        assert_eq!(all.len(), 402);
        for (name, facts) in all {
            assert_eq!(told(&dir.facts(&name).unwrap()), facts);
        }
    }
}
