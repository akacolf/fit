# Working on fit

Use fit for version control in this repository, with the released version from
`install.sh` or `fit update`, not a development build. Do not run git here: a hook in
`.claude/hooks` stops it and names the fit command. Up to fit 0.6, `fit git <command>` runs
what has no command of its own; later versions do without git. Git itself is only for trying things out in throwaway
repositories in a temporary directory. For GitHub, use `fit pr`, `fit issue`, `fit run`,
`fit release` and `fit api` instead of `gh`.

The steps:

- Look: `fit status` in the main working tree also shows the newest commits, and who works on what.
- Start: `fit start <name> --from main --warm target`,
  then work in `../fit.fit/<name>`. Do not edit the main working tree.
- After each working step: `fit checkpoint -m "<what>"`
- To back out of a mistake: `fit undo`
- Test: run only the tests your change is about, as in `cargo test --locked <test name>`.
  The full suite runs on CI. Several sessions share this computer, and full
  runs at the same time overload it.
- To deliver, up to the merged result:

  ```sh
  fit deliver -m "<commit message>" --title "<title>" --body "<what and why>" --base main \
    --verify "cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings" \
    --merge --drop --timeout 3600 --author-email "$(fit config user.email)"
  ```

  This lands, pushes, opens the pull request, waits for its checks, merges it, updates the local
  `main`, and removes the branch and the workspace with its git-ignored files. Without
  `--merge --drop --author-email`, it stops once the checks have passed.
- `.github/workflows/auto-merge.yml` merges every pull request of the repository's owner into `main`
  once all its workflows have passed, also without `--merge`. If it is not to be merged yet, open it
  with `--draft`. It leaves alone the branches of `fit evolve`, and cannot merge changes to
  `.github/workflows`: use `--merge` for those. It keeps the branch, which `--drop` removes.
- If a check fails, nothing is merged and the error shows the end of the log. Fix it in the
  workspace and run the same command again. If something else stopped it, go on with
  `fit deliver --landed` and the same options, but without `-m` and `--verify`.
- On exit code 3: run `fit conflicts`, write the merged version of each file
  into the workspace, then `fit resolve --at <target_commit> <files>`.
- To learn why a line is there: `fit why <file>:<line>`
- After changing the hook: `python3 .claude/hooks/test_no_git.py`
- When done without `--drop`: `fit drop`. It deletes git-ignored files in the workspace.

GitHub's `main` takes only pull requests whose tests pass. CI uses the newest Rust, so its Clippy can
refuse what the one here accepts. The same steps one by one, if you need them:

```sh
fit land -m "<commit message>" --verify "<as above>"   # only moves your local branch
fit pr open <name> --base main --title "<title>" --body "<what and why>"   # pushes too
fit pr checks <name> --watch   # takes several names, and waits for all of them
fit pr merge <name> --author-email "$(fit config user.email)" --delete-branch
fit pull main
```

`deliver --merge` and `pr merge` make a merge commit. Do not use squash or rebase: those would leave the local `main` with
different commits. `--author-email` keeps private addresses out of the merge commit.

Commit messages and pull requests carry no AI attribution.
