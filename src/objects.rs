//! Reading objects from a repository in git's format: packs, and files of their own.
//!
//! Each object is hashed as it is read, so damaged data is never taken for good.

use crate::store::{ObjectFormat, ObjectType, Oid};
use crate::sys::{Mapped, OsStrExt};
use sha1::{Digest, Sha1};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

/// What an object is, and its content.
pub type Object = (ObjectType, Arc<Vec<u8>>);

/// Why an object could not be read. It may still be there in a way we do not know.
#[derive(Debug, PartialEq)]
pub enum Problem {
    Missing,
    Damaged(&'static str),
}

type Read<T> = std::result::Result<T, Problem>;

use Problem::{Damaged, Missing};

/// How many directories can lead from one to the next, as in git.
const MOST_ALTERNATES: usize = 5;
/// Git makes chains of up to 4095. A longer one is likely to be a circle.
const LONGEST_CHAIN: usize = 10_000;
/// How much to keep of what other objects are made from.
const CACHE_SIZE: usize = 32 << 20;
/// Up to this size, commits, directories and tags are remembered, as libgit2 does.
const SMALL: usize = 4096;

pub struct Objects {
    dirs: Vec<PathBuf>,
    format: ObjectFormat,
    /// The one used last comes first, as the next object is often there too.
    packs: Mutex<Vec<Listed>>,
    /// By the address of the pack, none of which is ever let go, and the place in it.
    bases: Mutex<Kept<(usize, usize)>>,
    /// What was read and checked before. An id never gets another content.
    small: Mutex<Kept<Oid>>,
}

/// A pack that is there. Most are never needed, so they are opened late.
struct Listed {
    /// Of the index.
    path: PathBuf,
    state: State,
}

enum State {
    New,
    Open(Arc<Pack>),
    Unusable,
}

/// Objects to use again, up to a size at which it forgets them all.
struct Kept<K> {
    known: HashMap<K, Object>,
    size: usize,
}

impl<K> Default for Kept<K> {
    fn default() -> Self {
        Self {
            known: HashMap::new(),
            size: 0,
        }
    }
}

impl<K: Eq + Hash> Kept<K> {
    fn add(&mut self, key: K, object: Object) {
        let size = object.1.len();
        if self.size + size > CACHE_SIZE {
            *self = Self::default();
        }
        if self.known.insert(key, object).is_none() {
            self.size += size;
        }
    }
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(|e| e.into_inner())
}

impl Objects {
    /// The objects in a directory such as `.git/objects`, and in those it refers to.
    pub fn at(dir: &Path, format: ObjectFormat) -> Self {
        let mut dirs = Vec::new();
        add_dirs(dir, 0, &mut dirs);
        let new = Self {
            dirs,
            format,
            packs: Mutex::default(),
            bases: Mutex::default(),
            small: Mutex::default(),
        };
        new.find_packs();
        new
    }

    pub fn read(&self, id: Oid) -> Read<Object> {
        if let Some((kind, content)) = lock(&self.small).known.get(&id) {
            return Ok((*kind, content.clone()));
        }
        let found = match self.look(id) {
            // Someone may have packed the objects since we looked.
            Err(Missing) if self.find_packs() => self.look(id)?,
            other => other?,
        };
        match self.is(id, found.0, &found.1) {
            true => {
                if found.0 != ObjectType::Blob && found.1.len() <= SMALL {
                    lock(&self.small).add(id, found.clone());
                }
                Ok(found)
            }
            _ => Err(Damaged("the content does not match the id")),
        }
    }

    /// Whether the object is there. Its content is not looked at.
    pub fn has(&self, id: Oid) -> bool {
        let hex = id.to_string();
        let loose = |dir: &PathBuf| dir.join(&hex[..2]).join(&hex[2..]).is_file();
        matches!(self.in_packs(id), Ok(Some(_))) || self.dirs.iter().any(loose)
    }

    /// Whether the content is not damaged. libgit2 also looks for contents that were made to
    /// have the id of another, which takes several times as long. It does so when objects come
    /// in, and what is here already only has to be what came in.
    fn is(&self, id: Oid, kind: ObjectType, content: &[u8]) -> bool {
        if self.format != ObjectFormat::Sha1 {
            return Oid::hash_object_ext(kind, content, self.format).is_ok_and(|real| real == id);
        }
        let mut hash = Sha1::new();
        hash.update(format!("{} {}\0", kind.str(), content.len()));
        hash.update(content);
        hash.finalize()[..] == *id.as_bytes()
    }

    fn look(&self, id: Oid) -> Read<Object> {
        if let Some((pack, at)) = self.in_packs(id)? {
            return self.unpack(&pack, at);
        }
        let hex = id.to_string();
        for dir in &self.dirs {
            match fs::read(dir.join(&hex[..2]).join(&hex[2..])) {
                Ok(content) => return loose(&content),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(Damaged("the file cannot be read")),
            }
        }
        Err(Missing)
    }

    /// The pack that has the object, and where.
    fn in_packs(&self, id: Oid) -> Read<Option<(Arc<Pack>, usize)>> {
        let mut packs = lock(&self.packs);
        for i in 0..packs.len() {
            let listed = &mut packs[i];
            if matches!(listed.state, State::New) {
                listed.state = match Pack::open(&listed.path, self.format) {
                    Some(pack) => State::Open(Arc::new(pack)),
                    None => State::Unusable,
                };
            }
            let State::Open(pack) = &listed.state else {
                continue;
            };
            // Another pack may have what is in an index without its pack.
            if let Some(at) = pack.find(id.as_bytes())?
                && pack.data().is_some()
            {
                let found = (pack.clone(), at);
                packs[..=i].rotate_right(1);
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// List packs that are new, the newest first. Says whether there were any.
    fn find_packs(&self) -> bool {
        let mut packs = lock(&self.packs);
        let mut new = Vec::new();
        for dir in &self.dirs {
            let Ok(entries) = fs::read_dir(dir.join("pack")) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "idx")
                    && !packs.iter().any(|p| p.path.as_os_str() == path.as_os_str())
                {
                    let changed = entry.metadata().and_then(|m| m.modified()).ok();
                    new.push((changed, path));
                }
            }
        }
        new.sort_by(|a, b| b.cmp(a));
        let any = !new.is_empty();
        let new = new.into_iter().map(|(_, path)| Listed {
            path,
            state: State::New,
        });
        packs.splice(..0, new);
        any
    }

    fn unpack(&self, pack: &Pack, at: usize) -> Read<Object> {
        // From the object we want down to one that is stored whole.
        let name = std::ptr::from_ref(pack).addr();
        let mut deltas = Vec::new();
        let mut next = at;
        let (kind, mut content) = loop {
            let key = (name, next);
            if let Some((kind, content)) = lock(&self.bases).known.get(&key) {
                break (*kind, content.clone());
            }
            let entry = pack.entry(next)?;
            match entry.what {
                What::Whole(kind) => {
                    let content = Arc::new(inflate(pack.after(entry.data)?, entry.size)?);
                    if !deltas.is_empty() {
                        self.keep(key, (kind, content.clone()));
                    }
                    break (kind, content);
                }
                What::Delta(base) => {
                    deltas.push((next, entry.data, entry.size));
                    if deltas.len() > LONGEST_CHAIN {
                        return Err(Damaged("a chain of deltas does not end"));
                    }
                    next = base;
                }
            }
        };
        while let Some((place, data, size)) = deltas.pop() {
            let delta = inflate(pack.after(data)?, size)?;
            content = Arc::new(apply(&content, &delta)?);
            if !deltas.is_empty() {
                self.keep((name, place), (kind, content.clone()));
            }
        }
        Ok((kind, content))
    }

    /// Remember an object that others are made from.
    fn keep(&self, key: (usize, usize), object: Object) {
        if object.1.len() <= CACHE_SIZE / 8 {
            lock(&self.bases).add(key, object);
        }
    }
}

/// How many packs a directory such as `.git/objects` has.
pub fn packs_in(dir: &Path) -> usize {
    let entries = fs::read_dir(dir.join("pack")).into_iter().flatten();
    entries
        .flatten()
        .filter(|e| e.file_name().as_bytes().ends_with(b".idx"))
        .count()
}

/// The directory, and those that it names as further places to look.
fn add_dirs(dir: &Path, depth: usize, all: &mut Vec<PathBuf>) {
    if depth > MOST_ALTERNATES || all.iter().any(|d| d == dir) {
        return;
    }
    all.push(dir.to_path_buf());
    let others = fs::read(dir.join("info/alternates")).unwrap_or_default();
    for line in others.split(|b| matches!(b, b'\n' | b'\r')) {
        if !line.is_empty() && line[0] != b'#' {
            add_dirs(&dir.join(std::ffi::OsStr::from_bytes(line)), depth + 1, all);
        }
    }
}

struct Pack {
    /// Of the index.
    path: PathBuf,
    index: Mapped,
    /// The pack itself, once it is needed. `None` if it is not the one of the index.
    data: OnceLock<Option<Mapped>>,
    count: usize,
    /// How long an id is.
    width: usize,
    old: bool,
}

struct Entry {
    what: What,
    size: usize,
    /// Where the compressed part starts.
    data: usize,
}

enum What {
    Whole(ObjectType),
    /// Made from the object at this place.
    Delta(usize),
}

fn number(bytes: &[u8], at: usize) -> Option<usize> {
    let four = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(four.try_into().ok()?) as usize)
}

impl Pack {
    /// `None` if the index is not as it should be.
    fn open(path: &Path, format: ObjectFormat) -> Option<Self> {
        let width = match format {
            ObjectFormat::Sha256 => 32,
            _ => 20,
        };
        let index = Mapped::open(path)?;
        let old = !index.starts_with(b"\xfftOc");
        if !old && number(&index, 4)? != 2 {
            return None;
        }
        let table = if old { 0 } else { 8 };
        let mut count = 0;
        for i in 0..256 {
            let next = number(&index, table + 4 * i)?;
            if next < count {
                return None;
            }
            count = next;
        }
        let each = if old { width + 4 } else { width + 8 };
        let least = table + 1024 + count * each + 2 * width;
        let most = if old {
            least
        } else {
            least + 8 * count.saturating_sub(1)
        };
        if index.len() < least || index.len() > most {
            return None;
        }
        Some(Self {
            path: path.to_path_buf(),
            index,
            data: OnceLock::new(),
            count,
            width,
            old,
        })
    }

    fn data(&self) -> Option<&[u8]> {
        let data = self.data.get_or_init(|| {
            let (index, width) = (&self.index, self.width);
            let data = Mapped::open(&self.path.with_extension("pack"))?;
            // It has to be the one that the index is about.
            let same = data.len() >= 12 + width
                && data.starts_with(b"PACK")
                && matches!(number(&data, 4)?, 2 | 3)
                && number(&data, 8)? == self.count
                && data[data.len() - width..]
                    == index[index.len() - 2 * width..index.len() - width];
            same.then_some(data)
        });
        data.as_deref()
    }

    /// Where an object is in the pack.
    fn find(&self, id: &[u8]) -> Read<Option<usize>> {
        let bad = Damaged("the index of a pack is damaged");
        if id.len() != self.width {
            return Ok(None);
        }
        let table = if self.old { 0 } else { 8 };
        let ids = table + 1024;
        let (step, skip) = if self.old {
            (self.width + 4, 4)
        } else {
            (self.width, 0)
        };
        let upto = |byte: usize| number(&self.index, table + 4 * byte).unwrap_or(0);
        let first = usize::from(id[0]);
        let (mut low, mut high) = (if first == 0 { 0 } else { upto(first - 1) }, upto(first));
        while low < high {
            let middle = low + (high - low) / 2;
            let at = ids + middle * step + skip;
            match self.index[at..at + self.width].cmp(id) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => {
                    return self.place(middle, ids).map(Some).ok_or(bad);
                }
            }
        }
        Ok(None)
    }

    /// Where the object with this number in the index starts.
    fn place(&self, n: usize, ids: usize) -> Option<usize> {
        if self.old {
            return number(&self.index, ids + n * (self.width + 4));
        }
        let places = ids + self.count * (self.width + 4);
        let place = number(&self.index, places + 4 * n)?;
        if place & 0x8000_0000 == 0 {
            return Some(place);
        }
        // Too far for 31 bits, so in a table of its own.
        let at = places + 4 * self.count + 8 * (place & 0x7fff_ffff);
        if at + 8 > self.index.len() - 2 * self.width {
            return None;
        }
        Some(number(&self.index, at)? << 32 | number(&self.index, at + 4)?)
    }

    /// All from this place to the end of the objects.
    fn after(&self, at: usize) -> Read<&[u8]> {
        let data = self.data().ok_or(Damaged("a pack is missing"))?;
        data.get(at..data.len() - self.width)
            .ok_or(Damaged("a pack is too short"))
    }

    fn entry(&self, at: usize) -> Read<Entry> {
        let short = Damaged("a pack is too short");
        let bytes = self.after(at)?;
        let mut used = 0;
        let mut next = || {
            let byte = bytes.get(used).copied();
            used += 1;
            byte.map(usize::from)
        };
        let Some(first) = next() else {
            return Err(short);
        };
        let (mut size, mut shift, mut more) = (first & 15, 4, first & 128 != 0);
        while more {
            let Some(byte) = next() else {
                return Err(short);
            };
            if shift > usize::BITS - 7 {
                return Err(Damaged("an object is too large"));
            }
            size |= (byte & 127) << shift;
            shift += 7;
            more = byte & 128 != 0;
        }
        let what = match first >> 4 & 7 {
            1 => What::Whole(ObjectType::Commit),
            2 => What::Whole(ObjectType::Tree),
            3 => What::Whole(ObjectType::Blob),
            4 => What::Whole(ObjectType::Tag),
            6 => {
                // How far back the other object is.
                let Some(mut byte) = next() else {
                    return Err(short);
                };
                let mut back = byte & 127;
                while byte & 128 != 0 {
                    if back >= usize::MAX >> 8 {
                        return Err(Damaged("a delta has no base"));
                    }
                    byte = next().ok_or(Damaged("a pack is too short"))?;
                    back = (back + 1) << 7 | byte & 127;
                }
                if back == 0 || back >= at {
                    return Err(Damaged("a delta has no base"));
                }
                What::Delta(at - back)
            }
            7 => {
                let base = bytes.get(used..used + self.width).ok_or(short)?;
                used += self.width;
                What::Delta(self.find(base)?.ok_or(Damaged("a delta has no base"))?)
            }
            _ => return Err(Damaged("a pack has an object of an unknown kind")),
        };
        Ok(Entry {
            what,
            size,
            data: at + used,
        })
    }
}

/// What zlib needs to decompress. It does not move, being in a box.
struct Stream(Box<libz_sys::z_stream>);

impl Stream {
    fn new() -> Option<Self> {
        extern "C" fn alloc(
            _: *mut libc::c_void,
            items: libz_sys::uInt,
            size: libz_sys::uInt,
        ) -> *mut libc::c_void {
            // SAFETY: always sound; zlib checks for null.
            unsafe { libc::calloc(items as usize, size as usize) }
        }
        extern "C" fn free(_: *mut libc::c_void, memory: *mut libc::c_void) {
            // SAFETY: zlib passes what `alloc` gave it.
            unsafe { libc::free(memory) }
        }
        let mut stream = Box::new(libz_sys::z_stream {
            next_in: std::ptr::null_mut(),
            avail_in: 0,
            total_in: 0,
            next_out: std::ptr::null_mut(),
            avail_out: 0,
            total_out: 0,
            msg: std::ptr::null_mut(),
            state: std::ptr::null_mut(),
            zalloc: alloc,
            zfree: free,
            opaque: std::ptr::null_mut(),
            data_type: 0,
            adler: 0,
            reserved: 0,
        });
        // SAFETY: the stream is set up as zlib asks, and does not move, being in a box.
        let code = unsafe {
            libz_sys::inflateInit_(
                &mut *stream,
                libz_sys::zlibVersion(),
                size_of::<libz_sys::z_stream>() as libc::c_int,
            )
        };
        if code != libz_sys::Z_OK {
            return None;
        }
        Some(Self(stream))
    }

    /// One that was used before, if there is any: to make one takes as long as to decompress
    /// a small object.
    fn take() -> Option<Self> {
        let idle = IDLE.try_with(|idle| idle.borrow_mut().pop()).ok().flatten();
        let again = idle.and_then(|mut stream| {
            // SAFETY: `new` set the stream up. This forgets all about what it was used for.
            let code = unsafe { libz_sys::inflateReset(&mut *stream.0) };
            (code == libz_sys::Z_OK).then_some(stream)
        });
        again.or_else(Self::new)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: `new` set the stream up.
        unsafe { libz_sys::inflateEnd(&mut *self.0) };
    }
}

thread_local! {
    /// Those that this thread does not use right now.
    static IDLE: RefCell<Vec<Stream>> = const { RefCell::new(Vec::new()) };
}

/// Decompresses one stream of zlib.
struct Inflate<'a> {
    /// Only gone while this is dropped.
    stream: Option<Stream>,
    input: &'a [u8],
    ended: bool,
}

impl<'a> Inflate<'a> {
    fn new(input: &'a [u8]) -> Read<Self> {
        Ok(Self {
            stream: Some(Stream::take().ok_or(Damaged("zlib does not start"))?),
            input,
            ended: false,
        })
    }

    /// Fill `out` as far as the stream goes. Returns how much there was.
    fn read(&mut self, out: &mut [u8]) -> Read<usize> {
        let most = 1 << 30;
        let mut done = 0;
        let Some(Stream(stream)) = &mut self.stream else {
            return Ok(0);
        };
        while done < out.len() && !self.ended {
            let (from, to) = (self.input.len().min(most), (out.len() - done).min(most));
            stream.next_in = self.input.as_ptr().cast_mut();
            stream.avail_in = from as libz_sys::uInt;
            stream.next_out = out[done..].as_mut_ptr();
            stream.avail_out = to as libz_sys::uInt;
            // SAFETY: both buffers have the sizes given, and zlib only reads the input.
            let code = unsafe { libz_sys::inflate(&mut **stream, libz_sys::Z_NO_FLUSH) };
            let used = from - stream.avail_in as usize;
            let made = to - stream.avail_out as usize;
            self.input = &self.input[used..];
            done += made;
            match code {
                libz_sys::Z_STREAM_END => self.ended = true,
                libz_sys::Z_OK if used + made > 0 => {}
                _ => return Err(Damaged("an object cannot be decompressed")),
            }
        }
        Ok(done)
    }

    /// The next `size` bytes, which have to be the last.
    fn rest(&mut self, size: usize) -> Read<Vec<u8>> {
        // Do not trust a size that would need far more memory than the data can fill:
        // zlib makes at most 1032 bytes from one.
        if size / 1100 > self.input.len() + 64 {
            return Err(Damaged("an object is shorter than it says"));
        }
        let mut out = vec![0; size];
        if self.read(&mut out)? != size {
            return Err(Damaged("an object is shorter than it says"));
        }
        if self.read(&mut [0])? != 0 {
            return Err(Damaged("an object is longer than it says"));
        }
        Ok(out)
    }
}

impl Drop for Inflate<'_> {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            // If the thread is about to end, it goes as well.
            let _ = IDLE.try_with(|idle| idle.borrow_mut().push(stream));
        }
    }
}

fn inflate(input: &[u8], size: usize) -> Read<Vec<u8>> {
    Inflate::new(input)?.rest(size)
}

/// An object in a file of its own: compressed, with its kind and size in front.
fn loose(content: &[u8]) -> Read<Object> {
    let bad = || Damaged("the start of an object makes no sense");
    let mut stream = Inflate::new(content)?;
    let mut head = [0; 64];
    let got = stream.read(&mut head)?;
    let end = head[..got].iter().position(|b| *b == 0).ok_or_else(bad)?;
    let text = std::str::from_utf8(&head[..end]).map_err(|_| bad())?;
    let (kind, size) = text.split_once(' ').ok_or_else(bad)?;
    let kind = match kind {
        "commit" => ObjectType::Commit,
        "tree" => ObjectType::Tree,
        "blob" => ObjectType::Blob,
        "tag" => ObjectType::Tag,
        _ => return Err(bad()),
    };
    if !size.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let size: usize = size.parse().map_err(|_| bad())?;
    let first = &head[end + 1..got];
    let left = size
        .checked_sub(first.len())
        .ok_or(Damaged("an object is longer than it says"))?;
    let rest = stream.rest(left)?;
    Ok((kind, Arc::new([first, &rest].concat())))
}

/// Make an object from another one and the difference.
fn apply(base: &[u8], delta: &[u8]) -> Read<Vec<u8>> {
    make(base, delta).ok_or(Damaged("a delta makes no sense"))
}

fn make(base: &[u8], mut delta: &[u8]) -> Option<Vec<u8>> {
    fn byte(delta: &mut &[u8]) -> Option<usize> {
        let (first, rest) = delta.split_first()?;
        *delta = rest;
        Some(usize::from(*first))
    }
    fn size(delta: &mut &[u8]) -> Option<usize> {
        let (mut size, mut shift) = (0, 0);
        loop {
            let next = byte(delta)?;
            if shift > usize::BITS - 7 {
                return None;
            }
            size |= (next & 127) << shift;
            shift += 7;
            if next & 128 == 0 {
                return Some(size);
            }
        }
    }
    if size(&mut delta)? != base.len() {
        return None;
    }
    let size = size(&mut delta)?;
    let mut out = Vec::new();
    out.try_reserve_exact(size).ok()?;
    while !delta.is_empty() {
        let command = byte(&mut delta)?;
        let part = if command & 128 != 0 {
            // Copy from the base. Only bytes that are not 0 are given.
            let (mut from, mut len) = (0, 0);
            for i in 0..4 {
                if command & 1 << i != 0 {
                    from |= byte(&mut delta)? << (8 * i);
                }
            }
            for i in 0..3 {
                if command & 16 << i != 0 {
                    len |= byte(&mut delta)? << (8 * i);
                }
            }
            if len == 0 {
                len = 0x10000;
            }
            base.get(from..from.checked_add(len)?)?
        } else if command != 0 {
            let part;
            (part, delta) = delta.split_at_checked(command)?;
            part
        } else {
            return None;
        };
        if out.len() + part.len() > size {
            return None;
        }
        out.extend_from_slice(part);
    }
    (out.len() == size).then_some(out)
}

/// One name in a directory.
pub struct Item<'a> {
    pub mode: u32,
    pub name: &'a [u8],
    pub id: Oid,
}

impl Item<'_> {
    pub fn is_dir(&self) -> bool {
        is_dir(self.mode)
    }
}

/// Old tools also wrote permissions, as in `40755`.
pub fn is_dir(mode: u32) -> bool {
    mode & 0o170000 == 0o040000
}

/// What a tree has, in its order. `width` is the length of an id.
pub fn items(tree: &[u8], width: usize) -> Read<Vec<Item<'_>>> {
    let mut all = Vec::new();
    let mut rest = tree;
    while !rest.is_empty() {
        let (item, after) = item(rest, width).ok_or(Damaged("a tree makes no sense"))?;
        all.push(item);
        rest = after;
    }
    Ok(all)
}

/// The entry of this name, without looking at those after it.
pub fn item_of<'a>(tree: &'a [u8], name: &[u8], width: usize) -> Read<Option<Item<'a>>> {
    let mut rest = tree;
    while !rest.is_empty() {
        let (item, after) = item(rest, width).ok_or(Damaged("a tree makes no sense"))?;
        if item.name == name {
            return Ok(Some(item));
        }
        rest = after;
    }
    Ok(None)
}

fn item(tree: &[u8], width: usize) -> Option<(Item<'_>, &[u8])> {
    let space = tree.iter().take(8).position(|b| *b == b' ')?;
    let digits = std::str::from_utf8(&tree[..space]).ok()?;
    if !digits.bytes().all(|b| matches!(b, b'0'..=b'7')) {
        return None;
    }
    let mode = u32::from_str_radix(digits, 8).ok()?;
    let rest = &tree[space + 1..];
    let end = rest.iter().position(|b| *b == 0)?;
    let id = Oid::from_bytes(rest.get(end + 1..end + 1 + width)?).ok()?;
    let name = &rest[..end];
    let fits = mode <= 0xffff && !name.is_empty();
    fits.then_some((Item { mode, name, id }, &rest[end + 1 + width..]))
}

/// The id that a commit or tag names in its first line, such as after `tree`.
pub fn first_id(content: &[u8], name: &str) -> Option<Oid> {
    named_id(content.split(|b| *b == b'\n').next()?, name)
}

/// The ids that a commit names in the lines after its first, such as after `parent`.
pub fn ids<'a>(commit: &'a [u8], name: &'a str) -> impl Iterator<Item = Oid> + 'a {
    let lines = commit.split(|b| *b == b'\n').skip(1);
    lines.map_while(move |line| named_id(line, name))
}

fn named_id(line: &[u8], name: &str) -> Option<Oid> {
    let hex = line.strip_prefix(name.as_bytes())?.strip_prefix(b" ")?;
    let format = match hex.len() {
        40 => ObjectFormat::Sha1,
        64 => ObjectFormat::Sha256,
        _ => return None,
    };
    Oid::from_str_ext(std::str::from_utf8(hex).ok()?, format).ok()
}

/// The message in a commit, without empty lines before it.
pub fn message(commit: &[u8]) -> &[u8] {
    let mut message = tag_message(commit);
    while let [b'\n', rest @ ..] = message {
        message = rest;
    }
    message
}

/// The message in a tag, which is all after the first empty line.
pub fn tag_message(tag: &[u8]) -> &[u8] {
    let start = tag.windows(2).position(|two| two == b"\n\n");
    let message = start.map_or(&[][..], |at| &tag[at + 2..]);
    // As libgit2 has it, a zero ends the text.
    message.split(|b| *b == 0).next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Repository, RepositoryOpenFlags};
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "gc.auto=0",
            ])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    /// Read every object in both ways. Returns how many there were and how long we and
    /// libgit2 took.
    fn compare(dir: &Path) -> (usize, Duration, Duration) {
        let none: [&str; 0] = [];
        let r = Repository::open_ext(dir, RepositoryOpenFlags::empty(), none).unwrap();
        let odb = r.odb().unwrap();
        let mut ids = Vec::new();
        odb.foreach(|id| {
            ids.push(*id);
            true
        })
        .unwrap();
        let ours = Objects::at(&r.commondir().join("objects"), r.object_format());
        let (mut one, mut two) = (Duration::ZERO, Duration::ZERO);
        for id in &ids {
            let start = Instant::now();
            let (kind, content) = ours.read(*id).unwrap_or_else(|e| panic!("{id}: {e:?}"));
            one += start.elapsed();
            let start = Instant::now();
            let theirs = odb.read(*id).unwrap();
            two += start.elapsed();
            assert_eq!(kind, theirs.kind(), "{id}");
            assert!(*content == theirs.data(), "{id} differs");
            match kind {
                ObjectType::Tree => {
                    let ours = items(&content, id.as_bytes().len()).unwrap();
                    let theirs = r.find_tree(*id).unwrap();
                    assert_eq!(ours.len(), theirs.len(), "{id}");
                    for (a, b) in ours.iter().zip(theirs.iter()) {
                        assert_eq!(a.mode, b.filemode_raw() as u32, "{id}");
                        assert_eq!((a.name, a.id), (b.name_bytes(), b.id()), "{id}");
                        assert_eq!(a.is_dir(), b.kind() == Some(ObjectType::Tree), "{id}");
                    }
                }
                ObjectType::Commit => {
                    let theirs = r.find_commit(*id).unwrap();
                    assert_eq!(message(&content), theirs.message_bytes(), "{id}");
                    assert_eq!(first_id(&content, "tree"), Some(theirs.tree_id()));
                }
                ObjectType::Tag => {
                    let theirs = r.find_tag(*id).unwrap();
                    assert_eq!(first_id(&content, "object"), Some(theirs.target_id()));
                    let theirs = theirs.message_bytes().unwrap_or_default();
                    assert_eq!(tag_message(&content), theirs, "{id}");
                }
                _ => {}
            }
        }
        (ids.len(), one, two)
    }

    /// A repository with files that change a little from commit to commit.
    fn sample(format: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path();
        git(at, &["init", "-q", "--object-format", format]);
        fs::create_dir(at.join("sub")).unwrap();
        fs::write(at.join("empty"), "").unwrap();
        let mut lines: Vec<String> = (0..3000).map(|i| format!("line {}", i * i)).collect();
        for i in 0..12 {
            lines[i * 100] = format!("changed {i}");
            fs::write(at.join("sub/big"), lines.join("\n")).unwrap();
            fs::write(at.join("small"), format!("{i}")).unwrap();
            git(at, &["add", "."]);
            git(
                at,
                &["commit", "-q", "-m", &format!("commit {i}\n\nwith more")],
            );
        }
        git(at, &["tag", "-a", "-m", "a tag", "v1"]);
        dir
    }

    #[test]
    fn objects_are_read_as_libgit2_reads_them() {
        for format in ["sha1", "sha256"] {
            let dir = sample(format);
            let (loose, ..) = compare(dir.path());
            assert!(loose > 50);
            // Deltas that say how far back their base is.
            git(dir.path(), &["repack", "-adfq", "--depth=50"]);
            assert_eq!(compare(dir.path()).0, loose);
            // Deltas that name their base, and the older kind of index.
            git(
                dir.path(),
                &[
                    "-c",
                    "repack.useDeltaBaseOffset=false",
                    "-c",
                    "pack.indexVersion=1",
                    "repack",
                    "-adfq",
                ],
            );
            assert_eq!(compare(dir.path()).0, loose);
        }
    }

    #[test]
    fn objects_packed_meanwhile_and_elsewhere_are_found() {
        let dir = sample("sha1");
        let r = Repository::open(dir.path()).unwrap();
        let id = r.head().unwrap().target().unwrap();
        let ours = Objects::at(&dir.path().join(".git/objects"), r.object_format());
        git(dir.path(), &["repack", "-adq"]);
        git(dir.path(), &["prune-packed"]);
        assert_eq!(ours.read(id).unwrap().0, ObjectType::Commit);
        // Another repository that borrows the objects.
        let other = tempfile::tempdir().unwrap();
        let from = dir.path().to_str().unwrap();
        git(other.path(), &["clone", "-q", "--shared", from, "there"]);
        let ours = Objects::at(&other.path().join("there/.git/objects"), r.object_format());
        assert_eq!(ours.read(id).unwrap().0, ObjectType::Commit);
        let absent = Oid::from_str(&"1".repeat(40)).unwrap();
        assert_eq!(ours.read(absent), Err(Missing));
    }

    #[test]
    fn every_pack_is_searched() {
        let dir = sample("sha1");
        let packs = dir.path().join(".git/objects/pack");
        let names = |end: &str| -> Vec<PathBuf> {
            let all = fs::read_dir(&packs).unwrap().map(|e| e.unwrap().path());
            all.filter(|p| p.extension().is_some_and(|e| e == end))
                .collect()
        };
        git(dir.path(), &["repack", "-dq"]);
        let first = names("idx");
        for i in 0..3 {
            fs::write(dir.path().join("small"), format!("again {i}")).unwrap();
            git(dir.path(), &["commit", "-aqm", "again"]);
            git(dir.path(), &["repack", "-dq"]);
        }
        assert_eq!(names("idx").len(), 4);
        assert_eq!(packs_in(&dir.path().join(".git/objects")), 4);
        let (count, ..) = compare(dir.path());

        // An index whose pack is gone does not hide the same objects elsewhere.
        let r = Repository::open(dir.path()).unwrap();
        let id = r.revparse_single("HEAD~3").unwrap().id();
        let ours = Objects::at(&dir.path().join(".git/objects"), r.object_format());
        let pack = first[0].with_extension("pack");
        let copy = packs.join("pack-copy.pack");
        fs::copy(&pack, &copy).unwrap();
        fs::copy(&first[0], copy.with_extension("idx")).unwrap();
        // While a repository is open, libgit2 counts the pack that is gone, and Windows keeps it.
        drop(r);
        fs::remove_file(&pack).unwrap();
        assert_eq!(ours.read(id).unwrap().0, ObjectType::Commit);
        assert_eq!(compare(dir.path()).0, count);
    }

    #[cfg(unix)]
    #[test]
    fn damage_is_noticed_and_never_crashes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = sample("sha1");
        git(dir.path(), &["repack", "-adfq"]);
        git(dir.path(), &["prune-packed"]);
        let r = Repository::open(dir.path()).unwrap();
        let mut good = HashMap::new();
        let objects = dir.path().join(".git/objects");
        let ours = Objects::at(&objects, r.object_format());
        r.odb()
            .unwrap()
            .foreach(|id| good.insert(*id, ours.read(*id).unwrap()).is_none())
            .unwrap();
        drop(ours);
        let packs: Vec<_> = fs::read_dir(objects.join("pack"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "pack" || e == "idx"))
            .collect();
        assert_eq!(packs.len(), 2);
        let mut failed = 0;
        for path in packs {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            let whole = fs::read(&path).unwrap();
            for n in 0..60 {
                let mut bad = whole.clone();
                let at = (n * 7919 + n * n * 31) % bad.len();
                if n % 10 == 9 {
                    bad.truncate(at);
                } else {
                    bad[at] ^= 1 << (n % 8);
                }
                // A new file, as the old one is still mapped by libgit2.
                fs::remove_file(&path).unwrap();
                fs::write(&path, bad).unwrap();
                let ours = Objects::at(&objects, r.object_format());
                for (id, object) in &good {
                    match ours.read(*id) {
                        Ok(found) => assert!(found == *object, "{id} is wrong"),
                        Err(_) => failed += 1,
                    }
                }
            }
            fs::remove_file(&path).unwrap();
            fs::write(&path, whole).unwrap();
        }
        assert!(failed > 0);
    }

    /// For real repositories: `FIT_COMPARE=<dir>:<dir> cargo test --release
    /// real_repositories -- --ignored --nocapture`
    #[test]
    #[ignore = "needs repositories"]
    fn real_repositories() {
        for dir in std::env::var("FIT_COMPARE").unwrap().split(':') {
            let (count, ours, theirs) = compare(Path::new(dir));
            println!("{dir}: {count} objects, ours {ours:?}, libgit2 {theirs:?}");
        }
    }
}
