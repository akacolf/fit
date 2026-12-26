# fit

Version control for coding agents, on top of git.

Run several agents on one repository without them stepping on each other. Each
gets its own workspace, every state can be saved and restored, and finished work
lands as one clean git commit. Your remote, CI and pull requests work as before,
because underneath it is still a normal git repository.

> **Status: early.** The commands and JSON output may change before 1.0.

## Install

Needs git 2.38 or newer. macOS and Linux.

```sh
curl -fsSL https://github.com/akacolf/fit/releases/latest/download/install.sh | sh
```

This checks the download's SHA-256 and puts `fit` in `~/.local/bin`. Run it again to
update. To choose a version or another directory, set `FIT_VERSION` or
`FIT_INSTALL_DIR` for `sh`:

```sh
curl -fsSL https://github.com/akacolf/fit/releases/latest/download/install.sh | FIT_VERSION=0.3.0 sh
```

You can also download a binary from the
[releases page](https://github.com/akacolf/fit/releases), or build it with Rust 1.89
or newer and a C compiler:

```sh
cargo install --git https://github.com/akacolf/fit
```

## Use

In any git repository with at least one commit:

```sh
fit spawn login --warm node_modules   # new workspace at ../<repo>.fit/login
cd ../<repo>.fit/login

# ... the agent edits files ...

fit checkpoint -m "form works" --verify "npm test"
fit undo                              # go back one state; reversible
fit overlaps                          # who else is touching these files?
fit land -m "Add login form"          # one commit on your branch
fit drop                              # remove the workspace, keep its history
```

| Command | What it does |
| --- | --- |
| `spawn <name>` | Create an isolated workspace. `--from <checkpoint>` forks existing work. |
| `list` | Show workspaces, what they changed and how far behind they are. |
| `checkpoint` | Save all files, including untracked ones, with optional agent, model, prompt and test result. |
| `log` | Show a workspace's checkpoints. |
| `undo` | Go back by `--steps`, or `--to` any checkpoint. Unsaved work is saved first. |
| `diff` | Show everything changed since the base. |
| `overlaps` | Find workspaces that edit the same files, and which would really conflict. |
| `sync` | Bring newly landed work into a workspace. |
| `land` | Squash the workspace into one commit. `--verified` requires a passing test run on exactly these files. |
| `drop` | Remove a workspace. Its checkpoints stay available. |

## For agents

- `--json` prints exactly one JSON object on stdout, with `"ok": true` or
  `"ok": false` and an `error.code` to branch on.
- fit never asks questions or opens an editor.
- Repeating `checkpoint`, `sync` or `land` when nothing changed is a no-op.
- `sync` and `land` either complete or, on conflict, leave your files alone and
  list the conflicting ones.
- Exit codes: `0` ok, `1` error, `2` bad usage, `3` conflict, `4` verification failed.

Something to paste into your `AGENTS.md` or `CLAUDE.md`:

```md
You are in a fit workspace. Use `fit --json` for version control:
- After each working step: `fit --json checkpoint -m "<what>" --verify "<test command>"`
- To back out of a mistake: `fit --json undo`
- Before finishing: `fit --json sync`, then checkpoint with --verify again
- To deliver: `fit --json land --verified -m "<commit message>"`
```

## How it works

Workspaces are git worktrees. Checkpoints are ordinary git commits under
`refs/fit/`, made with a private index, so your staging area is never touched.
Conflicts are found with `git merge-tree`, without touching any files.

Starting git processes is slow, so fit does small jobs itself with
[libgit2](https://libgit2.org) and falls back to git for anything libgit2 cannot
do the same way. Set `FIT_GIT_ONLY=1` to always use git.

## Good to know

- Checkpoints include every file that is not git-ignored. Ignore your secrets.
- Prompts and checkpoints stay local: a normal `git push` does not send
  `refs/fit/`, but `git push --mirror` does.
- Git-ignored files are not checkpointed, and `drop` deletes them.
- `land` does not run `pre-commit` or `commit-msg` hooks. Use `--verified`.
- `--warm` shares disk blocks on filesystems that can (APFS, Btrfs, XFS) and
  makes a full copy elsewhere.
- Changes inside submodules are not captured.
- There is no built-in conflict resolution yet. On a conflict: checkpoint, make
  the listed files identical to the target branch's version
  (`git restore --source <branch> -- <files>`), run `fit sync`, then redo your
  edits to those files on top.

## Related work

[Jujutsu](https://github.com/jj-vcs/jj) is a much more mature git-compatible
version control system with automatic snapshots and an operation log, and
[GitButler](https://github.com/gitbutlerapp/gitbutler) handles parallel branches
in one directory. fit is narrower: a small command line for many agents sharing
one repository.

## License

MIT
