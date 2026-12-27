# Working on fit

Use fit for version control in this repository, with the released version from
`install.sh`, not a development build. Do not run git here. A hook in `.claude/hooks`
stops git commands that the installed fit can replace, and names the fit command.
Use git only for:

- what the installed fit cannot do yet, which the hook lets through
- trying things out in throwaway repositories in a temporary directory

The steps:

- Start: `fit branch <name> --from main && fit spawn <name> --onto <name> --warm target`,
  then work in `../fit.fit/<name>`. Do not edit the main working tree.
- After each working step: `fit --json checkpoint -m "<what>"`
- To back out of a mistake: `fit --json undo`
- Test: run only the tests your change is about, as in `cargo test --locked <test name>`.
  The full suite runs on CI. Several sessions share this computer, and full
  runs at the same time overload it.
- To deliver:

  ```sh
  fit --json land -m "<commit message>" --verify "cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings"
  ```

- On exit code 3: run `fit --json conflicts`, write the merged version of each file
  into the workspace, then `fit --json resolve --at <target_commit> <files>`.
- To learn why a line is there: `fit --json why <file>:<line>`
- After changing the hook: `python3 .claude/hooks/test_no_git.py`
- When done: `fit drop`. It deletes git-ignored files in the workspace.

Landing only moves your local branch. GitHub's `main` takes pull requests whose tests
pass, so publish like this. If a check fails, fix it in the workspace, then land and
push again.

```sh
fit --json push <name>
gh pr create --base main --head <name> --title "<title>" --body "<what and why>"
gh pr checks <name> --watch
gh pr merge <name> --merge --author-email "$(git config user.email)"
fit --json pull main
```

Use a merge commit, not squash or rebase: those would leave the local `main` with
different commits. `--author-email` keeps private addresses out of the merge commit.

Commit messages and pull requests carry no AI attribution.
