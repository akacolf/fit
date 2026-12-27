//! `Signed-off-by` lines, put where git puts them.

use crate::error::Result;
use crate::git::Git;
use crate::settings;

/// What the options `--signoff` and `--no-signoff` say.
#[derive(clap::Args, Clone, Copy)]
pub struct SignOff {
    /// Add a line Signed-off-by with your name and address
    /// [default: the setting fit.signoff]
    #[arg(short, long)]
    signoff: bool,
    /// Do not, whatever fit.signoff says
    #[arg(long, conflicts_with = "signoff")]
    no_signoff: bool,
}

/// The same for `merge`, where `-s` is something else in git.
#[derive(clap::Args, Clone, Copy)]
pub struct SignOffMerge {
    /// Add a line Signed-off-by to the message, if a merge commit is made
    /// [default: the setting fit.signoff]
    #[arg(long)]
    signoff: bool,
    /// Do not, whatever fit.signoff says
    #[arg(long, conflicts_with = "signoff")]
    no_signoff: bool,
}

impl From<SignOffMerge> for SignOff {
    fn from(given: SignOffMerge) -> Self {
        Self {
            signoff: given.signoff,
            no_signoff: given.no_signoff,
        }
    }
}

impl SignOff {
    /// The message, signed off if that is wanted. An empty one stays empty.
    pub fn apply(self, git: &Git, message: &str) -> Result<String> {
        let wanted = self.signoff || !self.no_signoff && settings::is_on(git, settings::SIGNOFF)?;
        if !wanted || message.trim().is_empty() {
            return Ok(message.to_string());
        }
        let line = format!("Signed-off-by: {}", git.identity("COMMITTER")?);
        Ok(add(message, &line))
    }
}

/// Add a trailer to the block of them at the end, or start one, unless it is there.
fn add(message: &str, trailer: &str) -> String {
    let message = message.trim_end();
    let last = block(message);
    if last.lines().any(|line| line.trim_end() == trailer) {
        return format!("{message}\n");
    }
    let gap = if last.is_empty() { "\n\n" } else { "\n" };
    format!("{message}{gap}{trailer}\n")
}

/// The trailers at the end of a message, by git's rules: a last paragraph that is not the
/// first one, and either has nothing else in it, or has a line that git itself writes and
/// not more than three other lines for each trailer.
fn block(message: &str) -> &str {
    let mut start = message.len();
    for (at, line) in lines_with_places(message).into_iter().rev() {
        if line.trim().is_empty() {
            break;
        }
        start = at;
    }
    let last = &message[start..];
    if message[..start].trim().is_empty() {
        return "";
    }
    let (mut trailers, mut others, mut by_git) = (0, 0, false);
    let mut in_trailer = false;
    for line in last.lines().filter(|line| !line.starts_with('#')) {
        if line.starts_with([' ', '\t']) {
            // It goes on from the line before.
            others += usize::from(!in_trailer);
            continue;
        }
        let known = ["Signed-off-by: ", "(cherry picked from commit "]
            .iter()
            .any(|start| line.starts_with(start));
        by_git |= known;
        in_trailer = known || is_trailer(line);
        if in_trailer {
            trailers += 1;
        } else {
            others += 1;
        }
    }
    let all = trailers > 0 && others == 0;
    if all || by_git && trailers * 3 >= others {
        last
    } else {
        ""
    }
}

fn lines_with_places(text: &str) -> Vec<(usize, &str)> {
    let mut at = 0;
    text.split_inclusive('\n')
        .map(|line| {
            at += line.len();
            (at - line.len(), line)
        })
        .collect()
}

/// Whether a line looks like `Reviewed-by: someone`. An address of a page does not.
fn is_trailer(line: &str) -> bool {
    line.split_once(':').is_some_and(|(name, rest)| {
        let name = name.trim_end_matches([' ', '\t']);
        !rest.starts_with("//")
            && !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

#[cfg(test)]
mod tests {
    use super::add;
    use std::io::Write;
    use std::process::{Command, Stdio};

    const MINE: &str = "Signed-off-by: Me <me@example.com>";

    #[test]
    fn a_line_goes_where_git_puts_it() {
        for (message, blank) in [
            ("Fix it", true),
            ("fix: it", true),
            ("Fix it\n\nBecause.", true),
            ("Fix it\n\nReviewed-by: You <you@example.com>", false),
            ("Fix it\n\nBecause.\n\nRefs: #7\nSee-also: x\n", false),
            ("Fix it\n\nRefs: #7\n  and #8", false),
            ("Fix it\n\nRefs: #7\nand more text", true),
            ("Fix it\n\n  indented: x", true),
            ("Fix it\n\nNote that: this is text", true),
            (
                "Fix it\n\nText.\nSigned-off-by: You <you@example.com>",
                false,
            ),
            (
                "Fix it\n\nOne.\nTwo.\nThree.\nFour.\nSigned-off-by: You <you@example.com>",
                true,
            ),
            ("Fix it\n\n(cherry picked from commit 1234567)", false),
            ("Fix it\n\nRefs: #7\n\n\n", false),
            ("Refs: #7", true),
        ] {
            let gap = if blank { "\n\n" } else { "\n" };
            let expected = format!("{}{gap}{MINE}\n", message.trim_end());
            assert_eq!(add(message, MINE), expected, "{message:?}");
            assert_eq!(by_git(message), expected, "git, for {message:?}");
            // And only once.
            assert_eq!(add(&expected, MINE), expected);
        }
    }

    #[test]
    fn an_address_of_a_page_is_no_trailer() {
        // Older versions of git took it for one, so there is no comparing with git here.
        let message = "Fix it\n\nhttps://example.com/x";
        assert_eq!(add(message, MINE), format!("{message}\n\n{MINE}\n"));
    }

    #[test]
    fn a_line_that_is_there_is_not_repeated() {
        // Also if it is not the last one, where git repeats it.
        let message = format!("Fix it\n\n{MINE}\nReviewed-by: You <you@example.com>\n");
        assert_eq!(add(&message, MINE), message);
        // In the text it is not a signature.
        let message = format!("Fix it\n\n{MINE}\n\nThat is how to sign off.");
        assert_eq!(add(&message, MINE), format!("{message}\n\n{MINE}\n"));
    }

    /// What `git commit --signoff` makes of a message.
    fn by_git(message: &str) -> String {
        let dir = tempfile::TempDir::new().unwrap();
        let git = |args: &[&str], input: &str| {
            let mut child = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "commit.gpgsign=false", "-c", "core.commentChar=;"])
                .args(args)
                .envs([
                    ("GIT_AUTHOR_NAME", "Me"),
                    ("GIT_AUTHOR_EMAIL", "me@example.com"),
                    ("GIT_COMMITTER_NAME", "Me"),
                    ("GIT_COMMITTER_EMAIL", "me@example.com"),
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(input.as_bytes()).unwrap();
            drop(stdin);
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        git(&["init", "-q"], "");
        git(
            &["commit", "-q", "--allow-empty", "--signoff", "-F", "-"],
            message,
        );
        git(&["log", "-1", "--format=%B"], "").trim_end().to_owned() + "\n"
    }
}
