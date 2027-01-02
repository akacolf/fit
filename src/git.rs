//! Access to a repository in git's format, in-process through libgit2.
//!
//! No `git` has to be installed. What libgit2 leaves to its users is in modules of its
//! own: writing and saving files in `files`, sparse checkouts in `sparse`, filters
//! that are programs in `filter`, and signing in `sign`.

use crate::crash::note;
use crate::error::{Error, Result};
use crate::lockfile::PATIENCE;
use crate::objects::{self, Item, Object, Objects};
use crate::refs::{self, Ref, Refs};
use crate::store::{
    self, Binding, BranchType, Commit, Diff, DiffFindOptions, DiffFormat, DiffLine, DiffOptions,
    DiffStatsFormat, Index, IndexEntry, IndexTime, MergeFileInput, MergeFileOptions, MergeOptions,
    ObjectFormat, ObjectType, Oid, Patch, Repository, RepositoryOpenFlags, Signature, Tree,
};
use crate::sys::MetadataExt;
use crate::sys::OsStrExt;
use crate::{files, filter, hooks, names, patches, sign};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{CStr, OsStr, c_char};
use std::fs::{File, Metadata};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

pub struct Git {
    dir: PathBuf,
    index: Option<PathBuf>,
    /// Lock on the private index.
    guard: Option<File>,
    /// Open repositories that nobody uses right now. A libgit2 repository is for one
    /// thread at a time, and commands look at many workspaces at once.
    pool: Mutex<Vec<Repository>>,
    /// `None` if libgit2 is to read them all.
    objects: OnceLock<Option<Objects>>,
    /// `None` if libgit2 is to read them all.
    refs: OnceLock<Option<Refs>>,
    /// The trees compared last, and what differs. To show a patch, that is needed twice.
    compared: Mutex<Option<Compared>>,
}

type Compared = ((Oid, Oid), Arc<Vec<Change>>);

/// With more packs than this, libgit2 reads the objects. It lists all packs whenever it
/// opens a repository, which it still does to find refs, and with many of them a second
/// list takes longer than we save. Git packs anew when there are more than 50.
const MOST_PACKS: usize = 50;

/// Files that differ, each with git's letter for how.
pub type Letters = Vec<(String, String)>;

/// What a ref must hold for an update to go ahead.
#[derive(Clone, Copy)]
pub enum Expect<'a> {
    Anything,
    Missing,
    Id(&'a str),
}

/// Who a new commit is by.
#[derive(Clone, Copy)]
pub enum By<'a> {
    /// fit itself, for its own bookkeeping.
    Fit,
    /// Whoever is running this command, going by git's settings.
    User,
    /// `Name <email>` of the author and of the committer.
    Someone(&'a str, &'a str),
}

/// One version of a conflicting file. Stage 1 is the common base, 2 is ours and
/// 3 is theirs.
#[derive(Clone)]
pub struct Stage {
    pub stage: u8,
    pub mode: String,
    pub blob: String,
    pub path: String,
}

/// Where a line came from.
pub struct Blame {
    pub commit: String,
    pub path: String,
    pub line: usize,
    pub text: String,
}

/// Variables that are set when fit runs inside a git hook, and would redirect
/// any git started from here, such as by a test command.
pub const REDIRECTING_VARS: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
    "GIT_OBJECT_DIRECTORY",
];

/// A commit as stored, without interpreting it.
pub struct RawCommit {
    pub id: String,
    pub tree: String,
    pub message: String,
}

pub struct Merge {
    pub tree: String,
    pub conflicts: Vec<String>,
}

/// A merge with every version of what conflicts.
struct Merged {
    tree: Oid,
    stages: Vec<Stage>,
}

pub const SKIP_WORKTREE: u16 = 1 << 14;

pub fn raw_repo(repo: &Repository) -> *mut store::raw::git_repository {
    repo.raw()
}

pub fn oid(id: &str) -> Result<Oid> {
    let format = if id.len() == 64 {
        ObjectFormat::Sha256
    } else {
        ObjectFormat::Sha1
    };
    Ok(Oid::from_str_ext(id, format)?)
}

/// A mode the way git writes it.
pub fn mode(mode: u32) -> String {
    format!("{mode:06o}")
}

/// The files that `r` has at `tree`, which may also be a commit.
pub fn tree_at<'r>(r: &'r Repository, tree: &str) -> Result<Tree<'r>> {
    Ok(r.find_object(oid(tree)?, None)?.peel_to_tree()?)
}

/// What a tree has. All ids in a repository are as long as `top`, one of them.
fn items<'a>(tree: &'a [u8], top: &str) -> Result<Vec<Item<'a>>> {
    objects::items(tree, top.len() / 2)
        .map_err(|_| Error::new("git_failed", format!("a directory in {top} is damaged")))
}

fn lossy(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

/// In a clone without all contents, say that this is why something was not found.
fn lacking(repo: &Repository, e: Error) -> Error {
    let partial = || {
        let config = repo.config().and_then(|mut c| c.snapshot());
        config.is_ok_and(|c| {
            let mut found = c.entries(Some("^remote\\..*\\.(promisor|partialclonefilter)$"));
            found
                .as_mut()
                .is_ok_and(|all| all.next().is_some_and(|e| e.is_ok()))
        })
    };
    if e.code == "git_failed" && e.message.starts_with("object not found") && partial() {
        return Error::new(
            "partial_clone",
            format!(
                "this clone was made without all contents, and fit cannot get what is missing \
                 here; make a complete one with fit clone ({})",
                e.message
            ),
        );
    }
    e
}

impl Git {
    pub fn at(dir: impl AsRef<Path>) -> Self {
        Self {
            dir: dir.as_ref().to_path_buf(),
            index: None,
            guard: None,
            pool: Mutex::new(Vec::new()),
            objects: OnceLock::new(),
            refs: OnceLock::new(),
            compared: Mutex::new(None),
        }
    }

    /// `at`, with a repository of that directory that is open already, so that it need not
    /// be opened and its settings read once more.
    pub fn keeping(dir: impl AsRef<Path>, open: Repository) -> Self {
        let git = Self::at(dir);
        git.pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(open);
        git
    }

    /// Use a private index, so the agent's own staging area is never touched.
    ///
    /// The lock on `guard` lasts for as long as this value, so once we have it, a
    /// leftover `.lock` file belongs to nobody and would only block us.
    pub fn with_index(mut self, index: PathBuf, guard: File) -> Result<Self> {
        guard.lock()?;
        let mut stale = index.clone().into_os_string();
        stale.push(".lock");
        match std::fs::remove_file(stale) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        self.index = Some(index);
        self.guard = Some(guard);
        Ok(self)
    }

    /// A repository of one's own, to change its index.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn open(&self) -> Result<Repository> {
        filter::register();
        let none: [&str; 0] = [];
        // Settings in the environment count, such as GIT_CONFIG_GLOBAL.
        let repo =
            Repository::open_ext(&self.dir, RepositoryOpenFlags::FROM_ENV, none).map_err(|e| {
                match e.code() {
                    store::ErrorCode::NotFound => {
                        Error::new("not_a_repo", "not inside a git working tree")
                    }
                    store::ErrorCode::Owner => Error::new(
                        "unsafe_repo",
                        format!(
                            "{}; if you trust it: fit config --global safe.directory <path>",
                            e.message()
                        ),
                    ),
                    _ => Error::new(
                        "unreadable_repo",
                        format!("cannot open {}: {}", self.dir.display(), e.message()),
                    ),
                }
            })?;
        if let Some(path) = &self.index {
            let mut index = Index::open_ext(path, repo.object_format())?;
            store::use_index(&repo, &mut index)?;
        }
        if let Some(dir) = crate::access::scratch_objects() {
            store::write_objects_to(&repo, &dir)?;
        }
        Ok(repo)
    }

    /// Look something up. For changes to an index, use `open`.
    pub fn with<T>(&self, f: impl FnOnce(&Repository) -> Result<T>) -> Result<T> {
        let free = || self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let idle = free().pop();
        let repo = match idle {
            Some(repo) => repo,
            None => self.open()?,
        };
        let result = f(&repo).map_err(|e| lacking(&repo, e));
        free().push(repo);
        result
    }

    /// Like `with`, if the reason why it failed does not matter.
    pub fn fast<T>(
        &self,
        f: impl FnOnce(&Repository) -> std::result::Result<T, store::Error>,
    ) -> Option<T> {
        self.with(|r| Ok(f(r)?)).ok()
    }

    // --- settings

    /// A setting, if it has a value. The last one counts.
    pub fn config(&self, key: &str) -> Result<Option<String>> {
        let key = config_key(key);
        let mut from_env = config_from_env().into_iter().rev();
        if let Some((_, value)) = from_env.find(|(name, _)| *name == key) {
            return Ok(Some(value).filter(|value| !value.is_empty()));
        }
        let read = |config: store::Config| match config.get_entry(&key) {
            Ok(entry) => Ok(Some(lossy(entry.value_bytes()))),
            Err(e) if e.code() == store::ErrorCode::NotFound => Ok(None),
            Err(e) if e.code() == store::ErrorCode::InvalidSpec => Ok(None),
            Err(e) => Err(Error::from(e)),
        };
        let found = match self.with(|r| read(r.config()?)) {
            // Those for all repositories count everywhere.
            Err(e) if e.code == "not_a_repo" => read(settings_for_all()?)?,
            other => other?,
        };
        Ok(found.filter(|value| !value.is_empty()))
    }

    /// Every setting as text, to notice when any of them changes.
    pub fn settings(&self) -> Result<String> {
        Ok(format!("{:?}", self.all_config()?))
    }

    fn all_config(&self) -> Result<BTreeMap<String, String>> {
        let read = |config: store::Config| {
            let mut all = BTreeMap::new();
            config.entries(None)?.for_each(|entry| {
                all.insert(lossy(entry.name_bytes()), lossy(entry.value_bytes()));
            })?;
            Ok(all)
        };
        let mut all = match self.with(|r| read(r.config()?.snapshot()?)) {
            // Those for all repositories count everywhere.
            Err(e) if e.code == "not_a_repo" => read(settings_for_all()?.snapshot()?)?,
            other => other?,
        };
        all.extend(config_from_env());
        Ok(all)
    }

    // --- refs and commits

    /// Our reader of refs. Where it has no answer, libgit2 is asked.
    fn known_refs(&self) -> Option<&Refs> {
        if self.refs.get().is_none() {
            let found = self.with(|r| {
                // With a namespace, refs are in another place.
                let usual = std::env::var_os("GIT_NAMESPACE").is_none();
                let refs = usual.then(|| Refs::at(r.path(), r.commondir(), r.object_format()));
                Ok(refs.flatten())
            });
            // What is wrong with the repository is for the caller to find out.
            let _ = self.refs.set(found.ok()?);
        }
        self.refs.get()?.as_ref()
    }

    fn revision(&self, rev: &str) -> Option<Oid> {
        let refs = self.known_refs()?;
        if self.objects.get().is_some() {
            return refs.find(rev, &|id| self.object(id).ok());
        }
        // To list and open the packs a second time, for a commit or two, takes longer than
        // we save. By its full id, libgit2 also finds what it has read and checked before.
        let (id, steps) = refs.start(rev)?;
        self.fast(|r| Ok(r.revparse_single(&format!("{id}{steps}"))?.id()))
    }

    /// The branch that is checked out here. `None` if HEAD is detached.
    pub fn current_branch(&self) -> Option<String> {
        match self.known_refs().and_then(|refs| refs.read("HEAD")) {
            Some(Ref::To(name)) => return name.strip_prefix("refs/heads/").map(String::from),
            Some(Ref::Id(_)) => return None,
            _ => {}
        }
        self.fast(|r| {
            let head = r.find_reference("HEAD")?;
            Ok(head
                .symbolic_target()?
                .and_then(|name| name.strip_prefix("refs/heads/"))
                .map(String::from))
        })?
    }

    /// Resolve a revision to a full commit id.
    pub fn commit_id(&self, rev: &str) -> Result<String> {
        // In `:/text`, all that follows is searched for, and only commits are found.
        let spec = if rev.starts_with(":/") {
            rev.to_string()
        } else {
            format!("{rev}^{{commit}}")
        };
        if let Some(id) = self.revision(&spec) {
            return Ok(id.to_string());
        }
        self.fast(|r| Ok(r.revparse_single(&spec)?.id().to_string()))
            .ok_or_else(|| {
                let current = self.current_branch();
                let about_here =
                    rev == "HEAD" || rev.strip_prefix("refs/heads/") == current.as_deref();
                let why = match current {
                    Some(branch) if about_here => format!(
                        "there are no commits on {branch} yet; to make the first one: fit commit \
                         -m <message>"
                    ),
                    _ => format!("no such commit: {rev}"),
                };
                Error::new("unknown_revision", why)
            })
    }

    pub fn tree_of(&self, commit: &str) -> Result<String> {
        let spec = format!("{commit}^{{tree}}");
        if let Some(id) = self.revision(&spec) {
            return Ok(id.to_string());
        }
        self.with(|r| Ok(r.revparse_single(&spec)?.id().to_string()))
    }

    /// Up to `limit` commits from `rev` back along first parents.
    pub fn first_parents(&self, rev: &str, limit: usize) -> Result<Vec<RawCommit>> {
        self.with(|r| {
            let mut next = Some(r.revparse_single(rev)?.peel_to_commit()?);
            let mut all = Vec::new();
            while let Some(commit) = next.take().filter(|_| all.len() < limit) {
                let message = String::from_utf8_lossy(commit.message_bytes()).into_owned();
                // Checkpoints sit on top of ordinary history, which can be huge.
                let ours = message.starts_with(CHECKPOINT_PREFIX);
                all.push(RawCommit {
                    id: commit.id().to_string(),
                    tree: commit.tree_id().to_string(),
                    message,
                });
                if ours && commit.parent_count() > 0 {
                    next = Some(commit.parent(0)?);
                }
            }
            Ok(all)
        })
    }

    /// The commits that `tip` has and `base` does not, oldest first, taking each
    /// merge as a whole.
    pub fn landed_since(&self, base: &str, tip: &str) -> Result<Vec<String>> {
        self.with(|r| {
            let mut walk = r.revwalk()?;
            walk.simplify_first_parent()?;
            walk.push(oid(tip)?)?;
            walk.hide(oid(base)?)?;
            let mut all = Vec::new();
            for id in walk {
                all.push(id?.to_string());
            }
            all.reverse();
            Ok(all)
        })
    }

    pub fn is_ancestor(&self, ancestor: &str, of: &str) -> Result<bool> {
        if ancestor == of {
            return Ok(true);
        }
        self.with(|r| Ok(r.graph_descendant_of(oid(of)?, oid(ancestor)?)?))
    }

    /// The commits that both have and that no other such commit is based on, newest first.
    pub fn merge_bases(&self, one: &str, other: &str) -> Result<Vec<String>> {
        self.with(|r| {
            let found = match r.merge_bases(oid(one)?, oid(other)?) {
                Err(e) if e.code() == store::ErrorCode::NotFound => return Ok(Vec::new()),
                found => found?,
            };
            let mut all = Vec::new();
            for id in found.iter() {
                all.push((r.find_commit(*id)?.time().seconds(), id.to_string()));
            }
            all.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
            Ok(all.into_iter().map(|(_, id)| id).collect())
        })
    }

    /// Whether the oldest commits here have parents that were left out.
    pub fn is_shallow(&self) -> Result<bool> {
        self.with(|r| Ok(r.is_shallow()))
    }

    /// How many commits `tip` has that `base` does not.
    pub fn count_ahead(&self, base: &str, tip: &str) -> Result<u64> {
        if base == tip {
            return Ok(0);
        }
        self.with(|r| Ok(r.graph_ahead_behind(oid(tip)?, oid(base)?)?.0 as u64))
    }

    /// Update a ref, if it still holds what we expect.
    pub fn update_ref(&self, name: &str, id: &str, expect: Expect) -> Result<()> {
        self.with(|r| {
            let new = oid(id)?;
            let none = "0".repeat(id.len());
            let old = match expect {
                Expect::Id(old) => old.to_string(),
                _ => r.refname_to_id(name).map_or(none, |id| id.to_string()),
            };
            hooks::around_refs(r, &[(name, old, id.to_string())], || {
                let change = || match expect {
                    Expect::Anything => r.reference(name, new, true, "fit").map(drop),
                    Expect::Missing => r.reference(name, new, false, "fit").map(drop),
                    Expect::Id(old) => r
                        .reference_matching(
                            name,
                            new,
                            true,
                            Oid::from_str_ext(old, r.object_format())?,
                            "fit",
                        )
                        .map(drop),
                };
                match when_free(|| with_fsync(change)) {
                    Err(e) if was_packed(&e) && r.refname_to_id(name).is_ok_and(|id| id == new) => {
                        Ok(())
                    }
                    done => Ok(done?),
                }
            })
        })
    }

    /// Have `delete` remove the ref `name` from its own file, once it is nowhere else.
    fn delete_with(
        &self,
        (name, old): (&str, &str),
        mut delete: impl FnMut() -> std::result::Result<(), store::Error>,
    ) -> Result<()> {
        let mut out = None;
        if let Some(refs) = self.known_refs() {
            out = Some(refs.take_out(name, old, false)?);
        }
        let mut tries = 0;
        let done = when_free(|| {
            tries += 1;
            delete()
        });
        match done {
            // That was all there was of it, or the last try failed only after it was gone.
            Err(e)
                if e.code() == store::ErrorCode::NotFound
                    && (tries > 1 || matches!(out, Some((_, true)))) =>
            {
                Ok(())
            }
            done => Ok(done?),
        }
    }

    /// Put all refs into one file. Says whether that could be done.
    pub fn pack_refs(&self) -> Result<bool> {
        let read = |id| self.object(id).ok();
        self.known_refs()
            .map_or(Ok(false), |refs| refs.pack_all(&read))
    }

    /// Delete a ref, if it is there and still holds what we expect.
    pub fn delete_ref(&self, name: &str, expect: Option<&str>) -> Result<()> {
        self.with(|r| {
            let mut found = match when_free(|| r.find_reference(name)) {
                Err(e) if e.code() == store::ErrorCode::NotFound => return Ok(()),
                other => other?,
            };
            let old = found.target().map_or(String::new(), |id| id.to_string());
            if expect.is_some_and(|id| id != old) {
                return Err(Error::new("git_failed", format!("{name} has moved")));
            }
            let none = "0".repeat(old.len());
            hooks::around_refs(r, &[(name, old.clone(), none)], || {
                self.delete_with((name, &old), || with_fsync(|| found.delete()))
            })
        })
    }

    /// Create a commit object.
    pub fn commit_tree(
        &self,
        tree: &str,
        parents: &[&str],
        message: &str,
        by: By,
    ) -> Result<String> {
        self.with(|r| {
            let (author, committer) = match by {
                By::Fit => {
                    let fit = Signature::now("fit", "fit@localhost")?;
                    (fit.clone(), fit)
                }
                By::User => (person(r, "AUTHOR")?, person(r, "COMMITTER")?),
                By::Someone(author, committer) => (named(author)?, named(committer)?),
            };
            let tree = r.find_tree(oid(tree)?)?;
            let parents = parents
                .iter()
                .map(|p| Ok(r.find_commit(oid(p)?)?))
                .collect::<Result<Vec<_>>>()?;
            let parents: Vec<_> = parents.iter().collect();
            let mut message = message.to_string();
            if !message.is_empty() && !message.ends_with('\n') {
                message.push('\n');
            }
            if matches!(by, By::Fit) || !sign::wanted(r, "commit.gpgsign") {
                let id = r.commit(None, &author, &committer, &message, &tree, &parents)?;
                return Ok(id.to_string());
            }
            let content = r.commit_create_buffer(&author, &committer, &message, &tree, &parents)?;
            let content = content
                .as_str()
                .map_err(|_| Error::new("signing_failed", "the commit is not UTF-8"))?
                .to_string();
            let signature = sign::sign(r, content.as_bytes(), &shown(&committer))?;
            let field = match r.object_format() {
                ObjectFormat::Sha256 => "gpgsig-sha256",
                _ => "gpgsig",
            };
            let signature = signature.trim_end();
            Ok(r.commit_signed(&content, signature, Some(field))?
                .to_string())
        })
    }

    /// `Name <email>` for a role: `AUTHOR` or `COMMITTER`.
    pub fn identity(&self, role: &str) -> Result<String> {
        self.with(|r| Ok(shown(&person(r, role)?)))
    }

    /// The message of a commit, without the final newlines.
    pub fn message(&self, commit: &str) -> Result<String> {
        let content = self.object_of(oid(commit)?, ObjectType::Commit)?;
        Ok(text(objects::message(&content)))
    }

    /// The message of an annotated tag, given by the full name of its ref. `None` if the
    /// ref leads to something else.
    pub fn tag_message(&self, name: &str) -> Result<Option<String>> {
        if let Some(Ref::Id(id)) = self.known_refs().and_then(|refs| refs.read(name)) {
            let (kind, content) = self.object(id)?;
            return Ok((kind == ObjectType::Tag).then(|| text(objects::tag_message(&content))));
        }
        self.with(|r| {
            let tag = r.find_reference(name)?.peel_to_tag().ok();
            Ok(tag.map(|tag| text(tag.message_bytes().unwrap_or_default())))
        })
    }

    /// `Name <email>` of the author of a commit.
    /// The commits that a branch has been at, the newest first, and when it got there.
    pub fn moves(&self, branch: &str) -> Result<Vec<(String, u64)>> {
        self.with(|r| {
            let log = r.reflog(&format!("refs/heads/{branch}"))?;
            let time = |seconds: i64| seconds.try_into().unwrap_or(0);
            Ok(log
                .iter()
                .map(|e| (e.id_new().to_string(), time(e.committer().when().seconds())))
                .collect())
        })
    }

    pub fn committed_unix(&self, commit: &str) -> Result<u64> {
        self.with(|r| {
            let time = r.find_commit(oid(commit)?)?.time().seconds();
            Ok(time.try_into().unwrap_or(0))
        })
    }

    pub fn author(&self, commit: &str) -> Result<String> {
        self.with(|r| Ok(shown(&r.find_commit(oid(commit)?)?.author())))
    }

    // --- branches

    /// Names of the local branches with their commits.
    pub fn branches(&self) -> Result<Vec<(String, String)>> {
        self.refs("refs/heads/")
    }

    /// The refs below `prefix`, by the rest of their names, that lead to a commit.
    pub fn refs(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        if let Some(found) = self.known_refs().and_then(|refs| refs.below(prefix)) {
            let read = |id| self.object(id).ok();
            let mut all: Vec<_> = found
                .into_iter()
                .filter_map(|(name, id)| {
                    // Left behind by a clone, a ref can lead nowhere.
                    let (id, _) = refs::peel(id, read(id)?, Some(ObjectType::Commit), &read)?;
                    Some((name.strip_prefix(prefix)?.to_string(), id.to_string()))
                })
                .collect();
            all.sort();
            return Ok(all);
        }
        self.with(|r| {
            let mut all = Vec::new();
            for found in r.references_glob(&format!("{prefix}*"))? {
                let found = found?;
                let name = lossy(found.name_bytes());
                // Left behind by a clone, a ref can lead nowhere.
                if let (Some(name), Ok(commit)) =
                    (name.strip_prefix(prefix), found.peel_to_commit())
                {
                    all.push((name.to_string(), commit.id().to_string()));
                }
            }
            all.sort();
            Ok(all)
        })
    }

    pub fn create_branch(&self, name: &str, commit: &str) -> Result<()> {
        self.update_ref(&format!("refs/heads/{name}"), commit, Expect::Missing)
    }

    /// Delete a branch with its settings.
    pub fn delete_branch(&self, name: &str) -> Result<()> {
        self.with(|r| {
            let mut branch = r.find_branch(name, BranchType::Local)?;
            let old = branch
                .get()
                .target()
                .map_or(String::new(), |id| id.to_string());
            let none = "0".repeat(old.len());
            let full = format!("refs/heads/{name}");
            hooks::around_refs(r, &[(&full, old.clone(), none)], || {
                self.delete_with((&full, &old), || branch.delete())
            })
        })
    }

    /// Rename a branch, along with its settings and wherever it is checked out.
    pub fn rename_branch(&self, name: &str, new: &str) -> Result<()> {
        self.with(|r| {
            let full = format!("refs/heads/{name}");
            // `find_branch` says of any trouble that there is no such branch.
            let mut branch = match when_free(|| r.find_reference(&full)) {
                Ok(found) => store::Branch::wrap(found),
                Err(_) => r.find_branch(name, BranchType::Local)?,
            };
            let id = branch
                .get()
                .target()
                .map_or(String::new(), |id| id.to_string());
            let none = "0".repeat(id.len());
            let (from, to) = (full, format!("refs/heads/{new}"));
            let changes = [(&*from, id.clone(), none.clone()), (&*to, none, id.clone())];
            hooks::around_refs(r, &changes, || {
                let refs = self.known_refs();
                let _alone = refs
                    .map(|refs| refs.take_out(&from, &id, true))
                    .transpose()?;
                // libgit2 deletes the old name before it has the lock on the new one. If it does
                // not get that, the branch has to be back, for the next try or for good.
                let gone = |name: &str| {
                    // Not knowing it because of a passing trouble would lose the branch.
                    let found = when_free(|| r.find_reference(name));
                    found.is_err_and(|e| e.code() == store::ErrorCode::NotFound)
                };
                let rename = || {
                    let done = branch.rename(new, false).map(drop);
                    if done.is_err() && gone(&from) && gone(&to) {
                        let id = Oid::from_str_ext(&id, r.object_format())?;
                        when_free(|| r.reference(&from, id, false, "fit").map(drop))?;
                    }
                    done
                };
                Ok(when_free(rename)?)
            })
        })
    }

    /// The ref that a branch follows, which may be gone, if it is set to follow one.
    pub fn upstream(&self, branch: &str) -> Option<String> {
        self.fast(|r| {
            let name = r.branch_upstream_name(&format!("refs/heads/{branch}"))?;
            name.as_str()
                .map(String::from)
                .map_err(|e| store::Error::from_str(&e.to_string()))
        })
    }

    // --- files in commits

    /// Any object. Where we cannot read one, libgit2 has a try, and says what is wrong.
    fn object(&self, id: Oid) -> Result<Object> {
        let ours = match self.objects.get() {
            Some(known) => known,
            None => {
                let found = self.with(|r| {
                    // Git can be told to keep them elsewhere.
                    let moved = ["GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"]
                        .iter()
                        .any(|name| std::env::var_os(name).is_some());
                    let dir = r.commondir().join("objects");
                    let ours = !moved && objects::packs_in(&dir) <= MOST_PACKS;
                    Ok(ours.then(|| Objects::at(&dir, r.object_format())))
                })?;
                self.objects.get_or_init(|| found)
            }
        };
        if let Some(Ok(found)) = ours.as_ref().map(|all| all.read(id)) {
            return Ok(found);
        }
        self.with(|r| {
            let odb = r.odb()?;
            let found = odb.read(id)?;
            Ok((found.kind(), Arc::new(found.data().to_vec())))
        })
    }

    fn object_of(&self, id: Oid, wanted: ObjectType) -> Result<Arc<Vec<u8>>> {
        match self.object(id)? {
            (kind, content) if kind == wanted => Ok(content),
            (kind, _) => Err(Error::new(
                "git_failed",
                format!("{id} is a {kind} and not a {wanted}"),
            )),
        }
    }

    /// The content of a tree, given by its own id or that of a commit or tag.
    fn tree(&self, id: &str) -> Result<Arc<Vec<u8>>> {
        Ok(self.id_and_tree(oid(id)?)?.1)
    }

    fn tree_id(&self, id: &str) -> Result<Oid> {
        Ok(self.id_and_tree(oid(id)?)?.0)
    }

    fn id_and_tree(&self, mut id: Oid) -> Result<(Oid, Arc<Vec<u8>>)> {
        loop {
            let (kind, content) = self.object(id)?;
            let next = match kind {
                ObjectType::Tree => return Ok((id, content)),
                ObjectType::Commit => objects::first_id(&content, "tree"),
                ObjectType::Tag => objects::first_id(&content, "object"),
                _ => None,
            };
            id = next.ok_or_else(|| Error::new("git_failed", format!("{id} has no files")))?;
        }
    }

    /// The contents of a file in a commit, if it is there and is a file or a link.
    fn file_in(&self, commit: Oid, path: &str) -> Result<Option<Oid>> {
        let (mut tree, mut content) = self.id_and_tree(commit)?;
        let path = names::bytes(path);
        let mut parts = path.split(|b| *b == b'/').peekable();
        while let Some(part) = parts.next() {
            let found = objects::item_of(&content, part, tree.as_bytes().len());
            let found = found.map_err(|_| {
                Error::new("git_failed", format!("a directory in {commit} is damaged"))
            })?;
            match found {
                Some(item) if item.is_dir() && parts.peek().is_some() => {
                    tree = item.id;
                    content = self.object_of(tree, ObjectType::Tree)?;
                }
                Some(item) if parts.peek().is_none() && !item.is_dir() => {
                    // A submodule is none.
                    return Ok((item.mode & KIND != 0o160000).then_some(item.id));
                }
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// The mode and id of a path in a tree.
    fn find(&self, tree: &str, path: &[u8]) -> Result<Option<(u32, Oid)>> {
        let mut content = self.tree(tree)?;
        let mut parts = path.split(|b| *b == b'/').peekable();
        while let Some(part) = parts.next() {
            let found = items(&content, tree)?
                .into_iter()
                .find(|item| item.name == part)
                .map(|item| (item.mode, item.id, item.is_dir()));
            match found {
                Some((mode, id, _)) if parts.peek().is_none() => return Ok(Some((mode, id))),
                Some((_, id, true)) => content = self.object_of(id, ObjectType::Tree)?,
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// The contents of a file as stored.
    pub fn blob(&self, id: &str) -> Result<Vec<u8>> {
        let content = self.object_of(oid(id)?, ObjectType::Blob)?;
        Ok(Arc::unwrap_or_clone(content))
    }

    /// `mode` and object id of a path in a tree, if it is there.
    pub fn entry(&self, tree: &str, path: &str) -> Result<Option<(String, String)>> {
        let found = self.find(tree, &names::bytes(path.trim_end_matches('/')))?;
        Ok(found.map(|(bits, id)| (mode(bits), id.to_string())))
    }

    /// The names in a directory, given as a tree.
    pub fn names_in(&self, tree: &str) -> Result<Vec<String>> {
        let content = self.tree(tree)?;
        let items = items(&content, tree)?;
        Ok(items.iter().map(|item| names::shown(item.name)).collect())
    }

    /// Every file at or below a path in a tree, or in all of it, as mode, object id and path.
    pub fn files_under(&self, tree: &str, path: &str) -> Result<Vec<(String, String, String)>> {
        let path = names::bytes(path.trim_end_matches('/'));
        let mut all = Vec::new();
        if path.is_empty() {
            self.walk(&self.tree(tree)?, tree, b"", &mut all)?;
            return Ok(all);
        }
        match self.find(tree, &path)? {
            Some((bits, id)) if objects::is_dir(bits) => {
                let content = self.object_of(id, ObjectType::Tree)?;
                self.walk(&content, tree, &[&path, &b"/"[..]].concat(), &mut all)?;
            }
            Some((bits, id)) => all.push((mode(bits), id.to_string(), names::shown(&path))),
            None => {}
        }
        Ok(all)
    }

    fn walk(
        &self,
        content: &[u8],
        top: &str,
        prefix: &[u8],
        all: &mut Vec<(String, String, String)>,
    ) -> Result<()> {
        for item in items(content, top)? {
            let path = [prefix, item.name].concat();
            if item.is_dir() {
                let below = self.object_of(item.id, ObjectType::Tree)?;
                self.walk(&below, top, &[&path, &b"/"[..]].concat(), all)?;
            } else {
                all.push((mode(item.mode), item.id.to_string(), names::shown(&path)));
            }
        }
        Ok(())
    }

    /// The files that differ, each with git's letter for how: `A`, `M`, `D` or `T`.
    pub fn changes(&self, from: &str, to: &str) -> Result<Vec<(String, String)>> {
        let Some(differ) = self.differing(from, to)? else {
            return self.compare(from, to, &[], false, letters);
        };
        let letter = |change: &Change| match (change.old, change.new) {
            (None, _) => "A",
            (_, None) => "D",
            (Some((_, old)), Some((_, new))) if old & KIND != new & KIND => "T",
            _ => "M",
        };
        let row = |change: &Change| (letter(change).to_string(), names::shown(&change.path));
        Ok(differ.iter().map(row).collect())
    }

    /// The files that differ between two trees or commits, by path. `None` if only libgit2
    /// can tell.
    fn differing(&self, from: &str, to: &str) -> Result<Option<Arc<Vec<Change>>>> {
        let ends = (self.tree_id(from)?, self.tree_id(to)?);
        let last = || self.compared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((known, changes)) = &*last()
            && *known == ends
        {
            return Ok(Some(changes.clone()));
        }
        // After a `look` at edits, some directories are only in the memory of one repository, which
        // other threads do not have. They read what is on disk, and nothing else.
        let on_disk = self.objects.get().and_then(Option::as_ref).and_then(|all| {
            let read = |id| match all.read(id) {
                Ok((ObjectType::Tree, content)) => Ok(content),
                _ => Err(Error::new("git_failed", format!("{id} cannot be read"))),
            };
            differing_at_once(&read, ends.0, ends.1).ok()
        });
        let found = match on_disk {
            Some(found) => found.map(|(changes, _)| changes),
            None => {
                let read = |id| self.object_of(id, ObjectType::Tree);
                differing(&read, ends.0, ends.1)?
            }
        };
        let Some(changes) = found else {
            return Ok(None);
        };
        let changes = Arc::new(changes);
        *last() = Some((ends, changes.clone()));
        Ok(Some(changes))
    }

    /// The patch between two commits or trees that are stored, and the letters for its files.
    /// `None` if only libgit2 can make it.
    pub fn quick_patch(&self, from: &str, to: &str) -> Result<Option<(String, Letters)>> {
        let Some(changes) = self.differing(from, to)? else {
            return Ok(None);
        };
        let made = self.with(|repo| Ok(patches::of(repo, &changes)))?;
        Ok(made.map(|patch| {
            let edited = |change: &Change| ("M".to_string(), names::shown(&change.path));
            (shown_patch(&patch), changes.iter().map(edited).collect())
        }))
    }

    pub fn changed_files(&self, from: &str, to: &str) -> Result<Vec<String>> {
        let all = self.changes(from, to)?;
        Ok(all.into_iter().map(|(_, path)| path).collect())
    }

    /// Compare two trees or commits, looking only at `paths` unless there are none.
    pub fn compare<T>(
        &self,
        from: &str,
        to: &str,
        paths: &[String],
        renames: bool,
        read: impl FnOnce(&Diff) -> Result<T>,
    ) -> Result<T> {
        // libgit2 reads every directory of both trees, also those that are the same in both. So
        // give it only the files that differ.
        let differ = match paths.is_empty() {
            true => self.differing(from, to)?,
            false => None,
        };
        self.with(|r| {
            let mut options = DiffOptions::new();
            options.include_typechange(true).indent_heuristic(true);
            let sides = differ.as_ref().and_then(|differ| {
                let old = differ.iter().map(|change| (&change.path, change.old));
                let new = differ.iter().map(|change| (&change.path, change.new));
                Some((index_with(r, old)?, index_with(r, new)?))
            });
            let mut diff = if let Some((old, new)) = &sides {
                r.diff_index_to_index(old, new, Some(&mut options))?
            } else {
                let (from, to) = (tree_at(r, from)?, tree_at(r, to)?);
                let is_there = |path: &Path| [&from, &to].into_iter().any(|t| has(t, path));
                for path in pathspecs(paths, is_there) {
                    options.pathspec(path)?;
                }
                r.diff_tree_to_tree(Some(&from), Some(&to), Some(&mut options))?
            };
            if renames {
                diff.find_similar(Some(
                    DiffFindOptions::new().renames(true).rename_limit(1000),
                ))?;
            }
            read(&diff)
        })
    }

    pub fn empty_tree(&self) -> Result<String> {
        self.with(|r| Ok(r.treebuilder(None)?.write()?.to_string()))
    }

    /// The tree of the commit before this one, or an empty one for the very first.
    pub fn tree_before(&self, commit: &str) -> Result<String> {
        self.with(|r| {
            let found = r.find_commit(oid(commit)?)?;
            if found.parent_count() > 0 && let Ok(parent) = found.parent(0) {
                return Ok(parent.tree_id().to_string());
            }
            // In a shallow clone, a commit can only seem to be the first.
            let cut = std::fs::read_to_string(r.commondir().join("shallow")).unwrap_or_default();
            if found.parent_count() > 0 || cut.lines().any(|id| id == commit) {
                return Err(Error::new(
                    "shallow_clone",
                    format!(
                        "the commit before {commit} is not in this shallow clone; run: fit fetch --unshallow"
                    ),
                ));
            }
            Ok(r.treebuilder(None)?.write()?.to_string())
        })
    }

    // --- merging

    /// Three-way merge of two commits, without touching any working tree.
    pub fn merge(&self, ours: &str, theirs: &str) -> Result<Merge> {
        self.with(|r| {
            let (one, two) = (r.find_commit(oid(ours)?)?, r.find_commit(oid(theirs)?)?);
            Ok(simple(merge_commits(r, &one, &two)?))
        })
    }

    /// Every stored version of the files that conflict when merging, commits as in `merge`, or
    /// with a `base` as in `merge_trees`.
    pub fn conflict_stages(
        &self,
        base: Option<&str>,
        ours: &str,
        theirs: &str,
    ) -> Result<Vec<Stage>> {
        self.with(|r| {
            if let Some(base) = base {
                return Ok(merge_files(r, base, ours, theirs)?.stages);
            }
            let (one, two) = (r.find_commit(oid(ours)?)?, r.find_commit(oid(theirs)?)?);
            Ok(merge_commits(r, &one, &two)?.stages)
        })
    }

    /// Three-way merge of trees, or the trees of commits, whatever their history.
    pub fn merge_trees(&self, base: &str, ours: &str, theirs: &str) -> Result<Merge> {
        self.with(|r| Ok(simple(merge_files(r, base, ours, theirs)?)))
    }

    /// A copy of `tree` with changes, each a mode, an id and a path. A mode of `0` removes
    /// the file; later changes to a path win.
    pub fn edit_tree(&self, tree: &str, changes: &[u8]) -> Result<String> {
        let bad = || Error::new("git_failed", "a change to a tree is malformed");
        self.with(|r| {
            let mut index = Index::new_ext(r.object_format())?;
            index.read_tree(&tree_at(r, tree)?)?;
            for line in changes.split(|b| *b == 0).filter(|l| !l.is_empty()) {
                let tab = line.iter().position(|b| *b == b'\t').ok_or_else(bad)?;
                let info = lossy(&line[..tab]);
                let path = lossy(&line[tab + 1..]);
                let path = &*names::bytes(&path);
                let (mode, id) = info.split_once(' ').ok_or_else(bad)?;
                let mode = u32::from_str_radix(mode, 8).map_err(|_| bad())?;
                if mode == 0 {
                    let path = Path::new(OsStr::from_bytes(path));
                    if index.get_path(path, 0).is_some() {
                        index.remove(path, 0)?;
                    }
                } else {
                    index.add(&files::new_entry(path.to_vec(), oid(id)?, mode))?;
                }
            }
            Ok(index.write_tree_to(r)?.to_string())
        })
    }

    // --- files on disk

    /// Whether git leaves a path out. Not for what is tracked all the same.
    pub fn is_ignored(&self, path: &Path) -> Result<bool> {
        self.with(|r| {
            let index = r.index()?;
            let below = [crate::sys::git_path(path).as_slice(), b"/"].concat();
            Ok(index.get_path(path, 0).is_none()
                && index.find_prefix(below).is_err()
                && r.is_path_ignored(path)?)
        })
    }

    /// Tracked files whose contents differ from those in `commit`.
    pub fn edited(&self, commit: &str) -> Result<Vec<String>> {
        self.with(|r| {
            let mut options = DiffOptions::new();
            options.include_typechange(true);
            let tree = tree_at(r, commit)?;
            let index = files::index_of(r)?;
            let diff = r.diff_tree_to_workdir_with_index(Some(&tree), Some(&mut options))?;
            Ok(letters(&diff)?
                .into_iter()
                .filter(|(how, path)| how != "D" || !files::left_out(&index, &names::bytes(path)))
                .map(|(_, path)| path)
                .collect())
        })
    }

    /// Set the time of all files in the index, and note the new times there for those
    /// that did not change since. Some files may have the new time if this fails.
    pub fn renew_files(&self, now: SystemTime) -> Result<()> {
        let r = self.open()?;
        let mut index = r.index()?;
        let top = r
            .workdir()
            .ok_or_else(|| Error::new("no_working_tree", "no working tree"))?;
        // A file as new as the index may have changed right after we looked, without
        // getting another time. Such a file has to be read.
        let recent = files::doubtful(&r, &index)?;
        let entries: Vec<_> = index
            .iter()
            .filter(|e| matches!(e.mode, 0o100644 | 0o100755))
            .collect();
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let renewed = std::thread::scope(|scope| {
            let workers: Vec<_> = entries
                .chunks(entries.len().div_ceil(threads).max(1))
                .map(|part| scope.spawn(|| renew_entries(top, part, now)))
                .collect();
            workers
                .into_iter()
                .map(|w| w.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                .collect::<std::io::Result<Vec<_>>>()
        })?;
        for entry in renewed.iter().flatten() {
            if !recent.contains(&entry.path) {
                index.add(entry)?;
            }
        }
        Ok(index.write()?)
    }

    // --- remotes

    pub fn remotes(&self) -> Result<Vec<String>> {
        self.with(|r| {
            let names = r.remotes()?;
            Ok(names.iter_bytes().map(lossy).collect())
        })
    }

    /// Where a remote is, for fetching or for pushing. `None` if there is no such remote.
    pub fn remote_url(&self, name: &str, push: bool) -> Result<Option<String>> {
        self.with(|r| match r.find_remote(name) {
            Err(e) if e.code() == store::ErrorCode::NotFound => Ok(None),
            Err(e) => Err(e.into()),
            Ok(remote) => {
                let other = remote.pushurl_bytes().filter(|_| push);
                Ok(Some(lossy(other.unwrap_or(remote.url_bytes()))))
            }
        })
    }

    /// Change a setting of this repository. Without a value, remove it.
    pub fn set_config(&self, key: &str, value: Option<&str>) -> Result<()> {
        self.with(|r| {
            let mut config = r.config()?.open_level(store::ConfigLevel::Local)?;
            set_config(&mut config, key, value)
        })
    }

    // --- where lines come from

    /// Which commit last changed a line, following only first parents. Without `rev`,
    /// start from the file on disk; its commit is all zeros if it is not in one yet.
    ///
    /// Only one line is wanted, so there is no need to blame the whole file: most
    /// commits leave the file alone, which its id tells without reading it.
    pub fn blame(&self, rev: Option<&str>, path: &str, line: usize) -> Result<Blame> {
        let mut found = self.blame_all(rev, path, line..=line)?;
        found
            .pop()
            .ok_or_else(|| Error::new("git_failed", "no line was asked for"))
    }

    /// `blame` for several lines, in their order. It goes back only once for all of them.
    pub fn blame_all(
        &self,
        rev: Option<&str>,
        path: &str,
        lines: std::ops::RangeInclusive<usize>,
    ) -> Result<Vec<Blame>> {
        let read = |id| self.object_of(id, ObjectType::Blob);
        self.with(|r| {
            let (mut commit, mut blob) = match rev {
                Some(rev) => {
                    let commit = oid(rev)?;
                    (Some(commit), self.file_in(commit, path)?)
                }
                None => {
                    files::spare_index(r)?;
                    let top = r
                        .workdir()
                        .ok_or_else(|| Error::new("git_failed", "bare"))?;
                    (None, Some(r.blob_path(&top.join(names::path(path)))?))
                }
            };
            let id = blob.ok_or_else(|| Error::new("git_failed", format!("no file {path}")))?;
            let content = read(id)?;
            let mut found: Vec<Blame> = content
                .split_inclusive(|b| *b == b'\n')
                .zip(1..)
                .filter(|(_, line)| lines.contains(line))
                .map(|(text_of, line)| Blame {
                    commit: String::new(),
                    path: String::new(),
                    line,
                    text: text(text_of),
                })
                .collect();
            if found.len() < lines.clone().count() {
                let has = content.split_inclusive(|b| *b == b'\n').count();
                return Err(Error::new(
                    "git_failed",
                    format!("the file has only {has} lines"),
                ));
            }
            let mut path = path.to_string();
            // Those whose commit is not known yet, by their place in `found`.
            let mut open: Vec<usize> = (0..found.len()).collect();
            loop {
                let before = match commit {
                    // At the end of a shallow clone, the parent is not there.
                    Some(id) => {
                        let content = self.object_of(id, ObjectType::Commit)?;
                        let parent = objects::ids(&content, "parent").next();
                        parent.filter(|id| self.object_of(*id, ObjectType::Commit).is_ok())
                    }
                    // Without any commit yet, there is nothing before the file.
                    None => r
                        .head()
                        .ok()
                        .map(|head| head.peel_to_commit())
                        .transpose()?
                        .map(|head| head.id()),
                };
                let here = commit.map_or("0".repeat(40), |id| id.to_string());
                let path_here = path.clone();
                let ended = |found: &mut Blame| {
                    found.commit.clone_from(&here);
                    found.path.clone_from(&path_here);
                };
                let Some(before) = before else {
                    open.iter().for_each(|i| ended(&mut found[*i]));
                    return Ok(found);
                };
                let mut old = self.file_in(before, &path)?;
                if old.is_none()
                    && let Some(id) = commit
                    && let Some(name) =
                        old_name(r, &r.find_commit(before)?, &r.find_commit(id)?, &path)?
                {
                    old = self.file_in(before, &name)?;
                    path = name;
                }
                match (old, blob) {
                    (Some(old), Some(new)) if old == new => {}
                    (Some(old), Some(new)) => {
                        let hunks = hunks(&read(old)?, &read(new)?)?;
                        open.retain(|i| match line_before(&hunks, found[*i].line) {
                            Some(line) => {
                                found[*i].line = line;
                                true
                            }
                            None => {
                                ended(&mut found[*i]);
                                false
                            }
                        });
                    }
                    _ => open.drain(..).for_each(|i| ended(&mut found[i])),
                }
                if open.is_empty() {
                    return Ok(found);
                }
                blob = old;
                commit = Some(before);
            }
        })
    }
}

/// One version of a file: its id and mode.
pub type Version = Option<(Oid, u32)>;

/// A file that is not the same in two trees.
pub struct Change {
    pub path: Vec<u8>,
    pub old: Version,
    pub new: Version,
}

/// The part of a mode that says whether it is a file, a link or something else.
const KIND: u32 = 0o170000;

/// The files that are not the same in two trees, by path. Directories that are the same in both
/// are not read. `read` gives the content of a tree. `None` if a tree has modes that old tools
/// wrote, which libgit2 knows how to take.
///
/// Only files are named: libgit2 loses some of what is in a directory that is named, where
/// a file has had the same name and others sort between them, such as `a-b`.
pub fn differing(
    read: &impl Fn(Oid) -> Result<Arc<Vec<u8>>>,
    from: Oid,
    to: Oid,
) -> Result<Option<Vec<Change>>> {
    let all_of = |dirs: &[Pair]| dirs.iter().map(|dir| differ_in(read, dir)).collect();
    Ok(differing_by(all_of, from, to)?.map(|(changes, _)| changes))
}

/// `differing`, with several threads if that is worth it. Also lists the directories that are not
/// the same, as they are in `to`. Those that are not there have no id.
pub fn differing_at_once(
    read: &(impl Fn(Oid) -> Result<Arc<Vec<u8>>> + Sync),
    from: Oid,
    to: Oid,
) -> Result<Option<(Vec<Change>, Dirs)>> {
    /// Reading fewer directories takes less than to start a thread.
    const SEVERAL: usize = 8;
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let one = |dirs: &[Pair]| -> Result<Vec<Option<Found>>> {
        dirs.iter().map(|dir| differ_in(read, dir)).collect()
    };
    let all_of = |dirs: &[Pair]| {
        if dirs.len() < SEVERAL || threads == 1 {
            return one(dirs);
        }
        let mut parts = dirs.chunks(dirs.len().div_ceil(threads));
        let first = parts.next().unwrap_or_default();
        std::thread::scope(|scope| {
            let others: Vec<_> = parts.map(|part| scope.spawn(move || one(part))).collect();
            let mut all = one(first);
            for other in others {
                let found = other
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                if let Ok(all) = &mut all {
                    all.extend(found?);
                }
            }
            all
        })
    };
    differing_by(all_of, from, to)
}

/// Directories by path, with their ids.
pub type Dirs = Vec<(Vec<u8>, Option<Oid>)>;

/// A directory that is not the same in two trees: what comes before the names in it, and its ids.
type Pair = (Vec<u8>, Option<Oid>, Option<Oid>);

/// The files that differ in one directory, and the directories.
type Found = (Vec<Change>, Vec<Pair>);

fn differing_by(
    all_of: impl Fn(&[Pair]) -> Result<Vec<Option<Found>>>,
    from: Oid,
    to: Oid,
) -> Result<Option<(Vec<Change>, Dirs)>> {
    let (mut all, mut dirs) = (Vec::new(), Dirs::new());
    let mut next = vec![(Vec::new(), Some(from), Some(to))];
    next.retain(|_| from != to);
    while !next.is_empty() {
        let found = all_of(&next)?;
        let here = next.iter();
        dirs.extend(here.map(|(at, _, to)| (at.strip_suffix(b"/").unwrap_or(at).to_vec(), *to)));
        next = Vec::new();
        for found in found {
            let Some((changes, below)) = found else {
                return Ok(None);
            };
            all.extend(changes);
            next.extend(below);
        }
    }
    all.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Some((all, dirs)))
}

/// What differs in one directory. `None` if it has modes that only libgit2 knows how to take.
fn differ_in(
    read: &impl Fn(Oid) -> Result<Arc<Vec<u8>>>,
    (at, from, to): &Pair,
) -> Result<Option<Found>> {
    const DIR: u32 = 0o040000;
    let content = |id: Option<Oid>| id.map_or(Ok(Arc::default()), read);
    let (old, new) = (content(*from)?, content(*to)?);
    let width = to.or(*from).map_or(0, |id| id.as_bytes().len());
    let items = |tree| {
        objects::items(tree, width).map_err(|_| Error::new("git_failed", "a directory is damaged"))
    };
    let (old, new) = (items(&old)?, items(&new)?);
    let usual = |item: &Item| matches!(item.mode, DIR | 0o100644 | 0o100755 | 0o120000 | 0o160000);
    if !old.iter().chain(&new).all(usual) {
        return Ok(None);
    }
    // Most often both have the same names, so that none has to be looked up.
    let same = old.iter().zip(&new).take_while(|(a, b)| a.name == b.name);
    let same = same.count();
    let mut before: HashMap<&[u8], &Item> =
        old[same..].iter().map(|item| (item.name, item)).collect();
    let mut pairs: Vec<(Option<&Item>, Option<&Item>)> = old[..same]
        .iter()
        .zip(&new)
        .filter(|(a, b)| (a.id, a.mode) != (b.id, b.mode))
        .map(|(a, b)| (Some(a), Some(b)))
        .collect();
    let rest = new[same..].iter();
    pairs.extend(rest.map(|item| (before.remove(item.name), Some(item))));
    pairs.extend(before.into_values().map(|item| (Some(item), None)));
    let (mut changes, mut below) = (Vec::new(), Vec::new());
    for (was, is) in pairs {
        let version = |item: Option<&Item>| item.map(|item| (item.id, item.mode));
        let (old, new) = (version(was), version(is));
        let Some(name) = was.or(is).map(|item| item.name).filter(|_| old != new) else {
            continue;
        };
        let path = [at, name].concat();
        let file = |version: Version| version.filter(|(_, mode)| *mode != DIR);
        let dir = |version: Version| version.filter(|(_, mode)| *mode == DIR).map(|(id, _)| id);
        if dir(old).or(dir(new)).is_some() {
            below.push(([&path[..], b"/"].concat(), dir(old), dir(new)));
        }
        if file(old).or(file(new)).is_some() {
            let (old, new) = (file(old), file(new));
            changes.push(Change { path, old, new });
        }
    }
    Ok(Some((changes, below)))
}

/// An index in memory with nothing but these files. `None` if it cannot have one of them, such as
/// a name that git would not check out.
fn index_with<'a>(
    r: &Repository,
    files: impl Iterator<Item = (&'a Vec<u8>, Version)>,
) -> Option<Index> {
    let mut index = Index::new_ext(r.object_format()).ok()?;
    for (path, version) in files {
        if let Some((id, mode)) = version {
            index.add(&files::new_entry(path.clone(), id, mode)).ok()?;
        }
    }
    Some(index)
}

/// Whether a tree has a file or directory of exactly this name.
pub fn has(tree: &Tree, path: &Path) -> bool {
    tree.get_path(path).is_ok()
}

/// Paths the way libgit2 wants them. None at all means everything, as `.` does.
///
/// A path can be a pattern such as `*.rs`, but not if `is_there` knows something of exactly
/// that name: `app/[id]/page.tsx` must not mean `app/i/page.tsx` too.
pub fn pathspecs(paths: &[String], is_there: impl Fn(&Path) -> bool) -> Vec<Vec<u8>> {
    if paths.iter().any(|p| matches!(&**p, "." | "./" | "")) {
        return Vec::new();
    }
    let mut all = Vec::new();
    for given in paths {
        let given = given.trim_start_matches("./").trim_end_matches('/');
        let path = names::bytes(given);
        let is_pattern = path.iter().any(|b| b"*?[".contains(b)) && !is_there(&names::path(given));
        all.push(escaped(&path, is_pattern));
        // libgit2 does not find what is in a directory if its name had to be escaped.
        let mut below = escaped(&path, false);
        if below != *path {
            below.extend(b"/*");
            all.push(below);
        }
    }
    all
}

/// libgit2 reads these like the lines of a `.gitignore`, where spaces at the ends mean
/// nothing, and some other characters something else.
fn escaped(path: &[u8], is_pattern: bool) -> Vec<u8> {
    let start = path.len() - path.trim_ascii_start().len();
    let end = path.trim_ascii_end().len();
    let mut out = Vec::with_capacity(path.len());
    for (i, byte) in path.iter().enumerate() {
        // As a set of one, because git2 makes a slash of each backslash on Windows.
        if b"*?[".contains(byte) && !is_pattern {
            out.extend([b'[', *byte, b']']);
            continue;
        }
        let special = match byte {
            b'!' | b'#' => i == 0,
            b'\\' => !is_pattern,
            b'\n' | b'\x0b' | b'\x0c' => true,
            _ => i < start || i >= end,
        };
        if special {
            out.push(b'\\');
        }
        out.push(*byte);
    }
    out
}

/// How the message of every checkpoint begins.
pub const CHECKPOINT_PREFIX: &str = "fit: ";

/// The patch of a comparison as git prints it.
pub fn patch(diff: &Diff) -> Result<String> {
    let mut out = Vec::new();
    diff.print(DiffFormat::Patch, |_, _, line| {
        add_line(&mut out, &line);
        true
    })?;
    Ok(shown_patch(&out))
}

/// Add a line of a patch as git prints it.
pub fn add_line(out: &mut Vec<u8>, line: &DiffLine) {
    if matches!(line.origin(), '+' | '-' | ' ') {
        out.push(line.origin() as u8);
    }
    out.extend(line.content());
}

fn shown_patch(out: &[u8]) -> String {
    if std::str::from_utf8(out).is_err() {
        eprintln!(
            "warning: not all of this patch is UTF-8; what is not shows as \u{fffd}, so the patch \
             cannot be applied"
        );
    }
    text(out)
}

/// How many lines changed in each file, as a text.
pub fn stat(diff: &Diff) -> Result<String> {
    Ok(text(&diff.stats()?.to_buf(DiffStatsFormat::FULL, 80)?))
}

/// Git's letter for how each file changed, and its new name.
pub fn letters(diff: &Diff) -> Result<Vec<(String, String)>> {
    Ok(diff
        .deltas()
        .filter_map(|d| {
            let letter = match d.status() {
                store::Delta::Added => "A",
                store::Delta::Deleted => "D",
                store::Delta::Typechange => "T",
                store::Delta::Renamed => "R",
                _ => "M",
            };
            let path = d.new_file().path_bytes().or(d.old_file().path_bytes())?;
            Some((letter.to_string(), names::shown(path)))
        })
        .collect())
}

/// Who git would say plays a role, from the environment and the settings.
fn person(r: &Repository, role: &str) -> Result<Signature<'static>> {
    let found = match role {
        "AUTHOR" => r.author_from_env(),
        _ => r.committer_from_env(),
    };
    found.map_err(|e| {
        Error::new(
            "unknown_identity",
            format!(
                "nobody knows who is committing ({}); say so with: fit config --global user.name \
                 <name>, and the same for user.email",
                e.message()
            ),
        )
    })
}

fn named(person: &str) -> Result<Signature<'static>> {
    let (name, email) = person
        .trim_end_matches('>')
        .rsplit_once(" <")
        .unwrap_or((person, ""));
    Ok(Signature::now(name, email)?)
}

pub fn shown(who: &Signature) -> String {
    format!("{} <{}>", lossy(who.name_bytes()), lossy(who.email_bytes()))
}

/// What a file that is new in `after` was called in `before`, if it was renamed.
fn old_name(r: &Repository, before: &Commit, after: &Commit, path: &str) -> Result<Option<String>> {
    let mut diff = r.diff_tree_to_tree(Some(&before.tree()?), Some(&after.tree()?), None)?;
    diff.find_similar(Some(
        DiffFindOptions::new().renames(true).rename_limit(1000),
    ))?;
    Ok(diff
        .deltas()
        .filter(|d| d.status() == store::Delta::Renamed)
        .find(|d| d.new_file().path_bytes() == Some(&*names::bytes(path)))
        .and_then(|d| Some(names::shown(d.old_file().path_bytes()?))))
}

/// A part of a file that changed.
struct Hunk {
    /// The first line that is new, or the one after those that went away.
    first: usize,
    old_lines: usize,
    new_lines: usize,
}

/// Where a line was before these changes, or `None` if it was not there.
fn line_before(hunks: &[Hunk], line: usize) -> Option<usize> {
    let mut at = line;
    for hunk in hunks.iter().take_while(|hunk| line >= hunk.first) {
        if line < hunk.first + hunk.new_lines {
            return None;
        }
        at = at + hunk.old_lines - hunk.new_lines;
    }
    Some(at)
}

/// What changed between two versions of a file, in the order of its lines.
fn hunks(old: &[u8], new: &[u8]) -> Result<Vec<Hunk>> {
    let mut options = DiffOptions::new();
    options
        .context_lines(0)
        .indent_heuristic(true)
        .force_text(true);
    // Without a repository, libgit2 does not look for the attributes of a file, which change
    // nothing here.
    let patch = Patch::from_buffers(old, None, new, None, Some(&mut options))?;
    let one = |i| {
        let (hunk, _) = patch.hunk(i)?;
        let (start, lines) = (hunk.new_start() as usize, hunk.new_lines() as usize);
        Ok(Hunk {
            // Where only lines went away, the hunk starts at the line before.
            first: if lines == 0 { start + 1 } else { start },
            old_lines: hunk.old_lines() as usize,
            new_lines: lines,
        })
    };
    (0..patch.num_hunks()).map(one).collect()
}

fn merge_options() -> MergeOptions {
    let mut options = MergeOptions::new();
    options.find_renames(true).target_limit(1000);
    options
}

fn simple(merged: Merged) -> Merge {
    let paths: BTreeSet<String> = merged.stages.into_iter().map(|s| s.path).collect();
    Merge {
        tree: merged.tree.to_string(),
        conflicts: paths.into_iter().collect(),
    }
}

fn merge_files(r: &Repository, base: &str, ours: &str, theirs: &str) -> Result<Merged> {
    let (b, o, t) = (tree_at(r, base)?, tree_at(r, ours)?, tree_at(r, theirs)?);
    let index = r.merge_trees(&b, &o, &t, Some(&merge_options()))?;
    settle_index(r, index, ours, theirs)
}

fn merge_commits(r: &Repository, ours: &Commit, theirs: &Commit) -> Result<Merged> {
    if r.merge_base(ours.id(), theirs.id()).is_err() {
        return Err(Error::new(
            "unrelated_histories",
            "these commits have no common history, so there is no way to merge them",
        ));
    }
    let index = r.merge_commits(ours, theirs, Some(&merge_options()))?;
    settle_index(r, index, &ours.id().to_string(), &theirs.id().to_string())
}

#[repr(C)]
struct NameEntry {
    ancestor: *const c_char,
    ours: *const c_char,
    theirs: *const c_char,
}

unsafe extern "C" {
    fn git_index_name_entrycount(index: *mut store::raw::git_index) -> usize;
    fn git_index_name_get_byindex(index: *mut store::raw::git_index, n: usize) -> *const NameEntry;
}

/// The names of files that conflict and were renamed: in the base, ours and theirs.
fn renamed(index: &Index) -> Vec<[Option<Vec<u8>>; 3]> {
    // SAFETY: the index outlives the calls, and the names are copied right away.
    unsafe {
        let raw = index.raw();
        let read = |name: *const c_char| {
            (!name.is_null()).then(|| CStr::from_ptr(name).to_bytes().to_vec())
        };
        (0..git_index_name_entrycount(raw))
            .filter_map(|i| git_index_name_get_byindex(raw, i).as_ref())
            .map(|e| [read(e.ancestor), read(e.ours), read(e.theirs)])
            .collect()
    }
}

/// Turn a merged index into a tree. Like git, put a file with both sides marked where
/// both changed the same lines, and the version that is left where one side deleted it.
fn settle_index(r: &Repository, mut index: Index, ours: &str, theirs: &str) -> Result<Merged> {
    note("merge");
    if !index.has_conflicts() {
        return Ok(Merged {
            tree: index.write_tree_to(r)?,
            stages: Vec::new(),
        });
    }
    let mut open: BTreeMap<Vec<u8>, [Option<IndexEntry>; 3]> = BTreeMap::new();
    let stage = |e: &IndexEntry| usize::from((e.flags >> 12) & 3);
    for entry in index.iter().filter(|e| stage(e) > 0) {
        let (slot, path) = (stage(&entry) - 1, entry.path.clone());
        open.entry(path).or_default()[slot] = Some(entry);
    }
    let mut groups = Vec::new();
    for names in renamed(&index) {
        let mut take = |i: usize| -> Option<IndexEntry> {
            open.get_mut(names[i].as_ref()?)
                .and_then(|versions| versions[i].take())
        };
        groups.push([take(0), take(1), take(2)]);
    }
    groups.extend(open.into_values());
    groups.retain(|g| g.iter().any(Option::is_some));
    for path in index
        .iter()
        .filter(|e| stage(e) > 0)
        .map(|e| e.path)
        .collect::<BTreeSet<_>>()
    {
        index.conflict_remove(Path::new(OsStr::from_bytes(&path)))?;
    }

    let mut stages = Vec::new();
    for versions in groups {
        if let Some(entry) = settled(r, &versions, ours, theirs)? {
            // Nor can it be a file where the other side has a directory.
            let below = [entry.path.as_slice(), b"/"].concat();
            if index.find_prefix(below).is_err() {
                index.add(&entry)?;
                continue;
            }
        }
        let path = |i: usize| versions[i].as_ref().map(|e| e.path.clone());
        let (base, our, their) = (path(0), path(1), path(2));
        // If one side renamed the file, all of it is about the new name.
        let same = match (&base, &our, &their) {
            (Some(b), Some(o), Some(t)) if o != t && b != o && b != t => None,
            (Some(b), Some(o), Some(t)) => Some(if o == b { t } else { o }.clone()),
            (_, Some(p), _) | (_, _, Some(p)) | (Some(p), _, _) => Some(p.clone()),
            _ => None,
        };
        for (i, version) in versions.iter().enumerate() {
            if let Some(e) = version {
                stages.push(Stage {
                    stage: i as u8 + 1,
                    mode: mode(e.mode),
                    blob: e.id.to_string(),
                    path: names::shown(same.as_ref().unwrap_or(&e.path)),
                });
            }
        }
        let [base, our, their] = &versions;
        let result = match (our, their) {
            (Some(o), Some(t)) => Some(merge_contents(r, base.as_ref(), o, t, ours, theirs)?.0),
            (Some(e), None) | (None, Some(e)) => Some((e.id, e.mode)),
            (None, None) => None,
        };
        let Some((id, mode)) = result else { continue };
        let places = match same {
            Some(path) => vec![path],
            None => [our, their]
                .into_iter()
                .flatten()
                .map(|e| e.path.clone())
                .collect(),
        };
        for path in places {
            // A file and a directory cannot have the same name: keep the directory.
            let below = [path.as_slice(), b"/"].concat();
            if index.find_prefix(below).is_err() {
                index.add(&files::new_entry(path, id, mode))?;
            }
        }
    }
    Ok(Merged {
        tree: index.write_tree_to(r)?,
        stages,
    })
}

/// What becomes of a file that libgit2 takes for a conflict and git does not: if one side changed
/// a binary file and the other whether it can be run, or if both moved it to the same place.
fn settled(
    r: &Repository,
    versions: &[Option<IndexEntry>; 3],
    ours: &str,
    theirs: &str,
) -> Result<Option<IndexEntry>> {
    let [Some(base), Some(our), Some(their)] = versions else {
        return Ok(None);
    };
    let all = [base, our, their];
    if all.iter().any(|e| e.mode & 0o170000 != 0o100000) || our.path != their.path {
        return Ok(None);
    }
    // There are only two modes, so sides that both changed it agree.
    let mode = if our.mode == base.mode {
        their.mode
    } else {
        our.mode
    };
    let id = if our.id == base.id || our.id == their.id {
        their.id
    } else if their.id == base.id {
        our.id
    } else {
        match merge_contents(r, Some(base), our, their, ours, theirs)? {
            ((id, _), true) => id,
            _ => return Ok(None),
        }
    };
    Ok(Some(files::new_entry(our.path.clone(), id, mode)))
}

/// The contents and the mode of a file that both sides have, and whether nothing in it conflicts.
fn merge_contents(
    r: &Repository,
    base: Option<&IndexEntry>,
    our: &IndexEntry,
    their: &IndexEntry,
    ours: &str,
    theirs: &str,
) -> Result<((Oid, u32), bool)> {
    let regular = |e: &IndexEntry| e.mode & 0o170000 == 0o100000;
    if !regular(our) || !regular(their) {
        return Ok(((our.id, our.mode), false));
    }
    let base = base.filter(|b| regular(b));
    let mode = if base.is_some_and(|b| b.mode == our.mode) {
        their.mode
    } else {
        our.mode
    };
    let read = |id: Oid| -> Result<Vec<u8>> { Ok(r.find_blob(id)?.content().to_vec()) };
    let old = base.map_or(Ok(Vec::new()), |b| read(b.id))?;
    let (one, two) = (read(our.id)?, read(their.id)?);
    if [&old, &one, &two].iter().any(|c| is_binary(c)) {
        return Ok(((our.id, mode), false));
    }
    let mut options = MergeFileOptions::new();
    options
        .our_label(ours)?
        .their_label(theirs)?
        .accept_conflicts(false);
    match r.config()?.get_string("merge.conflictstyle").as_deref() {
        Ok("diff3") => drop(options.style_diff3(true)),
        Ok("zdiff3") => drop(options.style_zdiff3(true)),
        _ => {}
    }
    let input = |content| {
        let mut input = MergeFileInput::new();
        input.content(content);
        input
    };
    let (old, one, two) = (input(&old), input(&one), input(&two));
    let merged = store::merge_file(&old, &one, &two, Some(&mut options))?;
    let id = r.blob(merged.content())?;
    Ok(((id, mode), merged.is_automergeable()))
}

/// Git's own test for it.
pub fn is_binary(content: &[u8]) -> bool {
    // `contains` looks at many bytes at once.
    content[..content.len().min(8000)].contains(&0)
}

pub fn renew_file(path: &Path, now: SystemTime) -> std::io::Result<Metadata> {
    let file = File::open(path)?;
    file.set_modified(now)?;
    file.metadata()
}

/// An index entry with the size and times of a file, as git would write it.
pub fn index_entry(entry: &IndexEntry, found: &Metadata) -> IndexEntry {
    // Git, too, keeps only the lower 32 bits of all of these.
    let time = |secs: i64, nanos: i64| IndexTime::new(secs as i32, nanos as u32);
    IndexEntry {
        ctime: time(found.ctime(), found.ctime_nsec()),
        mtime: time(found.mtime(), found.mtime_nsec()),
        dev: found.dev() as u32,
        ino: found.ino() as u32,
        mode: entry.mode,
        uid: found.uid(),
        gid: found.gid(),
        file_size: found.len() as u32,
        id: entry.id,
        flags: entry.flags,
        flags_extended: entry.flags_extended,
        path: entry.path.clone(),
    }
}

/// Give files a new time. Returns the index entries, as git would write them, of
/// those that were as the index says. Git has to read the others, which something
/// else changed, such as a hook.
pub fn renew_entries(
    top: &Path,
    entries: &[IndexEntry],
    now: SystemTime,
) -> std::io::Result<Vec<IndexEntry>> {
    entries
        .iter()
        .map(|e| {
            let path = top.join(OsStr::from_bytes(&e.path));
            let before = match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() => meta,
                _ => return Ok(None), // deleted or replaced: git will see that
            };
            let found = renew_file(&path, now)?;
            let known = index_entry(e, &before);
            let same = known.mtime == e.mtime
                && known.ctime == e.ctime
                && known.ino == e.ino
                && known.file_size == e.file_size
                && crate::sys::runs_as(e.mode == 0o100755, &before);
            Ok(same.then(|| index_entry(e, &found)))
        })
        .filter_map(std::io::Result::transpose)
        .collect()
}

/// Try again while another program has the lock on a ref or on the settings. Nothing was changed
/// then. `fit gc` and `git pack-refs` take that of each ref for a moment.
pub fn when_free<T>(
    mut change: impl FnMut() -> std::result::Result<T, store::Error>,
) -> std::result::Result<T, store::Error> {
    let start = Instant::now();
    loop {
        match change() {
            Err(e) if start.elapsed() < PATIENCE && lost_directory(&e) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) if start.elapsed() < PATIENCE && e.code() == store::ErrorCode::Locked => {
                std::thread::sleep(Duration::from_millis(5));
            }
            done => return done,
        }
    }
}

/// Whether the directory for a ref or its log was gone again before there was a file in it, as
/// whoever deletes or packs refs removes those that are empty. macOS can call that an invalid
/// argument. Windows also refuses to look at a directory that is about to go, for several reasons
/// and in the language of the user, so there it is whatever the system says about such a path.
fn lost_directory(e: &store::Error) -> bool {
    let what = e.message();
    // Not the settings: their directory does not come and go.
    if !what.contains("/refs/") && !what.contains("/logs/") {
        return false;
    }
    if cfg!(windows) && e.class() == store::ErrorClass::Os {
        return true;
    }
    let place = [
        "failed to create locked file",
        "cannot access component in path",
        "could not open",
    ];
    place.iter().any(|start| what.starts_with(start))
        && (e.code() == store::ErrorCode::NotFound
            || what.contains("No such file or directory")
            || (cfg!(target_os = "macos") && what.contains("Invalid argument")))
}

/// Whether the directory of a ref was gone when it was to be flushed to disk. The ref was written
/// by then, and if it still has that value, someone packed it at once and removed the directory,
/// which was empty then.
fn was_packed(e: &store::Error) -> bool {
    let what = e.message();
    what.starts_with("failed to open directory")
        && what.contains("/refs/")
        && what.contains("No such file or directory")
}

/// Flush refs to disk before they take effect, so that a power cut cannot leave
/// a workspace pointing at nothing. libgit2 does not do this by default.
pub fn with_fsync<T>(f: impl FnOnce() -> T) -> T {
    // The setting is global, so only one thread at a time may rely on it.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let set = |on: std::ffi::c_int| {
        // SAFETY: the option takes one int. libgit2 is initialised, because a
        // repository is open, and the lock above keeps other threads out.
        unsafe {
            store::raw::git_libgit2_opts(
                store::raw::GIT_OPT_ENABLE_FSYNC_GITDIR as std::ffi::c_int,
                on,
            )
        };
    };
    set(1);
    let result = f();
    set(0);
    result
}

/// Replace all values of a setting, or remove it.
pub fn set_config(config: &mut store::Config, key: &str, value: Option<&str>) -> Result<()> {
    match when_free(|| config.remove_multivar(key, ".*")) {
        Err(e) if e.code() == store::ErrorCode::NotFound => {}
        other => other?,
    }
    if let Some(value) = value {
        when_free(|| config.set_str(key, value))?;
    }
    Ok(())
}

/// The settings for all repositories, from the files where git looks for them. libgit2
/// only heeds the variables that name other files when it opens a repository.
pub fn settings_for_all() -> Result<store::Config> {
    use crate::store::{Config, ConfigLevel};
    let var = |name| std::env::var_os(name).map(PathBuf::from);
    let no_system = std::env::var("GIT_CONFIG_NOSYSTEM")
        .is_ok_and(|v| !matches!(v.to_lowercase().as_str(), "" | "0" | "false" | "no" | "off"));
    let system = if no_system {
        None
    } else {
        var("GIT_CONFIG_SYSTEM").or_else(|| Config::find_system().ok())
    };
    // One file takes the place of both usual ones.
    let (xdg, global) = match var("GIT_CONFIG_GLOBAL") {
        Some(file) => (None, Some(file)),
        None => (Config::find_xdg().ok(), Config::find_global().ok()),
    };
    let mut config = Config::new()?;
    for (file, level) in [
        (system, ConfigLevel::System),
        (xdg, ConfigLevel::XDG),
        (global, ConfigLevel::Global),
    ] {
        if let Some(file) = file.filter(|file| file.exists()) {
            config.add_file(&file, level, false)?;
        }
    }
    Ok(config)
}

/// Settings given in the environment, as `GIT_CONFIG_COUNT` announces them.
fn config_from_env() -> Vec<(String, String)> {
    let var = |name: String| std::env::var(name).ok();
    let count = var("GIT_CONFIG_COUNT".into()).and_then(|n| n.parse().ok());
    (0..count.unwrap_or(0usize))
        .map_while(|i| {
            let key = var(format!("GIT_CONFIG_KEY_{i}"))?;
            Some((config_key(&key), var(format!("GIT_CONFIG_VALUE_{i}"))?))
        })
        .collect()
}

/// How git lists a setting: only the part between the first and the last dot,
/// such as a branch name, keeps its case.
fn config_key(key: &str) -> String {
    match (key.find('.'), key.rfind('.')) {
        (Some(first), Some(last)) => format!(
            "{}{}{}",
            key[..first].to_lowercase(),
            &key[first..last],
            key[last..].to_lowercase()
        ),
        _ => key.to_lowercase(),
    }
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tree made from `seed`, with names that sort close to each other, so that files
    /// and directories of one name meet.
    fn some_tree(git: &Git, empty: &str, blobs: &[Oid], mut seed: u64) -> String {
        let mut next = move |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 33) % n) as usize
        };
        let names = ["a", "a-b", "a.txt", "a0", "b", "B"];
        let modes = ["100644", "100644", "100755", "120000", "160000"];
        let mut changes = Vec::new();
        for _ in 0..next(14) {
            let path: Vec<&str> = (0..=next(3)).map(|_| names[next(6)]).collect();
            let (mode, blob) = (modes[next(5)], blobs[next(3)]);
            changes.extend(format!("{mode} {blob}\t{}\0", path.join("/")).bytes());
        }
        git.edit_tree(empty, &changes).unwrap()
    }

    #[test]
    fn leaving_out_what_is_the_same_changes_no_comparison() {
        let dir = tempfile::tempdir().unwrap();
        Repository::init(dir.path()).unwrap();
        let git = Git::at(dir.path());
        let (empty, blobs) = git
            .with(|r| {
                let blobs = [
                    r.blob(b"1\n2\n3\n")?,
                    r.blob(b"1\n2\n4\n")?,
                    r.blob(b"x\n")?,
                ];
                Ok((r.treebuilder(None)?.write()?.to_string(), blobs))
            })
            .unwrap();
        // Naming the top makes `compare` look at everything.
        let all = [".".to_string()];
        let show = |diff: &Diff| Ok((letters(diff)?, patch(diff)?, stat(diff)?));
        for seed in 0..400 {
            // As on a system whose file names have no case, where `b` and `B` are one.
            if seed == 200 {
                git.set_config("core.ignorecase", Some("true")).unwrap();
            }
            let one = some_tree(&git, &empty, &blobs, seed);
            // Mostly the same as the first, with a few things changed.
            let other = some_tree(&git, &one, &blobs, seed + 1000);
            for (from, to) in [(&one, &other), (&other, &one), (&one, &one)] {
                for renames in [false, true] {
                    let found = git.compare(from, to, &[], renames, show).unwrap();
                    let expected = git.compare(from, to, &all, renames, show).unwrap();
                    assert_eq!(found, expected, "seed {seed}, renames {renames}");
                    if !renames {
                        assert_eq!(git.changes(from, to).unwrap(), expected.0, "seed {seed}");
                    }
                }
            }
        }
    }

    /// `fit status` looks up a commit or two, for which our reader of objects is not worth opening.
    #[test]
    fn a_short_lookup_leaves_the_packs_alone() {
        let dir = tempfile::tempdir().unwrap();
        let r = Repository::init(dir.path()).unwrap();
        let tree = r.treebuilder(None).unwrap().write().unwrap();
        let tree = r.find_tree(tree).unwrap();
        let who = Signature::now("t", "t@t").unwrap();
        let mut ids: Vec<Oid> = Vec::new();
        for _ in 0..4 {
            let before = ids.last().map(|id| r.find_commit(*id).unwrap());
            let before: Vec<_> = before.iter().collect();
            let id = r.commit(Some("HEAD"), &who, &who, "x", &tree, &before);
            ids.push(id.unwrap());
        }

        let git = Git::at(dir.path());
        assert_eq!(git.commit_id("HEAD").unwrap(), ids[3].to_string());
        assert_eq!(git.commit_id("HEAD~3").unwrap(), ids[0].to_string());
        assert_eq!(git.tree_of("HEAD").unwrap(), tree.id().to_string());
        assert!(git.commit_id("none").is_err());
        assert!(git.objects.get().is_none());

        // Once it is in use, it gives the same answers.
        assert_eq!(git.branches().unwrap().len(), 1);
        assert!(git.objects.get().is_some());
        assert_eq!(git.commit_id("HEAD").unwrap(), ids[3].to_string());
        assert_eq!(git.commit_id("HEAD~3").unwrap(), ids[0].to_string());
        assert_eq!(git.tree_of("HEAD").unwrap(), tree.id().to_string());
        assert!(git.commit_id("none").is_err());
    }

    /// Git packs refs as soon as they are written, and removes their directory. Whoever wrote one
    /// is still told that it worked.
    #[test]
    fn a_ref_that_is_packed_at_once_was_written() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let r = Repository::init(dir.path()).unwrap();
        let blobs: Vec<String> = (0..2).map(|i| r.blob(&[i]).unwrap().to_string()).collect();
        let git = Git::at(dir.path());
        let name = "refs/fit/alone/one";
        git.update_ref(name, &blobs[0], Expect::Missing).unwrap();
        let over = AtomicBool::new(false);
        let failed = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !over.load(Ordering::Relaxed) {
                    let mut pack = std::process::Command::new("git");
                    pack.arg("-C").arg(dir.path()).args(["pack-refs", "--all"]);
                    pack.output().unwrap();
                }
            });
            let failed = (0..150).find_map(|i| {
                let (old, new) = (&blobs[i % 2], &blobs[(i + 1) % 2]);
                git.update_ref(name, new, Expect::Id(old)).err()
            });
            over.store(true, Ordering::Relaxed);
            failed
        });
        assert!(failed.is_none(), "{failed:?}");
        assert_eq!(r.refname_to_id(name).unwrap().to_string(), blobs[0]);

        let gone = "failed to open directory '/x/.git/refs/fit/ws' for fsync: No such file or \
                    directory";
        assert!(was_packed(&store::Error::from_str(gone)));
        let full = "failed to fsync directory '/x/.git/refs/fit/ws': No space left on device";
        assert!(!was_packed(&store::Error::from_str(full)));
    }
}
