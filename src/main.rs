mod commands;
mod error;
mod git;
mod repo;

use clap::{Args, Parser, Subcommand};
use commands::{CheckpointArgs, Report, Spawn};
use error::Result;
use repo::Repo;
use serde_json::json;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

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
        target: Target,
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: usize,
    },
    /// Go back to an earlier state; can itself be undone
    Undo {
        #[command(flatten)]
        target: Target,
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..))]
        steps: u16,
        /// Go to this checkpoint instead
        #[arg(long, value_name = "CHECKPOINT", conflicts_with = "steps")]
        to: Option<String>,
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
    /// Turn the workspace's changes into one commit on its target branch
    Land {
        #[command(flatten)]
        target: Target,
        #[arg(short, long)]
        message: String,
        /// Refuse unless exactly these files passed checkpoint --verify
        #[arg(long)]
        verified: bool,
    },
    /// Remove a workspace, keeping its checkpoints
    Drop {
        #[command(flatten)]
        target: Target,
    },
}

fn run(command: Cmd) -> Result<Report> {
    let cwd = std::env::current_dir()?;
    let repo = Repo::discover(&cwd)?;
    let pick = |t: Target| repo.select(t.workspace.as_deref());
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
            },
        ),
        Cmd::Log { target, limit } => commands::log(&repo, &pick(target)?, limit),
        Cmd::Undo { target, steps, to } => commands::undo(&repo, &pick(target)?, steps.into(), to),
        Cmd::Diff { target } => commands::diff(&repo, &pick(target)?),
        Cmd::Overlaps => commands::overlaps(&repo),
        Cmd::Sync { target } => commands::sync(&repo, &pick(target)?),
        Cmd::Land {
            target,
            message,
            verified,
        } => commands::land(&repo, &pick(target)?, &message, verified),
        Cmd::Drop { target } => commands::drop_workspace(&repo, &pick(target)?),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let (out, code) = match run(cli.command) {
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
