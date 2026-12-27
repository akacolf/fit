//! Workspaces and checkpoints, and how they are stored in a git repository.
//!
//! A checkpoint is a git commit under `refs/fit/ws/<workspace>` whose message
//! ends in a line of JSON. The newest checkpoint is the single source of truth
//! for a workspace's base commit; the state file only holds fixed facts.

use crate::crash::step;
use crate::error::{Error, Result};
use crate::git::{By, CHECKPOINT_PREFIX, Expect, Git, Merge};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize, Clone)]
pub struct Workspace {
    pub name: String,
    pub path: PathBuf,
    /// Branch this workspace lands on.
    pub target: String,
    pub agent: Option<String>,
    /// Git-ignored paths copied in from the main working tree.
    #[serde(default)]
    pub warm: Vec<PathBuf>,
    /// The only directories that are here, or none if all of them are.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub only: Vec<String>,
}

/// What the main working tree is called where a workspace name is needed. Real
/// names cannot start with an underscore.
pub const MAIN: &str = "_main";

impl Workspace {
    pub fn is_main(&self) -> bool {
        self.name == MAIN
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Spawn,
    Manual,
    Auto,
    /// Saved in the background; `undo` passes over these.
    Watch,
    Undo,
    Sync,
    Land,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Verify {
    pub command: String,
    pub exit_code: i32,
    /// How often it failed on the same files before this result.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed_before: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Meta {
    pub workspace: String,
    pub kind: Kind,
    /// The target-branch commit this work is based on.
    pub base: String,
    pub created_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<Verify>,
    /// For an undo: the checkpoint that was restored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored: Option<String>,
}

impl Meta {
    pub fn new(ws: &Workspace, kind: Kind, base: &str) -> Self {
        Self {
            workspace: ws.name.clone(),
            kind,
            base: base.to_string(),
            created_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            message: None,
            agent: ws.agent.clone(),
            model: None,
            prompt: None,
            verify: None,
            restored: None,
        }
    }
}

#[derive(Serialize, Clone)]
pub struct Checkpoint {
    pub id: String,
    pub tree: String,
    #[serde(flatten)]
    pub meta: Meta,
}

/// A workspace on its way to a newer base, written down before its files change.
#[derive(Serialize, Deserialize)]
struct Move {
    /// The newest checkpoint before.
    from: String,
    /// The files and facts of the one that is to follow.
    tree: String,
    meta: Meta,
}

pub struct Repo {
    /// The main working tree.
    pub root: PathBuf,
    /// `<git common dir>/fit`
    pub state: PathBuf,
    pub git: Git,
    /// Top level of the working tree the command was run from.
    pub cwd_top: PathBuf,
}

/// Held for as long as the value lives; the OS releases it if fit dies.
pub struct Lock(#[allow(dead_code)] File);

impl Repo {
    pub fn discover(cwd: &Path) -> Result<Self> {
        let here = Git::at(cwd);
        let not_a_repo = || Error::new("not_a_repo", "not inside a git working tree");
        let in_process = here.fast(|r| {
            let real =
                |p: &Path| fs::canonicalize(p).map_err(|e| git2::Error::from_str(&e.to_string()));
            // Inside .git there is no working tree; let git say so.
            match r.workdir() {
                Some(top) if !real(cwd)?.starts_with(real(r.path())?) => {
                    Ok((real(top)?, real(r.commondir())?))
                }
                _ => Err(git2::Error::from_str("not in a working tree")),
            }
        });
        let (top, common) = match in_process {
            Some(found) => found,
            None => {
                let dirs = here
                    .run(&[
                        "rev-parse",
                        "--path-format=absolute",
                        "--show-toplevel",
                        "--git-common-dir",
                    ])
                    .map_err(|_| not_a_repo())?;
                let (top, common) = dirs.split_once('\n').ok_or_else(not_a_repo)?;
                (fs::canonicalize(top)?, PathBuf::from(common))
            }
        };
        let root = match common.parent() {
            Some(parent) if common.ends_with(".git") => parent.to_path_buf(),
            // Submodules, bare repositories and --separate-git-dir.
            _ => here
                .run(&["worktree", "list", "--porcelain"])?
                .lines()
                .next()
                .and_then(|l| l.strip_prefix("worktree "))
                .map(PathBuf::from)
                .ok_or_else(|| Error::new("git_failed", "could not find the main working tree"))?,
        };
        let state = common.join("fit");
        for dir in ["workspaces", "index", "locks", "guards", "queue"] {
            fs::create_dir_all(state.join(dir))?;
        }
        Ok(Self {
            git: Git::at(&root),
            root,
            state,
            cwd_top: top,
        })
    }

    // --- locks. Order: workspace first, then repo.

    pub fn lock_repo(&self) -> Result<Lock> {
        // Workspace names cannot start with an underscore.
        self.lock("_repo")
    }

    pub fn lock(&self, name: &str) -> Result<Lock> {
        let file = File::create(self.state.join("locks").join(name))?;
        file.lock()?;
        Ok(Lock(file))
    }

    /// `None` if someone else holds it.
    pub fn try_lock(&self, name: &str) -> Result<Option<Lock>> {
        let file = File::create(self.state.join("locks").join(name))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Lock(file))),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    // --- workspaces

    /// Where workspaces go by default: `<repo>.fit`, next to the repository.
    pub fn workspace_home(&self) -> PathBuf {
        let dir = self.root.file_name().unwrap_or_default().to_string_lossy();
        self.root.with_file_name(format!("{dir}.fit"))
    }

    fn state_file(&self, name: &str) -> PathBuf {
        self.state.join("workspaces").join(format!("{name}.json"))
    }

    fn move_file(&self, name: &str) -> PathBuf {
        self.state.join(format!("moving-{name}.json"))
    }

    /// What `follow_sparse` last saw.
    fn sparse_file(&self, name: &str) -> PathBuf {
        self.state.join(format!("sparse-{name}"))
    }

    /// Which state of the index is known to hold the trees of its directories.
    fn stored_file(&self, name: &str) -> PathBuf {
        self.state.join(format!("stored-{name}"))
    }

    fn index_file(&self, name: &str) -> PathBuf {
        self.state.join("index").join(name)
    }

    pub fn workspaces(&self) -> Result<Vec<Workspace>> {
        let mut all = Vec::new();
        for entry in fs::read_dir(self.state.join("workspaces"))? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "json") {
                match fs::read(&path) {
                    Ok(bytes) => all.push(serde_json::from_slice::<Workspace>(&bytes)?),
                    // Dropped by another process since we listed the directory.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        all.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(all)
    }

    pub fn find(&self, name: &str) -> Result<Option<Workspace>> {
        validate_name(name)?;
        match fs::read(self.state_file(name)) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// The workspace the command was run from, if any.
    pub fn current(&self) -> Result<Option<Workspace>> {
        Ok(self
            .workspaces()?
            .into_iter()
            .find(|w| fs::canonicalize(&w.path).is_ok_and(|p| p == self.cwd_top)))
    }

    /// The main working tree, treated as a workspace that can only be saved and
    /// restored. `None` if there is nothing to save yet.
    pub fn main_tree(&self) -> Result<Option<Workspace>> {
        if !self.root.join(".git").exists() {
            return Ok(None); // bare
        }
        let ws = Workspace {
            name: MAIN.into(),
            path: self.root.clone(),
            target: String::new(),
            agent: None,
            warm: Vec::new(),
            only: Vec::new(),
        };
        let _lock = self.lock(MAIN)?;
        if self.git.commit_id(&Self::ws_ref(MAIN)).is_err() {
            let Ok(base) = self.git.commit_id("HEAD") else {
                return Ok(None); // no commits yet
            };
            self.init_index(&ws, &base)?;
            let meta = Meta::new(&ws, Kind::Spawn, &base);
            self.write(&ws, &self.git.tree_of(&base)?, &[&base], None, meta)?;
        }
        Ok(Some(ws))
    }

    /// The named workspace, or the one we are standing in.
    pub fn select(&self, name: Option<&str>) -> Result<Workspace> {
        match name {
            Some(n) => self.find(n)?.ok_or_else(|| {
                Error::new("unknown_workspace", format!("no workspace named '{n}'"))
            }),
            None => self.current()?.ok_or_else(|| {
                Error::new(
                    "no_workspace",
                    "not inside a fit workspace; pass --workspace <name>",
                )
            }),
        }
    }

    pub fn save(&self, ws: &Workspace) -> Result<()> {
        let file = self.state_file(&ws.name);
        let tmp = file.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(ws)?)?;
        fs::rename(tmp, file)?;
        Ok(())
    }

    pub fn forget(&self, name: &str) -> Result<()> {
        for file in [
            self.state_file(name),
            self.index_file(name),
            self.move_file(name),
            self.sparse_file(name),
            self.stored_file(name),
        ] {
            match fs::remove_file(file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    }

    /// Git running in the workspace with fit's private index.
    /// Keep the result only briefly: it locks the index.
    fn ws_git(&self, ws: &Workspace) -> Result<Git> {
        let guard = File::create(self.state.join("guards").join(&ws.name))?;
        Git::at(&ws.path).with_index(self.index_file(&ws.name), guard)
    }

    /// The branch new work belongs on: the target of the workspace we are in, or
    /// the branch checked out at `cwd`. `None` if HEAD is detached.
    pub fn default_branch(&self, cwd: &Path) -> Result<Option<String>> {
        if let Some(ws) = self.current()? {
            return Ok(Some(ws.target));
        }
        Ok(Git::at(cwd).current_branch())
    }

    pub fn branch_tip(&self, branch: &str) -> Result<String> {
        self.git.commit_id(&format!("refs/heads/{branch}"))
    }

    /// Move a branch from `old` to its descendant `new`, along with the files of
    /// the working tree that has it checked out. The caller holds the repo lock.
    pub fn advance_branch(&self, branch: &str, old: &str, new: &str) -> Result<()> {
        match self.checkout_of(branch)? {
            // Fast-forwarding also updates the files there, and git refuses if
            // that would overwrite local edits.
            Some(dir) => Git::at(dir)
                .run(&["merge", "--ff-only", "--no-autostash", "--quiet", new])
                .map(drop)
                .map_err(|e| {
                    Error::new(
                        "target_busy",
                        format!("{branch} was not moved: {}", e.message),
                    )
                }),
            None => {
                let name = format!("refs/heads/{branch}");
                self.git
                    .run(&["update-ref", "-m", "fit", &name, new, old])
                    .map(drop)
            }
        }
    }

    // --- landings

    pub fn landed_ref(commit: &str) -> String {
        format!("refs/fit/landed/{commit}")
    }

    /// Remember which checkpoint a landed commit was made from, for `why`.
    pub fn record_landing(
        &self,
        ws: &Workspace,
        from: &str,
        commit: &str,
        tree: &str,
        message: &str,
        verify: Option<Verify>,
    ) -> Result<()> {
        let mut meta = Meta::new(ws, Kind::Land, commit);
        meta.message = Some(message.trim_end().to_string());
        meta.verify = verify;
        let id = self
            .git
            .commit_tree(tree, &[from], &describe(&meta)?, By::Fit)?;
        self.git
            .update_ref(&Self::landed_ref(commit), &id, Expect::Anything)
    }

    pub fn forget_landing(&self, commit: &str) {
        let _ = self
            .git
            .run(&["update-ref", "-d", &Self::landed_ref(commit)]);
    }

    /// The working tree that has `branch` checked out, if any.
    pub fn checkout_of(&self, branch: &str) -> Result<Option<PathBuf>> {
        if let Some(found) = self.git.fast(|r| self.find_checkout(r, branch)) {
            return Ok(found);
        }
        let wanted = format!("branch refs/heads/{branch}");
        let list = self.git.run(&["worktree", "list", "--porcelain"])?;
        let mut path = None;
        for line in list.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(p));
            } else if line == wanted {
                return Ok(path);
            }
        }
        Ok(None)
    }

    /// What `git worktree list` does, reading only each HEAD.
    fn find_checkout(
        &self,
        repo: &git2::Repository,
        branch: &str,
    ) -> std::result::Result<Option<PathBuf>, git2::Error> {
        let io = |e: std::io::Error| git2::Error::from_str(&e.to_string());
        if repo.is_bare() {
            return Err(git2::Error::from_str("no main working tree"));
        }
        let wanted = format!("ref: refs/heads/{branch}");
        let on_branch = |git_dir: &Path| {
            let head = git_dir.join("HEAD");
            // Very old repositories can have a symbolic link here.
            if head.is_symlink() {
                return Err(git2::Error::from_str("HEAD is a symbolic link"));
            }
            fs::read_to_string(head)
                .map(|head| head.trim_end() == wanted)
                .map_err(io)
        };
        if on_branch(repo.commondir())? {
            return Ok(Some(self.root.clone()));
        }
        let entries = match fs::read_dir(repo.commondir().join("worktrees")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            other => other.map_err(io)?,
        };
        for entry in entries {
            let entry = entry.map_err(io)?;
            if on_branch(&entry.path())? {
                let name = entry.file_name();
                let worktree = repo.find_worktree(&name.to_string_lossy())?;
                return Ok(Some(worktree.path().to_path_buf()));
            }
        }
        Ok(None)
    }

    // --- checkpoints

    pub fn ws_ref(name: &str) -> String {
        format!("refs/fit/ws/{name}")
    }

    /// Record the workspace's files, including untracked ones, as a git tree.
    pub fn snapshot(&self, ws: &Workspace) -> Result<String> {
        if !ws.path.exists() {
            return Err(Error::new(
                "workspace_missing",
                format!("{} no longer exists", ws.path.display()),
            ));
        }
        let git = self.ws_git(ws)?;
        let before = self.index_stamp(&ws.name);
        if ws.only.is_empty() {
            git.run(&["add", "-A"])?;
        } else {
            self.follow_sparse(ws, &git)?;
            // Without --sparse, git refuses new files in the other directories.
            git.run(&["add", "-A", "--sparse"])?;
        }
        self.tree_of_index(ws, &git, &before)
    }

    /// The tree for the private index `git`, which was `before` until git looked at the
    /// files.
    ///
    /// The index can hold the trees of its directories. Writing them in-process is
    /// faster, but does not store them there, so after an edit in many directories every
    /// save would write all of them again. So once nothing changes any more, let git do
    /// it, which does store them.
    fn tree_of_index(&self, ws: &Workspace, git: &Git, before: &str) -> Result<String> {
        let stored = self.stored_file(&ws.name);
        let now = self.index_stamp(&ws.name);
        if before != now || fs::read_to_string(&stored).is_ok_and(|s| s == now) {
            return git.write_tree();
        }
        let tree = git.run(&["write-tree"])?;
        fs::write(stored, self.index_stamp(&ws.name))?;
        Ok(tree)
    }

    /// Tells one state of the private index file from another.
    fn index_stamp(&self, name: &str) -> String {
        fs::metadata(self.index_file(name)).map_or(String::new(), |m| {
            format!("{} {} {}.{}", m.ino(), m.len(), m.mtime(), m.mtime_nsec())
        })
    }

    /// Make the private index agree with the workspace's own about which files are
    /// absent on purpose. That changes when someone uses `git sparse-checkout`, and
    /// git does not look at files that are marked as absent: edits to them would
    /// be missed.
    fn follow_sparse(&self, ws: &Workspace, private: &Git) -> Result<()> {
        let own = Git::at(&ws.path);
        let dir = match own.fast(|r| Ok(r.path().to_path_buf())) {
            Some(dir) => dir,
            None => own.run(&["rev-parse", "--absolute-git-dir"])?.into(),
        };
        let mut settings = Vec::new();
        for file in ["config.worktree", "info/sparse-checkout"] {
            settings.extend(fs::read(dir.join(file)).unwrap_or_default());
            settings.push(0);
        }
        let seen = self.sparse_file(&ws.name);
        if fs::read(&seen).is_ok_and(|old| old == settings) {
            return Ok(());
        }
        let (theirs, mine) = (own.index_entries()?, private.index_entries()?);
        let (mut here, mut gone, mut gone_as) = (Vec::new(), Vec::new(), Vec::new());
        for (path, their) in &theirs {
            let line = [path.as_slice(), b"\0"].concat();
            match (their.absent, mine.get(path).map(|e| e.absent)) {
                (false, Some(true)) => here.extend(line),
                (true, None | Some(false)) => {
                    // Git only removes files that are as in its index.
                    gone_as.extend([their.id.as_slice(), b"\t", &line].concat());
                    gone.extend(line);
                }
                _ => {}
            }
        }
        for (args, input) in [
            (["--no-skip-worktree", "-z", "--stdin"].as_slice(), here),
            (&["-z", "--index-info"], gone_as),
            (&["--skip-worktree", "-z", "--stdin"], gone),
        ] {
            if !input.is_empty() {
                private.run_with(&[&["update-index"], args].concat(), &input)?;
            }
        }
        fs::write(seen, settings)?;
        Ok(())
    }

    /// Show what the workspace changed, compared to its base, in directories that it
    /// leaves out. If that stayed hidden, a file that is absent could be another
    /// version than the one git writes when someone brings the directory in.
    pub fn reveal(&self, ws: &Workspace, head: &Checkpoint) -> Result<()> {
        if ws.only.is_empty() {
            return Ok(());
        }
        let (mut write, mut deleted) = (Vec::new(), Vec::new());
        for path in self.git.changed_files(&head.meta.base, &head.tree)? {
            if fs::symlink_metadata(ws.path.join(&path)).is_ok() {
                continue;
            }
            match self.git.entry(&head.tree, &path)? {
                Some(_) => write.extend(format!("{path}\0").bytes()),
                None => deleted.extend(format!("{path}\0").bytes()),
            }
        }
        if !write.is_empty() {
            let args = [
                "checkout-index",
                "--ignore-skip-worktree-bits",
                "--force",
                "--index",
                "-z",
                "--stdin",
            ];
            self.ws_git(ws)?.run_with(&args, &write)?;
        }
        if !deleted.is_empty() {
            let args = ["update-index", "--no-skip-worktree", "-z", "--stdin"];
            Git::at(&ws.path).run_with(&args, &deleted)?;
        }
        Ok(())
    }

    /// Start the private index of a new workspace, whose files are `base`.
    pub fn init_index(&self, ws: &Workspace, base: &str) -> Result<()> {
        // Git has just recorded the size and time of every file it wrote. With
        // a copy of that, the first snapshot need not read them all again.
        let own = Git::at(&ws.path);
        let index = own.fast(|r| Ok(r.path().join("index")));
        if !ws.only.is_empty() {
            // Only this index knows which files are absent on purpose. With any
            // other, they would count as deleted.
            let from = match index {
                Some(path) => path,
                None => own
                    .run(&["rev-parse", "--path-format=absolute", "--git-path", "index"])?
                    .into(),
            };
            return Ok(copy_index(&from, &self.index_file(&ws.name))?);
        }
        if index.is_some_and(|from| copy_index(&from, &self.index_file(&ws.name)).is_ok()) {
            return Ok(());
        }
        self.ws_git(ws)?.run(&["read-tree", base]).map(drop)
    }

    /// The newest checkpoint. The caller holds the workspace's lock.
    pub fn head(&self, ws: &Workspace) -> Result<Checkpoint> {
        self.finish_move(ws)?;
        self.checkpoint(&Self::ws_ref(&ws.name))
    }

    /// Give the workspace new files and the newer base they belong to.
    ///
    /// If we died after the files but before the base, work that others landed
    /// would pass for this workspace's own, and conflict with or undo what
    /// happens to it next. So the plan is written down, and `head` finishes it.
    pub fn move_forward(
        &self,
        ws: &Workspace,
        head: &Checkpoint,
        tree: &str,
        meta: Meta,
    ) -> Result<Checkpoint> {
        let file = self.move_file(&ws.name);
        let plan = Move {
            from: head.id.clone(),
            tree: tree.to_string(),
            meta: meta.clone(),
        };
        let tmp = file.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec(&plan)?)?;
        fs::rename(tmp, &file)?;
        if let Err(e) = self.switch_files(ws, &head.tree, tree) {
            fs::remove_file(file)?; // nothing was changed
            return Err(e);
        }
        step("switched");
        let new = self.append(ws, head, tree, meta)?;
        step("followed");
        self.set_base(ws, &new.meta.base)?;
        self.reveal(ws, &new)?;
        fs::remove_file(file)?;
        Ok(new)
    }

    /// Finish what `move_forward` was killed during, if anything.
    fn finish_move(&self, ws: &Workspace) -> Result<()> {
        let file = self.move_file(&ws.name);
        let plan: Move = match fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let mut head = self.checkpoint(&Self::ws_ref(&ws.name))?;
        // Git writes the index last, so this tells if all files were changed.
        // Later edits are not in it yet: every snapshot comes after a `head`.
        if head.id == plan.from && ws.path.exists() && self.ws_git(ws)?.write_tree()? == plan.tree {
            head = self.append(ws, &head, &plan.tree, plan.meta.clone())?;
        }
        if head.tree == plan.tree && head.meta.base == plan.meta.base && ws.path.exists() {
            self.set_base(ws, &head.meta.base)?;
            self.reveal(ws, &head)?;
        }
        fs::remove_file(file)?;
        Ok(())
    }

    pub fn checkpoint(&self, rev: &str) -> Result<Checkpoint> {
        self.read_checkpoints(rev, 1)
            .map_err(|_| Error::new("unknown_revision", format!("no such commit: {rev}")))?
            .pop()
            .ok_or_else(|| Error::new("not_a_checkpoint", format!("{rev} is not a checkpoint")))
    }

    /// Checkpoints from newest to oldest, ending where the workspace began.
    pub fn history(&self, ws: &Workspace, limit: usize) -> Result<Vec<Checkpoint>> {
        let mut all = self.read_checkpoints(&Self::ws_ref(&ws.name), limit)?;
        if let Some(i) = all.iter().position(|c| c.meta.kind == Kind::Spawn) {
            all.truncate(i + 1);
        }
        Ok(all)
    }

    pub fn read_checkpoints(&self, rev: &str, limit: usize) -> Result<Vec<Checkpoint>> {
        // Stop at the first ordinary commit.
        Ok(self
            .git
            .first_parents(rev, limit)?
            .into_iter()
            .map_while(|c| {
                if !c.message.starts_with(CHECKPOINT_PREFIX) {
                    return None;
                }
                Some(Checkpoint {
                    meta: serde_json::from_str(c.message.trim_end().lines().last()?).ok()?,
                    id: c.id,
                    tree: c.tree,
                })
            })
            .collect())
    }

    /// Append a checkpoint. `parent` must still be the workspace's newest one.
    pub fn append(
        &self,
        ws: &Workspace,
        parent: &Checkpoint,
        tree: &str,
        meta: Meta,
    ) -> Result<Checkpoint> {
        let mut parents = vec![parent.id.as_str()];
        // If the agent made its own git commits, keep them reachable.
        let own = Git::at(&ws.path).commit_id("HEAD")?;
        if own != meta.base && !self.git.is_ancestor(&own, &parent.id)? {
            parents.push(&own);
        }
        self.write(ws, tree, &parents, Some(&parent.id), meta)
    }

    pub fn write(
        &self,
        ws: &Workspace,
        tree: &str,
        parents: &[&str],
        expected: Option<&str>,
        meta: Meta,
    ) -> Result<Checkpoint> {
        let id = self
            .git
            .commit_tree(tree, parents, &describe(&meta)?, By::Fit)?;
        let expect = expected.map_or(Expect::Missing, Expect::Id);
        self.git.update_ref(&Self::ws_ref(&ws.name), &id, expect)?;
        Ok(Checkpoint {
            id,
            tree: tree.to_string(),
            meta,
        })
    }

    /// Save the workspace's current state if it differs from the newest
    /// checkpoint. Returns the newest checkpoint and whether it is new.
    pub fn autosave(&self, ws: &Workspace) -> Result<(Checkpoint, bool)> {
        self.save_as(ws, Kind::Auto)
    }

    /// `autosave`, as a `Kind::Auto` or `Kind::Watch` checkpoint.
    pub fn save_as(&self, ws: &Workspace, kind: Kind) -> Result<(Checkpoint, bool)> {
        let head = self.head(ws)?;
        let tree = self.snapshot(ws)?;
        // `undo` passes over background saves, so a state it should be able to
        // return to needs a checkpoint of its own.
        let hidden = head.meta.kind == Kind::Watch && kind != Kind::Watch;
        if tree == head.tree && !hidden {
            return Ok((head, false));
        }
        let base = if ws.is_main() {
            self.git.commit_id("HEAD")?
        } else {
            head.meta.base.clone()
        };
        let changed = tree != head.tree;
        let new = self.append(ws, &head, &tree, Meta::new(ws, kind, &base))?;
        Ok((new, changed))
    }

    /// Change the workspace's files from one snapshot to another. Git refuses,
    /// changing nothing, if a file was modified since `from` was taken.
    pub fn switch_files(&self, ws: &Workspace, from: &str, to: &str) -> Result<()> {
        self.ws_git(ws)?
            .run(&["read-tree", "-m", "-u", from, to])
            .map(drop)
            .map_err(|e| Error::new("workspace_busy", e.message))
    }

    /// Give the workspace other files on the same base, recorded as `meta`.
    pub fn replace_files(
        &self,
        ws: &Workspace,
        head: &Checkpoint,
        tree: &str,
        meta: Meta,
    ) -> Result<Checkpoint> {
        let new = self.append(ws, head, tree, meta)?;
        if let Err(e) = self.switch_files(ws, &head.tree, tree) {
            let name = Self::ws_ref(&ws.name);
            self.git.update_ref(&name, &head.id, Expect::Id(&new.id))?;
            return Err(e);
        }
        Ok(new)
    }

    /// Point the workspace's own HEAD and staging area at a new base, so that
    /// plain `git status` and `git diff` stay meaningful inside it.
    pub fn set_base(&self, ws: &Workspace, base: &str) -> Result<()> {
        let git = Git::at(&ws.path);
        let moved = git.fast(|r| r.set_head_detached(git2::Oid::from_str(base)?));
        if moved.is_none() {
            git.run(&["update-ref", "--no-deref", "HEAD", base])?;
        }
        // Without --reset, git forgets the size and time of every file, and the
        // agent's next `git status` has to read them all again.
        git.run(&["read-tree", "--reset", base])?;
        if !ws.only.is_empty() {
            // Files that landed elsewhere are not here, which is not a deletion.
            // Unless someone has since brought all of them in.
            if git.config("core.sparseCheckout")?.as_deref() == Some("true") {
                git.run(&["sparse-checkout", "reapply"])?;
            }
        }
        Ok(())
    }

    /// A copy of `tree` with changes in the format of `update-index --index-info`.
    pub fn edit_tree(&self, ws: &Workspace, tree: &str, changes: &[u8]) -> Result<String> {
        let name = format!("_edit-{}", ws.name);
        let guard = File::create(self.state.join("guards").join(&name))?;
        let index = self.state.join(&name);
        let git = Git::at(&self.root).with_index(index.clone(), guard)?;
        let edited = git
            .run(&["read-tree", tree])
            .and_then(|_| git.run_with(&["update-index", "-z", "--index-info"], changes))
            .and_then(|_| git.write_tree());
        let _ = fs::remove_file(index);
        edited
    }

    /// A throwaway commit holding `tree` as one change on top of `base`.
    pub fn as_change(&self, tree: &str, base: &str) -> Result<String> {
        self.git
            .commit_tree(tree, &[base], "fit: temporary\n", By::Fit)
    }

    /// Three-way merge of trees, whatever their history.
    pub fn merge_trees(&self, base: &str, ours: &str, theirs: &str) -> Result<Merge> {
        let root = self
            .git
            .commit_tree(base, &[], "fit: temporary\n", By::Fit)?;
        self.git.merge(
            &self.as_change(ours, &root)?,
            &self.as_change(theirs, &root)?,
        )
    }

    /// Merge the change from `base` to `tree` into `tip`.
    pub fn merge_change(&self, tip: &str, tree: &str, base: &str) -> Result<Merge> {
        if tip == base {
            return Ok(Merge {
                tree: tree.to_string(),
                conflicts: Vec::new(),
            });
        }
        self.git.merge(tip, &self.as_change(tree, base)?)
    }
}

/// The commit message that stores a checkpoint's facts.
fn describe(meta: &Meta) -> Result<String> {
    Ok(format!(
        "{CHECKPOINT_PREFIX}{:?} checkpoint of {}\n\n{}\n",
        meta.kind,
        meta.workspace,
        serde_json::to_string(meta)?
    ))
}

fn copy_index(from: &Path, to: &Path) -> std::io::Result<()> {
    let modified = fs::metadata(from)?.modified()?;
    fs::copy(from, to)?;
    // Git re-reads files as new as their index, since they may have changed
    // unnoticed. A later time on the copy would weaken that check.
    File::options().write(true).open(to)?.set_modified(modified)
}

pub fn validate_name(name: &str) -> Result<()> {
    let ok = name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !name.contains("..")
        && !name.ends_with('.')
        && !name.ends_with(".lock");
    if ok {
        Ok(())
    } else {
        Err(Error::new(
            "invalid_name",
            format!("'{name}' is not a valid name: use letters, digits, '-', '_' and '.'"),
        ))
    }
}
