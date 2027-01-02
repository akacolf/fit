mod access;
mod agents;
mod bisect;
mod change;
mod check;
mod claims;
mod clone;
mod commands;
mod conflicts;
mod copy;
mod crash;
mod credential;
mod deps;
mod env;
mod error;
mod evolve;
mod exchange;
mod files;
mod filter;
#[cfg(unix)]
mod fresh;
mod gc;
mod git;
mod github;
mod guide;
mod habits;
mod history;
mod hooks;
mod index;
mod inspect;
mod journal;
mod known;
mod limit;
mod listings;
mod lockfile;
mod merge;
mod names;
mod needles;
mod net;
mod notice;
mod objects;
mod patches;
mod plain;
mod queue;
mod reach;
mod refs;
mod remote;
mod repo;
mod retro;
mod rewritten;
mod rules;
mod search;
mod settings;
mod setup;
mod sign;
mod signoff;
mod sparse;
mod store;
mod sys;
mod tags;
mod transport;
mod tree;
mod tune;
mod turns;
mod update;
mod verify;
mod watch;
mod why;
mod worktree;

use change::Way;
use check::Check;
use clap::{Args, Parser, Subcommand};
use commands::{CheckpointArgs, Land, Report, Spawn};
use conflicts::Choice;
use error::{Error, Result};
use repo::{Outside, Repo, Workspace};
use serde_json::json;
use signoff::{SignOff, SignOffMerge};
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

/// Version control for coding agents, on top of git.
#[derive(Parser)]
#[command(
    name = "fit",
    bin_name = "fit",
    version,
    after_help = "\
Agents: run `fit guide` first. It says how to work with fit, and what to use instead of git.
Exit codes: 0 ok, 1 error, 2 bad usage, 3 merge conflict, 4 verification or checks failed"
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

// Git-ignored paths to copy from the main working tree.
#[derive(Args)]
struct Warm {
    /// Also copy this git-ignored path, such as node_modules (repeatable)
    /// [default: the setting fit.warm]
    #[arg(long, value_name = "PATH")]
    warm: Vec<PathBuf>,
    /// Copy none, whatever fit.warm says
    #[arg(long, conflicts_with = "warm")]
    no_warm: bool,
}

// How to prepare a new workspace.
#[derive(Args)]
struct Setup {
    /// Run this in the new workspace, and make none if it fails [default: the setting
    /// fit.setup]
    #[arg(long, value_name = "COMMAND")]
    setup: Option<String>,
    /// Run nothing, whatever fit.setup says
    #[arg(long, conflicts_with = "setup")]
    no_setup: bool,
}

// Like `Target`, for commands that also work on the main working tree.
#[derive(Args)]
struct Place {
    #[command(flatten)]
    target: Target,
    /// Use what `save` and `watch` recorded of the main working tree
    #[arg(long, conflicts_with = "workspace")]
    main: bool,
}

// The larger commands have their arguments in a struct: otherwise one function describes all of
// them, and without optimization it needs more stack than a thread has.

#[derive(Args)]
struct EvolveArgs {
    /// What to end, as named by `fit retro` [default: what happens most and nobody works on]
    finding: Option<String>,
    /// Also use the record of the repository in this directory (repeatable)
    #[arg(long = "in", value_name = "DIR")]
    others: Vec<PathBuf>,
    /// Name of the agent that will do it
    #[arg(long)]
    agent: Option<String>,
    #[command(flatten)]
    warm: Warm,
    #[command(flatten)]
    setup: Setup,
    /// Show what came of the changes so far
    #[arg(long, conflicts_with_all = ["finding", "others", "agent", "warm", "setup"])]
    review: bool,
}

#[derive(Args)]
struct StartArgs {
    /// Name of the branch, such as `fix/login`; its workspace is then `fix-login`
    name: String,
    /// Where the branch starts [default: the branch you are on or land on]
    #[arg(long, value_name = "COMMIT")]
    from: Option<String>,
    /// Where to put the workspace [default: ../<repo>.fit/<name>]
    #[arg(long)]
    path: Option<PathBuf>,
    #[command(flatten)]
    warm: Warm,
    #[command(flatten)]
    setup: Setup,
    /// Write only this directory and the files above it (repeatable)
    #[arg(long, value_name = "DIR")]
    only: Vec<String>,
    /// Name of the agent working here
    #[arg(long)]
    agent: Option<String>,
}

#[derive(Args)]
struct SpawnArgs {
    /// Name of the workspace; slashes become dashes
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
    #[command(flatten)]
    warm: Warm,
    #[command(flatten)]
    setup: Setup,
    /// Write only this directory and the files above it (repeatable)
    #[arg(long, value_name = "DIR")]
    only: Vec<String>,
    /// Name of the agent working here
    #[arg(long)]
    agent: Option<String>,
}

#[derive(Args)]
struct LandArgs {
    #[arg(short, long, allow_hyphen_values = true)]
    message: String,
    #[command(flatten)]
    how: HowToLand,
}

#[derive(Args)]
struct DeliverArgs {
    /// Message of the commit
    #[arg(
        short,
        long,
        allow_hyphen_values = true,
        required_unless_present = "landed"
    )]
    message: Option<String>,
    /// Land nothing, and deliver what has landed before, as after `land` or a failure
    #[arg(long, conflicts_with_all = ["message", "signoff", "paths", "verified", "verify",
          "no_verify", "no_hooks", "verify_timeout", "reruns", "jobs"])]
    landed: bool,
    #[command(flatten)]
    how: HowToLand,
    #[command(flatten)]
    order: github::deliver::Order,
}

#[derive(Args)]
struct HowToLand {
    #[command(flatten)]
    target: Target,
    #[command(flatten)]
    signoff: SignOff,
    /// Land only what changed in this file or directory, given from the top of the workspace
    /// (repeatable). The rest stays, to land later
    #[arg(long = "path", value_name = "PATH", value_parser = names::Name,
          conflicts_with = "verified")]
    paths: Vec<String>,
    /// Refuse unless exactly these files passed checkpoint --verify
    #[arg(long)]
    verified: bool,
    /// Run this on the merged result first, and land only if it passes
    /// [default: the setting fit.verify]
    #[arg(long, value_name = "COMMAND", conflicts_with = "verified")]
    verify: Option<String>,
    /// Land without a test, whatever fit.verify says
    #[arg(long, conflicts_with_all = ["verify", "verified"])]
    no_verify: bool,
    /// Skip the hooks pre-commit, prepare-commit-msg and commit-msg
    #[arg(long)]
    no_hooks: bool,
    /// Seconds before the test is stopped and counts as failed [default: 1800]
    #[arg(long, value_name = "SECONDS", conflicts_with_all = ["verified", "no_verify"])]
    verify_timeout: Option<u64>,
    /// If the test fails, run it up to this many times more before refusing
    /// [default: 0]
    #[arg(long, value_name = "TIMES", conflicts_with_all = ["verified", "no_verify"])]
    reruns: Option<u32>,
    /// If changes fail together, run up to this many tests at once to find out which
    /// [default: the setting fit.jobs, or 1]
    #[arg(long, value_name = "NUMBER", conflicts_with_all = ["verified", "no_verify"])]
    jobs: Option<NonZeroUsize>,
}

#[derive(Args)]
struct DiffArgs {
    /// Compare with this commit instead of the base; or the name of a workspace, to see
    /// what it changed
    from: Option<String>,
    /// Compare up to this commit, or the files of this workspace, instead of the files as
    /// they are now
    to: Option<String>,
    /// Only these files or directories, as with --path. They come after the commits, and
    /// can also be all there is
    #[arg(value_name = "PATH", value_parser = names::Name)]
    more: Vec<String>,
    #[command(flatten)]
    place: Place,
    /// Only this file or directory (repeatable)
    #[arg(long = "path", value_name = "PATH", value_parser = names::Name)]
    paths: Vec<String>,
    /// Only count the lines
    #[arg(long)]
    stat: bool,
    /// Only list the files that changed
    #[arg(long, conflicts_with_all = ["stat", "all"])]
    name_only: bool,
    /// Unless in a terminal, long files are left out: show them too
    #[arg(long)]
    all: bool,
}

#[derive(Args)]
struct HistoryArgs {
    /// The name of a workspace stands for the branch it lands on [default: the branch you
    /// are on or land on]
    range: Option<String>,
    /// Only commits that changed these, as with --path. They come after the range, and can
    /// also be all there is
    #[arg(value_name = "PATH", value_parser = names::Name)]
    more: Vec<String>,
    #[arg(short = 'n', long, default_value_t = 20)]
    limit: usize,
    /// Only commits that changed this file or directory (repeatable)
    #[arg(long = "path", value_name = "PATH", value_parser = names::Name)]
    paths: Vec<String>,
    #[arg(long)]
    author: Option<String>,
    /// Only commits with this in their message
    #[arg(long, value_name = "PATTERN")]
    grep: Option<String>,
    #[arg(long, value_name = "DATE")]
    since: Option<String>,
    #[arg(long, value_name = "DATE")]
    until: Option<String>,
}

#[derive(Args)]
struct ShowArgs {
    #[arg(value_name = "COMMIT[:PATH]", value_parser = names::Name)]
    what: String,
    /// Only what the commit changed at these, as with --path
    #[arg(value_name = "PATH", value_parser = names::Name)]
    more: Vec<String>,
    /// Only what the commit changed in this file or directory (repeatable)
    #[arg(long = "path", value_name = "PATH", value_parser = names::Name)]
    paths: Vec<String>,
    /// Only count the lines
    #[arg(long)]
    stat: bool,
    /// Only list the files that changed
    #[arg(long, conflicts_with_all = ["stat", "all"])]
    name_only: bool,
    /// Unless in a terminal, long files are left out: show them too
    #[arg(long)]
    all: bool,
    /// Write the file here, of any size and kind, instead of showing it
    #[arg(long, value_name = "FILE",
          conflicts_with_all = ["all", "more", "name_only", "paths", "stat"])]
    output: Option<PathBuf>,
}

#[derive(Args)]
struct GrepArgs {
    /// A regular expression, as grep -E takes it
    pattern: String,
    #[arg(value_name = "PATH", value_parser = names::Name)]
    paths: Vec<String>,
    #[arg(long, value_name = "COMMIT")]
    at: Option<String>,
    #[arg(short, long)]
    ignore_case: bool,
    /// Only show the names of the files
    #[arg(short = 'l', long)]
    names: bool,
    /// Only show how many lines match in each file
    #[arg(short, long, conflicts_with = "names")]
    count: bool,
    /// Also show this many lines after each match
    #[arg(short = 'A', long, value_name = "LINES", conflicts_with_all = ["names", "count"])]
    after_context: Option<usize>,
    /// Also show this many lines before each match
    #[arg(short = 'B', long, value_name = "LINES", conflicts_with_all = ["names", "count"])]
    before_context: Option<usize>,
    /// Also show this many lines on both sides
    #[arg(short = 'C', long, value_name = "LINES", conflicts_with_all = ["names", "count"])]
    context: Option<usize>,
}

#[derive(Args)]
struct CheckArgs {
    /// [default: the branch you are on or land on]
    branch: Option<String>,
    /// The command that must pass [default: the setting fit.verify]
    #[arg(long, value_name = "COMMAND")]
    verify: Option<String>,
    /// A commit that passes [default: the newest that did in an earlier check]
    #[arg(long, value_name = "COMMIT")]
    good: Option<String>,
    #[command(flatten)]
    warm: Warm,
    /// Seconds before a run is stopped and counts as failed
    #[arg(long, value_name = "SECONDS", default_value_t = 1800)]
    verify_timeout: u64,
    /// If a commit fails, test it up to this many times more to be sure
    #[arg(long, value_name = "TIMES", default_value_t = 0)]
    reruns: u32,
    /// Take the commit that broke it back, if the branch passes without it
    #[arg(long)]
    revert: bool,
    #[command(flatten)]
    signoff: SignOff,
}

// Deferred: to describe the options of all commands takes longer than many commands do.
// A `///` on a struct of options would then replace what the command says about itself.
#[derive(Subcommand)]
#[command(defer = true)]
enum Cmd {
    /// Start a repository, with the files that are there as its first commit
    Init {
        /// [default: here]
        dir: Option<PathBuf>,
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(
            short,
            long,
            default_value = "Initial commit",
            allow_hyphen_values = true
        )]
        message: String,
        #[command(flatten)]
        signoff: SignOff,
        /// Also commit files that look like keys or passwords
        #[arg(long)]
        allow_secrets: bool,
    },
    /// Copy a repository from somewhere else
    Clone {
        url: String,
        /// [default: named after the repository]
        dir: Option<String>,
        /// Check out this branch
        #[arg(long)]
        branch: Option<String>,
        /// Get only this many of the newest commits
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        depth: Option<u32>,
    },
    /// Show where you are and what changed
    Status {
        /// Show this workspace instead
        #[arg(conflicts_with = "workspace")]
        name: Option<String>,
        #[command(flatten)]
        target: Target,
    },
    /// Create a branch, and a workspace of the same name that lands on it
    Start(StartArgs),
    /// Create an isolated workspace
    Spawn(SpawnArgs),
    /// Show all workspaces
    List,
    /// Save the workspace's current files, including untracked ones
    Checkpoint {
        #[command(flatten)]
        target: Target,
        #[arg(short, long, allow_hyphen_values = true)]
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
    /// Show a workspace's checkpoints, or outside of one the newest of every workspace
    Log {
        /// Show this workspace
        #[arg(conflicts_with_all = ["workspace", "main"])]
        name: Option<String>,
        #[command(flatten)]
        place: Place,
        /// [default: 50, or 5 of each if it shows every workspace]
        #[arg(short = 'n', long)]
        limit: Option<usize>,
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
    /// Show what a workspace changed since its base, or what differs between commits
    Diff(DiffArgs),
    /// List the commits of a branch, or of a range such as v1..main
    History(HistoryArgs),
    /// Print the newest commit that two branches or commits have in common
    #[command(visible_alias = "merge-base")]
    Base {
        #[arg(value_name = "COMMIT")]
        one: String,
        /// [default: the branch you are on or land on]
        #[arg(value_name = "COMMIT")]
        other: Option<String>,
        /// After merges in both directions there can be several: print them all
        #[arg(long)]
        all: bool,
    },
    /// Show a commit, or as <commit>:<path> a file as it was
    Show(ShowArgs),
    /// Make the changes of a commit again, in a workspace
    Pick {
        #[arg(required = true)]
        commits: Vec<String>,
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        choice: Choice,
    },
    /// Take the changes of a commit back, in a workspace
    Revert {
        #[arg(required = true)]
        commits: Vec<String>,
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        choice: Choice,
    },
    /// Give files or directories back the contents they had
    Restore {
        /// Relative to the top of the workspace
        #[arg(required = true, value_parser = names::Name)]
        paths: Vec<String>,
        /// Commit or checkpoint [default: the workspace's base]
        #[arg(long, value_name = "COMMIT")]
        from: Option<String>,
        #[command(flatten)]
        target: Target,
    },
    /// Find the commit that broke something, by running a command
    Bisect {
        /// A commit where the command passes
        #[arg(long, value_name = "COMMIT")]
        good: String,
        /// A commit where it fails [default: the newest]
        #[arg(long, value_name = "COMMIT")]
        bad: Option<String>,
        /// Shell command; an exit status of 125 means that it cannot tell
        #[arg(long, value_name = "COMMAND")]
        run: String,
        #[command(flatten)]
        warm: Warm,
        /// Seconds that one run of the command may take
        #[arg(long, value_name = "SECONDS", default_value_t = 1800)]
        timeout: u64,
    },
    /// Say what a workspace works on, so that no other agent does the same
    Claim {
        /// Any text that agents agree on, such as an issue number; without one, list all claims
        #[arg(value_name = "TASK")]
        tasks: Vec<String>,
        /// Even if another workspace has it
        #[arg(long, requires = "tasks", conflicts_with = "release")]
        take: bool,
        /// With --take: only if the other one has done nothing for so long. Edits, checkpoints
        /// and running tests count
        #[arg(long, value_name = "MINUTES", requires = "take")]
        idle: Option<u32>,
        /// Give these up, or all of the workspace
        #[arg(long)]
        release: bool,
        #[command(flatten)]
        target: Target,
    },
    /// Find workspaces that touch the same files or would conflict
    Overlaps,
    /// Prepare a change that ends what keeps going wrong, and tell later whether it did
    Evolve(EvolveArgs),
    /// Show what keeps going wrong here, and how many commands a landed change takes
    Retro {
        /// How far to look back
        #[arg(long, value_name = "DAYS", default_value_t = 30)]
        days: u32,
        /// Also use the record of the repository in this directory (repeatable)
        #[arg(long = "in", value_name = "DIR")]
        others: Vec<PathBuf>,
        /// Also show what happened only once or twice
        #[arg(long)]
        all: bool,
    },
    /// Bring newly landed work into a workspace
    Sync {
        #[command(flatten)]
        target: Target,
    },
    /// Show both sides of every conflict with the target branch
    Conflicts {
        #[command(flatten)]
        target: Target,
        /// Show those of the target branch with this branch or commit instead
        #[arg(long, value_name = "COMMIT")]
        with: Option<String>,
        /// Unless in a terminal, very long files are left out: show them too
        #[arg(long)]
        all: bool,
        /// Only these files, however long, relative to the top of the workspace
        #[arg(value_parser = names::Name)]
        files: Vec<String>,
    },
    /// Sync, keeping the workspace's version of files you have merged by hand
    Resolve {
        #[command(flatten)]
        target: Target,
        /// The target commit you merged with, as shown by `conflicts`
        #[arg(long, value_name = "COMMIT")]
        at: String,
        /// Files, relative to the top of the workspace
        #[arg(required = true, value_parser = names::Name)]
        files: Vec<String>,
    },
    /// Show the agent, prompt and test run behind a line
    Why {
        /// Or several lines, as in src/main.rs:42-50
        #[arg(value_name = "FILE:LINE", value_parser = names::Name)]
        spot: String,
    },
    /// Turn the workspace's changes into one commit on its target branch
    Land(LandArgs),
    /// Land, push, open a pull request and wait for its checks; with --merge also merge it
    Deliver(DeliverArgs),
    /// Test a branch as it is, and find the commit that broke it
    Check(CheckArgs),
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
        /// With --delete: also on the remote
        #[arg(long, requires = "delete")]
        push: bool,
        /// With --delete: even if no other branch has its commits
        #[arg(long, requires = "delete")]
        force: bool,
        /// With --push: [default: the branch's own remote, the only remote, or origin]
        #[arg(long, requires = "push")]
        remote: Option<String>,
        /// Give it another name
        #[arg(long, value_name = "NEW NAME", requires = "name",
              conflicts_with_all = ["from", "delete"])]
        rename: Option<String>,
    },
    /// Check out another branch in the main working tree
    Switch { branch: String },
    /// Merge a branch or commit into a branch, also if they conflict
    Merge {
        #[arg(value_name = "BRANCH OR COMMIT")]
        from: String,
        /// [default: the branch you are on or land on]
        #[arg(long, value_name = "BRANCH")]
        into: Option<String>,
        #[arg(short, long, allow_hyphen_values = true)]
        message: Option<String>,
        #[command(flatten)]
        signoff: SignOffMerge,
        /// The target commit you merged with, as shown by `conflicts --with`
        #[arg(long, value_name = "COMMIT")]
        at: Option<String>,
        #[command(flatten)]
        choice: Choice,
        #[command(flatten)]
        target: Target,
    },
    /// Create, push or delete a tag, or list all tags
    Tag {
        /// Leave out to list
        name: Option<String>,
        /// What to tag [default: the branch you are on or land on]
        #[arg(long, value_name = "COMMIT", requires = "name")]
        at: Option<String>,
        #[arg(short, long, requires = "name", allow_hyphen_values = true)]
        message: Option<String>,
        #[arg(long, requires = "name", conflicts_with_all = ["at", "message"])]
        delete: bool,
        /// Do the same on the remote; a tag that exists here is only pushed
        #[arg(long, requires = "name")]
        push: bool,
        /// [default: the only remote, or origin]
        #[arg(long, requires = "push")]
        remote: Option<String>,
    },
    /// List or change the remotes
    Remote {
        #[command(subcommand)]
        command: Option<RemoteCmd>,
    },
    /// Show or change a setting of git, such as user.name, or of fit
    #[command(after_help = "\
Settings of fit, which options override:
  fit.verify        The command that `land` and `check` run
  fit.warm          Git-ignored paths to copy to new workspaces and checkouts for
                    tests, separated by commas
  fit.setup         A command to run in every new workspace, such as npm ci
  fit.teardown      A command to run in a workspace before `drop` removes it
  fit.jobs          How many tests `land` may run at once to find what fails
  fit.signoff       true if `land`, `commit`, `merge` and `init` are to add a line
                    Signed-off-by
  fit.authorEmail   Your address in the commits of `pr merge`
  fit.deleteBranch  true if `pr merge` is to delete the branch on GitHub")]
    Config {
        key: String,
        /// Leave out to show it
        value: Option<String>,
        #[arg(long, conflicts_with = "value")]
        unset: bool,
        /// For all your repositories
        #[arg(long)]
        global: bool,
    },
    /// Commit everything that changed in the main working tree
    Commit {
        #[arg(short, long, allow_hyphen_values = true)]
        message: String,
        #[command(flatten)]
        signoff: SignOff,
        /// Even if a new file looks like it holds a key or a password
        #[arg(long)]
        allow_secrets: bool,
    },
    /// Move a branch to another commit; edits that this would overwrite stop it
    Reset {
        /// Such as main~1, or one that fit moves shows
        #[arg(value_name = "COMMIT")]
        to: String,
        /// [default: the branch you are on or land on]
        #[arg(long)]
        branch: Option<String>,
    },
    /// Show where a branch has been, also at commits that it lost
    Moves {
        /// [default: the branch you are on or land on]
        branch: Option<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Give up a merge, rebase, cherry-pick or revert that git has not finished here
    Abort,
    /// Choose which directories a workspace has
    Only {
        /// Bring these in too
        #[arg(value_name = "DIRECTORY", required_unless_present_any = ["remove", "all"])]
        add: Vec<String>,
        /// Leave this one out; files with changes stay
        #[arg(long, value_name = "DIRECTORY")]
        remove: Vec<String>,
        /// Bring in everything
        #[arg(long, conflicts_with_all = ["add", "remove"])]
        all: bool,
        #[command(flatten)]
        target: Target,
    },
    /// List the files that are not ignored, or those of a commit
    Files {
        /// If there is nothing at the first one, it can also be a commit
        #[arg(value_name = "PATH", value_parser = names::Name)]
        paths: Vec<String>,
        #[arg(long, value_name = "COMMIT")]
        at: Option<String>,
    },
    /// Find lines in the files that are not ignored, or in those of a commit
    Grep(GrepArgs),
    /// Make the repository smaller and faster; never deletes what could be wanted back
    Gc,
    /// Say which command of fit does what one of git did
    #[command(hide = true)]
    Git {
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "ARGUMENTS"
        )]
        args: Vec<String>,
    },
    /// Pull requests on GitHub
    Pr(github::pr::Pr),
    /// Issues on GitHub
    Issue(github::issue::Issue),
    /// Releases on GitHub
    Release(github::release::Release),
    /// Runs of GitHub Actions
    Run(github::run::Run),
    /// Repositories on GitHub
    Repo(github::repos::Repos),
    /// Ask GitHub for anything else
    #[command(allow_missing_positional = true)]
    Api {
        /// GET, POST, PUT, PATCH or DELETE [default: GET]
        method: Option<String>,
        /// The method, for who knows it from GitHub's `gh`
        #[arg(
            short = 'X',
            long = "method",
            value_name = "METHOD",
            hide = true,
            conflicts_with = "method"
        )]
        chosen: Option<String>,
        /// As in repos/{owner}/{repo}/labels, where the braces are filled in; or graphql
        path: String,
        /// JSON to send, or @<file>, or @- for standard input
        #[arg(long, value_name = "JSON")]
        data: Option<String>,
        /// Save the answer in this new file, whatever it is, such as a zip
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
        #[command(flatten)]
        which: github::Which,
    },
    /// See what is new on a remote, without changing your branches
    Fetch {
        /// [default: the only remote, or origin]
        #[arg(long)]
        remote: Option<String>,
        /// Forget the remote's branches that were deleted there
        #[arg(long)]
        prune: bool,
        /// Also get the history that a shallow clone left out
        #[arg(long)]
        unshallow: bool,
    },
    /// Bring a remote's new commits into a branch, merging if both sides moved
    Pull {
        /// [default: the branch you are on or land on]
        branch: Option<String>,
        /// [default: the branch's own remote, the only remote, or origin]
        #[arg(long)]
        remote: Option<String>,
    },
    /// Send a branch's landed commits to a remote
    Push {
        /// [default: the branch you are on or land on]
        branch: Option<String>,
        /// Drop commits there that the branch lacks, if the remote is still at this one
        #[arg(long, value_name = "COMMIT")]
        replacing: Option<String>,
        /// Name of the branch on the remote [default: the same name]
        #[arg(long, value_name = "NAME")]
        to: Option<String>,
        /// [default: the branch's own remote, the only remote, or origin]
        #[arg(long)]
        remote: Option<String>,
    },
    /// Remove a workspace, keeping its checkpoints
    Drop {
        /// Remove this workspace, or these [default: the one you are in]
        #[arg(value_name = "NAME", conflicts_with_all = ["workspace", "landed"])]
        names: Vec<String>,
        #[command(flatten)]
        target: Target,
        /// Remove all others whose work has landed and that nobody uses any more
        #[arg(long, conflicts_with = "workspace")]
        landed: bool,
        /// With --landed: only if nothing happened there for so long [default: 60]
        #[arg(long, value_name = "MINUTES", requires = "landed")]
        idle: Option<u32>,
        /// Then delete its branch here too, if another branch has all its commits
        #[arg(long, conflicts_with = "landed")]
        delete_branch: bool,
        /// Do not run the command of the setting fit.teardown
        #[arg(long)]
        no_teardown: bool,
    },
    /// Everything there is to know about fit, for agents: read this first
    Guide {
        /// `commands` for all commands and options, `git` for what to use instead of git's,
        /// `permissions` for rules that let agents run fit without asking, or the name of a command [default: the handbook]
        topic: Option<String>,
    },
    /// Teach the coding agents on this computer to use fit, or list them
    Agents {
        #[command(subcommand)]
        command: Option<AgentsCmd>,
    },
    /// Replace fit itself with the latest release
    Update {
        /// Only say whether there is a newer release
        #[arg(long)]
        check: bool,
    },
}

#[derive(Subcommand)]
#[command(defer = true)]
enum RemoteCmd {
    /// List them (also without a command)
    List,
    Add {
        name: String,
        url: String,
    },
    Remove {
        name: String,
    },
    Rename {
        name: String,
        new: String,
    },
    SetUrl {
        name: String,
        url: String,
    },
}

#[derive(Subcommand)]
#[command(defer = true)]
enum AgentsCmd {
    /// Show which agents are here, and whether they know fit
    List,
    /// Give agents a skill that teaches them fit, in every session from now on
    Add {
        /// claude, codex, antigravity, gemini, cursor, copilot, opencode or other
        /// [default: all that are here]
        agents: Vec<String>,
    },
    /// Bring the skills that are there up to this version of fit
    Refresh,
    /// Remove these skills
    Remove {
        /// [default: all agents]
        agents: Vec<String>,
    },
}

/// What to land, from which workspace, with the settings that count.
fn landing(repo: &Repo, message: String, how: HowToLand) -> Result<(Workspace, Land)> {
    let HowToLand {
        target,
        signoff,
        paths,
        verified,
        verify,
        no_verify,
        no_hooks,
        verify_timeout,
        reruns,
        jobs,
    } = how;
    let commit = Outside::Other("to commit what changed here: fit commit -m <message>");
    let workspace = repo.select(target.workspace.as_deref(), commit)?;
    let verify = match verify {
        None if !verified && !no_verify => repo.git.config(settings::VERIFY)?,
        given => given,
    };
    let about_tests = verify_timeout.is_some() || reruns.is_some() || jobs.is_some();
    if verify.is_none() && about_tests {
        return Err(Error::new(
            "bad_arguments",
            "--verify-timeout, --reruns and --jobs are about a test: add --verify, or set \
             fit.verify",
        ));
    }
    let tuned = match &verify {
        Some(command) => {
            let jobs = match jobs {
                None => settings::jobs(&repo.git)?,
                given => given.map(NonZeroUsize::get),
            };
            tune::landing(repo, command, reruns, jobs)?
        }
        None => tune::Tuned {
            reruns: 0,
            jobs: 1,
            why: Vec::new(),
        },
    };
    let args = Land {
        message,
        paths,
        signoff,
        hooks: !no_hooks,
        verified,
        verify,
        timeout_secs: verify_timeout.unwrap_or(1800),
        reruns: tuned.reruns,
        jobs: tuned.jobs,
        tuned: tuned.why,
    };
    Ok((workspace, args))
}

/// The current directory. It can be gone, as after `fit drop` in the workspace itself.
fn current_dir() -> Result<PathBuf> {
    std::env::current_dir().map_err(|e| {
        if e.kind() != std::io::ErrorKind::NotFound {
            return e.into();
        }
        // The shell still knows where that was.
        let was = std::env::var_os("PWD").map(PathBuf::from);
        let main = was.iter().flat_map(|was| was.ancestors()).find_map(|dir| {
            dir.extension().filter(|e| *e == "fit")?;
            Some(dir.with_extension("")).filter(|main| main.is_dir())
        });
        let to = main.map_or("another directory".into(), |main| {
            main.display().to_string()
        });
        Error::new(
            "directory_gone",
            format!(
                "the directory you are in no longer exists, as after fit drop, so nothing was \
                 done; first: cd {to}"
            ),
        )
    })
}

fn run(command: Cmd, as_json: bool) -> Result<Report> {
    let cwd = current_dir()?;
    let maybe_repo = || match Repo::discover(&cwd) {
        Ok(repo) => Ok(Some(repo)),
        Err(e) if e.code == "not_a_repo" => Ok(None),
        Err(e) => Err(e),
    };
    // These work outside a repository too.
    let command = match command {
        Cmd::Update { check } => return update::update(check),
        Cmd::Guide { topic } => return guide::show(topic.as_deref()),
        Cmd::Agents { command } => {
            return match command {
                None | Some(AgentsCmd::List) => agents::list(),
                Some(AgentsCmd::Add { agents }) => agents::add(&agents),
                Some(AgentsCmd::Refresh) => agents::refresh(),
                Some(AgentsCmd::Remove { agents }) => agents::remove(&agents),
            };
        }
        Cmd::Init {
            dir,
            branch,
            message,
            signoff,
            allow_secrets,
        } => {
            let args = setup::Init {
                branch,
                message,
                signoff,
                allow_secrets,
            };
            return setup::init(&cwd, dir.as_deref(), args);
        }
        Cmd::Clone {
            url,
            dir,
            branch,
            depth,
        } => {
            let args = setup::Clone {
                url,
                dir,
                branch,
                depth,
            };
            return setup::clone(&cwd, args);
        }
        Cmd::Config {
            key,
            value,
            unset,
            global,
        } => return setup::config(&cwd, &key, value.as_deref(), unset, global),
        Cmd::Git { args } => return Err(tree::instead_of_git(&args)),
        Cmd::Pr(args) => return github::pr::run(maybe_repo()?.as_ref(), &cwd, args),
        Cmd::Issue(args) => return github::issue::run(maybe_repo()?.as_ref(), args),
        Cmd::Release(args) => return github::release::run(maybe_repo()?.as_ref(), &cwd, args),
        Cmd::Run(args) => return github::run::run(maybe_repo()?.as_ref(), &cwd, args),
        Cmd::Repo(args) => return github::repos::run(maybe_repo()?.as_ref(), args),
        Cmd::Api {
            method,
            chosen,
            path,
            data,
            output,
            which,
        } => {
            let repo = maybe_repo()?;
            let method = method.or(chosen);
            let (data, output) = (data.as_deref(), output.as_deref());
            return github::api(
                repo.as_ref(),
                &which,
                method.as_deref(),
                &path,
                data,
                output,
            );
        }
        other => other,
    };
    // Never freed: the process is about to end, and the system is quicker at that.
    let repo = std::mem::ManuallyDrop::new(Repo::discover(&cwd)?);
    let select = |t: Target, outside| repo.select(t.workspace.as_deref(), outside);
    let pick = |t: Target| select(t, Outside::Workspaces);
    let find = |p: Place, outside| -> Result<Workspace> {
        if p.main {
            repo.need_main_tree()
        } else {
            select(p.target, outside)
        }
    };
    match command {
        Cmd::Start(StartArgs {
            name,
            from,
            path,
            warm,
            setup,
            only,
            agent,
        }) => commands::start(
            &repo,
            &cwd,
            from,
            Spawn {
                name,
                onto: None,
                from: None,
                path,
                warm: settings::warm(&repo, warm.warm, warm.no_warm)?,
                only,
                agent,
                setup: env::command(&repo, setup.setup, setup.no_setup, settings::SETUP)?,
            },
        ),
        Cmd::Spawn(SpawnArgs {
            name,
            onto,
            from,
            path,
            warm,
            setup,
            only,
            agent,
        }) => commands::spawn(
            &repo,
            &cwd,
            Spawn {
                name,
                onto,
                from,
                path,
                warm: settings::warm(&repo, warm.warm, warm.no_warm)?,
                only,
                agent,
                setup: env::command(&repo, setup.setup, setup.no_setup, settings::SETUP)?,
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
            &select(target, Outside::Save)?,
            CheckpointArgs {
                message,
                agent,
                model,
                prompt,
                verify,
                as_json,
            },
        ),
        Cmd::Log {
            name: Some(name),
            limit,
            all,
            ..
        } => {
            // People who know git expect to list commits, also of a range, which is no valid name.
            let ws = repo.select(Some(&name), Outside::Workspaces);
            let ws = ws.map_err(|e| match e.code {
                "unknown_workspace" | "invalid_name" => habits::not_a_workspace("log", &name, e),
                _ => e,
            })?;
            commands::log(&repo, &ws, limit, all)
        }
        Cmd::Log {
            place, limit, all, ..
        } => {
            if place.main || place.target.workspace.is_some() || repo.current()?.is_some() {
                commands::log(&repo, &find(place, Outside::Main)?, limit, all)
            } else {
                commands::log_of_each(&repo, limit, all)
            }
        }
        Cmd::Undo { place, steps, to } => {
            commands::undo(&repo, &find(place, Outside::Main)?, steps.into(), to)
        }
        Cmd::Save => watch::save(&repo, &repo.here()?),
        Cmd::Watch { interval } => watch::watch(&repo, Duration::from_secs(interval), as_json),
        Cmd::Conflicts {
            target,
            with,
            all,
            files,
        } => conflicts::show(&repo, &pick(target)?, with.as_deref(), &files, all),
        Cmd::Resolve { target, at, files } => {
            conflicts::resolve(&repo, &pick(target)?, &at, &files)
        }
        Cmd::Why { spot } => why::why(&repo, &cwd, &spot),
        Cmd::Status { name, target } => {
            let ws = match name.or(target.workspace) {
                Some(name) => Some(repo.select(Some(&name), Outside::Workspaces)?),
                None => repo.current()?,
            };
            inspect::status(&repo, ws)
        }
        Cmd::Diff(DiffArgs {
            from,
            to,
            more,
            mut place,
            mut paths,
            stat,
            name_only,
            all,
        }) => {
            let typed = from.into_iter().chain(to).chain(more).collect();
            let mut revs = inspect::without_paths(&repo, typed, 2, &mut paths)?.into_iter();
            let (mut from, to) = (revs.next(), revs.next());
            if let (Some(name), None, None, false) =
                (&from, &to, &place.target.workspace, place.main)
                && repo.instead_of_commit(name)?.is_some()
            {
                place.target.workspace = from.take();
            }
            inspect::diff(
                &repo,
                || find(place, Outside::Main),
                inspect::Diff {
                    from,
                    to,
                    paths,
                    stat,
                    name_only,
                    all,
                },
            )
        }
        Cmd::History(HistoryArgs {
            range,
            more,
            limit,
            mut paths,
            author,
            grep,
            since,
            until,
        }) => {
            let typed = range.into_iter().chain(more).collect();
            let range = inspect::without_paths(&repo, typed, 1, &mut paths)?.pop();
            inspect::history(
                &repo,
                &cwd,
                inspect::History {
                    range,
                    limit,
                    paths,
                    author,
                    grep,
                    since,
                    until,
                },
            )
        }
        Cmd::Base { one, other, all } => inspect::base(&repo, &cwd, &one, other, all),
        Cmd::Show(ShowArgs {
            what,
            more,
            mut paths,
            stat,
            name_only,
            all,
            output,
        }) => {
            inspect::without_paths(&repo, more, 0, &mut paths)?;
            let part = inspect::Part {
                paths,
                stat,
                name_only,
                all,
            };
            match output {
                Some(file) => inspect::write_file(&repo, &cwd, &what, &file),
                None => inspect::show(&repo, &what, part),
            }
        }
        Cmd::Commit {
            message,
            signoff,
            allow_secrets,
        } => tree::commit(&repo, &message, signoff, allow_secrets),
        Cmd::Reset { to, branch } => tree::reset(&repo, &cwd, &to, branch),
        Cmd::Moves { branch, limit } => tree::moves(&repo, &cwd, branch, limit),
        Cmd::Abort => tree::abort(&repo),
        Cmd::Only {
            add,
            remove,
            all,
            target,
        } => tree::only(&repo, &pick(target)?, tree::Only { add, remove, all }),
        Cmd::Files { paths, at } => match search::files(&repo, at.as_deref(), &paths, as_json) {
            // As in `git ls-tree <commit> <path>`. A path of that name goes first.
            Err(e) if e.code == "unknown_file" && at.is_none() => match paths.split_first() {
                Some((rev, rest)) if repo.git_here().commit_id(rev).is_ok() => {
                    search::files(&repo, Some(rev), rest, as_json)
                }
                _ => Err(e),
            },
            found => found,
        },
        Cmd::Grep(GrepArgs {
            pattern,
            paths,
            at,
            ignore_case,
            names,
            count,
            after_context,
            before_context,
            context,
        }) => search::grep(
            &repo,
            search::Grep {
                pattern,
                at,
                paths,
                ignore_case,
                names,
                count,
                before: before_context.or(context).unwrap_or(0),
                after: after_context.or(context).unwrap_or(0),
            },
        ),
        Cmd::Gc => gc::run(&repo),
        Cmd::Pick {
            commits,
            target,
            choice,
        } => change::transfer(&repo, &pick(target)?, Way::Pick, &commits, &choice),
        Cmd::Revert {
            commits,
            target,
            choice,
        } => change::transfer(&repo, &pick(target)?, Way::Revert, &commits, &choice),
        Cmd::Restore {
            paths,
            from,
            target,
        } => change::restore(&repo, &pick(target)?, &paths, from.as_deref()),
        Cmd::Bisect {
            good,
            bad,
            run,
            warm,
            timeout,
        } => {
            let args = bisect::Args {
                good,
                bad,
                command: run,
                warm: settings::warm(&repo, warm.warm, warm.no_warm)?,
                limit: Duration::from_secs(timeout),
            };
            bisect::bisect(&repo, args)
        }
        Cmd::Claim {
            tasks,
            take,
            idle,
            release,
            target,
        } => {
            let take = match (take, idle) {
                (_, Some(minutes)) => claims::Take::Idle(u64::from(minutes) * 60),
                (true, None) => claims::Take::Always,
                (false, None) => claims::Take::Never,
            };
            if tasks.is_empty() && !release {
                return claims::list(&repo);
            }
            let ws = select(target, Outside::Workspaces)?;
            match release {
                true => claims::release(&repo, &ws, &tasks),
                false => claims::claim(&repo, &ws, &tasks, take),
            }
        }
        Cmd::Overlaps => commands::overlaps(&repo),
        Cmd::Evolve(EvolveArgs { review: true, .. }) => evolve::review(&repo),
        Cmd::Evolve(EvolveArgs {
            finding,
            others,
            agent,
            warm,
            setup,
            ..
        }) => evolve::evolve(
            &repo,
            &cwd,
            evolve::Args {
                finding,
                others,
                agent,
                warm: settings::warm(&repo, warm.warm, warm.no_warm)?,
                setup: env::command(&repo, setup.setup, setup.no_setup, settings::SETUP)?,
            },
        ),
        Cmd::Retro { days, others, all } => retro::retro(&repo, days, &others, all),
        Cmd::Sync { target } => {
            let pull = Outside::Other("to get what is new on the remote: fit pull");
            let ws = select(target, pull)?;
            commands::sync(&repo, &ws).map_err(|e| conflicts::with_sides(&repo, &ws, e, as_json))
        }
        Cmd::Land(LandArgs { message, how }) => {
            let (workspace, args) = landing(&repo, message, how)?;
            commands::land(&repo, &workspace, args)
                .map_err(|e| conflicts::with_sides(&repo, &workspace, e, as_json))
        }
        Cmd::Deliver(DeliverArgs {
            message,
            how,
            order,
            ..
        }) => {
            let (workspace, land) = match message {
                Some(message) => {
                    let (workspace, args) = landing(&repo, message, how)?;
                    (workspace, Some(args))
                }
                None => (pick(how.target)?, None),
            };
            github::deliver::deliver(&repo, &cwd, &workspace, land, order, as_json)
                .map_err(|e| conflicts::with_sides(&repo, &workspace, e, as_json))
        }
        Cmd::Check(CheckArgs {
            branch,
            verify,
            good,
            warm,
            verify_timeout,
            reruns,
            revert,
            signoff,
        }) => check::check(
            &repo,
            &Check {
                branch: remote::branch_or_default(&repo, &cwd, branch)?,
                command: match verify {
                    Some(command) => command,
                    None => repo.git.config(settings::VERIFY)?.ok_or_else(|| {
                        Error::new(
                            "bad_arguments",
                            "say what must pass with --verify, or for always with: \
                             fit config fit.verify <command>",
                        )
                    })?,
                },
                good,
                warm: settings::warm(&repo, warm.warm, warm.no_warm)?,
                timeout_secs: verify_timeout,
                reruns,
                revert: revert.then_some(signoff),
            },
        ),
        Cmd::Branch {
            name,
            from,
            delete,
            push,
            force,
            remote,
            rename,
        } => match (name, rename) {
            (Some(name), Some(new)) => remote::rename_branch(&repo, &name, &new),
            (Some(name), None) if delete => {
                let args = remote::Delete {
                    force,
                    push,
                    remote,
                };
                remote::delete_branch(&repo, &name, args)
            }
            (Some(name), None) => remote::create_branch(&repo, &cwd, &name, from),
            (None, _) => remote::list_branches(&repo),
        },
        Cmd::Switch { branch } => setup::switch(&repo, &branch),
        Cmd::Merge {
            from,
            into,
            message,
            signoff,
            at,
            choice,
            target,
        } => {
            if !choice.is_empty() && at.is_none() {
                return Err(Error::new(
                    "bad_arguments",
                    "with --resolved or --delete, say with --at which target commit you looked at; \
                     fit conflicts --with shows it",
                ));
            }
            // Only files merged by hand are taken from a workspace.
            let workspace = if target.workspace.is_some() || !choice.is_empty() {
                Some(pick(target)?)
            } else {
                None
            };
            let args = merge::Args {
                from,
                into,
                message,
                signoff: signoff.into(),
                at,
                choice,
                workspace,
            };
            merge::merge(&repo, &cwd, args).map_err(|e| match repo.current() {
                // Here it can be settled at once.
                Ok(Some(ws)) if e.details["branch"] == ws.target.as_str() => {
                    conflicts::with_sides(&repo, &ws, e, as_json)
                }
                _ => e,
            })
        }
        Cmd::Tag { name: None, .. } => tags::list(&repo),
        Cmd::Tag {
            name: Some(name),
            at,
            message,
            delete,
            push,
            remote,
        } => {
            let args = tags::Args {
                name,
                at,
                message,
                delete,
                push,
                remote,
            };
            tags::change(&repo, &cwd, args)
        }
        Cmd::Remote { command } => {
            let what = match command {
                None | Some(RemoteCmd::List) => setup::Remote::List,
                Some(RemoteCmd::Add { name, url }) => setup::Remote::Add(name, url),
                Some(RemoteCmd::Remove { name }) => setup::Remote::Remove(name),
                Some(RemoteCmd::Rename { name, new }) => setup::Remote::Rename(name, new),
                Some(RemoteCmd::SetUrl { name, url }) => setup::Remote::SetUrl(name, url),
            };
            setup::remote(&repo, what)
        }
        Cmd::Fetch {
            remote,
            prune,
            unshallow,
        } => remote::fetch(&repo, remote, prune, unshallow),
        Cmd::Pull { branch, remote } => remote::pull(&repo, &cwd, branch, remote),
        Cmd::Push {
            branch,
            to,
            remote,
            replacing,
        } => remote::push(&repo, &cwd, branch, to, remote, replacing),
        Cmd::Drop {
            names,
            target,
            landed,
            idle,
            delete_branch,
            no_teardown,
        } => match landed {
            true => {
                let secs = u64::from(idle.unwrap_or(60)) * 60;
                commands::drop_landed(&repo, secs, !no_teardown)
            }
            false => {
                // All of them have to be there before one goes.
                let all = match names.is_empty() {
                    true => vec![pick(target)?],
                    false => names
                        .into_iter()
                        .map(|name| repo.select(Some(&name), Outside::Workspaces))
                        .collect::<Result<_>>()?,
                };
                commands::drop_workspaces(&repo, &all, !no_teardown, delete_branch)
            }
        },
        Cmd::Update { .. }
        | Cmd::Guide { .. }
        | Cmd::Agents { .. }
        | Cmd::Init { .. }
        | Cmd::Clone { .. }
        | Cmd::Config { .. }
        | Cmd::Git { .. }
        | Cmd::Pr(_)
        | Cmd::Issue(_)
        | Cmd::Release(_)
        | Cmd::Run(_)
        | Cmd::Repo(_)
        | Cmd::Api { .. } => unreachable!("handled above"),
    }
}

fn main() -> ExitCode {
    // Windows gives the first thread much less room than other systems do, and less than the
    // many commands need to be read.
    #[cfg(windows)]
    return std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(fit)
        .map(|thread| thread.join())
        .unwrap_or_else(|e| panic!("could not start: {e}"))
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    #[cfg(not(windows))]
    fit()
}

fn fit() -> ExitCode {
    for var in git::REDIRECTING_VARS {
        // SAFETY: no other thread is running yet.
        unsafe { std::env::remove_var(var) };
    }
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if args == [notice::LOOK] {
        notice::look();
        return ExitCode::SUCCESS;
    }
    let since = std::time::Instant::now();
    // As `Cli::try_parse` does it, but the description is needed once more.
    let mut described = <Cli as clap::CommandFactory>::command();
    let matches = described.try_get_matches_from_mut(std::env::args_os());
    let cli = matches
        .and_then(|mut found| <Cli as clap::FromArgMatches>::from_arg_matches_mut(&mut found))
        .map_err(|e| e.format(&mut described));
    let (args, cli) = match cli {
        Err(e) => match habits::with_look(&args, &e) {
            Some(args) if is_text() => (args.clone(), parse(&args)),
            _ => (args, Err(e)),
        },
        found => (args, found),
    };
    let running = journal::Running::new(&args, &mut described, since);
    let cli = match cli.or_else(|e| read_again(&args, e)) {
        Ok(cli) => cli,
        Err(e) => return misread(&args, running, &e),
    };
    // What reads the JSON may take standard error for part of it.
    let notice = !cli.json && !matches!(cli.command, Cmd::Update { .. });
    let outcome = run(cli.command, cli.json);
    hooks::tell_now();
    running.over(outcome.as_ref().map(|r| &r.json));
    access::end();
    let (mut out, code) = match outcome {
        Ok(r) if cli.json => {
            let mut value = r.json;
            value["ok"] = json!(true);
            (value.to_string(), 0)
        }
        Ok(r) => {
            if limit::limits_text()
                && let Some(warning) = limit::warning(&r.json)
            {
                eprintln!("warning: {warning}");
            }
            // Not in the output, which can be a patch.
            for note in r.json["notes"].as_array().into_iter().flatten() {
                eprintln!("note: {}", note.as_str().unwrap_or_default());
            }
            // Cut and not copied, as it can be long.
            let mut text = r.text;
            text.truncate(text.trim_end().len());
            (text, 0)
        }
        Err(e) if cli.json => (e.to_json().to_string(), e.exit_code()),
        Err(e) => {
            eprintln!("error[{}]: {}", e.code, e.message);
            return ExitCode::from(e.exit_code());
        }
    };
    // Ignore a closed pipe, as in `fit log | head`.
    if !out.is_empty() {
        out.push('\n');
        let _ = std::io::stdout().write_all(out.as_bytes());
    }
    if notice {
        notice::after_command();
    }
    ExitCode::from(code)
}

/// Whether what was typed is text. If not, the arguments that fit has are not the same.
fn is_text() -> bool {
    std::env::args_os().all(|arg| arg.to_str().is_some())
}

fn parse(args: &[String]) -> std::result::Result<Cli, clap::Error> {
    Cli::try_parse_from(std::iter::once("fit").chain(args.iter().map(String::as_str)))
}

/// Read a command line without the options of git that change nothing. If it still makes no
/// sense, the error is the one about what was typed.
fn read_again(args: &[String], error: clap::Error) -> std::result::Result<Cli, clap::Error> {
    if !is_text() {
        return Err(error);
    }
    let mut rest = habits::with_limit(args);
    if rest != args
        && let Ok(cli) = parse(&rest)
    {
        return Ok(cli);
    }
    let mut found = habits::drop_needless(&mut rest, &error);
    while found {
        match parse(&rest) {
            Ok(cli) => return Ok(cli),
            Err(e) => found = habits::drop_needless(&mut rest, &e),
        }
    }
    Err(error)
}

/// Answer a command line that makes no sense, or that asked for help.
fn misread(args: &[String], running: journal::Running, error: &clap::Error) -> ExitCode {
    if !error.use_stderr() {
        error.exit(); // help or the version
    }
    // To ask what there is is no mistake. winget also starts a program like this to see whether
    // it works, and takes any other exit code for a failure.
    if args.is_empty() {
        return match <Cli as clap::CommandFactory>::command().print_help() {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    let explained = habits::explain(args, error);
    let e = explained.clone().unwrap_or_else(|| {
        let why = error.to_string();
        habits::usage(why.trim().trim_start_matches("error: ").to_string())
    });
    running.misread(habits::unknown(error), habits::known_word(args, error), &e);
    if args
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--json")
    {
        let _ = writeln!(std::io::stdout(), "{}", e.to_json());
        return ExitCode::from(e.exit_code());
    }
    match explained {
        Some(e) => {
            eprintln!("error[{}]: {}", e.code, e.message);
            ExitCode::from(e.exit_code())
        }
        None => error.exit(),
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    #[test]
    fn the_arguments_of_all_commands_make_sense() {
        super::Cli::command().debug_assert();
    }

    /// The options are only described once a command is used, which must not change what it is for.
    #[test]
    fn a_command_says_the_same_about_itself_as_the_list() {
        fn check(listed: &clap::Command, built: &clap::Command) {
            for command in built.get_subcommands().filter(|c| c.get_name() != "help") {
                let before = listed.find_subcommand(command.get_name()).unwrap();
                let about = |c: &clap::Command| c.get_about().map(ToString::to_string);
                assert_eq!(about(before), about(command), "{}", command.get_name());
            }
        }
        let listed = super::Cli::command();
        let mut built = listed.clone();
        built.build();
        check(&listed, &built);
    }
}
