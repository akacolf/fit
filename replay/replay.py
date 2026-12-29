#!/usr/bin/env python3
"""Can an agent get its version control done with fit, and in how few steps? See README.md.

    replay/replay.py check                    # do the tasks themselves make sense?
    replay/replay.py run --agent '<command>'  # have an agent do them
    replay/replay.py run --with git --agent '<command>'  # the same tasks, with git
    replay/replay.py compare before.json after.json

Needs only Python 3, git and fit. `check` involves no AI and costs nothing.
"""

import argparse
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent

# What every task starts from, and what its functions can use. What came of a task is looked
# at with git, so that a mistake in fit cannot hide itself.
PRELUDE = r"""
set -eu
ws() { echo "$REPO.fit/$1"; }
put() { printf '%s\n' "$2" > "$1"; }
new_commit() { git -C "$REPO" add -A && git -C "$REPO" commit -qm "$1"; }
holds() { test "$(git -C "$REPO" show "$1:$2" 2>/dev/null)" = "$3"; }
lacks() { ! git -C "$REPO" cat-file -e "$1:$2" 2>/dev/null; }
subject() { git -C "$REPO" log -1 --format=%s "$1"; }
commits() { git -C "$REPO" rev-list --count "$1"; }
answer() { tr -d ' \n' < "$REPO/../answer" 2>/dev/null; }
"""
BEGIN = r"""
git init -q -b main "$REPO"
cd "$REPO"
printf '1\n2\n3\n4\n5\n6\n7\n8\n9\n' > a.txt
put b.txt b
new_commit init
"""


# With git, the tasks begin with what someone who has no fit would have: a working tree and a
# branch for each workspace, and commits for its checkpoints.
STAND_IN = r'''#!/bin/sh
set -eu
what=$1; shift
case $what in
  spawn) exec git -C "$REPO" worktree add -q -b "$1" "$REPO.fit/$1" ;;
  checkpoint | land) ;;
  *) echo "the setup of this task needs fit" >&2; exit 1 ;;
esac
at=$PWD message=wip name=
while [ $# -gt 0 ]; do
  case $1 in -w) at="$REPO.fit/$2" name=$2 ;; -m) message=$2 ;; esac
  shift 2
done
git -C "$at" add -A
git -C "$at" commit -qm "$message"
test $what = checkpoint || git -C "$REPO" merge -q --no-edit "$name"
'''
# Notes each command of the agent, and whether it failed.
COUNTING = r'''#!/bin/sh
code=0
"$REAL_GIT" "$@" || code=$?
test -z "${COUNT:-}" || echo "$code" >> "$COUNT"
exit $code
'''
HOW = {
    "fit": "use `fit` for version control instead of git: `fit --help` lists its commands.",
    "git": "use `git` for version control. Workspaces are git worktrees, each on a branch of the "
           "same name: `git worktree list` shows where they are.",
}


class Task:
    def __init__(self, path):
        self.path, self.name = path, path.stem
        head = []
        for line in path.read_text().splitlines():
            if not line.startswith("#"):
                break
            head.append(line[1:].strip())
        self.held = head[0] == "held back"
        self.prompt = " ".join(head[1:])
        self.for_git = "\nsolve_git()" in path.read_text()


class SetupFailed(Exception):
    """Nobody got to do the task, so this says nothing about who would have."""


def tasks():
    return [Task(p) for p in sorted((HERE / "tasks").glob("*.sh"))]


def script(path, text):
    path.write_text(text)
    path.chmod(0o755)


def spent(output):
    """What an agent says it used, if it ends with a line of JSON as Claude Code does."""
    try:
        end = json.loads(output.strip().splitlines()[-1])
        return {"turns": end["num_turns"], "dollars": round(end["total_cost_usd"], 4)}
    except (IndexError, KeyError, TypeError, ValueError):
        return {}


def attempt(task, args, agent, timeout):
    """Do a task in a repository of its own. `agent` is a command, or `solve` for the
    solution that comes with the task."""
    fit, tool = args.fit, args.tool
    with tempfile.TemporaryDirectory(prefix="fit-replay-") as tmp:
        tmp = Path(tmp).resolve()
        (tmp / "bin").mkdir()
        if tool == "fit":
            (tmp / "bin" / "fit").symlink_to(fit)
        else:
            script(tmp / "bin" / "fit", STAND_IN)
            script(tmp / "bin" / "git", COUNTING)
        settings = tmp / "gitconfig"
        settings.write_text(
            "[user]\n\tname = Replay\n\temail = replay@example.com\n"
            "[commit]\n\tgpgsign = false\n[init]\n\tdefaultBranch = main\n"
        )
        repo = tmp / "proj"
        env = {k: v for k, v in os.environ.items() if not k.startswith(("GIT_", "FIT_"))}
        env.update(
            REPO=str(repo), GIT_CONFIG_GLOBAL=str(settings), GIT_CONFIG_NOSYSTEM="1",
            FIT_NO_UPDATE_NOTICE="1",  # which would come up in some runs and not in others
            PATH=f"{tmp / 'bin'}{os.pathsep}{env['PATH']}", TOOL=tool,
            REAL_GIT=shutil.which("git"),
        )

        def sh(script, cwd, limit=60):
            try:
                return subprocess.run(
                    ["sh", "-c", script], cwd=cwd, env=env, text=True, errors="replace",
                    stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT, timeout=limit,
                )
            except subprocess.TimeoutExpired:
                return subprocess.CompletedProcess(script, 124, "took too long")

        def script_of(name, begin=""):
            return f'{PRELUDE}\n. "{task.path}"\n{begin}\n{name}'

        def part(name, cwd):
            return sh(script_of(name), cwd)

        made = sh(script_of("setup", BEGIN), tmp, max(60, timeout))
        if made.returncode:
            raise SetupFailed(f"{task.name}: the setup failed:\n{made.stdout}")
        # Only what the agent does counts.
        record = repo / ".git" / "fit" / "journal.jsonl"
        counted = tmp / "counted"
        early = agent == "solve" and part("check", repo).returncode == 0
        record.unlink(missing_ok=True)
        if tool == "git":
            env["COUNT"] = str(counted)
            script(tmp / "bin" / "fit", "#!/bin/sh\necho 'there is no fit: use git' >&2\nexit 1\n")
        since = time.monotonic()
        if agent == "solve":
            did = part("solve" if tool == "fit" else "solve_git", repo)
        else:
            env["PROMPT"] = (
                f"{task.prompt}\nWork in this repository, and {HOW[tool]}"
            )
            did = sh(agent, repo, timeout)
        took = time.monotonic() - since
        events = []
        if record.exists():
            events = [json.loads(line) for line in record.read_text().splitlines()]
            events = [e for e in events if "test" not in e]
        env.pop("COUNT", None)
        if counted.exists():
            events = [{} if code == "0" else {"error": code} for code in counted.read_text().split()]
        passed = part("check", repo).returncode == 0
        return {
            "task": task.name, "held": task.held, "passed": passed,
            "commands": len(events), "errors": sum("error" in e for e in events),
            "seconds": round(took, 1), "output": did.stdout[-2000:], "early": early,
            **spent(did.stdout),
        }


def total(rows):
    done = [r for r in rows if r["passed"]]
    each = sum(r["commands"] for r in done) / len(done) if done else 0
    errors = sum(r["errors"] for r in rows)
    return f"{len(done)} of {len(rows)} done, {each:.1f} commands for each, {errors} errors"


def show(rows):
    """Of the tasks that are held back only the sum is shown, or one would tune fit to them."""
    for r in rows:
        if not r["held"]:
            mark = "done  " if r["passed"] else "FAILED"
            print(f"{mark} {r['task']:<20} {r['commands']:>3} commands {r['errors']:>3} errors")
    for name, held in (("shown", False), ("held back", True)):
        some = [r for r in rows if r["held"] == held]
        if some:
            print(f"{name}: {total(some)}")


def check(args):
    """Each task has to be possible, and must not count as done if nobody does anything."""
    todo = choose(args)
    with ThreadPoolExecutor(args.jobs) as pool:
        try:
            rows = list(pool.map(lambda t: attempt(t, args, "solve", 60), todo))
        except SetupFailed as e:
            raise SystemExit(str(e)) from None
    for r in rows:
        if r["early"]:
            print(f"{r['task']}: counts as done before anybody did anything")
        if not r["passed"]:
            print(f"{r['task']}: its solution does not work\n{r['output']}")
    show(rows)
    return any(r["early"] or not r["passed"] for r in rows)


def choose(args):
    chosen = [t for t in tasks() if not args.only or t.name in args.only]
    if args.tool == "git":
        chosen = [t for t in chosen if t.for_git]
    if not chosen:
        raise SystemExit("there are no such tasks")
    return chosen


def from_anywhere(agent):
    """The command, with a script named from here named in full: it runs in the repository."""
    first, _, rest = agent.partition(" ")
    if "/" in first and Path(first).is_file():
        first = shlex.quote(str(Path(first).resolve()))
    return f"{first} {rest}".strip()


def run(args):
    todo = [t for t in choose(args) for _ in range(args.repeat)]
    agent = from_anywhere(args.agent)

    def one(task):
        try:
            return attempt(task, args, agent, args.timeout)
        except SetupFailed as e:
            print(e, file=sys.stderr)

    with ThreadPoolExecutor(args.jobs) as pool:
        tried = list(pool.map(one, todo))
    # What the others did was paid for, so it is kept.
    rows = [r for r in tried if r]
    show(rows)
    if args.json:
        Path(args.json).write_text(json.dumps(
            {"agent": args.agent, "tool": args.tool, "rows": rows}, indent=1))
    if len(rows) < len(tried):
        print(f"{len(tried) - len(rows)} left out, as their setup failed")
    return len(rows) < len(tried)


def side_by_side(args, tools):
    """The same tasks with two tools. This says nothing about a change, so there is no verdict."""
    before, after = rates(args.before), rates(args.after)
    both = before.keys() & after.keys()
    for name, held in (("shown", False), ("held back", True)):
        for tool, found in zip(tools, (before, after)):
            rows = [r for k in sorted(both) if k[0] == held for r in found[k]]
            if not rows:
                continue
            line = f"{name}, with {tool}: {total(rows)}, {sum(r['seconds'] for r in rows):.0f} seconds"
            if all("dollars" in r for r in rows):
                line += f", {sum(r['turns'] for r in rows)} turns, ${sum(r['dollars'] for r in rows):.2f}"
            print(line)
    print(f"{len(both)} tasks in both; done or not, these count what was tried")
    return False


def rates(path):
    found = {}
    for r in json.loads(Path(path).read_text())["rows"]:
        found.setdefault((r["held"], r["task"]), []).append(r)
    return found


def compare(args):
    """Better means: no kind of task is done less often, and there are fewer commands or
    more tasks done, both among those shown and those held back."""
    tools = [json.loads(Path(p).read_text()).get("tool", "fit") for p in (args.before, args.after)]
    if tools[0] != tools[1]:
        return side_by_side(args, tools)
    before, after = rates(args.before), rates(args.after)
    if before.keys() != after.keys():
        raise SystemExit("these are results of different tasks")
    share = lambda rows: sum(r["passed"] for r in rows) / len(rows)
    cost = lambda rows: sum(r["commands"] for r in rows) / len(rows)
    verdicts = []
    for name, held in (("shown", False), ("held back", True)):
        keys = [k for k in before if k[0] == held]
        if not keys:
            continue
        old, new = ([r for k in keys for r in found[k]] for found in (before, after))
        lost = [k[1] for k in keys if share(after[k]) < share(before[k])]
        gain = share(new) - share(old)
        saved = cost(old) - cost(new)
        if gain < 0 or lost:
            verdicts.append("worse")
        elif gain > 0 or saved >= 0.05 * cost(old):
            verdicts.append("better")
        else:
            verdicts.append("same")
        print(f"{name}: {total(old)}\n  -> {total(new)}: {verdicts[-1]}")
        if lost and not held:
            print(f"  done less often: {', '.join(lost)}")
    if "worse" in verdicts:
        print("worse: do not take this change")
        return True
    if verdicts and all(v == "better" for v in verdicts):
        print("better")
    elif "better" in verdicts:
        print("not clear: only better in one part, which can be chance or tuning to the tasks")
    else:
        print("no difference")
    return False


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="what", required=True)
    for name in ("check", "run"):
        p = sub.add_parser(name)
        p.add_argument("--fit", default=shutil.which("fit"), help="the fit to use")
        p.add_argument("--with", dest="tool", choices=["fit", "git"], default="fit",
                       help="the tool to do the tasks with; git lacks some of them")
        p.add_argument("--jobs", type=int, default=max(1, (os.cpu_count() or 2) // 2))
        p.add_argument("--only", action="append", help="a task (repeatable)")
    p.add_argument("--agent", required=True, help='gets the task in "$PROMPT"')
    p.add_argument("--repeat", type=int, default=1, help="agents differ from run to run")
    p.add_argument("--timeout", type=int, default=600, help="seconds for each task")
    p.add_argument("--json", help="where to write the results")
    p = sub.add_parser("compare")
    p.add_argument("before")
    p.add_argument("after")
    args = parser.parse_args()
    if args.what != "compare":
        if args.tool == "fit":
            if not args.fit or not Path(args.fit).exists():
                raise SystemExit("there is no fit; name one with --fit")
            args.fit = Path(args.fit).resolve()
    return {"check": check, "run": run, "compare": compare}[args.what](args)


if __name__ == "__main__":
    sys.exit(main())
