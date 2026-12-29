#!/usr/bin/env python3
"""Compare ways for many agents to share one repository. See README.md.

    bench/bench.py land    # throughput and test runs
    bench/bench.py break   # does the target branch ever break?
    bench/bench.py lose    # what survives a wiped working tree?
    bench/bench.py kill    # what survives kill -9 during a landing?
    bench/bench.py scale   # how long do commands take in a big repository?
    bench/bench.py everyday  # the same everyday steps, with git and with fit
    bench/bench.py summary results/*.json   # medians of several runs of land

Needs only Python 3, git and fit; Jujutsu is included if there is a `jj`.
No AI is involved: the agents are scripts, so anyone can repeat this.
"""

import argparse
import hashlib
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

    def used():
        now = resource.getrusage(resource.RUSAGE_CHILDREN)
        return now.ru_utime + now.ru_stime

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

    def used():
        now = resource.getrusage(resource.RUSAGE_CHILDREN)
        return now.ru_utime + now.ru_stime

    def timed(cwd, commands):
        start, before = time.monotonic(), used()
        for command in commands:
            run(cwd, *command)
        return time.monotonic() - start, used() - before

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
        return rows
    finally:
        shutil.rmtree(home, ignore_errors=True)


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
    """Medians and ranges of `land`, by system, over all result files."""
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


def show(rows, header):
    if header:
        print("| " + " | ".join(k.replace("_", " ") for k in rows[0]) + " |")
        print("|" + " --- |" * len(rows[0]))
    for r in rows:
        print("| " + " | ".join(str(v) for v in r.values()) + " |", flush=True)


def main():
    os.environ["FIT_NO_UPDATE_NOTICE"] = "1"  # so that no run looks for updates meanwhile
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    p.add_argument("what", choices=["land", "break", "lose", "kill", "scale", "everyday", "space", "summary"])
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
    p.add_argument("--files", type=int, default=20000, help="size of the repository (scale, everyday, space)")
    p.add_argument("--rounds", type=int, default=9, help="runs of each step (everyday)")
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
