//! Converting files on their way in and out, for what libgit2 does not do itself.
//!
//! Line endings are built in. Filters that are programs, such as Git LFS, are not, and without
//! them their files would be stored as they are on disk. `ident` is, but it only heeds the
//! first `$Id` of a file, and stores all up to the next `$` as `$Id$`, whatever it is.

use crate::store::{self, Binding, Oid, Repository, raw};
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Once;

#[repr(C)]
struct Source {
    _private: [u8; 0],
}

type Check =
    extern "C" fn(*mut Filter, *mut *mut c_void, *const Source, *const *const c_char) -> c_int;
type Stream = extern "C" fn(
    *mut *mut raw::git_writestream,
    *mut Filter,
    *mut *mut c_void,
    *const Source,
    *mut raw::git_writestream,
) -> c_int;

/// `git_filter`, which the bindings leave out.
#[repr(C)]
struct Filter {
    version: c_uint,
    attributes: *const c_char,
    initialize: Option<extern "C" fn(*mut Filter) -> c_int>,
    shutdown: Option<extern "C" fn(*mut Filter)>,
    check: Option<Check>,
    apply: Option<extern "C" fn()>,
    stream: Option<Stream>,
    cleanup: Option<extern "C" fn(*mut Filter, *mut c_void)>,
}

unsafe extern "C" {
    fn git_filter_register(name: *const c_char, filter: *mut Filter, priority: c_int) -> c_int;
    fn git_filter_lookup(name: *const c_char) -> *mut Filter;
    fn git_filter_list_contains(filters: *mut raw::git_filter_list, name: *const c_char) -> c_int;
    fn git_filter_source_id(src: *const Source) -> *const raw::git_oid;
    fn git_filter_source_repo(src: *const Source) -> *mut raw::git_repository;
    fn git_filter_source_path(src: *const Source) -> *const c_char;
    fn git_filter_source_mode(src: *const Source) -> c_int;
    fn git_filter_list_load(
        filters: *mut *mut raw::git_filter_list,
        repo: *mut raw::git_repository,
        blob: *mut raw::git_blob,
        path: *const c_char,
        mode: c_int,
        flags: u32,
    ) -> c_int;
    fn git_filter_list_apply_to_buffer(
        out: *mut raw::git_buf,
        filters: *mut raw::git_filter_list,
        from: *const c_char,
        len: usize,
    ) -> c_int;
    fn git_filter_list_apply_to_blob(
        out: *mut raw::git_buf,
        filters: *mut raw::git_filter_list,
        blob: *mut raw::git_blob,
    ) -> c_int;
    fn git_filter_list_free(filters: *mut raw::git_filter_list);
}

const TO_WORKTREE: c_int = 0;
const IDENT: &CStr = c"ident";

/// Make the filters known.
pub fn register() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // This would forget the filter if it came later.
        raw::init();
        let filter = Box::leak(Box::new(Filter {
            version: 1,
            attributes: c"filter working-tree-encoding".as_ptr(),
            initialize: None,
            shutdown: None,
            check: Some(check),
            apply: None,
            stream: Some(stream),
            cleanup: Some(cleanup),
        }));
        // SAFETY: the filter is never freed, and has the layout of `git_filter`. 200 is
        // the priority that libgit2 names for filters like this.
        let code = unsafe { git_filter_register(c"fit-driver".as_ptr(), filter, 200) };
        assert_eq!(code, 0, "libgit2 takes the filter");
        // It cannot be replaced, but what it does can.
        // SAFETY: a filter of libgit2 that lives as long as it does, and is not in use yet.
        unsafe {
            let ident = git_filter_lookup(IDENT.as_ptr());
            assert!(!ident.is_null(), "libgit2 has the filter");
            (*ident).stream = Some(ident_stream);
        }
    });
}

/// A program to run for one file.
struct Job {
    command: String,
    required: bool,
    name: String,
    top: PathBuf,
}

fn fail(why: &str) -> c_int {
    let why = CString::new(why.replace('\0', "")).unwrap_or_default();
    // SAFETY: a valid C string, which libgit2 copies.
    unsafe { raw::git_error_set_str(raw::GIT_ERROR_FILTER as c_int, why.as_ptr()) };
    -1
}

/// The value of an attribute that is a text.
unsafe fn named(value: *const c_char) -> Option<String> {
    // SAFETY: libgit2 passes a value of its own, and says whether it is a text.
    unsafe {
        (raw::git_attr_value(value) == raw::GIT_ATTR_VALUE_STRING)
            .then(|| CStr::from_ptr(value).to_string_lossy().into_owned())
    }
}

extern "C" fn check(
    _: *mut Filter,
    payload: *mut *mut c_void,
    src: *const Source,
    values: *const *const c_char,
) -> c_int {
    // SAFETY: libgit2 gives one value for each attribute that `register` named.
    let (driver, encoding) = unsafe { (named(*values), named(*values.add(1))) };
    let path = unsafe { CStr::from_ptr(git_filter_source_path(src)) }.to_string_lossy();
    if let Some(encoding) = encoding
        && !["utf-8", "utf8"].contains(&encoding.to_lowercase().as_str())
    {
        // Going on would store it in another form than everybody else does.
        return fail(&format!(
            "{path} has working-tree-encoding={encoding}, which fit does not support"
        ));
    }
    let Some(driver) = driver else {
        return raw::GIT_PASSTHROUGH;
    };
    let repo = unsafe { git_filter_source_repo(src) };
    let to_worktree = unsafe { git_filter_source_mode(src) } == TO_WORKTREE;
    let setting = |key: &str| unsafe { setting(repo, &format!("filter.{driver}.{key}")) };
    let required = setting("required").is_some_and(|v| crate::rules::parse_bool(&v) == Some(true));
    let Some(command) = setting(if to_worktree { "smudge" } else { "clean" }) else {
        if required {
            return fail(&format!(
                "{path} needs the filter '{driver}', which is not set up here"
            ));
        }
        return raw::GIT_PASSTHROUGH;
    };
    let top = unsafe {
        let dir = raw::git_repository_workdir(repo);
        if dir.is_null() {
            PathBuf::from(".")
        } else {
            PathBuf::from(CStr::from_ptr(dir).to_string_lossy().into_owned())
        }
    };
    let quoted = format!("'{}'", path.replace('\'', "'\\''"));
    let job = Job {
        command: command.replace("%f", &quoted),
        required,
        name: format!("the filter '{driver}' failed for {path}"),
        top,
    };
    unsafe { *payload = Box::into_raw(Box::new(job)).cast() };
    0
}

unsafe fn setting(repo: *mut raw::git_repository, key: &str) -> Option<String> {
    let key = CString::new(key).ok()?;
    let mut config = std::ptr::null_mut();
    let mut value = raw::git_buf {
        ptr: std::ptr::null_mut(),
        reserved: 0,
        size: 0,
    };
    // SAFETY: both are freed below, and only read if the calls say they were set.
    unsafe {
        if raw::git_repository_config(&mut config, repo) != 0 {
            return None;
        }
        let found = raw::git_config_get_string_buf(&mut value, config, key.as_ptr()) == 0;
        let text = found.then(|| CStr::from_ptr(value.ptr).to_string_lossy().into_owned());
        raw::git_buf_dispose(&mut value);
        raw::git_config_free(config);
        raw::git_error_clear();
        text.filter(|t| !t.is_empty())
    }
}

enum Change {
    Program(*const Job),
    /// Put this id into the file.
    Expand(String),
    /// Take out the ids there are.
    Collapse,
    Nothing,
}

/// Collects a file, and passes on what becomes of it.
#[repr(C)]
struct Pipe {
    base: raw::git_writestream,
    input: Vec<u8>,
    change: Change,
    next: *mut raw::git_writestream,
}

impl Pipe {
    fn open(change: Change, next: *mut raw::git_writestream) -> *mut raw::git_writestream {
        let pipe = Box::new(Self {
            base: raw::git_writestream {
                write: Some(write),
                close: Some(close),
                free: Some(free),
            },
            input: Vec::new(),
            change,
            next,
        });
        Box::into_raw(pipe).cast()
    }
}

extern "C" fn stream(
    out: *mut *mut raw::git_writestream,
    _: *mut Filter,
    payload: *mut *mut c_void,
    _: *const Source,
    next: *mut raw::git_writestream,
) -> c_int {
    // SAFETY: `check` has set it, and `cleanup` comes after the stream is freed.
    unsafe { *out = Pipe::open(Change::Program((*payload).cast()), next) };
    0
}

extern "C" fn ident_stream(
    out: *mut *mut raw::git_writestream,
    _: *mut Filter,
    _: *mut *mut c_void,
    src: *const Source,
    next: *mut raw::git_writestream,
) -> c_int {
    // SAFETY: libgit2 vouches for the source, and an id has at most 64 digits.
    unsafe {
        let id = git_filter_source_id(src);
        let change = if git_filter_source_mode(src) != TO_WORKTREE {
            Change::Collapse
        } else if id.is_null() {
            Change::Nothing
        } else {
            let mut text = [0; 65];
            raw::git_oid_tostr(text.as_mut_ptr(), text.len(), id);
            Change::Expand(CStr::from_ptr(text.as_ptr()).to_string_lossy().into_owned())
        };
        *out = Pipe::open(change, next);
    }
    0
}

/// Every `$Id$` in the content with this id in it, or without one. This does just what git
/// does: one that spans lines is none, and one from another system is left alone on the way out.
fn ident(content: &[u8], id: Option<&str>) -> Vec<u8> {
    let find = |text: &[u8], byte| text.iter().position(|b| *b == byte);
    let mut out = Vec::with_capacity(content.len() + 64);
    let mut rest = content;
    while let Some(at) = find(rest, b'$') {
        out.extend(&rest[..=at]);
        rest = &rest[at + 1..];
        let length = if id.is_some() && rest.starts_with(b"Id$") {
            3
        } else if let Some(inside) = rest.strip_prefix(b"Id:") {
            let Some(end) = find(inside, b'$') else {
                break;
            };
            let inside = &inside[..end];
            // Such as `$Id: file.c 1.2 name $`, but not `$Id: 1234 $`.
            let space = inside.get(1..).and_then(|text| find(text, b' '));
            let foreign = id.is_some() && space.is_some_and(|space| space + 2 < end);
            if foreign || inside.contains(&b'\n') {
                continue;
            }
            end + 4
        } else {
            continue;
        };
        match id {
            Some(id) => out.extend(format!("Id: {id} $").bytes()),
            None => out.extend(b"Id$"),
        }
        rest = &rest[length..];
    }
    out.extend(rest);
    out
}

extern "C" fn write(pipe: *mut raw::git_writestream, data: *const c_char, len: usize) -> c_int {
    // SAFETY: `stream` made it, and libgit2 vouches for the data.
    unsafe {
        let pipe = &mut *pipe.cast::<Pipe>();
        if len > 0 {
            let data = std::slice::from_raw_parts(data.cast::<u8>(), len);
            pipe.input.extend_from_slice(data);
        }
    }
    0
}

extern "C" fn close(pipe: *mut raw::git_writestream) -> c_int {
    // SAFETY: as above.
    let pipe = unsafe { &mut *pipe.cast::<Pipe>() };
    let made = match &pipe.change {
        Change::Expand(id) => ident(&pipe.input, Some(id)),
        Change::Collapse => ident(&pipe.input, None),
        Change::Nothing => std::mem::take(&mut pipe.input),
        Change::Program(job) => {
            // SAFETY: the job is a value of its own, which lives longer.
            let job = unsafe { &**job };
            match run(job, &pipe.input) {
                Ok(made) => made,
                Err(why) if job.required => return fail(&format!("{}: {why}", job.name)),
                // Then the file stays as it is, as with git.
                Err(why) => {
                    eprintln!("warning: {}: {why}", job.name);
                    std::mem::take(&mut pipe.input)
                }
            }
        }
    };
    // SAFETY: `next` is a stream that is open until we close it.
    unsafe {
        let next = &mut *pipe.next;
        if let Some(write) = next.write {
            let code = write(next, made.as_ptr().cast(), made.len());
            if code < 0 {
                return code;
            }
        }
        next.close.map_or(0, |close| close(next))
    }
}

extern "C" fn free(pipe: *mut raw::git_writestream) {
    // SAFETY: it came out of a box in `stream`.
    drop(unsafe { Box::from_raw(pipe.cast::<Pipe>()) });
}

extern "C" fn cleanup(_: *mut Filter, payload: *mut c_void) {
    if !payload.is_null() {
        // SAFETY: it came out of a box in `check`.
        drop(unsafe { Box::from_raw(payload.cast::<Job>()) });
    }
}

fn run(job: &Job, input: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let mut child = crate::sys::sh()
        .map_err(|e| e.to_string())?
        .args(["-c", &job.command])
        .current_dir(&job.top)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    // From another thread: it may print before it has read everything.
    let out = std::thread::scope(|scope| {
        scope.spawn(move || {
            let _ = stdin.write_all(input);
        });
        child.wait_with_output()
    })
    .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(format!("`{}` ended with {}", job.command, out.status))
    }
}

/// What a file with these stored contents, which have this id, looks like in the working tree.
/// `None` if it looks the same.
pub fn smudge(
    repo: &Repository,
    path: &Path,
    id: Oid,
    stored: &[u8],
) -> std::result::Result<Option<Vec<u8>>, store::Error> {
    let path = CString::new(crate::sys::git_path(path))?;
    let mut list = std::ptr::null_mut();
    let mut blob = std::ptr::null_mut();
    let mut out = raw::git_buf {
        ptr: std::ptr::null_mut(),
        reserved: 0,
        size: 0,
    };
    let repo = crate::git::raw_repo(repo);
    // SAFETY: the list, the blob and the buffer are freed below, whatever happens.
    unsafe {
        let code = git_filter_list_load(
            &mut list,
            repo,
            std::ptr::null_mut(),
            path.as_ptr(),
            TO_WORKTREE,
            0,
        );
        if code < 0 {
            return Err(store::Error::last_error(code));
        }
        if list.is_null() {
            return Ok(None);
        }
        let code = if git_filter_list_contains(list, IDENT.as_ptr()) != 0 {
            // Only so do the filters learn the id.
            match raw::git_blob_lookup(&mut blob, repo, id.raw()) {
                0 => git_filter_list_apply_to_blob(&mut out, list, blob),
                code => code,
            }
        } else {
            git_filter_list_apply_to_buffer(&mut out, list, stored.as_ptr().cast(), stored.len())
        };
        let made = if code < 0 {
            Err(store::Error::last_error(code))
        } else if out.size == 0 {
            Ok(Some(Vec::new()))
        } else {
            let bytes = std::slice::from_raw_parts(out.ptr.cast::<u8>(), out.size);
            Ok(Some(bytes.to_vec()))
        };
        raw::git_buf_dispose(&mut out);
        git_filter_list_free(list);
        raw::git_blob_free(blob);
        made
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_go_in_and_out_as_with_git() {
        for (stored, on_disk) in [
            ("", ""),
            ("$Id$", "$Id: 12 $"),
            ("a $Id$ b $Id$\n$Id$", "a $Id: 12 $ b $Id: 12 $\n$Id: 12 $"),
            // Not ids, whatever they look like.
            ("$Idea costs 5$ $id$ $Id", "$Idea costs 5$ $id$ $Id"),
            ("$Id: one\ntwo$ $Id$", "$Id: one\ntwo$ $Id: 12 $"),
            ("$$Id$$ $Id: ", "$$Id: 12 $$ $Id: "),
        ] {
            assert_eq!(ident(stored.as_bytes(), Some("12")), on_disk.as_bytes());
            assert_eq!(ident(on_disk.as_bytes(), None), stored.as_bytes());
        }
        // Someone stored it with an id.
        assert_eq!(ident(b"$Id: 7 $ $Id:$", Some("12")), b"$Id: 12 $ $Id: 12 $");
        let foreign = b"$Id: a.c 1.2 me $";
        assert_eq!(ident(foreign, Some("12")), foreign);
        assert_eq!(ident(foreign, None), b"$Id$");
    }
}
