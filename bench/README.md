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

One agent does the same steps with git, Jujutsu and fit, in turns, in a repository with 10,000 files.
fit as of [#127](https://github.com/akacolf/fit/pull/127), after 0.16.1, git 2.56.1 and jj 0.48.0, on
2026-12-29. Medians of three fresh machines each, on which every step ran 9 times with each tool, and the last one
5 times.

| Step | Linux, git | Linux, jj | Linux, fit | macOS, git | macOS, jj | macOS, fit |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| status, nothing changed | 14 ms | 30 ms | 9 ms | 41 ms | 47 ms | 24 ms |
| history, 20 commits | 2.2 ms | 34 ms | 2.2 ms | 12 ms | 49 ms | 11 ms |
| list the files | 2.8 ms | 71 ms | 2.5 ms | 12 ms | 75 ms | 11 ms |
| search in all files | 52 ms | - | 26 ms | 246 ms | - | 132 ms |
| status, 1 file changed | 14 ms | 52 ms | 8 ms | 34 ms | 91 ms | 23 ms |
| diff, 1 file changed | 8.8 ms | 50 ms | 8.4 ms | 27 ms | 92 ms | 24 ms |
| save 1 changed file | 30 ms | 72 ms | 11 ms | 80 ms | 99 ms | 27 ms |
| save 50 changed files | 45 ms | 92 ms | 31 ms | 126 ms | 158 ms | 102 ms |
| status of the main tree | 12 ms | - | 7 ms | 36 ms | - | 20 ms |
| branch and working tree | 269 ms | - | 96 ms | 1133 ms | - | 306 ms |

**On none of the six machines was git faster at any step, but some are close:** on Linux, `history` is level
to 1.12 times as fast, `diff` 1.05 to 1.07 times, and listing the files 1.12 to 1.19 times. Compare the
macOS columns with care: those runners had a load of 17 to 19, the Linux ones of 2.

- fit reads what it noted about the files by itself, and leaves out libgit2 if nothing is new or gone.
- `fit diff` also finds new files, and `fit files` lists them; `git diff` and `git ls-files` do not. For that,
  fit remembers which names a directory had, and reads it again only if its times have changed. This
  starts 1.2 seconds after the last change there, and not on Windows or on file systems of a network.
- `status` and `diff` in a workspace write nothing if little was edited: at most 16 files and 1 MB.
- Searching gains the most if the pattern has some text that every match must contain, as
  `value 77$` has here. One like `[a-z]+` is as slow as before.
- Edits to known files are quick. New and deleted files, sparse checkouts, unfinished merges and
  repositories with SHA-256 still go through libgit2, and were not measured.
- To make a workspace, fit clones the files on macOS. On Linux it writes them on all cores, and builds
  the index meanwhile. Git writes with one thread unless `checkout.workers` is set. In
  [another run](https://github.com/akacolf/fit/actions/runs/52609266948) on Linux, git took 266 ms (263
  to 268 in 9 runs), git on all cores 145 ms (139 to 155), and fit 98 ms (96 to 426). fit varies more, as
  it waits until its own records are on the disk, which git does not. On macOS, git was only measured
  with its defaults.
- Several cores also cost more: on Linux, fit used 207 to 410 ms of CPU time for a workspace, and git 143 to 352 ms.

The numbers come from
[this public run](https://github.com/akacolf/fit/actions/runs/52609277200), and every measurement is in
[`results/everyday`](results/everyday). To measure again, start the workflow `bench.yml` with `what`
set to `everyday`. With `profile`, it shows in which functions the time goes.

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
- Repositories with more than 10,000 files, and the test suites of real projects.
