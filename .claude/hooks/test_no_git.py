"""Run with: python3 .claude/hooks/test_no_git.py"""

import json
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest

import no_git

REPO = "/Users/someone/fit"


def stopped(command, version=(0, 5), cwd=REPO):
    calls = no_git.git_calls(command, cwd)
    return [a[0] for a in calls if no_git.advice(a, version)]


class NoGit(unittest.TestCase):
    def test_finds_git_wherever_a_command_can_start(self):
        for command in [
            "git push", "cd src && git push", "ls; git push", "ls | git push",
            "ls\ngit push", "A=1 git push", "if git push; then ls; fi", "(git push)",
            'echo "$(git push)"', "x=$(git push)", "echo `git push`", "/usr/bin/git push",
            "git -c a=b --no-pager push", "git -C /Users/someone/fit push",
            "timeout 9 git push", "bash -c 'git push'", "cat <<E\nit's\nE\ngit push",
            "ls # it's\ngit push", "(cd /tmp/x && ls); git push",
            # Behind redirects, options of other commands, and other shells
            "2>/dev/null git push", ">f git push", "git push &>/dev/null", "ls 2>&1 | git push",
            "env -i A=1 git push", "sudo -u x git push", "ls | xargs -n1 git push",
            "timeout -k 5 9 git push", "time -p git push", "nice git push",
            'bash -lc "git push"', 'eval "git push"', "bash <<E\ngit push\nE",
            "cat <<E\n$(git push)\nE", 'echo "`git push`"', "find . -exec git push {} \\;",
            "case x in x) git push;; esac", "f() { git push; }", "diff <(git push) b",
            "echo $'it\\'s'; git push", "echo $((1<<2))\ngit push", "((x = 1 << 2))\ngit push",
            "for d in /tmp/a .; do git -C $d push; done",
        ]:
            self.assertEqual(stopped(command), ["push"], command)

    def test_ignores_git_that_is_only_mentioned(self):
        for command in [
            "echo git push", "fit land -m 'use git push'", "grep 'git push' README.md",
            "cat > f <<'E'\ngit push\nE", "ls # git push", "fit git push", "cat .git/config",
            'fit land -m "x" --verify "git push"', "cargo test git", "git",
            "git --version", "command -v git", "which git", "ls > git push",
            'cat <<"E O"\ngit push\nE O', "cat <<-E\n\tgit push\n\tE", "ls a \\\n git push",
            "cat <<'E'\n$(git push)\nE", "bash x.sh <<'E'\nhello\nE",
        ]:
            self.assertEqual(stopped(command), [], command)

    def test_leaves_temporary_directories_alone(self):
        for command in [
            "cd /tmp/x && git push", "git -C /tmp/x push", "S=/tmp/x; cd $S/a; git push",
            'S=/tmp/x\ngit -C "$S/a" push', "git init -q /tmp/x", "git clone . /tmp/x",
        ]:
            self.assertEqual(stopped(command), [], command)
        self.assertEqual(stopped("git push", cwd="/tmp/x"), [])
        self.assertEqual(stopped("cd $UNKNOWN_DIR && git push"), ["push"])
        self.assertEqual(stopped("cd /tmp/x/../../Users && git push"), ["push"])

    def test_understands_which_directory_is_meant(self):
        for command in [
            "cd /tmp/x 2>/dev/null && git push", "cd /tmp/x || exit 1; git push",
            "cd -- /tmp/x && (git push)", "pushd /tmp/x && git push", "cd /tmp && git push",
            "cd /tmp/x && bash -c 'git push'", "cd /tmp/x && ls | cat; git push",
            "T=$(mktemp -d); cd $T; git push", 'T=$(mktemp -d) && git -C "$T" push',
            'cd "$(mktemp -d)" && git push', "export T=/tmp/x; git -C $T push",
            "for d in /tmp/a /tmp/b; do git -C $d push; done",
            "git --git-dir=/tmp/x/.git push", "git --git-dir /tmp/x/.git push",
            "GIT_DIR=/tmp/x/.git git push", "git init /tmp/x -b main", "cd /tmp && git clone u",
            "git clone /Users/a /tmp/x --depth 1", "git clone --depth 1 u /tmp/x",
        ]:
            self.assertEqual(stopped(command), [], command)
        for command in [
            "cd /tmp/x || git push", "cd /tmp/x & git push", "cd /tmp/x && ls & git push",
            "cd /tmp/x | true; git push", "true | cd /tmp/x; git push",
            "cd /tmp/x; cd -; git push", "cd /tmp/x; cd; git push",
            "pushd /tmp/x; popd; git push", "git -C /tmp/x -C /Users/someone/fit push",
            "cd /tmp/x; GIT_DIR=/Users/someone/fit/.git git push",
            "export GIT_DIR=/Users/someone/fit/.git; cd /tmp/x; git push",
            "GIT_DIR=/tmp/x/.git git log; git push", "git init /tmp/x; git push",
            "git --work-tree /tmp/x push", "T=$(mktemp -d here.XXXX); cd $T; git push",
        ]:
            self.assertIn("push", stopped(command), command)
        self.assertEqual(stopped("git clone /tmp/x"), ["clone"])
        self.assertEqual(stopped("git init -b /tmp/x"), ["init"])

    def test_one_allowed_call_does_not_hide_another(self):
        done = self.run_hook("git push origin main; git push origin v0.4.0", "0.4.0")
        self.assertEqual(done.returncode, 2)
        self.assertIn("use fit push", done.stderr)

    def test_the_hook_as_claude_code_runs_it(self):
        self.assertEqual(self.run_hook("git log", "0.4.0").returncode, 0)
        done = self.run_hook("git log; git ls-files", "0.5.0")
        self.assertEqual(done.returncode, 2)
        self.assertIn("git log: use fit history", done.stderr)
        self.assertIn("git ls-files: use fit git ls-files", done.stderr)
        done = self.run_hook("git ls-files; git bundle", "0.7.0")
        self.assertEqual(done.returncode, 2)
        self.assertIn("git ls-files: use fit files", done.stderr)
        self.assertNotIn("fit git", done.stderr)
        for command in ["echo 'unclosed; git push", None]:
            done = self.run_hook(command, "0.5.0")
            self.assertEqual((done.returncode, done.stderr), (0, ""), command)

    def run_hook(self, command, version):
        with tempfile.TemporaryDirectory() as bin:
            fit = pathlib.Path(bin, "fit")
            fit.write_text(f"#!/bin/sh\necho fit {version}\n")
            fit.chmod(0o755)
            return subprocess.run(
                [sys.executable, "-I", no_git.__file__], capture_output=True, text=True,
                input=json.dumps({"cwd": REPO, "tool_input": {"command": command} if command else {}}),
                env=os.environ | {"PATH": bin + ":" + os.environ["PATH"]})

    def test_with_fit_0_4_only_stops_what_it_replaces(self):
        old = (0, 4)
        for command in ["push origin main", "fetch", "merge --ff-only origin/main", "commit"]:
            self.assertEqual(len(stopped("git " + command, old)), 1, command)
        for command in ["status", "log", "tag v1", "push origin v0.4.0", "merge origin/main",
                        "config user.email", "push origin --delete x"]:
            self.assertEqual(stopped("git " + command, old), [], command)

    def test_without_a_known_fit_stops_nothing(self):
        self.assertEqual(stopped("git push", ()), [])


if __name__ == "__main__":
    unittest.main()
