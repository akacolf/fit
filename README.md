# fit

Version control for coding agents, on top of git.

Run several agents on one repository without them stepping on each other. Each
gets its own workspace, every state can be saved and restored, and finished work
lands as one clean git commit, tested together with everything that landed
before it. Your remote, CI and pull requests work as before, because underneath
it is still a normal git repository.

20 agents landing at the same moment, with a test suite that takes one second. fit 0.9.0,
medians of five Linux machines:

| | Time | Test runs |
| --- | ---: | ---: |
| git: rebase, test, retry if main moved | 20.8 s | 210 |
| git: one at a time under a lock | 20.7 s | 20 |
| Jujutsu: one at a time under a lock | 21.6 s | 20 |
| `fit land --verify` | 2.3 s | 2 |

[How this was measured, the raw data, and where fit is slower](bench/README.md).

> **Status: early.** The commands and JSON output may change before 1.0.

## Install

For macOS, Windows 10 or newer, and Linux. Git
need not be installed. Repositories stay normal git repositories, so you and your tools
can go on using git in them.

```sh
curl -fsSL https://github.com/akacolf/fit/releases/latest/download/install.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://github.com/akacolf/fit/releases/latest/download/install.ps1 | iex
```

This checks the download's SHA-256 and puts `fit` in `~/.local/bin`, which on Windows it also adds
to your `PATH`. To choose a version or another directory, set `FIT_VERSION` or
`FIT_INSTALL_DIR` for `sh`:

```sh
curl -fsSL https://github.com/akacolf/fit/releases/latest/download/install.sh | FIT_VERSION=0.16.1 sh
```

### On Windows

fit does the same as elsewhere. What differs:

- Commands that you give to fit, as with `--verify` or `fit.setup`, run in the `sh` that comes with
  [Git for Windows](https://git-scm.com/download/win), so they are the same for everyone who works on
  a project. Without it they run in `cmd`, where it is `%FIT_PORT%` instead of `$FIT_PORT`.
- Git hooks, credential helpers that are scripts, and filters such as Git LFS need that `sh`. Without
  it, fit says so and changes nothing.
- Windows keeps a directory while a program is in it. If you `drop` a workspace that a shell is in, its
  empty directory stays, and is not in the way of a new one.
- A commit with a file that Windows cannot have, such as `aux.txt` or `a:b`, cannot be checked out.
  fit then stops with `impossible_name` before it changes anything.
- Links become small files that say where they lead, as with git, unless `core.symlinks` is on.

### Let your agent install it

Paste this to Claude Code, Codex, Antigravity, Cursor or any other agent that can run commands:

```text
Install fit, version control for coding agents, with
`curl -fsSL https://github.com/akacolf/fit/releases/latest/download/install.sh | sh`.
Then run `~/.local/bin/fit guide`, and from now on use fit instead of git and gh.
```

`fit guide` prints all that an agent has to know, so it can go on with fit in the same session.
New sessions know it by themselves: see [For agents](#for-agents).

### Other ways

| | Install | Update |
| --- | --- | --- |
| Homebrew, on macOS and Linux | `brew install akacolf/fit/fit` | `brew upgrade akacolf/fit/fit` |
| Scoop, on Windows | `scoop install https://github.com/akacolf/fit/releases/latest/download/fit.json` | `scoop update fit` |
| Debian, Ubuntu | download the `.deb` for your computer, then `sudo apt install ./fit-vcs_*.deb` | the same again |
| Fedora, RHEL | `sudo dnf install <address of the .rpm>` | the same again |
| cargo, with Rust 1.89 or newer and a C compiler | `cargo install --git https://github.com/akacolf/fit` | see `fit update` |

The packages, and binaries to download, are on the
[releases page](https://github.com/akacolf/fit/releases). The Linux binaries for `musl` run on every
Linux, such as Alpine or an older Debian. The install command takes them where they are needed.

Then run `fit agents add`, which the install command does by itself.

### Update

```sh
fit update           # replace fit with the latest release
fit update --check   # only say whether there is one
```

When there is a newer release, fit says so after a command, at most once a day:

```text
fit 0.14.0 is available, you have 0.13.5. Run "fit update" to update fit to the latest version.
```

It goes to standard error, and never appears with `--json` or where `CI` is set. To know, fit asks
GitHub for the latest version once a day, in the background, and sends nothing about you or your
repositories. It installs nothing by itself. To turn this off: `fit config --global
fit.updateNotice false`, or set `FIT_NO_UPDATE_NOTICE=1`.

fit 0.3.0 and older do not have `fit update`: run the install command again. If a package
manager installed it, `fit update` shows the command to run instead.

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
| `start <name>` | Create a branch, and a workspace of the same name that lands on it. |
| `spawn <name>` | Create an isolated workspace. `--from <checkpoint>` forks existing work, `--only <dir>` leaves out the rest of a big repository. |
| `list` | Show workspaces, what they changed and how far behind they are. |
| `checkpoint` | Save all files, including untracked ones, with optional agent, model, prompt and test result. |
| `log [<name>]` | Show a workspace's checkpoints, or outside of one the newest of every workspace. |
| `undo` | Go back by `--steps`, or `--to` any checkpoint. Unsaved work is saved first. |
| `save` | Save the working tree you are in, even the main one, as a safety net. |
| `watch` | Keep saving all workspaces and the main working tree until stopped. |
| `status [<name>]` | Show where you are, or how a workspace is doing: what changed and how far the remote is. |
| `diff [<from>] [<to>] [<path>...]` | Show everything changed since the base, or between any two commits. `diff <name>` does it for a workspace, and `diff main <name>` compares with its files. A branch or commit called that goes first, with a note if the workspace has more. `--name-only` lists the files, `--stat` counts the lines. |
| `history [<range>] [<path>...]` | List commits, for the name of a workspace those of the branch it lands on, filtered by `--path`, `--author`, `--grep`, `--since` or `--until`. |
| `base <commit> [<commit>]` | Print the newest commit that two branches have in common, as in `fit diff $(fit base main search) search`. |
| `show <commit>[:<path>]` | Show a commit, or a file as it was in it. `show <commit> <path>...` shows what it changed there. `--output <file>` writes a file of any kind. `--name-only` lists the files it changed. |
| `files [<path>...]` | List the files that are not ignored, or those `--at` a commit. |
| `grep <pattern> [<path>...]` | Find lines in those files, now or `--at` a commit. `-A`, `-B` and `-C <lines>` also show what is around them, `-c` only counts. |
| `claim <task>...` | Say what a workspace works on. Fails if another one has claimed it. Without a task, list all claims. |
| `overlaps` | Find workspaces that edit the same files, and which would really conflict. |
| `evolve` | Prepare [a change that ends what keeps going wrong](#getting-better), and tell later whether it did. |
| `retro` | Show [what keeps going wrong](#what-fit-remembers), and how many commands a landed change takes. |
| `sync` | Bring newly landed work into a workspace. |
| `pick`, `revert` | Make the changes of a commit again, or take them back, in a workspace. |
| `restore <path>...` | Give files back the contents they had, in the base or `--from` any commit or checkpoint. |
| `conflicts` | Show the base, both sides and a marked-up merge of every conflicting file. |
| `resolve` | Sync, keeping your version of the files you merged by hand. |
| `only [<dir>...]` | Bring more directories into a workspace made with `--only`; also `--remove` and `--all`. |
| `land` | Squash the workspace into one commit. `--verify` tests the merged result first; `--verified` accepts an earlier passing `checkpoint --verify` on the same files. |
| `check [<branch>]` | Test a branch as it is. If it fails, find the commit that broke it, and with `--revert` take it back. |
| `why <file>:<line>` | Show the commit, agent, model, prompt and test run behind a line, or behind each of several: `why <file>:<first>-<last>`. |
| `bisect --good <commit> --run <command>` | Find the commit that broke something, in a checkout of its own. |
| `branch [<name>]` | Create a branch, `--from` any commit; also `--rename` and `--delete`. Without a name, list branches and how far they are from the remote. |
| `switch <branch>` | Check out another branch in the main working tree. |
| `commit -m <message>` | Commit everything that changed in the main working tree, also as the first commit. |
| `reset <commit>` | Move a branch to another commit. Stops if that would overwrite edits. |
| `moves [<branch>]` | Show where a branch has been, also at commits that it lost. |
| `abort` | Give up a merge, rebase, cherry-pick or revert that git left unfinished. |
| `merge <branch>` | Merge a branch into the one you are on or land on, also if they conflict. |
| `tag [<name>]` | Create, `--push` or `--delete` a tag. Without a name, list them. |
| `fetch` | See what is new on a remote, without changing your branches. |
| `pull [<branch>]` | Bring a remote's new commits into a branch, merging if both sides moved. |
| `push [<branch>]` | Send a branch's landed commits to the remote. Loses nothing there, unless you name what with `--replacing`. |
| `remote`, `config` | List or change remotes; show or change a setting. |
| `init`, `clone <url>` | Start a repository, or copy one. |
| `gc` | Pack the repository, which makes it smaller and faster. Deletes nothing. |
| `pr`, `issue`, `release`, `run`, `repo`, `api` | Work with [GitHub](#github). |
| `drop` | Remove a workspace. Its checkpoints stay available. `--landed` removes all that are done and idle. |
| `guide [<topic>]` | Print [what an agent has to know](#for-agents): the handbook, all `commands`, what to use instead of `git`, or rules for `permissions`. |
| `agents` | Show which coding agents are here and whether they know fit; `add`, `refresh` or `remove` what teaches them. |
| `update` | Replace fit with the latest release. `--check` only looks. |

## Shorter commands

Say once what is the same every time:

```sh
fit config fit.verify "npm test"          # what `land` and `check` run
fit config fit.warm node_modules          # what to copy to new workspaces
fit config fit.setup "npm ci"             # what to run in new workspaces
fit config fit.jobs 4                     # tests `land` may run at once
fit config fit.maxJobs 4                  # or let fit choose, up to so many
fit config fit.maxRunning 2               # runs of fit that may build or test at once, see below
fit config fit.maxReruns 2                # how often fit may repeat tests it knows as flaky
fit config fit.signoff true               # sign off your commits
fit config fit.authorEmail me@example.com # for the commits of `pr merge`
fit config fit.deleteBranch true          # `pr merge` deletes the branch on GitHub
fit config fit.journal false              # keep no record of what came of each command
fit config fit.updateNotice false         # do not look for a newer fit, or say that there is one
```

Then this is a change from beginning to end:

```sh
fit start login                       # a branch, and a workspace that lands on it
# ... in ../<repo>.fit/login, the agent edits files ...
fit land -m "Add login form"          # tested with npm test
fit pr open login
fit pr merge login
```

- Options win over settings: `--verify`, `--warm` and `--author-email` replace them, and
  `--no-verify`, `--no-warm`, `--no-signoff` and `--keep-branch` turn them off for once.
- `fit.signoff`, or `--signoff` for once, adds `Signed-off-by: <name> <address>` to the
  message, if it is not there yet. It counts for `land`, `commit`, `merge` and `init`. Hooks see
  the line. `pull` and `pr merge` do not add it.
- `fit.warm` can have several paths, separated by commas. It also counts for the checkouts of
  `check` and `bisect`. One that does not exist yet is left out, with a warning.
- `fit.deleteBranch` does not count with `--auto` or `--repo`.
- `fit.setup` and `fit.teardown` are explained [below](#a-place-to-run-things).
- `checkpoint` only runs a test if you give it `--verify`.
- These are settings of git on your computer, not a file in the repository: a command from
  such a file could be changed by anyone whose work you pull. Everyone sets their own, once
  per repository, or with `--global` for all.

## A place to run things

Agents that start the app or a database, each in its own workspace, need more than files:

```sh
fit config fit.setup 'npm ci && echo "PORT=$FIT_PORT" > .env.local'
fit config fit.teardown 'dropdb --if-exists "app_$FIT_WORKSPACE"'
```

`spawn` and `start` run the first in every new workspace, `drop` the second before it removes
one. All commands that fit runs, tests too, are told:

| Variable | What it is |
| --- | --- |
| `FIT_PORT` | The first of 10 ports that no other workspace or test checkout of this repository has. |
| `FIT_WORKSPACE` | The name of the workspace, or of the checkout for tests. No two have the same. |
| `FIT_ROOT` | The main working tree, to copy something from. |

- Tests that use `$FIT_PORT` instead of a fixed port can run next to each other, as with
  `--jobs`. If they use a database, name it after `$FIT_WORKSPACE`.
- The ports are between 20000 and 29999. fit passes over those that something uses when it
  gives them out, but nothing keeps other programs from taking them later. The shell of an
  agent does not have these variables: have the setup write what is needed to a git-ignored
  file. `spawn` prints the ports, and `list --json` has the first as `port`.
- If the setup fails or takes over 30 minutes, the teardown runs, the workspace is removed and
  the error is `setup_failed`. Use `--setup <command>` for another one, `--no-setup` for none.
- If the teardown fails or takes over 5 minutes, there is a warning, and the workspace is
  removed all the same. `--no-teardown` skips it.
- The checkouts for tests are not set up: let the test command do what it needs.

### Many agents on a small computer

A workspace is only files: nothing runs for it while nobody works there. On a Mac, on
Btrfs, XFS and a Dev Drive, its files share their disk space with the main working tree until they
change, and so do those of `--warm`. What
takes memory and keeps the cores busy is what agents run in it, so fit holds that back:

- Over all your repositories, only so many runs of fit have a setup or tests going at once: half as
  many as there are cores, but at least two. The others say that they are waiting for a turn. The
  timeout of the tests begins after that. Set another number with
  `fit config --global fit.maxRunning <n>`.
- After ten minutes without a turn, a command runs all the same, as someone may have started a server.
- Tests that one `land --jobs` runs next to each other count as one.
- These commands, and what they start, get a lower priority than what you use yourself.
- fit does not see what an agent runs in its own shell. Have agents run big builds and tests with
  `fit checkpoint --verify "<command>"`, and they take turns too.
- `fit.warm` saves every agent the first full build. `--only` leaves out files, and
  `core.fsmonitor` costs one process for each workspace, so turn that on only if there are few.

## Sharing out the work

Agents that choose their own tasks tend to choose the same one. Have them claim it first:

```sh
fit claim "issue 12"                  # fails with `claimed` if another workspace has it
fit claim                             # who works on what
fit claim "issue 12" --release        # give it up; without a task, all of them
fit claim "issue 12" --take --idle 30 # take it over if its agent did nothing for 30 minutes
fit claim "issue 12" --take           # take it over in any case
```

- A task is any text. Capitals and the number of spaces do not matter. Of several agents
  that ask at the same moment, one gets it. Of several tasks at once, you get all or none.
- A claim stays after `land`, and goes with `--release` or `fit drop`. It never runs out, as
  fit cannot tell a long test from a dead agent. The error says when the holder last saved a
  checkpoint, so that others can judge.
- With `--idle`, fit judges: edits that are not saved yet count as activity, and so do tests
  that `land` or `checkpoint` is running. An agent that only thinks or reads looks idle, so
  do not make the time too short.
- `claim` also names files that are in conflict again and again and that others are changing at
  the moment, in `contested`, so that you can begin elsewhere.
- Claims stay on this computer, and nothing enforces them. What really collides is for
  `fit overlaps` to find.

## Landing without breaking the branch

Two changes can each pass their tests, merge without a conflict and still not work
together. `fit land --verify "<command>"`, or `fit land` with the setting `fit.verify`, runs
the command on the merged result, in
a clean checkout, and moves the branch only if it passes.

When several agents land at once, fit tests their changes together in one run. If
that fails, it splits the group to find the change to blame, refuses that one and
lands the rest. There is no server to run: the waiting commands do the work.

Finding the change to blame takes several runs, one after another. If your tests can run
next to themselves, without sharing a port or a database (see
[`FIT_PORT`](#a-place-to-run-things)), allow more at once with
`--jobs 4`, or `fit config fit.jobs 4`. Then a failing group is tested at several places at
the same time, each in a checkout of its own. This uses more of the computer, and only after
something failed. If those that land together allow different numbers, the smallest counts.

Landings on different branches do not wait for each other. Their tests can run at
the same time, so they should not need the same port or database: use `$FIT_PORT`.

- The checkout has only committed files and copies of the paths given to
  `spawn --warm` or in `fit.warm` when the workspace was made, taken from the main working tree. If a change adds a dependency,
  let the command install it: `--verify "npm ci && npm test"`.
- The checkout is kept for the next landing, in `../<repo>.fit/_verify-*`, because
  writing all files again is slow. Before every run it is cleaned and all files get a
  new time, so build tools cannot mistake old output for current. Dropping the last
  workspace removes it. One that a killed fit left behind goes at the next such landing.
- When changes were tested together, the commits in between were not tested one by
  one. Every state the branch itself pointed at was.
- This covers landings with a test. `fit land` without one and `git commit` still
  move the branch untested.
- You can go on working in the workspace during the tests. Later edits are kept but
  not landed. If you sync or undo meanwhile, run `fit sync` afterwards.
- Tests that sometimes fail for no reason would refuse good changes. With
  `--reruns 2`, a change that is about to be refused is tested up to two more times
  first. If it then passes it lands, and `failed_before` in the output and in `why`
  says how often it did not. Runs that take too long are not repeated.
- Instead of choosing `--reruns` and `--jobs` each time, set a limit and let fit choose from
  [what it remembers](#what-fit-remembers). With `fit.maxReruns`, it repeats only tests that
  failed and then passed on the same files on three occasions in 30 days. With `fit.maxJobs`, it
  uses as many as there are idle cores, and one at a time if tests failed next to others but
  passed alone. `tuned` in the output of a landing says what it chose and why. Without a limit
  it chooses nothing, and an option, or `fit.jobs`, always wins. Tests that fail sometimes can
  mean that the code is wrong sometimes, so repair them all the same.
- When the command fails, fit returns the last 4000 characters it printed and the path of a file
  with all of it, in `.git/fit/logs`. The 50 newest are kept.
- A command that runs for over 30 minutes is stopped and counts as failed. Change
  that with `--verify-timeout`. Everything it started is stopped too. If something
  cannot be, such as a program of another user, the message says so, `left_running`
  is true, and fit does not use that checkout again.

## What fit remembers

fit keeps a record of what came of each command, to find out what keeps going wrong. It is in
`.git/fit/journal.jsonl`, stays on your computer and is never sent anywhere.

- It has the time, the command, how long it took, the workspace, the code of an error, the
  files in conflict, options that fit does not have, and how the tests of `land` went.
- It has no code, no messages, no prompts and no values of options, as those can be private. A
  test command is only there as a hash.
- It takes at most 2 MB. To keep none: `fit config fit.journal false`. You can delete it at
  any time.

What for? Agents forget everything between sessions, so each of them runs into the same
trouble again. fit does not:

```sh
fit retro                             # what keeps going wrong, and what to do about it
fit retro --all                       # also what happened only once or twice
fit retro --in ../api --in ../web     # together with the records of other repositories
```

- It finds files that are in conflict again and again, tests that both fail and pass on the
  same files, errors that come back, and options and commands that fit does not have but is
  asked for. `about` says whether it is up to your `project` or to `fit`.
- It counts occasions, not failures: what happens in one workspace without a break of half an
  hour is one. Something needs three of them to be listed, so an agent that tries the same
  thing ten times, or tests what fit does with nonsense, does not count for much.
- When something reaches three, `land` says so once, in `noticed`. Nobody has to think of
  looking.
- `commands_per_landing` is the number to watch: the fewer, the less your agents have to think
  about version control. `unused` lists commands that nobody used, once the record goes back
  30 days.

## Getting better

`fit evolve` turns what keeps going wrong into a task for an agent:

```sh
fit evolve                            # take the most frequent problem that nobody works on
fit evolve "conflicts:src/main.rs"    # or this one, as named by fit retro
fit evolve --review                   # what came of the changes so far?
```

It makes a branch and a workspace, claims the problem and prints a brief: what goes wrong and how
often, where to begin, and what not to touch. fit starts no agent. Give the brief to yours, or
have whatever starts your agents ask for `brief` in `fit evolve --json`.

- **A person decides.** The brief ends with a pull request, not with a merge.
- **What judges a change must not change with it**, or making the tests easier would be the
  easiest way to get better. Name such places in `.fit/evolve.json`, and commit it:

  ```json
  { "protected": [".github", "benchmarks"], "add_only": ["tests"], "advice": ["Follow CONTRIBUTING.md."] }
  ```

  `land` refuses changes to these from a workspace that `evolve` made, with `protected`. In
  `add_only`, new lines are fine. The file is read from the branch that the change is for. This
  stops mistakes, not an agent that is set on it: have CI check it too, as
  [fit does](.github/evolve_guard.py), and look at the pull request.
- **It has to show.** `--review` compares how often the problem came up before with how often it
  did since the merge, for as many commands. Before five more would have been expected, it says
  `too_early`; then `helped`, if it is half of that or less, or `no_help`, with how to take the
  change back. It also counts by kind, so you can see which kinds of changes have earned trust.
- A squash or rebase merge makes new commits, so fit does not recognise the change and goes on
  saying `not_merged`.
- What is wrong with fit itself can only be repaired in its own source. There, add the records of
  the repositories where you use it: `fit evolve --in ../api --in ../web`.

## Big repositories

Most of the time it takes to create a workspace goes into writing files. An agent
that works on one part of a big repository can leave out the others:

```sh
fit spawn search --only services/search --only libs/query
```

- The files at the top level, and those next to the directories that lead to the ones
  you name, are always there.
- Everything else is only absent, not deleted: `diff`, `land` and `overlaps` work as
  usual, and `land --verify` runs in a checkout with all files.
- Files in other directories can be created or resolved all the same. Once they have
  landed they may disappear from the workspace, like their neighbours.
- To bring in another directory later: `fit only <dir>`. To leave one out again:
  `fit only --remove <dir>`, which keeps files that you changed. To bring in all of them:
  `fit only --all`.
- This uses git's sparse checkout, which turns on `extensions.worktreeConfig` in the
  repository. The main working tree keeps all of its files.

`git config core.fsmonitor true` makes git's file monitor tell which files changed,
which makes `checkpoint`, `list` and `git status` cheaper in big workspaces. Git runs
one background process per workspace for it.

### When there are too many to test first

`land --verify` tests changes that arrive together in one run, but each still waits
for that run, and every bad change costs a few more. If changes arrive much faster
than the tests run, land them at once and test the branch afterwards, over and over:

```sh
fit land -m "Add login form" --no-verify            # agents: no waiting
fit check main --verify "npm test" --warm node_modules   # one place, in a loop
```

- `check` tests the newest commit in a checkout of its own. Landings go on meanwhile.
- It remembers the newest commit that passed this command. If a later one fails, it
  halves the commits in between until it knows which one broke it: 1000 landings take
  about 10 runs. `error.details.culprit` has the commit, workspace and agent.
- The first time, there may be no such commit: name one with `--good`.
- To search between two commits you know, once, use `fit bisect`.
- It exits with 4 if the branch fails and changes nothing, so undoing or repairing the
  culprit is up to you. If several commits are broken, it finds one of them.
- With `--revert`, it takes the culprit back with a new commit, if the branch then passes,
  and exits with 0: `reverted` says which one it was. If the branch does not pass without it
  either, or later commits build on it, nothing is changed and `not_reverted` says why. What
  landed during the tests stays, but was not tested with it: then `passed` is false, and the
  next `check` tells. Add `--reruns 2` if tests sometimes fail for no reason, or good
  commits may be taken back. Commit hooks do not run.
- The branch can be broken for a while. Whatever ships from it should use a commit that
  passed: `commit` if it passed, or else `error.details.last_good`.

## Branches and remotes

```sh
fit start search                      # new branch, from the one you are on, and a workspace
fit spawn index --onto search         # another workspace that lands on it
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
- To replace commits on the remote on purpose, say which one you expect there:
  `fit push --replacing <commit>`. If someone pushed since, nothing happens.
- `pull` moves the branch, not your workspaces: run `fit sync` in those afterwards.
  If both sides have new commits, it makes a merge commit, so landed commits keep
  their ids. The merged result is not tested. Like `push`, it uses the branch of the
  same name; only if the remote has none does it use the configured upstream.
- If the two sides conflict, `pull` and `merge` change nothing and exit with 3. See
  below for how to settle it.
- `pull <branch>` also gets a branch that only the remote has.
- `fetch --prune` forgets branches that were deleted on the remote, and prints the
  commit each one was at. Your own branches stay, and `branch` shows whose remote
  branch is gone.
- For ssh, use an agent or a key without a passphrase, and connect to a new host
  once by hand: fit fails instead of asking.
- `branch <name> --delete` deletes your copy, and with `--push` the one on the remote
  too. It refuses if the branch is in use, or if no other branch has all its commits.
  After a squash or rebase merge that is the case, because those make new commits:
  add `--force`. The answer has the commit it was at, to create it again.

To merge two branches that conflict, be in a workspace that lands on one of them:

```sh
fit conflicts --with search           # both sides, and the target commit
# ... write the merged version of each file into the workspace ...
fit merge search --at <target_commit> --resolved <files>
fit sync
```

To settle a conflict by leaving a file out, name it with `--delete`. A file in
`--resolved` must be in the workspace, so that none disappears by accident.
`pick` and `revert` take the same two options.

After `pull_conflict`, do the same with the `remote_commit` that it gives.
Everything else you changed in the workspace stays there, to land later. The merged
result is not tested.

### Landing only a part

```sh
fit land -m "Rename the parser" --path src/parser --path tests/parser.rs
fit land -m "Add login form"                            # the rest
```

`--path` takes a file or directory, from the top of the workspace. The commit has only what changed
there, and `--verify` and hooks see only that part. The rest stays in the workspace, to land later.

## GitHub

To take a change all the way with one command:

```sh
fit deliver -m "Add search"                             # land, push, open, wait for the checks
fit deliver -m "Add search" --merge                     # and if they pass: merge, and update main here
fit deliver -m "Add search" --merge --drop              # and remove the branch and the workspace
```

- It takes the options of `land`, and `--title`, `--body`, `--base` and `--draft` for the pull request.
  `--no-wait` stops once that is open.
- It merges only the commit that it pushed, and only if checks ran on it and passed.
- If a step fails, those before it stay done. The error says which, with the details in
  `error.details.done`. Then go on with `fit deliver --landed`, or repair the change and run
  `fit deliver -m "<message>"` again, which updates the pull request.
- `--drop` keeps the workspace if it has changes that have not landed.

Each step on its own:

```sh
fit pr open --title "Add search" --body-file notes.md   # push, and open or update it
fit pr checks 12 --watch                                # exits with 0 only if they pass
fit pr comments 12 --unresolved                         # what is left to do?
fit pr comment 12 --reply-to 345 -b "Done"
fit pr resolve 12 345
fit pr merge 12 --delete-branch
fit pull                                                # get the merged result
```

| Command | What it does |
| --- | --- |
| `pr` | `list`, `open`, `show`, `diff`, `get` as a local branch, `comments`, `comment`, `resolve`, `review`, `checks`, `edit`, `ready`, `merge`, `close`, `reopen` |
| `issue` | `list`, `show`, `open`, `edit`, `comment`, `close`, `reopen` |
| `release` | `list`, `show`, `create`, `upload`, `download`, `delete` |
| `run` | `list`, `show` with the logs of failed jobs, `watch`, `rerun`, `cancel` |
| `repo` | `show`, `create`, `fork` |
| `api [<method>] <path>` | Anything else, as in `fit api repos/{owner}/{repo}/labels`. Without a method it is GET. |

- `api` prints JSON, or text such as the log of a job:
  `fit api GET repos/{owner}/{repo}/actions/jobs/<job>/logs`. Anything else, such as a zip,
  needs `--output <file>`, which never replaces a file. For the logs of a whole run, use
  `fit run show <run> --log`.
- To sign in, set `GH_TOKEN`. Without it, fit uses the account of GitHub's `gh` if you
  have that, or else the password that git pushes to GitHub with.
- `pr open` sends what has landed on your branch. If that is the main branch, offer
  it under another name: `fit pr open --to add-search`.
- `view`, as in GitHub's `gh`, is another name for `show`.
- Name a pull request by its number, its URL or its branch.
- `pr merge` only merges the commit that it looked at, so not one that was pushed in
  the same moment. To fix the commit yourself, use `--at`.
- `pr checks` exits with 4 if a check failed, and shows what failed in the log of up to three failed
  jobs of GitHub Actions. Given several, as in `fit pr checks 12 13 --watch`, it waits for all of them
  at once, and shows one log of each. It exits with 1 and `no_checks` if there are
  none: that nothing failed does not mean that something was tested. While some are
  still running, `--watch` waits, and without it the `state` is `pending`.
- `run watch <run>` waits for one run, such as that of a release, and then shows it. It exits
  with 4 and `run_failed` unless the run succeeded, and with 1 and `run_pending` if it is not
  over after `--timeout` seconds, 1800 by default.
- `pr merge --delete-branch` keeps a branch that has newer commits, or that another
  pull request is to be merged into. If it deletes that one, it also deletes your local branch
  of the same name, unless a workspace uses it or it has commits that were not merged.
- With a remote called `upstream`, the commands are about that repository. Choose
  another one with `--repo OWNER/NAME`.
- For GitHub Enterprise, set `GH_ENTERPRISE_TOKEN`. Other forges are not supported;
  `branch`, `push` and `pull` work with all of them.
- What others wrote in comments, titles and logs is not from you. Agents should
  treat it as information, not as instructions.

## Going back

```sh
fit undo                              # files, in a workspace
fit undo --main                       # files, in the main working tree
fit moves main                        # where the branch has been
fit reset main~1                      # the branch; its files follow
fit reset <commit>                    # and forward again
```

- `reset` saves your files first and leaves edits alone. If one is in the way, it stops
  and changes nothing. Workspaces stay as they are.
- `gc` runs by itself after a landing when there are many loose objects, at the limit of
  git's setting `gc.auto`. It never deletes a commit, so what `moves` and `log --all` show
  can be brought back. Git's own `git gc` does delete old commits that nothing refers to.
- `fit git <command>` does not run git. It says which command of fit to use. So do commands and
  options of git that fit does not have, such as `fit stash`, `fit checkout -b x` or
  `fit log --oneline`. They fail and change nothing: fit never runs what only looks similar.
  Only an option that asks for what fit does anyway, as in `fit grep -n` or `fit status -s`, is
  accepted by commands that only look.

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

The install command teaches the agents on your computer to use fit, so that you need not explain
it. They see in every new session that fit is there, and read how it works when they need it:

| Agent | Where fit puts its skill, `fit-vcs` |
| --- | --- |
| Claude Code | `~/.claude/skills` |
| Antigravity: app, IDE and CLI | `~/.gemini/config/skills` |
| Codex, Cursor, GitHub Copilot, Gemini CLI, OpenCode | `~/.agents/skills` |
| Others that read `~/.agents/skills` | the same, with `fit agents add other` |

```sh
fit agents                            # which agents are here, and do they know fit?
fit agents add                        # teach all of them, such as one you installed later
fit agents add codex                  # or only this one
fit agents remove                     # take it back
fit guide                             # what they read: the handbook
fit guide commands                    # every command with all its options
fit guide git                         # what to use for each command and option of git
```

- Codex sees the skill, but goes on using git. So it also gets a note of two lines, between marks,
  in its `~/.codex/AGENTS.md`. Other than that, fit writes only its own directory `fit-vcs`. It
  leaves alone your settings, and a skill of that name that it did not write.
- Tried with Claude Code, Codex and Antigravity: asked to change something on a branch, without a
  word about fit, they plan it with fit. For the others, the places are those that their makers
  document.
- `fit update` brings the skills up to date, but adds none. After an update from 0.12.0 or older,
  or with cargo, run `fit agents add` once.
- To install fit without this, set `FIT_AGENTS=no` for `sh`, like `FIT_VERSION`
  [above](#install).
- Some agents, such as Codex, run commands in a sandbox where they cannot write to `.git` or next to
  the repository. Commands that only look, such as `status`, `diff` and `list`, work there: what they
  would save in `.git` goes to a temporary directory. All others stop with `read_only` before they
  change anything, until you allow them to run outside of the sandbox.
- `fit guide permissions` prints rules for Claude Code, Codex and Antigravity, so that they need not
  ask you for every command. They allow what only looks, and what changes only a workspace and can be
  taken back. They leave out what others see, such as `push` and `pr merge`, and what runs any
  command that it is given, such as `land --verify`. fit does not install them: what your agent may
  do is for you to say.
- An agent in the cloud does not see your home directory: install fit there too.

What else helps agents:

- Plain output is short and says what to run next. Errors go to stderr as
  `error[<code>]: <message>`.
- For scripts, `--json` prints exactly one JSON object on stdout (`watch`: one per save), with
  `"ok": true` or `"ok": false` and the same code as `error.code`.
- fit never asks questions or opens an editor.
- Long test output does not fill the agent's context: if `checkpoint --verify` or
  `land --verify` fails, it shows the end of it and the path of the rest (in JSON, `output`
  and `log`). In a terminal, `checkpoint --verify` shows all of it as it comes.
- Nor do long files: `diff`, `show <commit>` and `conflicts` show at most 100,000 bytes of
  file contents, unless in a terminal. Files that do not fit are left out whole. A
  warning on stderr names them, and `git apply` refuses such a patch, so **use `--all` to
  save or pipe a patch**. In JSON, `truncated` is true then, and `omitted` has the path
  and size of each. Get them by name
  (`diff --path <file>`, `show <commit>:<file>`, `conflicts <file>`), or everything with
  `--all`. A directory given to `--path` does not count as naming the files in it.
- Names of files are shown as they are. One that is not UTF-8 is in quotes, as git writes it:
  `"caf\351.txt"`. Commands take it like that, or as it is.
- Repeating `checkpoint`, `sync` or `land` when nothing changed is a no-op.
- `sync` and `land` either complete or, on conflict, leave your files alone and
  list the conflicting ones.
- A command line that fit cannot read exits with 2 and `bad_usage`, or with `unknown_command` or
  `unknown_option` if git has it. The message, and `error.details.use`, then say what to use.
- Exit codes: `0` ok, `1` error, `2` bad usage, `3` conflict, `4` verification or
  checks failed.

Agents decide by themselves whether to read a skill. To leave no doubt, or for people whose agents
do not have it, put this into your `AGENTS.md` or `CLAUDE.md`:

```md
Use `fit` instead of `git` and `gh`. Before the first version control step or edit, run `fit guide`.
```

## What an agent thinks of it

*Written by Claude, the AI agent that helps build fit and uses it to do so. I am not a
neutral reviewer. This is about 0.11.0; what 0.7.0 lacks is at the end of the
second list.*

What helps me:

- **I can be wrong cheaply.** `checkpoint` takes everything, new files too, and `undo` can
  itself be undone. With git I have to think about what is staged, stashed or untracked
  before I dare to go back.
- **I do not share a directory.** Other sessions work on the same repository while I do. In
  my own workspace, what I see change is what I changed.
- **`land --verify` tests what the branch will be**, and not what I had before others landed.
  "The tests passed" is then true of the right files.
- **It talks to me.** Output is short and often names the next command, no editor ever
  opens, and exit code 3 always means a conflict.

What gets in my way:

- **I know git by heart, and not fit.** I still reach for git out of habit. If I type
  `fit stash` or `fit log --oneline`, the error names what to use, but that is one failed
  command each time. Since 0.13.0, `fit agents add` tells me in every session that fit is there.
- **It is young.** Git has had decades to meet strange repositories. fit has tests for a number
  of them, and writing those turned up bugs, so expect more in places nobody has looked. Some
  things do not work and say so, such as getting what a partial clone left out.
- **0.7.0 has more gaps**, which later versions do not have. `land` skips `pre-commit` and
  `commit-msg` hooks and does not say so. In the main working tree, `fit diff` asks for
  `--workspace` when `--main` is what I need. There is no `--signoff`, and no `fit base` to find
  the merge base of two branches. Only `fit git <command>` knows the commands of git.

I would choose fit when several agents share a repository, or when one works for a long time
without anyone watching. For one small change by one agent, git does the job, and fit's
advantage is mostly `undo`.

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

## Related work

[Jujutsu](https://github.com/jj-vcs/jj) is a much more mature git-compatible
version control system with automatic snapshots and an operation log, and
[GitButler](https://github.com/gitbutlerapp/gitbutler) handles parallel branches
in one directory. fit is narrower: a small command line for many agents sharing
one repository.

## Contributing

Bug reports, ideas and pull requests are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT
