#!/usr/bin/env python3
"""Record docs/demo.svg: five agents land at the same moment, and one of them broke the tests.

    docs/demo.py [--fit <path>]

It runs fit for real in a temporary repository, and draws what each command printed at the time
when it did. Nothing is sped up or written by hand. Needs only Python 3, git and fit.
"""

import argparse
import re
import shutil
import subprocess
import tempfile
import threading
import time
from html import escape
from pathlib import Path

APP = '''def total(prices):
    return sum(prices)
'''
TEST = '''import unittest
from app import total


class Test(unittest.TestCase):
    def test_total(self):
        self.assertEqual(total([1, 2, 3]), 6)


unittest.main()
'''
CHECK = "python3 test.py"
# Workspace, message, file and contents. The fourth one breaks the tests.
AGENTS = [
    ("login", "Add login", "login.py", "def login(user):\n    return bool(user)\n"),
    ("search", "Add search", "search.py", "def search(items, word):\n    return [i for i in items if word in i]\n"),
    ("export", "Add export", "export.py", "def export(rows):\n    return '\\n'.join(rows)\n"),
    ("discount", "Add discount", "app.py", APP.replace("sum(prices)", "sum(prices) * 0.9")),
    ("profile", "Add profile", "profile_page.py", "def profile(user):\n    return {'name': user}\n"),
]
WIDTH, LINE, LEFT, TOP, HOLD = 960, 22, 24, 62, 6


def run(cwd, *args, ok=True):
    p = subprocess.run(args, cwd=cwd, text=True, stdin=subprocess.DEVNULL,
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if ok and p.returncode:
        raise SystemExit(f"{args} failed:\n{p.stdout}")
    return p


def record(fit):
    home = Path(tempfile.mkdtemp(prefix="fit-demo-")).resolve()
    try:
        repo = home / "shop"
        repo.mkdir()
        run(repo, "git", "init", "-q", "-b", "main")
        for key, value in {"user.name": "Demo", "user.email": "demo@example.com",
                           "commit.gpgsign": "false"}.items():
            run(repo, "git", "config", key, value)
        (repo / "app.py").write_text(APP)
        (repo / "test.py").write_text(TEST)
        run(repo, "git", "add", ".")
        run(repo, "git", "commit", "-qm", "Start the shop")
        for name, _, file, text in AGENTS:
            run(repo, fit, "spawn", name)
            (home / "shop.fit" / name / file).write_text(text)
        barrier = threading.Barrier(len(AGENTS) + 1)
        results = {}

        def agent(name, message):
            barrier.wait()
            p = run(home / "shop.fit" / name, fit, "land", "-m", message, "--verify", CHECK, ok=False)
            results[name] = (time.monotonic(), p.returncode, p.stdout)

        threads = [threading.Thread(target=agent, args=a[:2]) for a in AGENTS]
        for t in threads:
            t.start()
        barrier.wait()
        start = time.monotonic()
        for t in threads:
            t.join()
        results = {n: (at - start, code, out) for n, (at, code, out) in results.items()}
        return results, run(repo, fit, "history", "main").stdout, run(repo, "python3", "-B", "test.py").returncode
    finally:
        shutil.rmtree(home, ignore_errors=True)


def first(out):
    """The line that says what happened."""
    lines = [l for l in out.splitlines() if re.match(r"landed|error", l)]
    return (lines or out.splitlines())[0]


def cut(text, most=106):
    return text if len(text) <= most else text[: most - 1] + "…"


def draw(results, history):
    rows = [(0, "dim", "# Five agents finish at the same moment. One of them broke the tests.")]
    began = 1.5
    for name, message, *_ in AGENTS:
        rows.append((began, "", f'{name:<9}$ fit land -m "{message}" --verify "{CHECK}"'))
        at, code, out = results[name]
        rows.append((began + at, "bad" if code else "good", " " * 9 + cut(first(out), 97)))
    end = began + max(r[0] for r in results.values())
    rows.append((end + 1, "", ""))
    rows.append((end + 1, "", "$ fit history main"))
    rows += [(end + 1.4, "", cut(l)) for l in history.splitlines() if l.strip()]
    whole = end + 1.4 + HOLD
    height = TOP + LINE * len(rows) + 14
    style = [
        "text{font:14px ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;fill:#d6dbe1;white-space:pre}",
        ".dim{fill:#8b949e}.good{fill:#7ee787}.bad{fill:#ff938a}",
    ]
    body = []
    for i, (at, kind, text) in enumerate(rows):
        if not text:
            continue
        if at:
            p = 100 * at / whole
            style.append(f"@keyframes k{i}{{0%,{p:.2f}%{{opacity:0}}{p + 0.01:.2f}%,100%{{opacity:1}}}}"
                         f"#l{i}{{animation:k{i} {whole:.2f}s infinite}}")
        body.append(f'<text id="l{i}" class="{kind}" x="{LEFT}" y="{TOP + LINE * i}" '
                    f'xml:space="preserve">{escape(text)}</text>')
    style.append("@media(prefers-reduced-motion:reduce){text{animation:none!important}}")
    dots = "".join(f'<circle cx="{24 + 20 * i}" cy="22" r="6" fill="#3d444d"/>' for i in range(3))
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {WIDTH} {height}" width="{WIDTH}" '
            f'height="{height}" role="img"><title>Five agents land at once with fit; the one that broke '
            f'the tests is refused</title><style>{"".join(style)}</style>'
            f'<rect width="{WIDTH}" height="{height}" rx="10" fill="#0d1117"/>{dots}\n'
            + "\n".join(body) + "\n</svg>\n")


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    p.add_argument("--fit", default=shutil.which("fit"))
    p.add_argument("--output", default=str(Path(__file__).resolve().parent / "demo.svg"))
    opts = p.parse_args()
    if not opts.fit:
        p.error("fit is not on the PATH: name it with --fit")
    results, history, broken = record(str(Path(opts.fit).resolve()))
    for name, (at, code, out) in results.items():
        print(f"{at:5.1f} s  {name}: exit {code}\n{out}")
    print(history)
    refused = [n for n, (_, code, _) in results.items() if code]
    if refused != ["discount"] or broken:
        raise SystemExit(f"this went differently than the demo says: refused {refused}")
    Path(opts.output).write_text(draw(results, history))


if __name__ == "__main__":
    main()
