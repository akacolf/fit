use crate::change::from_top;
use crate::claims;
use crate::copy::copy;
use crate::crash::step;
use crate::env::{self, Env};
use crate::error::{Error, Result};
use crate::evolve;
use crate::files;
use crate::git::{By, Expect, Git, letters, tree_at};
use crate::hooks;
use crate::known::Known;
use crate::queue::{self, Answer, Request};
use crate::remote;
use crate::repo::{
    Checkpoint, Kind, Lock, Meta, Prepared, Repo, Verify, Workspace, prepare_state, workspace_name,
};
use crate::rewritten::Start;
use crate::signoff::SignOff;
use crate::store::Index;
use crate::verify::{run_logged, run_shown};
use crate::worktree;
use serde_json::{Value, json};
use std::fs;
use std::io::IsTerminal;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// What a command prints: JSON for agents, text for people.
pub struct Report {
    pub json: Value,
    pub text: String,
}

pub fn report(json: Value, text: impl Into<String>) -> Result<Report> {
    Ok(Report {
        json,
        text: text.into(),
    })
}

pub fn short(id: &str) -> &str {
    &id[..id.len().min(10)]
}

/// `target_commit` is the version of the target that the files conflict with.
pub fn conflict(what: &str, files: Vec<String>, target_commit: &str) -> Error {
    let why = format!("{what} conflicts in: {}", files.join(", "));
    Error::new("conflict", why).with(json!({ "files": files, "target_commit": target_commit }))
}

/// Say where to look at a conflict. This is for whoever ran the command, who can be
/// somewhere else than the process that found it.
pub fn see_conflicts(repo: &Repo, ws: &Workspace, mut e: Error) -> Error {
    if e.code == "conflict" {
        e.message += &format!(" (see `fit conflicts{}`)", repo.flag(ws));
    }
    e
}

/// Apply `f` to every item on a few threads, keeping the order. Each workspace
/// needs its own git processes, so waiting for them one by one is wasteful.
pub fn in_parallel<T: Sync, R: Send>(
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
    pub only: Vec<String>,
    pub agent: Option<String>,
    /// A command to prepare it with.
    pub setup: Option<String>,
}

pub fn spawn(repo: &Repo, cwd: &Path, mut args: Spawn) -> Result<Report> {
    args.name = workspace_name(&args.name)?;
    let ws_lock = repo.lock(&args.name)?;
    let lock = repo.lock_repo()?;
    check_free(repo, &args.name)?;
    spawn_locked(repo, cwd, args, ws_lock, lock)
}

/// Create a branch at `from`, and a workspace of the same name that lands on it. Slashes in
/// the name of the branch are dashes in that of the workspace.
pub fn start(repo: &Repo, cwd: &Path, from: Option<String>, mut args: Spawn) -> Result<Report> {
    let name = args.name;
    args.name = workspace_name(&name)?;
    let ws_lock = repo.lock(&args.name)?;
    let lock = repo.lock_repo()?;
    check_free(repo, &args.name)?;
    let tip = remote::make_branch(repo, cwd, &name, from).map_err(|mut e| {
        if e.code == "branch_exists" {
            e.message += &format!("; to work on it: fit spawn {name} --onto {name}");
        }
        e
    })?;
    args.onto = Some(name.clone());
    let mut done = spawn_locked(repo, cwd, args, ws_lock, lock).inspect_err(|_| {
        // Leave nothing half-made here either.
        let branch = format!("refs/heads/{name}");
        let _ = repo.git.delete_ref(&branch, Some(&tip));
    })?;
    done.json["branch_created"] = true.into();
    Ok(done)
}

fn check_free(repo: &Repo, name: &str) -> Result<()> {
    match repo.find(name)? {
        None => Ok(()),
        Some(existing) => Err(Error::new(
            "workspace_exists",
            format!("workspace '{name}' already exists"),
        )
        .with(json!({ "path": existing.path }))),
    }
}

/// `lock` is the one on the repository, which is released while files are written: with many
/// agents, someone is always waiting for it.
fn spawn_locked(repo: &Repo, cwd: &Path, args: Spawn, ws_lock: Lock, lock: Lock) -> Result<Report> {
    let target = match args.onto {
        Some(branch) => branch,
        None => repo
            .default_branch(cwd)?
            .ok_or_else(|| Error::new("no_branch", "HEAD is detached; pass --onto <branch>"))?,
    };
    let tip = repo.branch_tip(&target).map_err(|_| {
        Error::new(
            "unknown_branch",
            format!(
                "branch '{target}' does not exist or has no commits yet; to create it: fit \
                 branch {target}"
            ),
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

    let mut only = Vec::new();
    // What the checkpoint added is not in its base.
    let files = origin.as_ref().map_or(&base, |c| &c.id);
    for dir in &args.only {
        only.push(check_only(repo, files, dir)?);
    }

    let path = match args.path {
        Some(p) => cwd.join(p),
        None => repo.make_home()?.join(&args.name),
    };
    let mut place = path.clone();
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        fs::create_dir_all(parent)?;
        place = crate::sys::canonicalize(parent)?.join(name);
    }
    let mut ws = Workspace {
        name: args.name,
        path: place,
        target,
        agent: args.agent,
        warm: args.warm,
        only,
    };
    // What has to reach the disk goes first, while there is little to write.
    let port = env::port(repo, &ws.name)?;
    let mut ready = match origin {
        None => Some(repo.announce(&ws, &base)?),
        Some(_) => None,
    };
    step("announced");
    let made = worktree::add(&repo.git, &path, &base, &repo.root, &ws.only, lock)
        .and_then(|_| Ok(crate::sys::canonicalize(&path)?));
    match made {
        Ok(real) if real == ws.path => {}
        // A link leads there, so what was prepared is wrong.
        Ok(real) => {
            ws.path = real;
            if let Some((_, file)) = &mut ready {
                *file = prepare_state(&repo.state_file(&ws.name), &ws)?;
            }
        }
        Err(e) => {
            if ready.is_some() {
                let _ = repo.git.delete_ref(&Repo::ws_ref(&ws.name), None);
                let _ = repo.forget(&ws.name);
            }
            return Err(e);
        }
    }
    let created = populate(repo, &ws, &base, origin.as_ref(), ready);
    let head = match created {
        Ok(head) => head,
        Err(e) => {
            // Leave nothing half-made, so the same command can be retried.
            let _ = worktree::remove(&repo.git, &ws.path);
            let _ = repo.git.delete_ref(&Repo::ws_ref(&ws.name), None);
            let _ = repo.forget(&ws.name);
            return Err(e);
        }
    };

    drop(ws_lock);
    if let Some(command) = &args.setup
        && let Err(e) = env::set_up(repo, &ws, command)
    {
        // What it did outside of the workspace has to go as well.
        if let Err(trouble) = drop_workspace(repo, &ws, true) {
            eprintln!("warning: {} was not removed: {}", ws.name, trouble.message);
        }
        return Err(e);
    }

    let mut text = format!(
        "spawned '{}' at {}\n  lands on {} (based on {})",
        ws.name,
        ws.path.display(),
        ws.target,
        short(&base)
    );
    if let Some(port) = port {
        text += &format!("\n  has ports {port} to {}", port + env::PORTS - 1);
    }
    report(
        json!({
            "workspace": ws,
            "base": base,
            "head": head.id,
            "port": port,
            "setup": args.setup,
        }),
        text,
    )
}

fn populate(
    repo: &Repo,
    ws: &Workspace,
    base: &str,
    origin: Option<&Checkpoint>,
    ready: Option<(Checkpoint, Prepared)>,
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
    for dir in &ws.warm {
        copy(&repo.root.join(dir), &ws.path.join(dir))?;
    }
    // Until it is saved, whoever deletes or renames a branch does not know that this
    // workspace lands on it.
    let _lock = repo.lock_repo()?;
    if repo.branch_tip(&ws.target).is_err() {
        return Err(Error::new(
            "unknown_branch",
            format!("branch '{}' was deleted meanwhile", ws.target),
        ));
    }
    if let Some((head, file)) = ready {
        repo.reveal(ws, &head)?;
        file.put()?;
        return Ok(head);
    }
    let head = repo.write(ws, &tree, &[parent], None, Meta::new(ws, Kind::Spawn, base))?;
    repo.reveal(ws, &head)?;
    repo.save(ws)?;
    Ok(head)
}

/// The name git has for a directory that is given to `--only`.
pub fn check_only(repo: &Repo, commit: &str, dir: &str) -> Result<String> {
    let bad = |why: &str| Error::new("invalid_only_path", format!("--only {dir}: {why}"));
    let mut parts = Vec::new();
    for part in Path::new(dir).components() {
        match part {
            Component::Normal(name) => parts.push(name.to_string_lossy()),
            Component::CurDir => {}
            _ => return Err(bad("must be relative to the repository root")),
        }
    }
    if parts.is_empty() {
        return Err(bad(
            "must name a directory; leave --only out to get all files",
        ));
    }
    let name = parts.join("/");
    match repo.git.entry(commit, &name)? {
        Some((mode, _)) if mode == "040000" => Ok(name),
        Some(_) => Err(bad("is not a directory")),
        None => Err(bad(&format!("does not exist in {}", short(commit)))),
    }
}

pub fn check_warm(repo: &Repo, path: &Path) -> Result<()> {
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
    if !repo.git.is_ignored(path)? {
        return Err(Error::new(
            "invalid_warm_path",
            format!("--warm {shown}: only git-ignored paths can be warmed"),
        ));
    }
    Ok(())
}

pub fn list(repo: &Repo) -> Result<Report> {
    let claims = claims::all(repo)?;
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
        // The others can be listed even if nobody knows this about one of them.
        let changed = match Start::now(repo, ws, &head) {
            Err(e) if e.code == "base_missing" => None,
            start => Some(repo.git.changed_files(&start?.from, &tree)?),
        };
        let behind = repo
            .branch_tip(&ws.target)
            .and_then(|tip| repo.git.count_ahead(base, &tip))
            .ok();
        let claimed: Vec<&str> = claims
            .iter()
            .filter(|c| c.workspace == ws.name)
            .map(|c| c.task.as_str())
            .collect();
        let mut text = format!(
            "{}  {} changed, {} behind {}{}\n  {}\n",
            ws.name,
            changed.as_ref().map_or("?".into(), |c| c.len().to_string()),
            behind.map_or("?".into(), |n| n.to_string()),
            ws.target,
            if missing { "  (directory missing)" } else { "" },
            ws.path.display()
        );
        if !claimed.is_empty() {
            text += &format!("  claimed: {}\n", claimed.join(", "));
        }
        let row = json!({
            "name": ws.name,
            "path": ws.path,
            "target": ws.target,
            "agent": ws.agent,
            "claims": claimed,
            "port": env::known_port(repo, &ws.name)?,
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
    let damaged = repo.damaged_workspaces()?;
    let damaged: Vec<String> = damaged.into_iter().map(|e| e.message).collect();
    for why in &damaged {
        text = format!("{}\nwarning: {why}", text.trim_end());
    }
    report(json!({ "workspaces": rows, "damaged": damaged }), text)
}

pub struct CheckpointArgs {
    pub message: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub verify: Option<String>,
    /// Return the end of what the command prints instead of showing it.
    pub as_json: bool,
}

/// Show the end of what a failed command printed, and where the rest is.
pub fn show_failure(output: &str, log: Option<&str>) {
    if !output.is_empty() {
        eprintln!("{output}");
    }
    if let Some(log) = log {
        eprintln!("(all output: {log})");
    }
}

pub fn checkpoint(repo: &Repo, ws: &Workspace, args: CheckpointArgs) -> Result<Report> {
    let _busy = env::busy(repo, &ws.name)?;
    let lock = repo.lock(&ws.name)?;
    let base = repo.head(ws)?.meta.base;
    let tree = repo.snapshot(ws)?;
    drop(lock); // tests can be slow; do not block other commands meanwhile

    let mut verify = None;
    let (mut output, mut log) = (None, None);
    if let Some(command) = args.verify {
        let env = Env::of(repo, &ws.name)?;
        // Only a person at a terminal wants to watch all of it go by.
        let exit_code = if args.as_json || !std::io::stderr().is_terminal() {
            let logs = repo.state.join("logs");
            let outcome = run_logged(&ws.path, &command, &env, Duration::MAX, &logs)?;
            if !args.as_json && outcome.exit_code != 0 {
                show_failure(
                    &outcome.output,
                    outcome.log.as_deref().and_then(Path::to_str),
                );
            }
            (output, log) = (Some(outcome.output), outcome.log);
            outcome.exit_code
        } else {
            run_shown(&ws.path, &command, &env)?
        };
        verify = Some(Verify {
            command,
            exit_code,
            failed_before: 0,
        });
    }

    let _lock = repo.lock(&ws.name)?;
    // The result only counts for files that stayed the same all along.
    let mut changed = Vec::new();
    if verify.is_some() {
        let now = repo.snapshot(ws)?;
        if now != tree {
            changed = repo.git.changed_files(&tree, &now)?;
        }
    }
    let verify = verify.filter(|_| changed.is_empty());
    let head = repo.head(ws)?;
    if head.meta.base != base {
        return Err(Error::new(
            "workspace_changed",
            "the workspace was synced, landed or undone during verification; run checkpoint again",
        ));
    }
    let adds_info = |new: &Option<String>, old: &Option<String>| new.is_some() && new != old;
    let is_new = tree != head.tree
        || head.meta.kind == Kind::Watch
        || verify.is_some()
        || adds_info(&args.message, &head.meta.message)
        || adds_info(&args.agent, &head.meta.agent)
        || adds_info(&args.model, &head.meta.model)
        || adds_info(&args.prompt, &head.meta.prompt);
    let untested = |saved: &Checkpoint| {
        Error::new(
            "changed_during_verify",
            format!(
                "saved {}, but it does not count as tested: these files changed during the run: {} \
                 (git-ignore them if the command creates them)",
                short(&saved.id),
                changed.join(", ")
            ),
        )
        .with(json!({ "checkpoint": saved, "files": changed }))
    };
    if !is_new {
        if !changed.is_empty() {
            return Err(untested(&head));
        }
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

    if !changed.is_empty() {
        return Err(untested(&new));
    }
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
        .with(json!({ "checkpoint": new, "output": output, "log": log })));
    }
    let verified = if new.meta.verify.is_some() {
        " (verified)"
    } else {
        ""
    };
    let text = format!("checkpoint {}{verified}", short(&new.id));
    report(json!({ "checkpoint": new, "created": true }), text)
}

/// Enough history for any question about a single workspace.
const DEEP: usize = 10_000;

/// The newest checkpoints of a workspace.
struct Newest {
    checkpoints: Vec<Checkpoint>,
    /// There are older ones, which the limit leaves out.
    more: bool,
    hidden: usize,
}

impl Newest {
    fn of(repo: &Repo, ws: &Workspace, limit: usize, all: bool) -> Result<Newest> {
        // Background saves would drown out the rest.
        let all = all || ws.is_main();
        let deep = if all { limit.saturating_add(1) } else { DEEP };
        let mut checkpoints = repo.history(ws, deep)?;
        let mut hidden = 0;
        if !all {
            let before = checkpoints.len();
            checkpoints.retain(|c| c.meta.kind != Kind::Watch);
            hidden = before - checkpoints.len();
        }
        let more = checkpoints.len() > limit;
        checkpoints.truncate(limit);
        Ok(Newest {
            checkpoints,
            more,
            hidden,
        })
    }

    fn text(&self) -> String {
        let mut text = String::new();
        for c in &self.checkpoints {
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
        if self.hidden > 0 {
            text += &format!("({} background saves not shown; use --all)\n", self.hidden);
        }
        text
    }
}

pub fn log(repo: &Repo, ws: &Workspace, limit: Option<usize>, all: bool) -> Result<Report> {
    let newest = Newest::of(repo, ws, limit.unwrap_or(50), all)?;
    let text = newest.text();
    report(
        json!({ "checkpoints": newest.checkpoints, "hidden_saves": newest.hidden }),
        text,
    )
}

/// Outside of a workspace there is none to prefer, so show a little of each.
pub fn log_of_each(repo: &Repo, limit: Option<usize>, all: bool) -> Result<Report> {
    let (mut text, mut rows) = (String::new(), Vec::new());
    for ws in repo.workspaces()? {
        let newest = Newest::of(repo, &ws, limit.unwrap_or(5), all)?;
        text += &format!("workspace {}\n{}", ws.name, newest.text());
        if newest.more {
            text += &format!("(older ones not shown; use fit log {})\n", ws.name);
        }
        rows.push(json!({
            "workspace": ws.name, "checkpoints": newest.checkpoints,
            "hidden_saves": newest.hidden, "more": newest.more,
        }));
    }
    if rows.is_empty() {
        text += "there are no workspaces, and so no checkpoints\n";
    }
    text += "for commits: fit history\n";
    if !repo.is_bare() {
        text += "for the main working tree: fit log --main\n";
    }
    report(json!({ "workspaces": rows }), text)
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
                while at.tree == tree || (at.meta.kind == Kind::Watch && !ws.is_main()) {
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
    if let Err(e) = repo.switch_back(ws, &head.tree, &goal.tree, &head.meta.base) {
        repo.git
            .update_ref(&Repo::ws_ref(&ws.name), &head.id, Expect::Id(&new.id))?;
        return Err(e);
    }
    // In the main working tree, which commit is checked out is not ours to change.
    if goal.meta.base != head.meta.base && !ws.is_main() {
        repo.set_base(ws, &goal.meta.base)?;
    }
    repo.reveal(ws, &new)?;

    let place = if ws.is_main() {
        "--main".to_string()
    } else {
        format!("--workspace {}", ws.name)
    };
    let text = format!(
        "restored {}\n  to reverse this: fit undo {place} --to {}",
        short(&goal.id),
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

pub fn overlaps(repo: &Repo) -> Result<Report> {
    struct Live {
        ws: Workspace,
        files: Vec<String>,
        change: String,
        base: String,
        tree: String,
        /// The conflicts with the target, if it was rewritten.
        clash: Option<Vec<String>>,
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
        let head = repo.head(ws)?;
        let mut tree = repo.snapshot(ws)?;
        let start = match Start::now(repo, ws, &head) {
            Err(e) if e.code == "base_missing" => return Ok(Some(Err(ws.name.clone()))),
            start => start?,
        };
        let mut base = head.meta.base;
        let files = repo.git.changed_files(&start.from, &tree)?;
        let mut clash = None;
        if start.is_rewritten() {
            // What the target lost is not a change of this workspace, so put its own changes on
            // the target, if they fit there.
            let tip = repo.branch_tip(&ws.target)?;
            let merge = repo.merge_change(&tip, &tree, &start.from)?;
            if merge.conflicts.is_empty() {
                (base, tree) = (tip, merge.tree);
            }
            clash = Some(merge.conflicts);
        }
        Ok(Some(Ok(Live {
            files,
            change: repo.as_change(&tree, &base)?,
            base,
            tree,
            clash,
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
    let mut sharing = Vec::new();
    for (i, a) in live.iter().enumerate() {
        for b in &live[i + 1..] {
            let shared: Vec<_> = a.files.iter().filter(|f| b.files.contains(f)).collect();
            if !shared.is_empty() {
                sharing.push((a, b, shared));
            }
        }
    }
    let known = Known::new(repo, live.iter().flat_map(|l| &l.files));
    let landed = in_parallel(&changed, |l| {
        let Ok(tip) = repo.branch_tip(&l.ws.target) else {
            return Ok(None);
        };
        if l.clash.is_some() {
            return Ok(l.clash.clone());
        }
        if tip == l.base {
            return Ok(Some(Vec::new()));
        }
        let merge = || Ok(repo.git.merge(&tip, &l.change)?.conflicts);
        known.conflicts(&[&tip, &l.base, &l.tree], merge).map(Some)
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

    let merged = in_parallel(&sharing, |(a, b, shared)| {
        let merge = || Ok(repo.git.merge(&a.change, &b.change)?.conflicts);
        let mut conflicts = known.conflicts(&[&a.base, &a.tree, &b.base, &b.tree], merge)?;
        conflicts.retain(|f| shared.contains(&f));
        Ok(conflicts)
    })?;
    known.save();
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
            json!({ "synced": false, "base": tip, "rewritten": null }),
            format!("already up to date with {}", ws.target),
        );
    }
    let start = Start::now(repo, ws, &head)?;
    let merge = repo.merge_change(&tip, &head.tree, &start.from)?;
    if !merge.conflicts.is_empty() {
        let what = format!("nothing was changed: syncing with {}", ws.target);
        let found = conflict(&what, merge.conflicts, &tip);
        return Err(start.explain(see_conflicts(repo, ws, found)));
    }
    let new = move_to(repo, ws, &head, &merge.tree, &tip)?;
    report(
        json!({ "synced": true, "base": tip, "head": new.id, "rewritten": start.json() }),
        format!(
            "synced with {} at {}{}",
            ws.target,
            short(&tip),
            start.text()
        ),
    )
}

/// Give a workspace the files `tree`, which have the target's `base` merged in.
pub fn move_to(
    repo: &Repo,
    ws: &Workspace,
    head: &Checkpoint,
    tree: &str,
    base: &str,
) -> Result<Checkpoint> {
    repo.move_forward(ws, head, tree, Meta::new(ws, Kind::Sync, base))
}

pub struct Land {
    pub message: String,
    /// Only what changed at these paths, unless there are none.
    pub paths: Vec<String>,
    pub signoff: SignOff,
    /// Run the hooks that git runs before a commit.
    pub hooks: bool,
    pub verified: bool,
    pub verify: Option<String>,
    pub timeout_secs: u64,
    pub reruns: u32,
    pub jobs: usize,
    /// What fit chose by itself, and why.
    pub tuned: Vec<String>,
}

fn nothing_to_land(ws: &Workspace, start: &Start) -> Result<Report> {
    report(
        json!({ "landed": false, "target": ws.target, "rewritten": start.json() }),
        format!("nothing to land{}", start.text()),
    )
}

pub fn land(repo: &Repo, ws: &Workspace, args: Land) -> Result<Report> {
    if args.message.trim().is_empty() {
        return Err(Error::new("empty_message", "the commit message is empty"));
    }
    let _busy = env::busy(repo, &ws.name)?;
    // Before the hooks, as one of them may check for it.
    let message = args.signoff.apply(&repo.git, &args.message)?;
    let mut message = format!("{}\n", message.trim_end());
    let mut checked = None;
    if args.hooks
        && let Some((said, tree)) = ask_hooks(repo, ws, &message, &args.paths)?
    {
        message = format!("{}\n", said.trim_end());
        checked = Some(tree);
        if message.trim().is_empty() {
            return Err(Error::new("empty_message", "a hook emptied the message"));
        }
    }
    let checked = checked.as_deref();
    let landed = match args.verify {
        Some(command) => {
            let limits = (args.timeout_secs, args.reruns, args.jobs);
            land_tested(repo, ws, message, command, limits, (&args.paths, checked))
        }
        None => land_now(repo, ws, &message, args.verified, (&args.paths, checked)),
    };
    // Now, and not at the end of a `deliver`, which waits for checks first.
    hooks::tell_now();
    let mut landed = landed?;
    if !args.paths.is_empty() {
        tell_rest(repo, ws, &mut landed);
    }
    crate::gc::if_needed(repo);
    crate::retro::tell(repo, &mut landed);
    for why in &args.tuned {
        landed.text += &format!("\ntuned: {why}");
    }
    landed.json["tuned"] = args.tuned.into();
    Ok(landed)
}

/// The files of a workspace as if only what is at `paths` had changed since `base`. All of
/// them without any paths. What changed is what differs from `from`.
fn part_of(
    repo: &Repo,
    ws: &Workspace,
    head: &Checkpoint,
    paths: &[String],
    (from, base): (&str, &str),
) -> Result<String> {
    if paths.is_empty() {
        return Ok(head.tree.clone());
    }
    let (mut gone, mut there) = (Vec::new(), Vec::new());
    for given in paths {
        let path = from_top(ws, given)?;
        let only: Vec<String> = Some(path).filter(|p| !p.is_empty()).into_iter().collect();
        let changed = repo.git.compare(from, &head.tree, &only, false, letters)?;
        if changed.is_empty() {
            return Err(Error::new(
                "unknown_file",
                format!(
                    "nothing was landed: nothing changed at {given} (give paths from the top of \
                     the workspace)"
                ),
            ));
        }
        for (_, file) in changed {
            match repo.git.entry(&head.tree, &file)? {
                Some((mode, id)) => there.extend(format!("{mode} {id}\t{file}\0").bytes()),
                None => {
                    let none = "0".repeat(base.len());
                    gone.extend(format!("0 {none}\t{file}\0").bytes());
                }
            }
        }
    }
    // First what is gone: a directory can have taken the place of a file, or a file its.
    gone.append(&mut there);
    repo.git.edit_tree(base, &gone)
}

/// Say what `land --path` left in the workspace.
fn tell_rest(repo: &Repo, ws: &Workspace, landed: &mut Report) {
    let rest = || -> Result<Vec<String>> {
        let _lock = repo.lock(&ws.name)?;
        let base = repo.head(ws)?.meta.base;
        repo.git.changed_files(&base, &repo.snapshot(ws)?)
    };
    // It has landed, whatever comes of this.
    let rest = rest().unwrap_or_default();
    if !rest.is_empty() {
        landed.text += &format!("\nstill to land: {}", rest.join(", "));
    }
    landed.json["unlanded_files"] = rest.into();
}

/// Have the hooks for a new commit look at the workspace's changes. Returns the message and
/// the files they agreed to, or nothing if there are no hooks or no changes.
///
/// They run in the workspace, where the tools they need are, and not on the merged result:
/// what others landed is not for them to judge.
fn ask_hooks(
    repo: &Repo,
    ws: &Workspace,
    message: &str,
    paths: &[String],
) -> Result<Option<(String, String)>> {
    let here = Git::at(&ws.path).open()?;
    let any = hooks::Proposal {
        verb: "landed",
        index: None,
        main: &repo.root,
    };
    if !any.has_hooks(&here) {
        return Ok(None);
    }
    // The hooks get the changes and the message in files that all landings from here use.
    let _alone = repo.lock(&format!("_hooks-{}", ws.name))?;
    let mut before = None;
    // One that formats files changes them the first time, and agrees the second time.
    for _ in 0..2 {
        let (tree, index) = {
            // Released while they run, as they may use fit themselves.
            let _lock = repo.lock(&ws.name)?;
            let head = repo.autosave(ws)?.0;
            let from = Start::now(repo, ws, &head)?.from;
            // Hooks compare with the commit that is checked out.
            let part = part_of(repo, ws, &head, paths, (&from, &head.meta.base))?;
            if head.tree == repo.git.tree_of(&from)? {
                return Ok(None);
            }
            let index = repo.index_for_hooks(ws)?;
            if part != head.tree {
                // As after `git add` of only these paths.
                let mut staged = Index::open_ext(&index, here.object_format())?;
                staged.read_tree(&tree_at(&here, &part)?)?;
                staged.write()?;
            }
            (head.tree, index)
        };
        let proposal = hooks::Proposal {
            index: Some(&index),
            ..any
        };
        let answer = proposal.check(&here, message);
        let _ = std::fs::remove_file(&index);
        let answer = answer?;
        let _lock = repo.lock(&ws.name)?;
        let now = repo.autosave(ws)?.0.tree;
        if now == tree {
            return Ok(Some((answer, tree)));
        }
        before = Some((tree, now));
    }
    let (old, new) = before.expect("it ran at least once");
    let files = repo.git.changes(&old, &new)?;
    Err(edited_since(files.into_iter().map(|(_, path)| path)))
}

fn edited_since(files: impl Iterator<Item = String>) -> Error {
    let files: Vec<String> = files.collect();
    Error::new(
        "changed_during_hooks",
        format!(
            "nothing was landed: files changed while the commit hooks looked at them: {}; land \
             again, or if a hook changes them every time, add --no-hooks",
            files.join(", ")
        ),
    )
    .with(json!({ "files": files }))
}

/// Refuse files that the hooks have not seen.
fn still_checked(repo: &Repo, head: &Checkpoint, checked: Option<&str>) -> Result<()> {
    match checked {
        Some(tree) if tree != head.tree => {
            let files = repo.git.changes(tree, &head.tree)?;
            Err(edited_since(files.into_iter().map(|(_, path)| path)))
        }
        _ => Ok(()),
    }
}

fn land_tested(
    repo: &Repo,
    ws: &Workspace,
    message: String,
    command: String,
    (timeout_secs, reruns, jobs): (u64, u32, usize),
    (paths, checked): (&[String], Option<&str>),
) -> Result<Report> {
    let head = {
        // Released before the tests, so the agent can go on working.
        let _lock = repo.lock(&ws.name)?;
        repo.autosave(ws)?.0
    };
    let start = Start::now(repo, ws, &head)?;
    let from = start.from.as_str();
    if head.tree == repo.git.tree_of(from)? {
        return nothing_to_land(ws, &start);
    }
    let sent = part_of(repo, ws, &head, paths, (from, from))?;
    still_checked(repo, &head, checked)?;
    evolve::may_land(repo, ws, &head)?;
    let answer = queue::submit(
        repo,
        &Request {
            ws: ws.clone(),
            head: head.id.clone(),
            tree: sent.clone(),
            base: head.meta.base.clone(),
            message,
            command: command.clone(),
            timeout_secs,
            reruns,
            jobs,
            author: repo.git.identity("AUTHOR")?,
            committer: repo.git.identity("COMMITTER")?,
        },
    )?;
    step("answered");
    // The target can have been rewritten while this waited for its turn.
    let start_at = |tip: &str| {
        let base = &head.meta.base;
        Start::of(repo, &ws.target, (&head.id, base), tip)
    };
    let (commit, tree, batch, failed_before) = match answer {
        Answer::Landed {
            commit,
            tree,
            batch,
            failed_before,
        } => (commit, tree, batch, failed_before),
        Answer::Nothing => return nothing_to_land(ws, &start),
        Answer::Refused {
            code,
            message,
            details,
        } => {
            let output = details["output"].as_str().unwrap_or_default();
            show_failure(output, details["log"].as_str());
            let refused = see_conflicts(repo, ws, Answer::into_error(&code, message, details));
            let tip = refused.details["target_commit"].as_str().map(start_at);
            return Err(match tip {
                Some(Ok(start)) => start.explain(refused),
                _ => refused,
            });
        }
    };
    let _lock = repo.lock(&ws.name)?;
    let verify = Verify {
        command,
        exit_code: 0,
        failed_before,
    };
    let advanced = match repo.find(&ws.name)? {
        Some(ws) => repo.autosave(&ws).and_then(|(now, _)| {
            // Moving on to the landed commit is only right for what was sent
            // plus later edits. After an undo past a sync, or in a new
            // workspace of the same name, files that others landed would be
            // missing, and the next landing would delete them.
            if now.meta.base != head.meta.base || !repo.git.is_ancestor(&head.id, &now.id)? {
                return Err(Error::new(
                    "workspace_changed",
                    "it was synced, undone or replaced during the tests",
                ));
            }
            follow(repo, &ws, &now, &sent, &commit, &tree)
        }),
        None => Ok(()), // dropped meanwhile
    };
    let start = start_at(&commit).ok();
    landed(
        repo,
        ws,
        &head,
        (&commit, start.as_ref()),
        advanced,
        Some((verify, batch)),
    )
}

/// Move a workspace whose files `sent` have landed as `commit` with files `tree`
/// onto that commit, keeping what was edited since.
fn follow(
    repo: &Repo,
    ws: &Workspace,
    now: &Checkpoint,
    sent: &str,
    commit: &str,
    tree: &str,
) -> Result<()> {
    let mut goal = tree.to_string();
    if now.tree != sent {
        let merge = repo.merge_trees(sent, tree, &now.tree)?;
        if !merge.conflicts.is_empty() {
            let found = conflict("newer edits", merge.conflicts, commit);
            return Err(see_conflicts(repo, ws, found));
        }
        goal = merge.tree;
    }
    repo.move_forward(ws, now, &goal, Meta::new(ws, Kind::Land, commit))
        .map(drop)
}

/// The work has landed. Trouble after that is a warning, not a failure.
fn landed(
    repo: &Repo,
    ws: &Workspace,
    head: &Checkpoint,
    (commit, start): (&str, Option<&Start>),
    advanced: Result<()>,
    tested: Option<(Verify, usize)>,
) -> Result<Report> {
    evolve::landed(repo, ws, commit);
    let warning = advanced.err().map(|e| {
        format!(
            "landed, but the workspace was not moved forward (run fit sync{}): {}",
            repo.flag(ws),
            e.message
        )
    });
    let mut text = format!("landed {} on {}", short(commit), ws.target);
    if let Some((v, batch)) = &tested {
        text += &format!(", tested with `{}`", v.command);
        if *batch > 1 {
            text += &format!(" together with {} other changes", batch - 1);
        }
        if v.failed_before > 0 {
            let times = v.failed_before;
            text += &format!("\nwarning: flaky: it failed {times} times on the same files first");
        }
    }
    if let Some(start) = start {
        text += &start.text();
    }
    if let Some(w) = &warning {
        text += &format!("\nwarning: {w}");
    }
    let (verify, batch) = tested.unzip();
    report(
        json!({
            "landed": true,
            "commit": commit,
            "target": ws.target,
            "checkpoint": head.id,
            "verify": verify,
            "batch": batch,
            "warning": warning,
            "rewritten": start.map(Start::json),
        }),
        text,
    )
}

fn land_now(
    repo: &Repo,
    ws: &Workspace,
    message: &str,
    verified: bool,
    (paths, checked): (&[String], Option<&str>),
) -> Result<Report> {
    let _ws_lock = repo.lock(&ws.name)?;
    // This looks at every file, so others should not have to wait for it.
    let (head, _) = repo.autosave(ws)?;
    let lock = repo.lock_repo()?;

    let tip = repo.branch_tip(&ws.target)?;
    let base = &head.meta.base;
    let start = Start::of(repo, &ws.target, (&head.id, base), &tip)?;
    let from = start.from.as_str();
    if head.tree == repo.git.tree_of(from)? {
        return nothing_to_land(ws, &start);
    }
    let sent = part_of(repo, ws, &head, paths, (from, from))?;
    still_checked(repo, &head, checked)?;
    evolve::may_land(repo, ws, &head)?;

    let mut proof = None;
    if verified {
        // Only exact matches count: what was tested is what gets landed.
        if tip != *base {
            let flag = repo.flag(ws);
            return Err(Error::new(
                "not_verified",
                format!(
                    "{} has moved on; run fit sync{flag}, then fit checkpoint{flag} --verify \
                     <command> again",
                    ws.target
                ),
            ));
        }
        let latest = repo
            .history(ws, DEEP)?
            .into_iter()
            .filter(|c| c.tree == head.tree)
            .find_map(|c| c.meta.verify);
        proof = latest.filter(|v| v.exit_code == 0);
        if proof.is_none() {
            return Err(Error::new(
                "not_verified",
                format!(
                    "these exact files have no passing test; run fit checkpoint{} --verify \
                     <command> first",
                    repo.flag(ws)
                ),
            ));
        }
    }

    let merge = repo.merge_change(&tip, &sent, from)?;
    if !merge.conflicts.is_empty() {
        let what = format!("nothing was landed: merging into {}", ws.target);
        let found = conflict(&what, merge.conflicts, &tip);
        return Err(start.explain(see_conflicts(repo, ws, found)));
    }
    if merge.tree == repo.git.tree_of(&tip)? {
        return nothing_to_land(ws, &start);
    }

    let commit = repo
        .git
        .commit_tree(&merge.tree, &[&tip], message, By::User)?;
    repo.record_landing(ws, &head.id, &commit, &merge.tree, message, proof)?;
    if let Err(e) = repo.advance_branch(&ws.target, &tip, &commit) {
        repo.forget_landing(&commit);
        return Err(e);
    }
    drop(lock);
    let advanced = follow(repo, ws, &head, &sent, &commit, &merge.tree);
    landed(repo, ws, &head, (&commit, Some(&start)), advanced, None)
}

/// Whether all that a workspace has is on its target branch. The caller holds its lock.
fn has_unlanded(repo: &Repo, ws: &Workspace) -> Result<bool> {
    let head = repo.head(ws)?;
    let tree = match ws.path.exists() {
        true => repo.snapshot(ws)?,
        false => head.tree.clone(),
    };
    let start = Start::now(repo, ws, &head)?;
    if !start.is_rewritten() {
        return Ok(tree != repo.git.tree_of(&start.from)?);
    }
    // The target can have the same work in other commits, as after a rebase.
    let tip = repo.branch_tip(&ws.target)?;
    let merge = repo.merge_change(&tip, &tree, &start.from)?;
    Ok(!merge.conflicts.is_empty() || merge.tree != repo.git.tree_of(&tip)?)
}

/// Why a workspace is not one that has done its work.
fn unfinished(repo: &Repo, ws: &Workspace, idle_secs: u64) -> Result<Option<&'static str>> {
    if env::last_active(repo, ws)? + idle_secs > env::now() {
        return Ok(Some("active"));
    }
    let _lock = repo.lock(&ws.name)?;
    if !repo.has_workspace(&ws.name) {
        return Ok(Some("dropped by someone else"));
    }
    if has_unlanded(repo, ws)? {
        return Ok(Some("has changes that have not landed"));
    }
    let landed = repo
        .history(ws, DEEP)?
        .iter()
        .any(|c| c.meta.kind == Kind::Land);
    Ok((!landed).then_some("nothing has landed from it"))
}

/// Remove the workspaces whose work has landed and that nobody has used for a while.
pub fn drop_landed(repo: &Repo, idle_secs: u64, teardown: bool) -> Result<Report> {
    let here = repo.current()?.map(|ws| ws.name);
    let (mut gone, mut kept, mut texts) = (Vec::new(), Vec::new(), Vec::new());
    for ws in repo.workspaces()? {
        let why = match here.as_ref() == Some(&ws.name) {
            true => Some("you are in it"),
            false => unfinished(repo, &ws, idle_secs)?,
        };
        let why = match why {
            Some(why) => why.to_string(),
            None => match drop_if(repo, &ws, teardown, true) {
                Ok(done) => {
                    texts.push(done.text);
                    gone.push(done.json);
                    continue;
                }
                // The others can go all the same.
                Err(e) => e.message,
            },
        };
        texts.push(format!("kept '{}': {why}", ws.name));
        kept.push(json!({ "workspace": ws.name, "reason": why }));
    }
    if texts.is_empty() {
        texts.push("no workspaces".into());
    }
    report(
        json!({ "workspaces": gone, "kept": kept }),
        texts.join("\n"),
    )
}

pub fn drop_workspace(repo: &Repo, ws: &Workspace, teardown: bool) -> Result<Report> {
    drop_if(repo, ws, teardown, false)
}

/// Remove workspaces, and then their branches if `delete_branch`. A branch that has to stay is
/// no reason to say that the workspace did not go.
pub fn drop_workspaces(
    repo: &Repo,
    all: &[Workspace],
    teardown: bool,
    delete_branch: bool,
) -> Result<Report> {
    let mut done: Vec<Report> = Vec::new();
    for ws in all {
        let mut one = drop_workspace(repo, ws, teardown).map_err(|mut e| {
            if !done.is_empty() {
                let gone: Vec<&Value> = done.iter().map(|one| &one.json["dropped"]).collect();
                e.message += &format!(" (dropped before that: {})", json!(gone));
                e.details["dropped"] = json!(gone);
            }
            e
        })?;
        if delete_branch {
            let args = remote::Delete {
                force: false,
                push: false,
                remote: None,
            };
            let (deleted, text) = match remote::delete_branch(repo, &ws.target, args) {
                Ok(branch) => (true, branch.text),
                Err(e) => (
                    false,
                    format!("kept the branch {}: {}", ws.target, e.message),
                ),
            };
            one.json["branch_deleted"] = deleted.into();
            one.text += &format!("\n{text}");
        }
        done.push(one);
    }
    if done.len() == 1 {
        return Ok(done.remove(0));
    }
    let (rows, texts): (Vec<_>, Vec<_>) = done.into_iter().map(|r| (r.json, r.text)).unzip();
    report(json!({ "workspaces": rows }), texts.join("\n"))
}

/// Remove a workspace whose work was merged, unless something in it has not landed.
pub fn drop_delivered(repo: &Repo, ws: &Workspace) -> Result<Report> {
    drop_if(repo, ws, true, true)
}

/// Larger files that git ignores are not kept, nor more than so many.
const KEEP_BYTES: u64 = 10 * 1024 * 1024;
const KEEP_FILES: usize = 100;
/// How long the copies stay, as they can hold secrets.
const KEEP_DAYS: u64 = 30;

/// What `drop` did with the files that git ignores, which no checkpoint has.
#[derive(Default)]
struct Ignored {
    /// Where the copies are, if there are any.
    dir: Option<PathBuf>,
    kept: Vec<String>,
    deleted: Vec<String>,
}

/// Copy single files that git ignores, such as `.env` or a small database, to where they
/// survive the workspace. Directories that git ignores hold what was built or installed, and
/// go. So do files that the main working tree has just the same.
fn keep_ignored(repo: &Repo, ws: &Workspace, head: &str) -> Result<Ignored> {
    let (files, dirs) = files::ignored(&Git::at(&ws.path).open()?)?;
    let to = repo.state.join("dropped").join(&ws.name).join(short(head));
    let mut done = Ignored::default();
    for path in files {
        let (from, shown) = (ws.path.join(&path), path.display().to_string());
        let size = match fs::symlink_metadata(&from) {
            Ok(meta) if meta.is_file() => meta.len(),
            _ => continue, // a link, or gone since we looked
        };
        if size > KEEP_BYTES || done.kept.len() == KEEP_FILES {
            done.deleted.push(shown);
            continue;
        }
        let there = repo.root.join(&path);
        let same_size = fs::symlink_metadata(&there).is_ok_and(|m| m.is_file() && m.len() == size);
        if same_size && fs::read(&there)? == fs::read(&from)? {
            continue;
        }
        let copy = to.join(&path);
        fs::create_dir_all(copy.parent().unwrap_or(&to))?;
        // This keeps who may read it.
        fs::copy(&from, &copy)?;
        done.kept.push(shown);
        done.dir = Some(to.clone());
    }
    done.deleted
        .extend(dirs.iter().map(|dir| format!("{}/", dir.display())));
    Ok(done)
}

/// Remove copies that `keep_ignored` made long ago. What cannot be removed now is tried again
/// by the next `drop`.
fn remove_old_copies(repo: &Repo) {
    let below = |dir: &Path| fs::read_dir(dir).into_iter().flatten().flatten();
    for workspace in below(&repo.state.join("dropped")) {
        for copies in below(&workspace.path()) {
            // The directory is as old as the copies. If it is newer than now, the clock was
            // changed, and nobody knows.
            let made = copies.metadata().and_then(|m| m.modified());
            let age = made.ok().and_then(|made| made.elapsed().ok());
            if age.is_some_and(|age| age.as_secs() >= KEEP_DAYS * 86400) {
                let _ = fs::remove_dir_all(copies.path());
            }
        }
        let _ = fs::remove_dir(workspace.path()); // only works if it is empty
    }
}

/// With `only_landed`, look again whether there is something to land, now that no one else can
/// change the workspace.
fn drop_if(repo: &Repo, ws: &Workspace, teardown: bool, only_landed: bool) -> Result<Report> {
    // Without the lock, as the command may use fit.
    let warning = match teardown {
        true => env::tear_down(repo, ws)?,
        false => None,
    };
    let _ws_lock = repo.lock(&ws.name)?;
    if only_landed && (!repo.has_workspace(&ws.name) || has_unlanded(repo, ws)?) {
        return Err(Error::new(
            "workspace_changed",
            "it has changes that have not landed",
        ));
    }
    let exists = ws.path.exists();
    let head = if exists {
        repo.autosave(ws)?.0
    } else {
        repo.head(ws)?
    };

    // Keep the history under another ref first, so nothing can be lost.
    let kept = format!("refs/fit/dropped/{}/{}", ws.name, head.id);
    repo.git.update_ref(&kept, &head.id, Expect::Anything)?;
    let mut ignored = Ignored::default();
    if exists {
        ignored = keep_ignored(repo, ws, &head.id)?;
        // With what was built there, this can be a lot of files.
        worktree::remove(&repo.git, &ws.path)?;
    }
    let _repo_lock = repo.lock_repo()?;
    if !exists {
        worktree::prune(&repo.git)?;
    }
    repo.git
        .delete_ref(&Repo::ws_ref(&ws.name), Some(&head.id))?;
    // A later workspace of the same name is about something else.
    claims::forget_with(repo, &ws.name, || repo.forget(&ws.name))?;
    if repo.workspaces()?.is_empty() {
        queue::tidy(repo);
    }
    remove_old_copies(repo);

    let mut text = format!(
        "dropped '{}'\n  to bring it back: fit spawn {} --onto {} --from {}",
        ws.name,
        ws.name,
        ws.target,
        short(&head.id)
    );
    if let Some(dir) = &ignored.dir {
        let files = ignored.kept.join(", ");
        text += &format!(
            "\n  kept git-ignored files for {KEEP_DAYS} days in {}: {files}",
            dir.display()
        );
    }
    if !ignored.deleted.is_empty() {
        text += &format!(
            "\n  deleted, as git ignores it: {}",
            ignored.deleted.join(", ")
        );
    }
    if let Some(w) = &warning {
        text += &format!("\nwarning: {w}");
    }
    report(
        json!({
            "dropped": ws.name, "head": head.id, "ref": kept, "warning": warning,
            "ignored": {
                "dir": ignored.dir, "kept": ignored.kept, "deleted": ignored.deleted,
            },
        }),
        text,
    )
}
