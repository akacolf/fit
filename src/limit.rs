//! Keeping answers short enough to read.
//!
//! An agent pays for every byte it reads, and a lock file or generated code can fill
//! its whole context. Files are left out as a whole and always named: part of a file
//! could be taken for all of it. What was asked for by name is never left out.

use serde_json::{Value, json};
use std::io::IsTerminal;

/// How many bytes of file contents to put into one answer.
const LIMIT: usize = 100_000;

/// Takes what fits, in order. Small files after a big one still get their place.
struct Budget(usize);

impl Budget {
    fn takes(&mut self, size: usize) -> bool {
        let fits = size <= self.0;
        if fits {
            self.0 -= size;
        }
        fits
    }
}

/// `bytes` is how much the file would have added.
fn left_out(path: &str, bytes: Option<usize>) -> Value {
    json!({ "path": path, "bytes": bytes })
}

/// Say in an answer what is missing from it, and how to get that.
pub fn note(answer: &mut Value, omitted: Vec<Value>, hint: &str) {
    answer["truncated"] = json!(!omitted.is_empty());
    if !omitted.is_empty() {
        answer["hint"] = hint.into();
    }
    answer["omitted"] = omitted.into();
}

/// Whether plain output has the limit too. People can scroll in a terminal; anything
/// else may well be an agent.
pub fn limits_text() -> bool {
    !std::io::stdout().is_terminal()
}

/// A path that cannot break out of its line.
fn on_one_line(path: &str) -> String {
    let safe = |c: char| match c {
        c if c.is_control() => c.escape_default().to_string(),
        c => c.to_string(),
    };
    path.chars().map(safe).collect()
}

fn size(file: &Value) -> String {
    match file["bytes"].as_u64() {
        Some(bytes) => format!("{bytes} bytes"),
        None => "too long".into(),
    }
}

/// For plain output: a patch that says in place of each file in `omitted` that it is
/// missing. `git apply` refuses all of such a patch, rather than apply part of it.
pub fn marked(kept: &str, omitted: &[Value]) -> String {
    let mut text = kept.to_string();
    // The last line may have lost its end, and would swallow the first mark.
    if !text.is_empty() && !text.ends_with('\n') && !omitted.is_empty() {
        text.push('\n');
    }
    for file in omitted {
        let path = on_one_line(file["path"].as_str().unwrap_or_default());
        text += &format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\nleft out: {}\n",
            size(file)
        );
    }
    text
}

/// What plain output says on stderr if `note` found something missing.
pub fn warning(answer: &Value) -> Option<String> {
    let omitted = answer["omitted"].as_array().filter(|o| !o.is_empty())?;
    // The output itself names all of them.
    let mut files: Vec<String> = omitted
        .iter()
        .take(5)
        .map(|f| {
            let path = f["path"].as_str().unwrap_or_default();
            format!("{} ({})", on_one_line(path), size(f))
        })
        .collect();
    if omitted.len() > files.len() {
        files.push(format!("and {} more", omitted.len() - files.len()));
    }
    Some(format!(
        "incomplete, left out: {}\n{}",
        files.join(", "),
        answer["hint"].as_str().unwrap_or_default()
    ))
}

pub fn is_long(text: &str) -> bool {
    text.len() > LIMIT
}

/// Leave files out of a patch until it is short enough. `changes` are the status and
/// path of each file in it, in the same order. Returns the rest of the patch, and what
/// was left out. Files in `named` were asked for, and always stay.
pub fn patch(whole: &str, changes: &[(String, String)], named: &[String]) -> (String, Vec<Value>) {
    let starts: Vec<usize> = std::iter::once(0)
        .chain(whole.match_indices("\ndiff --git ").map(|(i, _)| i + 1))
        .collect();
    let ends = starts.iter().skip(1).copied().chain([whole.len()]);
    let mut parts = starts.iter().zip(ends).map(|(&from, to)| &whole[from..to]);

    // A file that becomes a link, for example, is first deleted and then added.
    let count = |status: &str| if status.starts_with('T') { 2 } else { 1 };
    let expected: usize = changes.iter().map(|(status, _)| count(status)).sum();
    if starts.len() != expected {
        // Better nothing than the wrong names.
        let all = changes.iter().map(|(_, path)| left_out(path, None));
        let all = all.collect();
        return (String::new(), all);
    }
    let mut budget = Budget(LIMIT);
    let (mut kept, mut omitted) = (String::new(), Vec::new());
    for (status, path) in changes {
        let part: String = parts.by_ref().take(count(status)).collect();
        if named.contains(path) || budget.takes(part.len()) {
            kept += &part;
        } else {
            omitted.push(left_out(path, Some(part.len())));
        }
    }
    (kept, omitted)
}

/// Leave out the contents of conflicting files that are too long. Their keys go away,
/// because null means that a side does not have the file. Returns what was left out.
pub fn versions(files: &mut [Value], sides: [&str; 2]) -> Vec<Value> {
    let keys = ["base", sides[0], sides[1], "merged"];
    let mut budget = Budget(LIMIT);
    let mut omitted = Vec::new();
    for file in files {
        let sizes = keys.iter().filter_map(|k| file[*k].as_str()).map(str::len);
        let size = sizes.sum();
        if budget.takes(size) {
            continue;
        }
        omitted.push(left_out(
            file["path"].as_str().unwrap_or_default(),
            Some(size),
        ));
        if let Some(row) = file.as_object_mut() {
            row.retain(|key, _| !keys.contains(&key.as_str()));
        }
        file["omitted"] = json!(true);
    }
    omitted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(name: &str, size: usize) -> String {
        format!("diff --git a/{name} b/{name}\n+{}\n", "x".repeat(size))
    }

    fn change(status: &str, path: &str) -> (String, String) {
        (status.into(), path.into())
    }

    #[test]
    fn only_files_that_do_not_fit_are_left_out() {
        // A line of a file that looks like a header has a sign before it.
        let last = part("c", 5) + "+diff --git a/x b/x\n";
        let whole = part("a", 5) + &part("b", LIMIT) + &last;
        let changes = ["a", "b", "c"].map(|path| change("M", path));
        let (kept, omitted) = patch(&whole, &changes, &[]);
        let (all, none) = patch(&whole, &changes, &["b".into()]);
        assert_eq!((all, none.len()), (whole.clone(), 0));
        assert_eq!(kept, part("a", 5) + &last);
        assert_eq!(omitted, [left_out("b", Some(part("b", LIMIT).len()))]);
    }

    #[test]
    fn a_path_stays_on_its_line() {
        assert!(marked("+x", &[left_out("a", None)]).starts_with("+x\ndiff --git a/a "));
        let text = marked("", &[left_out("a\n+b\u{1b}", Some(7))]);
        assert_eq!(text.lines().count(), 5);
        assert!(
            !text.contains('\u{1b}') && text.contains("7 bytes"),
            "{text}"
        );
    }

    #[test]
    fn both_parts_of_a_changed_type_belong_together() {
        let whole = part("a", 5) + &part("a", LIMIT) + &part("b", 5);
        let (kept, omitted) = patch(&whole, &[change("T", "a"), change("M", "b")], &[]);
        assert_eq!(kept, part("b", 5));
        let size = part("a", 5).len() + part("a", LIMIT).len();
        assert_eq!(omitted, [left_out("a", Some(size))]);
    }

    #[test]
    fn names_that_do_not_match_the_patch_are_not_guessed() {
        let whole = part("a", 5) + &part("b", LIMIT);
        let (kept, omitted) = patch(&whole, &[change("M", "a")], &[]);
        assert_eq!((kept.as_str(), omitted), ("", vec![left_out("a", None)]));
    }
}
