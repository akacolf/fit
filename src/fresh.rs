//! Filling a new working tree, where there is nothing yet to look at or to lose.
//!
//! Every file of a commit is written, so little may be done for each. The trees are read once,
//! which gives the directories, the files in the order of the index, and what the index says
//! about directories. The directories are made first. Then each thread takes a whole directory
//! at a time and makes the files relative to it, so that the system neither has to find the
//! way there for each file nor to let two threads take turns in one directory. Links come last,
//! so that nothing is ever written through one. The index is put together meanwhile.
//!
//! Whatever is not usual gives `None`, and `files` writes everything in its own way, also what
//! is there already. It then says what is wrong, too.

use crate::clone::Shared;
use crate::crash::note;
use crate::files;
use crate::filter;
use crate::git::Git;
use crate::objects::{self, Objects};
use crate::store::{self, ConfigLevel, IndexEntry, ObjectFormat, ObjectType, Oid, Repository};
use crate::sys::{self, Dir, MetadataExt, OsStrExt};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{ErrorKind, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const FILE: u32 = 0o100644;
const PROGRAM: u32 = 0o100755;
const LINK: u32 = 0o120000;
const MODULE: u32 = 0o160000;

const ID: usize = 20;
/// Ten numbers about the file, the id, and the flags.
const FIXED: usize = 40 + ID + 2;

/// Directories within each other. More of them do not fit in a path.
const DEEPEST: usize = 1000;
/// So many files of one directory are written at a time, as some have most of them.
const PART: usize = 64;

struct File {
    /// In `Plan::names`.
    path: Range<usize>,
    /// Where its own name begins there.
    name: usize,
    mode: u32,
    id: Oid,
}

struct Folder {
    path: Vec<u8>,
    id: Oid,
    /// How many files are in it and below.
    count: usize,
    /// How many directories are in it.
    folders: usize,
    /// Those directly in it, by their place in `Plan::files`.
    files: Vec<u32>,
}

#[derive(Default)]
struct Plan {
    names: Vec<u8>,
    /// In the order of the index.
    files: Vec<File>,
    /// Each after the one that it is in, as the index has them.
    folders: Vec<Folder>,
    /// Names that could lead elsewhere under some disguise.
    odd: Vec<u32>,
}

/// Whether a name can be nothing but the name of a file here. libgit2 knows the disguises of
/// `.git` on all systems, and is asked about the others.
fn is_plain(name: &[u8]) -> bool {
    let first = name.get(..4).unwrap_or(name);
    name != b"."
        && name != b".."
        && !first.eq_ignore_ascii_case(b".git")
        && name
            .iter()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'/' | b'\\' | b':' | b'~') || *b == b' ')
}

impl Plan {
    fn add(&mut self, objects: &Objects, path: Vec<u8>, id: Oid, depth: usize) -> Option<()> {
        if depth > DEEPEST {
            return None;
        }
        let (kind, content) = objects.read(id).ok()?;
        if kind != ObjectType::Tree {
            return None;
        }
        let (here, before) = (self.folders.len(), self.files.len());
        self.folders.push(Folder {
            path: path.clone(),
            id,
            count: 0,
            folders: 0,
            files: Vec::new(),
        });
        for item in objects::items(&content, ID).ok()? {
            let mut full = path.clone();
            if !full.is_empty() {
                full.push(b'/');
            }
            let name = full.len();
            full.extend(item.name);
            if item.name.contains(&b'/') {
                return None;
            }
            if item.is_dir() {
                if !is_plain(item.name) {
                    // Any file in it will do to have the name looked at.
                    self.odd.push(self.files.len() as u32);
                }
                self.folders[here].folders += 1;
                self.add(objects, full, item.id, depth + 1)?;
                continue;
            }
            // Old tools also wrote other permissions.
            if !matches!(item.mode, FILE | PROGRAM | LINK | MODULE) {
                return None;
            }
            let number = u32::try_from(self.files.len()).ok()?;
            if !is_plain(item.name) {
                self.odd.push(number);
            }
            let start = self.names.len();
            // In a tree that is not in order, the index would not be either.
            if let Some(last) = self.files.last()
                && self.names[last.path.clone()] >= full[..]
            {
                return None;
            }
            self.names.extend(&full);
            self.files.push(File {
                path: start..self.names.len(),
                name: start + name,
                mode: item.mode,
                id: item.id,
            });
            self.folders[here].files.push(number);
        }
        self.folders[here].count = self.files.len() - before;
        // Git has none, and a name in it was not looked at.
        (self.folders[here].count > 0 || depth == 0).then_some(())
    }

    fn path(&self, file: &File) -> &[u8] {
        &self.names[file.path.clone()]
    }

    fn name(&self, file: &File) -> &[u8] {
        &self.names[file.name..file.path.end]
    }

    fn entry(&self, file: &File) -> IndexEntry {
        files::new_entry(self.path(file).to_vec(), file.id, file.mode)
    }

    /// The index, but for what is noted about the files, and where each of them is in it.
    fn index(&self) -> Option<(Vec<u8>, Vec<usize>)> {
        let mut data = Vec::with_capacity(self.names.len() + self.files.len() * (FIXED + 8) + 4096);
        data.extend(b"DIRC");
        data.extend(2u32.to_be_bytes());
        data.extend(u32::try_from(self.files.len()).ok()?.to_be_bytes());
        let mut places = Vec::with_capacity(self.files.len());
        for file in &self.files {
            let (at, path) = (data.len(), self.path(file));
            places.push(at);
            data.resize(at + 40, 0);
            data[at + 24..at + 28].copy_from_slice(&file.mode.to_be_bytes());
            data.extend(file.id.as_bytes());
            data.extend((path.len().min(0x0fff) as u16).to_be_bytes());
            data.extend(path);
            // One to eight zero bytes make it a multiple of eight long.
            data.resize(at + ((FIXED + path.len() + 8) & !7), 0);
        }
        let mut trees = Vec::new();
        for folder in &self.folders {
            let name = folder.path.rsplit(|b| *b == b'/').next()?;
            trees.extend(name);
            trees.push(0);
            trees.extend(format!("{} {}\n", folder.count, folder.folders).as_bytes());
            trees.extend(folder.id.as_bytes());
        }
        data.extend(b"TREE");
        data.extend(u32::try_from(trees.len()).ok()?.to_be_bytes());
        data.extend(trees);
        Some((data, places))
    }
}

/// Which files can look different on disk than in the repository.
#[derive(Debug, PartialEq)]
pub enum Converted {
    /// Those with a name that ends like one of these.
    Ending(Vec<Vec<u8>>),
    Any,
}

impl Converted {
    pub fn has(&self, name: &[u8]) -> bool {
        match self {
            Self::Any => true,
            Self::Ending(all) => all.iter().any(|end| {
                let from = name.len().checked_sub(end.len());
                // The case may or may not count. If in doubt, libgit2 has a look.
                from.is_some_and(|from| name[from..].eq_ignore_ascii_case(end))
            }),
        }
    }

    /// Heed the lines of a file with attributes.
    pub fn add(&mut self, text: &[u8]) {
        let blank = |b: &u8| b.is_ascii_whitespace();
        let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text);
        for line in text.split(|b| *b == b'\n') {
            let mut words = line.split(blank).filter(|w| !w.is_empty());
            let Some(pattern) = words.next() else {
                continue;
            };
            // Attributes can only follow a pattern in quotes or a new name after some space, so
            // taking those apart wrongly finds more of them and never less.
            if pattern.starts_with(b"#") || !words.any(converts) {
                continue;
            }
            let end = pattern.strip_prefix(b"*").unwrap_or(pattern);
            let special =
                |b: &u8| matches!(b, b'*' | b'?' | b'[' | b']' | b'\\' | b'/' | b'"' | b'!');
            match self {
                Self::Ending(all) if !end.iter().any(special) => all.push(end.to_vec()),
                _ => *self = Self::Any,
            }
        }
    }
}

/// Whether an attribute can make a file on disk differ from the stored one. The others about
/// line endings only do so on the way in, or if the settings say so.
fn converts(attribute: &[u8]) -> bool {
    let name = attribute
        .strip_prefix(b"-")
        .or(attribute.strip_prefix(b"!"));
    let name = name.unwrap_or(attribute);
    let is = |known: &[u8]| {
        let rest = name.strip_prefix(known);
        rest.is_some_and(|rest| rest.is_empty() || rest[0] == b'=')
    };
    is(b"filter")
        || is(b"ident")
        || is(b"working-tree-encoding")
        || is(b"crlf")
        || name.eq_ignore_ascii_case(b"eol=crlf")
}

/// The files with attributes that are for a whole repository, or for all of them. `None` if that
/// cannot be told.
pub fn rules_everywhere(repo: &Repository) -> Option<Vec<PathBuf>> {
    let mut places = vec![repo.commondir().join("info/attributes")];
    places.extend(repo.config().ok()?.get_path("core.attributesfile"));
    for (level, name) in [
        (ConfigLevel::System, "gitattributes"),
        (ConfigLevel::XDG, "attributes"),
    ] {
        let dirs = store::places(level).ok()?;
        places.extend(dirs.into_iter().map(|dir| dir.join(name)));
    }
    Some(places)
}

/// Which files the settings convert, and the rules that are not in the working tree. `None` if
/// that cannot be told.
pub fn converted_everywhere(repo: &Repository) -> Option<Converted> {
    let mut all = Converted::Ending(Vec::new());
    let config = repo.config().ok()?;
    let is = |key: &str, wanted: &dyn Fn(&str) -> bool| {
        config
            .get_string(key)
            .is_ok_and(|value| wanted(&value.to_lowercase()))
    };
    if is("core.autocrlf", &|v| {
        crate::rules::parse_bool(v) == Some(true)
    }) || is("core.eol", &|v| v == "crlf")
    {
        return Some(Converted::Any);
    }
    for place in rules_everywhere(repo)? {
        match fs::read(place) {
            Ok(text) => all.add(&text),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(_) => return Some(Converted::Any),
        }
    }
    Some(all)
}

/// Look at all that libgit2 would, but only once.
fn converted(repo: &Repository, objects: &Objects, plan: &Plan) -> Option<Converted> {
    let mut all = converted_everywhere(repo)?;
    for file in plan.files.iter().filter(|f| is_rules(plan.name(f))) {
        match objects.read(file.id) {
            Ok((ObjectType::Blob, text)) if file.mode != LINK => all.add(&text),
            _ => return Some(Converted::Any),
        }
    }
    Some(all)
}

fn is_rules(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b".gitattributes")
}

/// What an index notes about a file, in its order.
type Numbers = [u32; 10];

pub fn numbers(mode: u32, meta: &Metadata) -> Numbers {
    [
        meta.ctime() as u32,
        meta.ctime_nsec() as u32,
        meta.mtime() as u32,
        meta.mtime_nsec() as u32,
        files::device(meta),
        meta.ino() as u32,
        mode,
        meta.uid(),
        meta.gid(),
        meta.len() as u32,
    ]
}

/// What the threads share.
struct Work<'a> {
    top: &'a Path,
    plan: &'a Plan,
    objects: &'a Objects,
    converted: &'a Converted,
    shared: Option<&'a Shared>,
}

impl Work<'_> {
    /// Write these files, all in one directory.
    fn write(
        &self,
        folder: &Folder,
        files: &[u32],
        repo: &mut Option<Repository>,
        done: &mut Vec<(u32, Numbers)>,
    ) -> Option<()> {
        let mut dir = Dir::open_real(&self.top.join(OsStr::from_bytes(&folder.path))).ok()?;
        for number in files {
            let file = &self.plan.files[*number as usize];
            let name = self.plan.name(file);
            let full = || self.top.join(OsStr::from_bytes(self.plan.path(file)));
            if let Some(shared) = self.shared
                && let Some(meta) = shared.make(&self.plan.entry(file), &full())
            {
                done.push((*number, numbers(file.mode, &meta)));
                continue;
            }
            let (kind, content) = self.objects.read(file.id).ok()?;
            if kind != ObjectType::Blob {
                return None;
            }
            // Before the file is made, as a filter can fail.
            let mut changed = None;
            if self.converted.has(name) {
                if repo.is_none() {
                    *repo = Some(Git::at(self.top).open().ok()?);
                }
                let path = Path::new(OsStr::from_bytes(self.plan.path(file)));
                changed = filter::smudge(repo.as_ref()?, path, file.id, &content).ok()?;
            }
            let mut new = dir.create(name, file.mode == PROGRAM).ok()?;
            new.write_all(changed.as_ref().unwrap_or(&content)).ok()?;
            done.push((*number, numbers(file.mode, &new.metadata().ok()?)));
        }
        Some(())
    }
}

/// What is stored in a repository. `None` if only libgit2 knows where that is, or its form.
pub fn objects_of(repo: &Repository) -> Option<Objects> {
    let moved = ["GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"];
    if repo.object_format() != ObjectFormat::Sha1
        || moved.iter().any(|name| std::env::var_os(name).is_some())
        || crate::access::scratch_objects().is_some()
    {
        return None;
    }
    let dir = repo.commondir().join("objects");
    Some(Objects::at(&dir, ObjectFormat::Sha1))
}

/// Fill the empty working tree at `top` with the files of `commit`, but for those that `known`
/// says are there, and write its index. `None` if that did not work, or not in all parts.
pub fn fill(
    repo: &Repository,
    top: &Path,
    commit: Oid,
    known: &[IndexEntry],
    shared: Option<&Shared>,
    workers: usize,
    few: usize,
) -> Option<()> {
    let objects = objects_of(repo)?;
    let index = repo.path().join("index");
    if fs::symlink_metadata(&index).is_ok() {
        return None;
    }
    let mut plan = Plan::default();
    plan.add(
        &objects,
        Vec::new(),
        repo.find_commit(commit).ok()?.tree_id(),
        0,
    )?;
    let odd = plan.odd.iter().filter_map(|n| plan.files.get(*n as usize));
    let odd: Vec<_> = odd.map(|file| plan.entry(file)).collect();
    files::check_names(repo, odd.iter()).ok()?;
    let converted = converted(repo, &objects, &plan)?;

    let mut noted: Vec<Option<Numbers>> = vec![None; plan.files.len()];
    if !known.is_empty() {
        let known: HashMap<&[u8], &IndexEntry> =
            known.iter().map(|e| (e.path.as_slice(), e)).collect();
        for (file, noted) in plan.files.iter().zip(&mut noted) {
            if let Some(entry) = known.get(plan.path(file)) {
                *noted = Some(numbers_in(entry));
            }
        }
    }
    for folder in &plan.folders[1..] {
        let path = top.join(OsStr::from_bytes(&folder.path));
        match fs::create_dir(&path) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists && !known.is_empty() => {
                fs::symlink_metadata(&path).ok().filter(Metadata::is_dir)?;
            }
            other => other.ok()?,
        }
    }

    let work = Work {
        top,
        plan: &plan,
        objects: &objects,
        converted: &converted,
        shared,
    };
    // The rules say how others are to be written, so they come first.
    let mut done = Vec::new();
    let (mut parts, mut last, mut count) = (Vec::new(), Vec::new(), 0);
    for folder in &plan.folders {
        let mut plain = Vec::with_capacity(folder.files.len());
        for number in &folder.files {
            let file = &plan.files[*number as usize];
            if noted[*number as usize].is_some() {
                continue;
            }
            if matches!(file.mode, LINK | MODULE) {
                last.push(*number);
            } else if is_rules(plan.name(file)) {
                work.write(folder, &[*number], &mut None, &mut done)?;
            } else {
                plain.push(*number);
            }
        }
        count += plain.len();
        parts.extend(plain.chunks(PART).map(|part| (folder, part.to_vec())));
    }

    let threads = workers.min(count);
    let (mut data, places) = if threads <= 1 || count < few {
        let mut repo = None;
        for (folder, files) in &parts {
            work.write(folder, files, &mut repo, &mut done)?;
        }
        plan.index()?
    } else {
        note(format_args!("writers {threads}"));
        let (next, failed) = (AtomicUsize::new(0), AtomicBool::new(false));
        let all = Mutex::new(&mut done);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    let (mut mine, mut repo) = (Vec::new(), None);
                    while !failed.load(Ordering::Relaxed)
                        && let Some((folder, files)) =
                            parts.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        if work.write(folder, files, &mut repo, &mut mine).is_none() {
                            failed.store(true, Ordering::Relaxed);
                        }
                    }
                    all.lock().unwrap_or_else(|e| e.into_inner()).extend(mine);
                });
            }
            plan.index()
        })
        .filter(|_| !failed.load(Ordering::Relaxed))?
    };
    for number in last {
        let file = &plan.files[number as usize];
        let full = top.join(OsStr::from_bytes(plan.path(file)));
        if file.mode == MODULE {
            fs::create_dir(&full).ok()?;
            let mut nothing = [0; 10];
            nothing[6] = MODULE;
            done.push((number, nothing));
            continue;
        }
        let (kind, target) = objects.read(file.id).ok()?;
        if kind != ObjectType::Blob {
            return None;
        }
        sys::symlink(&target, &full).ok()?;
        let meta = fs::symlink_metadata(&full).ok()?;
        done.push((number, numbers(LINK, &meta)));
    }
    if shared.is_some_and(Shared::works) {
        note("files share blocks");
    }

    for (number, numbers) in done {
        noted[number as usize] = Some(numbers);
    }
    for (noted, at) in noted.into_iter().zip(places) {
        for (i, number) in noted?.into_iter().enumerate() {
            data[at + 4 * i..at + 4 * i + 4].copy_from_slice(&number.to_be_bytes());
        }
    }
    let sum = Sha1::digest(&data);
    data.extend_from_slice(&sum);
    put(&index, &data)
}

/// What an entry of libgit2 has noted.
fn numbers_in(entry: &IndexEntry) -> Numbers {
    [
        entry.ctime.seconds() as u32,
        entry.ctime.nanoseconds(),
        entry.mtime.seconds() as u32,
        entry.mtime.nanoseconds(),
        entry.dev,
        entry.ino,
        entry.mode,
        entry.uid,
        entry.gid,
        entry.file_size,
    ]
}

/// Write an index that is not there yet, under the lock that git also takes.
fn put(index: &Path, data: &[u8]) -> Option<()> {
    let lock: PathBuf = index.with_extension("lock");
    let mut options = OpenOptions::new();
    let mut file = options.write(true).create_new(true).open(&lock).ok()?;
    let written = file.write_all(data).and_then(|()| {
        drop(file);
        fs::rename(&lock, index)
    });
    if written.is_err() {
        let _ = fs::remove_file(&lock);
    }
    written.ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    fn git_with(dir: &Path, args: &[&str], input: &[u8]) -> String {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false", "-c", "core.protectNTFS=false"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim_end().into()
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        git_with(dir, args, b"")
    }

    /// A repository, and an empty working tree of it that git made.
    fn sample(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("main");
        fs::create_dir(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        for (name, content) in files {
            let file = dir.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, content).unwrap();
        }
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "one", "--allow-empty"]);
        (tmp, dir)
    }

    fn empty_tree(dir: &Path, name: &str) -> (PathBuf, Repository) {
        let new = dir.with_file_name(name);
        git(
            dir,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                "--no-checkout",
                new.to_str().unwrap(),
            ],
        );
        let repo = Repository::open(&new).unwrap();
        (new, repo)
    }

    fn head(dir: &Path) -> Oid {
        Oid::from_str(&git(dir, &["rev-parse", "HEAD"])).unwrap()
    }

    /// Git has to find what it would have written itself, in the files and in the index.
    fn same_as_git(dir: &Path, workers: usize) {
        let (new, repo) = empty_tree(dir, &format!("new{workers}"));
        fill(&repo, &new, head(dir), &[], None, workers, 2).unwrap();
        // Before anything that would refresh the index.
        assert_eq!(git(&new, &["diff-files"]), "");
        assert_eq!(
            git(&new, &["write-tree"]),
            git(dir, &["rev-parse", "HEAD^{tree}"])
        );
        assert_eq!(git(&new, &["status", "--porcelain"]), "");
        assert_eq!(
            git(&new, &["ls-files", "-s"]),
            git(dir, &["ls-files", "-s"])
        );
        let old = dir.with_file_name(format!("old{workers}"));
        git(
            dir,
            &["worktree", "add", "-q", "--detach", old.to_str().unwrap()],
        );
        for name in git(dir, &["ls-files", "-z"])
            .split('\0')
            .filter(|n| !n.is_empty())
        {
            let (a, b) = (old.join(name), new.join(name));
            let (one, two) = (a.symlink_metadata().unwrap(), b.symlink_metadata().unwrap());
            assert_eq!(one.mode(), two.mode(), "{name}");
            if one.is_symlink() {
                assert_eq!(
                    fs::read_link(a).unwrap(),
                    fs::read_link(b).unwrap(),
                    "{name}"
                );
            } else if one.is_file() {
                assert_eq!(fs::read(a).unwrap(), fs::read(b).unwrap(), "{name}");
            }
        }
        git(&new, &["fsck", "--strict"]);
    }

    #[test]
    fn a_new_tree_is_as_git_makes_it() {
        let long = format!(
            "{}/{}/{}",
            "x".repeat(200),
            "y".repeat(200),
            "z".repeat(200)
        );
        let deep = [&long[..], &long, &long, &long, &long, &long, &long].join("/");
        // Names whose order depends on whether the slash counts, and some that have to be asked
        // about. The longest does not fit in the flags of an index.
        let mut files = vec![
            ("a", "a\n"),
            ("d/b", ""),
            ("d/e/f", "f"),
            ("d-x/y", "y"),
            ("d.txt", "t"),
            ("d0", "0"),
            ("z/z/z/z", "z"),
            (".gitignore", "*.o\n"),
            ("d/.gitkeep", ""),
            ("caf\u{e9}", "c"),
            ("with space", "s"),
            ("til~de", "~"),
            ("run.sh", "#!/bin/sh\n"),
        ];
        // More than macOS takes.
        if cfg!(target_os = "linux") {
            files.push((&deep[..deep.len().min(3900)], "deep"));
        }
        let (_tmp, dir) = sample(&files);
        for i in 0..200 {
            fs::write(dir.join(format!("d/e/{i}")), format!("{i}\n")).unwrap();
        }
        sys::symlink(b"../a", &dir.join("d/link")).unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["update-index", "--chmod=+x", "run.sh"]);
        let one = git(&dir, &["rev-parse", "HEAD"]);
        git(
            &dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{one},sub"),
            ],
        );
        git(&dir, &["commit", "-qm", "two"]);
        same_as_git(&dir, 1);
        same_as_git(&dir, 4);
        // The same from a pack with deltas.
        git(&dir, &["repack", "-adfq"]);
        same_as_git(&dir, 3);
    }

    #[test]
    fn an_empty_commit_gives_an_empty_tree() {
        let (_tmp, dir) = sample(&[]);
        same_as_git(&dir, 2);
    }

    #[test]
    fn attributes_are_heeded() {
        let (_tmp, dir) = sample(&[
            (
                ".gitattributes",
                "* text=auto\n*.bat eol=crlf\n*.id ident\nb.bat ident\n",
            ),
            ("a.bat", "one\ntwo\n"),
            ("a.id", "$Id$ $Id$\n$Idea costs 5$\n$Id: a.c 1.2 me $\n"),
            ("b.bat", "$Id$\n\0"),
            ("a.txt", "one\ntwo\n"),
            ("d/b.sh", "x\n"),
            ("d/.gitattributes", "*.txt -text\nup filter=up\n"),
            ("d/a.bat", "x\n"),
            ("d/up", "x\n"),
            ("e/f.txt", "f\n"),
        ]);
        git(&dir, &["config", "filter.up.smudge", "tr x X"]);
        git(&dir, &["config", "filter.up.clean", "tr X x"]);
        same_as_git(&dir, 1);
        same_as_git(&dir, 4);
        git(&dir, &["config", "core.autocrlf", "true"]);
        same_as_git(&dir, 2);
    }

    #[test]
    fn only_some_attributes_change_what_is_written() {
        let read = |text: &str| {
            let mut all = Converted::Ending(Vec::new());
            all.add(text.as_bytes());
            all
        };
        let none = Converted::Ending(Vec::new());
        assert_eq!(read(""), none);
        assert_eq!(
            read("* text=auto\n*.png binary\n*.lock -diff merge=ours\n"),
            none
        );
        assert_eq!(read("# *.x filter=lfs\n\n*.sh eol=lf\r\n"), none);
        let some = read("\u{feff}*.bat eol=crlf\r\nMakefile ident\n");
        assert!(some.has(b"x.BAT") && some.has(b"Makefile") && !some.has(b"x.txt"));
        assert!(read("* filter=x").has(b"any"));
        for text in [
            "[attr]big filter=lfs",
            "\"a b\" ident",
            "d/* eol=crlf",
            "*.[ch] working-tree-encoding=x",
            "a\\ b crlf",
        ] {
            assert_eq!(read(text), Converted::Any, "{text}");
        }
    }

    /// What a commit made on purpose can have.
    #[test]
    fn dangerous_trees_are_left_alone() {
        let (_tmp, dir) = sample(&[("a", "a")]);
        let blob = git(&dir, &["rev-parse", "HEAD:a"]);
        let make = |lines: &str| git_with(&dir, &["mktree"], lines.as_bytes());
        let inner = make(&format!("100644 blob {blob}\tx\n"));
        let bad = [
            make(&format!("040000 tree {inner}\t.git\n")),
            make(&format!("040000 tree {inner}\t..\n")),
            make(&format!("040000 tree {inner}\t.GIT\n")),
            make(&format!("040000 tree {inner}\t.git\u{200c}\n")),
            make(&format!("100644 blob {blob}\tx\n120000 blob {blob}\tx\n")),
            // A link, and a directory of the same name to write through it.
            make(&format!("120000 blob {blob}\td\n040000 tree {inner}\td\n")),
        ];
        for (i, tree) in bad.iter().enumerate() {
            let commit = git(&dir, &["commit-tree", "-m", "bad", tree]);
            let (new, repo) = empty_tree(&dir, &format!("bad{i}"));
            let link = fs::read(new.join(".git")).unwrap();
            let id = Oid::from_str(&commit).unwrap();
            // The protection of names can be a matter of the system, but never this one.
            let done = fill(&repo, &new, id, &[], None, 1, 2);
            if i != 3 {
                assert!(done.is_none(), "{i}");
            }
            assert!(!new.with_file_name("x").exists());
            assert_eq!(fs::read(new.join(".git")).unwrap(), link);
        }
    }
}
