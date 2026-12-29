# Replay

20 small tasks that need version control, such as "bring back a file that was deleted some time
ago" or "land only the part that is finished". They tell whether a change to fit makes it easier
for agents, or only looks like it.

```sh
replay/replay.py check                                    # do the tasks make sense? No AI, no cost
replay/replay.py run --json before.json --agent replay/claude.sh
# ... change fit, build it ...
replay/replay.py run --json after.json --fit target/release/fit --agent replay/claude.sh
replay/replay.py compare before.json after.json
```

**`run` starts an agent for every task, which costs what 20 short sessions of it cost.** Agents
differ from run to run, so use `--repeat 3` or more before you believe a small difference. Any
agent will do that takes its task from `$PROMPT` and can run commands. It works in a throwaway
repository, but `run` does not lock it in there: that is up to the command that you name.

[`claude.sh`](claude.sh) does it for Claude Code on macOS. The agent may run any command, but the
system lets these commands write only to the throwaway repository, without a network, and `git`
only answers that it should use fit. Do not replace this with a list of allowed commands: Claude
Code refuses loops and `$(...)` whatever is on the list, and tasks then fail for reasons that are
not fit's. Results are only comparable if the agent, its model and its permissions are the same.

On a busy computer, use `--jobs 1`, and `--only <task>` for a few of the tasks.

## With git instead

```sh
replay/replay.py run --with git --json git.json --agent replay/claude.sh
replay/replay.py run --json fit.json --agent replay/claude.sh
replay/replay.py compare git.json fit.json
```

This has the same agent do the same tasks with git, and `compare` then shows both next to each other:
what was done, commands, errors, time, and turns and dollars if the agent reports them.

- A workspace is a git worktree with a branch of its own, and a checkpoint is a commit there. The
  agent is told so, and has no fit. With fit, it has no git.
- What is asked and what counts as done are the same. `claim` and `land-two` are left out: git has
  nothing like the first, and the second counts commits in a way that an ordinary merge does not meet.
- Failed commands are those that end with an error, as with `git diff --quiet` if there are changes.
- Models know git from countless examples, and fit only from its help. That is part of what is measured.
  With `GUIDE=1`, `claude.sh` gives the agent what `fit guide` says from the start.

### What came of it

Claude Haiku 5.5 on 2026-12-29, with fit 0.16.1. Each of the 18 tasks was done three times with each:

| | Done | Turns for each | Dollars for all |
| --- | ---: | ---: | ---: |
| git | 52 of 54 | 4.6 | 0.10 |
| fit, known only from its help | 54 of 54 | 7.2 | 0.17 |
| fit, with its guide from the start | 54 of 54 | 6.1 | 0.12 |

**Agents need more turns with fit.** About half of the difference is gone if they know the guide. Two
of 54 is too few to say that git gets less done: both times, the agent left work uncommitted that was
to be on main. The most frequent error with fit was `fit log` with a branch or an option of `git log`.
Times are left out, as the computer was busy with other things. One small model and small tasks say
nothing about larger ones, or about several agents at once, which fit is made for.

## How it judges

- A task is done if the repository is in the right state afterwards. How it got there does not
  matter. The state is looked at with git, not with fit, wherever git can see it.
- `check` runs in CI, with fit and with git. It does every task with the solution that comes with it, and makes sure that
  the task does not count as done before that.
- Commands and errors are counted from [what fit remembers](../docs/guide.md#what-fit-remembers), so
  a fit that keeps no such record shows none.
- 6 of the 20 tasks are **held back**: of these, `run` and `compare` only show the sum. A change
  that helps the others but not these is tuned to the tasks, and `compare` calls it "not clear".
  If any task is done less often than before, it says "worse", whatever else got better.

## Adding a task

Best take one from something that really went wrong. A task is a file in `tasks`:

- The first line is `# shown` or `# held back`. The other lines at the top are what the agent is
  told: two people who read them should agree on what counts as done.
- `setup` builds the situation, `solve` is one way to do it, and `check` succeeds only if it is
  done. `replay.py` has the helpers that they use.

Whoever changes fit to do better here should not change the tasks at the same time: that makes the
numbers before and after say nothing.
