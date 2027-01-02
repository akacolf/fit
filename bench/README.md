# Benchmarks

```sh
cargo build --release
bench/bench.py land --agents 1 5 20    # throughput and test runs
bench/bench.py land --suite compute    # the same, with tests that keep a core busy
bench/bench.py break                   # does the branch ever break?
bench/bench.py lose                    # what survives a wiped working tree?
bench/bench.py kill                    # what survives kill -9 during a landing?
bench/bench.py scale --files 20000     # how long do commands take in a big repository?
bench/bench.py everyday --files 10000  # the same everyday steps, with git, jj and fit
bench/bench.py agents --files 10000    # everyday steps by many agents at the same moment
bench/bench.py space --files 5000      # what another working tree takes, also of the disk
```

This needs Python 3 and git. Jujutsu is included if `jj` is installed, or with
`--jj <path>`. The agents are scripts, not AI, so runs are cheap and repeatable.

"Landing at once" was measured with fit 0.16.1 on GitHub's runners. The sections "Breaking
the branch", "Losing work" and "Being killed" are older: fit 0.3.0-dev, git 2.50.1, jj 0.48.0,
on an old dual-core Mac where starting a process takes about 80 ms, with `break` a single run.

## Landing at once

All agents finish at the same moment. The repository has 200 files. The released fit 0.16.1,
git 2.56.1 and jj 0.48.0, on 2026-12-29. Five fresh machines for each column and table; on each, all
strategies ran one after another. Shown are medians, with the least and the most in brackets.

### Tests that compute

20 unit tests that parse, sort, compress and hash (`--suite compute`). Alone they take about a second.
Runs next to each other compete for the cores, so trying again costs the others time too:

| Strategy | Agents | Linux | Test runs | macOS | Test runs |
| --- | ---: | ---: | ---: | ---: | ---: |
| git: rebase, test, retry if main moved | 1 | 1.1 s (1.0-1.5) | 1 | 1.9 s (1.3-2.2) | 1 |
| git: one at a time under a lock | 1 | 1.1 s (1.0-1.4) | 1 | 1.6 s (1.2-2.0) | 1 |
| jj: one at a time under a lock | 1 | 1.2 s (1.0-1.4) | 1 | 1.9 s (1.1-2.3) | 1 |
| **fit land --verify** | 1 | 1.2 s (1.1-1.5) | 1 | 1.9 s (1.3-2.3) | 1 |
| git: rebase, test, retry if main moved | 20 | 91.8 s (73.2-123.0) | 206 (195-210) | 127.0 s (95.4-140.7) | 210 |
| git: one at a time under a lock | 20 | 22.9 s (19.9-28.1) | 20 | 32.8 s (27.2-38.8) | 20 |
| jj: one at a time under a lock | 20 | 24.3 s (20.5-29.1) | 20 | 30.7 s (25.2-43.3) | 20 |
| **fit land --verify** | 20 | 2.6 s (2.2-3.1) | 2 | 4.3 s (3.0-5.2) | 2 |

With 2 of 20 changes failing the tests. Every strategy landed the other 18:

| Strategy | Agents | Linux | Test runs | macOS | Test runs |
| --- | ---: | ---: | ---: | ---: | ---: |
| git: rebase, test, retry if main moved | 20 | 98.3 s (74.1-102.0) | 173 (166-173) | 93.3 s (91.9-104.3) | 173 |
| git: one at a time under a lock | 20 | 27.6 s (22.3-28.3) | 20 | 30.4 s (27.8-35.7) | 20 |
| jj: one at a time under a lock | 20 | 28.6 s (23.2-29.9) | 20 | 31.6 s (28.2-37.9) | 20 |
| **fit land --verify** | 20 | 13.6 s (12.5-20.4) | 11 (9-14) | 17.9 s (11.9-21.9) | 9 (7-13) |

### Tests that wait

A test suite that sleeps for one second, so parallel test runs do not slow each other down,
which favours the retry strategy:

| Strategy | Agents | Linux | Test runs | macOS | Test runs |
| --- | ---: | ---: | ---: | ---: | ---: |
| git: rebase, test, retry if main moved | 1 | 1.0 s (1.0-1.0) | 1 | 1.1 s (1.1-1.2) | 1 |
| git: one at a time under a lock | 1 | 1.0 s (1.0-1.2) | 1 | 1.2 s (1.1-1.2) | 1 |
| jj: one at a time under a lock | 1 | 1.0 s (1.0-1.1) | 1 | 1.1 s (1.1-1.1) | 1 |
| **fit land --verify** | 1 | 1.1 s (1.1-1.1) | 1 | 1.3 s (1.2-1.3) | 1 |
| git: rebase, test, retry if main moved | 20 | 20.7 s (20.4-20.8) | 210 | 25.6 s (25.3-28.0) | 210 (203-210) |
| git: one at a time under a lock | 20 | 20.8 s (20.3-21.1) | 20 | 23.7 s (23.1-24.3) | 20 |
| jj: one at a time under a lock | 20 | 21.5 s (20.9-21.6) | 20 | 25.5 s (24.9-27.1) | 20 |
| **fit land --verify** | 20 | 2.3 s (2.2-2.4) | 2 | 3.5 s (3.1-3.7) | 2 |

With 2 of 20 changes failing:

| Strategy | Agents | Linux | Test runs | macOS | Test runs |
| --- | ---: | ---: | ---: | ---: | ---: |
| git: rebase, test, retry if main moved | 20 | 18.7 s (18.4-19.0) | 173 | 23.5 s (22.8-23.9) | 173 (166-173) |
| git: one at a time under a lock | 20 | 20.6 s (20.3-21.0) | 20 | 23.7 s (22.9-24.7) | 20 |
| jj: one at a time under a lock | 20 | 21.5 s (20.9-23.9) | 20 | 24.8 s (23.4-25.7) | 20 |
| **fit land --verify** | 20 | 14.0 s (9.7-16.2) | 12 (9-15) | 15.9 s (12.5-16.6) | 13 (9-13) |

Release 0.9.0 gave about the same with this suite: 2.3 s on Linux with none failing, and 13.0 s with 2.

### Check it yourself

The numbers come from these public runs, [with tests that compute](https://github.com/akacolf/fit/actions/runs/52554627224)
and [with tests that wait](https://github.com/akacolf/fit/actions/runs/52554618699). Every
measurement is in [`results/0.16.1`](results/0.16.1), with the versions and the checksum of the
`fit` binary, and those of 0.9.0 are in [`results/0.9.0`](results/0.9.0). This recomputes the medians:

```sh
bench/bench.py summary bench/results/0.16.1/*.json
```

To measure again, start the workflow `bench.yml` with `what` set to `land`, in a fork if you
like. Linux is `ubuntu-latest` with 4 CPUs, macOS is `macos-latest` with 3. The macOS runners
reported a load average above 80 when the benchmark started, the Linux ones 2.3 at most, so
trust the Linux columns more.

**What this does not show:** the agents are scripts, both test suites are short and need no
build or installed packages, and merge queues such as GitHub's, which can also test changes together, were not measured.

**Where fit is slower:** a single agent, in these tables by 0.1 to 0.2 seconds. Most of that was not
the clean checkout for the tests: fit looked only ten times a second whether they were over. After
0.17.5 it is told at once. On Linux, a landing then took 32 to 36 ms besides the tests, and git, which
tests in the agent's own directory, 14 to 15 ms, whether the tests took 0, 0.3 or 1 second (medians of
10 or 20 landings in [this run](https://github.com/akacolf/fit/actions/runs/52795034693), with `what` set
to `profile` and `only` to `land`).

Every failing change also costs extra runs, so the more changes fail, the smaller the gain. Testing in
bigger groups after a culprit was tried and left out: a simulation of 19 waiting changes saved about half a
run, and [five landings of 20 on each system](https://github.com/akacolf/fit/actions/runs/52795873804) showed
no gain. If tests can run side by side, `--jobs 4` helps more.

## Everyday steps

One agent does the same steps with git, Jujutsu and fit, in turns, in a repository with 10,000 files:
fit 0.18.2, git 2.56.1 and jj 0.48.0, on 2027-01-02. Medians of three fresh machines each. Every step ran 9
times on each with each tool, `clone` and `branch and working tree` 5 times. `-` means that the step was not
measured with that tool. First come the steps at which fit does worst against the faster of the others:

| Step | Linux, git | Linux, jj | Linux, fit | macOS, git | macOS, jj | macOS, fit | fit is behind on |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| diff of 2 commits, 50 files | 6.4 ms | 45 ms | 14 ms | 15 ms | 53 ms | 23 ms | 6 of 6 |
| switch branch, 50 files differ | 24 ms | 67 ms | 50 ms | 52 ms | 92 ms | 78 ms | 6 of 6 |
| clone | 412 ms | 942 ms | 568 ms | 1867 ms | 2687 ms | 1463 ms | 3 of 6 |
| status, 10 renamed files | 20 ms | 60 ms | 20 ms | 37 ms | 82 ms | 40 ms | 6 of 6 |
| undo a save of 10 files | 28 ms | 62 ms | 31 ms | 40 ms | 64 ms | 47 ms | 6 of 6 |
| who changed a line, 1000 commits | 29 ms | 155 ms | 32 ms | 59 ms | 193 ms | 56 ms | 3 of 6 |
| merge 2 branches, 20 files each | 47 ms | 68 ms | 49 ms | 73 ms | 73 ms | 65 ms | 3 of 6 |
| diff, 1 file changed | 9.5 ms | 53 ms | 9.1 ms | 21 ms | 60 ms | 19 ms | 1 of 6 |
| status, 10 new files | 16 ms | 58 ms | 14 ms | 29 ms | 78 ms | 27 ms | 0 of 6 |
| history, 20 commits | 2.7 ms | 38 ms | 2.4 ms | 16 ms | 56 ms | 12 ms | 1 of 6 |
| list the files | 3.4 ms | 79 ms | 2.7 ms | 14 ms | 80 ms | 11 ms | 1 of 6 |
| status, 10 deleted files | 19 ms | 60 ms | 14 ms | 37 ms | 82 ms | 27 ms | 0 of 6 |
| pull 1 commit | 62 ms | 137 ms | 46 ms | 137 ms | 208 ms | 67 ms | 0 of 6 |
| save 50 changed files | 52 ms | 89 ms | 37 ms | 103 ms | 130 ms | 80 ms | 0 of 6 |
| fetch 1 commit | 34 ms | 76 ms | 23 ms | 86 ms | 134 ms | 37 ms | 0 of 6 |
| status, 1 file changed | 16 ms | 57 ms | 8.8 ms | 32 ms | 66 ms | 17 ms | 0 of 6 |
| status, nothing changed | 15 ms | 36 ms | 8.2 ms | 42 ms | 54 ms | 25 ms | 0 of 6 |
| save 10 renamed files | 37 ms | 78 ms | 21 ms | 62 ms | 78 ms | 36 ms | 0 of 6 |
| status of the main tree | 14 ms | - | 6.9 ms | 28 ms | - | 19 ms | 0 of 6 |
| save 10 new files | 37 ms | 76 ms | 20 ms | 76 ms | 94 ms | 36 ms | 0 of 6 |
| push 1 commit | 31 ms | 73 ms | 16 ms | 99 ms | 154 ms | 27 ms | 0 of 6 |
| save 10 deleted files | 36 ms | 76 ms | 18 ms | 75 ms | 92 ms | 35 ms | 0 of 6 |
| search in all files | 64 ms | - | 29 ms | 231 ms | - | 105 ms | 0 of 6 |
| save 1 changed file | 33 ms | 73 ms | 12 ms | 56 ms | 77 ms | 22 ms | 0 of 6 |
| branch and working tree | 349 ms | - | 116 ms | 1081 ms | - | 320 ms | 0 of 6 |

**Where fit is slower:** at the first six steps. Git is faster on all six machines at four of them: the diff of
two commits, switching branches, `status` with renamed files, and undo. `clone` and finding who changed a line are
slower on Linux only, and merging is about level.

**100,000 files**, on three Linux machines, and still with fit 0.17.5, on 2026-12-30. Here fit was also slower at
`pull`, `push` and `fetch`, at merging, and at `status` with new or deleted files:

| Step | git | jj | fit | fit is behind on |
| --- | ---: | ---: | ---: | ---: |
| who changed a line, 1000 commits | 48 ms | 297 ms | 166 ms | 3 of 3 |
| clone | 3711 ms | 8211 ms | 8982 ms | 3 of 3 |
| diff of 2 commits, 50 files | 7.0 ms | 169 ms | 15 ms | 3 of 3 |
| switch branch, 50 files differ | 127 ms | 332 ms | 243 ms | 3 of 3 |
| status, 10 new files | 133 ms | 288 ms | 211 ms | 3 of 3 |
| status, 10 renamed files | 161 ms | 294 ms | 212 ms | 3 of 3 |
| status, 10 deleted files | 163 ms | 281 ms | 212 ms | 3 of 3 |
| merge 2 branches, 20 files each | 347 ms | 338 ms | 388 ms | 3 of 3 |
| pull 1 commit | 219 ms | 570 ms | 241 ms | 3 of 3 |
| push 1 commit | 71 ms | 247 ms | 74 ms | 3 of 3 |
| fetch 1 commit | 79 ms | 245 ms | 84 ms | 3 of 3 |
| undo a save of 10 files | 252 ms | 325 ms | 255 ms | 1 of 3 |
| diff, 1 file changed | 66 ms | 270 ms | 61 ms | 0 of 3 |
| history, 20 commits | 2.8 ms | 168 ms | 2.5 ms | 0 of 3 |
| save 10 renamed files | 262 ms | 418 ms | 210 ms | 0 of 3 |
| save 10 new files | 264 ms | 416 ms | 210 ms | 0 of 3 |
| save 10 deleted files | 267 ms | 413 ms | 209 ms | 0 of 3 |
| list the files | 19 ms | 630 ms | 11 ms | 0 of 3 |
| status, 1 file changed | 129 ms | 272 ms | 60 ms | 0 of 3 |
| status of the main tree | 128 ms | - | 59 ms | 0 of 3 |
| status, nothing changed | 128 ms | 156 ms | 58 ms | 0 of 3 |
| search in all files | 647 ms | - | 269 ms | 0 of 3 |
| branch and working tree | 3425 ms | - | 1146 ms | 0 of 3 |
| save 50 changed files | 276 ms | 417 ms | 97 ms | 0 of 3 |
| save 1 changed file | 260 ms | 410 ms | 77 ms | 0 of 3 |

How each tool does a step is in `WAYS` in [`bench.py`](bench.py). All run with their defaults: no file
system monitor, and git writes files with one thread. What to know to judge the numbers:

- After each run of the steps with a remote, with other branches, or with new, deleted or renamed files, git
  checks that the tool did its work. The others are checked once at the end, or not at all if they only look.
- The remote is a bare repository on the same disk, so this shows what the tools themselves take, and nothing
  about a network. From such a remote, git makes hard links instead of copying the history.
- `jj abandon @-` stands for undo, as `jj undo` would leave the edits in the files. `jj new` stands for switch
  and merge; it does not move a bookmark, which `git merge` and `fit merge` do with a branch.
- To find who changed a line, jj has to go through the whole file, as it cannot be asked for one line.
- `fit diff` also finds new files, and `fit files` lists them; `git diff` and `git ls-files` do not.
- Searching gains the most if the pattern has some text that every match must contain, as
  `value 77$` has here. One like `[a-z]+` was as slow as git before.
- To make a workspace, fit clones the files on macOS. On Linux it writes them on all cores. In
  [an earlier run](https://github.com/akacolf/fit/actions/runs/52609266948) on Linux, git took 266 ms, git
  on all cores (`checkout.workers=0`) 145 ms, and fit 98 ms.
- The macOS runners had a load of 15 to 29 when they started, the Linux ones of 2: trust Linux more.

The numbers come from the public runs with [10,000](https://github.com/akacolf/fit/actions/runs/53274014733) and
[100,000 files](https://github.com/akacolf/fit/actions/runs/52795499498). Every measurement is in
[`results/0.18.2`](results/0.18.2) and, for the large repository, [`results/0.17.5`](results/0.17.5), also of
CPU time. Those of 0.16.1 are in [`results/everyday`](results/everyday).
This recomputes the medians, with the worst ratio first:

```sh
bench/bench.py summary bench/results/0.18.2/everyday-*.json bench/results/0.17.5/everyday-100000-*.json
```

To measure again, start the workflow `bench.yml` with `what` set to `everyday`, and `files` to `100000` for the
large repository. With `profile`, it shows in which functions the time goes.

## Many agents at the same moment

1, 5 or 20 agents start at the same moment in one repository. Each makes a workspace (with git a worktree) and
then, 10 times, edits a file, adds one, asks for the status and saves. fit 0.17.5, git 2.56.1 and jj 0.48.0, on
2026-12-30, medians of three fresh machines each. Afterwards, every save was looked up in the repository: no
tool lost one, and all repositories were sound.

Linux, 10,000 files:

| Agents | Tool | Make all workspaces | All loops | One status | One save | Slowest save |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 1 | git | 0.12 s | 0.74 s | 10 ms | 20 ms | 168 ms |
| 1 | jj | 0.29 s | 1.02 s | 49 ms | 51 ms | 55 ms |
| 1 | fit | 0.08 s | 0.25 s | 16 ms | 7 ms | 15 ms |
| 5 | git | 0.35 s | 1.19 s | 29 ms | 52 ms | 198 ms |
| 5 | jj | 1.38 s | 4.44 s | 161 ms | 266 ms | 430 ms |
| 5 | fit | 0.30 s | 0.71 s | 42 ms | 23 ms | 60 ms |
| 20 | git | 1.93 s | 3.95 s | 110 ms | 210 ms | 475 ms |
| 20 | jj | 5.85 s | 20.36 s | 680 ms | 1246 ms | 2638 ms |
| 20 | fit | 1.45 s | 2.56 s | 173 ms | 71 ms | 154 ms |

macOS, 10,000 files:

| Agents | Tool | Make all workspaces | All loops | One status | One save | Slowest save |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 1 | git | 1.10 s | 1.35 s | 40 ms | 71 ms | 166 ms |
| 1 | jj | 2.34 s | 1.39 s | 72 ms | 58 ms | 84 ms |
| 1 | fit | 0.25 s | 0.70 s | 41 ms | 27 ms | 40 ms |
| 5 | git | 3.48 s | 2.94 s | 90 ms | 169 ms | 388 ms |
| 5 | jj | 11.02 s | 5.51 s | 214 ms | 318 ms | 593 ms |
| 5 | fit | 0.83 s | 1.85 s | 114 ms | 46 ms | 135 ms |
| 20 | git | 15.78 s | 80.16 s | 2481 ms | 4175 ms | 12884 ms |
| 20 | jj | 40.28 s | 85.16 s | 2295 ms | 5004 ms | 13960 ms |
| 20 | fit | 2.82 s | 10.97 s | 389 ms | 69 ms | 2231 ms |

Linux, 100,000 files:

| Agents | Tool | Make all workspaces | All loops | One status | One save | Slowest save |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 1 | git | 2.79 s | 4.30 s | 138 ms | 232 ms | 469 ms |
| 1 | jj | 5.93 s | 6.34 s | 281 ms | 310 ms | 452 ms |
| 1 | fit | 1.30 s | 2.63 s | 172 ms | 60 ms | 220 ms |
| 5 | git | 7.27 s | 12.23 s | 342 ms | 743 ms | 1178 ms |
| 5 | jj | 31.42 s | 37.45 s | 1362 ms | 2057 ms | 3788 ms |
| 5 | fit | 7.40 s | 8.73 s | 575 ms | 225 ms | 420 ms |

**Where fit is slower:** one `status` that sees a new file, for any number of agents on Linux, and for 5 on macOS. With
100,000 files, five agents making their workspaces take as long as with git. For a single workspace fit uses more CPU
time than git on Linux, though less time passes. One `git worktree add` failed in a race with another and was tried
again. The macOS runners were busy when they started, so trust Linux more.

The numbers come from the public runs on [Linux](https://github.com/akacolf/fit/actions/runs/52798222399),
[macOS](https://github.com/akacolf/fit/actions/runs/52795482983) and with
[100,000 files](https://github.com/akacolf/fit/actions/runs/52798234380). The macOS run did not count saves that were
given up yet; `failed_saves` was added to its files as 0 afterwards, as no command failed there. To measure again, start `bench.yml` with
`what` set to `agents`. CPU time and ranges:

```sh
bench/bench.py summary bench/results/0.17.5/agents-*.json
```

## Breaking the branch

Eight agents in four pairs. The two changes of a pair merge without a conflict but
fail the tests together. This is made up to provoke the problem and says nothing
about how often it happens in real projects.

| Strategy | Landed | Broken states of main | Test runs |
| --- | ---: | ---: | ---: |
| git: test the branch, then merge | 8 | 6 of 8 | 8 |
| `fit land` without tests | 8 | 5 of 8 | 0 |
| git: one at a time under a lock | 4 | 0 | 8 |
| jj: one at a time under a lock | 4 | 0 | 8 |
| **fit land --verify** | 4 | **0** | 9 |

Testing under a lock is just as safe as fit. What fit adds is speed.

## Losing work

Someone edits for 4 to 9 seconds and then `git reset --hard` and `git clean -fd`
wipe the working tree. Counted as kept is anything in the object store, reachable
or not. 9 trials each.

| | Median lost | Most lost |
| --- | ---: | ---: |
| git | 6.1 s, everything | 9.3 s |
| jj | 6.1 s, everything | 9.2 s |
| fit watch | 1.9 s | 2.1 s |
| `fit save` before each command | 0 s | 0 s |

jj saves whenever a jj command runs, and none ran here between the edits and the
wipe. It can also save on file changes with Watchman, which was not tested.

## Being killed

Three verified landings are killed with `kill -9` at a random moment and then tried
again. A trial fails if work is missing, a landing is stuck or `git fsck` complains.

16 trials, of which 9 were killed after something had landed: no failures.

## Big repositories

`scale --files 10000`, CPU seconds of fit and all it starts, on GitHub's `ubuntu-latest`
and `macos-latest` runners on 2026-12-27. The median of three runs of the script per
version, in turns on the same machine. Runners differ, so compare only within a system.
The workflow `bench.yml`, started by hand, makes such a comparison.

| Command | Ubuntu, 0.4.0 | Ubuntu, now | macOS, 0.4.0 | macOS, now |
| --- | ---: | ---: | ---: | ---: |
| `git worktree add`, for comparison | 0.55 | 0.55 | 0.93 | 0.95 |
| `fit spawn` | 0.55 | 0.55 | 0.92 | 0.24 |
| `fit save`, no change | 0.05 | 0.05 | 0.05 | 0.04 |
| `fit checkpoint`, one edit | 0.05 | 0.05 | 0.05 | 0.05 |
| `fit land` | 0.10 | 0.11 | 0.12 | 0.13 |
| `git status` after `fit land` | 0.14 | 0.03 | 0.24 | 0.04 |
| `fit sync`, the first | 0.24 | 0.35 | 0.29 | 0.08 |
| `git status` after `fit sync` | 0.15 | 0.03 | 0.23 | 0.04 |
| `fit land --verify`, first | 1.13 | 1.10 | 1.46 | 1.18 |
| `fit land --verify`, later | 0.62 | 0.69 | 0.81 | 1.06 |

- `spawn` and the first `land --verify` clone directories of the main working tree, which
  only works on macOS. On Linux git writes all files, as before. The more files are edited
  or ignored in the main working tree's directories, the less can be cloned.
- Git reads files again that are as new as its index. After a spawn, that can be all of
  them, once. 0.4.0 left this to the next `git status`; now the first `sync` does it, so
  the two belong together. Later syncs take 0.07 on Ubuntu in both versions.
- A later `land --verify` varies a lot. In another comparison, of 11 in a row, the median
  was 0.76 in 0.4.0 and 0.61 now on Ubuntu, and 1.33 and 1.44 on macOS. Less time passed
  on both: 0.71 and 0.49 seconds, and 1.31 and 1.16.
- Not in the table: saves without a change after all files were edited. Each took 0.11 on
  Ubuntu and 0.54 on macOS. Now the first takes 0.06 and 0.26, and later ones 0.03 and
  0.07, as git keeps the trees of the directories in its index.

Saving still looks at every file, so it takes longer the more files there are.

## Not measured

- GitButler, and real agents on real tasks, for example with CooperBench.
- Landing in repositories with more than 200 files, a remote over a network, and the test suites of
  real projects.
