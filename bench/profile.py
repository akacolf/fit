#!/usr/bin/env python3
"""Where commands spend their time. Linux only, as it needs perf and strace.

    bench/profile.py --files 10000

Build fit with CARGO_PROFILE_RELEASE_STRIP=none CARGO_PROFILE_RELEASE_DEBUG=1 first.
"""

import argparse
import os
import resource
import shutil
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

from bench import ROOT, FitVerify, GitLock, Setup, big_repo, run

COMMANDS = [["--version"], ["history", "--limit", "20"], ["files"], ["status"], ["diff"],
            ["grep", "value 77$"]]


def hottest(data, lines=45):
    for title, options in (("self", ["--no-children"]), ("with callees", ["--children"])):
        print(f"-- {title}", flush=True)
        out = subprocess.run(
            ["perf", "report", "-i", data, "--comm", "fit", "--stdio", "-g", "none",
             "--percent-limit", "1", *options], capture_output=True, text=True).stdout
        found = [l[:150] for l in out.splitlines() if l.strip() and l[0] != "#"]
        print("\n".join(found[:lines]), flush=True)


def making(home, repo, fit, data, rounds=9):
    """Making a workspace, which writes every file."""
    print("\n==== fit start", flush=True)
    # Git writes with one thread unless told otherwise.
    tools = ("git", "git-all-cores", "fit")
    took, cpu = {tool: [] for tool in tools}, {tool: [] for tool in tools}
    for i in range(rounds):
        for tool in tools if i % 2 else tools[::-1]:
            name = f"{tool}{i}"
            plain = ["worktree", "add", "-q", "-b", name, home / name, "main"]
            line = {"git": ["git", *plain],
                    "git-all-cores": ["git", "-c", "checkout.workers=0", *plain],
                    "fit": [fit, "start", name, "--from", "main"]}[tool]
            before, begin = resource.getrusage(resource.RUSAGE_CHILDREN), time.monotonic()
            subprocess.run(line, cwd=repo, check=True, stdout=subprocess.DEVNULL)
            took[tool].append(time.monotonic() - begin)
            after = resource.getrusage(resource.RUSAGE_CHILDREN)
            cpu[tool].append((after.ru_utime - before.ru_utime, after.ru_stime - before.ru_stime))
            shutil.rmtree(home / "proj.fit" / name if tool == "fit" else home / name)
    for tool, all_of in took.items():
        user, system = (statistics.median(c[i] for c in cpu[tool]) * 1000 for i in (0, 1))
        print(f"start, {tool}: {statistics.median(all_of) * 1000:.0f} ms "
              f"({min(all_of) * 1000:.0f} to {max(all_of) * 1000:.0f}), "
              f"cpu {user:.0f} user, {system:.0f} system", flush=True)
    subprocess.run(["perf", "record", "-q", "-F", "4999", "-g", "-o", data, fit, "start", "perf",
                    "--from", "main"], cwd=repo, check=True, stdout=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL)
    hottest(data, 60)
    calls = subprocess.run(["strace", "-f", "-c", "-U", "calls,name", fit, "start", "traced",
                            "--from", "main"], cwd=repo, stdout=subprocess.DEVNULL,
                           stderr=subprocess.PIPE, text=True)
    print("\n".join(calls.stderr.splitlines()[:24]), flush=True)
    # When it waits for the disk, and how long.
    waits = subprocess.run(["strace", "-f", "-r", "-T", "-e", "trace=fsync,fdatasync,execve,rename,mkdir",
                            fit, "start", "waits", "--from", "main"], cwd=repo,
                           stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
    print("\n".join(l[:170] for l in waits.stderr.splitlines() if "/p" not in l), flush=True)
    for name in ("perf", "traced", "waits"):
        shutil.rmtree(home / "proj.fit" / name)


def landing(fit, rounds=20):
    """What one agent waits for besides the tests, in the small repository of `bench.py land`."""
    print("\n==== fit land --verify", flush=True)
    opts = argparse.Namespace(fit=fit, suite="sleep")
    # The time that tests take decides how soon a loop that looks now and then sees their end.
    for seconds in (0, 0.3, 1):
        for first in (True, False):
            took = {"git": [], "fit": []}
            s = None
            for i in range(rounds if seconds < 1 else rounds // 2):
                if first or not s:
                    if s:
                        s.close()
                    s = Setup(opts)
                    ways = {"git": GitLock(s), "fit": FitVerify(s)}
                    if not first:
                        ways["fit"].land(ways["fit"].prepare("warm", "warm"), "true")
                for tool in list(ways)[::1 if i % 2 else -1]:
                    ws = ways[tool].prepare(f"{tool}{i}", f"{tool}-{i}")
                    begin = time.monotonic()
                    assert ways[tool].land(ws, s.check(seconds))
                    took[tool].append(time.monotonic() - begin - seconds)
            s.close()
            which = "the first landing" if first else "a later one"
            for tool, all_of in took.items():
                print(f"tests of {seconds} s, {which}, {tool}: {statistics.median(all_of) * 1000:.0f} ms "
                      f"more ({min(all_of) * 1000:.0f} to {max(all_of) * 1000:.0f})", flush=True)
    s = Setup(opts)
    way = FitVerify(s)
    for name in ("first", "later"):
        ws = way.prepare(name, name)
        waits = subprocess.run(
            ["strace", "-f", "-r", "-T", "-e",
             "trace=fsync,fdatasync,execve,rename,mkdir,clone3,exit_group,flock,unlink,wait4,waitid",
             fit, "land", "-m", "x", "--verify", "sleep 0.3"],
            cwd=ws, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        print(f"-- {name}\n" + "\n".join(l[:170] for l in waits.stderr.splitlines()), flush=True)
    s.close()


def main():
    os.environ["FIT_NO_UPDATE_NOTICE"] = "1"
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    p.add_argument("--fit", default=str(ROOT / "target/release/fit"))
    p.add_argument("--files", type=int, default=10000)
    p.add_argument("--runs", type=int, default=40)
    p.add_argument("--only", nargs="*", default=[], metavar="COMMAND",
                   help="such as `start files`; all of them unless given")
    opts = p.parse_args()
    fit = str(Path(opts.fit).resolve())
    home = Path(tempfile.mkdtemp(prefix="fit-profile-")).resolve()
    data = home / "perf.data"
    try:
        if not opts.only or "land" in opts.only:
            landing(fit)
        repo = big_repo(home, opts.files)
        run(repo, fit, "start", "by-fit", "--from", "main")
        ws = home / "proj.fit/by-fit"
        time.sleep(1.1)  # git does not trust files as new as its index
        run(ws, fit, "status")
        if not opts.only or "start" in opts.only:
            making(home, repo, fit, data)
        for command in COMMANDS:
            if opts.only and command[0] not in opts.only:
                continue
            print(f"\n==== fit {' '.join(command)}", flush=True)
            # With an edit that is not saved yet each time, as when someone works.
            loop = (f"for i in $(seq {opts.runs}); do echo \"edit $i $$\" >p0/m0/0.txt; "
                    "\"$0\" \"$@\" >/dev/null; done")
            subprocess.run(["perf", "record", "-q", "-F", "9999", "-g", "-o", data, "sh", "-c", loop,
                            fit, *command], cwd=ws, check=True, stderr=subprocess.DEVNULL)
            hottest(data)
            subprocess.run(["perf", "stat", "-r", str(opts.runs), "-e", "task-clock,page-faults",
                            fit, *command], cwd=ws, stdout=subprocess.DEVNULL)
            tools = {"fit": [fit, *command]}
            if command[0] in ("status", "diff", "files"):
                tools["git"] = ["git", {"files": "ls-files"}.get(command[0], command[0])]
            took = {tool: [] for tool in tools}
            for i in range(opts.runs):
                for tool, line in tools.items():
                    (ws / "p0/m0/0.txt").write_text(f"edit {i} {tool}\n")
                    start = time.monotonic()
                    subprocess.run(line, cwd=ws, stdout=subprocess.DEVNULL)
                    took[tool].append(time.monotonic() - start)
            for tool, all_of in took.items():
                print(f"after an edit, {tool}: {statistics.median(all_of) * 1000:.2f} ms")
            (ws / "p0/m0/0.txt").write_text("edit for strace\n")
            calls = subprocess.run(["strace", "-f", "-c", "-U", "calls,name", fit, *command], cwd=ws,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
            print("\n".join(calls.stderr.splitlines()[:16]), flush=True)
    finally:
        shutil.rmtree(home, ignore_errors=True)


if __name__ == "__main__":
    main()
