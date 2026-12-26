use crate::error::{Error, Result};
use crate::git::Git;
use crate::repo::{Checkpoint, Kind, Meta, Repo, Verify, Workspace, validate_name};
use serde_json::{Value, json};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// What a command prints: JSON for agents, text for people.
pub struct Report {
    pub json: Value,
    pub text: String,
}

fn report(json: Value, text: impl Into<String>) -> Result<Report> {
    Ok(Report {
        json,
        text: text.into(),
    })
}

pub fn short(id: &str) -> &str {
    &id[..id.len().min(10)]
}

fn conflict(what: &str, files: Vec<String>) -> Error {
    Error::new(
        "conflict",
        format!("{what} conflicts in: {}", files.join(", ")),
    )
    .with(json!({ "files": files }))
}

pub struct Spawn {
    pub name: String,
    pub onto: Option<String>,
    pub from: Option<String>,
    pub path: Option<PathBuf>,
    pub warm: Vec<PathBuf>,
    pub agent: Option<String>,
}

pub fn spawn(repo: &Repo, cwd: &Path, args: Spawn) -> Result<Report> {
    validate_name(&args.name)?;
    let _ws_lock = repo.lock(&args.name)?;
    let _repo_lock = repo.lock_repo()?;

    if let Some(existing) = repo.find(&args.name)? {
        return Err(Error::new(
            "workspace_exists",
            format!("workspace '{}' already exists", args.name),
        )
        .with(json!({ "path": existing.path })));
    }

    let target = match (args.onto, repo.current()?) {
        (Some(branch), _) => branch,
        (None, Some(parent)) => parent.target,
        (None, None) => Git::at(cwd)
            .run(&["symbolic-ref", "--short", "--quiet", "HEAD"])
            .map_err(|_| Error::new("no_branch", "HEAD is detached; pass --onto <branch>"))?,
    };
    let tip = repo.branch_tip(&target).map_err(|_| {
        Error::new(
            "unknown_branch",
            format!("branch '{target}' does not exist or has no commits yet"),
        )
    })?;

    let origin = args
        .from
        .as_deref()
        .map(|rev| repo.checkpoint(rev))
        .transpose()?;
    let base = origin.as_ref().map_or(tip, |c| c.meta.base.clone());

    for warm in &args.warm {
        check_warm(repo, warm)?;
    }

    let path = match args.path {
        Some(p) => cwd.join(p),
        None => {
            let dir = repo.root.file_name().unwrap_or_default().to_string_lossy();
            repo.root
                .with_file_name(format!("{dir}.fit"))
                .join(&args.name)
        }
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let path_arg = path.to_string_lossy().into_owned();
    repo.git.run(&[
        "worktree", "add", "--quiet", "--detach", "--", &path_arg, &base,
    ])?;

    let ws = Workspace {
        name: args.name,
        path: fs::canonicalize(&path)?,
        target,
        agent: args.agent,
    };
    let created = populate(repo, &ws, &base, origin.as_ref(), &args.warm);
    let head = match created {
        Ok(head) => head,
        Err(e) => {
            // Leave nothing half-made, so the same command can be retried.
            let _ = repo
                .git
                .run(&["worktree", "remove", "--force", "--", &path_arg]);
            let _ = repo.git.run(&["update-ref", "-d", &Repo::ws_ref(&ws.name)]);
            let _ = repo.forget(&ws.name);
            return Err(e);
        }
    };

    report(
        json!({ "workspace": ws, "base": base, "head": head.id }),
        format!(
            "spawned '{}' at {}\n  lands on {} (based on {})",
            ws.name,
            ws.path.display(),
            ws.target,
            short(&base)
        ),
    )
}

fn populate(
    repo: &Repo,
    ws: &Workspace,
    base: &str,
    origin: Option<&Checkpoint>,
    warm: &[PathBuf],
) -> Result<Checkpoint> {
    repo.ws_git(ws).run(&["read-tree", base])?;
    let base_tree = repo.git.tree_of(base)?;
    let (tree, parent) = match origin {
        Some(c) => {
            // Refresh the index first so git knows the files are unmodified.
            repo.snapshot(ws)?;
            repo.switch_files(ws, &base_tree, &c.tree)?;
            (c.tree.clone(), c.id.as_str())
        }
        None => (base_tree, base),
    };
    for dir in warm {
        clone_path(&repo.root.join(dir), &ws.path.join(dir))?;
    }
    let head = repo.write(ws, &tree, &[parent], None, Meta::new(ws, Kind::Spawn, base))?;
    repo.save(ws)?;
    Ok(head)
}

fn check_warm(repo: &Repo, path: &Path) -> Result<()> {
    let shown = path.display();
    if path.components().count() == 0
        || !path.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(Error::new(
            "invalid_warm_path",
            format!("--warm {shown}: must be a path relative to the repository root"),
        ));
    }
    if !repo.root.join(path).exists() {
        return Err(Error::new(
            "invalid_warm_path",
            format!("--warm {shown}: does not exist in {}", repo.root.display()),
        ));
    }
    let arg = path.to_string_lossy();
    if !repo
        .git
        .succeeds(&["check-ignore", "--quiet", "--", &arg])?
    {
        return Err(Error::new(
            "invalid_warm_path",
            format!("--warm {shown}: only git-ignored paths can be warmed"),
        ));
    }
    Ok(())
}

/// Copy a path, sharing disk blocks where the filesystem supports it.
fn clone_path(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    let flags: &[&str] = if cfg!(target_os = "macos") {
        &["-c", "-R", "-p"]
    } else {
        &["-R", "-p", "--reflink=auto"]
    };
    let out = Command::new("cp").args(flags).arg(from).arg(to).output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(Error::new(
            "copy_failed",
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ))
    }
}

pub fn list(repo: &Repo) -> Result<Report> {
    let mut rows = Vec::new();
    let mut text = String::new();
    for ws in repo.workspaces()? {
        let _lock = repo.lock(&ws.name)?;
        if repo.find(&ws.name)?.is_none() {
            continue; // dropped while we waited
        }
        let head = repo.head(&ws)?;
        let base = &head.meta.base;
        let missing = !ws.path.exists();
        let tree = if missing {
            head.tree.clone()
        } else {
            repo.snapshot(&ws)?
        };
        let changed = repo.git.changed_files(base, &tree)?;
        let behind: Option<u64> = repo
            .git
            .run(&[
                "rev-list",
                "--count",
                &format!("{base}..refs/heads/{}", ws.target),
            ])
            .ok()
            .and_then(|n| n.parse().ok());
        text += &format!(
            "{}  {} changed, {} behind {}{}\n  {}\n",
            ws.name,
            changed.len(),
            behind.map_or("?".into(), |n| n.to_string()),
            ws.target,
            if missing { "  (directory missing)" } else { "" },
            ws.path.display()
        );
        rows.push(json!({
            "name": ws.name,
            "path": ws.path,
            "target": ws.target,
            "agent": ws.agent,
            "base": base,
            "head": head.id,
            "changed_files": changed,
            "unsaved": tree != head.tree,
            "behind": behind,
            "missing": missing,
        }));
    }
    if rows.is_empty() {
        text = "no workspaces; create one with: fit spawn <name>".into();
    }
    report(json!({ "workspaces": rows }), text)
}

pub struct CheckpointArgs {
    pub message: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub verify: Option<String>,
}

pub fn checkpoint(repo: &Repo, ws: &Workspace, args: CheckpointArgs) -> Result<Report> {
    let lock = repo.lock(&ws.name)?;
    let base = repo.head(ws)?.meta.base;
    let tree = repo.snapshot(ws)?;
    drop(lock); // tests can be slow; do not block other commands meanwhile

    let verify = args
        .verify
        .map(|command| run_verify(ws, command))
        .transpose()?;

    let _lock = repo.lock(&ws.name)?;
    let head = repo.head(ws)?;
    if head.meta.base != base {
        return Err(Error::new(
            "workspace_changed",
            "the workspace was synced, landed or undone during verification; run checkpoint again",
        ));
    }
    let adds_info = |new: &Option<String>, old: &Option<String>| new.is_some() && new != old;
    let is_new = tree != head.tree
        || verify.is_some()
        || adds_info(&args.message, &head.meta.message)
        || adds_info(&args.agent, &head.meta.agent)
        || adds_info(&args.model, &head.meta.model)
        || adds_info(&args.prompt, &head.meta.prompt);
    if !is_new {
        let text = format!("no changes since {}", short(&head.id));
        return report(json!({ "checkpoint": head, "created": false }), text);
    }

    let mut meta = Meta::new(ws, Kind::Manual, &base);
    meta.message = args.message;
    meta.agent = args.agent.or(meta.agent);
    meta.model = args.model;
    meta.prompt = args.prompt;
    meta.verify = verify;
    let new = repo.append(ws, &head, &tree, meta)?;

    if let Some(v) = new.meta.verify.as_ref().filter(|v| v.exit_code != 0) {
        return Err(Error::new(
            "verify_failed",
            format!(
                "saved {}, but `{}` exited with {}",
                short(&new.id),
                v.command,
                v.exit_code
            ),
        )
        .with(json!({ "checkpoint": new })));
    }
    let verified = if new.meta.verify.is_some() {
        " (verified)"
    } else {
        ""
    };
    let text = format!("checkpoint {}{verified}", short(&new.id));
    report(json!({ "checkpoint": new, "created": true }), text)
}

fn run_verify(ws: &Workspace, command: String) -> Result<Verify> {
    // Output goes to stderr so that stdout stays machine-readable.
    let status = Command::new("sh")
        .arg("-c")
        .arg(&command)
        .current_dir(&ws.path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::io::stderr()))
        .status()?;
    Ok(Verify {
        command,
        // No code means the command was killed by a signal.
        exit_code: status.code().unwrap_or(-1),
    })
}

pub fn log(repo: &Repo, ws: &Workspace, limit: usize) -> Result<Report> {
    let history = repo.history(ws, limit)?;
    let mut text = String::new();
    for c in &history {
        let kind = format!("{:?}", c.meta.kind).to_lowercase();
        let verify = match &c.meta.verify {
            Some(v) if v.exit_code == 0 => " [passed]",
            Some(_) => " [failed]",
            None => "",
        };
        let note = match (&c.meta.message, &c.meta.restored) {
            (Some(m), _) => m.clone(),
            (None, Some(r)) => format!("back to {}", short(r)),
            _ => String::new(),
        };
        text += &format!("{}  {kind:<6}{verify} {note}\n", short(&c.id));
    }
    report(json!({ "checkpoints": history }), text)
}

/// Follow undo checkpoints to the checkpoint whose state they restored.
fn resolve(repo: &Repo, mut c: Checkpoint) -> Result<Checkpoint> {
    while let Some(id) = &c.meta.restored {
        c = repo.checkpoint(id)?;
    }
    Ok(c)
}

pub fn undo(repo: &Repo, ws: &Workspace, steps: usize, to: Option<String>) -> Result<Report> {
    let _lock = repo.lock(&ws.name)?;
    let before = repo.head(ws)?;
    let (head, saved) = repo.autosave(ws)?;

    let goal = match to {
        Some(rev) => {
            let c = repo.checkpoint(&rev)?;
            if !repo
                .git
                .succeeds(&["merge-base", "--is-ancestor", &c.id, &head.id])?
            {
                return Err(Error::new(
                    "unknown_checkpoint",
                    format!("{rev} is not in the history of '{}'", ws.name),
                ));
            }
            resolve(repo, c)?
        }
        None => {
            // Walk back over states that differ, so that each step is visible.
            let mut at = resolve(repo, before)?;
            let mut tree = head.tree.clone();
            for _ in 0..steps {
                while at.tree == tree {
                    if at.meta.kind == Kind::Spawn {
                        return Err(Error::new("nothing_to_undo", "already at the start"));
                    }
                    at = resolve(repo, repo.checkpoint(&format!("{}^1", at.id))?)?;
                }
                tree = at.tree.clone();
            }
            at
        }
    };

    // Move the base before the files. If we die in between, newer files on an
    // older base merge cleanly; the reverse could revert other people's work.
    let mut meta = Meta::new(ws, Kind::Undo, &goal.meta.base);
    meta.restored = Some(goal.id.clone());
    let new = repo.append(ws, &head, &goal.tree, meta)?;
    if let Err(e) = repo.switch_files(ws, &head.tree, &goal.tree) {
        repo.git
            .run(&["update-ref", &Repo::ws_ref(&ws.name), &head.id, &new.id])?;
        return Err(e);
    }
    if goal.meta.base != head.meta.base {
        repo.set_base(ws, &goal.meta.base)?;
    }

    let text = format!(
        "restored {}\n  to reverse this: fit undo --workspace {} --to {}",
        short(&goal.id),
        ws.name,
        short(&head.id)
    );
    report(
        json!({
            "restored": goal,
            "head": new.id,
            "previous": head.id,
            "autosaved": saved,
        }),
        text,
    )
}

pub fn diff(repo: &Repo, ws: &Workspace) -> Result<Report> {
    let _lock = repo.lock(&ws.name)?;
    let base = repo.head(ws)?.meta.base;
    let tree = repo.snapshot(ws)?;
    let files = repo.git.changed_files(&base, &tree)?;
    let patch = repo
        .git
        .run(&["diff-tree", "-r", "-p", "-M", "--no-ext-diff", &base, &tree])?;
    report(
        json!({ "base": base, "files": files, "patch": patch }),
        patch,
    )
}

pub fn overlaps(repo: &Repo) -> Result<Report> {
    struct Live {
        ws: Workspace,
        files: Vec<String>,
        change: String,
    }
    let mut live = Vec::new();
    let mut skipped = Vec::new();
    for ws in repo.workspaces()? {
        let _lock = repo.lock(&ws.name)?;
        if repo.find(&ws.name)?.is_none() {
            continue;
        }
        if !ws.path.exists() {
            skipped.push(ws.name);
            continue;
        }
        let base = repo.head(&ws)?.meta.base;
        let tree = repo.snapshot(&ws)?;
        live.push(Live {
            files: repo.git.changed_files(&base, &tree)?,
            change: repo.as_change(&tree, &base)?,
            ws,
        });
    }

    let mut text = String::new();
    let mut with_target = Vec::new();
    for l in live.iter().filter(|l| !l.files.is_empty()) {
        let Ok(tip) = repo.branch_tip(&l.ws.target) else {
            skipped.push(l.ws.name.clone());
            continue;
        };
        let files = repo.git.merge(&tip, &l.change)?.conflicts;
        if !files.is_empty() {
            text += &format!(
                "CONFLICT  {} x {} (landed work): {}\n",
                l.ws.name,
                l.ws.target,
                files.join(", ")
            );
            with_target.push(json!({
                "workspace": l.ws.name, "target": l.ws.target, "files": files,
            }));
        }
    }

    let mut pairs = Vec::new();
    for (i, a) in live.iter().enumerate() {
        for b in &live[i + 1..] {
            let shared: Vec<_> = a.files.iter().filter(|f| b.files.contains(f)).collect();
            if shared.is_empty() {
                continue;
            }
            let mut conflicts = repo.git.merge(&a.change, &b.change)?.conflicts;
            conflicts.retain(|f| shared.contains(&f));
            let (label, files) = if conflicts.is_empty() {
                ("shared  ", shared.iter().map(|f| f.as_str()).collect())
            } else {
                ("CONFLICT", conflicts.iter().map(|f| f.as_str()).collect())
            };
            let files: Vec<&str> = files;
            text += &format!(
                "{label}  {} x {}: {}\n",
                a.ws.name,
                b.ws.name,
                files.join(", ")
            );
            pairs.push(json!({
                "workspaces": [a.ws.name, b.ws.name],
                "shared_files": shared,
                "conflicts": conflicts,
            }));
        }
    }
    if text.is_empty() {
        text = "no overlaps".into();
    }
    report(
        json!({ "overlaps": pairs, "target_conflicts": with_target, "skipped": skipped }),
        text,
    )
}

pub fn sync(repo: &Repo, ws: &Workspace) -> Result<Report> {
    let _lock = repo.lock(&ws.name)?;
    let tip = repo.branch_tip(&ws.target)?;
    let (head, _) = repo.autosave(ws)?;
    if tip == head.meta.base {
        return report(
            json!({ "synced": false, "base": tip }),
            format!("already up to date with {}", ws.target),
        );
    }
    let change = repo.as_change(&head.tree, &head.meta.base)?;
    let merge = repo.git.merge(&tip, &change)?;
    if !merge.conflicts.is_empty() {
        return Err(conflict(
            &format!("nothing was changed: syncing with {}", ws.target),
            merge.conflicts,
        ));
    }
    // Files before base, for the reason given in `undo`.
    repo.switch_files(ws, &head.tree, &merge.tree)?;
    let new = repo.append(ws, &head, &merge.tree, Meta::new(ws, Kind::Sync, &tip))?;
    repo.set_base(ws, &tip)?;
    report(
        json!({ "synced": true, "base": tip, "head": new.id }),
        format!("synced with {} at {}", ws.target, short(&tip)),
    )
}

pub fn land(repo: &Repo, ws: &Workspace, message: &str, verified: bool) -> Result<Report> {
    if message.trim().is_empty() {
        return Err(Error::new("empty_message", "the commit message is empty"));
    }
    let _ws_lock = repo.lock(&ws.name)?;
    let _repo_lock = repo.lock_repo()?;

    let tip = repo.branch_tip(&ws.target)?;
    let (head, _) = repo.autosave(ws)?;
    let base = &head.meta.base;
    let nothing = || {
        report(
            json!({ "landed": false, "target": ws.target }),
            "nothing to land",
        )
    };
    if head.tree == repo.git.tree_of(base)? {
        return nothing();
    }

    if verified {
        // Only exact matches count: what was tested is what gets landed.
        if tip != *base {
            return Err(Error::new(
                "not_verified",
                format!(
                    "{} has moved on; run sync, then checkpoint --verify again",
                    ws.target
                ),
            ));
        }
        let latest = repo
            .history(ws, 1000)?
            .into_iter()
            .filter(|c| c.tree == head.tree)
            .find_map(|c| c.meta.verify);
        if latest.is_none_or(|v| v.exit_code != 0) {
            return Err(Error::new(
                "not_verified",
                "these exact files have no passing checkpoint --verify",
            ));
        }
    }

    let merge = repo.git.merge(&tip, &repo.as_change(&head.tree, base)?)?;
    if !merge.conflicts.is_empty() {
        return Err(conflict(
            &format!("nothing was landed: merging into {}", ws.target),
            merge.conflicts,
        ));
    }
    if merge.tree == repo.git.tree_of(&tip)? {
        return nothing();
    }

    let message = format!("{}\n", message.trim_end());
    let commit = repo
        .git
        .commit_tree(&merge.tree, &[&tip], &message, false)?;
    match repo.checkout_of(&ws.target)? {
        // Fast-forwarding also updates the files there, and git refuses if
        // that would overwrite local edits.
        Some(dir) => Git::at(dir)
            .run(&["merge", "--ff-only", "--no-autostash", "--quiet", &commit])
            .map(drop)
            .map_err(|e| Error::new("target_busy", format!("nothing was landed: {}", e.message)))?,
        None => {
            let branch = format!("refs/heads/{}", ws.target);
            repo.git
                .run(&["update-ref", "-m", "fit land", &branch, &commit, &tip])?;
        }
    }

    // The work has landed. Trouble from here on is a warning, not a failure.
    let advanced = (|| {
        repo.switch_files(ws, &head.tree, &merge.tree)?;
        repo.append(ws, &head, &merge.tree, Meta::new(ws, Kind::Land, &commit))?;
        repo.set_base(ws, &commit)
    })();
    let warning = advanced.err().map(|e| {
        format!(
            "landed, but the workspace was not moved forward (run sync): {}",
            e.message
        )
    });

    let mut text = format!("landed {} on {}", short(&commit), ws.target);
    if let Some(w) = &warning {
        text += &format!("\nwarning: {w}");
    }
    report(
        json!({
            "landed": true,
            "commit": commit,
            "target": ws.target,
            "checkpoint": head.id,
            "warning": warning,
        }),
        text,
    )
}

pub fn drop_workspace(repo: &Repo, ws: &Workspace) -> Result<Report> {
    let _ws_lock = repo.lock(&ws.name)?;
    let _repo_lock = repo.lock_repo()?;
    let exists = ws.path.exists();
    let head = if exists {
        repo.autosave(ws)?.0
    } else {
        repo.head(ws)?
    };

    // Keep the history under another ref first, so nothing can be lost.
    let kept = format!("refs/fit/dropped/{}/{}", ws.name, head.id);
    repo.git.run(&["update-ref", &kept, &head.id])?;
    if exists {
        let path = ws.path.to_string_lossy();
        repo.git
            .run(&["worktree", "remove", "--force", "--", &path])?;
    } else {
        repo.git.run(&["worktree", "prune"])?;
    }
    repo.git
        .run(&["update-ref", "-d", &Repo::ws_ref(&ws.name), &head.id])?;
    repo.forget(&ws.name)?;

    report(
        json!({ "dropped": ws.name, "head": head.id, "ref": kept }),
        format!(
            "dropped '{}'\n  to bring it back: fit spawn {} --onto {} --from {}",
            ws.name,
            ws.name,
            ws.target,
            short(&head.id)
        ),
    )
}
