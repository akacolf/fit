# Working on fit

Use fit for version control in this repository, with the released version from
`install.sh`, not a development build.

- Start: `fit spawn <name> --warm target`, then work in `../fit.fit/<name>`. Do not
  edit the main working tree.
- After each working step: `fit --json checkpoint -m "<what>"`
- To back out of a mistake: `fit --json undo`
- To deliver:

  ```sh
  fit --json land -m "<commit message>" --verify "cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked && FIT_GIT_ONLY=1 cargo test --locked"
  ```

- On exit code 3: run `fit --json conflicts`, write the merged version of each file
  into the workspace, then `fit --json resolve --at <target_commit> <files>`.
- To learn why a line is there: `fit --json why <file>:<line>`
- When done: `fit drop`. It deletes git-ignored files in the workspace.

Landing only moves the local `main`. GitHub's `main` takes pull requests whose tests
pass, so publish what landed like this:

```sh
git push origin main:refs/heads/<name>
gh pr create --base main --head <name> --title "<title>" --body "<what and why>"
gh pr checks <name> --watch
gh pr merge <name> --merge --author-email "$(git config user.email)"
git fetch origin && git merge --ff-only origin/main   # in the main working tree
```

Use a merge commit, not squash or rebase: those would leave the local `main` with
different commits. `--author-email` keeps private addresses out of the merge commit.

Commit messages and pull requests carry no AI attribution.
