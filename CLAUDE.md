# Working on fit

Use fit for version control in this repository, with the released version from
`install.sh` or `fit update`, not a development build. Do not run git here: a hook in
`.claude/hooks` stops it and names the fit command. What has no command of its own goes
through `fit git <command>`. Git itself is only for trying things out in throwaway
repositories in a temporary directory. For GitHub, use `fit pr`, `fit issue`, `fit run`,
`fit release` and `fit api` instead of `gh`.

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
fit --json pr open <name> --base main --title "<title>" --body "<what and why>"   # pushes too
fit --json pr checks <name> --watch
fit --json pr merge <name> --author-email "$(fit config user.email)" --delete-branch
fit --json pull main
```

`pr merge` makes a merge commit. Do not use squash or rebase: those would leave the local `main` with
different commits. `--author-email` keeps private addresses out of the merge commit.

Commit messages and pull requests carry no AI attribution.
