mod check;
mod commands;
mod conflicts;
mod crash;
mod error;
mod git;
mod known;
mod queue;
mod remote;
mod repo;
mod update;
mod verify;
mod watch;
mod why;

use check::Check;
use clap::{Args, Parser, Subcommand};
use commands::{CheckpointArgs, Land, Report, Spawn};
use error::{Error, Result};
use repo::{Repo, Workspace};
use serde_json::json;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

/// Version control for coding agents, on top of git.
#[derive(Parser)]
#[command(
    name = "fit",
    version,
    after_help = "\
Exit codes: 0 ok, 1 error, 2 bad usage, 3 merge conflict, 4 verification failed"
)]
struct Cli {
    /// Print one JSON object on stdout, for errors too
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Args)]
struct Target {
    /// Workspace name [default: the one you are in]
    #[arg(short, long)]
    workspace: Option<String>,
}

/// Like `Target`, for commands that also work on the main working tree.
#[derive(Args)]
struct Place {
    #[command(flatten)]
    target: Target,
    /// Use what `save` and `watch` recorded of the main working tree
    #[arg(long, conflicts_with = "workspace")]
    main: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create an isolated workspace
    Spawn {
        name: String,
        /// Branch to start from and land on [default: current branch]
        #[arg(long)]
        onto: Option<String>,
        /// Start from an existing checkpoint, even one of a dropped workspace
        #[arg(long, value_name = "CHECKPOINT")]
        from: Option<String>,
        /// Where to put it [default: ../<repo>.fit/<name>]
        #[arg(long)]
        path: Option<PathBuf>,
        /// Also copy this git-ignored path, such as node_modules (repeatable)
        #[arg(long, value_name = "PATH")]
        warm: Vec<PathBuf>,
        /// Name of the agent working here
        #[arg(long)]
        agent: Option<String>,
    },
    /// Show all workspaces
    List,
    /// Save the workspace's current files, including untracked ones
    Checkpoint {
        #[command(flatten)]
        target: Target,
        #[arg(short, long)]
        message: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// The prompt that led to this change (stays in local refs)
        #[arg(long)]
        prompt: Option<String>,
        /// Run this shell command and record whether it passed
        #[arg(long, value_name = "COMMAND")]
        verify: Option<String>,
    },
    /// Show a workspace's checkpoints
    Log {
        #[command(flatten)]
        place: Place,
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: usize,
        /// Include background saves
        #[arg(long)]
        all: bool,
    },
    /// Go back to an earlier state; can itself be undone
    Undo {
        #[command(flatten)]
        place: Place,
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..))]
        steps: u16,
        /// Go to this checkpoint instead
        #[arg(long, value_name = "CHECKPOINT", conflicts_with = "steps")]
        to: Option<String>,
    },
    /// Save the working tree you are in, as a safety net that undo skips
    Save,
    /// Keep saving all workspaces and the main working tree until stopped
    Watch {
        /// Seconds between looks
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..))]
        interval: u64,
    },
    /// Show everything a workspace changed since its base
    Diff {
        #[command(flatten)]
        target: Target,
    },
    /// Find workspaces that touch the same files or would conflict
    Overlaps,
    /// Bring newly landed work into a workspace
    Sync {
        #[command(flatten)]
        target: Target,
    },
    /// Show both sides of every conflict with the target branch
    Conflicts {
        #[command(flatten)]
        target: Target,
    },
    /// Sync, keeping the workspace's version of files you have merged by hand
    Resolve {
        #[command(flatten)]
        target: Target,
        /// The target commit you merged with, as shown by `conflicts`
        #[arg(long, value_name = "COMMIT")]
        at: String,
        /// Files, relative to the top of the workspace
        #[arg(required = true)]
        files: Vec<String>,
    },
    /// Show the agent, prompt and test run behind a line
    Why {
        #[arg(value_name = "FILE:LINE")]
        spot: String,
    },
    /// Turn the workspace's changes into one commit on its target branch
    Land {
        #[command(flatten)]
        target: Target,
        #[arg(short, long)]
        message: String,
        /// Refuse unless exactly these files passed checkpoint --verify
        #[arg(long)]
        verified: bool,
        /// Run this on the merged result first, and land only if it passes
        #[arg(long, value_name = "COMMAND", conflicts_with = "verified")]
        verify: Option<String>,
        /// Seconds before a --verify run is stopped and counts as failed
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = 1800,
            requires = "verify"
        )]
        verify_timeout: u64,
        /// If --verify fails, run it up to this many times more before refusing
        #[arg(long, value_name = "TIMES", default_value_t = 0, requires = "verify")]
        reruns: u32,
    },
    /// Test a branch as it is, and find the commit that broke it
    Check {
        /// [default: the branch you are on or land on]
        branch: Option<String>,
        /// The command that must pass
        #[arg(long, value_name = "COMMAND")]
        verify: String,
        /// A commit that passes [default: the newest that did in an earlier check]
        #[arg(long, value_name = "COMMIT")]
        good: Option<String>,
        /// Also copy this git-ignored path into the checkout (repeatable)
        #[arg(long, value_name = "PATH")]
        warm: Vec<PathBuf>,
        /// Seconds before a run is stopped and counts as failed
        #[arg(long, value_name = "SECONDS", default_value_t = 1800)]
        verify_timeout: u64,
        /// If a commit fails, test it up to this many times more to be sure
        #[arg(long, value_name = "TIMES", default_value_t = 0)]
        reruns: u32,
    },
    /// Create a branch, or list all branches
    Branch {
        /// Name of the new branch; leave out to list
        name: Option<String>,
        /// Where it starts [default: the branch you are on or land on]
        #[arg(long, value_name = "COMMIT", requires = "name")]
        from: Option<String>,
        /// Delete it here, if another branch has all its commits
        #[arg(long, requires = "name", conflicts_with = "from")]
        delete: bool,
    },
    /// See what is new on a remote, without changing your branches
    Fetch {
        /// [default: the only remote, or origin]
        #[arg(long)]
        remote: Option<String>,
        /// Forget the remote's branches that were deleted there
        #[arg(long)]
        prune: bool,
    },
    /// Bring a remote's new commits into a branch, merging if both sides moved
    Pull {
        /// [default: the branch you are on or land on]
        branch: Option<String>,
        /// [default: the branch's own remote, the only remote, or origin]
        #[arg(long)]
        remote: Option<String>,
    },
    /// Send a branch's landed commits to a remote; never forces
    Push {
        /// [default: the branch you are on or land on]
        branch: Option<String>,
        /// Name of the branch on the remote [default: the same name]
        #[arg(long, value_name = "NAME")]
        to: Option<String>,
        /// [default: the branch's own remote, the only remote, or origin]
        #[arg(long)]
        remote: Option<String>,
    },
    /// Remove a workspace, keeping its checkpoints
    Drop {
        #[command(flatten)]
        target: Target,
    },
    /// Replace fit itself with the latest release
    Update {
        /// Only say whether there is a newer release
        #[arg(long)]
        check: bool,
    },
}

fn run(command: Cmd, as_json: bool) -> Result<Report> {
    if let Cmd::Update { check } = command {
        return update::update(check); // works outside a repository too
    }
    let cwd = std::env::current_dir()?;
    let repo = Repo::discover(&cwd)?;
    let pick = |t: Target| repo.select(t.workspace.as_deref());
    let main_tree = || {
        repo.main_tree()?
            .ok_or_else(|| Error::new("no_main_tree", "there is no main working tree to save"))
    };
    let find =
        |p: Place| -> Result<Workspace> { if p.main { main_tree() } else { pick(p.target) } };
    match command {
        Cmd::Spawn {
            name,
            onto,
            from,
            path,
            warm,
            agent,
        } => commands::spawn(
            &repo,
            &cwd,
            Spawn {
                name,
                onto,
                from,
                path,
                warm,
                agent,
            },
        ),
        Cmd::List => commands::list(&repo),
        Cmd::Checkpoint {
            target,
            message,
            agent,
            model,
            prompt,
            verify,
        } => commands::checkpoint(
            &repo,
            &pick(target)?,
            CheckpointArgs {
                message,
                agent,
                model,
                prompt,
                verify,
                quiet: as_json,
            },
        ),
        Cmd::Log { place, limit, all } => commands::log(&repo, &find(place)?, limit, all),
        Cmd::Undo { place, steps, to } => commands::undo(&repo, &find(place)?, steps.into(), to),
        Cmd::Save => {
            let here = if repo.cwd_top == repo.root {
                main_tree()?
            } else {
                pick(Target { workspace: None })?
            };
            watch::save(&repo, &here)
        }
        Cmd::Watch { interval } => watch::watch(&repo, Duration::from_secs(interval), as_json),
        Cmd::Conflicts { target } => conflicts::show(&repo, &pick(target)?),
        Cmd::Resolve { target, at, files } => {
            conflicts::resolve(&repo, &pick(target)?, &at, &files)
        }
        Cmd::Why { spot } => why::why(&repo, &cwd, &spot),
        Cmd::Diff { target } => commands::diff(&repo, &pick(target)?),
        Cmd::Overlaps => commands::overlaps(&repo),
        Cmd::Sync { target } => commands::sync(&repo, &pick(target)?),
        Cmd::Land {
            target,
            message,
            verified,
            verify,
            verify_timeout,
            reruns,
        } => commands::land(
            &repo,
            &pick(target)?,
            Land {
                message,
                verified,
                verify,
                timeout_secs: verify_timeout,
                reruns,
            },
        ),
        Cmd::Check {
            branch,
            verify,
            good,
            warm,
            verify_timeout,
            reruns,
        } => check::check(
            &repo,
            &Check {
                branch: remote::branch_or_default(&repo, &cwd, branch)?,
                command: verify,
                good,
                warm,
                timeout_secs: verify_timeout,
                reruns,
            },
        ),
        Cmd::Branch { name, from, delete } => match name {
            Some(name) if delete => remote::delete_branch(&repo, &name),
            Some(name) => remote::create_branch(&repo, &cwd, &name, from),
            None => remote::list_branches(&repo),
        },
        Cmd::Fetch { remote, prune } => remote::fetch(&repo, remote, prune),
        Cmd::Pull { branch, remote } => remote::pull(&repo, &cwd, branch, remote),
        Cmd::Push { branch, to, remote } => remote::push(&repo, &cwd, branch, to, remote),
        Cmd::Drop { target } => commands::drop_workspace(&repo, &pick(target)?),
        Cmd::Update { .. } => unreachable!("handled above"),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let (out, code) = match run(cli.command, cli.json) {
        Ok(r) if cli.json => {
            let mut value = r.json;
            value["ok"] = json!(true);
            (value.to_string(), 0)
        }
        Ok(r) => (r.text.trim_end().to_string(), 0),
        Err(e) if cli.json => (e.to_json().to_string(), e.exit_code()),
        Err(e) => {
            eprintln!("error: {}", e.message);
            return ExitCode::from(e.exit_code());
        }
    };
    // Ignore a closed pipe, as in `fit log | head`.
    let _ = writeln!(std::io::stdout(), "{out}");
    ExitCode::from(code)
}
