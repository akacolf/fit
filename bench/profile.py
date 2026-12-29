#!/usr/bin/env python3
"""Where the commands that only look spend their time. Linux only, as it needs perf and strace.

    bench/profile.py --files 10000

Build fit with CARGO_PROFILE_RELEASE_STRIP=none CARGO_PROFILE_RELEASE_DEBUG=1 first.
"""

import argparse
import os
import shutil
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

from bench import ROOT, big_repo, run

COMMANDS = [["--version"], ["history", "--limit", "20"], ["files"], ["status"], ["diff"],
            ["grep", "value 77$"]]


def main():
    os.environ["FIT_NO_UPDATE_NOTICE"] = "1"
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    p.add_argument("--fit", default=str(ROOT / "target/release/fit"))
    p.add_argument("--files", type=int, default=10000)
    p.add_argument("--runs", type=int, default=40)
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
        for command in COMMANDS:
            print(f"\n==== fit {' '.join(command)}", flush=True)
            # With an edit that is not saved yet each time, as when someone works.
            loop = (f"for i in $(seq {opts.runs}); do echo \"edit $i $$\" >p0/m0/0.txt; "
                    "\"$0\" \"$@\" >/dev/null; done")
            subprocess.run(["perf", "record", "-q", "-F", "9999", "-g", "-o", data, "sh", "-c", loop,
                            fit, *command], cwd=ws, check=True, stderr=subprocess.DEVNULL)
            for title, options in (("self", ["--no-children"]), ("with callees", ["--children"])):
                print(f"-- {title}", flush=True)
                out = subprocess.run(
                    ["perf", "report", "-i", data, "--comm", "fit", "--stdio", "-g", "none",
                     "--percent-limit", "1", *options], capture_output=True, text=True).stdout
                lines = [l[:150] for l in out.splitlines() if l.strip() and l[0] != "#"]
                print("\n".join(lines[:45]), flush=True)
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
