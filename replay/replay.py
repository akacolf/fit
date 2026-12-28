#!/usr/bin/env python3
"""Can an agent get its version control done with fit, and in how few steps? See README.md.

    replay/replay.py check                    # do the tasks themselves make sense?
    replay/replay.py run --agent '<command>'  # have an agent do them
    replay/replay.py compare before.json after.json

Needs only Python 3, git and fit. `check` involves no AI and costs nothing.
"""

import argparse
import json
import os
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


def tasks():
    return [Task(p) for p in sorted((HERE / "tasks").glob("*.sh"))]


def attempt(task, fit, agent, timeout):
    """Do a task in a repository of its own. `agent` is a command, or `solve` for the
    solution that comes with the task."""
    with tempfile.TemporaryDirectory(prefix="fit-replay-") as tmp:
        tmp = Path(tmp).resolve()
        (tmp / "bin").mkdir()
        (tmp / "bin" / "fit").symlink_to(fit)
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
            PATH=f"{tmp / 'bin'}{os.pathsep}{env['PATH']}",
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

        def part(name, cwd, begin=""):
            return sh(f'{PRELUDE}\n. "{task.path}"\n{begin}\n{name}', cwd)

        made = part("setup", tmp, BEGIN)
        if made.returncode:
            raise SystemExit(f"{task.name}: the setup failed:\n{made.stdout}")
        # Only what the agent does counts.
        record = repo / ".git" / "fit" / "journal.jsonl"
        early = agent == "solve" and part("check", repo).returncode == 0
        record.unlink(missing_ok=True)
        since = time.monotonic()
        if agent == "solve":
            did = part("solve", repo)
        else:
            env["PROMPT"] = (
                f"{task.prompt}\nWork in this repository, and use `fit` for version control "
                "instead of git: `fit --help` lists its commands."
            )
            did = sh(agent, repo, timeout)
        took = time.monotonic() - since
        events = []
        if record.exists():
            events = [json.loads(line) for line in record.read_text().splitlines()]
            events = [e for e in events if "test" not in e]
        passed = part("check", repo).returncode == 0
        return {
            "task": task.name, "held": task.held, "passed": passed,
            "commands": len(events), "errors": sum("error" in e for e in events),
            "seconds": round(took, 1), "output": did.stdout[-2000:], "early": early,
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
        rows = list(pool.map(lambda t: attempt(t, args.fit, "solve", 60), todo))
    for r in rows:
        if r["early"]:
            print(f"{r['task']}: counts as done before anybody did anything")
        if not r["passed"]:
            print(f"{r['task']}: its solution does not work\n{r['output']}")
    show(rows)
    return any(r["early"] or not r["passed"] for r in rows)


def choose(args):
    chosen = [t for t in tasks() if not args.only or t.name in args.only]
    if not chosen:
        raise SystemExit("there are no such tasks")
    return chosen


def run(args):
    todo = [t for t in choose(args) for _ in range(args.repeat)]
    with ThreadPoolExecutor(args.jobs) as pool:
        rows = list(pool.map(lambda t: attempt(t, args.fit, args.agent, args.timeout), todo))
    show(rows)
    if args.json:
        Path(args.json).write_text(json.dumps({"agent": args.agent, "rows": rows}, indent=1))
    return False


def rates(path):
    found = {}
    for r in json.loads(Path(path).read_text())["rows"]:
        found.setdefault((r["held"], r["task"]), []).append(r)
    return found


def compare(args):
    """Better means: no kind of task is done less often, and there are fewer commands or
    more tasks done, both among those shown and those held back."""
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
        if not args.fit or not Path(args.fit).exists():
            raise SystemExit("there is no fit; name one with --fit")
        args.fit = Path(args.fit).resolve()
    return {"check": check, "run": run, "compare": compare}[args.what](args)


if __name__ == "__main__":
    sys.exit(main())
