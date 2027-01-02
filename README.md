# fit

<p align="center">
  <img src="docs/cover.jpg" width="320" alt="fit. Version control for coding agents.">
</p>

**Run several coding agents on one repository, and land their work without rebase races.**

Each agent gets its own workspace. When they finish at the same time, `fit land` tests their changes
together and puts each on your branch as one clean commit. If one breaks the tests, only that one is
refused. No server is needed, and it is still a normal git repository: your remote, CI and pull
requests work as before.

![Five agents run fit land at the same moment. Four changes land on main, and the one that broke the tests is refused.](docs/demo.svg)

These are real commands and their output, at the speed they ran on a busy laptop:
[`docs/demo.py`](docs/demo.py) records them.

> **Status: early.** The commands and JSON output may change before 1.0.

## Why not just git worktrees?

Worktrees keep agents apart while they work, and fit uses them too. The trouble starts when the
agents finish. Each one rebases and tests, finds that main has moved, and starts again. Or they
skip that, and two changes that each passed break main together.

20 agents landing at the same moment, with unit tests that keep a core busy for about a second:

| | Time | Test runs |
| --- | ---: | ---: |
| git: rebase, test, retry if main moved | 91.8 s | 206 |
| git: one at a time under a lock | 22.9 s | 20 |
| Jujutsu: one at a time under a lock | 24.3 s | 20 |
| `fit land --verify` | 2.6 s | 2 |

These are medians of five Linux machines with fit 0.16.1. The agents are scripts, and the tests are
short. The more changes fail their tests, the smaller the gain: with 2 of 20 failing, fit took 13.6 s,
and git under a lock 27.6 s.
[How this was measured, and the raw data](bench/README.md).

**When you do not need fit:** for one agent making one small change, git does the job.

## Single commands are quick too

In a repository with 10,000 files, on Linux:

| | git | Jujutsu | fit |
| --- | ---: | ---: | ---: |
| Make a branch and a working tree | 269 ms | - | **96 ms** |
| Search in all files | 52 ms | - | **26 ms** |
| Save one changed file | 30 ms | 72 ms | **11 ms** |
| Status, one file changed | 14 ms | 52 ms | **8 ms** |
| Diff, one file changed | 8.8 ms | 50 ms | **8.4 ms** |
| List the files | 2.8 ms | 71 ms | **2.5 ms** |

These are medians of three machines, measured shortly before 0.17.0. `fit diff` and `fit files` also look
for new files, which git's do not. fit writes a working tree on all cores. Git uses one unless
`checkout.workers` is set, and took 145 ms with all of them, where fit took 98 ms.
[All steps, also on macOS, and the raw data](bench/README.md#everyday-steps).

## Install

On macOS and Linux:

```sh
curl -fsSL https://github.com/akacolf/fit/releases/latest/download/install.sh | sh
```

On Windows 10 or newer, in PowerShell:

```powershell
irm https://github.com/akacolf/fit/releases/latest/download/install.ps1 | iex
```

With Homebrew: `brew install akacolf/fit/fit`. There are also
[packages for winget, Scoop, Debian, Fedora and cargo](docs/install.md#other-ways).

The two install commands also teach the coding agents on your computer to use fit. To try it first
without that, on macOS and Linux:

```sh
curl -fsSL https://github.com/akacolf/fit/releases/latest/download/install.sh | FIT_AGENTS=no sh
```

## Try it alongside git

You need not give up git, and nothing has to be converted. In a repository with at least one commit,
make a workspace for each agent:

```sh
fit spawn login
fit spawn search
```

Start an agent in each, in `../<repo>.fit/login` and `../<repo>.fit/search`, and tell it:

```text
Work only in this directory, and use git as usual. When you are done, do not merge or push. Run
fit land -m "<what you did>" --verify "<test command>"
```

Each change is then one tested commit on the branch you were on. Look at it with `git log`, and push
it as always. The tests run in a clean checkout: if yours need installed packages, use a test command
such as `npm ci && npm test`, or see [`--warm`](docs/guide.md#landing-without-breaking-the-branch).

### Back out

```sh
fit drop login                        # remove the workspace; do this for each
fit agents remove                     # take back what agents were taught
rm ~/.local/bin/fit                   # or: brew uninstall fit
```

What landed stays, as ordinary commits. `fit drop` keeps a copy of unfinished work, and deletes
git-ignored directories such as `node_modules`. What fit remembers is in `.git/fit` and under
`refs/fit/`, and git works the same with or without it.

## Go further

Once agents know fit, they can use it for everything:

```sh
fit start login                       # a branch and a workspace
fit checkpoint -m "form works"        # save every file, also new ones
fit undo                              # go back one state; reversible
fit overlaps                          # who else is changing these files?
fit claim "issue 12"                  # so that no two agents do the same task
fit deliver -m "Add login form" --verify "npm test"   # land, push, open the pull request, wait for CI
```

To let your agent do all of it, paste this to Claude Code, Codex, Cursor or any other that can run
commands:

```text
Run `fit guide`, and from now on use fit instead of git and gh in this repository.
```

## Documentation

- [Installing](docs/install.md): Windows, packages and updates
- [Commands](docs/commands.md): all of them, in one table
- [Guide](docs/guide.md): landing, conflicts, ports and setup, big repositories, GitHub, getting work back
- [fit and your agents](docs/agents.md): which agents know fit, permissions, JSON output and exit codes
- [How fit works](docs/how-it-works.md): what it stores, and its limits
- [Benchmarks](bench/README.md): also where fit is slower

## Related work

[Jujutsu](https://github.com/jj-vcs/jj) is a much more mature git-compatible
version control system with automatic snapshots and an operation log, and
[GitButler](https://github.com/gitbutlerapp/gitbutler) handles parallel branches
in one directory. fit is narrower: a small command line for many agents sharing
one repository.

## Contributing

Bug reports, ideas and pull requests are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md). If you
tried fit and went back to git, [say why](https://github.com/akacolf/fit/issues): that helps most.

## License

MIT
