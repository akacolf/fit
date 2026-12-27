"""Claude Code hook: stop `git` in this repository and name the fit command instead.

It catches habits, not tricks: a command it cannot read is let through. Git stays
free in temporary directories, where fit's own behavior is tried out. With a fit
older than 0.5.0, git commands that fit cannot replace yet are let through too.

Not caught: git started by a script or another program, `echo "git push" | sh`,
`bash <<< "git push"`, a git behind a variable or alias, a `case` inside `$(...)`,
and everything if fit is not on the PATH.
Stopped although harmless: a temporary directory whose path only the shell can work
out, other than from `mktemp`. Write the path out.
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
SINCE_0_7 = SINCE_0_5 | {
    "cat-file": "fit show <commit>:<path> --output <file>",
    "commit": "fit land, or fit commit in the main working tree",
    "gc": "fit gc",
    "grep": "fit grep",
    "ls-files": "fit files",
    "ls-tree": "fit files --at <commit>",
    "merge": "fit merge or fit abort",
    "push": "fit push, with --replacing <commit> to force",
    "rebase": "fit sync or fit abort",
    "reflog": "fit moves",
    "reset": "fit reset for a branch, or fit undo for files",
    "rev-parse": "fit show <commit>",
    "sparse-checkout": "fit only",
}
# Commands that run the command after them, with their options that take a value.
WRAPPERS = {
    "builtin": (), "caffeinate": ("-t", "-w"), "command": (), "exec": ("-a",),
    "env": ("-u", "-C", "-S", "-P"), "nice": ("-n",), "nohup": (),
    "sudo": ("-u", "-g", "-h", "-p", "-C", "-D", "-T"), "time": ("-f", "-o"),
    "timeout": ("-k", "-s"), "xargs": ("-n", "-I", "-J", "-P", "-L", "-s", "-d", "-a", "-E"),
}
KEYWORDS = {"!", "{", "if", "then", "elif", "else", "while", "until", "do"}
SHELLS = {"sh", "bash", "zsh", "dash"}
# Options of `git init` and `git clone` that take a value.
VALUED = {"-b", "--branch", "--initial-branch", "--template", "--separate-git-dir",
          "--object-format", "--ref-format", "--depth", "-o", "--origin", "-c", "--config",
          "--reference", "-j", "--jobs", "-u", "--upload-pack", "--filter", "--shallow-since"}
ASSIGNMENT = re.compile(r"([A-Za-z_]\w*)=(.*)", re.S)
HEREDOC = re.compile(r"""<<(-?)[ \t]*(?:'([^'\n]*)'|"([^"\n]*)"|\\([\w.-]+)|([\w.-]+))""")
REDIRECT = re.compile(r"&>>?|>>|>\||[<>]&|<>|[<>](?!\()")


class Op(str):
    """A parenthesis, or what stands between two commands."""


class Heredoc:
    def __init__(self, words, text, quoted):
        self.words, self.text, self.quoted = words, text, quoted


def closing(text, i):
    """The index of the `)` that ends the `$(` whose contents start at `i`."""
    depth, quote = 1, ""
    while i < len(text):
        c = text[i]
        if c == "\\" and quote != "'":
            i += 1
        elif quote:
            quote = "" if c == quote[-1] else quote
        elif text.startswith("$'", i):
            quote, i = "$'", i + 1
        elif c in "'\"":
            quote = c
        elif c in "()":
            depth += 1 if c == "(" else -1
            if not depth:
                return i
        i += 1
    raise ValueError("unclosed $(")


def substitution(text, i):
    """Where the `$(` or backtick at `i` ends, what it runs, and what it gives."""
    if text[i] == "`":
        end = text.index("`", i + 1)
        inner = text[i + 1 : end]
    else:
        end = closing(text, i + 2)
        inner = text[i + 2 : end]
    value, words = "$()", inner.split()
    if words[:1] == ["mktemp"]:
        names = [w.strip("'\"") for w in words[1:] if not w.startswith("-")]
        if not names or "-t" in words:
            value = "/tmp/mktemp"
        elif "/" in names[-1]:
            value = names[-1]
    return end + 1, inner, value


def nested(text):
    """What the substitutions in a text such as that of a heredoc run."""
    i = 0
    while i < len(text):
        if text[i] == "\\":
            i += 1
        elif text[i] == "`" or text.startswith("$(", i):
            i, inner, _ = substitution(text, i)
            yield inner
            continue
        i += 1


def parse(text):
    """Yield commands as lists of words, and the Ops and Heredocs around them."""
    words, word, pending, to_file = [], None, [], False
    i = 0
    while i <= len(text):
        c = text[i] if i < len(text) else "\n"
        if c == "\\":
            if text[i + 1 : i + 2] != "\n":
                word = (word or "") + text[i + 1 : i + 2]
            i += 2
            continue
        if text.startswith("$'", i):
            word, i = word or "", i + 2
            while text[i] != "'":
                i += text[i] == "\\"
                word, i = word + text[i], i + 1
            i += 1
            continue
        if c == "'":
            end = text.index("'", i + 1)
            word, i = (word or "") + text[i + 1 : end], end + 1
            continue
        if c == '"':
            word, i = word or "", i + 1
            while text[i] != '"':
                if text[i] == "\\":
                    word, i = word + text[i + 1], i + 2
                elif text[i] == "`" or text.startswith("$(", i):
                    i, inner, value = substitution(text, i)
                    yield from [Op("("), *parse(inner), Op(")")]
                    word += value
                else:
                    word, i = word + text[i], i + 1
            i += 1
            continue
        if c == "`" or text.startswith("$(", i):
            i, inner, value = substitution(text, i)
            yield from [Op("("), *parse(inner), Op(")")]
            word = (word or "") + value
            continue
        if c == "#" and word is None:
            end = text.find("\n", i)
            i = len(text) if end < 0 else end
            continue
        heredoc = not text.startswith("<<<", i) and HEREDOC.match(text, i)
        redirect = REDIRECT.match(text, i)
        if heredoc or redirect or text.startswith("<<<", i) or c in " \t\n;&|()":
            # The 2 in `2>file` is not a word, and neither is the file.
            number = (heredoc or redirect) and (word or "").isdigit()
            if word is not None:
                if not to_file and not number:
                    words.append(word)
                word, to_file = None, False
        else:
            word = (word or "") + c
            i += 1
            continue
        if heredoc:
            dash, *names = heredoc.groups()
            name = next(n for n in names if n is not None)
            pending.append((words, dash, name, names[-1] is None))
            i = heredoc.end()
        elif text.startswith("<<<", i):
            to_file, i = True, i + 3
        elif redirect:
            to_file, i = True, redirect.end()
        elif c in " \t":
            i += 1
        else:
            op = c
            if text[i : i + 2] in ("&&", "||", "|&", ";;"):
                op = text[i : i + 2]
            if words:
                yield words
            words, to_file = [], False
            yield Op({"\n": ";", ";;": ";", "|&": "|"}.get(op, op))
            i += len(op)
            if c == "\n":
                for owner, dash, name, quoted in pending:
                    lines, at = [], i
                    while at < len(text):
                        end = text.find("\n", at)
                        end = len(text) if end < 0 else end
                        line, at = text[at:end], end + 1
                        if (line.lstrip("\t") if dash else line) == name:
                            yield Heredoc(owner, "\n".join(lines), quoted)
                            i = at
                            break
                        lines.append(line)
                    # Without an end it was no heredoc, but a shift: 1 << 2
                pending = []


def expand(word, variables):
    word = re.sub(r"\$(?:\{(\w+)\}|(\w+))",
                  lambda m: variables.get(m[1] or m[2], m[0]), word)
    return os.path.expanduser(word)


def is_temporary(path):
    if "$" in path:
        return False
    roots = ["/tmp", "/var/folders", os.environ.get("TMPDIR") or "/tmp"]
    path = os.path.realpath(path) + "/"
    return any(path.startswith(os.path.realpath(r) + "/") for r in roots)


def unwrap(words):
    """The command that really runs, and the variables set just for it."""
    own = {}
    while words:
        assigned = ASSIGNMENT.fullmatch(words[0])
        name = os.path.basename(words[0])
        if assigned:
            own[assigned[1]] = assigned[2]
        elif name in WRAPPERS:
            rest = words[1:]
            while rest and rest[0].startswith("-"):
                if name == "command" and rest[0] in ("-v", "-V"):
                    return [], own
                rest = rest[2 if rest[0] in WRAPPERS[name] else 1 :]
            words = rest[1:] if name == "timeout" else rest
            continue
        elif words[0] not in KEYWORDS:
            break
        words = words[1:]
    return words, own


def git_call(args, cwd, git_dir):
    """The arguments of a git command, unless it works in a temporary directory."""
    place = cwd
    while args and args[0].startswith("-"):
        option, equals, value = args[0].partition("=")
        takes = option in ("-C", "-c") or (
            not equals and option in ("--git-dir", "--work-tree", "--namespace"))
        if takes:
            value = args[1] if len(args) > 1 else ""
        if option == "-C":
            place = os.path.join(place, value)
        elif option == "--git-dir":
            git_dir = value
        args = args[2 if takes else 1 :]
    if args[:1] in (["init"], ["clone"]):
        names, rest = [], args[1:]
        while rest:
            if not rest[0].startswith("-"):
                names.append(rest[0])
            rest = rest[2 if rest[0] in VALUED else 1 :]
        # The directory comes first for init, and after the source for clone.
        place = os.path.join(place, *names[args[0] == "clone" :][:1])
    elif git_dir:
        place = os.path.join(place, git_dir)
    return args if args and not is_temporary(place) else None


def git_calls(text, cwd, variables=None):
    """Yield the arguments of every git command outside temporary directories."""
    variables = dict(os.environ if variables is None else variables)
    exported = {k: v for k, v in os.environ.items() if k == "GIT_DIR"}
    # Where the list, such as `a && b`, and the pipeline began; whether this is
    # behind a `|`; and where a `cd` that is followed by `||` went.
    here = {"cwd": cwd, "list": cwd, "pipe": cwd, "piped": False, "or": None,
            "old": cwd, "dirs": []}
    stack = []
    for item in parse(text):
        if isinstance(item, Op):
            if item == "(":
                stack.append(here)
                now = here["cwd"]
                here = here | {"list": now, "pipe": now, "piped": False, "or": None,
                               "dirs": list(here["dirs"])}
                continue
            if item == ")":
                here = stack.pop() if stack else here
                continue
            if item == "|" or here["piped"]:  # each part has its own shell
                here["cwd"] = here["pipe"]
            here["piped"] = item == "|"
            if item == "&":
                here["cwd"] = here["list"]
            elif item == "||":
                here["or"] = here["or"] or here["cwd"]
                here["cwd"] = here["list"]
            if item in (";", "&"):
                if here["or"] and item == ";":
                    here["cwd"] = here["or"]
                here["or"], here["list"] = None, here["cwd"]
            if item != "|":
                here["pipe"] = here["cwd"]
            continue
        cwd = here["cwd"]
        if isinstance(item, Heredoc):
            words, _ = unwrap(item.words)
            if words and os.path.basename(words[0]) in SHELLS and len(words) < 3:
                yield from git_calls(item.text, cwd, variables)
            elif not item.quoted:
                for inner in nested(item.text):
                    yield from git_calls(inner, cwd, variables)
            continue
        variables["PWD"] = cwd
        words, own = unwrap([expand(w, variables) for w in item])
        if not words:
            variables |= own
            continue
        name, args = os.path.basename(words[0]), words[1:]
        plain = [a for a in args if a == "-" or not a.startswith("-")]
        if name in ("cd", "pushd"):
            if name == "pushd":
                here["dirs"].append(cwd)
            to = plain[0] if plain else variables.get("HOME", "/")
            here["cwd"] = here["old"] if to == "-" else os.path.join(cwd, to)
            here["old"] = cwd
        elif name == "popd" and here["dirs"]:
            here["cwd"] = here["dirs"].pop()
        elif name in ("export", "declare", "local", "readonly", "typeset"):
            for assigned in filter(None, map(ASSIGNMENT.fullmatch, args)):
                variables[assigned[1]] = assigned[2]
            if name == "export" and any(a.split("=")[0] == "GIT_DIR" for a in args):
                exported["GIT_DIR"] = variables.get("GIT_DIR", "")
        elif name == "for" and args[1:2] == ["in"]:
            # One look at the loop is enough: with the value that matters most.
            values = args[2:] or ["$()"]
            risky = [v for v in values if not is_temporary(os.path.join(cwd, v))]
            variables[args[0]] = (risky or values)[0]
        elif name == "eval":
            yield from git_calls(" ".join(args), cwd, variables)
        elif name in SHELLS:
            for i, a in enumerate(args[:-1]):
                if re.fullmatch(r"-[a-z]*c[a-z]*", a):
                    yield from git_calls(args[i + 1], cwd, variables | own)
                    break
        elif name == "find":
            for i, a in enumerate(args):
                if a in ("-exec", "-execdir", "-ok", "-okdir"):
                    inner, _ = unwrap(args[i + 1 :])
                    if inner and os.path.basename(inner[0]) == "git":
                        call = git_call(inner[1:], os.path.join(cwd, *plain[:1]), None)
                        if call:
                            yield call
        elif name == "git":
            call = git_call(args, cwd, (exported | own).get("GIT_DIR"))
            if call:
                yield call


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
    if version >= (0, 7):  # where `fit git` runs nothing
        return SINCE_0_7.get(args[0], "one of the commands in fit --help")
    if version >= (0, 5):
        return SINCE_0_5.get(args[0], "fit git " + args[0])
    if version >= (0, 4) and not beyond_0_4(args):
        return SINCE_0_4.get(args[0])
    return None


def main():
    call = json.load(sys.stdin)
    command = call["tool_input"].get("command", "")  # Monitor can do without
    try:
        calls = list(git_calls(command, call["cwd"]))
    except (ValueError, IndexError):
        return 0
    if not calls:
        return 0
    version = fit_version()
    found = [(a[0], advice(a, version)) for a in calls]
    lines = dict.fromkeys(f"- git {name}: use {use}" for name, use in found if use)
    if not lines:
        return 0
    print("This repository uses fit instead of git. Nothing was run.", *lines,
          "Git is only for throwaway repositories in a temporary directory; "
          "write their path out.", sep="\n", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
