//! Names of files as text, also of those that are not UTF-8.
//!
//! Messages and JSON can only hold text, and whoever reads a name there has to be able to
//! give it back to us. So a name that is not UTF-8 is written in quotes, as git does it:
//! `"caf\351.txt"`. Everywhere in fit, a name in a `String` is one of these.

use crate::sys::{OsStrExt, OsStringExt};
use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

/// `1 file`, or `2 files`.
pub fn count(number: impl Into<u64>, of_what: &str) -> String {
    match number.into() {
        1 => format!("1 {of_what}"),
        number => format!("{number} {of_what}s"),
    }
}

/// A name as text.
pub fn shown(name: &[u8]) -> String {
    match std::str::from_utf8(name) {
        // One that looks like it was in quotes already would be taken for another.
        Ok(text) if unquoted(text).is_none() => text.to_string(),
        _ => quoted(name),
    }
}

/// The name that a text stands for.
pub fn bytes(text: &str) -> Cow<'_, [u8]> {
    unquoted(text).map_or(Cow::Borrowed(text.as_bytes()), Cow::Owned)
}

pub fn path(text: &str) -> PathBuf {
    OsString::from_vec(bytes(text).into_owned()).into()
}

fn quoted(name: &[u8]) -> String {
    let mut text = String::from("\"");
    for chunk in name.utf8_chunks() {
        for c in chunk.valid().chars() {
            if matches!(c, '"' | '\\') {
                text.push('\\');
            }
            text.push(c);
        }
        for byte in chunk.invalid() {
            text += &format!("\\{byte:03o}");
        }
    }
    text + "\""
}

/// Only what `shown` can have put in quotes: other names can begin and end with them too.
fn unquoted(text: &str) -> Option<Vec<u8>> {
    let inner = text.strip_prefix('"')?.strip_suffix('"')?.as_bytes();
    let mut name = Vec::with_capacity(inner.len());
    let mut rest = inner.iter().copied();
    while let Some(byte) = rest.next() {
        name.push(match byte {
            b'"' => return None,
            b'\\' => match rest.next()? {
                c @ (b'"' | b'\\') => c,
                b'n' => b'\n',
                b't' => b'\t',
                a @ b'0'..=b'3' => {
                    let mut digit = || rest.next().filter(|c| (b'0'..=b'7').contains(c));
                    let (b, c) = (digit()?, digit()?);
                    (a - b'0') << 6 | (b - b'0') << 3 | (c - b'0')
                }
                _ => return None,
            },
            other => other,
        });
    }
    let needed = std::str::from_utf8(&name).map_or(true, |text| unquoted(text).is_some());
    needed.then_some(name)
}

/// Read a name from the command line. In `<commit>:<name>` and `<name>:<line>`, only the
/// part that is a name is put in quotes.
fn typed(given: &OsStr) -> String {
    let given = given.as_bytes();
    if let Ok(text) = std::str::from_utf8(given) {
        // One in quotes came from us, and has backslashes that mean something else.
        if text.contains('"') {
            return text.to_string();
        }
        return String::from_utf8_lossy(&crate::sys::with_slashes(given)).into_owned();
    }
    let colon = given.iter().position(|b| *b == b':');
    if let Some((before, after)) = colon.map(|i| given.split_at(i + 1))
        && let Ok(commit) = std::str::from_utf8(before)
    {
        return format!("{commit}{}", quoted(after));
    }
    let last = given.iter().rposition(|b| *b == b':');
    if let Some((before, after)) = last.map(|i| given.split_at(i))
        && let Ok(line) = std::str::from_utf8(after)
    {
        return format!("{}{line}", quoted(before));
    }
    quoted(given)
}

/// For arguments that are names, which need not be UTF-8.
#[derive(Clone)]
pub struct Name;

impl clap::builder::TypedValueParser for Name {
    type Value = String;

    fn parse_ref(
        &self,
        _: &clap::Command,
        _: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<String, clap::Error> {
        Ok(typed(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_name_can_be_read_back() {
        let pieces: [&[u8]; 9] = [
            b"a",
            b"\"",
            b"\\",
            b"351",
            b"\xe9",
            "é".as_bytes(),
            b"\n",
            b" ",
            b"n",
        ];
        let mut names = vec![Vec::new()];
        let mut from = 0;
        for _ in 0..5 {
            let to = names.len();
            for i in from..to {
                for piece in pieces {
                    names.push([&names[i], piece].concat());
                }
            }
            from = to;
        }
        let mut texts = std::collections::HashSet::new();
        for name in &names {
            let text = shown(name);
            assert_eq!(&*bytes(&text), name, "{text}");
            assert!(texts.insert(text));
        }
    }

    #[test]
    fn names_are_quoted_only_if_they_have_to_be() {
        for name in ["a b", "é", "\"a\"", "a\\351", "\"a\\n\"", "new\nline"] {
            assert_eq!(shown(name.as_bytes()), name);
        }
        assert_eq!(shown(b"caf\xe9 \"x\""), "\"caf\\351 \\\"x\\\"\"");
        assert_eq!(shown(b"\"\\351\""), "\"\\\"\\\\351\\\"\"");
    }

    #[cfg(unix)]
    #[test]
    fn names_can_be_typed_as_they_are() {
        let read = |text: &[u8]| typed(OsStr::from_bytes(text));
        assert_eq!(read(b"a:b"), "a:b");
        assert_eq!(read(b"\xe9"), "\"\\351\"");
        assert_eq!(read(b"HEAD:d/\xe9"), "HEAD:\"d/\\351\"");
        assert_eq!(read(b"\xe9:12"), "\"\\351\":12");
    }
}
