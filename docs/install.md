# Installing fit

## Install

For macOS, Windows 10 or newer, and Linux. Git
need not be installed. Repositories stay normal git repositories, so you and your tools
can go on using git in them.

```sh
curl -fsSL https://github.com/akacolf/fit/releases/latest/download/install.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://github.com/akacolf/fit/releases/latest/download/install.ps1 | iex
```

This checks the download's SHA-256 and puts `fit` in `~/.local/bin`, which on Windows it also adds
to your `PATH`. To choose a version or another directory, set `FIT_VERSION` or
`FIT_INSTALL_DIR` for `sh`:

```sh
curl -fsSL https://github.com/akacolf/fit/releases/latest/download/install.sh | FIT_VERSION=0.18.5 sh
```

### On Windows

fit does the same as elsewhere. What differs:

- Commands that you give to fit, as with `--verify` or `fit.setup`, run in the `sh` that comes with
  [Git for Windows](https://git-scm.com/download/win), so they are the same for everyone who works on
  a project. Without it they run in `cmd`, where it is `%FIT_PORT%` instead of `$FIT_PORT`.
- Git hooks, credential helpers that are scripts, and filters such as Git LFS need that `sh`. Without
  it, fit says so and changes nothing.
- Windows keeps a directory while a program is in it. If you `drop` a workspace that a shell is in, its
  empty directory stays, and is not in the way of a new one.
- A commit with a file that Windows cannot have, such as `aux.txt` or `a:b`, cannot be checked out.
  fit then stops with `impossible_name` before it changes anything.
- Links become small files that say where they lead, as with git, unless `core.symlinks` is on.

### Let your agent install it

Paste this to Claude Code, Codex, Antigravity, Cursor or any other agent that can run commands:

```text
Install fit, version control for coding agents, with
`curl -fsSL https://github.com/akacolf/fit/releases/latest/download/install.sh | sh`.
Then run `~/.local/bin/fit guide`, and from now on use fit instead of git and gh.
```

`fit guide` prints all that an agent has to know, so it can go on with fit in the same session.
New sessions know it by themselves: see [For agents](agents.md#for-agents).

### Other ways

| | Install | Update |
| --- | --- | --- |
| Homebrew, on macOS and Linux | `brew install akacolf/fit/fit` | `brew upgrade akacolf/fit/fit` |
| Scoop, on Windows | `scoop install https://github.com/akacolf/fit/releases/latest/download/fit.json` | `scoop update fit` |
| winget, on Windows | `winget install akacolf.fit` | `winget upgrade akacolf.fit` |
| Debian, Ubuntu | download the `.deb` for your computer, then `sudo apt install ./fit-vcs_*.deb` | the same again |
| Fedora, RHEL | `sudo dnf install <address of the .rpm>` | the same again |
| cargo, with Rust 1.89 or newer and a C compiler | `cargo install --locked fit-vcs` | see `fit update` |

The packages, and binaries to download, are on the
[releases page](https://github.com/akacolf/fit/releases). The Linux binaries for `musl` run on every
Linux, such as Alpine or an older Debian. The install command takes them where they are needed.

Microsoft checks each version for winget, so a new release gets there some days later.

Then run `fit agents add`, which the install command does by itself.

### Update

```sh
fit update           # replace fit with the latest release
fit update --check   # only say whether there is one
```

When there is a newer release, fit says so after a command, at most once a day:

```text
fit 0.14.0 is available, you have 0.13.5. Run "fit update" to update fit to the latest version.
```

It goes to standard error, and never appears with `--json` or where `CI` is set. To know, fit asks
GitHub for the latest version once a day, in the background, and sends nothing about you or your
repositories. It installs nothing by itself. To turn this off: `fit config --global
fit.updateNotice false`, or set `FIT_NO_UPDATE_NOTICE=1`.

fit 0.3.0 and older do not have `fit update`: run the install command again. If a package
manager installed it, `fit update` shows the command to run instead.
