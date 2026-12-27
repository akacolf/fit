//! Names for commits that do not move, such as releases.

use crate::commands::{Report, report, short};
use crate::error::{Error, Result};
use crate::git::{Git, text};
use crate::remote::{REMOTE_LOCK, branch_or_default, pick_remote};
use crate::repo::Repo;
use serde_json::{Value, json};
use std::path::Path;

pub struct Args {
    pub name: String,
    pub at: Option<String>,
    pub message: Option<String>,
    pub delete: bool,
    pub push: bool,
    pub remote: Option<String>,
}

pub fn list(repo: &Repo) -> Result<Report> {
    let out = repo.git.run(&[
        "for-each-ref",
        "--sort=-version:refname",
        "--format=%(refname:strip=2)%09%(objectname)%09%(*objectname)%09%(contents:subject)",
        "refs/tags/",
    ])?;
    let mut shown = String::new();
    let rows: Vec<Value> = out
        .lines()
        .map(|line| {
            let mut fields = line.splitn(4, '\t');
            let mut next = || fields.next().unwrap_or_default();
            let (name, id, peeled, subject) = (next(), next(), next(), next());
            // An annotated tag is an object of its own that points to the commit.
            let annotated = !peeled.is_empty();
            let commit = if annotated { peeled } else { id };
            shown += &format!("{name}  {}  {subject}\n", short(commit));
            json!({
                "name": name,
                "commit": commit,
                "annotated": annotated,
                "message": annotated.then_some(subject),
            })
        })
        .collect();
    if rows.is_empty() {
        shown = "no tags".into();
    }
    report(json!({ "tags": rows }), shown)
}

pub fn change(repo: &Repo, cwd: &Path, args: Args) -> Result<Report> {
    let full = format!("refs/tags/{}", args.name);
    if args.name.starts_with('-') || !repo.git.succeeds(&["check-ref-format", &full])? {
        return Err(Error::new(
            "invalid_name",
            format!("'{}' is not a valid tag name", args.name),
        ));
    }
    let remote = if args.push {
        Some(pick_remote(repo, args.remote.clone(), &[])?)
    } else {
        None
    };
    let existing = repo.git.commit_id(&full).ok();
    if args.delete {
        return delete(repo, &args.name, &full, existing, remote);
    }

    let wanted = match &args.at {
        Some(rev) => Some(Git::at(&repo.cwd_top).commit_id(rev)?),
        None => None,
    };
    let mut created = false;
    let commit = match existing {
        // Others rely on a tag staying where it is.
        Some(id) if wanted.as_ref().is_some_and(|w| *w != id) || args.message.is_some() => {
            return Err(Error::new(
                "tag_exists",
                format!(
                    "tag '{}' already exists, at {}; delete it first to replace it",
                    args.name,
                    short(&id)
                ),
            )
            .with(json!({ "commit": id })));
        }
        Some(id) if args.push => id,
        Some(id) => {
            return Err(Error::new(
                "tag_exists",
                format!("tag '{}' already exists, at {}", args.name, short(&id)),
            )
            .with(json!({ "commit": id })));
        }
        None => {
            let id = match wanted {
                Some(id) => id,
                None => repo.branch_tip(&branch_or_default(repo, cwd, None)?)?,
            };
            match &args.message {
                Some(m) => repo
                    .git
                    .run(&["tag", "-a", "-m", m, "--", &args.name, &id])?,
                // Only a tag with a message can be signed, whatever the settings say.
                None => repo.git.run(&["tag", "--no-sign", "--", &args.name, &id])?,
            };
            created = true;
            id
        }
    };
    if let Some(remote) = &remote {
        push(repo, remote, &format!("{full}:{full}"), &args.name)?;
    }
    let mut shown = format!(
        "{} {} at {}",
        if created { "tagged" } else { "tag" },
        args.name,
        short(&commit)
    );
    if let Some(remote) = &remote {
        shown += &format!(", and pushed it to {remote}");
    }
    report(
        json!({
            "tag": args.name, "commit": commit, "created": created, "pushed_to": remote,
        }),
        shown,
    )
}

fn delete(
    repo: &Repo,
    name: &str,
    full: &str,
    existing: Option<String>,
    remote: Option<String>,
) -> Result<Report> {
    if existing.is_none() && remote.is_none() {
        return Err(Error::new(
            "unknown_tag",
            format!("there is no tag '{name}'"),
        ));
    }
    if let Some(remote) = &remote {
        push(repo, remote, &format!(":{full}"), name)?;
    }
    if existing.is_some() {
        repo.git.run(&["tag", "-d", "--", name])?;
    }
    let mut shown = match &existing {
        Some(id) => format!("deleted tag {name} (was {})", short(id)),
        None => format!("deleted tag {name}"),
    };
    if let Some(remote) = &remote {
        shown += &format!(", also on {remote}");
    }
    report(
        json!({ "tag": name, "commit": existing, "deleted": true, "deleted_on": remote }),
        shown,
    )
}

fn push(repo: &Repo, remote: &str, what: &str, name: &str) -> Result<()> {
    let _lock = repo.lock(REMOTE_LOCK)?;
    let out = repo
        .git
        .remote_output(&["push", "--porcelain", "--", remote, what])?;
    if out.status.success() {
        return Ok(());
    }
    let rejected = text(&out.stdout).lines().any(|l| l.starts_with('!'));
    Err(Error::new(
        if rejected {
            "push_rejected"
        } else {
            "remote_failed"
        },
        format!(
            "{remote} did not accept the change to tag '{name}': {}",
            text(&out.stderr)
        ),
    ))
}
