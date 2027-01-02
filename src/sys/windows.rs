//! Windows 10 and newer.

use crate::store::Repository;
use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::MetadataExt as _;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::OnceLock;
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, FILETIME, HANDLE,
    INVALID_HANDLE_VALUE, STILL_ACTIVE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, LOCKFILE_EXCLUSIVE_LOCK,
    LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::IO::{DeviceIoControl, OVERLAPPED};
use windows_sys::Win32::System::Ioctl::{
    DUPLICATE_EXTENTS_DATA, FSCTL_DUPLICATE_EXTENTS_TO_FILE, FSCTL_GET_INTEGRITY_INFORMATION,
    FSCTL_GET_INTEGRITY_INFORMATION_BUFFER, FSCTL_SET_REPARSE_POINT,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JobObjectBasicAccountingInformation, QueryInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READONLY,
    UnmapViewOfFile,
};
use windows_sys::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED,
    GetExitCodeProcess, GetSystemTimes, OpenProcess, OpenThread, PROCESS_QUERY_LIMITED_INFORMATION,
    ResumeThread, THREAD_SUSPEND_RESUME, WaitForSingleObject,
};

/// Programs that come with git set the first.
pub const HOME: &[&str] = &["HOME", "USERPROFILE"];
pub const EXE: &str = ".exe";

// --- names of files

/// A name that git has but Windows cannot. No file can be called this, so there is none.
const IMPOSSIBLE: &str = "<not a name on Windows>";

pub trait OsStrExt {
    fn from_bytes(bytes: &[u8]) -> &Self;
    fn as_bytes(&self) -> &[u8];
}

impl OsStrExt for OsStr {
    fn from_bytes(bytes: &[u8]) -> &Self {
        OsStr::new(std::str::from_utf8(bytes).unwrap_or(IMPOSSIBLE))
    }

    fn as_bytes(&self) -> &[u8] {
        self.as_encoded_bytes()
    }
}

pub trait OsStringExt {
    fn from_vec(bytes: Vec<u8>) -> Self;
}

impl OsStringExt for OsString {
    fn from_vec(bytes: Vec<u8>) -> Self {
        OsStr::from_bytes(&bytes).to_os_string()
    }
}

/// Seconds from 1601, where Windows begins to count, to 1970.
const EPOCH: i64 = 11_644_473_600;

/// What git writes into its index. Like it, say nothing about owners and numbers of files.
pub trait MetadataExt {
    fn facts(&self) -> &Metadata;

    fn mtime(&self) -> i64 {
        (self.facts().last_write_time() / 10_000_000) as i64 - EPOCH
    }
    fn mtime_nsec(&self) -> i64 {
        (self.facts().last_write_time() % 10_000_000) as i64 * 100
    }
    fn ctime(&self) -> i64 {
        (self.facts().creation_time() / 10_000_000) as i64 - EPOCH
    }
    fn ctime_nsec(&self) -> i64 {
        (self.facts().creation_time() % 10_000_000) as i64 * 100
    }
    fn dev(&self) -> u64 {
        0
    }
    fn ino(&self) -> u64 {
        0
    }
    fn uid(&self) -> u32 {
        0
    }
    fn gid(&self) -> u32 {
        0
    }
}

impl MetadataExt for Metadata {
    fn facts(&self) -> &Metadata {
        self
    }
}

/// The real path of a file, without the `\\?\` in front that few programs understand.
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let real = fs::canonicalize(path)?;
    let Some(text) = real.to_str() else {
        return Ok(real);
    };
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        return Ok(format!(r"\\{share}").into());
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => Ok(rest.into()),
        _ => Ok(real),
    }
}

pub fn with_slashes(path: &[u8]) -> Cow<'_, [u8]> {
    if !path.contains(&b'\\') {
        return Cow::Borrowed(path);
    }
    let slash = |b: &u8| if *b == b'\\' { b'/' } else { *b };
    Cow::Owned(path.iter().map(slash).collect())
}

/// Whether git can have a file of this name here. It must not lead elsewhere: `\` separates
/// directories, and `:` names a drive or a hidden part of a file. Windows takes some names
/// for devices.
pub fn can_name(path: &[u8]) -> bool {
    let Ok(path) = std::str::from_utf8(path) else {
        return false;
    };
    path.split('/').all(|part| {
        let stem = part.split('.').next().unwrap_or(part).trim_end();
        let numbered = |device: &str| {
            let end = stem.get(..3).filter(|s| s.eq_ignore_ascii_case(device));
            end.is_some() && matches!(stem.as_bytes()[3..], [b'1'..=b'9'])
        };
        let device = ["con", "prn", "aux", "nul"]
            .iter()
            .any(|name| stem.eq_ignore_ascii_case(name));
        let odd = |c: char| c < ' ' || r#"<>:"\|?*"#.contains(c);
        !(part.contains(odd)
            || part.ends_with(['.', ' '])
            || device
            || numbered("com")
            || numbered("lpt"))
    })
}

// --- files

/// NTFS keeps such times, but may note them late.
pub fn keeps_times(_: &Path) -> bool {
    false
}

/// To look at files by name, which is only done where `keeps_times`.
pub struct Dir;

impl Dir {
    pub fn open(_: &Path) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn facts(&mut self, _: &[u8]) -> io::Result<super::Facts> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn all_facts(&mut self, _: impl FnMut(&[u8], super::Facts)) {}
}

pub fn has_links(repo: &Repository) -> bool {
    let set = repo.config().and_then(|c| c.get_bool("core.symlinks"));
    // Git for Windows, too, only makes links if it is told that they work.
    set.unwrap_or(false)
}

/// Ask the file system for something, with `input` and room for an answer.
fn control<I: ?Sized, O>(
    file: &File,
    code: u32,
    input: Option<&I>,
    answer: Option<&mut O>,
) -> io::Result<()> {
    let (from, from_len) = input.map_or((std::ptr::null(), 0), |i| {
        ((&raw const *i).cast(), size_of_val(i) as u32)
    });
    let (to, to_len) = answer.map_or((std::ptr::null_mut(), 0), |o| {
        ((&raw mut *o).cast(), size_of::<O>() as u32)
    });
    let mut got = 0;
    // SAFETY: both are as long as we say, and the file is open.
    checked(unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            from,
            from_len,
            to,
            to_len,
            &mut got,
            std::ptr::null_mut(),
        )
    })
}

/// Make an empty file a clone of another one, if the file system can do that, as the ReFS of
/// a Dev Drive can.
pub fn share_blocks(from: &File, to: &File) -> io::Result<()> {
    // Only file systems that can clone answer this. Clones are made of whole clusters.
    let mut facts = FSCTL_GET_INTEGRITY_INFORMATION_BUFFER::default();
    control::<(), _>(
        from,
        FSCTL_GET_INTEGRITY_INFORMATION,
        None,
        Some(&mut facts),
    )?;
    let cluster = u64::from(facts.ClusterSizeInBytes).max(1);
    let len = from.metadata()?.len();
    to.set_len(len)?;
    let end = len.div_ceil(cluster) * cluster;
    // One request is for less than 4 GB.
    const MOST: u64 = 1 << 30;
    let mut at = 0;
    while at < end {
        let count = MOST.min(end - at);
        let extents = DUPLICATE_EXTENTS_DATA {
            FileHandle: from.as_raw_handle(),
            SourceFileOffset: at as i64,
            TargetFileOffset: at as i64,
            ByteCount: count as i64,
        };
        control::<_, ()>(to, FSCTL_DUPLICATE_EXTENTS_TO_FILE, Some(&extents), None)?;
        at += count;
    }
    Ok(())
}

/// Make a link to a directory that needs no special rights. It has to have a full path.
pub fn junction(target: &Path, link: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::fs::OpenOptionsExt as _;
    const MOUNT_POINT: u32 = 0xA000_0003;
    // Only here does Windows not take `/` for a separator.
    let separator = |c| {
        if c == u16::from(b'/') {
            u16::from(b'\\')
        } else {
            c
        }
    };
    let plain: Vec<u16> = target.as_os_str().encode_wide().map(separator).collect();
    let real: Vec<u16> = r"\??\"
        .encode_utf16()
        .chain(plain.iter().copied())
        .collect();
    // Where each of the two names is and how long, in bytes, and then the names.
    let bytes = |units: usize| u16::try_from(units * 2).map_err(|_| io::ErrorKind::InvalidInput);
    let mut data = vec![
        0,
        bytes(real.len())?,
        bytes(real.len() + 1)?,
        bytes(plain.len())?,
    ];
    data.extend(real.into_iter().chain([0]).chain(plain).chain([0]));
    let tag = [MOUNT_POINT as u16, (MOUNT_POINT >> 16) as u16];
    let head = tag.into_iter().chain([bytes(data.len())?, 0]);
    let all: Vec<u16> = head.chain(data).collect();
    fs::create_dir(link)?;
    let made = File::options()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(link)
        .and_then(|dir| control::<_, ()>(&dir, FSCTL_SET_REPARSE_POINT, Some(&all[..]), None));
    made.inspect_err(|_| drop(fs::remove_dir(link)))
}

/// Make a link that says the same as another one. Junctions, which pnpm uses in `node_modules`,
/// always have full paths: what leads into the original has to lead into the copy instead.
pub fn copy_link(from: &Path, to: &Path, (old, new): (&Path, &Path)) -> io::Result<()> {
    use std::os::windows::fs::FileTypeExt as _;
    let target = fs::read_link(from)?;
    let is_dir = fs::symlink_metadata(from)?.file_type().is_symlink_dir();
    if is_dir && target.is_absolute() {
        return match target.strip_prefix(old) {
            Ok(inside) => junction(&new.join(inside), to),
            Err(_) => junction(&target, to),
        };
    }
    match is_dir {
        true => std::os::windows::fs::symlink_dir(target, to),
        false => std::os::windows::fs::symlink_file(target, to),
    }
}

/// Directories have no rights to copy, and nobody goes by their times.
pub fn finish_dir(_: &Path, _: &Metadata) -> io::Result<()> {
    Ok(())
}

pub fn symlink(target: &[u8], link: &Path) -> io::Result<()> {
    // Windows itself does not follow one with `/` in it.
    let target = String::from_utf8_lossy(target).replace('/', r"\");
    let there = link.parent().unwrap_or(link).join(&target);
    if there.is_dir() {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

/// Whether something may have failed only because another program has the file open. A file
/// that was deleted while open counts as one that nobody may access, until all have closed it.
pub fn in_use(e: &io::Error) -> bool {
    let code = e.raw_os_error().map(|code| code as u32);
    matches!(code, Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION))
}

/// Remove a file or a link. One to a directory counts as a directory.
pub fn remove(path: &Path, meta: &Metadata) -> io::Result<()> {
    const DIRECTORY: u32 = 0x10;
    if meta.file_attributes() & DIRECTORY != 0 {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

/// Have a file or directory that was written before reach the disk. Only whoever may write to
/// it can do that here, so this is up to whoever wrote it.
pub fn flush(_: &Path) -> io::Result<()> {
    Ok(())
}

/// Get out of a directory that is about to be removed: nobody can remove one that we are in.
pub fn leave(dir: &Path, to: &Path) {
    let here = std::env::current_dir().and_then(canonicalize);
    if here.is_ok_and(|here| canonicalize(dir).is_ok_and(|dir| here.starts_with(dir))) {
        let _ = std::env::set_current_dir(to);
    }
}

/// Files do not say here whether they can be run. Git keeps what it knows about that.
pub fn runs_as(_wanted: bool, _: &Metadata) -> bool {
    true
}

pub fn is_hook(meta: &Metadata) -> bool {
    meta.is_file()
}

pub fn runnable(options: &mut OpenOptions, _yes: bool) -> &mut OpenOptions {
    options
}

/// The user's temporary directory is private already.
pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    options
}

pub fn private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir(path)
}

/// Locks here keep others from reading and writing what is locked, which nobody wants. So
/// lock a byte far behind the end of any file, as SQLite does.
fn lock_far_away(file: &File, flags: u32) -> io::Result<()> {
    // SAFETY: zeros are a valid value, and it outlives the call, which waits.
    let done = unsafe {
        let mut at: OVERLAPPED = std::mem::zeroed();
        at.Anonymous.Anonymous.Offset = 0;
        at.Anonymous.Anonymous.OffsetHigh = 0x4000_0000;
        LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut at)
    };
    checked(done)
}

fn checked(done: i32) -> io::Result<()> {
    match done {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

pub fn lock(file: &File) -> io::Result<()> {
    lock_far_away(file, LOCKFILE_EXCLUSIVE_LOCK)
}

pub fn lock_shared(file: &File) -> io::Result<()> {
    lock_far_away(file, 0)
}

/// Whether we have the lock now.
pub fn try_lock(file: &File) -> io::Result<bool> {
    match lock_far_away(file, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY) {
        Ok(()) => Ok(true),
        Err(e) if e.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) => Ok(false),
        Err(e) => Err(e),
    }
}

/// A file in memory. Nobody can replace or delete one that is mapped, so that is only done
/// where it saves much.
pub enum Mapped {
    Read(Vec<u8>),
    View {
        start: MEMORY_MAPPED_VIEW_ADDRESS,
        len: usize,
    },
}

// SAFETY: nobody writes to the memory, and it stays until the value is dropped.
unsafe impl Send for Mapped {}
unsafe impl Sync for Mapped {}

/// Reading less than this takes no longer than mapping it.
const SMALL: usize = 1 << 20;

impl Mapped {
    pub fn open(path: &Path) -> Option<Self> {
        let (file, len) = Self::file(path)?;
        if len <= SMALL {
            return Self::whole(file, len);
        }
        // SAFETY: a new mapping of an open file, which stays when the handle to it is closed.
        // Git never changes a pack that has its name.
        unsafe {
            let null = std::ptr::null();
            let mapping =
                CreateFileMappingW(file.as_raw_handle(), null, PAGE_READONLY, 0, 0, null.cast());
            if mapping.is_null() {
                return None;
            }
            let _mapping = OwnedHandle::from_raw_handle(mapping);
            let start = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len);
            (!start.Value.is_null()).then_some(Self::View { start, len })
        }
    }

    /// For one that others replace while we have it.
    pub fn open_replaceable(path: &Path) -> Option<Self> {
        let (file, len) = Self::sized(super::open(path).ok()?)?;
        Self::whole(file, len)
    }

    fn file(path: &Path) -> Option<(File, usize)> {
        Self::sized(File::open(path).ok()?)
    }

    fn sized(file: File) -> Option<(File, usize)> {
        let meta = file.metadata().ok()?;
        let len = usize::try_from(meta.len()).ok()?;
        (meta.is_file() && len > 0).then_some((file, len))
    }

    fn whole(mut file: File, len: usize) -> Option<Self> {
        let mut bytes = Vec::with_capacity(len);
        file.read_to_end(&mut bytes).ok()?;
        Some(Self::Read(bytes))
    }
}

impl std::ops::Deref for Mapped {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Read(bytes) => bytes,
            // SAFETY: the view has this length and lives as long as `self`.
            Self::View { start, len } => unsafe {
                std::slice::from_raw_parts(start.Value.cast(), *len)
            },
        }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        if let Self::View { start, .. } = self {
            // SAFETY: made by `open`, and nothing borrows from it any more.
            unsafe { UnmapViewOfFile(*start) };
        }
    }
}

// --- text and time

/// A regular expression as `grep` takes them.
pub struct Regex(regex::bytes::Regex);

impl Regex {
    pub fn new(text: &str, extended: bool, ignore_case: bool) -> Option<Self> {
        let pattern = super::regex::translate(text, extended)?;
        let mut builder = regex::bytes::RegexBuilder::new(&pattern);
        builder.case_insensitive(ignore_case).build().ok().map(Self)
    }

    pub fn matches(&self, line: &[u8]) -> bool {
        self.0.is_match(line)
    }
}

pub fn contains(all: &[u8], part: &[u8]) -> bool {
    memchr::memmem::find(all, part).is_some()
}

unsafe extern "C" {
    #[link_name = "_mkgmtime64"]
    fn timegm(parts: *mut libc::tm) -> i64;
    #[link_name = "_mktime64"]
    fn mktime(parts: *mut libc::tm) -> i64;
}

/// Seconds since 1970 of a time in UTC.
pub fn from_utc(parts: &mut libc::tm) -> i64 {
    // SAFETY: it reads and tidies up the value it is given.
    unsafe { timegm(parts) }
}

/// The same of a time here.
pub fn from_local(parts: &mut libc::tm) -> i64 {
    // SAFETY: it reads and tidies up the value it is given.
    unsafe { mktime(parts) }
}

pub fn to_local(time: i64) -> libc::tm {
    // SAFETY: both point to values of ours.
    unsafe {
        let mut parts = std::mem::zeroed();
        libc::localtime_s(&mut parts, &time);
        parts
    }
}

// --- programs

/// The `sh` of Git for Windows. Not any `bash`: that of Windows itself starts Linux.
fn find_sh() -> Option<&'static Path> {
    static FOUND: OnceLock<Option<PathBuf>> = OnceLock::new();
    let find = || {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
        // It may be in `cmd`, `bin` or `mingw64\bin` of where git is.
        let beside_git = dirs
            .iter()
            .filter(|dir| dir.join("git.exe").is_file())
            .flat_map(|dir| dir.ancestors().skip(1).take(2))
            .map(|top| top.join(r"bin\sh.exe"));
        let usual = [
            ("ProgramFiles", r"Git\bin\sh.exe"),
            ("LOCALAPPDATA", r"Programs\Git\bin\sh.exe"),
        ]
        .into_iter()
        .filter_map(|(var, rest)| Some(PathBuf::from(std::env::var_os(var)?).join(rest)));
        beside_git
            .chain(usual)
            .chain(dirs.iter().map(|dir| dir.join("sh.exe")))
            .find(|file| file.is_file())
    };
    FOUND.get_or_init(find).as_deref()
}

/// A shell that runs what the user wrote: `sh` as on other systems, or `cmd` where there is
/// none.
pub fn shell(command: &str) -> Command {
    if let Some(sh) = find_sh() {
        let mut cmd = Command::new(sh);
        cmd.args(["-c", command]);
        return cmd;
    }
    let mut cmd = Command::new("cmd.exe");
    // It has rules of its own for quotes. With /s it only takes off the outer ones.
    cmd.raw_arg("/d /s /c").raw_arg(format!("\"{command}\""));
    cmd
}

pub fn sh() -> io::Result<Command> {
    find_sh().map(Command::new).ok_or_else(|| {
        let why =
            "this needs sh, which comes with Git for Windows: https://git-scm.com/download/win";
        io::Error::new(io::ErrorKind::NotFound, why)
    })
}

/// Run a hook. Windows itself does not read a first line that says what runs it, but `sh` does.
pub fn start_hook(hook: &Path, start: impl Fn(Command) -> io::Result<Child>) -> io::Result<Child> {
    let mut first = [0; 2];
    let says = File::open(hook)?.read_exact(&mut first).is_ok() && &first == b"#!";
    let mut cmd = sh()?;
    if says {
        cmd.args(["-c", "exec \"$0\" \"$@\""]);
    }
    cmd.arg(String::from_utf8_lossy(&super::git_path(hook)).as_ref());
    start(cmd)
}

pub fn detach(cmd: &mut Command) -> &mut Command {
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
}

pub fn is_running(pid: u32) -> bool {
    // SAFETY: the handle is closed at the end, and there is room for the number.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let _process = OwnedHandle::from_raw_handle(process);
        let mut code = 0;
        GetExitCodeProcess(process, &mut code) != 0 && code == STILL_ACTIVE as u32
    }
}

/// How many cores are busy. Windows does not count what is waiting for one, so watch for a
/// moment.
pub fn load() -> Option<f64> {
    let times = || {
        let mut all = [FILETIME::default(); 3];
        let [idle, kernel, user] = &mut all;
        // SAFETY: there is room for all three.
        let done = unsafe { GetSystemTimes(idle, kernel, user) };
        let number = |t: FILETIME| {
            f64::from(t.dwHighDateTime) * 4_294_967_296.0 + f64::from(t.dwLowDateTime)
        };
        (done != 0).then(|| all.map(number))
    };
    let before = times()?;
    std::thread::sleep(Duration::from_millis(100));
    let after = times()?;
    let spent = |i: usize| after[i] - before[i];
    // The time of the kernel includes that when there was nothing to do.
    let all = spent(1) + spent(2);
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    (all > 0.0).then(|| (1.0 - spent(0) / all) * cores as f64)
}

/// It must not start others before it is in its job.
pub fn prepare(cmd: &mut Command) -> &mut Command {
    // These replace the flags of `yielding`.
    cmd.creation_flags(CREATE_SUSPENDED | BELOW_NORMAL_PRIORITY_CLASS)
}

/// Let other programs go first when there is not enough for all.
pub fn yielding(cmd: &mut Command) -> &mut Command {
    cmd.creation_flags(BELOW_NORMAL_PRIORITY_CLASS)
}

/// Tells when a child has ended.
pub struct Ended;

pub fn ended(_: &Child) -> Ended {
    Ended
}

impl Ended {
    /// Return once it has ended, or after `limit`. This can also be earlier, so look again.
    pub fn wait(&self, child: &Child, limit: Duration) {
        // The largest number stands for no limit at all.
        let ms =
            u32::try_from(limit.as_millis() + 1).map_or(u32::MAX - 1, |ms| ms.min(u32::MAX - 1));
        // SAFETY: the handle is open for as long as the child is there.
        unsafe { WaitForSingleObject(child.as_raw_handle(), ms) };
    }
}

/// A process and all that it started, which Windows calls a job. They are not ended with us,
/// as on other systems.
pub struct Family(OwnedHandle);

impl Family {
    /// Of a child that was just started and does not run yet.
    pub fn of(child: &Child) -> io::Result<Self> {
        let made = || {
            // SAFETY: a new job without a name, whose handle is ours.
            let job = unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Err(io::Error::last_os_error());
                }
                OwnedHandle::from_raw_handle(job)
            };
            // SAFETY: both handles are open.
            checked(unsafe {
                AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle())
            })?;
            resume(child.id())?;
            Ok(Self(job))
        };
        made().inspect_err(|_| {
            // It would wait forever.
            // SAFETY: the handle is open.
            unsafe {
                windows_sys::Win32::System::Threading::TerminateProcess(child.as_raw_handle(), 1)
            };
        })
    }

    pub fn is_gone(&self, _log: &Path) -> io::Result<bool> {
        let mut facts = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: there is room for what is asked for.
        checked(unsafe {
            QueryInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut facts).cast(),
                size_of_val(&facts) as u32,
                std::ptr::null_mut(),
            )
        })?;
        Ok(facts.ActiveProcesses == 0)
    }

    pub fn kill(&self) -> bool {
        // SAFETY: the handle is open.
        unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) != 0 }
    }
}

/// Let a process run that was started without running. It has one thread.
fn resume(pid: u32) -> io::Result<()> {
    // SAFETY: the handles are open where they are used, and the entry says how big it is.
    unsafe {
        let all: HANDLE = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if all == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let _all = OwnedHandle::from_raw_handle(all);
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut more = Thread32First(all, &mut entry);
        while more != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if thread.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let _thread = OwnedHandle::from_raw_handle(thread);
                return match ResumeThread(thread) {
                    u32::MAX => Err(io::Error::last_os_error()),
                    _ => Ok(()),
                };
            }
            more = Thread32Next(all, &mut entry);
        }
    }
    Err(io::Error::other("a new process has no thread"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn names_that_lead_elsewhere_are_refused() {
        for name in [
            "a/b.txt",
            "é",
            "console",
            "com",
            "com10",
            "a b",
            ".gitignore",
            "aux2",
        ] {
            assert!(can_name(name.as_bytes()), "{name}");
        }
        for name in [
            "a\\b",
            "a:b",
            "C:/x",
            "con",
            "d/NUL.txt",
            "com1",
            "LPT9.x",
            "a.",
            "a ",
            "a?",
            "x\ny",
        ] {
            assert!(!can_name(name.as_bytes()), "{name}");
        }
        assert!(!can_name(b"\xe9"));
    }

    #[test]
    fn a_family_is_gone_when_all_are() {
        let log = Path::new("");
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/c", "start /b ping -n 60 127.0.0.1 >nul"]);
        let (mut child, family) = super::super::start(&mut cmd).unwrap();
        child.wait().unwrap();
        assert!(!family.is_gone(log).unwrap());
        assert!(family.kill());
        std::thread::sleep(Duration::from_millis(500));
        assert!(family.is_gone(log).unwrap());
    }

    /// Have a file open for a while so that nobody else can do anything with it.
    fn occupy(path: &Path, millis: u64) -> std::thread::JoinHandle<()> {
        let file = OpenOptions::new().read(true).share_mode(0).open(path);
        let file = file.unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(millis));
            drop(file);
        })
    }

    #[test]
    fn files_that_others_have_open_are_waited_for() {
        use super::super::{create, delete, open, read, replace};
        let tmp = tempfile::TempDir::new().unwrap();
        let (new, path) = (tmp.path().join("new"), tmp.path().join("x"));
        fs::write(&path, "old").unwrap();
        fs::write(&new, "new").unwrap();

        let other = occupy(&path, 200);
        assert!(in_use(&fs::rename(&new, &path).unwrap_err()));
        replace(&new, &path).unwrap();
        other.join().unwrap();

        let other = occupy(&path, 200);
        assert!(in_use(&fs::read(&path).unwrap_err()));
        assert_eq!(read(&path).unwrap(), b"new");
        other.join().unwrap();

        let other = occupy(&path, 200);
        open(&path).unwrap();
        other.join().unwrap();

        let other = occupy(&path, 200);
        create(&path).unwrap();
        other.join().unwrap();

        let other = occupy(&path, 200);
        delete(&path).unwrap();
        other.join().unwrap();
        assert!(!path.exists());
        // What is not there is not waited for.
        assert_eq!(read(&path).unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_file_that_stays_in_use_is_named() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("busy.json");
        fs::write(&path, "x").unwrap();
        let _file = OpenOptions::new().read(true).share_mode(0).open(&path);
        let why = super::super::read(&path).unwrap_err().to_string();
        assert!(why.contains("busy.json"), "{why}");
    }

    #[test]
    fn a_locked_file_can_be_read_and_written() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("x");
        let mine = File::create(&path).unwrap();
        lock(&mine).unwrap();
        fs::write(&path, "text").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"text");
        let other = File::open(&path).unwrap();
        assert!(!try_lock(&other).unwrap());
        drop(mine);
        assert!(try_lock(&other).unwrap());
    }
}
