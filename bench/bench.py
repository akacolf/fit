#!/usr/bin/env python3
"""Compare ways for many agents to share one repository. See README.md.

    bench/bench.py land    # throughput and test runs
    bench/bench.py break   # does the target branch ever break?
    bench/bench.py lose    # what survives a wiped working tree?
    bench/bench.py kill    # what survives kill -9 during a landing?
    bench/bench.py scale   # how long do commands take in a big repository?
    bench/bench.py everyday  # the same everyday steps, with git, jj and fit
    bench/bench.py agents  # everyday steps by many agents at the same moment
    bench/bench.py summary results/*.json   # medians of several runs of land, everyday or agents

Needs only Python 3, git and fit; Jujutsu is included if there is a `jj`.
No AI is involved: the agents are scripts, so anyone can repeat this.
"""

import argparse
import hashlib
import itertools
import json
import os
import platform
import random
import re
import resource
import shutil
import signal
import statistics
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# The project's test suite: takes a while, and fails if a bad file is present or
# if both halves of a pair are, which stands for two changes that merge cleanly
# but do not work together.
CHECK = """#!/bin/sh
echo run >> "$1"
sleep "$2"
for f in bad-*; do test ! -e "$f" || exit 1; done
for f in left-*; do
  test ! -e "$f" || test ! -e "right-${f#left-}" || exit 1
done
"""


# With `--suite compute`, this replaces the sleep: unit tests that parse, sort, compress and hash.
# The work is always the same, so runs next to each other compete for the cores, as real ones do.
SUITE = """import hashlib, json, pathlib, random, re, sys, unittest, zlib

FILES = sorted(pathlib.Path(".").glob("d*/*.txt"))
WORK = int(sys.argv.pop())


class Tests(unittest.TestCase):
    def one(self, seed):
        rng = random.Random(seed)
        text = "".join(f.read_text() for f in FILES[seed::20])
        self.assertTrue(re.fullmatch("([0-9]+\\n)+", text))
        for _ in range(WORK):
            rows = [{"id": i, "key": rng.random(), "text": text[i:i + 40]} for i in range(2000)]
            rows.sort(key=lambda r: r["key"])
            data = json.dumps(rows).encode()
            packed = zlib.compress(data, 6)
            self.assertEqual(json.loads(zlib.decompress(packed)), rows)
            self.assertEqual(len(hashlib.sha256(data).hexdigest()), 64)


for n in range(20):
    setattr(Tests, f"test_{n}", lambda self, n=n: self.one(n))
unittest.main()
"""


def run(cwd, *args, ok=True, env=None):
    p = subprocess.run(
        [str(a) for a in args], cwd=cwd, text=True, errors="replace", env=env,
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
    )
    if ok and p.returncode:
        raise RuntimeError(f"{args} failed in {cwd}:\n{p.stdout}")
    return p


def git(cwd, *args, ok=True):
    return run(cwd, "git", *args, ok=ok).stdout.strip()


class Setup:
    """A repository of `files` files, with a workspace for each agent."""

    def __init__(self, opts, files=200):
        self.opts = opts
        self.home = Path(tempfile.mkdtemp(prefix="fit-bench-")).resolve()
        self.repo = self.home / "proj"
        self.log = self.home / "runs"
        self.log.touch()
        self.repo.mkdir()
        git(self.repo, "init", "-q", "-b", "main")
        for key, value in {
            "user.name": "Bench", "user.email": "bench@example.com",
            "commit.gpgsign": "false", "gc.auto": "0",
        }.items():
            git(self.repo, "config", key, value)
        for i in range(files):
            d = self.repo / f"d{i % 20}"
            d.mkdir(exist_ok=True)
            (d / f"{i}.txt").write_text(f"{i}\n" * 20)
        check = CHECK
        if opts.suite == "compute":
            check = check.replace('sleep "$2"', 'python3 -B suite.py "$2" || exit 1')
            (self.repo / "suite.py").write_text(SUITE)
        (self.repo / "check.sh").write_text(check)
        git(self.repo, "add", ".")
        git(self.repo, "commit", "-qm", "init")
        # Nobody has main checked out, so no tool has to update files there.
        git(self.repo, "checkout", "-q", "--detach")
        self.lock = threading.Lock()

    def check(self, seconds):
        return f"sh check.sh '{self.log}' {seconds}"

    def runs(self):
        return len(self.log.read_text().splitlines())

    def tips(self):
        """Every commit main has pointed at since the start."""
        log = git(self.repo, "reflog", "show", "--format=%H", "main").split()
        return list(dict.fromkeys(log))[:-1]

    def broken(self, commit):
        files = set(git(self.repo, "ls-tree", "--name-only", commit).split())
        return any(f.startswith("bad-") for f in files) or any(
            f.startswith("left-") and f"right-{f[5:]}" in files for f in files
        )

    def close(self):
        shutil.rmtree(self.home, ignore_errors=True)


# --- strategies. prepare() is not timed; land() is, and says if it landed.


class GitRetry:
    name = "git: rebase, test, retry if main moved"

    def __init__(self, s):
        self.s = s

    def prepare(self, i, file):
        ws = self.s.home / f"w{i}"
        with self.s.lock:
            git(self.s.repo, "worktree", "add", "-q", "--detach", ws, "main")
        (ws / file).write_text("x\n")
        git(ws, "add", "-A")
        git(ws, "commit", "-qm", file)
        return ws

    def attempt(self, ws, check):
        base = git(ws, "rev-parse", "main")
        git(ws, "rebase", "-q", base)
        if run(ws, "sh", "-c", check, ok=False).returncode:
            return False
        head = git(ws, "rev-parse", "HEAD")
        moved = run(ws, "git", "update-ref", "refs/heads/main", head, base, ok=False)
        return True if moved.returncode == 0 else None

    def land(self, ws, check):
        while (done := self.attempt(ws, check)) is None:
            pass
        return done


class GitLock(GitRetry):
    name = "git: one at a time under a lock"

    def __init__(self, s):
        super().__init__(s)
        self.turn = threading.Lock()

    def land(self, ws, check):
        with self.turn:
            return self.attempt(ws, check)


class GitTestFirst(GitRetry):
    name = "git: test the branch, then merge"

    def __init__(self, s):
        super().__init__(s)
        self.turn = threading.Lock()

    def land(self, ws, check):
        if run(ws, "sh", "-c", check, ok=False).returncode:
            return False
        with self.turn:
            return self.attempt(ws, "true")


class JjLock:
    name = "jj: one at a time under a lock"

    def __init__(self, s):
        self.s = s
        self.turn = threading.Lock()
        config = s.home / "jj.toml"
        config.write_text('[user]\nname = "Bench"\nemail = "bench@example.com"\n')
        self.env = {**os.environ, "JJ_CONFIG": str(config)}
        self.jj(s.repo, "git", "init", "--colocate")

    def jj(self, cwd, *args):
        return run(cwd, self.s.opts.jj, *args, env=self.env)

    def prepare(self, i, file):
        ws = self.s.home / f"w{i}"
        with self.s.lock:
            self.jj(self.s.repo, "workspace", "add", "-r", "main", ws)
        (ws / file).write_text("x\n")
        self.jj(ws, "describe", "-m", file)
        return ws

    def land(self, ws, check):
        with self.turn:
            self.jj(ws, "rebase", "-s", "@", "-d", "main")
            if run(ws, "sh", "-c", check, ok=False).returncode:
                return False
            self.jj(ws, "bookmark", "set", "main", "-r", "@")
            return True


class FitPlain:
    name = "fit land (not tested)"
    extra = ()

    def __init__(self, s):
        self.s = s

    def prepare(self, i, file):
        run(self.s.repo, self.s.opts.fit, "spawn", f"w{i}", "--onto", "main")
        ws = self.s.home / "proj.fit" / f"w{i}"
        (ws / file).write_text("x\n")
        return ws

    def land(self, ws, check):
        p = run(ws, self.s.opts.fit, "land", "-m", "x", *self.args(check), ok=False)
        if p.returncode not in (0, 4):
            raise RuntimeError(p.stdout)
        return p.returncode == 0

    def args(self, _check):
        return ()


class FitVerify(FitPlain):
    name = "fit land --verify"

    def args(self, check):
        return ("--verify", check)


class FitJobs(FitPlain):
    name = "fit land --verify --jobs"

    def args(self, check):
        return ("--verify", check, "--jobs", str(self.s.opts.jobs))


def race(opts, strategy, files, seconds):
    """All agents finish at the same moment and want to land."""
    s = Setup(opts)
    try:
        way = strategy(s)
        with ThreadPoolExecutor(4) as pool:
            spaces = list(pool.map(way.prepare, range(len(files)), files))
        barrier = threading.Barrier(len(files) + 1)

        def agent(ws):
            barrier.wait()
            return way.land(ws, s.check(seconds))

        with ThreadPoolExecutor(len(files)) as pool:
            lands = [pool.submit(agent, ws) for ws in spaces]
            barrier.wait()
            start = time.monotonic()
            landed = sum(bool(f.result()) for f in lands)
            took = time.monotonic() - start
        tips = s.tips()
        return {
            "strategy": way.name, "agents": len(files), "landed": landed,
            "seconds": round(took, 1), "test_runs": s.runs(),
            "main_states": len(tips), "broken_states": sum(map(s.broken, tips)),
        }
    finally:
        s.close()


def bench_land(opts):
    ways = [GitRetry, GitLock] + ([JjLock] if opts.jj else []) + [FitVerify]
    ways += [FitJobs] if opts.jobs else []
    ways = [w for w in ways if not opts.only or opts.only in w.name]
    rows = []
    for n in opts.agents:
        files = [f"good-{i}" for i in range(n)]
        for i in range(opts.bad if n > opts.bad else 0):
            files[(i * 7 + 3) % n] = f"bad-{i}"
        for way in ways:
            rows.append(race(opts, way, files,
                             opts.work if opts.suite == "compute" else opts.test_seconds))
            show(rows[-1:], len(rows) == 1)
    return rows


def bench_break(opts):
    files = [f"{side}-{i}" for i in range(4) for side in ("left", "right")]
    ways = [GitTestFirst, GitLock] + ([JjLock] if opts.jj else [])
    rows = []
    for way in ways + [FitPlain, FitVerify]:
        rows.append(race(opts, way, files, 0.1))
        show(rows[-1:], len(rows) == 1)
    return rows


# --- losing work


def wiped(opts, way, seed):
    """Seconds of work gone after someone runs `git reset --hard` and `clean`."""
    s = Setup(opts)
    watcher = None
    try:
        rng = random.Random(seed)
        repo, fit = s.repo, opts.fit
        if way == "jj":
            jj = JjLock(s)
        if way == "fit watch":
            watcher = subprocess.Popen(
                [fit, "watch"], cwd=repo, stdout=subprocess.DEVNULL)
            time.sleep(1)
        # Work goes on for a while after the last commit or command.
        end = time.monotonic() + rng.uniform(4, 9)
        first = time.monotonic()
        written = []
        while time.monotonic() < end:
            written.append(time.monotonic())
            (repo / "work.txt").write_text(f"work item {len(written) - 1};\n")
            time.sleep(0.1)
        if way == "fit save before each command":
            run(repo, fit, "save")
        git(repo, "reset", "-q", "--hard")
        git(repo, "clean", "-fdq")
        wiped_at = time.monotonic()
        if way == "jj":
            jj.jj(repo, "status")
        if watcher:
            watcher.kill()
            watcher.wait()
        # Be generous: count whatever is in the object store, reachable or not.
        objects = git(repo, "cat-file", "--batch-all-objects", "--batch", "--buffer")
        found = [int(n) for n in re.findall(r"^work item (\d+);$", objects, re.M)]
        kept = written[max(found) + 1] if found and max(found) + 1 < len(written) else None
        lost = 0 if found and kept is None else wiped_at - (kept or first)
        return {"lost": lost, "worked": wiped_at - first}
    finally:
        if watcher and watcher.poll() is None:
            watcher.kill()
        s.close()


def bench_lose(opts):
    ways = ["git"] + (["jj"] if opts.jj else [])
    ways += ["fit watch", "fit save before each command"]
    rows = []
    for way in ways:
        # Few at a time, or they would mostly measure each other.
        with ThreadPoolExecutor(3) as pool:
            all_ = list(pool.map(lambda i: wiped(opts, way, i), range(opts.trials)))
        lost = [r["lost"] for r in all_]
        rows.append({
            "strategy": way, "trials": len(all_),
            "median_seconds_worked": round(statistics.median(r["worked"] for r in all_), 1),
            "median_seconds_lost": round(statistics.median(lost), 1),
            "most_seconds_lost": round(max(lost), 1),
        })
        show(rows[-1:], len(rows) == 1)
    return rows


def killed(opts, seed):
    """Kill three verified landings at once at a random moment, then retry."""
    s = Setup(opts)
    try:
        way = FitVerify(s)
        spaces = [way.prepare(i, f"good-{i}") for i in range(3)]
        lands = [
            subprocess.Popen(
                [opts.fit, "land", "-m", "x", "--verify", s.check(0.3)], cwd=ws,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
            for ws in spaces
        ]
        time.sleep(random.Random(seed).uniform(0.5, 6))
        for p in lands:
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass  # it had finished; macOS says EPERM until it is waited for
            p.wait()
        survived = git(s.repo, "rev-list", "--count", "main") != "1"
        problems = []
        for i, ws in enumerate(spaces):
            if not (ws / f"good-{i}").exists():
                problems.append(f"work of agent {i} is gone")
            p = run(ws, opts.fit, "--json", "land", "-m", "again",
                    "--verify", s.check(0), ok=False)
            if p.returncode:
                problems.append(f"agent {i} cannot land: {p.stdout.strip()}")
        files = git(s.repo, "ls-tree", "--name-only", "main").split()
        problems += [f"good-{i} is not on main" for i in range(3) if f"good-{i}" not in files]
        if (fsck := run(s.repo, "git", "fsck", "--strict", ok=False)).returncode:
            problems.append(f"fsck: {fsck.stdout}")
        return problems, survived
    finally:
        s.close()


def bench_kill(opts):
    with ThreadPoolExecutor(2) as pool:
        all_ = list(pool.map(lambda i: killed(opts, i), range(opts.trials)))
    for i, (problems, _) in enumerate(all_):
        for p in problems:
            print(f"trial {i}: {p}")
    rows = [{
        "strategy": FitVerify.name, "trials": len(all_),
        "killed_after_something_landed": sum(s for _, s in all_),
        "trials_with_problems": sum(bool(p) for p, _ in all_),
    }]
    show(rows, True)
    return rows


def used():
    """CPU seconds of all programs that were started and are over."""
    now = resource.getrusage(resource.RUSAGE_CHILDREN)
    return now.ru_utime + now.ru_stime


def timed(cwd, commands):
    """Seconds and CPU seconds that the commands take together, and what the last one printed."""
    start, before = time.monotonic(), used()
    for command in commands:
        output = run(cwd, *command).stdout
    return time.monotonic() - start, used() - before, output


def big_repo(home, files, lines=170):
    """100 files to a directory, of 2 KB unless told otherwise, made by fast-import."""
    repo = home / "proj"
    git(home, "init", "-q", "-b", "main", repo)
    for key, value in {
        "user.name": "Bench", "user.email": "bench@example.com",
        "commit.gpgsign": "false", "gc.auto": "0",
    }.items():
        git(repo, "config", key, value)
    p = subprocess.Popen(["git", "fast-import", "--quiet"], cwd=repo, stdin=subprocess.PIPE)
    write = p.stdin.write
    write(b"commit refs/heads/main\ncommitter Bench <bench@example.com> 1 +0000\n"
          b"data 4\ninit\n")
    for i in range(files):
        text = f"value {i}\n".encode() * lines
        write(f"M 100644 inline p{i // 5000}/m{i // 100 % 50}/{i}.txt\n"
              f"data {len(text)}\n".encode() + text)
    p.stdin.close()
    if p.wait():
        raise RuntimeError("git fast-import failed")
    git(repo, "checkout", "-q", "main")
    time.sleep(1.1)  # git does not trust files as new as its index
    git(repo, "status")
    return repo


def bench_scale(opts):
    """The least of a few runs. CPU time is what other programs disturb least."""
    home = Path(tempfile.mkdtemp(prefix="fit-bench-")).resolve()
    rows = []

    def cpu():
        used = resource.getrusage(resource.RUSAGE_CHILDREN)
        return used.ru_utime + used.ru_stime

    def measure(what, cwd, *args, runs=1, before=lambda: None):
        times = []
        for _ in range(runs):
            before()
            start, used = time.monotonic(), cpu()
            run(cwd, *args)
            times.append((time.monotonic() - start, cpu() - used))
        rows.append({
            "command": what, "files": opts.files,
            "seconds": round(min(t for t, _ in times), 2),
            "cpu_seconds": round(min(c for _, c in times), 2),
        })
        show(rows[-1:], len(rows) == 1)

    try:
        repo, fit = big_repo(home, opts.files), opts.fit
        a, b = (home / "proj.fit" / name for name in "ab")
        count = iter(range(1000))

        def edit(ws):
            return lambda: (ws / "p0/m1/100.txt").write_text(f"edit {next(count)}\n")

        plain = ["git", "-c", "checkout.workers=0", "worktree", "add", "-q", "--detach"]
        measure("git worktree add", repo, *plain, home / "plain", "main")
        shutil.rmtree(home / "plain")
        git(repo, "worktree", "prune")
        measure("fit spawn", repo, fit, "spawn", "a")
        run(repo, fit, "spawn", "b")
        measure("fit save, no change", a, fit, "save", runs=3)
        measure("fit checkpoint, one edit", a, fit, "checkpoint", runs=3, before=edit(a))
        measure("fit land", a, fit, "land", "-m", "x", runs=3, before=edit(a))
        measure("git status after fit land", a, "git", "status")
        measure("fit sync", b, fit, "sync")
        # What sync leaves undone, git does here.
        measure("git status after fit sync", b, "git", "status")
        verify = [fit, "land", "-m", "x", "--verify", "true"]
        measure("fit land --verify, first", a, *verify, before=edit(a))
        measure("fit land --verify, later", a, *verify, runs=3, before=edit(a))
        return rows
    finally:
        shutil.rmtree(home, ignore_errors=True)


def bench_space(opts):
    """What another working tree takes: disk space, CPU and time. Medians, made in turns. The
    files are of 20 KB, as some file systems keep small ones elsewhere."""
    home = Path(tempfile.mkdtemp(prefix="fit-bench-")).resolve()

    def free():
        os.sync()
        disk = os.statvfs(home)
        return disk.f_bfree * disk.f_frsize

    try:
        repo, took = big_repo(home, opts.files, 1700), {"git worktree add": [], "fit spawn": []}
        for i in range(6):
            for tool in list(took)[:: 1 if i % 2 else -1]:
                at = home / f"git{i}" if tool.startswith("git") else home / f"proj.fit/w{i}"
                command = {
                    "git worktree add": ["git", "-c", "checkout.workers=0", "worktree", "add",
                                         "-q", "--detach", at, "main"],
                    "fit spawn": [opts.fit, "spawn", at.name],
                }[tool]
                space, cpu, start = free(), used(), time.monotonic()
                run(repo, *command)
                row = [time.monotonic() - start, used() - cpu]
                if i:  # the first finds nothing in memory
                    took[tool].append([*row, (space - free()) / 1e6])
                if len(list(at.glob("p0/m0/*.txt"))) != 100:
                    raise RuntimeError(f"{tool} left files out")
                shutil.rmtree(at)
        rows = []
        for tool, runs in took.items():
            seconds, cpu, space = (statistics.median(column) for column in zip(*runs))
            rows.append({"command": tool, "files": opts.files, "seconds": round(seconds, 2),
                         "cpu_seconds": round(cpu, 2), "megabytes": round(space, 1)})
        show(rows, True)
        return rows
    finally:
        shutil.rmtree(home, ignore_errors=True)


def bench_everyday(opts):
    """Medians of the same steps done with git, fit and jj, in turns. What a tool needs several
    commands for counts as one step. Both work on the same files, in trees of their own."""
    home = Path(tempfile.mkdtemp(prefix="fit-bench-")).resolve()
    count = iter(range(10**6))
    rows = []

    try:
        repo, fit = big_repo(home, opts.files), opts.fit
        # So that there is a history to look at.
        for i in range(30):
            (repo / "p0/m0/0.txt").write_text(f"change {i}\n")
            git(repo, "commit", "-qam", f"change {i}")
        by_git, by_fit = home / "by-git", home / "proj.fit/by-fit"
        by_jj = home / "by-jj"
        if opts.jj:
            # A repository of its own, as jj would also keep up with what the others do to refs.
            config = home / "jj.toml"
            config.write_text('[user]\nname = "Bench"\nemail = "bench@example.com"\n')
            os.environ["JJ_CONFIG"] = str(config)
            git(home, "clone", "-q", repo, by_jj)
            run(by_jj, opts.jj, "git", "init", "--colocate")
        git(repo, "worktree", "add", "-q", "-b", "by-git", by_git, "main")
        run(repo, fit, "start", "by-fit", "--from", "main")
        time.sleep(1.1)  # git does not trust files as new as its index
        for ws in (by_git, by_fit, repo):
            git(ws, "status")
            run(ws, fit, "status")
        if opts.jj:
            run(by_jj, opts.jj, "status")

        def edit(files):
            def go(ws):
                for i in range(files):
                    # Spread over the directories, of which a small repository has few.
                    d = i % min(50, opts.files // 100)
                    (ws / f"p0/m{d}/{d * 100 + i // 50}.txt").write_text(f"edit {next(count)}\n")
            return go

        def nothing(ws):
            pass

        def new(_):
            nonlocal name
            name = f"new{next(count)}"

        name = ""
        # What is done, what comes before it and is not timed, and how with git, fit and jj.
        steps = [
            ("status, nothing changed", nothing, [["status"]], [["status"]], [["status"]]),
            ("history, 20 commits", nothing, [["log", "-20"]], [["history", "--limit", "20"]],
             [["log", "-n", "20"]]),
            ("list the files", nothing, [["ls-files"]], [["files"]], [["file", "list"]]),
            ("search in all files", nothing, [["grep", "-n", "value 77$"]],
             [["grep", "value 77$"]], None),
            ("status, 1 file changed", edit(1), [["status"]], [["status"]], [["status"]]),
            ("diff, 1 file changed", edit(1), [["diff"]], [["diff"]], [["diff", "--git"]]),
            ("save 1 changed file", edit(1), [["add", "-A"], ["commit", "-qm", "x"]],
             [["checkpoint", "-m", "x"]], [["commit", "-m", "x"]]),
            ("save 50 changed files", edit(50), [["add", "-A"], ["commit", "-qm", "x"]],
             [["checkpoint", "-m", "x"]], [["commit", "-m", "x"]]),
        ]
        places = [(by_git, by_fit, by_jj)] * len(steps)
        # The main working tree is there once, and fit does not save it when it looks.
        steps.append(("status of the main tree", nothing, [["status"]], [["status"]], None))
        places.append((repo, repo, None))
        for (what, before, *ways), at in zip(steps, places):
            tools = [t for t in zip(("git", "fit", "jj"), at, ("git", fit, opts.jj), ways)
                     if t[2] and t[3]]
            took = {tool: [] for tool, *_ in tools}
            for i in range(opts.rounds):
                for tool, ws, program, commands in tools if i % 2 else tools[::-1]:
                    before(ws)
                    took[tool].append(timed(ws, [[program, *c] for c in commands]))
            rows.append(everyday_row(what, opts, took))
            show(rows[-1:], len(rows) == 1)

        # A place of its own for a new task. Fewer rounds, as this writes every file.
        took = {"git": [], "fit": []}
        for i in range(min(opts.rounds, 5)):
            for tool in ("git", "fit") if i % 2 else ("fit", "git"):
                new(None)
                command = {
                    "git": ["git", "worktree", "add", "-q", "-b", name, home / name, "main"],
                    "fit": [fit, "start", name, "--from", "main"],
                }[tool]
                took[tool].append(timed(repo, [command]))
                at = home / name if tool == "git" else home / "proj.fit" / name
                if len(list(at.glob("p0/m0/*.txt"))) != 100:
                    raise RuntimeError(f"{tool} left files out")
                shutil.rmtree(at)
        rows.append(everyday_row("branch and working tree", opts, took))
        show(rows[-1:], False)

        # Both saved the same edits last, so neither may have missed any.
        for ws, commit in ((by_git, "by-git"), (by_fit, "refs/fit/ws/by-fit")):
            wanted = (ws / "p0/m0/0.txt").read_text().strip()
            if git(repo, "show", f"{commit}:p0/m0/0.txt") != wanted:
                raise RuntimeError(f"{commit} does not have the last edit")
        shutil.rmtree(home / "proj.fit")
        for tree in (by_git, by_jj):
            shutil.rmtree(tree, ignore_errors=True)
        git(repo, "worktree", "prune")
        return rows + wide_steps(opts, home, repo)
    finally:
        shutil.rmtree(home, ignore_errors=True)


# How each tool does a step. What stands in braces is filled in for each run.
WAYS = {
    "git": {
        "clone": [["clone", "-q", "{remote}", "{to}"]],
        "commit": [["commit", "-qam", "{message}"]],
        "push": [["push", "-q"]],
        "fetch": [["fetch", "-q"]],
        "pull": [["pull", "-q", "--ff-only"]],
        "switch": [["switch", "-q", "{branch}"]],
        "merge": [["merge", "-q", "--no-edit", "{branch}"]],
        "start": [["switch", "-qc", "work", "main"]],
        "workspace": [["worktree", "add", "-q", "-b", "{name}", "{to}", "main"]],
        # If the first attempt failed, it may have left the branch behind.
        "workspace again": [["worktree", "add", "-q", "-B", "{name}", "{to}", "main"]],
        "status": [["status"]],
        "save": [["add", "-A"], ["commit", "-qm", "{message}"]],
        "undo": [["reset", "-q", "--hard", "HEAD~1"]],
        "why": [["blame", "-L", "{line},{line}", "{file}"]],
        "compare": [["diff", "{old}", "{new}"]],
    },
    "fit": {
        "clone": [["clone", "{remote}", "{to}"]],
        "commit": [["commit", "-m", "{message}"]],
        "push": [["push"]],
        "fetch": [["fetch"]],
        "pull": [["pull"]],
        "switch": [["switch", "{branch}"]],
        "merge": [["merge", "{branch}"]],
        "start": [["start", "work", "--from", "main"]],
        "workspace": [["start", "{name}", "--from", "main"]],
        "status": [["status"]],
        "save": [["checkpoint", "-m", "{message}"]],
        "undo": [["undo"]],
        "why": [["why", "{file}:{line}"]],
        # Without --all, it would leave out long files.
        "compare": [["diff", "--all", "{old}", "{new}"]],
    },
    "jj": {
        "clone": [["git", "clone", "{remote}", "{to}"]],
        "commit": [["commit", "-m", "{message}"], ["bookmark", "set", "main", "-r", "@-"]],
        "push": [["git", "push", "-b", "main"]],
        "fetch": [["git", "fetch"]],
        "pull": [["git", "fetch"], ["new", "main"]],
        "switch": [["new", "{branch}"]],
        "merge": [["new", "-m", "merge", "@-", "{branch}"]],
        "start": [["new", "main"]],
        "workspace": [["workspace", "add", "-r", "main", "{to}"]],
        "status": [["status"]],
        "save": [["commit", "-m", "{message}"]],
        # `jj undo` would leave the edits in the files.
        "undo": [["abandon", "@-"]],
        # It has no way to ask for one line.
        "why": [["file", "annotate", "{file}"]],
        "compare": [["diff", "--git", "--from", "{old}", "--to", "{new}"]],
    },
}


class Tool:
    """git, fit or jj, with a clone and a remote of its own, made by itself."""

    def __init__(self, name, program, home, remote):
        self.name, self.program, self.remote = name, program, remote
        self.repo = self.work = home / name / "proj"
        self.repo.parent.mkdir()
        if name == "jj":
            config = home / "jj.toml"
            config.write_text('[user]\nname = "Bench"\nemail = "bench@example.com"\n')
            os.environ["JJ_CONFIG"] = str(config)
        self.do("clone", at=home, remote=remote, to=self.repo)
        for key, value in {
            "user.name": "Bench", "user.email": "bench@example.com",
            "commit.gpgsign": "false", "gc.auto": "0",
        }.items():
            git(self.repo, "config", key, value)

    def commands(self, step, **values):
        return [[self.program, *(word.format(**values) for word in command)]
                for command in WAYS[self.name][step]]

    def do(self, step, at=None, **values):
        return timed(at or self.work, self.commands(step, **values))

    def saved(self):
        """The commit that holds the last save. HEAD of jj is the parent of its working copy."""
        ref = "refs/fit/ws/work" if self.name == "fit" else "HEAD"
        return git(self.repo, "rev-parse", ref)


def add_commits(repo, branch, changes, start=None):
    """A commit for each dict of files and texts, without touching a working tree."""
    p = subprocess.Popen(["git", "fast-import", "--quiet"], cwd=repo, stdin=subprocess.PIPE)
    for i, (message, files) in enumerate(changes):
        p.stdin.write(f"commit refs/heads/{branch}\ncommitter Bench <bench@example.com> "
                      f"{1000000000 + i} +0000\ndata {len(message)}\n{message}\n".encode())
        if i == 0:
            p.stdin.write(f"from refs/heads/{start or branch}^0\n".encode())
        for path, text in files.items():
            p.stdin.write(f"M 100644 inline {path}\ndata {len(text)}\n{text}\n".encode())
    p.stdin.close()
    if p.wait():
        raise RuntimeError("git fast-import failed")


def spread(files, count, offset):
    """`count` files of a big_repo with their texts, in as many directories as there are."""
    numbers = [(k * (files // count) + offset) % files for k in range(count)]
    return {f"p{i // 5000}/m{i // 100 % 50}/{i}.txt": f"value {i}\n" * 170 for i in numbers}


def must(fine, what):
    if not fine:
        raise RuntimeError(what)


def wide_steps(opts, home, seed):
    """The steps with a remote, with other branches, and with files that come and go. Each tool has
    a clone and a remote of its own. After every step, not timed, git says if it did its work."""
    count, rows = itertools.count(), []
    story, story_lines = "p0/m0/story.txt", [f"line {n}" for n in range(200)]

    def history():
        """1000 commits, of which every fifth changes one line of the same file."""
        for k in range(1000):
            if k % 5 == 0:
                story_lines[k // 5] = f"line {k // 5}, change {k}"
                yield f"change {k}", {story: "\n".join(story_lines) + "\n"}
            else:
                yield f"change {k}", {"p0/m0/0.txt": f"change {k}\n"}

    origin = home / "origin.git"
    git(home, "clone", "-q", "--bare", seed, origin)
    for branch in git(origin, "for-each-ref", "--format=%(refname:short)", "refs/heads").split():
        if branch != "main":
            git(origin, "branch", "-qD", branch)
    add_commits(origin, "main", history())
    git(origin, "repack", "-adq")
    changed_by = dict(reversed(line.split(" ", 1)) for line in
                      git(origin, "log", "--format=%H %s", "main").splitlines())
    tools = []
    for name, program in (("git", "git"), ("fit", opts.fit), ("jj", opts.jj)):
        if program:
            remote = home / f"{name}.git"
            git(home, "clone", "-q", "--bare", origin, remote)
            tools.append(Tool(name, program, home, remote))

    def measure(what, step, before, check, rounds=opts.rounds):
        """`before` prepares, and returns what fills the braces; `check` gets that and the output."""
        orders = list(itertools.permutations(tools))
        took = {t.name: [] for t in tools}
        for i in range(rounds):
            for tool in orders[i % len(orders)]:
                values = before(tool, i) or {}
                row = tool.do(step, **values)
                took[tool.name].append(row)
                check(tool, i, row[2], **values)
        rows.append(everyday_row(what, opts, took))
        show(rows[-1:], False)

    def write(tree, texts):
        for path, text in texts.items():
            (tree / path).write_text(text)

    def has(tree, texts):
        return all((tree / path).read_text() == text for path, text in texts.items())

    def edits(files, offset):
        """The files, with a new line at the top."""
        n = next(count)
        return {p: f"edit {n}\n{t}" for p, t in spread(opts.files, files, offset).items()}

    # --- with a remote

    def clone_check(tool, i, _, to, remote):
        must(git(to, "rev-parse", "HEAD") == git(remote, "rev-parse", "main"), "cloned another commit")
        must(len(list(to.glob("p*/m*/*.txt"))) == opts.files + 1, "the clone lacks files")
        shutil.rmtree(to)

    measure("clone", "clone", lambda t, i: {"to": home / f"clone-{t.name}-{i}", "remote": t.remote},
            clone_check, min(opts.rounds, 5))

    def at_remote(tool):
        return git(tool.remote, "rev-parse", "main")

    def push_before(tool, i):
        write(tool.repo, edits(10, 1))
        tool.do("commit", message="mine")
        must(git(tool.repo, "rev-parse", "main") != at_remote(tool), "nothing to push")

    measure("push 1 commit", "push", push_before, lambda t, *_: must(
        git(t.repo, "rev-parse", "main") == at_remote(t), f"{t.name} did not push"))

    def others_push(tool):
        texts = edits(10, 2)
        add_commits(tool.remote, "main", [("theirs", texts)])
        return texts

    def fetch_before(tool, i):
        others_push(tool)

    measure("fetch 1 commit", "fetch", fetch_before, lambda t, *_: must(
        git(t.repo, "rev-parse", "origin/main") == at_remote(t), f"{t.name} did not fetch"))

    theirs = {}

    def pull_before(tool, i):
        tool.do("pull")
        theirs[tool.name] = others_push(tool)

    measure("pull 1 commit", "pull", pull_before, lambda t, *_: must(
        git(t.repo, "rev-parse", "main") == at_remote(t) and has(t.repo, theirs[t.name]),
        f"{t.name} did not pull"))

    # --- with other branches

    sides = {side: {p: f"{side} side\n{t}" for p, t in spread(opts.files, 50, 3).items()}
             for side in ("left", "right")}
    for tool in tools:
        for side, texts in sides.items():
            add_commits(tool.repo, side, [(side, texts)], "main")
        tool.do("switch", branch="left")

    def switch_check(tool, i, _, branch):
        must(has(tool.repo, sides[branch]), f"{tool.name} did not switch the files")
        must(git(tool.repo, "rev-parse", "HEAD") == git(tool.repo, "rev-parse", branch),
             f"{tool.name} is not on {branch}")

    measure("switch branch, 50 files differ", "switch",
            lambda t, i: {"branch": ("right", "left")[i % 2]}, switch_check)

    # Each side changes 10 files of its own, and 10 that both change, at other ends.
    both = spread(opts.files, 10, 6)
    ours = {p: "ours\n" + t for p, t in {**spread(opts.files, 10, 4), **both}.items()}
    others = {p: t + "theirs\n" for p, t in {**spread(opts.files, 10, 5), **both}.items()}
    merged = {**ours, **others, **{p: "ours\n" + t + "theirs\n" for p, t in both.items()}}

    def merge_before(tool, i):
        for name, texts in (("ours", ours), ("theirs", others)):
            add_commits(tool.repo, f"{name}-{i}", [(f"{name} {i}", texts)], "main")
        tool.do("switch", branch=f"ours-{i}")
        tool.do("status")
        return {"branch": f"theirs-{i}"}

    def merge_check(tool, i, _, branch):
        must(has(tool.repo, merged), f"{tool.name} did not merge the files")
        if tool.name == "jj":
            parents = run(tool.repo, tool.program, "log", "--no-graph", "-r", "@-", "-T",
                          'commit_id ++ "\n"').stdout.split()
        else:
            parents = git(tool.repo, "rev-parse", "HEAD^1", "HEAD^2").split()
        wanted = git(tool.repo, "rev-parse", f"ours-{i}" + ("" if tool.name == "jj" else "^1"), branch)
        must(sorted(parents) == sorted(wanted.split()), f"{tool.name} made no merge commit")

    measure("merge 2 branches, 20 files each", "merge", merge_before, merge_check)

    # --- with files that come and go, where an agent works: fit has a workspace for that

    for tool in tools:
        tool.do("switch", branch="main")
        tool.do("start")
        if tool.name == "fit":
            tool.work = tool.repo.parent / "proj.fit/work"
    time.sleep(1.3)  # no tool trusts files as new as its records

    batch = {t.name: itertools.count(10) for t in tools}
    now = {}  # what each tool has to notice: files that are gone, and new ones

    def add(tool):
        texts = {p.replace(".txt", f"-new{next(count)}.txt"): t
                 for p, t in spread(opts.files, 10, 7).items()}
        write(tool.work, texts)
        now[tool.name] = [], list(texts)

    def delete(tool):
        gone = list(spread(opts.files, 10, next(batch[tool.name])))
        for path in gone:
            (tool.work / path).unlink()
        now[tool.name] = gone, []

    def rename(tool):
        gone = list(spread(opts.files, 10, next(batch[tool.name])))
        for path in gone:
            (tool.work / path).rename(tool.work / path.replace(".txt", "-moved.txt"))
        now[tool.name] = gone, [p.replace(".txt", "-moved.txt") for p in gone]

    def seen(tool, i, output):
        gone, came = now[tool.name]
        for path in came or gone:
            must(Path(path).name in output, f"status of {tool.name} lacks {path}:\n{output}")
        # Back to how it was, which the tool may look at before the next round.
        for path in came:
            (tool.work / path).unlink()
        write(tool.work, {p: f"value {Path(p).stem}\n" * 170 for p in gone})
        tool.do("status")

    def saved(tool, i, _, message):
        gone, came = now[tool.name]
        files = set(git(tool.repo, "ls-tree", "-r", "--name-only", tool.saved()).splitlines())
        must(files.issuperset(came) and not files.intersection(gone),
             f"{tool.name} did not save all changes")

    kinds = (("10 new files", add), ("10 deleted files", delete), ("10 renamed files", rename))
    for what, change in kinds:
        measure(f"status, {what}", "status", lambda t, i: change(t), seen)
    batch = {t.name: itertools.count(10) for t in tools}
    for what, change in kinds:
        measure(f"save {what}", "save", lambda t, i: change(t) or {"message": "x"}, saved)

    earlier = {}

    def undo_before(tool, i):
        for _ in range(2):
            earlier[tool.name] = earlier.get(tool.name, [])[-1:] + [edits(10, 1)]
            write(tool.work, earlier[tool.name][-1])
            tool.do("save", message="x")

    measure("undo a save of 10 files", "undo", undo_before, lambda t, *_: must(
        has(t.work, earlier[t.name][0]), f"{t.name} did not undo"))

    def compare_check(tool, i, output, **_):
        must(output.count("\n+right side") == 50, f"{tool.name} does not show all differences")

    measure("diff of 2 commits, 50 files", "compare",
            lambda t, i: {"old": "left", "new": "right"}, compare_check)

    def why_check(tool, i, output, line, **_):
        text = story_lines[line - 1]
        commit = changed_by[f"change {(line - 1) * 5}"]
        if tool.name == "jj":
            commit = run(tool.repo, tool.program, "log", "--no-graph", "-r", commit, "-T",
                         "change_id").stdout
        shown = [row for row in output.splitlines() if row.endswith(text)]
        must(len(shown) == 1 and commit[:7] in output, f"{tool.name} blames another commit:\n{output}")

    measure("who changed a line, 1000 commits", "why",
            lambda t, i: {"file": story, "line": 60 + i}, why_check)
    return rows


# --- many agents at the same moment


def bench_agents(opts):
    """Every agent makes a workspace, and once all are there, each edits, looks and saves in turns.
    A command that fails is counted and tried again, as an agent would."""
    home = Path(tempfile.mkdtemp(prefix="fit-bench-")).resolve()
    names = [n for n, program in (("git", 1), ("fit", 1), ("jj", opts.jj)) if program]
    orders, rows = list(itertools.permutations(names)), []
    try:
        seed = big_repo(home, opts.files)
        for agents in opts.agents:
            for i in range(opts.rounds):
                for name in orders[i % len(orders)]:
                    rows.append(crowd(opts, home, seed, name, agents))
                    show(rows[-1:], len(rows) == 1)
        return rows
    finally:
        shutil.rmtree(home, ignore_errors=True)


def crowd(opts, home, seed, name, agents):
    tool = Tool(name, {"git": "git", "fit": opts.fit, "jj": opts.jj}[name], home, seed)
    marks, failures, blind, made = [], [], [], set()
    took = {"workspace": [], "status": [], "save": []}
    # Reads the clocks at the moment when all agents have got there.
    barrier = threading.Barrier(agents, timeout=900,
                                action=lambda: marks.append((time.monotonic(), used())))

    def place(i):
        return tool.repo.parent / (f"proj.fit/a{i}" if name == "fit" else f"a{i}")

    def attempt(step, at, **values):
        """What the step printed, or None if it kept failing."""
        start = time.monotonic()
        again = step + " again" if step + " again" in WAYS[name] else step
        for first, later in zip(tool.commands(step, **values), tool.commands(again, **values)):
            for command in [first] + [later] * 4:
                p = run(at, *command, ok=False)
                if p.returncode == 0:
                    break
                failures.append(f"{' '.join(command[1:3])}: {p.stdout.strip()[:300]}")
                time.sleep(0.1)
            else:
                return None
        took[step].append(time.monotonic() - start)
        return p.stdout

    def agent(i):
        barrier.wait()
        there = attempt("workspace", tool.repo, name=f"a{i}", to=place(i)) is not None
        barrier.wait()
        for k in range(opts.saves if there else 0):
            (place(i) / "p0/m0/0.txt").write_text(f"agent {i} save {k}\n")
            (place(i) / f"p0/m1/note-{i}-{k}.txt").write_text(f"note {k}\n")
            if f"note-{i}-{k}.txt" not in (attempt("status", place(i)) or ""):
                blind.append((i, k))
            if attempt("save", place(i), message=f"save {k}") is not None:
                made.add((i, k))
        barrier.wait()

    try:
        with ThreadPoolExecutor(agents) as pool:
            list(pool.map(agent, range(agents)))
        lost, problems = after_crowd(tool, agents, opts.saves, place, made)
        ms = lambda step, pick: round(pick(took[step]) * 1000) if took[step] else None
        (t0, c0), (t1, c1), (t2, c2) = marks
        return {
            "tool": name, "agents": agents, "files": opts.files, "saves": agents * opts.saves,
            "workspaces_seconds": round(t1 - t0, 2), "workspaces_cpu": round(c1 - c0, 2),
            "loop_seconds": round(t2 - t1, 2), "loop_cpu": round(c2 - c1, 2),
            "status_ms": ms("status", statistics.median), "status_worst_ms": ms("status", max),
            "save_ms": ms("save", statistics.median), "save_worst_ms": ms("save", max),
            "failed_commands": len(failures), "first_failure": failures[0] if failures else None,
            "wrong_status": len(blind), "failed_saves": agents * opts.saves - len(made),
            "lost_saves": lost, "problems": problems,
        }
    finally:
        shutil.rmtree(tool.repo.parent)


def after_crowd(tool, agents, saves, place, made):
    """How many saves in `made`, which the tool said it did, cannot be found, and what else is wrong."""
    lost, problems = 0, []
    for i in range(agents):
        if tool.name == "jj":
            log = [tool.program, "log", "--no-graph", "-r", f"main..a{i}@", "-T", 'commit_id ++ "\n"']
        else:
            tip = f"refs/fit/ws/a{i}" if tool.name == "fit" else f"refs/heads/a{i}"
            log = ["git", "log", "--format=%H", f"main..{tip}"]
        # Only the ids, as jj may also say that it brought concurrent changes together.
        commits = re.findall("^[0-9a-f]{40}$", run(tool.repo, *log, ok=False).stdout, re.M)
        # A save is there if one commit has both the edit and the new file of that turn.
        found = set()
        for commit in commits:
            text = git(tool.repo, "show", f"{commit}:p0/m0/0.txt")
            note = f"{commit}:p0/m1/note-{i}-{text.split()[-1]}.txt"
            if run(tool.repo, "git", "cat-file", "-e", note, ok=False).returncode == 0:
                found.add(text)
        lost += sum(f"agent {i} save {k}" not in found for k in range(saves) if (i, k) in made)
        if not place(i).exists():
            problems.append(f"no workspace {i}")
            continue
        if (place(i) / "p0/m0/0.txt").read_text() != f"agent {i} save {saves - 1}\n":
            problems.append(f"files of agent {i} changed")
        p = run(place(i), *tool.commands("status")[0], ok=False)
        clean = {"git": "nothing to commit", "jj": "The working copy has no changes"}.get(tool.name)
        if p.returncode or "unsaved" in p.stdout or (clean and clean not in p.stdout):
            problems.append(f"status of agent {i}: {p.stdout.strip()[:300]}")
    if (fsck := run(tool.repo, "git", "fsck", "--strict", ok=False)).returncode:
        problems.append(f"fsck: {fsck.stdout.strip()[:300]}")
    return lost, problems


def everyday_row(what, opts, took):
    ms = lambda tool, i: round(statistics.median(t[i] for t in took[tool]) * 1000, 1)
    row = {"step": what, "files": opts.files}
    for i, kind in enumerate(("ms", "cpu_ms")):
        row |= {f"{t}_{kind}": ms(t, i) if t in took else None for t in ("git", "fit", "jj")}
    # Above 1, fit is faster.
    row["times_as_fast"] = round(row["git_ms"] / max(row["fit_ms"], 0.1), 2)
    return row


def about(opts):
    """What a result needs for someone else to judge or repeat it."""
    def version(*args):
        return run(ROOT, *args).stdout.strip()

    return {
        "fit": version(opts.fit, "--version"),
        "fit_sha256": hashlib.sha256(Path(opts.fit).read_bytes()).hexdigest(),
        "git": version("git", "--version"),
        "jj": version(opts.jj, "--version") if opts.jj else None,
        "system": platform.platform(), "machine": platform.machine(),
        "cpus": os.cpu_count(), "load": round(os.getloadavg()[0], 1),
        "started": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "suite": opts.suite, "bad": opts.bad,
        **({"work": opts.work} if opts.suite == "compute" else {"test_seconds": opts.test_seconds}),
        "run": os.environ.get("BENCH_RUN"),
    }


def summary(files):
    """Medians and ranges, by system, over all result files, which are all of the same kind."""
    first = json.loads(Path(files[0]).read_text())["rows"][0]
    if "step" in first:
        return summary_everyday(files)
    if "loop_seconds" in first:
        return summary_agents(files)
    groups = {}
    for file in files:
        data = json.loads(Path(file).read_text())
        for r in data["rows"]:
            key = (data["about"]["system"].split("-")[0], r["agents"], data["about"]["bad"],
                   data["about"].get("suite", "sleep"))
            groups.setdefault(key, {}).setdefault(r["strategy"], []).append(r)
    for (system, agents, bad, suite), ways in sorted(groups.items()):
        print(f"\n{system}, {agents} agents, {bad} failing, suite: {suite}\n")
        print("| Strategy | Runs | Landed | Time, median | Time, range | Test runs, median "
              "| Test runs, range | Broken states |")
        print("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
        for way, rows in ways.items():
            took = [r["seconds"] for r in rows]
            runs = [r["test_runs"] for r in rows]
            landed = "/".join(map(str, sorted({r["landed"] for r in rows})))
            print(f"| {way} | {len(rows)} | {landed} | {statistics.median(took):.1f} s "
                  f"| {min(took):.1f}-{max(took):.1f} s | {statistics.median(runs):g} "
                  f"| {min(runs)}-{max(runs)} | {sum(r['broken_states'] for r in rows)} |")


def table(head, rows):
    print("| " + " | ".join(head) + " |\n| --- |" + " ---: |" * (len(head) - 1))
    for row in rows:
        print("| " + " | ".join(map(str, row)) + " |")


def by_system(files):
    """The rows of result files, for each system and size."""
    groups = {}
    for file in files:
        data = json.loads(Path(file).read_text())
        for row in data["rows"]:
            key = (data["about"]["system"].split("-")[0], row["files"])
            groups.setdefault(key, []).append((file, row))
    return sorted(groups.items())


def summary_everyday(files):
    """Medians over the machines, with the steps first at which fit does worst. `Behind` says on how
    many machines git or jj was faster."""
    for (system, size), all_ in by_system(files):
        steps = {}
        for _, row in all_:
            steps.setdefault(row["step"], []).append(row)
        rows = []
        for step, runs in steps.items():
            ms = {t: statistics.median(r[f"{t}_ms"] for r in runs) if runs[0][f"{t}_ms"] else None
                  for t in ("git", "jj", "fit")}
            ratios = [min(r[f"{t}_ms"] for t in ("git", "jj") if r[f"{t}_ms"]) / max(r["fit_ms"], 0.1)
                      for r in runs]
            rows.append((statistics.median(ratios), [
                step, *(f"{ms[t]:.1f} ms" if ms[t] else "-" for t in ("git", "jj", "fit")),
                f"{statistics.median(ratios):.2f} ({min(ratios):.2f}-{max(ratios):.2f})",
                f"{sum(r < 1 for r in ratios)} of {len(ratios)}"]))
        print(f"\n{system}, {size} files\n")
        table(["Step", "git", "jj", "fit", "Best other / fit", "Behind"],
              [row for _, row in sorted(rows, key=lambda r: r[0])])


def summary_agents(files):
    for (system, size), all_ in by_system(files):
        print(f"\n{system}, {size} files\n")
        ways = {}
        for _, row in all_:
            ways.setdefault((row["agents"], ("git", "jj", "fit").index(row["tool"])), []).append(row)
        rows = []
        for (agents, _), runs in sorted(ways.items()):
            def of(key):
                values = [r[key] for r in runs if r[key] is not None]
                return f"{round(statistics.median(values), 2):g} ({min(values):g}-{max(values):g})" if values else "-"

            total = lambda key: sum(r[key] for r in runs)
            rows.append([
                runs[0]["tool"], agents, of("workspaces_seconds"), of("workspaces_cpu"),
                of("loop_seconds"), of("loop_cpu"), of("status_ms"), of("save_ms"), of("save_worst_ms"),
                total("failed_commands"), total("failed_saves"),
                f"{total('lost_saves')} of {total('saves')}",
                sum(bool(r["problems"]) for r in runs)])
        table(["Tool", "Agents", "Workspaces, s", "CPU, s", "Loop, s", "CPU, s", "One status, ms",
               "One save, ms", "Slowest save, ms", "Failed commands", "Saves given up", "Lost saves",
               "Unsound"], rows)


def show(rows, header):
    if header:
        print("| " + " | ".join(k.replace("_", " ") for k in rows[0]) + " |")
        print("|" + " --- |" * len(rows[0]))
    for r in rows:
        print("| " + " | ".join(str(v) for v in r.values()) + " |", flush=True)


def main():
    os.environ["FIT_NO_UPDATE_NOTICE"] = "1"  # so that no run looks for updates meanwhile
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    p.add_argument("what", choices=["land", "break", "lose", "kill", "scale", "everyday", "agents",
                                    "space", "summary"])
    p.add_argument("results", nargs="*", help="files written with --json (summary)")
    p.add_argument("--fit", default=str(ROOT / "target/release/fit"))
    p.add_argument("--jj", default=shutil.which("jj"))
    p.add_argument("--agents", type=int, nargs="+", default=[1, 5, 20])
    p.add_argument("--bad", type=int, default=0, help="changes that fail the tests (land)")
    p.add_argument("--jobs", type=int, help="also land with this many tests at once (land)")
    p.add_argument("--only", help="strategies whose name contains this (land)")
    p.add_argument("--test-seconds", type=float, default=1)
    p.add_argument("--suite", choices=["sleep", "compute"], default="sleep",
                   help="tests that only wait, or that keep a core busy (land)")
    p.add_argument("--work", type=int, default=8, help="how much each test of `compute` does")
    p.add_argument("--trials", type=int, default=12)
    p.add_argument("--files", type=int, default=20000,
                   help="size of the repository (scale, everyday, agents, space)")
    p.add_argument("--rounds", type=int, default=9, help="runs of each step (everyday, agents)")
    p.add_argument("--saves", type=int, default=10, help="how often each agent saves (agents)")
    p.add_argument("--json", help="also write the results to this file")
    opts = p.parse_args()
    if opts.what == "summary":
        return summary(opts.results)
    if opts.suite == "compute" and opts.what != "land":
        p.error("--suite compute is only for land")
    opts.fit = str(Path(opts.fit).resolve())
    if opts.jj:
        opts.jj = str(Path(opts.jj).resolve())
    info = about(opts) if opts.json else None
    rows = globals()[f"bench_{opts.what}"](opts)
    if opts.json:
        Path(opts.json).write_text(json.dumps({"about": info, "rows": rows}, indent=2) + "\n")


if __name__ == "__main__":
    main()
