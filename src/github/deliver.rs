//! `deliver`: land, push, open a pull request, wait for its checks and, if asked to, merge it,
//! get the result and clean up. What `land`, `pr`, `pull` and `drop` do, in one command.
//!
//! Only what never reached the server is tried again, and nothing is taken back: if a step
//! fails, those before it stay done, and the error says which they were and how to go on.

use super::pr::{Context, Merge, Method, New, merge, open, wait_for_checks};
use super::{Body, Hub, Which, done, harmless_text, str_of};
use crate::commands::{self, Land, Report, short};
use crate::error::{Error, Result};
use crate::reach;
use crate::remote;
use crate::repo::{Repo, Workspace};
use crate::settings;
use clap::Args;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

#[derive(Args)]
pub struct Order {
    /// Title of the pull request [default: the first line of the branch's newest commit]
    #[arg(short, long, allow_hyphen_values = true)]
    title: Option<String>,
    #[command(flatten)]
    body: Body,
    /// Branch to merge into [default: the main branch on GitHub]
    #[arg(long)]
    base: Option<String>,
    /// Remote to push to, such as a fork
    #[arg(long)]
    remote: Option<String>,
    /// Not ready for review yet
    #[arg(long, conflicts_with = "merge")]
    draft: bool,
    /// Only open the pull request, and do not wait for its checks
    #[arg(long, conflicts_with_all = ["merge", "timeout"])]
    no_wait: bool,
    /// Seconds to wait for the checks at most
    #[arg(long, value_name = "SECONDS", default_value_t = 1800)]
    timeout: u64,
    /// Merge it if its checks pass, and bring the result into your own copy of the base
    #[arg(long)]
    merge: bool,
    /// `squash` and `rebase` make new commits, which your own branch lacks
    #[arg(long, value_enum, default_value_t = Method::Merge, requires = "merge")]
    method: Method,
    /// Email address of yours to put in the merge commit
    /// [default: the setting fit.authorEmail]
    #[arg(long, value_name = "EMAIL", requires = "merge")]
    author_email: Option<String>,
    /// After the merge, delete the branch, on GitHub and here, and remove this workspace with
    /// its git-ignored files
    #[arg(long, requires = "merge")]
    drop: bool,
}

/// What is done so far.
struct Progress {
    json: Value,
    text: Vec<String>,
}

impl Progress {
    fn add(&mut self, key: &str, value: Value, text: String) {
        self.json[key] = value;
        self.text.push(text);
    }

    /// Something that went wrong after what matters was done.
    fn warn(&mut self, text: String) {
        if let Some(all) = self.json["warnings"].as_array_mut() {
            all.push(text.clone().into());
        }
        self.text.push(format!("warning: {text}"));
    }

    /// An error after the first step: what was done before it stays done.
    fn stopped(&self, mut e: Error, how: &str) -> Error {
        let so_far = match self.text.is_empty() {
            true => String::new(),
            false => format!("\ndone before that:\n  {}", self.text.join("\n  ")),
        };
        e.message = harmless_text(&format!(
            "{}{so_far}\nto go on: {how}",
            e.message.trim_end()
        ));
        e.details["done"] = self.json.clone();
        e
    }
}

/// `land` is what to land first, or `None` to deliver only what has landed before.
pub fn deliver(
    repo: &Repo,
    cwd: &Path,
    ws: &Workspace,
    land: Option<Land>,
    order: Order,
    as_json: bool,
) -> Result<Report> {
    let hub = Hub::open(Some(repo), &Which::default())?;
    let context = Context {
        hub,
        repo: Some(repo),
        cwd,
    };
    let hub = &context.hub;
    let branch = &ws.target;
    // All that can be wrong with the order is said before anything lands.
    let body = order.body.text()?;
    let author_email = match order.author_email {
        Some(email) => Some(email),
        None => repo.git.config(settings::AUTHOR_EMAIL)?,
    };
    let delete_branch = order.drop || settings::is_on(&repo.git, settings::DELETE_BRANCH)?;
    let base = match order.base {
        Some(base) => base,
        None => str_of(&hub.get(&hub.path(""))?["default_branch"]).to_string(),
    };
    if *branch == base {
        return Err(Error::new(
            "same_branch",
            format!(
                "nothing was landed: this workspace lands on {base}, and a pull request into {base} \
                 must come from another branch; to take the work to one: fit checkpoint, then \
                 fit branch <name>, then fit spawn <name> --onto <name> --from <checkpoint>"
            ),
        ));
    }
    let remote = remote::pick_remote(repo, order.remote, &remote::push_keys(branch))?;

    let mut so_far = Progress {
        json: json!({
            "landed": false, "commit": null, "branch": branch, "base": base,
            "unlanded_files": [], "pull_request": null, "checks_state": null, "merged": false,
            "merge_commit": null, "pulled": false, "dropped": false, "warnings": [],
        }),
        text: Vec::new(),
    };
    if let Some(land) = land {
        let landed = commands::land(repo, ws, land)?;
        if landed.json["landed"] == true {
            so_far.json["landed"] = true.into();
            so_far.add("commit", landed.json["commit"].clone(), landed.text);
        }
    }
    let again = "fit deliver --landed, with the same options";

    // Known without asking: what the remote had when fit last looked.
    let tip = repo.branch_tip(branch)?;
    let theirs = repo.git.commit_id(&format!("refs/remotes/{remote}/{base}"));
    if theirs.is_ok_and(|theirs| repo.git.is_ancestor(&tip, &theirs).unwrap_or(false)) {
        return Err(Error::new(
            "nothing_to_deliver",
            format!("{base} on {remote} already has everything that landed on {branch}"),
        ));
    }

    let new = New {
        branch: Some(branch.clone()),
        title: order.title,
        body,
        base: Some(base.clone()),
        to: None,
        remote: Some(remote),
        draft: order.draft,
    };
    // Tests may have run for minutes before this: a moment without a network must not end it.
    let patient = reach::patiently();
    let opened = open(&context, new).map_err(|e| so_far.stopped(e, again))?;
    drop(patient); // waiting for the checks has a limit of its own
    let number = opened.json["pull_request"]["number"].clone();
    // GitHub can go on showing the commit before this one for a while.
    let commit = opened.json["commit"].clone();
    so_far.json["unlanded_files"] = opened.json["unlanded_files"].clone();
    so_far.add(
        "pull_request",
        opened.json["pull_request"].clone(),
        opened.text,
    );
    if order.no_wait {
        return finish(so_far);
    }

    if !as_json {
        eprintln!("waiting for the checks of #{number}");
    }
    let pull = json!({ "number": number, "head": { "sha": commit } });
    match wait_for_checks(hub, &pull, Some(Duration::from_secs(order.timeout))) {
        Ok(checks) => {
            let count = checks.json["checks"].as_array().map_or(0, Vec::len);
            let text = format!("checks passed: {count}");
            so_far.add("checks_state", checks.json["state"].clone(), text);
        }
        Err(e) if e.code == "no_checks" && !order.merge => {
            let text = "no checks, so nothing was tested on GitHub".to_string();
            so_far.add("checks_state", "none".into(), text);
        }
        Err(e) => {
            let how = match e.code {
                "checks_failed" => "repair it in this workspace, then run fit deliver again".into(),
                "pr_conflict" => {
                    "after that, it goes on with: fit deliver --landed, and the same options".into()
                }
                "no_checks" => format!("to merge it untested: fit pr merge {number}"),
                _ => again.to_string(),
            };
            return Err(so_far.stopped(e, &how));
        }
    }
    if !order.merge {
        return finish(so_far);
    }

    let wanted = Merge {
        method: order.method,
        title: None,
        body: None,
        author_email,
        // Only what was checked.
        at: commit.as_str().map(String::from),
        auto: false,
        cancel_auto: false,
        delete_branch,
    };
    let _patient = reach::patiently();
    let merged = merge(&context, &number.to_string(), wanted)
        .map_err(|e| so_far.stopped(e, again))?
        .json;
    if merged["merged"] != true {
        let text = format!("GitHub took the order to merge #{number}, but has not done it yet");
        so_far.add("merged", false.into(), text);
        return finish(so_far);
    }
    let result = str_of(&merged["commit"]);
    so_far.json["merge_commit"] = result.into();
    let text = format!("merged #{number} into {base} as {}", short(result));
    so_far.add("merged", true.into(), text);
    if let Some(warning) = merged["warning"].as_str() {
        so_far.warn(warning.to_string());
    }

    // It is merged; trouble from here on is no reason to say that it failed.
    if repo.branch_tip(&base).is_ok() {
        match remote::pull(repo, cwd, Some(base.clone()), None) {
            Ok(_) if has(repo, &base, result) => {
                so_far.add("pulled", true.into(), format!("{base} is up to date here"));
            }
            Ok(_) => so_far.warn(format!(
                "the merge is not on the remote yet; get it later with: fit pull {base}"
            )),
            Err(e) => so_far.warn(format!("{base} was not updated here: {}", e.message)),
        }
    }
    if order.drop {
        match commands::drop_delivered(repo, ws) {
            Ok(dropped) => {
                so_far.add("dropped", true.into(), dropped.text);
                if merged["branch_deleted"] == true {
                    let head = commit.as_str().unwrap_or_default();
                    match remote::delete_merged(repo, branch, head) {
                        Ok(_) => so_far.text.push(format!("deleted {branch}")),
                        Err(e) => so_far.warn(format!("kept {branch} here: {}", e.message)),
                    }
                }
            }
            Err(e) => so_far.warn(format!("kept the workspace: {}", e.message)),
        }
    }
    finish(so_far)
}

fn has(repo: &Repo, branch: &str, commit: &str) -> bool {
    let tip = repo.branch_tip(branch);
    tip.is_ok_and(|tip| repo.git.is_ancestor(commit, &tip).unwrap_or(false))
}

fn finish(so_far: Progress) -> Result<Report> {
    done(so_far.json, so_far.text.join("\n"))
}
