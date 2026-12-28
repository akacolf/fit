# Replay

20 small tasks that need version control, such as "bring back a file that was deleted some time
ago" or "land only the part that is finished". They tell whether a change to fit makes it easier
for agents, or only looks like it.

```sh
replay/replay.py check                                    # do the tasks make sense? No AI, no cost
replay/replay.py run --json before.json --agent 'claude -p "$PROMPT" --permission-mode acceptEdits --allowedTools "Bash(fit:*)"'
# ... change fit, build it ...
replay/replay.py run --json after.json --fit target/release/fit --agent '...'
replay/replay.py compare before.json after.json
```

**`run` starts an agent for every task, which costs what 20 short sessions of it cost.** Agents
differ from run to run, so use `--repeat 3` or more before you believe a small difference. Any
agent will do that takes its task from `$PROMPT` and can run commands. It works in a throwaway
repository, but it is not locked in there: give it no more permissions than it needs.

## How it judges

- A task is done if the repository is in the right state afterwards. How it got there does not
  matter. The state is looked at with git, not with fit, wherever git can see it.
- `check` runs in CI. It does every task with the solution that comes with it, and makes sure that
  the task does not count as done before that.
- Commands and errors are counted from [what fit remembers](../README.md#what-fit-remembers), so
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
