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

from bench import ROOT, FitVerify, GitLock, Setup, big_repo, git, run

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


def with_branches(home, repo):
    """Two branches with 50 files that differ, and a file that many commits changed."""
    commits, parent, lines = [], "refs/heads/main^0", [f"line {n}" for n in range(200)]
    for k in range(1000):
        path, text = "p0/m0/0.txt", f"change {k}\n"
        if k % 5 == 0:
            lines[k // 5] = f"line {k // 5}, change {k}"
            path, text = "p0/m0/story.txt", "\n".join(lines) + "\n"
        commits.append(("main", f"change {k}", {path: text}))
    for side in ("left", "right"):
        texts = {f"p{i // 5000}/m{i // 100 % 50}/{i}.txt": f"{side} side\n" + f"value {i}\n" * 170
                 for i in range(3, 10000, 200)}
        commits.append((side, side, texts))
    out = []
    for n, (branch, message, texts) in enumerate(commits):
        out.append(f"commit refs/heads/{branch}\nmark :{n + 1}\n"
                   f"committer Bench <bench@example.com> {1000 + n} +0000\n"
                   f"data {len(message)}\n{message}\nfrom {parent}\n")
        out += [f"M 100644 inline {path}\ndata {len(text)}\n{text}\n" for path, text in texts.items()]
        parent = f":{min(n + 1, 1000)}"
    run(repo, "git", "checkout", "-q", "--detach")
    subprocess.run(["git", "fast-import", "--quiet"], cwd=repo, input="".join(out).encode(), check=True)
    run(repo, "git", "checkout", "-q", "main")
    git(home, "clone", "-q", "--bare", repo, "hub.git")
    git(home / "hub.git", "repack", "-adq")


def other_steps(home, fit, data, only, runs=20):
    """What is done with other branches and other repositories, compared with git."""
    hub = home / "hub.git"
    steps = {
        "clone": ([fit, "clone", hub, "{to}"], ["git", "clone", "-q", hub, "{to}"]),
        "switch": ([fit, "switch", "{side}"], ["git", "switch", "-q", "{side}"]),
        "why": ([fit, "why", "p0/m0/story.txt:60"], ["git", "blame", "-L60,60", "p0/m0/story.txt"]),
        "compare": ([fit, "diff", "--all", "left", "right"], ["git", "diff", "left", "right"]),
    }
    trees = {"fit": home / "hub-fit", "git": home / "hub-git"}
    for tree in trees.values():
        git(home, "clone", "-q", hub, tree)
        for side in ("left", "right"):
            git(tree, "branch", "-q", side, f"origin/{side}")
    count = 0

    def line(command, tool):
        nonlocal count
        count += 1
        to, side = home / f"new-{count}", ("left", "right")[count // 2 % 2]
        return [str(a).format(to=to, side=side) for a in command], home if "{to}" in command else trees[tool]

    for name, (ours, theirs) in steps.items():
        if only and name not in only:
            continue
        print(f"\n==== {name}", flush=True)
        took = {"fit": [], "git": []}
        for i in range(runs + 1):
            for tool, command in (("fit", ours), ("git", theirs)):
                args, cwd = line(command, tool)
                start = time.monotonic()
                subprocess.run(args, cwd=cwd, stdout=subprocess.DEVNULL, check=True)
                took[tool].append(time.monotonic() - start)
                if name == "clone":
                    shutil.rmtree(args[-1])
        for tool, all_of in took.items():
            print(f"{name}, {tool}: {statistics.median(all_of[1:]) * 1000:.1f} ms", flush=True)
        # One recording of several runs, as each is short.
        script, cwd = "", None
        for _ in range(4 if name == "clone" else 20):
            args, cwd = line(ours, "fit")
            count += 1  # the other side next time
            script += " ".join(map(str, args)) + " >/dev/null\n"
        subprocess.run(["perf", "record", "-q", "-F", "9999", "-g", "-o", data, "sh", "-c", script],
                       cwd=cwd, check=True, stderr=subprocess.DEVNULL)
        hottest(data, 60)
        for tool, command in (("fit", ours), ("git", theirs)):
            args, cwd = line(command, tool)
            calls = subprocess.run(["strace", "-f", "-c", "-U", "calls,name", *args], cwd=cwd,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
            print(f"-- calls of {tool}\n" + "\n".join(calls.stderr.splitlines()[:18]), flush=True)
        args, cwd = line(ours, "fit")
        waits = subprocess.run(["strace", "-f", "-r", "-T", "-e", "trace=fsync,fdatasync,rename", *args],
                               cwd=cwd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        print("\n".join(l[:170] for l in waits.stderr.splitlines()), flush=True)


OTHER = ["clone", "switch", "why", "compare"]


def renamed(ws, fit, files, data, runs=30):
    """The status after ten files got new names, compared with git."""
    print("\n==== renamed", flush=True)

    def batch(k):
        """Ten files that had no part in it before, as what was written again has to be read again."""
        paths = [ws / f"p{i // 5000}/m{i // 100 % 50}/{i}.txt" for i in range(k, files, files // 10)]
        return ({path: path.read_bytes() for path in paths},
                [path.with_name(f"{path.stem}-moved.txt") for path in paths])

    count = iter(range(1, files // 10))
    tools = {"fit": [fit, "status"], "git": ["git", "status"]}
    took = {tool: [] for tool in tools}
    for _ in range(runs):
        for tool, line in tools.items():
            texts, moved = batch(next(count))
            for old, new in zip(texts, moved):
                old.rename(new)
            start = time.monotonic()
            subprocess.run(line, cwd=ws, stdout=subprocess.DEVNULL, check=True)
            took[tool].append(time.monotonic() - start)
            for (old, text), new in zip(texts.items(), moved):
                new.unlink()
                old.write_bytes(text)
            subprocess.run(line, cwd=ws, stdout=subprocess.DEVNULL, check=True)
    for tool, all_of in took.items():
        print(f"renamed, {tool}: {statistics.median(all_of) * 1000:.1f} ms", flush=True)
    script = ""
    for _ in range(runs):
        texts, moved = batch(next(count))
        script += "".join(f"mv {old} {new}\n" for old, new in zip(texts, moved)) + f"{fit} status >/dev/null\n"
        script += "".join(f"cp {new} {old}; rm {new}\n" for old, new in zip(texts, moved))
        script += f"{fit} status >/dev/null\n"
    subprocess.run(["perf", "record", "-q", "-F", "9999", "-g", "-o", data, "sh", "-c", script],
                   cwd=ws, check=True, stderr=subprocess.DEVNULL)
    hottest(data, 60)
    # Some rounds, as only some of them may write something.
    for _ in range(4):
        texts, moved = batch(next(count))
        for old, new in zip(texts, moved):
            old.rename(new)
        calls = subprocess.run(["strace", "-f", "-c", "-U", "calls,name", fit, "status"], cwd=ws,
                               stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        print("\n".join(calls.stderr.splitlines()[:22]), flush=True)
        for (old, text), new in zip(texts.items(), moved):
            new.unlink()
            old.write_bytes(text)
        subprocess.run([fit, "status"], cwd=ws, stdout=subprocess.DEVNULL, check=True)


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
        if not opts.only or "renamed" in opts.only:
            renamed(ws, fit, opts.files, data)
        if not opts.only or set(opts.only) & set(OTHER):
            with_branches(home, repo)
            other_steps(home, fit, data, opts.only)
    finally:
        shutil.rmtree(home, ignore_errors=True)


if __name__ == "__main__":
    main()
