# Contributing to fit

Bug reports, ideas and pull requests are welcome. fit is early: commands and JSON output may
still change before 1.0, so this is a good time to say what gets in your way.

## Reporting a bug

[Open an issue](https://github.com/akacolf/fit/issues) with:

- what you ran, what you expected and what happened, with the whole `error[<code>]` message
- the output of `fit --version`, and your operating system
- if you can, the commands that lead there from an empty repository

Remove private paths, names and tokens first: issues are public.

**If the bug is a security problem**, such as leaked credentials or running a command that it should
not, do not open an issue.
[Report it privately](https://github.com/akacolf/fit/security/advisories/new) instead: only you and
the maintainers can see that.

A case where fit loses work, or where you had to go back to git because fit could not do
something, is always worth an issue.

## Before you write code

Small fixes can go straight to a pull request. For a new command or option, or a change in what an
existing one does, open an issue first, so that you do not build something that does not fit.

## Setting up

You need Rust 1.89 or newer with `rustfmt` and `clippy`, a C compiler, and git. fit itself never
starts git, but the tests do. fit runs on macOS, Linux and Windows. What
differs between them is in `src/sys`.

With fit, which is how fit itself is developed:

```sh
fit clone https://github.com/akacolf/fit
cd fit
fit repo fork                          # your copy on GitHub, as the remote `fork`
fit start my-change                    # a branch, and a workspace at ../fit.fit/my-change
```

Use a [released version](docs/install.md) for this, not the one you are building. Plain git and
a fork work just as well: nobody will see the difference.

## Making a change

- Add a test for what you change. For a bug, one that fails without the fix. Most tests are in
  `tests/` and run the `fit` binary on real repositories; those for GitHub use stand-ins for `curl`
  and `ssh` in `tests/shim`, so no test needs an account.
- Update `docs/` if you change what a command does or prints. `README.md` is only for the first steps.
- Do not start `git` or `gh` from fit's own code. Use libgit2 or what is in `src`.
- fit must not lose anyone's work, ask questions or open an editor. If it cannot do something, it
  says so and changes nothing.
- Keep to one topic per pull request.
- If the change should make fit easier for agents, [replay](replay/README.md) can tell whether it does.

## Testing

Run the tests that your change is about while you work, and these before you send it:

```sh
cargo test --locked <test name>
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
```

`cargo test --locked` runs everything. CI does that too, on Ubuntu, macOS and Windows, and all have to
pass before a pull request can be merged.

## Opening a pull request

With fit, in the workspace:

```sh
fit land -m "Say what the change does" --verify "cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings"
fit pr open my-change --remote fork --title "Say what the change does" --body "What and why"
fit pr checks my-change --watch
```

- Write the title and commit messages like "Wait for a run with fit run watch": what the change
  does, in the imperative, without a prefix or a full stop.
- Say in the description what changes for people who use fit, and why.
- If a check fails, fix it in the same branch and push again.
- A maintainer merges it. Only the pull requests of the repository's owner are merged automatically.
- Pull requests are merged with a merge commit, so your commits stay as they are. Leave out those
  that only fix an earlier one of the same pull request.

You may use AI agents. Read and understand what they wrote before you send it, since you answer
for it. Commit messages and pull requests carry no AI attribution. [CLAUDE.md](CLAUDE.md) has the
steps for agents.

## License

fit has the [MIT license](LICENSE). By contributing, you agree that your work is under it too.
