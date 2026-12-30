# How fit works

## How it works

Workspaces are git worktrees. Checkpoints are ordinary git commits under
`refs/fit/`, made with a private index, so your staging area is never touched.
Conflicts are found by merging in memory, without touching any files. `overlaps`
remembers what it merged, and next time only merges what has changed.

On macOS, a new workspace of a big repository is made by cloning directories of the
main working tree that hold exactly the files of the commit, which shares disk blocks
and is several times faster than writing them. fit writes the rest, and everything if
the repository uses submodules or sparse checkout, or if `.gitattributes` changed. Cloned
files keep the times they have there. `land --verify` always
gives the files it tests a new time.

fit reads and writes repositories itself, with [libgit2](https://libgit2.org) and code of
its own. It talks to remotes with `curl` and `ssh`, and uses the passwords that git's
credential helpers keep. fit never starts git.

## Good to know

- `init` refuses to commit files whose names suggest keys or passwords, such as `.env`.
  It does not look inside files.
- Checkpoints and saves include every file that is not git-ignored, in the main
  working tree too if you use `save` or `watch` there. Ignore your secrets.
- Saves and checkpoints are never deleted, so `.git` grows with them.
- `checkpoint --verify` runs in the workspace itself. It notices files that differ
  afterwards, but not ones that were changed and changed back during the run.
  `land --verify` does not have this problem.
- `why` repeats what agents said about themselves with `--agent`, `--model` and
  `--prompt`. It knows nothing about work landed before 0.3.0.
- What fit notes about a workspace reaches the disk before it counts, so that a power cut does not
  damage it. If such a file is damaged all the same, only that workspace cannot be used, and the
  error `corrupt_state` names the file and says how to go on. `list` shows it in `damaged`.
- Prompts and checkpoints stay local: a normal `git push` does not send
  `refs/fit/`, but `git push --mirror` does.
- Git-ignored files are not checkpointed. `drop` first copies single ones, such as `.env` or a small
  database, to `.git/fit/dropped/<workspace>/<checkpoint>`, unless the main working tree has the
  same file. It deletes ignored directories, such as `node_modules`, files over 10 MB, and what is
  left after 100 files, and names them. The copies can hold secrets and stay on this computer.
  The first `drop` after 30 days removes them: until then, take out what you still need.
- `drop --landed` removes the workspaces from which something has landed, that have nothing
  more to land, and where nothing happened for an hour, or for `--idle <minutes>`. It looks at
  the branch they land on, not at whether its pull request was merged. It never removes the
  one you are in.
- `land` runs the hooks `pre-commit`, `prepare-commit-msg` and `commit-msg` in the workspace,
  on the workspace's own changes. If one changes files, they are looked at again and land that
  way. `--no-hooks` skips them. 0.7.0 and older never ran them. `checkpoint` does not either.
- Hooks that only hear what was done, `post-merge`, `post-commit` and `post-checkout` in the main
  working tree, run once fit has let go of its locks. They can take long and use fit themselves.
- New workspaces and `--warm` share disk space with the main working tree on file systems that can
  do that: APFS, Btrfs, XFS, and ReFS, which a Dev Drive on Windows has. On others, such as ext4
  and NTFS, they are full copies. Of the files that git knows, only those are shared that are
  unchanged in the main working tree, and only from 2000 files on.
- `--warm` leaves out pipes and sockets. On Windows, junctions into the copied directory, as pnpm
  makes them, lead into the copy.
- Changes inside submodules are not captured, and `land --verify` does not fetch
  submodules for the tests.
- In a clone without all contents (`git clone --filter`), fit cannot get what is missing:
  `partial_clone`. It cannot read git's split index either: `split_index`. Both change nothing.
- A file whose full path is longer than the system allows, 4096 bytes on Linux, is not seen and
  not saved.
- If a file is in conflict with a directory of the same name, `resolve` cannot
  settle it. Move yours, then run `fit sync`.
