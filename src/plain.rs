//! Whether files look on disk as they are stored, and what else the ways without libgit2 share.

use crate::files;
use crate::objects::Objects;
use crate::store::{self, ConfigLevel, ObjectFormat, Repository};
use crate::sys::MetadataExt;
use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::path::PathBuf;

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

/// What an index notes about a file, in its order.
pub type Numbers = [u32; 10];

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
