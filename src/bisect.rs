//! Finding the commit that broke something.

use crate::commands::{Report, check_warm, clone_path, report, short};
use crate::error::{Error, Result};
use crate::git::{Git, text};
use crate::repo::Repo;
use serde_json::json;
use std::fs;
use std::path::PathBuf;

/// How much of the output to keep for whoever has to find out why it failed.
const TAIL: usize = 4000;

/// A checkout of its own, so that no one's files change meanwhile.
struct Site<'a> {
    repo: &'a Repo,
    path: PathBuf,
}

impl Drop for Site<'_> {
    fn drop(&mut self) {
        let path = self.path.to_string_lossy();
        let args = ["worktree", "remove", "--force", "--", &path];
        let _ = self.repo.git.run(&args);
    }
}

pub fn bisect(
    repo: &Repo,
    good: &str,
    bad: Option<&str>,
    command: &str,
    warm: &[PathBuf],
) -> Result<Report> {
    let here = Git::at(&repo.cwd_top);
    let good = here.commit_id(good)?;
    let bad = match (bad, repo.current()?) {
        (Some(rev), _) => here.commit_id(rev)?,
        (None, Some(ws)) => repo.branch_tip(&ws.target)?,
        (None, None) => here.commit_id("HEAD")?,
    };
    if good == bad || !repo.git.is_ancestor(&good, &bad)? {
        return Err(Error::new(
            "bad_arguments",
            format!(
                "the good commit {} must come before the bad one {}",
                short(&good),
                short(&bad)
            ),
        ));
    }
    for path in warm {
        check_warm(repo, path)?;
    }
    let path = repo
        .workspace_home()
        .join(format!("_bisect-{}", std::process::id()));
    fs::create_dir_all(repo.workspace_home())?;
    {
        let _lock = repo.lock_repo()?;
        repo.git.add_worktree(&path.to_string_lossy(), &bad)?;
    }
    let site = Site { repo, path };
    for dir in warm {
        clone_path(&repo.root.join(dir), &site.path.join(dir))?;
    }

    // Otherwise a command that never works would blame the first commit after
    // the good one, and one that always does would blame the bad one.
    let git = Git::at(&site.path);
    for (commit, passes) in [(&good, true), (&bad, false)] {
        git.run(&["checkout", "--quiet", "--detach", commit])?;
        let code = crate::verify::run_shown(&site.path, command)?;
        if (code == 0) != passes {
            return Err(Error::new(
                "bad_arguments",
                format!(
                    "`{command}` exited with {code} on {}, which was said to be {}",
                    short(commit),
                    if passes { "good" } else { "bad" }
                ),
            )
            .with(json!({ "commit": commit, "exit_code": code })));
        }
    }

    git.run(&["bisect", "start", &bad, &good])?;
    let out = git.output(&["bisect", "run", "sh", "-c", command])?;
    let mut log = text(&out.stdout);
    log += &text(&out.stderr);
    if !out.status.success() {
        let start = log.len().saturating_sub(TAIL);
        let start = (start..log.len())
            .find(|i| log.is_char_boundary(*i))
            .unwrap_or(0);
        return Err(Error::new(
            "bisect_failed",
            "the commands did not single out one commit (125 means: cannot tell, 126 and higher: stop)",
        )
        .with(json!({ "output": &log[start..] })));
    }
    let first = git.commit_id("refs/bisect/bad")?;
    let _ = git.run(&["bisect", "reset", "HEAD"]);
    let message = git.run(&["log", "-1", "--format=%B", &first])?;
    let author = git.run(&["log", "-1", "--format=%an <%ae>", &first])?;
    report(
        json!({ "first_bad": first, "message": message, "author": author }),
        format!(
            "{} is the first bad commit: {}\n  by {author}\n  to see it: fit show {}; to take it back in a workspace: fit revert {}",
            short(&first),
            message.lines().next().unwrap_or_default(),
            short(&first),
            short(&first)
        ),
    )
}
