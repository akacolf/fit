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

from bench import ROOT, big_repo, run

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
