"""Run with: python3 .claude/hooks/test_no_git.py"""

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
        ]:
            self.assertEqual(stopped(command), ["push"], command)

    def test_ignores_git_that_is_only_mentioned(self):
        for command in [
            "echo git push", "fit land -m 'use git push'", "grep 'git push' README.md",
            "cat > f <<'E'\ngit push\nE", "ls # git push", "fit git push", "cat .git/config",
            'fit land -m "x" --verify "git push"', "cargo test git", "git",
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
