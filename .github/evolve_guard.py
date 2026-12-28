"""Refuse pull requests made by `fit evolve` that change what judges them.

fit refuses to land such changes, but that is on the computer of whoever made them. The
rules are those of the branch that the pull request is for: evolve_guard.py <that commit>
"""

import json
import subprocess
import sys


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout


def within(file, places):
    return any(file == p.rstrip("/") or file.startswith(p.rstrip("/") + "/") for p in places)


base = sys.argv[1]
rules = json.loads(git("show", f"{base}:.fit/evolve.json"))
refused = []
for line in git("diff", "--numstat", "--no-renames", "-z", f"{base}...HEAD").split("\0"):
    if line:
        _, removed, file = line.split("\t", 2)
        if within(file, rules["protected"]) or (within(file, rules["add_only"]) and removed != "0"):
            refused.append(file)
if refused:
    sys.exit("only a person may change these, in a pull request of their own: " + ", ".join(refused))
