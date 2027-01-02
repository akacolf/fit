# Guide

What fit does, by topic. For a list of all commands, see [Commands](commands.md).

- [Shorter commands](#shorter-commands)
- [A place to run things](#a-place-to-run-things)
- [Sharing out the work](#sharing-out-the-work)
- [Landing without breaking the branch](#landing-without-breaking-the-branch)
- [What fit remembers](#what-fit-remembers)
- [Getting better](#getting-better)
- [Big repositories](#big-repositories)
- [Branches and remotes](#branches-and-remotes)
- [GitHub](#github)
- [Going back](#going-back)
- [Never losing work](#never-losing-work)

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

A workspace is only files: nothing runs for it while nobody works there. On APFS,
Btrfs, XFS and a Dev Drive, its files share their disk space with the main working tree until they
change, and so do those of `--warm`. What takes memory and keeps the cores busy is what agents run in it, so fit holds that back:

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
  let the command install it: `--verify "npm ci && npm test"`. If a test fails and the checkout lacks
  dependencies that the workspace has, such as `node_modules` or `.venv`, the error says so and
  `error.details.missing_dependencies` lists them. `check` does the same.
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
  [fit does](../.github/evolve_guard.py), and look at the pull request.
- **It has to show.** `--review` compares how often the problem came up before with how often it
  did since the merge, for as many commands. Before five more would have been expected, it says
  `too_early`; then `helped`, if it is half of that or less, or `no_help`, with how to take the
  change back. It says `not_counted` if `retro` counts the error as an answer since then. It also counts by kind, so you can see which kinds of changes have earned trust.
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
- `drop --delete-branch` removes a workspace and then its branch, by the same rules as
  `branch --delete` below. If the branch has to stay, the answer says why.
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
| `run` | `list`, `show` with the logs of failed jobs, `watch`, `start` a workflow, `rerun`, `cancel` |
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
- `view`, as in GitHub's `gh`, is another name for `show`, and `fit api -X <method> <path>` works too.
- `pr`, `issue`, `run` and `release` alone are their `list`, and `fit pr 12` is `fit pr show 12`. The
  same goes for `issue` and `run`.
- To look, `api` fills in what a path leaves out: `fit api pulls/12` asks for
  `repos/{owner}/{repo}/pulls/12`. The other methods want the whole path.
- Name a pull request by its number, its URL or its branch.
- `pr merge` only merges the commit that it looked at, so not one that was pushed in
  the same moment. To fix the commit yourself, use `--at`.
- `pr checks` exits with 4 if a check failed, and shows what failed in the log of up to three failed
  jobs of GitHub Actions. Given several, as in `fit pr checks 12 13 --watch`, it waits for all of them
  at once, and shows one log of each. It exits with 1 and `no_checks` if there are
  none: that nothing failed does not mean that something was tested. If that is because the pull
  request conflicts with its base, it exits with 3 and `pr_conflict`, and so does `deliver`. While some are
  still running, `--watch` waits, and without it the `state` is `pending`.
- `run start <workflow>` starts a workflow that has the trigger `workflow_dispatch`, and says which
  run that is: `fit run start bench --branch faster --input what=land`. Name the workflow by its file or
  its name. Without `--branch` it runs on the default branch, and always on what was pushed. With
  `--watch` it then waits like `run watch`.
- `run watch <run>` waits for one run, and then shows it. Instead of its number, name the branch, tag
  or commit that it is of, as in `fit run watch v1.2`: that is the run of its newest commit on GitHub.
  If GitHub has not made it yet, `watch` waits a minute for it, and if there are several, it lists them.
  `run show` takes the same. Without a name, both are about the branch you are on or land on.
- `run show` and `run watch` also list the files that a run made, with the command to get each.
- Whatever waits for GitHub goes on while the network is away, until its `--timeout`. If there is still no
  answer then, the error is `run_pending` or `checks_pending`.
- A request that never reached the server, as its address was not found or nobody was there, is sent again:
  three times within seconds, and for up to 10 minutes while `deliver` pushes, opens and merges. If the
  connection broke later, only what changes nothing is asked again. Over ssh, nothing is.
- `run watch` exits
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

- If `.gitignore` changed and you take that back, what it ignores again stays on disk, such as
  `node_modules` or `.env`. Everything else that was new in that state goes.
- `reset` saves your files first and leaves edits alone. If one is in the way, it stops
  and changes nothing. Workspaces stay as they are.
- If a branch lost commits, by `reset` or because a remote was force-pushed and you followed, they
  do not come back with the next landing: `sync` and `land` only take what a workspace changed
  since its base. They say which commits are gone, in JSON in `rewritten`, which is `null` if none
  are. If two edits of the same lines meet there, `conflicts` and `resolve` work as always.
- Commits that landed from the same workspace are the exception. They are its own work, so they
  stay in it and land again (`"kept": true`). So you can amend what you landed: `fit reset main~1`,
  edit in the workspace, then `fit land` once more. If you do not want them back, take their files
  out with `fit sync`, then `fit restore <files>`.
- To follow a force push: `fit fetch`, then `fit reset origin/main`. `fit pull` would merge both
  sides and keep what the others dropped.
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
