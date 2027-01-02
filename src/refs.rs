//! Reading refs, and finding what a revision such as `main~2` means.
//!
//! Only sure answers are given. For all else, such as `main@{1}` or a damaged file, the
//! answer is `None`, and the caller asks libgit2.

use crate::error::{Error, Result};
use crate::lockfile::{self, LockFile};
use crate::objects::{Object, first_id, ids};
use crate::rules::is_ref_name;
use crate::store::{ObjectFormat, ObjectType, Oid};
use crate::sys::{self, Mapped, MetadataExt};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::ErrorKind::{IsADirectory, NotADirectory, NotFound};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long one program may keep the lock on the file with many refs. On Windows, replacing that
/// file can take as long as the usual patience, as others read it, and then a ref is to be deleted.
const PACKING: Duration = Duration::from_secs(10);

/// How many symbolic refs can lead from one to the next, as in libgit2.
const LONGEST_CHAIN: usize = 5;

pub struct Refs {
    /// Of this working tree, with its HEAD.
    own: PathBuf,
    /// Shared by all working trees.
    common: PathBuf,
    format: ObjectFormat,
    /// The file with many refs as we last saw it.
    pack: Mutex<Option<(Stamp, Arc<Mapped>)>>,
}

/// Which file it is, its size, and when it changed, to the nanosecond.
type Stamp = (u64, u64, i64, i64);

#[derive(Debug, PartialEq)]
pub enum Ref {
    Id(Oid),
    /// The name of another ref.
    To(String),
    Missing,
}

impl Refs {
    /// `None` if the refs are kept in a way we do not know.
    pub fn at(own: &Path, common: &Path, format: ObjectFormat) -> Option<Self> {
        (!common.join("reftable").exists()).then(|| Self {
            own: own.to_path_buf(),
            common: common.to_path_buf(),
            format,
            pack: Mutex::default(),
        })
    }

    /// What a ref holds, given by its full name.
    pub fn read(&self, name: &str) -> Option<Ref> {
        let dir = if is_shared(name) {
            &self.common
        } else {
            &self.own
        };
        let path = dir.join(name);
        let content = match fs::read(&path) {
            // Windows says the same of a directory, and of a file that is in use for a moment.
            Err(e) if sys::in_use(&e) && !path.is_dir() => sys::read(&path),
            read => read,
        };
        match content {
            Ok(content) => self.parse(&content),
            Err(e)
                if matches!(e.kind(), NotFound | NotADirectory | IsADirectory)
                    // Windows says that a directory may not be read.
                    || (cfg!(windows) && path.is_dir()) =>
            {
                self.packed(name)
            }
            Err(_) => None,
        }
    }

    /// What is in the file of a ref.
    fn parse(&self, content: &[u8]) -> Option<Ref> {
        if let Some(name) = content.strip_prefix(b"ref: ") {
            let name = std::str::from_utf8(name.trim_ascii_end()).ok()?;
            return is_ref_name(name).then(|| Ref::To(name.to_string()));
        }
        let width = self.width();
        let id = self.id(content.get(..width)?)?;
        let ends = content.get(width).is_none_or(|b| b.is_ascii_whitespace());
        ends.then_some(Ref::Id(id))
    }

    /// How many digits an id has.
    fn width(&self) -> usize {
        match self.format {
            ObjectFormat::Sha256 => 64,
            _ => 40,
        }
    }

    fn id(&self, hex: &[u8]) -> Option<Oid> {
        let hex = std::str::from_utf8(hex).ok()?;
        let good = hex.len() == self.width() && hex.bytes().all(|b| b.is_ascii_hexdigit());
        good.then(|| Oid::from_str_ext(hex, self.format).ok())?
    }

    /// The file with many refs, which git writes anew instead of changing it.
    fn pack(&self) -> Option<Option<Arc<Mapped>>> {
        let path = self.common.join("packed-refs");
        let meta = match fs::metadata(&path) {
            Ok(meta) if meta.len() == 0 => return Some(None),
            Ok(meta) => meta,
            Err(e) if e.kind() == NotFound => return Some(None),
            Err(_) => return None,
        };
        let stamp = (meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec());
        let mut known = self.pack.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((seen, pack)) = &*known
            && *seen == stamp
        {
            return Some(Some(pack.clone()));
        }
        // If it is replaced just now, this is a newer one, and is read again next time.
        let pack = Arc::new(Mapped::open_replaceable(&path)?);
        *known = Some((stamp, pack.clone()));
        Some(Some(pack))
    }

    fn packed(&self, name: &str) -> Option<Ref> {
        let Some(all) = self.pack()? else {
            return Some(Ref::Missing);
        };
        let (sorted, mut lines) = body(&all)?;
        if !sorted {
            for line in Lines(lines) {
                let (id, found) = self.line(line)?;
                if found == name.as_bytes() {
                    return Some(Ref::Id(id));
                }
            }
            return Some(Ref::Missing);
        }
        while !lines.is_empty() {
            // The line in the middle, but none that says where a tag leads.
            let mut start = line_start(lines, lines.len() / 2);
            while lines[start] == b'^' {
                start = line_start(lines, start.checked_sub(1)?);
            }
            let line = Lines(&lines[start..]).next()?;
            let (id, found) = self.line(line)?;
            match found.cmp(name.as_bytes()) {
                std::cmp::Ordering::Equal => return Some(Ref::Id(id)),
                std::cmp::Ordering::Greater => lines = &lines[..start],
                std::cmp::Ordering::Less => {
                    lines = &lines[(start + line.len() + 1).min(lines.len())..];
                    if lines.first() == Some(&b'^') {
                        let end = lines.iter().position(|b| *b == b'\n')?;
                        lines = &lines[end + 1..];
                    }
                }
            }
        }
        Some(Ref::Missing)
    }

    /// The id and the name in a line of the file with many refs.
    fn line<'a>(&self, line: &'a [u8]) -> Option<(Oid, &'a [u8])> {
        let (hex, name) = line.split_at_checked(self.width())?;
        let name = name.strip_prefix(b" ")?;
        Some((self.id(hex)?, name.strip_suffix(b"\r").unwrap_or(name)))
    }

    /// The object that a ref leads to, or `Some(None)` if it leads nowhere.
    fn resolve(&self, name: &str) -> Option<Option<Oid>> {
        let mut next = self.read(name)?;
        for _ in 0..LONGEST_CHAIN {
            match next {
                Ref::Id(id) => return Some(Some(id)),
                Ref::Missing => return Some(None),
                Ref::To(name) => next = self.read(&name)?,
            }
        }
        None
    }

    /// The refs below `prefix`, which ends with a slash, and the objects they lead to.
    pub fn below(&self, prefix: &str) -> Option<Vec<(String, Oid)>> {
        if !is_shared(prefix) || !is_ref_name(&format!("{prefix}x")) {
            return None;
        }
        let mut names = Vec::new();
        names_in(&self.common.join(prefix), prefix, &mut names)?;
        let mut all = Vec::new();
        for name in &names {
            if let Some(id) = self.resolve(name)? {
                all.push((name.clone(), id));
            }
        }
        // A ref with a file of its own counts, and not what it was when they were packed.
        names.sort();
        if let Some(pack) = self.pack()? {
            for line in Lines(body(&pack)?.1) {
                let (id, name) = self.line(line)?;
                if name.starts_with(prefix.as_bytes()) {
                    let name = std::str::from_utf8(name).ok()?.to_string();
                    if names.binary_search(&name).is_err() {
                        all.push((name, id));
                    }
                }
            }
        }
        Some(all)
    }

    /// The object that a short or full name leads to.
    fn named(&self, short: &str) -> Option<Oid> {
        if short.is_empty() || short == "@" {
            return None;
        }
        // Capitals are for refs that are not below `refs`, such as HEAD.
        let top = short.split('/').next()?;
        let capitals = top.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
            && !top.starts_with('_')
            && !top.ends_with('_');
        let fits = if short.contains('/') {
            is_ref_name(short) && !capitals
        } else {
            capitals
        };
        if fits && let Some(id) = self.resolve(short)? {
            return Some(id);
        }
        for (before, after) in [
            ("refs/", ""),
            ("refs/tags/", ""),
            ("refs/heads/", ""),
            ("refs/remotes/", ""),
            ("refs/remotes/", "/HEAD"),
        ] {
            let name = format!("{before}{short}{after}");
            if is_ref_name(&name)
                && let Some(id) = self.resolve(&name)?
            {
                return Some(id);
            }
        }
        None
    }

    /// The object that the id or name at the start of a revision means, and the rest of it.
    pub fn start<'a>(&self, rev: &'a str) -> Option<(Oid, &'a str)> {
        let (base, steps) = rev.split_at(rev.find(['~', '^']).unwrap_or(rev.len()));
        if base.contains(':') || base.contains("@{") {
            return None;
        }
        let id = match self.id(base.as_bytes()) {
            Some(id) => id,
            None => self.named(base)?,
        };
        Some((id, steps))
    }

    /// The object that a revision means. It can be an id or name, followed by any of
    /// `~`, `~2`, `^`, `^2`, `^{}`, `^{commit}` and `^{tree}`.
    pub fn find(&self, rev: &str, read: &dyn Fn(Oid) -> Option<Object>) -> Option<Oid> {
        let (mut id, mut steps) = self.start(rev)?;
        let mut object = read(id)?;
        while !steps.is_empty() {
            if let Some((what, rest)) = steps.strip_prefix("^{").and_then(|s| s.split_once('}')) {
                let wanted = match what {
                    "" => None,
                    "commit" => Some(ObjectType::Commit),
                    "tree" => Some(ObjectType::Tree),
                    _ => return None,
                };
                (id, object) = peel(id, object, wanted, read)?;
                steps = rest;
                continue;
            }
            let back = steps.starts_with('~');
            steps = steps.strip_prefix(['~', '^'])?;
            let digits = steps.bytes().take_while(u8::is_ascii_digit).count();
            let count: i32 = match digits {
                0 => 1,
                _ => steps[..digits].parse().ok()?,
            };
            steps = &steps[digits..];
            (id, object) = peel(id, object, Some(ObjectType::Commit), read)?;
            if count > 0 && self.has_grafts() {
                return None;
            }
            let (times, which) = if back {
                (count, 1)
            } else {
                (count.min(1), count)
            };
            for _ in 0..times {
                id = ids(&object.1, "parent").nth(which as usize - 1)?;
                object = read(id).filter(|o| o.0 == ObjectType::Commit)?;
            }
        }
        Some(id)
    }

    /// Whether some commits are to have other parents than they say, as in a shallow clone.
    fn has_grafts(&self) -> bool {
        [&self.own, &self.common].iter().any(|dir| {
            ["shallow", "info/grafts"].iter().any(|name| {
                fs::metadata(dir.join(name))
                    .map_or_else(|e| e.kind() != NotFound, |meta| meta.len() > 0)
            })
        })
    }
}

// Changing the file with many refs. libgit2 does not do so here: it reads the file before it
// takes the lock on it, and writes what it read. Refs that git, or another fit, has put there in
// between would be lost, as their own files are gone by then, and deleted ones would be back.
impl Refs {
    fn lock_pack(&self) -> Result<LockFile> {
        let lock = self.common.join("packed-refs.lock");
        LockFile::take(lock.clone(), PACKING)?.ok_or_else(|| {
            let why = "another program is changing packed-refs; if none is running, remove";
            Error::new("git_failed", format!("{why} {}", lock.display()))
        })
    }

    /// The caller has the lock, which stays: git would replace the file with the lock itself.
    fn write_pack(&self, content: &[u8]) -> Result<()> {
        let new = self.common.join("packed-refs.fit");
        let mut file = File::create(&new)?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file); // Windows does not rename what is open
        // It would have to be closed there.
        *self.pack.lock().unwrap_or_else(|e| e.into_inner()) = None;
        sys::replace(new, self.common.join("packed-refs"))?;
        Ok(sys::flush(&self.common)?)
    }

    /// Take a ref out of the file with many refs, so that libgit2 can delete or rename it
    /// without changing that file, and nobody can put it back there while the result lives.
    /// Says whether the ref may be gone with that, which is only so if it need not be kept.
    /// Refuses if it is no longer at `old`.
    pub fn take_out(&self, name: &str, old: &str, keep: bool) -> Result<(LockFile, bool)> {
        let lock = self.lock_pack()?;
        let unclear = || Error::new("git_failed", "packed-refs cannot be read");
        let Ref::Id(id) = self.packed(name).ok_or_else(unclear)? else {
            return Ok((lock, false));
        };
        let own = self.common.join(name);
        let alone = !own.is_file();
        if alone && id.to_string() != old {
            return Err(Error::new("git_failed", format!("{name} has moved")));
        }
        if alone && keep {
            let held = self.common.join(format!("{name}.lock"));
            let busy = || Error::new("git_failed", format!("another program is changing {name}"));
            let take = || {
                fs::create_dir_all(own.parent().unwrap_or(&self.common))?;
                LockFile::take(held.clone(), lockfile::PATIENCE)
            };
            // Others remove the directory while it is empty.
            let lost = |e: &std::io::Error| {
                // That it exists is said of a directory that was there, and then was not.
                matches!(e.kind(), NotFound | std::io::ErrorKind::AlreadyExists)
                    || sys::in_use(e)
                    || (cfg!(target_os = "macos") && e.kind() == std::io::ErrorKind::InvalidInput)
            };
            let start = std::time::Instant::now();
            let _held = loop {
                match take() {
                    Err(e) if lost(&e) && start.elapsed() < lockfile::PATIENCE => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    done => break done?.ok_or_else(busy)?,
                }
            };
            if !own.is_file() {
                let new = self.common.join("packed-refs.fit");
                let mut file = File::create(&new)?;
                file.write_all(format!("{id}\n").as_bytes())?;
                file.sync_all()?;
                drop(file);
                sys::replace(new, &own)?;
            }
        }
        let pack = self.pack().flatten().ok_or_else(unclear)?;
        let mut rest = Vec::with_capacity(pack.len());
        let mut out = false;
        for line in pack.split_inclusive(|b| *b == b'\n') {
            // Where a tag leads goes with it.
            if line[0] != b'^' {
                let found = self.line(line.strip_suffix(b"\n").unwrap_or(line));
                out = found.is_some_and(|(_, found)| found == name.as_bytes());
            }
            if !out {
                rest.extend(line);
            }
        }
        drop(pack);
        self.write_pack(&rest)?;
        Ok((lock, !keep))
    }

    /// Put all refs into one file, and remove their own. Says whether that could be done.
    pub fn pack_all(&self, read: &dyn Fn(Oid) -> Option<Object>) -> Result<bool> {
        let _lock = self.lock_pack()?;
        // To each name, its id and where that leads if it is a tag.
        let mut all: BTreeMap<Vec<u8>, (Oid, Option<Oid>)> = BTreeMap::new();
        let end = |id: Oid| {
            let object = read(id).filter(|o| o.0 == ObjectType::Tag)?;
            Some(peel(id, object, None, read)?.0)
        };
        let Some(pack) = self.pack() else {
            return Ok(false);
        };
        if let Some(pack) = pack {
            let Some((_, lines)) = body(&pack) else {
                return Ok(false);
            };
            // Without this word, tags may be there that nobody has followed.
            let head = &pack[..pack.len() - lines.len()];
            let mut words = head.split(|b| b.is_ascii_whitespace());
            let followed = words.any(|word| word == b"fully-peeled");
            let mut last = None;
            for line in lines.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
                if let Some(to) = line.strip_prefix(b"^") {
                    let found = last.as_ref().and_then(|name| all.get_mut(name));
                    let (Some(found), Some(to)) = (found, self.id(to.trim_ascii_end())) else {
                        return Ok(false);
                    };
                    found.1 = Some(to);
                    continue;
                }
                let Some((id, name)) = self.line(line) else {
                    return Ok(false);
                };
                let to = if followed { None } else { end(id) };
                all.insert(name.to_vec(), (id, to));
                last = Some(name.to_vec());
            }
        }
        let mut names = Vec::new();
        if names_in(&self.common.join("refs"), "refs/", &mut names).is_none() {
            return Ok(false);
        }
        let mut packed = Vec::new();
        for name in names {
            let file = self.common.join(&name);
            // Those that lead to another ref, or to nothing, stay.
            if is_shared(&name)
                && is_ref_name(&name)
                && fs::symlink_metadata(&file).is_ok_and(|meta| meta.is_file())
                && let Ok(content) = fs::read(&file)
                && let Some(Ref::Id(id)) = self.parse(&content)
                && read(id).is_some()
            {
                all.insert(name.clone().into_bytes(), (id, end(id)));
                packed.push((name, id));
            }
        }
        if packed.is_empty() {
            return Ok(true);
        }
        let mut content = b"# pack-refs with: peeled fully-peeled sorted \n".to_vec();
        for (name, (id, to)) in &all {
            content.extend(format!("{id} ").as_bytes());
            content.extend(name);
            content.push(b'\n');
            if let Some(to) = to {
                content.extend(format!("^{to}\n").as_bytes());
            }
        }
        self.write_pack(&content)?;
        for (name, id) in packed {
            let file = self.common.join(&name);
            // Whoever is changing it leaves a file that counts.
            let held = self.common.join(format!("{name}.lock"));
            if let Ok(Some(_held)) = LockFile::take(held, Duration::ZERO)
                && fs::read(&file).is_ok_and(|now| self.parse(&now) == Some(Ref::Id(id)))
            {
                let _ = fs::remove_file(&file);
            }
        }
        Ok(true)
    }
}

/// Follow tags to what is wanted, or to anything that is no tag.
pub fn peel(
    mut id: Oid,
    mut object: Object,
    wanted: Option<ObjectType>,
    read: &dyn Fn(Oid) -> Option<Object>,
) -> Option<(Oid, Object)> {
    loop {
        let next = match object.0 {
            kind if Some(kind) == wanted => return Some((id, object)),
            ObjectType::Tag => first_id(&object.1, "object")?,
            _ if wanted.is_none() => return Some((id, object)),
            ObjectType::Commit if wanted == Some(ObjectType::Tree) => first_id(&object.1, "tree")?,
            _ => return None,
        };
        id = next;
        object = read(id)?;
    }
}

/// Whether all working trees have this ref in common.
fn is_shared(name: &str) -> bool {
    name.starts_with("refs/")
        && !["refs/bisect/", "refs/worktree/", "refs/rewritten/"]
            .iter()
            .any(|own| name.starts_with(own))
}

/// The names of the refs that have files in a directory and below.
fn names_in(dir: &Path, prefix: &str, all: &mut Vec<String>) -> Option<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if matches!(e.kind(), NotFound | NotADirectory) => return Some(()),
        Err(_) => return None,
    };
    for entry in entries {
        let entry = entry.ok()?;
        let name = entry.file_name().into_string().ok()?;
        if name.ends_with(".lock") {
            continue;
        }
        // On a Mac, git can take the same letter to be written in another way.
        if cfg!(target_os = "macos") && !name.is_ascii() {
            return None;
        }
        let name = format!("{prefix}{name}");
        // What is behind a symbolic link counts.
        match fs::metadata(entry.path()) {
            Ok(meta) if meta.is_dir() => names_in(&entry.path(), &format!("{name}/"), all)?,
            Ok(_) => all.push(name),
            Err(e) if e.kind() == NotFound => {}
            Err(_) => return None,
        }
    }
    Some(())
}

/// Whether the refs in the file with many of them are sorted, and all after its head.
fn body(pack: &[u8]) -> Option<(bool, &[u8])> {
    let mut sorted = false;
    let mut rest = pack;
    while rest.first() == Some(&b'#') {
        let end = rest.iter().position(|b| *b == b'\n')?;
        if let Some(traits) = rest[..end].strip_prefix(b"# pack-refs with:") {
            sorted = traits.split(|b| *b == b' ').any(|word| word == b"sorted");
        }
        rest = &rest[end + 1..];
    }
    // The last line has to be whole.
    (rest.is_empty() || rest.ends_with(b"\n")).then_some((sorted, rest))
}

fn line_start(lines: &[u8], at: usize) -> usize {
    let before = lines[..at].iter().rposition(|b| *b == b'\n');
    before.map_or(0, |end| end + 1)
}

/// The lines that name a ref, without those that say where a tag leads.
struct Lines<'a>(&'a [u8]);

impl<'a> Iterator for Lines<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        loop {
            let end = self.0.iter().position(|b| *b == b'\n')?;
            let line = &self.0[..end];
            self.0 = &self.0[end + 1..];
            if !line.starts_with(b"^") {
                return Some(line);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{Git, text};
    use crate::objects::Objects;
    use crate::store::Repository;
    use std::process::Command;
    use std::time::Instant;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// Look up all refs and what can be reached from them, in both ways. Returns how many
    /// answers there were, how many we left to libgit2, and how long both took.
    fn compare(dir: &Path, more: &[&str]) -> (usize, usize, Duration, Duration) {
        let r = Repository::open(dir).unwrap();
        let refs = Refs::at(r.path(), r.commondir(), r.object_format()).unwrap();
        let objects = Objects::at(&r.commondir().join("objects"), r.object_format());
        let read = |id| objects.read(id).ok();

        let mut names = vec!["HEAD".to_string(), "refs/heads/none".to_string()];
        for prefix in ["refs/heads/", "refs/tags/", "refs/remotes/"] {
            let mut ours = refs.below(prefix).unwrap();
            ours.sort();
            let mut theirs = Vec::new();
            for found in r.references_glob(&format!("{prefix}*")).unwrap() {
                let found = found.unwrap();
                let name = String::from_utf8(found.name_bytes().to_vec()).unwrap();
                if let Ok(end) = found.resolve() {
                    theirs.push((name, end.target().unwrap()));
                }
            }
            theirs.sort();
            assert_eq!(ours, theirs, "{prefix}");
            names.extend(theirs.into_iter().map(|(name, _)| name));
        }
        for name in &names {
            let theirs = match r.find_reference(name) {
                Ok(found) => match found.target() {
                    Some(id) => Ref::Id(id),
                    None => Ref::To(found.symbolic_target().unwrap().unwrap().to_string()),
                },
                Err(_) => Ref::Missing,
            };
            assert_eq!(refs.read(name), Some(theirs), "{name}");
        }

        let mut revs: Vec<String> = more.iter().map(|rev| rev.to_string()).collect();
        for name in &names {
            let short = name.splitn(3, '/').last().unwrap();
            for step in [
                "",
                "^{commit}",
                "^{tree}",
                "^{}",
                "~2",
                "^2",
                "^0",
                "^^~1^{tree}",
            ] {
                revs.push(format!("{name}{step}"));
                revs.push(format!("{short}{step}"));
            }
        }
        let (mut left, mut one, mut two) = (0, Duration::ZERO, Duration::ZERO);
        for rev in &revs {
            let start = Instant::now();
            let ours = refs.find(rev, &read);
            one += start.elapsed();
            let start = Instant::now();
            let theirs = r.revparse_single(rev).ok().map(|o| o.id());
            two += start.elapsed();
            match ours {
                Some(_) => assert_eq!(ours, theirs, "{rev}"),
                None => left += usize::from(theirs.is_some()),
            }
        }
        (revs.len(), left, one, two)
    }

    fn sample(format: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path();
        git(at, &["init", "-q", "-b", "main", "--object-format", format]);
        for i in 0..5 {
            git(at, &["commit", "-q", "--allow-empty", "-m", &i.to_string()]);
        }
        git(at, &["checkout", "-q", "-b", "side/one", "HEAD~2"]);
        git(at, &["commit", "-q", "--allow-empty", "-m", "side"]);
        git(at, &["merge", "-q", "-m", "merge", "main"]);
        git(at, &["tag", "-a", "-m", "a tag", "v1"]);
        git(at, &["tag", "-a", "-m", "of a tag", "v1-again", "v1"]);
        git(at, &["tag", "light", "HEAD~1"]);
        git(at, &["tag", "files", "HEAD^{tree}"]);
        // The same name for a branch and a tag, and names that look like others.
        git(at, &["branch", "v1", "main~1"]);
        git(at, &["branch", "abcdef", "main~2"]);
        git(at, &["branch", "config", "main~3"]);
        git(at, &["update-ref", "refs/remotes/origin/main", "main"]);
        let to = "refs/remotes/origin/main";
        git(at, &["symbolic-ref", "refs/remotes/origin/HEAD", to]);
        git(
            at,
            &["symbolic-ref", "refs/heads/nowhere", "refs/heads/gone"],
        );
        dir
    }

    /// What is unusual, wrong or ambiguous. For some of it libgit2 has an answer.
    const ODD: [&str; 34] = [
        "",
        "@",
        "@^{commit}",
        "HEAD",
        "HEAD@{0}",
        "main@{1}",
        "@{-1}",
        "none",
        "config",
        "abcdef",
        "origin",
        "origin^2",
        "heads/main",
        "tags/v1~1",
        "remotes/origin/main",
        "HEAD/x",
        "main/x",
        "logs/HEAD",
        "../HEAD",
        "main~",
        "main~0",
        "main~~",
        "main~2~1",
        "main^^",
        "main^0^0",
        "main~99",
        "main^3",
        "v1-again^{commit}^{tree}",
        "main^{tree}~1",
        "main^{blob}",
        "main^{commit}x",
        "main^{",
        "main~99999999999",
        ":/side",
    ];

    #[test]
    fn refs_are_packed_as_git_does_it() {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path();
        git(at, &["init", "-q", "-b", "main"]);
        git(at, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git(at, &["tag", "-a", "v1", "-m", "v1"]);
        git(at, &["tag", "-a", "v1-again", "v1", "-m", "a tag of a tag"]);
        git(at, &["branch", "side/a"]);
        // Some are packed already, and one of these has changed.
        git(at, &["pack-refs", "--all"]);
        git(at, &["commit", "-q", "--allow-empty", "-m", "two"]);
        git(at, &["tag", "plain"]);
        git(at, &["tag", "-a", "v2", "-m", "v2"]);
        git(
            at,
            &["symbolic-ref", "refs/remotes/o/HEAD", "refs/heads/main"],
        );
        let shown = git(at, &["show-ref", "-d"]);
        let all = Git::at(at);
        assert!(all.pack_refs().unwrap());
        assert_eq!(git(at, &["show-ref", "-d"]), shown);
        assert!(!at.join(".git/refs/heads/main").exists());
        let ours = fs::read(at.join(".git/packed-refs")).unwrap();
        // It writes the file again if a ref is new to it.
        git(at, &["tag", "zzz"]);
        git(at, &["pack-refs", "--all"]);
        git(at, &["tag", "-d", "zzz"]);
        let theirs = fs::read(at.join(".git/packed-refs")).unwrap();
        assert_eq!(text(&ours), text(&theirs));
        compare(at, &["main~1", "v1^{}"]);

        // Nothing is deleted that someone has changed since.
        let refs = Git::at(at).open().unwrap();
        let refs = Refs::at(refs.path(), refs.commondir(), refs.object_format()).unwrap();
        assert!(
            refs.take_out("refs/tags/v2", &"0".repeat(40), false)
                .is_err()
        );

        // What was deleted or renamed is not in there any more, nor back.
        all.delete_branch("side/a").unwrap();
        all.delete_ref("refs/tags/v1-again", None).unwrap();
        all.rename_branch("main", "trunk").unwrap();
        let rest = git(at, &["for-each-ref", "--format=%(refname)"]);
        let wanted = "refs/heads/trunk\nrefs/tags/plain\nrefs/tags/v1\nrefs/tags/v2";
        assert_eq!(rest, wanted);
        // It led to the branch that has another name now, which fsck would call an error.
        git(at, &["symbolic-ref", "-d", "refs/remotes/o/HEAD"]);
        git(at, &["fsck"]);
    }

    #[test]
    fn no_ref_is_lost_or_back_while_others_are_deleted_and_packed() {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path();
        git(at, &["init", "-q", "-b", "main"]);
        git(at, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let id = git(at, &["rev-parse", "HEAD"]);
        let name = |who: &str, i: usize| format!("refs/fit/{who}/{i}");
        const COUNT: usize = 60;
        std::thread::scope(|scope| {
            let workers = ["a", "b"].map(|who| {
                let (id, name) = (&id, &name);
                scope.spawn(move || {
                    let mine = Git::at(at);
                    for i in 0..COUNT {
                        let expect = crate::git::Expect::Missing;
                        mine.update_ref(&name(who, i), id, expect).unwrap();
                        if i % 2 == 0 {
                            mine.delete_ref(&name(who, i), Some(id)).unwrap();
                        }
                    }
                })
            });
            let busy = || !workers.iter().all(|w| w.is_finished());
            std::thread::scope(|packers| {
                packers.spawn(|| {
                    while busy() {
                        Git::at(at).pack_refs().unwrap();
                    }
                });
                // Git gives up after a second if others keep taking the lock.
                let patient = ["-c", "core.packedRefsTimeout=60000"];
                while busy() {
                    git(at, &[&patient[..], &["pack-refs", "--all"]].concat());
                }
            });
        });
        let mut wanted = vec!["refs/heads/main".to_string()];
        for who in ["a", "b"] {
            wanted.extend((1..COUNT).step_by(2).map(|i| name(who, i)));
        }
        wanted.sort();
        let there = git(at, &["for-each-ref", "--format=%(refname)"]);
        let there: Vec<&str> = there.lines().collect();
        assert_eq!(there, wanted);
    }

    /// Git and libgit2 remove directories that are empty, also those that another program has
    /// just made for a ref.
    #[test]
    fn refs_can_be_written_while_empty_directories_are_removed() {
        use crate::git::Expect;
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path();
        git(at, &["init", "-q", "-b", "main"]);
        git(at, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let id = git(at, &["rev-parse", "HEAD"]);
        let done = std::sync::atomic::AtomicBool::new(false);
        let problems = std::thread::scope(|scope| {
            scope.spawn(|| {
                let dirs = [
                    "refs/fit/ws",
                    "refs/heads/x",
                    "refs/heads/y",
                    "logs/refs/heads/x",
                ];
                let dirs = dirs.map(|dir| at.join(".git").join(dir));
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    for dir in &dirs {
                        let _ = fs::remove_dir(dir);
                    }
                    // Without a pause, nobody could ever be faster.
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            let all = Git::at(at);
            let mut problems = Vec::new();
            for i in 0..90 {
                let mut check = |what: &str, done: crate::error::Result<()>| {
                    if let Err(e) = done {
                        problems.push(format!("{i} {what}: {}", e.message));
                    }
                };
                let (ws, x) = ("refs/fit/ws/one", "refs/heads/x/one");
                check("new", all.update_ref(ws, &id, Expect::Missing));
                check("delete", all.delete_ref(ws, Some(&id)));
                check("new branch", all.update_ref(x, &id, Expect::Missing));
                if i % 3 == 0 {
                    check("pack", all.pack_refs().map(drop));
                }
                check("rename", all.rename_branch("x/one", "y/two"));
                let there = all.commit_id("refs/heads/y/two").is_ok();
                if !there {
                    check(
                        "lost",
                        Err(crate::error::Error::new("lost", "the branch is gone")),
                    );
                }
                check("delete", all.delete_ref(x, None));
                check("delete", all.delete_ref("refs/heads/y/two", None));
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            problems
        });
        assert!(problems.is_empty(), "{}", problems.join("\n"));
        assert_eq!(
            git(at, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/main"
        );
    }

    #[test]
    fn revisions_mean_what_libgit2_takes_them_for() {
        for format in ["sha1", "sha256"] {
            let dir = sample(format);
            let at = dir.path();
            let id = git(at, &["rev-parse", "main"]);
            let known: Vec<String> = [&id, &id[..9], &id.to_uppercase(), &"1".repeat(id.len())]
                .iter()
                .flat_map(|id| [id.to_string(), format!("{id}~1")])
                .collect();
            let mut more: Vec<&str> = known.iter().map(String::as_str).collect();
            more.extend(ODD);
            let found = compare(at, &more);
            // What we leave to libgit2: short ids, the log of a ref, and a search.
            assert!(found.0 > 200 && found.1 <= 8, "{found:?}");

            git(at, &["pack-refs", "--all"]);
            assert_eq!(compare(at, &more).1, found.1);
            // Some of them changed since, and one is gone.
            git(at, &["branch", "-f", "v1", "main~2"]);
            git(at, &["branch", "-D", "abcdef"]);
            git(at, &["branch", "new"]);
            assert!(compare(at, &more).1 <= found.1);

            // Without the word that says they are sorted, and with other line ends.
            let file = at.join(".git/packed-refs");
            let text = fs::read_to_string(&file).unwrap();
            assert!(text.contains(" sorted"));
            fs::write(&file, text.replace(" sorted", "")).unwrap();
            assert!(compare(at, &more).1 <= found.1);

            // Another working tree has a HEAD of its own.
            let other = tempfile::tempdir().unwrap();
            let there = other.path().join("there");
            git(
                at,
                &["worktree", "add", "-q", there.to_str().unwrap(), "new"],
            );
            assert!(compare(&there, &more).1 <= found.1);
        }
    }

    #[test]
    fn what_is_damaged_or_changed_is_left_to_libgit2() {
        let dir = sample("sha1");
        let at = dir.path();
        let refs = || {
            let dir = at.join(".git");
            Refs::at(&dir, &dir, ObjectFormat::Sha1)
        };
        let objects = Objects::at(&at.join(".git/objects"), ObjectFormat::Sha1);
        let read = |id| objects.read(id).ok();
        assert!(refs().unwrap().find("main~1", &read).is_some());

        let id = git(at, &["rev-parse", "main"]);
        // Parents may be other ones than a commit says.
        fs::write(at.join(".git/shallow"), "x").unwrap();
        assert_eq!(refs().unwrap().find("main~1", &read), None);
        assert!(refs().unwrap().find("main^{tree}", &read).is_some());

        for bad in ["", "123", "ref: ", "ref: ../../x", "ref: refs/heads/main"] {
            fs::write(at.join(".git/refs/heads/main"), bad).unwrap();
            assert_eq!(refs().unwrap().find("main", &read), None, "{bad:?}");
        }
        fs::remove_file(at.join(".git/refs/heads/main")).unwrap();
        for bad in [
            "x refs/heads/main\n".to_string(),
            format!("{id} refs/heads/main"),
            format!("{id}refs/heads/main\n"),
            format!("# pack-refs with: sorted \n^{id}\n^{id}\n"),
        ] {
            fs::write(at.join(".git/packed-refs"), &bad).unwrap();
            assert_eq!(refs().unwrap().find("main", &read), None, "{bad:?}");
        }
        fs::create_dir(at.join(".git/reftable")).unwrap();
        assert!(refs().is_none());
    }

    #[test]
    fn every_line_of_many_packed_refs_is_found() {
        let dir = tempfile::tempdir().unwrap();
        for count in [0, 1, 2, 3, 50, 301] {
            let mut text = "# pack-refs with: peeled fully-peeled sorted \n".to_string();
            let name = |i: usize| format!("refs/heads/{:04}{}", i * 2, "x".repeat(i % 7));
            for i in 0..count {
                text += &format!("{:040x} {}\n", i + 1, name(i));
                if i % 3 != 1 {
                    text += &format!("^{:040x}\n", 7);
                }
            }
            fs::write(dir.path().join("packed-refs"), text).unwrap();
            let refs = Refs::at(dir.path(), dir.path(), ObjectFormat::Sha1).unwrap();
            for i in 0..count {
                let id = Oid::from_str(&format!("{:040x}", i + 1)).unwrap();
                assert_eq!(refs.read(&name(i)), Some(Ref::Id(id)));
                let absent = format!("refs/heads/{:04}", i * 2 + 1);
                assert_eq!(refs.read(&absent), Some(Ref::Missing));
            }
            for absent in ["refs/a", "refs/z"] {
                assert_eq!(refs.read(absent), Some(Ref::Missing));
            }
            assert_eq!(refs.below("refs/heads/").unwrap().len(), count);
        }
    }

    /// As in `objects`: `FIT_COMPARE=<dir>:<dir> cargo test --release real_repositories`.
    #[test]
    #[ignore = "needs repositories"]
    fn real_repositories() {
        for dir in std::env::var("FIT_COMPARE").unwrap().split(':') {
            let (count, left, ours, theirs) = compare(Path::new(dir), &ODD);
            println!("{dir}: {count} revisions, {left} left, ours {ours:?}, libgit2 {theirs:?}");
        }
    }

    #[test]
    fn tags_lead_to_what_is_wanted() {
        let tree: Object = (ObjectType::Tree, Arc::default());
        let id = Oid::from_str(&"1".repeat(40)).unwrap();
        let none = |_| None;
        assert!(peel(id, tree.clone(), None, &none).is_some());
        assert!(peel(id, tree, Some(ObjectType::Commit), &none).is_none());
    }
}
