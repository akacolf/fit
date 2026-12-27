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

Use git for what fit does not do, such as fetching, pushing and tagging. Landing
only moves the local branch; push when the user asks.

Commit messages and pull requests carry no AI attribution.
