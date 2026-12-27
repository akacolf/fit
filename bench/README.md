# Benchmarks

```sh
cargo build --release
bench/bench.py land --agents 1 5 20    # throughput and test runs
bench/bench.py break                   # does the branch ever break?
bench/bench.py lose                    # what survives a wiped working tree?
bench/bench.py kill                    # what survives kill -9 during a landing?
bench/bench.py scale --files 20000     # how long do commands take in a big repository?
```

This needs Python 3 and git. Jujutsu is included if `jj` is installed, or with
`--jj <path>`. The agents are scripts, not AI, so runs are cheap and repeatable.

Results below: fit 0.3.0-dev, git 2.50.1, jj 0.48.0, on an old dual-core Mac where
starting a process takes about 80 ms. `land` and `break` are single runs. Expect
other times elsewhere; the number of test runs should be much the same.

## Landing at once

All agents finish at the same moment. The repository has 200 files and the test
suite sleeps for one second, so parallel test runs do not slow each other down,
which favours the retry strategy.

| Strategy | Agents | Time | Test runs |
| --- | ---: | ---: | ---: |
| git: rebase, test, retry if main moved | 1 | 2.4 s | 1 |
| git: one at a time under a lock | 1 | 2.4 s | 1 |
| jj: one at a time under a lock | 1 | 1.7 s | 1 |
| **fit land --verify** | 1 | **3.4 s** | 1 |
| git: rebase, test, retry if main moved | 5 | 14.8 s | 15 |
| git: one at a time under a lock | 5 | 11.9 s | 5 |
| jj: one at a time under a lock | 5 | 9.1 s | 5 |
| **fit land --verify** | 5 | **7.5 s** | 2 |
| git: rebase, test, retry if main moved | 20 | 143.3 s | 210 |
| git: one at a time under a lock | 20 | 48.4 s | 20 |
| jj: one at a time under a lock | 20 | 37.2 s | 20 |
| **fit land --verify** | 20 | **17.8 s** | 2 |
| git: one at a time under a lock | 50 | 169.6 s | 50 |
| **fit land --verify** | 50 | **43.3 s** | 2 |

With 2 of 20 changes failing the tests (`--agents 20 --bad 2`):

| Strategy | Landed | Time | Test runs |
| --- | ---: | ---: | ---: |
| git: one at a time under a lock | 18 | 46.8 s | 20 |
| **fit land --verify** | 18 | **36.7 s** | 9 |

**Where fit is slower:** a single agent, because fit makes a clean checkout for the
tests while the others test in the agent's own directory. Every failing change also
costs extra runs, so the more changes fail, the smaller the gain.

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
- Repositories with more than 10,000 files, and real test suites.
