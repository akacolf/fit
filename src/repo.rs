//! Workspaces and checkpoints, and how they are stored in a git repository.
//!
//! A checkpoint is a git commit under `refs/fit/ws/<workspace>` whose message
//! ends in a line of JSON. The newest checkpoint is the single source of truth
//! for a workspace's base commit; the state file only holds fixed facts.

use crate::access;
use crate::crash::{note, step};
use crate::error::{Error, Result};
use crate::exchange::{self, Exchange};
use crate::files::{Differing, Look};
use crate::git::{By, CHECKPOINT_PREFIX, Expect, Git, Merge, SKIP_WORKTREE, oid, tree_at};
use crate::index::{Edits, IndexFile};
use crate::listings::Listings;
use crate::lockfile::{self, LockFile};
use crate::names;
use crate::store;
use crate::sys::OsStrExt;
use crate::sys::{self, MetadataExt};
use crate::{files, hooks, journal, worktree};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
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

/// What a command that needs a workspace can point to if it is run outside of one.
#[derive(Clone, Copy)]
pub enum Outside {
    /// Only workspaces will do.
    Workspaces,
    /// It has the option `--main`.
    Main,
    /// `fit save` does this for the main working tree.
    Save,
    /// Another command does this here.
    Other(&'static str),
}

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

/// The names of workspaces whose file cannot be read, and what is wrong with it.
type Damaged = Vec<(String, Error)>;

pub struct Repo {
    /// The main working tree.
    pub root: PathBuf,
    /// `<git common dir>/fit`
    pub state: PathBuf,
    pub git: Git,
    /// Top level of the working tree the command was run from.
    pub cwd_top: PathBuf,
    /// Git there, if that is not the main working tree.
    elsewhere: Option<Git>,
}

/// The index of a working tree that others use too, for us to change.
///
/// Whoever creates `index.lock` may change the index, which git, editors and libgit2 all
/// respect. We need it before the first file changes, but libgit2 only takes it when it
/// writes. So we take it, and have libgit2 write a copy that then replaces the index.
pub struct SharedIndex {
    pub repo: store::Repository,
    index: PathBuf,
    copy: PathBuf,
    /// How far `copy` is.
    state: Copied,
    _lock: LockFile,
}

#[derive(PartialEq)]
enum Copied {
    Not,
    /// It was written without libgit2, which has not read it.
    Written,
    /// libgit2 uses it.
    Used,
}

impl SharedIndex {
    pub fn take(dir: &Path) -> Result<Self> {
        let mut shared = Self::hold(dir)?;
        shared.load()?;
        Ok(shared)
    }

    /// `take`, for those who may do without libgit2. The index of `repo` is not to be used then.
    fn hold(dir: &Path) -> Result<Self> {
        let repo = Git::at(dir).open()?;
        let file = |name: &str| repo.path().join(name);
        let lock = file("index.lock");
        let Some(held) = LockFile::take(lock.clone(), lockfile::PATIENCE)? else {
            return Err(Error::new(
                "target_busy",
                format!(
                    "another program is changing {}; if none is running, remove {}",
                    dir.display(),
                    lock.display()
                ),
            ));
        };
        let index = file("index");
        Ok(Self {
            copy: file("index.fit"),
            repo,
            index,
            state: Copied::Not,
            _lock: held,
        })
    }

    fn load(&mut self) -> Result<()> {
        if self.state == Copied::Used {
            return Ok(());
        }
        if self.state == Copied::Not {
            match access::copy_file(&self.index, &self.copy) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                other => other?,
            }
        }
        let format = self.repo.object_format();
        let mut copy = store::Index::open_ext(&self.copy, format)?;
        store::use_index(&self.repo, &mut copy)?;
        self.state = Copied::Used;
        Ok(())
    }

    /// Change the files, and the copy of the index, from those of one commit to those of another.
    /// Says what it did if other indexes can take that over.
    fn switch(&mut self, from: &str, to: &str) -> Result<Option<Exchange>> {
        let id = |commit: &str| -> Result<store::Oid> { Ok(tree_at(&self.repo, commit)?.id()) };
        let (old, new) = (id(from)?, id(to)?);
        if self.state == Copied::Not
            && let Some(index) = IndexFile::read(&self.index, self.repo.object_format())
            && let Some(done) = exchange::switch(&self.repo, &index, old, new, false)?
        {
            match index.exchanged(&self.repo, &done)? {
                Some(edits) => {
                    index.write_shared(&edits, &self.copy)?;
                    self.state = Copied::Written;
                }
                None => {
                    self.load()?;
                    done.note_in(&self.repo)?;
                }
            }
            return Ok(Some(done));
        }
        self.load()?;
        let (from, to) = (tree_at(&self.repo, from)?, tree_at(&self.repo, to)?);
        files::switch(&self.repo, &from, &to, None)?;
        Ok(None)
    }

    /// Make what was written the index.
    pub fn finish(self) -> Result<()> {
        Ok(sys::replace(&self.copy, &self.index)?)
    }
}

impl Drop for SharedIndex {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.copy);
    }
}

fn read_workspace(file: &Path, bytes: &[u8]) -> Result<Workspace> {
    let name = file.file_stem().unwrap_or_default().to_string_lossy();
    let advice = format!(
        "the checkpoints of '{name}' are safe: to go on with them in a new workspace, run fit \
         spawn <new name> --from refs/fit/ws/{name}"
    );
    read_state(file, bytes, &advice)
}

/// Held for as long as the value lives; the OS releases it if fit dies.
pub struct Lock(#[allow(dead_code)] File);

const NO_COMMITS: &str = "there are no commits yet; to make the first one: fit init";

/// A few names out of what can be many.
fn some_of(names: &[String]) -> String {
    let mut shown = names[..names.len().min(5)].join(", ");
    if names.len() > 5 {
        shown += &format!(" and {} more, see fit list", names.len() - 5);
    }
    shown
}

impl Repo {
    pub fn discover(cwd: &Path) -> Result<Self> {
        let r = Git::at(cwd).open()?;
        let not_a_repo = || Error::new("not_a_repo", "not inside a git working tree");
        // To follow all links in a path takes a while, and what is above a path without any has
        // none either.
        let cwd = crate::sys::canonicalize(cwd)?;
        let real = |path: &Path, below: &Path| match cfg!(unix) && below.starts_with(path) {
            true => Ok(path.components().collect()),
            false => crate::sys::canonicalize(path),
        };
        let top = real(r.workdir().ok_or_else(not_a_repo)?, &cwd)?;
        // Inside .git there is no working tree.
        if cwd.starts_with(crate::sys::canonicalize(r.path())?) {
            return Err(not_a_repo());
        }
        let common = crate::sys::canonicalize(r.commondir())?;
        let root = real(&worktree::main_of(&r)?, &common)?;
        let state = access::state(common.join("fit"))?;
        // The repository that was opened to find all this serves for what follows.
        let (git, elsewhere) = if access::scratch().is_some() {
            // It was opened before it was clear that objects have to go elsewhere.
            (Git::at(&root), (top != root).then(|| Git::at(&top)))
        } else if top == root {
            (Git::keeping(&root, r), None)
        } else {
            (Git::at(&root), Some(Git::keeping(&top, r)))
        };
        let repo = Self {
            git,
            root,
            state,
            cwd_top: top,
            elsewhere,
        };
        journal::open(&repo);
        Ok(repo)
    }

    /// Git in the working tree the command was run from.
    pub fn git_here(&self) -> &Git {
        self.elsewhere.as_ref().unwrap_or(&self.git)
    }

    // --- locks. Order: workspace first, then repo.

    pub fn lock_repo(&self) -> Result<Lock> {
        // Workspace names cannot start with an underscore.
        self.lock("_repo")
    }

    fn lock_file(&self, name: &str) -> std::io::Result<File> {
        sys::create(self.state.join("locks").join(name))
    }

    pub fn lock(&self, name: &str) -> Result<Lock> {
        let file = self.lock_file(name)?;
        sys::lock(&file)?;
        Ok(Lock(file))
    }

    /// Wait for a lock on a thread, to do something else meanwhile. If nobody wants it any
    /// more once it is there, it is released at once.
    pub fn lock_later(&self, name: &str) -> Result<Receiver<Result<Lock>>> {
        let file = self.lock_file(name)?;
        let (give, coming) = std::sync::mpsc::channel();
        std::thread::Builder::new().spawn(move || {
            let lock = sys::lock(&file).map(|()| Lock(file));
            let _ = give.send(lock.map_err(Error::from));
        })?;
        Ok(coming)
    }

    /// Several can hold it like this, but not while someone has it for themselves.
    pub fn share_lock(&self, name: &str) -> Result<Lock> {
        let file = self.lock_file(name)?;
        sys::lock_shared(&file)?;
        Ok(Lock(file))
    }

    /// `None` if someone else holds it.
    pub fn try_lock(&self, name: &str) -> Result<Option<Lock>> {
        let file = self.lock_file(name)?;
        Ok(sys::try_lock(&file)?.then(|| Lock(file)))
    }

    // --- workspaces

    /// Create the place for workspaces. If it is inside of another repository, as for a
    /// submodule, that one should not take them for its own files.
    pub fn make_home(&self) -> Result<PathBuf> {
        let home = self.workspace_home();
        if home.exists() {
            return Ok(home);
        }
        fs::create_dir_all(&home)?;
        let around = home.parent().map(|dir| Git::at(dir).open());
        if around.is_some_and(|repo| repo.is_ok_and(|r| r.workdir().is_some())) {
            fs::write(home.join(".gitignore"), "*\n")?;
        }
        Ok(home)
    }

    /// Where workspaces go by default: `<repo>.fit`, next to the repository.
    pub fn workspace_home(&self) -> PathBuf {
        let dir = self.root.file_name().unwrap_or_default().to_string_lossy();
        self.root.with_file_name(format!("{dir}.fit"))
    }

    pub fn state_file(&self, name: &str) -> PathBuf {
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

    fn listings_file(&self, name: &str) -> PathBuf {
        self.state.join(format!("listings-{name}"))
    }

    /// What is remembered of the directories of a working tree.
    pub fn listings(&self, name: &str, top: &Path) -> Option<Listings> {
        Listings::read(self.listings_file(name), top)
    }

    fn index_file(&self, name: &str) -> PathBuf {
        self.state.join("index").join(name)
    }

    /// All workspaces, except those whose file is damaged: the others can be used all the same.
    pub fn workspaces(&self) -> Result<Vec<Workspace>> {
        Ok(self.load_workspaces()?.0)
    }

    /// Also says what is wrong with those whose file is damaged.
    fn load_workspaces(&self) -> Result<(Vec<Workspace>, Damaged)> {
        let (mut all, mut damaged) = (Vec::new(), Vec::new());
        for entry in fs::read_dir(self.state.join("workspaces"))? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "json") {
                match sys::read(&path) {
                    Ok(bytes) => match read_workspace(&path, &bytes) {
                        Ok(ws) => all.push(ws),
                        Err(e) => {
                            let name = path.file_stem().unwrap_or_default();
                            damaged.push((name.to_string_lossy().into_owned(), e));
                        }
                    },
                    // Dropped by another process since we listed the directory.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        all.sort_by(|a, b| a.name.cmp(&b.name));
        Ok((all, damaged))
    }

    /// What is wrong with the files of workspaces that cannot be read.
    pub fn damaged_workspaces(&self) -> Result<Vec<Error>> {
        let damaged = self.load_workspaces()?.1;
        Ok(damaged.into_iter().map(|(_, e)| e).collect())
    }

    /// Without reading it, and for any name.
    pub fn has_workspace(&self, name: &str) -> bool {
        self.state_file(name).exists()
    }

    pub fn find(&self, name: &str) -> Result<Option<Workspace>> {
        validate_name(name)?;
        let file = self.state_file(name);
        match sys::read(&file) {
            Ok(bytes) => Ok(Some(read_workspace(&file, &bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// The workspace that is meant where a commit can be given too. A commit goes first: a
    /// workspace is often called like its branch.
    pub fn instead_of_commit(&self, rev: &str) -> Result<Option<Workspace>> {
        // A range such as a..b is not even a valid name.
        if validate_name(rev).is_err()
            || !self.has_workspace(rev)
            || self.git_here().commit_id(rev).is_ok()
        {
            return Ok(None);
        }
        self.find(rev)
    }

    /// The workspace the command was run from, if any.
    pub fn current(&self) -> Result<Option<Workspace>> {
        // Its directory mostly has its name. Then the others need not be read, of which there
        // can be many.
        if let Some(name) = self.cwd_top.file_name().and_then(|name| name.to_str())
            && let Ok(Some(ws)) = self.find(name)
            && ws.path == self.cwd_top
        {
            return Ok(Some(ws));
        }
        let (all, damaged) = self.load_workspaces()?;
        let here = all
            .into_iter()
            .find(|w| crate::sys::canonicalize(&w.path).is_ok_and(|p| p == self.cwd_top));
        if here.is_some() || self.cwd_top == self.root {
            return Ok(here);
        }
        // One that is damaged must not pass for a working tree made by git.
        let dir = self.cwd_top.file_name().unwrap_or_default();
        match damaged.into_iter().find(|(name, _)| dir == name.as_str()) {
            Some((_, e)) => Err(e),
            None => Ok(None),
        }
    }

    pub fn is_bare(&self) -> bool {
        !self.root.join(".git").exists()
    }

    fn has_commits(&self) -> bool {
        self.git.commit_id("HEAD").is_ok()
    }

    /// The main working tree, or why there is nothing to use of it.
    pub fn need_main_tree(&self) -> Result<Workspace> {
        self.main_tree()?.ok_or_else(|| {
            let why = if self.is_bare() {
                "this repository is bare, so it has no main working tree; only workspaces are saved"
            } else {
                NO_COMMITS
            };
            Error::new("no_main_tree", why)
        })
    }

    /// The option that names this workspace, with a space before it, for commands that we
    /// suggest. Empty if they will find it by themselves.
    pub fn flag(&self, ws: &Workspace) -> String {
        if ws.is_main() {
            " --main".into()
        } else if crate::sys::canonicalize(&ws.path).is_ok_and(|p| p == self.cwd_top) {
            String::new()
        } else {
            format!(" --workspace {}", ws.name)
        }
    }

    /// The main working tree, treated as a workspace that can only be saved and
    /// restored. `None` if there is nothing to save yet.
    pub fn main_tree(&self) -> Result<Option<Workspace>> {
        if self.is_bare() {
            return Ok(None);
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
            // To look at the files, `head` can do without.
            if access::scratch().is_some() {
                return Ok(Some(ws));
            }
            let meta = Meta::new(&ws, Kind::Spawn, &base);
            self.write(&ws, &self.git.tree_of(&base)?, &[&base], None, meta)?;
        }
        Ok(Some(ws))
    }

    /// The named workspace, or the one we are standing in.
    pub fn select(&self, name: Option<&str>, outside: Outside) -> Result<Workspace> {
        match name {
            Some(n) => match self.find(&workspace_name(n)?)? {
                Some(ws) => Ok(ws),
                None => {
                    let names = self.names()?;
                    let there = if names.is_empty() {
                        "there are none".into()
                    } else {
                        format!("known are: {}", some_of(&names))
                    };
                    let why = format!("no workspace named '{n}'; {there}");
                    Err(Error::new("unknown_workspace", why).with(json!({ "workspaces": names })))
                }
            },
            None => match self.current()? {
                Some(ws) => Ok(ws),
                None => Err(self.no_workspace(outside)?),
            },
        }
    }

    fn names(&self) -> Result<Vec<String>> {
        Ok(self.workspaces()?.into_iter().map(|w| w.name).collect())
    }

    /// Say what works from here instead, and nothing that does not.
    fn no_workspace(&self, outside: Outside) -> Result<Error> {
        let names = self.names()?;
        let has_commits = self.has_commits();
        let mut ways = Vec::new();
        match outside {
            Outside::Main if has_commits && !self.is_bare() => ways.push(format!(
                "for the main working tree{}, add --main",
                self.unless_here()
            )),
            Outside::Save if has_commits && self.cwd_top == self.root => {
                ways.push("to save the main working tree: fit save".into());
            }
            Outside::Other(way) if has_commits => ways.push(way.into()),
            _ => {}
        }
        if !names.is_empty() {
            ways.push(format!(
                "for a workspace, add --workspace <name>: {}",
                some_of(&names)
            ));
        } else if has_commits {
            ways.push("to create a workspace: fit spawn <name>".into());
        } else {
            ways.push(NO_COMMITS.into());
        }
        let why = format!("not inside a fit workspace; {}", ways.join("; "));
        Ok(Error::new("no_workspace", why).with(json!({ "workspaces": names })))
    }

    /// Where the main working tree is, if that is not here.
    fn unless_here(&self) -> String {
        if self.cwd_top == self.root {
            String::new()
        } else {
            format!(" at {}", self.root.display())
        }
    }

    /// The working tree we are in, for `save`, which knows no other.
    pub fn here(&self) -> Result<Workspace> {
        if let Some(ws) = self.current()? {
            return Ok(ws);
        }
        if self.cwd_top == self.root {
            return self.need_main_tree();
        }
        let main = if self.is_bare() {
            String::new()
        } else {
            format!(" and in the main working tree{}", self.unless_here())
        };
        Err(Error::new(
            "no_workspace",
            format!(
                "nothing was saved: this working tree was not made by fit; save works in \
                 workspaces{main}"
            ),
        ))
    }

    pub fn save(&self, ws: &Workspace) -> Result<()> {
        write_state(&self.state_file(&ws.name), ws)
    }

    /// The first checkpoint of a workspace that is about to be made, and its file, which is not
    /// in its place yet. Both have reached the disk then. After its files were written, that
    /// would take long: the disk would have to take in all of them first.
    pub fn announce(&self, ws: &Workspace, base: &str) -> Result<(Checkpoint, Prepared)> {
        let name = Self::ws_ref(&ws.name);
        // Left by a fit that was killed right after this. Nobody has worked there.
        if let Ok(old) = self.checkpoint(&name)
            && old.meta.kind == Kind::Spawn
        {
            self.git.delete_ref(&name, Some(&old.id))?;
        }
        let tree = self.git.tree_of(base)?;
        let head = self.write(ws, &tree, &[base], None, Meta::new(ws, Kind::Spawn, base))?;
        match prepare_state(&self.state_file(&ws.name), ws) {
            Ok(file) => Ok((head, file)),
            Err(e) => {
                let _ = self.git.delete_ref(&name, Some(&head.id));
                Err(e)
            }
        }
    }

    pub fn forget(&self, name: &str) -> Result<()> {
        for file in [
            self.state_file(name),
            self.state_file(name).with_extension("tmp"),
            self.index_file(name),
            self.move_file(name),
            self.sparse_file(name),
            self.stored_file(name),
            self.listings_file(name),
        ] {
            match sys::delete(file) {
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
        // Within the working tree that `here` has open, there is no need to open it again.
        if cwd.starts_with(&self.cwd_top) {
            return Ok(self.git_here().current_branch());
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
            // This also updates the files there, and refuses to overwrite local edits.
            Some(dir) => {
                let mut shared = SharedIndex::hold(&dir)?;
                let done = shared.switch(old, new).map_err(|e| {
                    Error::new(
                        "target_busy",
                        format!("{branch} was not moved: {}", e.message),
                    )
                })?;
                let name = format!("refs/heads/{branch}");
                if let Err(e) = Git::at(&dir).update_ref(&name, new, Expect::Id(old)) {
                    shared.switch(new, old)?;
                    shared.finish()?;
                    return Err(e);
                }
                shared.finish()?;
                self.follow(&dir, done.as_ref());
                hooks::tell_later(&dir, "post-merge", &["0"]);
                Ok(())
            }
            None => {
                let name = format!("refs/heads/{branch}");
                self.git.update_ref(&name, new, Expect::Id(old))
            }
        }
    }

    /// Check out a branch at `dir`, keeping edits to files that are the same on both.
    pub fn check_out(&self, dir: &Path, branch: &str, commit: &str) -> Result<()> {
        if let Some(other) = self.checkout_of(branch)?
            && crate::sys::canonicalize(&other)? != crate::sys::canonicalize(dir)?
        {
            return Err(Error::new(
                "target_busy",
                format!("{branch} is checked out at {}", other.display()),
            ));
        }
        let old = Git::at(dir).commit_id("HEAD")?;
        let mut shared = SharedIndex::hold(dir)?;
        let done = shared.switch(&old, commit);
        let done = done.map_err(|e| Error::new("target_busy", e.message))?;
        if let Err(e) = shared.repo.set_head(&format!("refs/heads/{branch}")) {
            shared.switch(commit, &old)?;
            shared.finish()?;
            return Err(e.into());
        }
        shared.finish()?;
        self.follow(dir, done.as_ref());
        hooks::tell_later(dir, "post-checkout", &[&old, commit, "1"]);
        Ok(())
    }

    /// Have our own index of the main working tree know which files were exchanged there.
    /// Otherwise the next command would find them all changed, and store them once more. That it
    /// does not know only costs time, so nothing here waits or fails.
    fn follow(&self, dir: &Path, done: Option<&Exchange>) {
        let note_it = |done: &Exchange| -> Result<()> {
            let (Some(_lock), true) = (self.try_lock(MAIN)?, access::scratch().is_none()) else {
                return Ok(());
            };
            let guard = File::create(self.state.join("guards").join(MAIN))?;
            if !sys::try_lock(&guard)? {
                return Ok(());
            }
            let Some(index) = self.saved_index_of(MAIN) else {
                return Ok(());
            };
            if let Some(edits) = self.git.with(|repo| index.exchanged(repo, done))? {
                self.write_index(MAIN, &index, &edits)?;
                note("followed");
            }
            Ok(())
        };
        if let Some(done) = done
            && dir == self.root
        {
            let _ = note_it(done);
        }
    }

    /// Change a private index. The caller holds its guard.
    fn write_index(&self, name: &str, index: &IndexFile, edits: &Edits) -> Result<()> {
        index.write(edits, &self.index_file(name))?;
        Ok(fs::write(self.stored_file(name), self.index_stamp(name))?)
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
        let _ = self.git.delete_ref(&Self::landed_ref(commit), None);
    }

    /// The working tree that has `branch` checked out, if any.
    pub fn checkout_of(&self, branch: &str) -> Result<Option<PathBuf>> {
        worktree::with_branch(&self.git, &self.root, branch)
    }

    // --- checkpoints

    pub fn ws_ref(name: &str) -> String {
        format!("refs/fit/ws/{name}")
    }

    /// Record the workspace's files, including untracked ones, as a git tree.
    pub fn snapshot(&self, ws: &Workspace) -> Result<String> {
        self.record(ws, false)
    }

    /// `snapshot`, for a command that only looks. If little was edited, what is new is not
    /// written to disk, and only `git_for` knows the tree.
    pub fn look(&self, ws: &Workspace) -> Result<String> {
        self.record(ws, true)
    }

    /// Git to ask about the files of a workspace after a `look` at them.
    pub fn git_for(&self, ws: &Workspace) -> &Git {
        match ws.path == self.cwd_top {
            true => self.git_here(),
            false => &self.git,
        }
    }

    /// Whether to store these files again at each look takes less than to write them once.
    fn is_little(&self, ws: &Workspace, found: &Differing) -> bool {
        let size = |path: &Vec<u8>| {
            let path = ws.path.join(Path::new(OsStr::from_bytes(path)));
            fs::symlink_metadata(path).map_or(u64::MAX, |meta| meta.len())
        };
        let sizes = found.changed.iter().chain(&found.new).map(size);
        found.changed.len() + found.new.len() <= 16 && sizes.fold(0, u64::saturating_add) <= 1 << 20
    }

    fn record(&self, ws: &Workspace, only_look: bool) -> Result<String> {
        if !ws.path.exists() {
            return Err(Error::new(
                "workspace_missing",
                format!(
                    "{} no longer exists; to forget the workspace and keep its checkpoints: fit \
                     drop --workspace {}",
                    ws.path.display(),
                    ws.name
                ),
            ));
        }
        let mut places = None;
        if let Some(index) = self.saved_index(ws)
            && let Some(old) = index.tree()
        {
            let look = Look::Closely(index.stamp);
            let listings = self.listings(&ws.name, &ws.path);
            let own = Git::at(&ws.path);
            let ignored = |path: &Path| self.ignores(ws, &own, path);
            places = index.scan(&ws.path, look, listings, ignored)?;
            if let Some(places) = &places {
                if places.is_empty() {
                    return Ok(old.to_string());
                }
                let found = places.by_file(&ws.path, ignored)?;
                // Directories without files.
                if found.as_ref().is_some_and(Differing::is_empty) {
                    return Ok(old.to_string());
                }
                if let Some(found) = &found
                    && only_look
                    && ws.path == self.cwd_top
                    && access::scratch().is_none()
                    && self.is_little(ws, found)
                {
                    let taken = self.git_here().with(|repo| {
                        store::keep_objects_in_memory(repo)?;
                        // See below. Nothing asks this one for its index later.
                        store::use_index(repo, &mut store::Index::new()?)?;
                        index.take_in(repo, &ws.path, found)
                    })?;
                    if let Some((tree, edits)) = taken {
                        // Else each look would read again the files that were written anew with
                        // what they had, and it would be less little each time.
                        if let Some(times) = index.only_times(&edits)
                            && let Ok(_lock) = self.ws_git(ws)
                            && self.write_index(&ws.name, &index, &times).is_ok()
                        {
                            note("noted times");
                        }
                        note("looked at edits");
                        return Ok(tree.to_string());
                    }
                }
                if let Some(found) = &found {
                    // Holds the lock, and removes what someone who was killed left behind.
                    let _lock = self.ws_git(ws)?;
                    let repo = Git::at(&ws.path).open()?;
                    // To find attributes, libgit2 would read the whole index of the workspace,
                    // for those that are not on disk. `by_file` has seen that all of them are.
                    store::use_index(&repo, &mut store::Index::new()?)?;
                    if let Some((tree, edits)) = index.take_in(&repo, &ws.path, found)? {
                        self.write_index(&ws.name, &index, &edits)?;
                        note("noted edits");
                        return Ok(tree.to_string());
                    }
                }
            }
        }

        let git = self.ws_git(ws)?;
        if !ws.only.is_empty() {
            self.follow_sparse(ws, &git)?;
        }
        let repo = git.open()?;
        let changed = match places {
            Some(places) => files::add_at(&repo, repo.index()?, Some(&places.all()))?,
            None => files::add_all(&repo)?,
        };
        let mut index = repo.index()?;
        let tree = index.write_tree_to(&repo)?;
        // The index then holds the trees of its directories, so that the next save need not
        // make them again. Once it does, it only has to be written if something changes.
        let stored = self.stored_file(&ws.name);
        if changed || !fs::read_to_string(&stored).is_ok_and(|s| s == self.index_stamp(&ws.name)) {
            index.write()?;
            fs::write(stored, self.index_stamp(&ws.name))?;
        }
        Ok(tree.to_string())
    }

    /// The private index as the last snapshot left it, unless there is something about it that
    /// only libgit2 can read.
    pub fn saved_index(&self, ws: &Workspace) -> Option<IndexFile> {
        match ws.only.is_empty() {
            true => self.saved_index_of(&ws.name),
            false => None,
        }
    }

    fn saved_index_of(&self, name: &str) -> Option<IndexFile> {
        let saved = fs::read_to_string(self.stored_file(name)).ok()?;
        if saved != self.index_stamp(name) {
            return None;
        }
        // All working trees have the same, and the one we are in is open already.
        let format = self.git_here().with(|r| Ok(r.object_format())).ok()?;
        IndexFile::read(&self.index_file(name), format)
    }

    /// Whether git ignores a path in a workspace. `own` is at the workspace, and stays open from
    /// one path to the next.
    fn ignores(&self, ws: &Workspace, own: &Git, path: &Path) -> Result<bool> {
        let git = if ws.path == self.cwd_top {
            self.git_here()
        } else {
            own
        };
        git.with(|r| Ok(r.is_path_ignored(path)?))
    }

    /// An index with the names of all files of a workspace that are not ignored. What it says
    /// about their contents can be old. `None` if only a snapshot can tell.
    pub fn names_in(&self, ws: &Workspace) -> Result<Option<IndexFile>> {
        let Some(index) = self.saved_index(ws) else {
            return Ok(None);
        };
        let own = Git::at(&ws.path);
        let ignored = |path: &Path| self.ignores(ws, &own, path);
        let listings = self.listings(&ws.name, &ws.path);
        let listings = listings.map(|all| all.about(self.index_stamp(&ws.name)));
        if let Some(listings) = &listings
            && listings.say_the_same(&ws.path, ignored)?
        {
            note("names as before");
            return Ok(Some(index));
        }
        let found = index.scan(&ws.path, Look::ForNames, listings, ignored)?;
        Ok(found.is_some_and(|found| found.is_empty()).then_some(index))
    }

    /// A copy of the private index, for hooks to look at and change. It holds what the last
    /// snapshot found, so the workspace must have been locked since. Remove it afterwards.
    pub fn index_for_hooks(&self, ws: &Workspace) -> Result<PathBuf> {
        let copy = Git::at(&ws.path).open()?.path().join("index.fit-hooks");
        access::copy_file(&self.index_file(&ws.name), &copy)?;
        Ok(copy)
    }

    /// Tells one state of the private index file from another.
    fn index_stamp(&self, name: &str) -> String {
        fs::metadata(self.index_file(name)).map_or(String::new(), |m| {
            format!("{} {} {}.{}", m.ino(), m.len(), m.mtime(), m.mtime_nsec())
        })
    }

    /// Make the private index agree with the workspace's own about which files are
    /// absent on purpose. That changes when someone uses `fit only` or `git sparse-checkout`, and
    /// git does not look at files that are marked as absent: edits to them would
    /// be missed.
    fn follow_sparse(&self, ws: &Workspace, private: &Git) -> Result<()> {
        let own = Git::at(&ws.path).open()?;
        let dir = own.path();
        let mut settings = Vec::new();
        for file in ["config.worktree", "info/sparse-checkout"] {
            settings.extend(fs::read(dir.join(file)).unwrap_or_default());
            settings.push(0);
        }
        let seen = self.sparse_file(&ws.name);
        if fs::read(&seen).is_ok_and(|old| old == settings) {
            return Ok(());
        }
        let private = private.open()?;
        let mut mine = private.index()?;
        let absent = |e: &store::IndexEntry| e.flags_extended & SKIP_WORKTREE != 0;
        for mut entry in own.index()?.iter() {
            let path = Path::new(OsStr::from_bytes(&entry.path));
            match (absent(&entry), mine.get_path(path, 0)) {
                (false, Some(mut known)) if absent(&known) => {
                    known.flags_extended &= !SKIP_WORKTREE;
                    mine.add(&known)?;
                }
                (true, known) if !known.as_ref().is_some_and(absent) => {
                    // Files are only taken away while they are as in the workspace's index.
                    entry.flags &= 0x0fff;
                    mine.add(&entry)?;
                }
                _ => {}
            }
        }
        mine.write()?;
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
            if fs::symlink_metadata(ws.path.join(names::path(&path))).is_ok() {
                continue;
            }
            match self.git.entry(&head.tree, &path)? {
                Some(_) => write.push(names::path(&path)),
                None => deleted.push(path),
            }
        }
        if !write.is_empty() {
            files::bring(&self.ws_git(ws)?.open()?, &write)?;
        }
        if !deleted.is_empty() {
            let shared = SharedIndex::take(&ws.path)?;
            let mut index = shared.repo.index()?;
            for path in &deleted {
                if let Some(mut entry) = index.get_path(&names::path(path), 0) {
                    entry.flags_extended &= !SKIP_WORKTREE;
                    index.add(&entry)?;
                }
            }
            index.write()?;
            shared.finish()?;
        }
        Ok(())
    }

    /// Start the private index of a new workspace, whose files are `base`.
    pub fn init_index(&self, ws: &Workspace, base: &str) -> Result<()> {
        // The size and time of every file have just been noted there. With a copy of that, the
        // first snapshot need not read them all again. It also has which files are absent on
        // purpose.
        let own = Git::at(&ws.path).open()?;
        if access::copy_file(&own.path().join("index"), &self.index_file(&ws.name)).is_ok() {
            return Ok(());
        }
        let private = self.ws_git(ws)?.open()?;
        let mut index = private.index()?;
        index.read_tree(&tree_at(&private, base)?)?;
        Ok(index.write()?)
    }

    /// The newest checkpoint. The caller holds the workspace's lock.
    pub fn head(&self, ws: &Workspace) -> Result<Checkpoint> {
        self.finish_move(ws)?;
        let name = Self::ws_ref(&ws.name);
        if access::scratch().is_some() && ws.is_main() && self.git.commit_id(&name).is_err() {
            // Nothing was ever saved here, and now it cannot be.
            let base = self.git.commit_id("HEAD")?;
            return Ok(Checkpoint {
                tree: self.git.tree_of(&base)?,
                meta: Meta::new(ws, Kind::Spawn, &base),
                id: base,
            });
        }
        self.checkpoint(&name).map_err(|e| {
            if ws.is_main() || self.has_workspace(&ws.name) {
                return e;
            }
            // By another command, while this one waited for the lock.
            dropped_meanwhile(&ws.name)
        })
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
        write_state(&file, &plan)?;
        if let Err(e) = self.switch_files(ws, &head.tree, tree) {
            sys::delete(file)?; // nothing was changed
            return Err(e);
        }
        step("switched");
        let new = self.append(ws, head, tree, meta)?;
        step("followed");
        self.set_base(ws, &new.meta.base)?;
        self.reveal(ws, &new)?;
        sys::delete(file)?;
        Ok(new)
    }

    /// Finish what `move_forward` was killed during, if anything.
    fn finish_move(&self, ws: &Workspace) -> Result<()> {
        // Whoever only looks and may not write leaves that to the next one.
        if access::scratch().is_some() {
            return Ok(());
        }
        let file = self.move_file(&ws.name);
        let plan: Move = match sys::read(&file) {
            Ok(bytes) => {
                let advice = "it says how a sync that was cut off goes on; to stay with the files \
                              as they are, remove it, then look at fit diff before you land";
                read_state(&file, &bytes, advice)?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let mut head = self.checkpoint(&Self::ws_ref(&ws.name))?;
        // The index is written last, so this tells if all files were changed.
        // Later edits are not in it yet: every snapshot comes after a `head`.
        let indexed = || -> Result<String> {
            let repo = self.ws_git(ws)?.open()?;
            Ok(repo.index()?.write_tree_to(&repo)?.to_string())
        };
        if head.id == plan.from && ws.path.exists() && indexed()? == plan.tree {
            head = self.append(ws, &head, &plan.tree, plan.meta.clone())?;
        }
        if head.tree == plan.tree && head.meta.base == plan.meta.base && ws.path.exists() {
            self.set_base(ws, &head.meta.base)?;
            self.reveal(ws, &head)?;
        }
        sys::delete(file)?;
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

    /// Change the workspace's files from one snapshot to another. Refuses, changing
    /// nothing, if a file was modified since `from` was taken.
    pub fn switch_files(&self, ws: &Workspace, from: &str, to: &str) -> Result<()> {
        self.switch(ws, from, to, None)
    }

    /// `switch_files`, but files stay that are ignored again in `to`, unless the commit `base`
    /// has them.
    pub fn switch_back(&self, ws: &Workspace, from: &str, to: &str, base: &str) -> Result<()> {
        self.switch(ws, from, to, Some(base))
    }

    fn switch(&self, ws: &Workspace, from: &str, to: &str, spare: Option<&str>) -> Result<()> {
        let git = self.ws_git(ws)?;
        if let Some(index) = self.saved_index(ws)
            && access::scratch().is_none()
        {
            let repo = Git::at(&ws.path).open()?;
            let (old, new) = (tree_at(&repo, from)?.id(), tree_at(&repo, to)?.id());
            if let Some(done) = exchange::switch(&repo, &index, old, new, spare.is_some())? {
                match index.exchanged(&repo, &done)? {
                    Some(edits) => self.write_index(&ws.name, &index, &edits)?,
                    None => done.note_in(&git.open()?)?,
                }
                return Ok(());
            }
        }
        let repo = git.open()?;
        let spare = spare.map(|base| tree_at(&repo, base)).transpose()?;
        let (from, to) = (tree_at(&repo, from)?, tree_at(&repo, to)?);
        files::switch(&repo, &from, &to, spare.as_ref())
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
        // With other rules, files that were ignored can be part of the workspace now. Without
        // them in this checkpoint, the next `undo` would take back only that they came.
        let changed = self.git.changed_files(&head.tree, tree)?;
        if !changed
            .iter()
            .any(|f| f.rsplit('/').next() == Some(".gitignore"))
        {
            return Ok(new);
        }
        let now = self.snapshot(ws)?;
        if now == new.tree {
            return Ok(new);
        }
        let name = Self::ws_ref(&ws.name);
        self.git.update_ref(&name, &head.id, Expect::Id(&new.id))?;
        self.append(ws, head, &now, new.meta)
    }

    /// Point the workspace's own HEAD and staging area at a new base, so that
    /// plain `git status` and `git diff` stay meaningful inside it.
    pub fn set_base(&self, ws: &Workspace, base: &str) -> Result<()> {
        let shared = SharedIndex::take(&ws.path)?;
        let own = &shared.repo;
        own.set_head_detached(oid(base)?)?;
        // Fit's index knows the size and time of every file. With those, the agent's next
        // `git status` need not read the files.
        let private = store::Index::open_ext(&self.index_file(&ws.name), own.object_format())?;
        files::read_tree(own, &tree_at(own, base)?, Some(&private))?;
        shared.finish()
    }

    /// A throwaway commit holding `tree` as one change on top of `base`.
    pub fn as_change(&self, tree: &str, base: &str) -> Result<String> {
        self.git
            .commit_tree(tree, &[base], "fit: temporary\n", By::Fit)
    }

    /// Three-way merge of trees, whatever their history.
    pub fn merge_trees(&self, base: &str, ours: &str, theirs: &str) -> Result<Merge> {
        self.git.merge_trees(base, ours, theirs)
    }

    /// Merge the change from `base` to `tree` into `tip`, and nothing else that `base` has, should
    /// `tip` not be based on it. See `rewritten` for what `base` is then.
    pub fn merge_change(&self, tip: &str, tree: &str, base: &str) -> Result<Merge> {
        if tip == base {
            return Ok(Merge {
                tree: tree.to_string(),
                conflicts: Vec::new(),
            });
        }
        self.git.merge_trees(base, tip, tree)
    }
}

pub fn dropped_meanwhile(name: &str) -> Error {
    Error::new(
        "unknown_workspace",
        format!("workspace '{name}' was dropped meanwhile"),
    )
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

/// Replace a file of fit's own as a whole. It reaches the disk before it takes the place of the
/// old one, or a power cut could leave an empty file there. The caller holds the lock.
pub fn write_state(file: &Path, what: &impl Serialize) -> Result<()> {
    prepare_state(file, what)?.put()
}

/// A file that is on the disk already, but not yet in its place.
pub struct Prepared {
    tmp: PathBuf,
    file: PathBuf,
}

impl Prepared {
    pub fn put(self) -> Result<()> {
        Ok(sys::replace(&self.tmp, &self.file)?)
    }
}

/// The first half of `write_state`, which has to wait for the disk.
pub fn prepare_state(file: &Path, what: &impl Serialize) -> Result<Prepared> {
    let tmp = file.with_extension("tmp");
    let mut new = File::create(&tmp)?;
    new.write_all(&serde_json::to_vec_pretty(what)?)?;
    new.sync_all()?;
    drop(new); // Windows does not rename what is open
    Ok(Prepared {
        tmp,
        file: file.to_path_buf(),
    })
}

/// What such a file holds. If it is damaged, the error says which one, and `advice`.
pub fn read_state<T: serde::de::DeserializeOwned>(
    file: &Path,
    bytes: &[u8],
    advice: &str,
) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|e| {
        let why = format!("{} is damaged ({e}); {advice}", file.display());
        Error::new("corrupt_state", why).with(json!({ "file": file }))
    })
}

/// What the workspace is called that someone gives the name of a branch, such as `fix/login`:
/// `fix-login`. Its name is also that of files, a ref and a directory, so it has no slashes.
/// Not for what can be a path or a commit as well.
pub fn workspace_name(given: &str) -> Result<String> {
    let name = given.replace('/', "-");
    if given.split('/').any(str::is_empty) || validate_name(&name).is_err() {
        return Err(invalid_name(given));
    }
    Ok(name)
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
    if ok { Ok(()) } else { Err(invalid_name(name)) }
}

fn invalid_name(name: &str) -> Error {
    let why = format!(
        "'{name}' is not a valid name: use at most 64 letters, digits, '-', '_', '.' and '/'"
    );
    Error::new("invalid_name", why)
}
