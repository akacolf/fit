# Commands

`fit guide commands` prints every command with all its options.

## Use

In any git repository with at least one commit:

```sh
fit spawn login --warm node_modules   # new workspace at ../<repo>.fit/login
cd ../<repo>.fit/login

# ... the agent edits files ...

fit checkpoint -m "form works" --verify "npm test"
fit undo                              # go back one state; reversible
fit overlaps                          # who else is touching these files?
fit land -m "Add login form" --verify "npm test"   # one tested commit on your branch
fit drop                              # remove the workspace, keep its history
```

| Command | What it does |
| --- | --- |
| `start <name>` | Create a branch, and a workspace of the same name that lands on it. For the branch `fix/login`, the workspace is `fix-login`. |
| `spawn <name>` | Create an isolated workspace. `--from <checkpoint>` forks existing work, `--only <dir>` leaves out the rest of a big repository. |
| `list` | Show workspaces, what they changed and how far behind they are. |
| `checkpoint` | Save all files, including untracked ones, with optional agent, model, prompt and test result. |
| `log [<name>]` | Show a workspace's checkpoints, or outside of one the newest of every workspace. |
| `undo` | Go back by `--steps`, or `--to` any checkpoint. Unsaved work is saved first. |
| `save` | Save the working tree you are in, even the main one, as a safety net. |
| `watch` | Keep saving all workspaces and the main working tree until stopped. |
| `status [<name>]` | Show where you are, or how a workspace is doing: what changed and how far the remote is. |
| `diff [<from>] [<to>] [<path>...]` | Show everything changed since the base, or between any two commits. `diff <name>` does it for a workspace, and `diff main <name>` compares with its files. A branch or commit called that goes first, with a note if the workspace has more. `--name-only` lists the files, `--stat` counts the lines. |
| `history [<range>] [<path>...]` | List commits, for the name of a workspace those of the branch it lands on, filtered by `--path`, `--author`, `--grep`, `--since` or `--until`. |
| `base <commit> [<commit>]` | Print the newest commit that two branches have in common, as in `fit diff $(fit base main search) search`. |
| `show <commit>[:<path>]` | Show a commit, or a file as it was in it. `show <commit> <path>...` shows what it changed there. `--output <file>` writes a file of any kind. `--name-only` lists the files it changed. |
| `files [<path>...]` | List the files that are not ignored, or those `--at` a commit. |
| `grep <pattern> [<path>...]` | Find lines in those files, now or `--at` a commit. `-A`, `-B` and `-C <lines>` also show what is around them, `-c` only counts. |
| `claim <task>...` | Say what a workspace works on. Fails if another one has claimed it. Without a task, list all claims. |
| `overlaps` | Find workspaces that edit the same files, and which would really conflict. |
| `evolve` | Prepare [a change that ends what keeps going wrong](guide.md#getting-better), and tell later whether it did. |
| `retro` | Show [what keeps going wrong](guide.md#what-fit-remembers), and how many commands a landed change takes. |
| `sync` | Bring newly landed work into a workspace. |
| `pick`, `revert` | Make the changes of a commit again, or take them back, in a workspace. |
| `restore <path>...` | Give files back the contents they had, in the base or `--from` any commit or checkpoint. |
| `conflicts` | Show the base, both sides and a marked-up merge of every conflicting file. `sync`, `land` and `merge` show this with their error, unless it is long. |
| `resolve` | Sync, keeping your version of the files you merged by hand. |
| `only [<dir>...]` | Bring more directories into a workspace made with `--only`; also `--remove` and `--all`. |
| `land` | Squash the workspace into one commit. `--verify` tests the merged result first; `--verified` accepts an earlier passing `checkpoint --verify` on the same files. |
| `check [<branch>]` | Test a branch as it is. If it fails, find the commit that broke it, and with `--revert` take it back. |
| `why <file>:<line>` | Show the commit, agent, model, prompt and test run behind a line, or behind each of several: `why <file>:<first>-<last>`. |
| `bisect --good <commit> --run <command>` | Find the commit that broke something, in a checkout of its own. |
| `branch [<name>]` | Create a branch, `--from` any commit; also `--rename` and `--delete`. Without a name, list branches and how far they are from the remote. |
| `switch <branch>` | Check out another branch in the main working tree. |
| `commit -m <message>` | Commit everything that changed in the main working tree, also as the first commit. |
| `reset <commit>` | Move a branch to another commit. Stops if that would overwrite edits. |
| `moves [<branch>]` | Show where a branch has been, also at commits that it lost. |
| `abort` | Give up a merge, rebase, cherry-pick or revert that git left unfinished. |
| `merge <branch>` | Merge a branch into the one you are on or land on, also if they conflict. |
| `tag [<name>]` | Create, `--push` or `--delete` a tag. Without a name, list them. |
| `fetch` | See what is new on a remote, without changing your branches. |
| `pull [<branch>]` | Bring a remote's new commits into a branch, merging if both sides moved. |
| `push [<branch>]` | Send a branch's landed commits to the remote. Loses nothing there, unless you name what with `--replacing`. |
| `remote`, `config` | List or change remotes; show or change a setting. |
| `init`, `clone <url>` | Start a repository, or copy one. |
| `gc` | Pack the repository, which makes it smaller and faster. Deletes nothing. |
| `pr`, `issue`, `release`, `run`, `repo`, `api` | Work with [GitHub](guide.md#github). |
| `drop [<name>...]` | Remove one workspace or several. Their checkpoints stay available. `--delete-branch` also deletes a branch that was merged. `--landed` removes all that are done and idle. |
| `guide [<topic>]` | Print [what an agent has to know](agents.md#for-agents): the handbook, all `commands`, what to use instead of `git`, or rules for `permissions`. |
| `agents` | Show which coding agents are here and whether they know fit; `add`, `refresh` or `remove` what teaches them. |
| `update` | Replace fit with the latest release. `--check` only looks. |
