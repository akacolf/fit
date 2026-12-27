"""Claude Code hook: stop `git` in this repository and name the fit command instead.

It catches habits, not tricks: a command it cannot read is let through. Git stays
free in temporary directories, where fit's own behavior is tried out. With a fit
older than 0.5.0, git commands that fit cannot replace yet are let through too.
"""

import json
import os
import re
import subprocess
import sys

# What fit 0.4.0 already does.
SINCE_0_4 = {
    "add": "fit checkpoint",
    "blame": "fit why <file>:<line>",
    "branch": "fit branch",
    "commit": "fit checkpoint, then fit land",
    "fetch": "fit fetch",
    "merge": "fit pull",
    "pull": "fit pull",
    "push": "fit push",
    "rebase": "fit sync",
    "reset": "fit undo",
    "stash": "fit checkpoint",
    "worktree": "fit spawn, fit list or fit drop",
}
SINCE_0_5 = SINCE_0_4 | {
    "bisect": "fit bisect",
    "checkout": "fit switch or fit restore",
    "cherry-pick": "fit pick",
    "clone": "fit clone",
    "config": "fit config",
    "diff": "fit diff",
    "init": "fit init",
    "log": "fit history",
    "merge": "fit merge",
    "remote": "fit remote",
    "restore": "fit restore",
    "revert": "fit revert",
    "show": "fit show",
    "status": "fit status",
    "switch": "fit switch",
    "tag": "fit tag",
}
# Words that can stand before the command that really runs.
PREFIXES = {"!", "{", "if", "then", "elif", "else", "while", "until", "do", "time",
            "command", "exec", "env", "nohup", "sudo", "xargs", "builtin"}
SHELLS = {"sh", "bash", "zsh"}
ASSIGNMENT = re.compile(r"([A-Za-z_]\w*)=(.*)", re.S)
HEREDOC = re.compile(r"<<(-?)[ \t]*(['\"]?)([\w.-]+)\2")


def closing(text, i):
    """The index of the `)` that ends the `$(` whose contents start at `i`."""
    depth, quote = 1, ""
    while i < len(text):
        c = text[i]
        if c == "\\" and quote != "'":
            i += 1
        elif quote:
            quote = "" if c == quote else quote
        elif c in "'\"":
            quote = c
        elif c in "()":
            depth += 1 if c == "(" else -1
            if not depth:
                return i
        i += 1
    raise ValueError("unclosed $(")


def parse(text):
    """Yield "(", ")" and simple commands, as lists of words, in order."""
    words, word, pending = [], None, []
    i = 0
    while i <= len(text):
        c = text[i] if i < len(text) else "\n"
        if c == "\\":
            if text[i + 1 : i + 2] != "\n":
                word = (word or "") + text[i + 1 : i + 2]
            i += 2
            continue
        if c == "'":
            end = text.index("'", i + 1)
            word = (word or "") + text[i + 1 : end]
            i = end + 1
            continue
        if c == '"':
            word, i = word or "", i + 1
            while text[i] != '"':
                if text[i] == "\\":
                    word, i = word + text[i + 1], i + 2
                elif text.startswith("$(", i):
                    end = closing(text, i + 2)
                    yield from ["(", *parse(text[i + 2 : end]), ")"]
                    word, i = word + "$()", end + 1
                else:
                    word, i = word + text[i], i + 1
            i += 1
            continue
        if text.startswith("$(", i):
            end = closing(text, i + 2)
            yield from ["(", *parse(text[i + 2 : end]), ")"]
            word, i = (word or "") + "$()", end + 1
            continue
        if text.startswith("<<<", i):
            i += 3
            continue
        heredoc = HEREDOC.match(text, i)
        if heredoc:
            pending.append((heredoc[1], heredoc[3]))
            i = heredoc.end()
            continue
        if c == "#" and word is None:
            end = text.find("\n", i)
            i = len(text) if end < 0 else end
            continue
        if c in " \t\n;&|()`":
            if word is not None:
                words.append(word)
                word = None
            if c not in " \t":
                if words:
                    yield words
                words = []
            if c in "()":
                yield c
            if c == "\n":
                for dash, name in pending:  # skip the bodies
                    while i < len(text):
                        end = text.find("\n", i + 1)
                        end = len(text) if end < 0 else end
                        line, i = text[i + 1 : end], end
                        if (line.lstrip("\t") if dash else line) == name:
                            break
                pending = []
            i += 1
            continue
        word = (word or "") + c
        i += 1


def expand(word, variables):
    word = re.sub(r"\$(?:\{(\w+)\}|(\w+))",
                  lambda m: variables.get(m[1] or m[2], m[0]), word)
    return os.path.expanduser(word)


def is_temporary(path):
    if "$" in path:
        return False
    roots = ["/tmp", "/var/folders", os.environ.get("TMPDIR") or "/tmp"]
    path = os.path.realpath(path)
    return any(path.startswith(os.path.realpath(r) + "/") for r in roots)


def git_calls(text, cwd):
    """Yield the arguments of every git command outside temporary directories."""
    variables, stack = dict(os.environ), []
    for item in parse(text):
        if item == "(":
            stack.append(cwd)
            continue
        if item == ")":
            cwd = stack.pop() if stack else cwd
            continue
        words = [expand(w, variables) for w in item]
        while words:
            assigned = ASSIGNMENT.fullmatch(words[0])
            if assigned:
                variables[assigned[1]] = assigned[2]
            elif words[0] == "timeout":
                words = words[1:]
            elif words[0] not in PREFIXES:
                break
            words = words[1:]
        if not words:
            continue
        name, args = os.path.basename(words[0]), words[1:]
        if name == "cd" and args:
            cwd = os.path.join(cwd, args[-1])
        elif name in SHELLS and "-c" in args[:-1]:
            yield from git_calls(args[args.index("-c") + 1], cwd)
        elif name == "git":
            place = cwd
            while args and args[0].startswith("-"):
                if args[0] == "-C" and len(args) > 1:
                    place = os.path.join(place, args[1])
                args = args[2 if args[0] in ("-C", "-c") else 1 :]
            # A clone or init may name its directory instead of being in it.
            made = args[:1] in (["init"], ["clone"]) and len(args) > 1
            if made and is_temporary(os.path.join(place, args[-1])):
                continue
            if args and not is_temporary(place):
                yield args


def fit_version():
    try:
        out = subprocess.run(["fit", "--version"], capture_output=True, text=True, timeout=5)
        return tuple(int(n) for n in re.findall(r"\d+", out.stdout)[:2])
    except (OSError, subprocess.SubprocessError):
        return ()


def beyond_0_4(args):
    """Whether this use of a command in SINCE_0_4 is one fit 0.4.0 lacks."""
    name, rest = args[0], args[1:]
    if name == "push":  # tags, and deleting on the remote
        return any(a in ("--tags", "--delete", "-d") or a.startswith(":")
                   or "refs/tags/" in a or re.fullmatch(r"v\d[\w.-]*", a) for a in rest)
    if name == "branch":
        return any(a in ("-m", "-M", "--move", "--contains", "--merged") for a in rest)
    if name == "merge":  # settling a pull_conflict
        return "--ff-only" not in rest
    return False


def advice(args, version):
    """The fit command to use for these git arguments, or None to let them through."""
    if version >= (0, 5):
        return SINCE_0_5.get(args[0], "fit git " + args[0])
    if version >= (0, 4) and not beyond_0_4(args):
        return SINCE_0_4.get(args[0])
    return None


def main():
    call = json.load(sys.stdin)
    try:
        calls = list(git_calls(call["tool_input"]["command"], call["cwd"]))
    except (ValueError, IndexError):
        return 0
    if not calls:
        return 0
    version = fit_version()
    found = {a[0]: advice(a, version) for a in calls}
    lines = [f"- git {name}: use {use}" for name, use in found.items() if use]
    if not lines:
        return 0
    print("This repository uses fit instead of git. Nothing was run.", *lines,
          "Git is only for throwaway repositories in a temporary directory; "
          "write their path out.", sep="\n", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
