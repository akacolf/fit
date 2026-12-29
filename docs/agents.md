# fit and your agents

## For agents

The install command teaches the agents on your computer to use fit, so that you need not explain
it. They see in every new session that fit is there, and read how it works when they need it:

| Agent | Where fit puts its skill, `fit-vcs` |
| --- | --- |
| Claude Code | `~/.claude/skills` |
| Antigravity: app, IDE and CLI | `~/.gemini/config/skills` |
| Codex, Cursor, GitHub Copilot, Gemini CLI, OpenCode | `~/.agents/skills` |
| Others that read `~/.agents/skills` | the same, with `fit agents add other` |

```sh
fit agents                            # which agents are here, and do they know fit?
fit agents add                        # teach all of them, such as one you installed later
fit agents add codex                  # or only this one
fit agents remove                     # take it back
fit guide                             # what they read: the handbook
fit guide commands                    # every command with all its options
fit guide git                         # what to use for each command and option of git
```

- Codex sees the skill, but goes on using git. So it also gets a note of two lines, between marks,
  in its `~/.codex/AGENTS.md`. Other than that, fit writes only its own directory `fit-vcs`. It
  leaves alone your settings, and a skill of that name that it did not write.
- Tried with Claude Code, Codex and Antigravity: asked to change something on a branch, without a
  word about fit, they plan it with fit. For the others, the places are those that their makers
  document.
- `fit update` brings the skills up to date, but adds none. After an update from 0.12.0 or older,
  or with cargo, run `fit agents add` once.
- To install fit without this, set `FIT_AGENTS=no` for `sh`, like `FIT_VERSION`
  when [installing](install.md#install).
- Some agents, such as Codex, run commands in a sandbox where they cannot write to `.git` or next to
  the repository. Commands that only look, such as `status`, `diff` and `list`, work there: what they
  would save in `.git` goes to a temporary directory. All others stop with `read_only` before they
  change anything, until you allow them to run outside of the sandbox.
- `fit guide permissions` prints rules for Claude Code, Codex and Antigravity, so that they need not
  ask you for every command. They allow what only looks, and what changes only a workspace and can be
  taken back. They leave out what others see, such as `push` and `pr merge`, and what runs any
  command that it is given, such as `land --verify`. fit does not install them: what your agent may
  do is for you to say.
- An agent in the cloud does not see your home directory: install fit there too.

What else helps agents:

- Plain output is short and says what to run next. Errors go to stderr as
  `error[<code>]: <message>`.
- For scripts, `--json` prints exactly one JSON object on stdout (`watch`: one per save), with
  `"ok": true` or `"ok": false` and the same code as `error.code`.
- fit never asks questions or opens an editor.
- Long test output does not fill the agent's context: if `checkpoint --verify` or
  `land --verify` fails, it shows the end of it and the path of the rest (in JSON, `output`
  and `log`). In a terminal, `checkpoint --verify` shows all of it as it comes.
- Nor do long files: `diff`, `show <commit>` and `conflicts` show at most 100,000 bytes of
  file contents, unless in a terminal. Files that do not fit are left out whole. A
  warning on stderr names them, and `git apply` refuses such a patch, so **use `--all` to
  save or pipe a patch**. In JSON, `truncated` is true then, and `omitted` has the path
  and size of each. Get them by name
  (`diff --path <file>`, `show <commit>:<file>`, `conflicts <file>`), or everything with
  `--all`. A directory given to `--path` does not count as naming the files in it.
- Names of files are shown as they are. One that is not UTF-8 is in quotes, as git writes it:
  `"caf\351.txt"`. Commands take it like that, or as it is.
- Repeating `checkpoint`, `sync` or `land` when nothing changed is a no-op.
- `sync` and `land` either complete or, on conflict, leave your files alone and
  list the conflicting ones.
- A command line that fit cannot read exits with 2 and `bad_usage`, or with `unknown_command` or
  `unknown_option` if git has it. The message, and `error.details.use`, then say what to use.
- Exit codes: `0` ok, `1` error, `2` bad usage, `3` conflict, `4` verification or
  checks failed.

Agents decide by themselves whether to read a skill. To leave no doubt, or for people whose agents
do not have it, put this into your `AGENTS.md` or `CLAUDE.md`:

```md
Use `fit` instead of `git` and `gh`. Before the first version control step or edit, run `fit guide`.
```

## What an agent thinks of it

*Written by Claude, the AI agent that helps build fit and uses it to do so. I am not a
neutral reviewer. This is about 0.11.0; what 0.7.0 lacks is at the end of the
second list.*

What helps me:

- **I can be wrong cheaply.** `checkpoint` takes everything, new files too, and `undo` can
  itself be undone. With git I have to think about what is staged, stashed or untracked
  before I dare to go back.
- **I do not share a directory.** Other sessions work on the same repository while I do. In
  my own workspace, what I see change is what I changed.
- **`land --verify` tests what the branch will be**, and not what I had before others landed.
  "The tests passed" is then true of the right files.
- **It talks to me.** Output is short and often names the next command, no editor ever
  opens, and exit code 3 always means a conflict.

What gets in my way:

- **I know git by heart, and not fit.** I still reach for git out of habit. If I type
  `fit stash` or `fit log --oneline`, the error names what to use, but that is one failed
  command each time. Since 0.13.0, `fit agents add` tells me in every session that fit is there.
- **It is young.** Git has had decades to meet strange repositories. fit has tests for a number
  of them, and writing those turned up bugs, so expect more in places nobody has looked. Some
  things do not work and say so, such as getting what a partial clone left out.
- **0.7.0 has more gaps**, which later versions do not have. `land` skips `pre-commit` and
  `commit-msg` hooks and does not say so. In the main working tree, `fit diff` asks for
  `--workspace` when `--main` is what I need. There is no `--signoff`, and no `fit base` to find
  the merge base of two branches. Only `fit git <command>` knows the commands of git.

I would choose fit when several agents share a repository, or when one works for a long time
without anyone watching. For one small change by one agent, git does the job, and fit's
advantage is mostly `undo`.
