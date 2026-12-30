//! Finding commits: which ones there are, by whom, about what and when.

use crate::error::{Error, Result};
use crate::git::{has, oid, pathspecs};
use crate::names;
use crate::needles::needles;
use crate::store::{self, Commit, DiffOptions, Oid, Repository, Tree};
use crate::sys;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};
use std::path::Path;

pub struct Wanted {
    pub limit: usize,
    pub paths: Vec<String>,
    pub author: Option<String>,
    pub grep: Option<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
}

/// The commits of a range such as `v1..main`, newest first.
pub fn find(repo: &Repository, range: &str, wanted: &Wanted) -> Result<Vec<Oid>> {
    let author = wanted.author.as_deref().map(Pattern::new).transpose()?;
    let grep = wanted.grep.as_deref().map(Pattern::new).transpose()?;
    let fits = |commit: &Commit| {
        let time = commit.time().seconds();
        let who = commit.author();
        wanted.since.is_none_or(|t| time >= t)
            && wanted.until.is_none_or(|t| time <= t)
            && author
                .as_ref()
                .is_none_or(|p| p.matches(crate::git::shown(&who).as_bytes()))
            && grep.as_ref().is_none_or(|p| {
                let message = commit.message_bytes();
                message.split(|b| *b == b'\n').any(|line| p.matches(line))
            })
    };
    let mut walk = repo.revwalk()?;
    start(repo, &mut walk, range)?;
    let mut found = Vec::new();
    if wanted.limit == 0 {
        return Ok(found);
    }
    if wanted.paths.is_empty() {
        for id in walk {
            let commit = repo.find_commit(id?)?;
            if fits(&commit) {
                found.push(commit.id());
                if found.len() == wanted.limit {
                    break;
                }
            }
        }
        return Ok(found);
    }

    // Like git, follow only the parent that has the same files, if there is one: the
    // other side of a merge then had no part in what they are now.
    let (tips, hidden) = ends(repo, range)?;
    // Decided once, or a path would mean something else before it was there.
    let trees = tips.iter().map(|id| repo.find_commit(*id)?.tree());
    let trees: Vec<Tree> = trees.collect::<std::result::Result<_, _>>()?;
    let is_there = |path: &Path| trees.iter().any(|tree| has(tree, path));
    let is_pattern = |p: &String| {
        (p.contains(['*', '?', '[']) || p.starts_with(':')) && !is_there(&names::path(plain(p)))
    };
    let patterns = match wanted.paths.iter().any(is_pattern) {
        true => pathspecs(&wanted.paths, is_there),
        false => Vec::new(),
    };
    let touched =
        |from: Option<&Tree>, to: &Tree| touched(repo, from, to, &wanted.paths, &patterns);
    let hidden: HashSet<Oid> = if hidden.is_empty() {
        HashSet::new()
    } else {
        let mut walk = repo.revwalk()?;
        for id in hidden {
            walk.push(id)?;
        }
        walk.collect::<std::result::Result<_, _>>()?
    };
    let mut seen = HashSet::new();
    let mut next = BinaryHeap::new();
    let mut order = 0u64;
    let mut add = |id: Oid, next: &mut BinaryHeap<_>| -> Result<()> {
        if !hidden.contains(&id) && seen.insert(id) {
            order += 1;
            next.push((repo.find_commit(id)?.time().seconds(), Reverse(order), id));
        }
        Ok(())
    };
    for id in tips {
        add(id, &mut next)?;
    }
    while let Some((_, _, id)) = next.pop() {
        let commit = repo.find_commit(id)?;
        let tree = commit.tree()?;
        // A parent can be missing, at the end of a shallow clone.
        let parents: Vec<Commit> = commit.parents().collect();
        let mut same = None;
        for parent in &parents {
            if !touched(Some(&parent.tree()?), &tree)? {
                same = Some(parent.id());
                break;
            }
        }
        if let Some(parent) = same {
            add(parent, &mut next)?;
            continue;
        }
        for parent in &parents {
            add(parent.id(), &mut next)?;
        }
        if (!parents.is_empty() || touched(None, &tree)?) && fits(&commit) {
            found.push(id);
            if found.len() == wanted.limit {
                break;
            }
        }
    }
    Ok(found)
}

/// How many commits to look at for a file that is gone. This is for a hint only.
const BACK: usize = 5000;

/// The newest commit up to `from` that still had this path.
pub fn last_with(repo: &Repository, from: &str, path: &str) -> Result<Option<String>> {
    let mut walk = repo.revwalk()?;
    walk.push(oid(from)?)?;
    let path = names::path(plain(path));
    for id in walk.take(BACK) {
        let id = id?;
        if repo.find_commit(id)?.tree()?.get_path(&path).is_ok() {
            return Ok(Some(id.to_string()));
        }
    }
    Ok(None)
}

/// A path without what does not matter around it.
fn plain(path: &str) -> &str {
    path.trim_start_matches("./").trim_end_matches('/')
}

/// Whether anything at `paths` differs. Comparing the ids of just these is much faster
/// than comparing all files. That needs `patterns`, if some of the paths are any.
fn touched(
    repo: &Repository,
    from: Option<&Tree>,
    to: &Tree,
    paths: &[String],
    patterns: &[Vec<u8>],
) -> Result<bool> {
    if !patterns.is_empty() {
        let mut options = DiffOptions::new();
        for path in patterns {
            options.pathspec(path.as_slice())?;
        }
        let diff = repo.diff_tree_to_tree(from, Some(to), Some(&mut options))?;
        return Ok(diff.deltas().len() > 0);
    }
    let at = |tree: &Tree, path: &str| {
        let path = plain(path);
        if path.is_empty() || path == "." {
            return Some((tree.id(), 0));
        }
        let entry = tree.get_path(&names::path(path)).ok()?;
        Some((entry.id(), entry.filemode()))
    };
    Ok(paths
        .iter()
        .any(|path| from.and_then(|tree| at(tree, path)) != at(to, path)))
}

fn resolve(repo: &Repository, rev: &str) -> Result<Oid> {
    let rev = if rev.is_empty() { "HEAD" } else { rev };
    repo.revparse_single(rev)
        .and_then(|o| o.peel_to_commit())
        .map(|c| c.id())
        .map_err(|_| Error::new("unknown_revision", format!("no such commit: {rev}")))
}

/// Where to start, and what is left out along with all before it.
fn ends(repo: &Repository, range: &str) -> Result<(Vec<Oid>, Vec<Oid>)> {
    // A search such as `:/a..b` is not a range.
    if range.starts_with(":/") {
        return Ok((vec![resolve(repo, range)?], Vec::new()));
    }
    if let Some((one, two)) = range.split_once("...") {
        let (one, two) = (resolve(repo, one)?, resolve(repo, two)?);
        let shared = repo.merge_bases(one, two).map(|all| all.to_vec());
        return Ok((vec![one, two], shared.unwrap_or_default()));
    }
    if let Some((from, to)) = range.split_once("..") {
        return Ok((vec![resolve(repo, to)?], vec![resolve(repo, from)?]));
    }
    Ok((vec![resolve(repo, range)?], Vec::new()))
}

fn start(repo: &Repository, walk: &mut store::Revwalk, range: &str) -> Result<()> {
    let (tips, hidden) = ends(repo, range)?;
    for id in tips {
        walk.push(id)?;
    }
    for id in hidden {
        walk.hide(id)?;
    }
    Ok(())
}

/// What a commit is, without its changes.
pub fn describe(repo: &Repository, id: &str) -> Result<serde_json::Value> {
    let commit = repo.find_commit(oid(id)?)?;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let (author, committer) = (commit.author(), commit.committer());
    let person = |who: &store::Signature| serde_json::json!({ "name": text(who.name_bytes()), "email": text(who.email_bytes()) });
    let parents: Vec<String> = commit.parent_ids().map(|id| id.to_string()).collect();
    Ok(serde_json::json!({
        "id": id,
        "parents": parents,
        "author": person(&author),
        "committer": person(&committer),
        "authored_unix": author.when().seconds(),
        "committed_unix": commit.time().seconds(),
        "message": text(commit.message_bytes()).trim_end(),
    }))
}

/// A regular expression as `grep` and git take them.
pub struct Pattern {
    regex: sys::Regex,
    /// A line has to have one of these to match, unless there are none.
    needles: Vec<Vec<u8>>,
}

impl Pattern {
    pub fn new(text: &str) -> Result<Self> {
        Self::compile(text, false, false)
    }

    /// As `grep -E` takes them, where `|`, `+` and `()` need no backslash.
    pub fn extended(text: &str, ignore_case: bool) -> Result<Self> {
        let mut pattern = Self::compile(text, true, ignore_case)?;
        if !ignore_case {
            pattern.needles = needles(text).unwrap_or_default();
        }
        Ok(pattern)
    }

    /// `extended`, but every line is left to the regular expression.
    #[cfg(test)]
    pub fn without_needles(text: &str) -> Result<Self> {
        Self::compile(text, true, false)
    }

    fn compile(text: &str, extended: bool, ignore_case: bool) -> Result<Self> {
        let bad = |why: &str| Error::new("bad_arguments", format!("'{text}' {why}"));
        if text.contains('\0') {
            return Err(bad("contains a zero byte"));
        }
        let regex = sys::Regex::new(text, extended, ignore_case);
        regex
            .map(|regex| Self {
                regex,
                needles: Vec::new(),
            })
            .ok_or_else(|| bad("is not a regular expression"))
    }

    /// `false` only if no line of `text` can match, which is much faster to see at once than
    /// line by line.
    pub fn may_match(&self, text: &[u8]) -> bool {
        self.needles.is_empty() || self.needles.iter().any(|n| sys::contains(text, n))
    }

    pub fn matches(&self, line: &[u8]) -> bool {
        // One with a zero byte is binary.
        self.may_match(line) && !line.contains(&0) && self.regex.matches(line)
    }
}

/// Read a date: `2026-01-31`, with a time and a zone if wanted, `@<seconds>`,
/// `yesterday`, or an age such as `2 weeks ago` or `3d`.
pub fn date(text: &str, now: i64) -> Result<i64> {
    parse_date(text.trim(), now).ok_or_else(|| {
        Error::new(
            "bad_arguments",
            format!(
                "'{text}' is not a date; write 2026-01-31, 2026-01-31T12:00:00Z, yesterday or \
                 '2 weeks ago'"
            ),
        )
    })
}

fn parse_date(text: &str, now: i64) -> Option<i64> {
    if let Some(seconds) = text.strip_prefix('@') {
        return seconds.parse().ok();
    }
    match text {
        "now" => return Some(now),
        "today" | "midnight" => return Some(local(broken_down(now), Some((0, 0, 0)))),
        "yesterday" => return Some(now - 86_400),
        _ => {}
    }
    if text.as_bytes().get(4) == Some(&b'-') {
        return absolute(text);
    }
    age(text, now)
}

fn age(text: &str, now: i64) -> Option<i64> {
    // Git also takes `2.weeks.ago`.
    let text = text.to_lowercase().replace(['.', '_'], " ");
    let text = text.strip_suffix(" ago").unwrap_or(&text).trim();
    let digits = text.find(|c: char| !c.is_ascii_digit())?;
    let (count, unit) = text.split_at(digits);
    let count: i64 = match count {
        "" => return None,
        n => n.parse().ok()?,
    };
    let unit = unit.trim();
    let seconds = match unit
        .strip_suffix('s')
        .filter(|u| !u.is_empty())
        .unwrap_or(unit)
    {
        "s" | "sec" | "second" => 1,
        "min" | "minute" => 60,
        "h" | "hour" => 3600,
        "d" | "day" => 86_400,
        "w" | "week" => 7 * 86_400,
        "month" | "y" | "year" => {
            let mut then = broken_down(now);
            let months = if unit.starts_with('m') {
                count
            } else {
                count.checked_mul(12)?
            };
            then.tm_mon -= i32::try_from(months).ok()?;
            return Some(local(then, None));
        }
        _ => return None,
    };
    now.checked_sub(count.checked_mul(seconds)?)
}

fn absolute(text: &str) -> Option<i64> {
    let (day, rest) = text.split_at_checked(10)?;
    let mut parts = day.split('-').map(|n| n.parse::<i32>().ok());
    let (year, month, day) = (parts.next()??, parts.next()??, parts.next()??);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let rest = rest.trim_start_matches(['T', ' ']);
    let split = rest.find(['Z', '+', '-', ' ']).unwrap_or(rest.len());
    let (clock, zone) = (&rest[..split], rest[split..].trim());
    let mut numbers = clock
        .split(':')
        .filter(|n| !n.is_empty())
        .map(|n| n.split('.').next().and_then(|n| n.parse::<i32>().ok()));
    let mut number = || numbers.next().unwrap_or(Some(0));
    let time = (number()?, number()?, number()?);
    // SAFETY: a time of all zeros is a valid value.
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    (parts.tm_year, parts.tm_mon, parts.tm_mday) = (year - 1900, month - 1, day);
    if zone.is_empty() {
        return Some(local(parts, Some(time)));
    }
    (parts.tm_hour, parts.tm_min, parts.tm_sec) = time;
    let shift = match zone {
        "Z" => 0,
        zone => {
            let (sign, digits) = match zone.strip_prefix('-') {
                Some(digits) => (-1, digits),
                None => (1, zone.strip_prefix('+')?),
            };
            let digits: String = digits.chars().filter(|c| *c != ':').collect();
            let n: i64 = digits.parse().ok().filter(|_| digits.len() == 4)?;
            sign * (n / 100 * 60 + n % 100) * 60
        }
    };
    Some(sys::from_utc(&mut parts) - shift)
}

fn broken_down(time: i64) -> libc::tm {
    sys::to_local(time)
}

fn local(mut parts: libc::tm, clock: Option<(i32, i32, i32)>) -> i64 {
    if let Some(clock) = clock {
        (parts.tm_hour, parts.tm_min, parts.tm_sec) = clock;
    }
    parts.tm_isdst = -1; // find out
    sys::from_local(&mut parts)
}

#[cfg(test)]
mod tests {
    use super::{Pattern, date};

    #[test]
    fn dates_can_be_written_in_many_ways() {
        let now = 1_800_000_000;
        let read = |text: &str| date(text, now).ok();
        for (text, time) in [
            ("@12", 12),
            ("now", now),
            ("yesterday", now - 86_400),
            ("2 weeks ago", now - 14 * 86_400),
            ("2.weeks.ago", now - 14 * 86_400),
            ("1 day", now - 86_400),
            ("90s", now - 90),
            ("3 hours ago", now - 10_800),
            ("1970-01-02T00:00:00Z", 86_400),
            ("1970-01-01 02:00:00 +0200", 0),
            ("1970-01-01T00:00:00.123-01:00", 3600),
        ] {
            assert_eq!(read(text), Some(time), "{text}");
        }
        // These depend on the time zone.
        assert!((read("1970-01-10").unwrap_or(0) - 9 * 86_400).abs() <= 14 * 3600);
        assert!((read("1 month ago").unwrap_or(0) - (now - 30 * 86_400)).abs() < 3 * 86_400);
        for text in [
            "",
            "soon",
            "2 parsecs ago",
            "2026-13-01",
            "weeks",
            "2026-01-01T1x",
            "2026-01-01 1 é",
            "2026-01-01T10:00:00 x0200",
            "2026-01-01T10:00:00 +é200",
            "9223372036854775807 years ago",
        ] {
            assert_eq!(read(text), None, "{text}");
        }
    }

    #[test]
    fn patterns_are_those_of_grep() {
        let matches =
            |p: &str, line: &str| Pattern::new(p).is_ok_and(|p| p.matches(line.as_bytes()));
        assert!(matches("^fix: .*$", "fix: this"));
        assert!(matches("a+", "a+b"));
        assert!(!matches("a+", "aa"));
        assert!(Pattern::new("\\(").is_err());
    }
}
