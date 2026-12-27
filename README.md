# fit

Version control for coding agents, on top of git.

Run several agents on one repository without them stepping on each other. Each
gets its own workspace, every state can be saved and restored, and finished work
lands as one clean git commit, tested together with everything that landed
before it. Your remote, CI and pull requests work as before, because underneath
it is still a normal git repository.

20 agents landing at the same moment, with a test suite that takes one second:

| | Time | Test runs |
| --- | ---: | ---: |
| git: rebase, test, retry if main moved | 143 s | 210 |
| git: one at a time under a lock | 48 s | 20 |
| Jujutsu: one at a time under a lock | 37 s | 20 |
| `fit land --verify` | 18 s | 2 |

[How this was measured, and where fit is slower](bench/README.md).

> **Status: early.** The commands and JSON output may change before 1.0.

## Install

Needs git 2.38 or newer. macOS, and Linux with glibc 2.35 or newer, such as Ubuntu
22.04 or Debian 12. Ubuntu 22.04 comes with an older git, so
[update git](https://launchpad.net/~git-core/+archive/ubuntu/ppa) there first.

```sh
curl -fsSL https://github.com/akacolf/fit/releases/latest/download/install.sh | sh
```

This checks the download's SHA-256 and puts `fit` in `~/.local/bin`. To choose a version or another directory, set `FIT_VERSION` or
`FIT_INSTALL_DIR` for `sh`:

```sh
curl -fsSL https://github.com/akacolf/fit/releases/latest/download/install.sh | FIT_VERSION=0.4.0 sh
```

You can also download a binary from the
[releases page](https://github.com/akacolf/fit/releases), or build it with Rust 1.89
or newer and a C compiler:

```sh
cargo install --git https://github.com/akacolf/fit
```

### Update

```sh
fit update           # replace fit with the latest release
fit update --check   # only say whether there is one
```

fit 0.3.0 and older do not have this command: run the install command again. fit
never looks for updates by itself. If you installed it with cargo, `fit update`
shows the cargo command to run instead.

## Use

In any git repository with at least one commit:

```sh
fit spawn login --warm node_modules   # new workspace at ../<repo>.fit/login
cd ../<repo>.fit/login

# ... the agent edits files ...

fit checkpoint -m "form works" --verify "npm test"
fit undo                              # go back one state; reversible
fit overlaps                          # who else is touching these files?
fit land -m "Add login form" --verify "npm test"   # one tested commit on your branch
fit drop                              # remove the workspace, keep its history
```

| Command | What it does |
| --- | --- |
| `spawn <name>` | Create an isolated workspace. `--from <checkpoint>` forks existing work. |
| `list` | Show workspaces, what they changed and how far behind they are. |
| `checkpoint` | Save all files, including untracked ones, with optional agent, model, prompt and test result. |
| `log` | Show a workspace's checkpoints. |
| `undo` | Go back by `--steps`, or `--to` any checkpoint. Unsaved work is saved first. |
| `save` | Save the working tree you are in, even the main one, as a safety net. |
| `watch` | Keep saving all workspaces and the main working tree until stopped. |
| `diff` | Show everything changed since the base. |
| `overlaps` | Find workspaces that edit the same files, and which would really conflict. |
| `sync` | Bring newly landed work into a workspace. |
| `conflicts` | Show the base, both sides and a marked-up merge of every conflicting file. |
| `resolve` | Sync, keeping your version of the files you merged by hand. |
| `land` | Squash the workspace into one commit. `--verify` tests the merged result first; `--verified` accepts an earlier passing `checkpoint --verify` on the same files. |
| `check [<branch>]` | Test a branch as it is. If it fails, find the commit that broke it. |
| `why <file>:<line>` | Show the commit, agent, model, prompt and test run behind a line. |
| `branch [<name>]` | Create a branch, `--from` any commit. Without a name, list branches and how far they are from the remote. |
| `fetch` | See what is new on a remote, without changing your branches. |
| `pull [<branch>]` | Bring a remote's new commits into a branch, merging if both sides moved. |
| `push [<branch>]` | Send a branch's landed commits to the remote. Never forces. |
| `drop` | Remove a workspace. Its checkpoints stay available. |
| `update` | Replace fit with the latest release. `--check` only looks. |

## Landing without breaking the branch

Two changes can each pass their tests, merge without a conflict and still not work
together. `fit land --verify "<command>"` runs the command on the merged result, in
a clean checkout, and moves the branch only if it passes.

When several agents land at once, fit tests their changes together in one run. If
that fails, it splits the group to find the change to blame, refuses that one and
lands the rest. There is no server to run: the waiting commands do the work.

Landings on different branches do not wait for each other. Their tests can run at
the same time, so they should not need the same port or database.

- The checkout has only committed files and copies of the paths given to
  `spawn --warm`, taken from the main working tree. If a change adds a dependency,
  let the command install it: `--verify "npm ci && npm test"`.
- The checkout is kept for the next landing, in `../<repo>.fit/_verify-*`, because
  writing all files again is slow. Before every run it is cleaned and all files get a
  new time, so build tools cannot mistake old output for current. Dropping the last
  workspace removes it.
- When changes were tested together, the commits in between were not tested one by
  one. Every state the branch itself pointed at was.
- This covers landings that use `--verify`. Plain `fit land` and `git commit` still
  move the branch untested.
- You can go on working in the workspace during the tests. Later edits are kept but
  not landed. If you sync or undo meanwhile, run `fit sync` afterwards.
- Tests that sometimes fail for no reason would refuse good changes. With
  `--reruns 2`, a change that is about to be refused is tested up to two more times
  first. If it then passes it lands, and `failed_before` in the output and in `why`
  says how often it did not. Runs that take too long are not repeated.
- When the command fails, fit returns the last 4000 characters it printed and the path of a file
  with all of it, in `.git/fit/logs`. The 50 newest are kept.
- A command that runs for over 30 minutes is stopped and counts as failed. Change
  that with `--verify-timeout`.

### When there are too many to test first

`land --verify` tests changes that arrive together in one run, but each still waits
for that run, and every bad change costs a few more. If changes arrive much faster
than the tests run, land them at once and test the branch afterwards, over and over:

```sh
fit land -m "Add login form"                        # agents: no waiting
fit check main --verify "npm test" --warm node_modules   # one place, in a loop
```

- `check` tests the newest commit in a checkout of its own. Landings go on meanwhile.
- It remembers the newest commit that passed this command. If a later one fails, it
  halves the commits in between until it knows which one broke it: 1000 landings take
  about 10 runs. `error.details.culprit` has the commit, workspace and agent.
- The first time, there may be no such commit: name one with `--good`.
- It exits with 4 if the branch fails and changes nothing, so undoing or repairing the
  culprit is up to you. If several commits are broken, it finds one of them.
- The branch can be broken for a while. Whatever ships from it should use a commit that
  passed: `commit` if it passed, or else `error.details.last_good`.

## Branches and remotes

```sh
fit branch search                     # new branch, from the one you are on
fit spawn index --onto search         # work that lands on it
fit push search                       # send it, ready for a pull request
fit push main --to add-search         # or offer what landed on main as a branch
fit pull                              # get what others pushed to your branch
fit branch search --delete            # once it is merged
```

In a workspace, `push`, `pull` and `branch` are about the branch it lands on.
Elsewhere, they are about the one that is checked out.

- `push` sends only what has landed. It goes to the branch of the same name unless
  you give another one with `--to`, which leaves the upstream alone. It says so if the workspace you are in has more to land. If the remote has
  commits you lack, it stops with `behind_remote`: run `fit pull`, then push again.
- `pull` moves the branch, not your workspaces: run `fit sync` in those afterwards.
  If both sides have new commits, it makes a merge commit, so landed commits keep
  their ids. The merged result is not tested. Like `push`, it uses the branch of the
  same name; only if the remote has none does it use the configured upstream.
- If the two sides conflict, `pull` changes nothing, exits with 3 and the code
  `pull_conflict`, and says which `git merge` to run. `fit conflicts` is not for this.
- `pull <branch>` also gets a branch that only the remote has.
- `fetch --prune` forgets branches that were deleted on the remote, and prints the
  commit each one was at. Your own branches stay, and `branch` shows whose remote
  branch is gone.
- For ssh, use an agent or a key without a passphrase, and connect to a new host
  once by hand: fit fails instead of asking.
- `branch <name> --delete` only deletes your copy, not the one on the remote. It
  refuses if the branch is in use, or if no other branch has all its commits. After
  a squash or rebase merge that is the case, because those make new commits.

## Never losing work

`fit watch` looks every two seconds and saves what changed, including in the main
working tree, so work survives a stray `git reset --hard`:

```sh
fit undo --main            # bring back the main working tree
fit log --main             # or pick a state for: fit undo --main --to <checkpoint>
fit log --all              # the same for the workspace you are in
```

To leave no gap at all, save right before an agent runs anything. For Claude Code,
in `.claude/settings.json`:

```json
{
  "hooks": {
    "PreToolUse": [
      { "matcher": "Bash", "hooks": [{ "type": "command", "command": "fit save" }] }
    ]
  }
}
```

## For agents

- `--json` prints exactly one JSON object on stdout (`watch`: one per save), with `"ok": true` or
  `"ok": false` and an `error.code` to branch on.
- fit never asks questions or opens an editor.
- With `--json`, long test output does not fill the agent's context: `checkpoint --verify`
  and `land --verify` return the end of it as `output`, and the path of the rest as `log`.
- Repeating `checkpoint`, `sync` or `land` when nothing changed is a no-op.
- `sync` and `land` either complete or, on conflict, leave your files alone and
  list the conflicting ones.
- Exit codes: `0` ok, `1` error, `2` bad usage, `3` conflict, `4` verification failed.

Something to paste into your `AGENTS.md` or `CLAUDE.md`:

```md
You are in a fit workspace. Use `fit --json` for version control:
- After each working step: `fit --json checkpoint -m "<what>" --verify "<test command>"`
- To back out of a mistake: `fit --json undo`
- To deliver: `fit --json land -m "<commit message>" --verify "<test command>"`
- On exit code 3 from `land` or `sync`: run `fit --json conflicts`, write the merged version of each file
  into the workspace, then `fit --json resolve --at <target_commit> <files>`
- To learn why a line is there: `fit --json why <file>:<line>`
```

## How it works

Workspaces are git worktrees. Checkpoints are ordinary git commits under
`refs/fit/`, made with a private index, so your staging area is never touched.
Conflicts are found with `git merge-tree`, without touching any files. `overlaps`
remembers what it merged, and next time only merges what has changed.

Starting git processes is slow, so fit does small jobs itself with
[libgit2](https://libgit2.org) and falls back to git for anything libgit2 cannot
do the same way. Set `FIT_GIT_ONLY=1` to always use git.

## Good to know

- Checkpoints and saves include every file that is not git-ignored, in the main
  working tree too if you use `save` or `watch` there. Ignore your secrets.
- Saves and checkpoints are never deleted, so `.git` grows with them.
- `checkpoint --verify` runs in the workspace itself. It notices files that differ
  afterwards, but not ones that were changed and changed back during the run.
  `land --verify` does not have this problem.
- `why` repeats what agents said about themselves with `--agent`, `--model` and
  `--prompt`. It knows nothing about work landed before 0.3.0.
- Prompts and checkpoints stay local: a normal `git push` does not send
  `refs/fit/`, but `git push --mirror` does.
- Git-ignored files are not checkpointed, and `drop` deletes them.
- `land` does not run `pre-commit` or `commit-msg` hooks. Use `--verify`.
- `--warm` shares disk blocks on filesystems that can (APFS, Btrfs, XFS) and
  makes a full copy elsewhere.
- Changes inside submodules are not captured, and `land --verify` does not fetch
  submodules for the tests.
- If a file is in conflict with a directory of the same name, `resolve` cannot
  settle it. Move yours, then run `fit sync`.

## Related work

[Jujutsu](https://github.com/jj-vcs/jj) is a much more mature git-compatible
version control system with automatic snapshots and an operation log, and
[GitButler](https://github.com/gitbutlerapp/gitbutler) handles parallel branches
in one directory. fit is narrower: a small command line for many agents sharing
one repository.

## License

MIT
