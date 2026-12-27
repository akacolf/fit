//! Names for commits that do not move, such as releases.

use crate::commands::{Report, report, short};
use crate::error::{Error, Result};
use crate::git::{Expect, Git, text};
use crate::net;
use crate::remote::{REMOTE_LOCK, branch_or_default, pick_remote};
use crate::repo::Repo;
use crate::sign;
use crate::store;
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
    let mut all = repo.git.with(|r| {
        let mut all = Vec::new();
        for (name, commit) in repo.git.refs("refs/tags/")? {
            // An annotated tag is an object of its own that points to the commit.
            let subject = r
                .find_reference(&format!("refs/tags/{name}"))?
                .peel_to_tag()
                .ok()
                .map(|tag| {
                    let message = text(tag.message_bytes().unwrap_or_default());
                    message.lines().next().unwrap_or_default().to_string()
                });
            let shown = match &subject {
                Some(subject) => subject.clone(),
                None => {
                    let message = repo.git.message(&commit)?;
                    message.lines().next().unwrap_or_default().to_string()
                }
            };
            all.push((name, commit, subject, shown));
        }
        Ok(all)
    })?;
    all.sort_by(|a, b| by_version(&b.0, &a.0));
    let mut shown = String::new();
    let rows: Vec<Value> = all
        .into_iter()
        .map(|(name, commit, message, subject)| {
            shown += &format!("{name}  {}  {subject}\n", short(&commit));
            json!({
                "name": name,
                "commit": commit,
                "annotated": message.is_some(),
                "message": message,
            })
        })
        .collect();
    if rows.is_empty() {
        shown = "no tags".into();
    }
    report(json!({ "tags": rows }), shown)
}

/// Create the object of a tag with a message, signed if git is set up to do that.
fn annotate(repo: &Repo, name: &str, commit: &str, message: &str) -> Result<String> {
    let who = repo.git.identity("COMMITTER")?;
    repo.git.with(|r| {
        let when = r.committer_from_env()?.when();
        let zone = when.offset_minutes();
        let mut content = format!(
            "object {commit}\ntype commit\ntag {name}\ntagger {who} {} {}{:02}{:02}\n\n{}\n",
            when.seconds(),
            if zone < 0 { '-' } else { '+' },
            zone.abs() / 60,
            zone.abs() % 60,
            message.trim_end(),
        );
        if sign::wanted(r, "tag.gpgsign") {
            content += &sign::sign(r, content.as_bytes(), &who)?;
        }
        let id = r.odb()?.write(store::ObjectType::Tag, content.as_bytes())?;
        Ok(id.to_string())
    })
}

/// Compare names so that `v1.10` comes after `v1.9`.
fn by_version(a: &str, b: &str) -> std::cmp::Ordering {
    let parts = |name: &str| {
        let mut parts: Vec<(String, u64)> = Vec::new();
        let mut rest = name;
        while !rest.is_empty() {
            let digits = rest
                .find(|c: char| c.is_ascii_digit())
                .unwrap_or(rest.len());
            let (text, more) = rest.split_at(digits);
            let end = more
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(more.len());
            let (number, after) = more.split_at(end);
            parts.push((text.to_string(), number.parse().unwrap_or(0)));
            rest = after;
        }
        parts
    };
    parts(a).cmp(&parts(b)).then_with(|| a.cmp(b))
}

pub fn change(repo: &Repo, cwd: &Path, args: Args) -> Result<Report> {
    let full = format!("refs/tags/{}", args.name);
    if args.name.starts_with('-') || !crate::rules::is_ref_name(&full) {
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
                None => {
                    let how = "say what to tag with --at <commit>";
                    repo.branch_tip(&branch_or_default(repo, cwd, None, how)?)?
                }
            };
            let target = match &args.message {
                Some(message) => annotate(repo, &args.name, &id, message)?,
                None => id.clone(),
            };
            repo.git.update_ref(&full, &target, Expect::Missing)?;
            created = true;
            id
        }
    };
    if let Some(remote) = &remote {
        push(repo, remote, true, &args.name)?;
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
        push(repo, remote, false, name)?;
    }
    if existing.is_some() {
        repo.git.delete_ref(full, None)?;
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

/// Create a tag on a remote as it is here, or delete it there.
fn push(repo: &Repo, remote: &str, create: bool, name: &str) -> Result<()> {
    let _lock = repo.lock(REMOTE_LOCK)?;
    let full = format!("refs/tags/{name}");
    // The tag's own object if it has one, and not the commit it points to.
    let new = create.then(|| repo.git.with(|r| Ok(r.refname_to_id(&full)?.to_string())));
    let new = new.transpose()?;
    let change = net::Change {
        new: new.as_deref(),
        name: &full,
        lease: None,
    };
    net::push(&repo.git, remote, &change)
        .map(drop)
        .map_err(|e| {
            let message = format!(
                "{remote} did not accept the change to tag '{name}': {}",
                e.message
            );
            Error::new(e.code, message)
        })
}

#[cfg(test)]
mod tests {
    use super::by_version;

    #[test]
    fn versions_are_in_order() {
        let mut all = ["v1.10", "v1.9", "v1.9.1", "v2", "a", "v1.9"];
        all.sort_by(|a, b| by_version(a, b));
        assert_eq!(all, ["a", "v1.9", "v1.9", "v1.9.1", "v1.10", "v2"]);
    }
}
