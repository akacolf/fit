#!/bin/sh
# Has Claude Code do one task, on macOS: replay/replay.py run --agent replay/claude.sh
#
# A list of allowed commands does not work here: Claude Code refuses loops, $(...) and the like
# even if every command in them is allowed, and its own sandbox keeps fit from writing to
# .git/config. Then a task fails for reasons that are not fit's. So any command may run, but in
# a sandbox made here: it can write only to the throwaway repository, and has no network.
#
# With GUIDE=1, the agent has what `fit guide` says from the start and need not ask for it.
# MODEL is the model, BUDGET the most dollars for a task, and LOGS a directory for transcripts.
set -eu
around=$(dirname "$REPO")

# Claude Code runs each of its commands through this script, with the command as the argument.
if [ $# -gt 0 ]; then
  export COUNT="${AGENT_COUNT:-}"
  exec /usr/bin/sandbox-exec -D "AROUND=$around" -p '(version 1)
    (allow default)
    (deny network*)
    (deny file-write*)
    (allow file-write* (subpath (param "AROUND")) (subpath "/dev/fd") (literal "/dev/null")
      (literal "/dev/tty") (literal "/dev/stdout") (literal "/dev/stderr"))' /bin/sh -c "$1"
fi
[ -x /usr/bin/sandbox-exec ] || { echo "there is no sandbox-exec, so nothing was run"; exit 1; }

# What is measured is fit, so git only says that, unless the task is to be done with git.
mkdir -p "$around/tmp" "$around/no-git"
if [ "${TOOL:-fit}" = fit ]; then
  printf '#!/bin/sh\necho "git is not available here: use fit" >&2\nexit 1\n' > "$around/no-git/git"
  chmod +x "$around/no-git/git"
fi

# Claude Code runs git for itself too, which must not count as commands of the agent.
export AGENT_COUNT="${COUNT:-}"
unset COUNT

# Not from within the repository, where fit would count it as a command of the agent.
if [ -n "${GUIDE:-}" ] && [ "${TOOL:-fit}" = fit ]; then
  set -- --append-system-prompt "$(cd / && fit guide)"
fi

log=${LOGS:-$around}/$(basename "$around")
printf '%s\n' "$PROMPT" > "$log.prompt"
export REPO PATH="$around/no-git:$PATH" TMPDIR="$around/tmp" CLAUDE_CODE_TMPDIR="$around/tmp"
CLAUDE_CODE_SHELL_PREFIX="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
export CLAUDE_CODE_SHELL_PREFIX
code=0
claude -p "$PROMPT" "$@" --model "${MODEL:-claude-haiku-5-5}" --safe-mode --strict-mcp-config \
  --no-session-persistence --tools "Bash,Read,Edit,Write" --allowedTools Bash \
  --permission-mode acceptEdits --permission-prompts none --add-dir "$around" \
  --max-budget-usd "${BUDGET:-0.15}" --output-format stream-json --verbose \
  < /dev/null > "$log.jsonl" 2> "$log.err" || code=$?
cat "$log.err"
tail -n 1 "$log.jsonl"
exit $code
