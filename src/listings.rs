//! Remembering which names directories have, so that they need not be read again.
//!
//! To find new files, fit looks at every directory. Reading them all is most of the work of
//! `fit files`, and a good part of that of `status` and `diff`. But whenever a name comes or
//! goes, the file system changes the times of the directory. So if these are as they were, the
//! names are too, and what is in the files is found out without reading the directory. Git can
//! do the same, and calls it the untracked cache.
//!
//! What is remembered of a directory is only what the index does not have there, and which
//! names it had when that was found out. Whether something is ignored is not kept, as the rules
//! for that can change without the directory changing.
//!
//! If all directories of an index were remembered, it is noted which index that was. As long as
//! it is the same one, the names in it need not even be sorted by directory to compare them.
//!
//! This is only done on file systems that are known to keep these times. If the file with all
//! this is lost, damaged or old, the directories are read.

use crate::sys::{self, MetadataExt, OsStrExt};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::hash::{DefaultHasher, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Changes with the form of the file.
const HEAD: &[u8] = b"fit listings 2\n";

/// A directory that changed later than this before we looked is not remembered: with a clock
/// that is not fine enough, it could change again without that showing. The coarsest among the
/// file systems that `keeps_times` knows have full seconds, such as HFS+ and old ext3.
const SETTLED: Duration = Duration::from_millis(1200);

/// Tells one state of a directory from another.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct State([i64; 6]);

impl State {
    pub fn of(meta: &Metadata) -> Self {
        Self([
            meta.dev() as i64,
            meta.ino() as i64,
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        ])
    }
}

/// What was found in one directory.
#[derive(Clone, PartialEq, Debug)]
pub struct Listing {
    pub state: State,
    /// Stands for the names that the index had there. All of them were there, and each was
    /// a directory where it had to be one.
    pub known: u64,
    /// All other names but `.git`.
    pub others: Vec<Vec<u8>>,
}

/// What is remembered of one working tree.
pub struct Listings {
    file: PathBuf,
    all: HashMap<Vec<u8>, Listing>,
    /// The index whose directories these are, each with the names it has there. Empty if some
    /// are not here.
    index: String,
    /// The one there is now, if that is known.
    now: Option<String>,
    /// The file system that this is about. Another one can be mounted below.
    dev: i64,
    /// Directories that changed since are not to be remembered.
    before: (i64, i64),
}

impl Listings {
    /// `None` if directories always have to be read in this working tree.
    pub fn read(file: PathBuf, top: &Path) -> Option<Self> {
        if !sys::keeps_times(top) {
            return None;
        }
        let dev = fs::symlink_metadata(top).ok()?.dev() as i64;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let before = now.checked_sub(SETTLED)?;
        let known = fs::read(&file).ok().and_then(|data| parse(&data));
        let (index, all) = known.unwrap_or_default();
        Some(Self {
            file,
            all,
            index,
            now: None,
            dev,
            before: (
                i64::try_from(before.as_secs()).ok()?,
                i64::from(before.subsec_nanos()),
            ),
        })
    }

    /// Also remembers what changed just now, which only a test that waits can rely on.
    #[cfg(test)]
    pub fn eager(file: PathBuf, top: &Path) -> Option<Self> {
        let mut listings = Self::read(file, top)?;
        listings.before = (i64::MAX, 0);
        Some(listings)
    }

    /// Say which index they are compared with. Another state of it needs another text.
    pub fn about(mut self, index: String) -> Self {
        self.now = Some(index).filter(|index| !index.is_empty());
        self
    }

    /// Whether the working tree has just the names that the index has, and others that are
    /// ignored. `false` if a closer look has to tell.
    pub fn say_the_same(
        &self,
        top: &Path,
        ignored: impl Fn(&Path) -> crate::error::Result<bool>,
    ) -> crate::error::Result<bool> {
        if self.all.is_empty() || self.now.as_ref() != Some(&self.index) {
            return Ok(false);
        }
        for (dir, listing) in &self.all {
            let dir = Path::new(OsStr::from_bytes(dir));
            let state = fs::symlink_metadata(top.join(dir)).map(|meta| State::of(&meta));
            if !state.is_ok_and(|state| state == listing.state) {
                return Ok(false);
            }
            for name in &listing.others {
                if !ignored(&dir.join(OsStr::from_bytes(name)))? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// What is in a directory, if it has not changed and the index has the same names there.
    pub fn get(&self, dir: &[u8], state: State, known: u64) -> Option<&Listing> {
        let found = self.all.get(dir)?;
        (found.state == state && found.known == known).then_some(found)
    }

    /// Whether what was found in a directory in this state holds until its times change.
    pub fn holds(&self, state: State) -> bool {
        let State([dev, _, mtime, mtime_nsec, ctime, ctime_nsec]) = state;
        dev == self.dev && (mtime, mtime_nsec) < self.before && (ctime, ctime_nsec) < self.before
    }

    pub fn len(&self) -> usize {
        self.all.len()
    }

    /// Remember these too. `whole` says that there is one now for each directory of the index.
    /// That it cannot be written only costs time.
    pub fn add(mut self, new: Vec<(Vec<u8>, Listing)>, dirs: impl Fn(&[u8]) -> bool, whole: bool) {
        let index = self.now.take().filter(|_| whole);
        if new.is_empty() && index.as_ref().is_none_or(|index| *index == self.index) {
            return;
        }
        self.index = index.unwrap_or_default();
        self.all.retain(|dir, _| dirs(dir));
        self.all.extend(new);
        // Someone else may be reading or writing it.
        let mut own = self.file.clone().into_os_string();
        own.push(format!(".{}", std::process::id()));
        let written = fs::write(&own, self.text()).and_then(|()| fs::rename(&own, &self.file));
        if written.is_err() {
            let _ = fs::remove_file(&own);
        }
    }

    fn text(&self) -> Vec<u8> {
        let mut body = Vec::new();
        let name = |body: &mut Vec<u8>, name: &[u8]| {
            body.extend((name.len() as u32).to_le_bytes());
            body.extend(name);
        };
        name(&mut body, self.index.as_bytes());
        for (dir, listing) in &self.all {
            name(&mut body, dir);
            for n in listing.state.0 {
                body.extend(n.to_le_bytes());
            }
            body.extend(listing.known.to_le_bytes());
            body.extend((listing.others.len() as u32).to_le_bytes());
            for other in &listing.others {
                name(&mut body, other);
            }
        }
        [HEAD, &sum(&body).to_le_bytes(), &body].concat()
    }
}

fn sum(body: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(body);
    hasher.finish()
}

/// The index that they are about, and the listings.
fn parse(data: &[u8]) -> Option<(String, HashMap<Vec<u8>, Listing>)> {
    fn number<const N: usize>(rest: &mut &[u8]) -> Option<[u8; N]> {
        let (number, after) = rest.split_first_chunk::<N>()?;
        *rest = after;
        Some(*number)
    }
    fn name(rest: &mut &[u8]) -> Option<Vec<u8>> {
        let length = u32::from_le_bytes(number(rest)?) as usize;
        let (name, after) = rest.split_at_checked(length)?;
        *rest = after;
        Some(name.to_vec())
    }
    let mut rest = data.strip_prefix(HEAD)?;
    // The system can lose the end of a file if it crashes.
    if u64::from_le_bytes(number(&mut rest)?) != sum(rest) {
        return None;
    }
    let index = String::from_utf8(name(&mut rest)?).ok()?;
    let mut all = HashMap::new();
    while !rest.is_empty() {
        let dir = name(&mut rest)?;
        let mut state = [0; 6];
        for n in &mut state {
            *n = i64::from_le_bytes(number(&mut rest)?);
        }
        let known = u64::from_le_bytes(number(&mut rest)?);
        let count = u32::from_le_bytes(number(&mut rest)?);
        let others = (0..count).map(|_| name(&mut rest)).collect::<Option<_>>()?;
        let state = State(state);
        all.insert(
            dir,
            Listing {
                state,
                known,
                others,
            },
        );
    }
    Some((index, all))
}

/// Stands for the names that an index has in one directory, in order, and for which of them
/// are directories.
pub fn known<'a>(names: impl Iterator<Item = (&'a [u8], bool)>) -> u64 {
    // In one piece, which is quicker to hash. No name has a zero byte in it.
    let mut all = Vec::with_capacity(4096);
    for (name, is_dir) in names {
        all.extend(name);
        all.extend([0, u8::from(is_dir)]);
    }
    sum(&all)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Listings {
        let listing = |n: i64, others: &[&str]| Listing {
            state: State([1, n, 3, 4, 5, 6]),
            known: n as u64,
            others: others.iter().map(|o| o.as_bytes().to_vec()).collect(),
        };
        Listings {
            file: PathBuf::new(),
            index: "one".into(),
            now: None,
            all: HashMap::from([
                (b"".to_vec(), listing(1, &["target", "new\nline"])),
                (b"a/b".to_vec(), listing(-2, &[])),
            ]),
            dev: 1,
            before: (10, 5),
        }
    }

    #[test]
    fn what_is_written_is_read_again_unless_it_is_damaged() {
        let listings = sample();
        let text = listings.text();
        assert_eq!(parse(&text), Some((listings.index, listings.all)));
        for length in 0..text.len() {
            assert_eq!(parse(&text[..length]), None, "{length}");
        }
        for at in 0..text.len() {
            let mut bad = text.clone();
            bad[at] ^= 0x10;
            assert_eq!(parse(&bad), None, "{at}");
        }
    }

    /// Windows does not remember any.
    #[cfg(unix)]
    #[test]
    fn the_same_index_and_directories_have_the_same_names() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("top");
        fs::create_dir_all(top.join("a")).unwrap();
        let file = tmp.path().join("listings");
        let read = |index: &str| {
            Listings::eager(file.clone(), &top)
                .unwrap()
                .about(index.into())
        };
        let look = |dir: &str| {
            let state = State::of(&fs::symlink_metadata(top.join(dir)).unwrap());
            let others = vec![b"built".to_vec()];
            let known = 1;
            (
                dir.as_bytes().to_vec(),
                Listing {
                    state,
                    known,
                    others,
                },
            )
        };
        let same = |index: &str| read(index).say_the_same(&top, |_| Ok(true)).unwrap();
        assert!(!same("one"));
        read("one").add(vec![look(""), look("a")], |_| true, true);
        assert!(same("one"));
        assert!(!same("two") && !same(""));
        // The rules can have changed.
        let ignored = |path: &Path| Ok(path != Path::new("a/built"));
        assert!(!read("one").say_the_same(&top, ignored).unwrap());
        // Another index with the same names.
        read("two").add(Vec::new(), |_| true, true);
        assert!(same("two") && !same("one"));
        // Not all are known any more.
        read("three").add(vec![look("a")], |_| true, false);
        assert!(!same("two") && !same("three"));
        read("two").add(vec![look("a")], |_| true, true);
        assert!(same("two"));
        // The clock of a file system can stand still for some milliseconds. `SETTLED` allows for
        // that, but not here.
        std::thread::sleep(Duration::from_millis(100));
        fs::write(top.join("a/new"), "").unwrap();
        assert!(!same("two"));
    }

    #[test]
    fn only_the_very_same_state_counts() {
        let listings = sample();
        let state = State([1, 1, 3, 4, 5, 6]);
        assert!(listings.get(b"", state, 1).is_some());
        assert!(listings.get(b"", state, 2).is_none());
        assert!(listings.get(b"a", state, 1).is_none());
        for i in 0..6 {
            let mut other = state;
            other.0[i] += 1;
            assert!(listings.get(b"", other, 1).is_none(), "{i}");
        }
        // Just now, in the future, or on another file system.
        assert!(listings.holds(state));
        assert!(listings.holds(State([1, 1, 10, 4, 5, 0])));
        assert!(!listings.holds(State([1, 1, 10, 5, 5, 0])));
        assert!(!listings.holds(State([1, 1, 3, 0, 99, 0])));
        assert!(!listings.holds(State([2, 1, 3, 0, 5, 0])));
    }
}
