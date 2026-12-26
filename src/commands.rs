use crate::error::{Error, Result};
use crate::git::{Expect, Git};
use crate::repo::{Checkpoint, Kind, Meta, Repo, Verify, Workspace, validate_name};
use serde_json::{Value, json};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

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

/// Apply `f` to every item on a few threads, keeping the order. Each workspace
/// needs its own git processes, so waiting for them one by one is wasteful.
fn in_parallel<T: Sync, R: Send>(
    items: &[T],
    f: impl Fn(&T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(items.len());
    if threads <= 1 {
        return items.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let mut done: Vec<(usize, Result<R>)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else {
                            return mine;
                        };
                        mine.push((i, f(item)));
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .collect()
    });
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, result)| result).collect()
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
    repo.init_index(ws, base)?;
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
    let found = in_parallel(&repo.workspaces()?, |ws| {
        let _lock = repo.lock(&ws.name)?;
        if repo.find(&ws.name)?.is_none() {
            return Ok(None); // dropped while we waited
        }
        let head = repo.head(ws)?;
        let base = &head.meta.base;
        let missing = !ws.path.exists();
        let tree = if missing {
            head.tree.clone()
        } else {
            repo.snapshot(ws)?
        };
        let changed = repo.git.changed_files(base, &tree)?;
        let behind = repo
            .branch_tip(&ws.target)
            .and_then(|tip| repo.git.count_ahead(base, &tip))
            .ok();
        let text = format!(
            "{}  {} changed, {} behind {}{}\n  {}\n",
            ws.name,
            changed.len(),
            behind.map_or("?".into(), |n| n.to_string()),
            ws.target,
            if missing { "  (directory missing)" } else { "" },
            ws.path.display()
        );
        let row = json!({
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
        });
        Ok(Some((row, text)))
    })?;
    let (rows, texts): (Vec<Value>, Vec<String>) = found.into_iter().flatten().unzip();
    let mut text = texts.concat();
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
            if !repo.git.is_ancestor(&c.id, &head.id)? {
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
            .update_ref(&Repo::ws_ref(&ws.name), &head.id, Expect::Id(&new.id))?;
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
        base: String,
    }
    let mut skipped = Vec::new();
    let mut live = Vec::new();
    let found = in_parallel(&repo.workspaces()?, |ws| {
        let _lock = repo.lock(&ws.name)?;
        if repo.find(&ws.name)?.is_none() {
            return Ok(None);
        }
        if !ws.path.exists() {
            return Ok(Some(Err(ws.name.clone())));
        }
        let base = repo.head(ws)?.meta.base;
        let tree = repo.snapshot(ws)?;
        Ok(Some(Ok(Live {
            files: repo.git.changed_files(&base, &tree)?,
            change: repo.as_change(&tree, &base)?,
            base,
            ws: ws.clone(),
        })))
    })?;
    for item in found.into_iter().flatten() {
        match item {
            Ok(l) => live.push(l),
            Err(name) => skipped.push(name),
        }
    }

    let mut text = String::new();
    let mut with_target = Vec::new();
    let changed: Vec<&Live> = live.iter().filter(|l| !l.files.is_empty()).collect();
    let landed = in_parallel(&changed, |l| {
        let Ok(tip) = repo.branch_tip(&l.ws.target) else {
            return Ok(None);
        };
        if tip == l.base {
            return Ok(Some(Vec::new()));
        }
        Ok(Some(repo.git.merge(&tip, &l.change)?.conflicts))
    })?;
    for (l, files) in changed.iter().zip(landed) {
        let Some(files) = files else {
            skipped.push(l.ws.name.clone());
            continue;
        };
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

    let mut sharing = Vec::new();
    for (i, a) in live.iter().enumerate() {
        for b in &live[i + 1..] {
            let shared: Vec<_> = a.files.iter().filter(|f| b.files.contains(f)).collect();
            if !shared.is_empty() {
                sharing.push((a, b, shared));
            }
        }
    }
    let merged = in_parallel(&sharing, |(a, b, shared)| {
        let mut conflicts = repo.git.merge(&a.change, &b.change)?.conflicts;
        conflicts.retain(|f| shared.contains(&f));
        Ok(conflicts)
    })?;
    let mut pairs = Vec::new();
    for ((a, b, shared), conflicts) in sharing.iter().zip(merged) {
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
    let merge = repo.merge_change(&tip, &head.tree, &head.meta.base)?;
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

    let merge = repo.merge_change(&tip, &head.tree, base)?;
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
    repo.git.update_ref(&kept, &head.id, Expect::Anything)?;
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
