//! Pull requests.

use super::issue::{Changes, change_comment, comment_text, conversation, number_in, post_comment};
use super::{
    Body, Hub, Which, done, encoded, harmless_text, indented, names, pause, remote_for, site_of,
    str_of,
};
use crate::commands::{Report, in_parallel, short};
use crate::error::{Error, Result};
use crate::git::Git;
use crate::names;
use crate::remote::{self, branch_or_default};
use crate::repo::Repo;
use crate::settings;
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Args)]
pub struct Pr {
    #[command(flatten)]
    which: Which,
    #[command(subcommand)]
    command: Cmd,
}

// In all of these, a pull request can be given as its number, its URL or its branch.
#[derive(Subcommand)]
#[command(defer = true)]
enum Cmd {
    /// List pull requests, newest first
    List {
        #[arg(long, value_enum, default_value_t = State::Open)]
        state: State,
        /// Only into this branch
        #[arg(long)]
        base: Option<String>,
        /// Only from this branch, as [OWNER:]BRANCH
        #[arg(long)]
        head: Option<String>,
        /// Only by this user
        #[arg(long)]
        author: Option<String>,
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,
    },
    /// Push a branch and open a pull request for it, or update the one it has
    Open {
        /// Branch to push [default: the branch you are on or land on]
        branch: Option<String>,
        /// [default: the first line of the branch's newest commit]
        #[arg(short, long, allow_hyphen_values = true)]
        title: Option<String>,
        #[command(flatten)]
        body: Body,
        /// Branch to merge into [default: the main branch on GitHub]
        #[arg(long)]
        base: Option<String>,
        /// Name of the branch on the remote [default: the same name]
        #[arg(long, value_name = "NAME")]
        to: Option<String>,
        /// Remote to push to, such as a fork
        #[arg(long)]
        remote: Option<String>,
        /// Not ready for review yet
        #[arg(long)]
        draft: bool,
    },
    /// Show a pull request with its reviews and checks
    #[command(visible_alias = "view")]
    Show {
        /// [default: that of the branch you are on or land on]
        pr: Option<String>,
    },
    /// Show what a pull request changes
    Diff {
        /// [default: that of the branch you are on or land on]
        pr: Option<String>,
        /// Only how many lines changed in each file
        #[arg(long, conflicts_with = "name_only")]
        stat: bool,
        /// Only the names of the files
        #[arg(long)]
        name_only: bool,
    },
    /// Get a pull request as a local branch, to try it or to work on it
    Get {
        pr: String,
        /// Name of the local branch [default: pr-<number>]
        #[arg(long = "as", value_name = "BRANCH")]
        name: Option<String>,
    },
    /// Show everything that was said about a pull request
    Comments {
        /// [default: that of the branch you are on or land on]
        pr: Option<String>,
        /// Only threads on lines of code that are not resolved
        #[arg(long)]
        unresolved: bool,
    },
    /// Comment, on the whole or on a line, or change or delete a comment
    Comment {
        pr: String,
        #[command(flatten)]
        body: Body,
        /// Comment on this line of the new version of a file
        #[arg(long, value_name = "FILE:LINE")]
        on: Option<String>,
        /// With --on: the line is one of the old version
        #[arg(long, requires = "on")]
        old: bool,
        /// Answer this comment on a line
        #[arg(long, value_name = "COMMENT", conflicts_with = "on")]
        reply_to: Option<u64>,
        /// Replace this comment instead
        #[arg(long, value_name = "COMMENT", conflicts_with_all = ["on", "reply_to"])]
        edit: Option<u64>,
        /// Delete this comment instead
        #[arg(
            long,
            value_name = "COMMENT",
            conflicts_with_all = ["on", "reply_to", "edit", "body", "body_file"]
        )]
        delete: Option<u64>,
    },
    /// Mark the thread of a comment on a line as resolved
    Resolve {
        pr: String,
        comment: u64,
        /// Open the thread again instead
        #[arg(long)]
        undo: bool,
    },
    /// Approve, ask for changes, or review without a verdict
    #[command(group = clap::ArgGroup::new("verdict").required(true))]
    Review {
        pr: String,
        #[arg(long, group = "verdict")]
        approve: bool,
        #[arg(long, group = "verdict")]
        request_changes: bool,
        #[arg(long, group = "verdict")]
        comment: bool,
        #[command(flatten)]
        body: Body,
    },
    /// Show the checks; exits with 4 if one failed, and with 1 if there are none
    Checks {
        /// One or more, which are looked at together
        /// [default: that of the branch you are on or land on]
        #[arg(value_name = "PR")]
        prs: Vec<String>,
        /// Wait until all of them are done
        #[arg(long)]
        watch: bool,
        /// Seconds to wait at most
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = 1800,
            requires = "watch"
        )]
        timeout: u64,
    },
    /// Change the title, text, base, labels, assignees or reviewers
    Edit {
        pr: String,
        #[command(flatten)]
        edit: Changes,
        /// Branch to merge into
        #[arg(long)]
        base: Option<String>,
        /// User, or a team as ORG/TEAM (repeatable)
        #[arg(long, value_name = "REVIEWER")]
        add_reviewer: Vec<String>,
        /// (repeatable)
        #[arg(long, value_name = "REVIEWER")]
        remove_reviewer: Vec<String>,
    },
    /// Say that a draft is ready for review
    Ready {
        pr: String,
        /// Make it a draft again instead
        #[arg(long)]
        undo: bool,
    },
    /// Merge a pull request on GitHub; get the result with `fit pull`
    Merge {
        pr: String,
        /// `squash` and `rebase` make new commits, which your own branch lacks
        #[arg(long, value_enum, default_value_t = Method::Merge)]
        method: Method,
        /// First line of the commit message
        #[arg(short, long, allow_hyphen_values = true)]
        title: Option<String>,
        /// Rest of the commit message
        #[command(flatten)]
        body: Body,
        /// Email address of yours to put in the commit
        /// [default: the setting fit.authorEmail]
        #[arg(long, value_name = "EMAIL")]
        author_email: Option<String>,
        /// Only if this is still the newest commit [default: what it is now]
        #[arg(long, value_name = "COMMIT")]
        at: Option<String>,
        /// Merge as soon as everything that GitHub requires is there
        #[arg(long)]
        auto: bool,
        /// Take back an earlier --auto instead
        #[arg(long, conflicts_with = "auto")]
        cancel_auto: bool,
        /// Then delete its branch, on GitHub and here [default: the setting fit.deleteBranch,
        /// but not with --auto or --repo]
        #[arg(long, conflicts_with_all = ["auto", "cancel_auto"])]
        delete_branch: bool,
        /// Keep its branch, whatever fit.deleteBranch says
        #[arg(long, conflicts_with = "delete_branch")]
        keep_branch: bool,
    },
    /// Close a pull request without merging it
    Close {
        pr: String,
        /// Say why in a comment first
        #[arg(short, long, value_name = "TEXT", allow_hyphen_values = true)]
        comment: Option<String>,
    },
    /// Open a closed pull request again
    Reopen {
        pr: String,
        /// Say why in a comment first
        #[arg(short, long, value_name = "TEXT", allow_hyphen_values = true)]
        comment: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum State {
    Open,
    /// Also those that were merged
    Closed,
    Merged,
    All,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Method {
    Merge,
    Squash,
    Rebase,
}

fn is_merged(pull: &Value) -> bool {
    !pull["merged_at"].is_null()
}

fn state_of(pull: &Value) -> &str {
    if is_merged(pull) {
        "merged"
    } else if pull["draft"] == true && pull["state"] == "open" {
        "draft"
    } else {
        str_of(&pull["state"])
    }
}

fn facts(pull: &Value) -> Value {
    let mut reviewers = names(&pull["requested_reviewers"], "login");
    reviewers.extend(names(&pull["requested_teams"], "slug"));
    json!({
        "number": pull["number"],
        "title": pull["title"],
        "state": if is_merged(pull) { "merged" } else { str_of(&pull["state"]) },
        "draft": pull["draft"],
        "author": pull["user"]["login"],
        "head": pull["head"]["ref"],
        "head_repo": pull["head"]["repo"]["full_name"],
        "head_commit": pull["head"]["sha"],
        "base": pull["base"]["ref"],
        "labels": names(&pull["labels"], "name"),
        "assignees": names(&pull["assignees"], "login"),
        "waiting_for_review_by": reviewers,
        "created_at": pull["created_at"],
        "updated_at": pull["updated_at"],
        "merged_at": pull["merged_at"],
        "merge_commit": is_merged(pull).then_some(&pull["merge_commit_sha"]),
        "url": pull["html_url"],
    })
}

fn line(pull: &Value) -> String {
    format!(
        "#{}  {}  {}  ({} -> {}, by {})\n",
        pull["number"],
        state_of(pull),
        str_of(&pull["title"]),
        str_of(&pull["head"]["ref"]),
        str_of(&pull["base"]["ref"]),
        str_of(&pull["user"]["login"]),
    )
}

/// The pull requests from a branch, given as `[OWNER:]BRANCH`.
fn from_branch(hub: &Hub, branch: &str, state: &str) -> Result<Vec<Value>> {
    let head = if branch.contains(':') {
        branch.to_string()
    } else {
        format!("{}:{branch}", hub.site.owner)
    };
    let path = hub.path(&format!("/pulls?state={state}&head={}", encoded(&head)));
    hub.list(&path, None, usize::MAX, |_| true)
}

pub struct Context<'a> {
    pub hub: Hub,
    pub repo: Option<&'a Repo>,
    pub cwd: &'a Path,
}

impl Context<'_> {
    fn repo(&self) -> Result<&Repo> {
        self.repo
            .ok_or_else(|| Error::new("not_a_repo", "not inside a git working tree"))
    }

    fn at(&self, number: u64) -> String {
        self.hub.path(&format!("/pulls/{number}"))
    }

    fn number(&self, given: &str) -> Result<u64> {
        if let Some(number) = number_in(&self.hub, given, "pull")? {
            return Ok(number);
        }
        // Newest first; an open one is more likely meant than any other.
        let found = from_branch(&self.hub, given, "all")?;
        found
            .iter()
            .find(|p| p["state"] == "open")
            .or(found.first())
            .and_then(|p| p["number"].as_u64())
            .ok_or_else(|| {
                Error::new(
                    "not_found",
                    format!(
                        "branch '{given}' has no pull request in {}",
                        self.hub.site.full()
                    ),
                )
            })
    }

    fn find(&self, given: Option<String>) -> Result<Value> {
        let given = match given {
            Some(given) => given,
            None => branch_or_default(self.repo()?, self.cwd, None)?,
        };
        self.hub.get(&self.at(self.number(&given)?))
    }
}

pub fn run(repo: Option<&Repo>, cwd: &Path, args: Pr) -> Result<Report> {
    let hub = Hub::open(repo, &args.which)?;
    let context = Context { hub, repo, cwd };
    let hub = &context.hub;
    let elsewhere = args.which.which_repo.is_some();
    match args.command {
        Cmd::List {
            state,
            base,
            head,
            author,
            limit,
        } => {
            let (name, merged) = match state {
                State::Open => ("open", false),
                State::Closed => ("closed", false),
                State::Merged => ("closed", true),
                State::All => ("all", false),
            };
            let mut query = format!("/pulls?state={name}");
            if let Some(base) = base {
                query += &format!("&base={}", encoded(&base));
            }
            if let Some(head) = head {
                let head = if head.contains(':') {
                    head
                } else {
                    format!("{}:{head}", hub.site.owner)
                };
                query += &format!("&head={}", encoded(&head));
            }
            let found = hub.list(&hub.path(&query), None, limit, |pull| {
                let by = str_of(&pull["user"]["login"]);
                (!merged || is_merged(pull))
                    && author.as_ref().is_none_or(|a| a.eq_ignore_ascii_case(by))
            })?;
            let mut text: String = found.iter().map(line).collect();
            if text.is_empty() {
                text = "no such pull requests".into();
            }
            let rows: Vec<Value> = found.iter().map(facts).collect();
            done(json!({ "pull_requests": rows }), text)
        }
        Cmd::Open {
            branch,
            title,
            body,
            base,
            to,
            remote,
            draft,
        } => {
            let new = New {
                branch,
                title,
                body: body.text()?,
                base,
                to,
                remote,
                draft,
            };
            open(&context, new)
        }
        Cmd::Show { pr } => show(hub, &context.find(pr)?),
        Cmd::Diff {
            pr,
            stat,
            name_only,
        } => {
            let pull = context.find(pr)?;
            let at = hub.path(&format!("/pulls/{}", pull["number"]));
            if stat || name_only {
                return changed_files(hub, &pull["number"], &at, stat);
            }
            let patch = hub.text(&at, "application/vnd.github.diff")?;
            done(
                json!({ "number": pull["number"], "patch": patch }),
                patch.clone(),
            )
        }
        Cmd::Get { pr, name } => get(&context, &pr, name),
        Cmd::Comments { pr, unresolved } => {
            let pull = context.find(pr)?;
            comments(hub, pull["number"].as_u64().unwrap_or_default(), unresolved)
        }
        Cmd::Comment {
            pr,
            body,
            on,
            old,
            reply_to,
            edit,
            delete,
        } => {
            let number = context.number(&pr)?;
            if let Some(id) = delete {
                return change_comment(hub, number, id, None);
            }
            let body = body.required()?;
            if let Some(id) = edit {
                return change_comment(hub, number, id, Some(&body));
            }
            let comment = if let Some(id) = reply_to {
                let path = format!("{}/comments/{id}/replies", context.at(number));
                line_comment(&hub.send("POST", &path, Some(&json!({ "body": body })))?)
            } else if let Some(spot) = on {
                let (path, line) = spot
                    .rsplit_once(':')
                    .and_then(|(path, line)| Some((path, line.parse::<u64>().ok()?)))
                    .ok_or_else(|| {
                        Error::new("bad_location", "say which line, as in: --on src/main.rs:42")
                    })?;
                let pull = hub.get(&context.at(number))?;
                let new = json!({
                    "body": body,
                    "commit_id": pull["head"]["sha"],
                    "path": path,
                    "line": line,
                    "side": if old { "LEFT" } else { "RIGHT" },
                });
                let path = format!("{}/comments", context.at(number));
                line_comment(&hub.send("POST", &path, Some(&new))?)
            } else {
                post_comment(hub, number, &body)?
            };
            let text = format!("commented on #{number}: {}", str_of(&comment["url"]));
            done(json!({ "number": number, "comment": comment }), text)
        }
        Cmd::Resolve { pr, comment, undo } => resolve(hub, context.number(&pr)?, comment, undo),
        Cmd::Review {
            pr,
            approve,
            request_changes,
            comment: _,
            body,
        } => {
            let number = context.number(&pr)?;
            let (event, body) = if approve {
                ("APPROVE", body.text()?.unwrap_or_default())
            } else if request_changes {
                ("REQUEST_CHANGES", body.required()?)
            } else {
                ("COMMENT", body.required()?)
            };
            // Say what was reviewed, in case someone pushes meanwhile.
            let pull = hub.get(&context.at(number))?;
            let review = json!({
                "event": event, "body": body, "commit_id": pull["head"]["sha"],
            });
            let path = format!("{}/reviews", context.at(number));
            let made = hub.send("POST", &path, Some(&review))?;
            let text = format!(
                "reviewed #{number} ({}): {}",
                str_of(&made["state"]).to_lowercase(),
                str_of(&made["html_url"])
            );
            done(
                json!({ "number": number, "review": review_facts(&made) }),
                text,
            )
        }
        Cmd::Checks {
            mut prs,
            watch,
            timeout,
        } => {
            let limit = watch.then(|| Duration::from_secs(timeout));
            if prs.len() > 1 {
                return checks_of_several(&context, &prs, limit);
            }
            let pull = context.find(prs.pop())?;
            wait_for_checks(hub, &pull, limit)
        }
        Cmd::Edit {
            pr,
            edit,
            base,
            add_reviewer,
            remove_reviewer,
        } => {
            let number = context.number(&pr)?;
            let reviewers = [("POST", add_reviewer), ("DELETE", remove_reviewer)];
            if edit.is_empty()? && base.is_none() && reviewers.iter().all(|r| r.1.is_empty()) {
                return Err(Error::new("bad_arguments", "say what to change"));
            }
            if let Some(base) = base {
                hub.send("PATCH", &context.at(number), Some(&json!({ "base": base })))?;
            }
            edit.apply(hub, number)?;
            for (method, who) in reviewers.iter().filter(|r| !r.1.is_empty()) {
                let (teams, users): (Vec<&String>, Vec<&String>) =
                    who.iter().partition(|name| name.contains('/'));
                let teams: Vec<&str> = teams
                    .iter()
                    .filter_map(|name| name.rsplit('/').next())
                    .collect();
                let path = format!("{}/requested_reviewers", context.at(number));
                let body = json!({ "reviewers": users, "team_reviewers": teams });
                hub.send(method, &path, Some(&body))?;
            }
            let pull = hub.get(&context.at(number))?;
            done(
                json!({ "pull_request": facts(&pull) }),
                format!("changed {}", line(&pull)),
            )
        }
        Cmd::Ready { pr, undo } => {
            let pull = context.find(Some(pr))?;
            if pull["draft"] == undo {
                return done(
                    json!({ "pull_request": facts(&pull), "changed": false }),
                    format!("nothing to change: {}", line(&pull)),
                );
            }
            let name = if undo {
                "convertPullRequestToDraft"
            } else {
                "markPullRequestReadyForReview"
            };
            hub.graphql(
                &format!(
                    "mutation {name}($id: ID!) {{ {name}(input: {{pullRequestId: $id}}) {{ \
                     clientMutationId }} }}"
                ),
                json!({ "id": pull["node_id"] }),
            )?;
            let pull = context.find(Some(pull["number"].to_string()))?;
            done(
                json!({ "pull_request": facts(&pull), "changed": true }),
                line(&pull),
            )
        }
        Cmd::Merge {
            pr,
            method,
            title,
            body,
            author_email,
            at,
            auto,
            cancel_auto,
            delete_branch,
            keep_branch,
        } => {
            let git = Git::at(cwd);
            let author_email = match author_email {
                Some(email) => Some(email),
                None => git.config(settings::AUTHOR_EMAIL)?,
            };
            // The setting is about this repository, and not one named with --repo.
            let ask = !(delete_branch || keep_branch || auto || cancel_auto || elsewhere);
            let delete_branch =
                delete_branch || (ask && settings::is_on(&git, settings::DELETE_BRANCH)?);
            let order = Merge {
                method,
                title,
                body: body.text()?,
                author_email,
                at,
                auto,
                cancel_auto,
                delete_branch,
            };
            merge(&context, &pr, order)
        }
        Cmd::Close { pr, comment } => set_state(&context, &pr, "closed", comment),
        Cmd::Reopen { pr, comment } => set_state(&context, &pr, "open", comment),
    }
}

pub struct New {
    pub branch: Option<String>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub base: Option<String>,
    pub to: Option<String>,
    pub remote: Option<String>,
    pub draft: bool,
}

pub fn open(context: &Context, new: New) -> Result<Report> {
    let (hub, repo) = (&context.hub, context.repo()?);
    let branch = branch_or_default(repo, context.cwd, new.branch)?;
    let tip = repo.branch_tip(&branch).map_err(|_| {
        Error::new(
            "unknown_branch",
            format!("there is no branch '{branch}' with commits"),
        )
    })?;
    let base = match &new.base {
        Some(base) => base.clone(),
        None => str_of(&hub.get(&hub.path(""))?["default_branch"]).to_string(),
    };
    let to = new.to.unwrap_or_else(|| branch.clone());
    let keys = remote::push_keys(&branch);
    let remote = remote::pick_remote(repo, new.remote, &keys)?;
    let from = site_of(repo, &remote)?;
    let same_repo = from.same(&hub.site);
    // Before pushing: this would put the work on the base branch itself.
    if same_repo && to == base {
        return Err(Error::new(
            "same_branch",
            format!(
                "nothing was pushed: a pull request into {base} must come from another branch; \
                 name one with --to"
            ),
        ));
    }

    let pushed = remote::push(
        repo,
        context.cwd,
        Some(branch.clone()),
        Some(to.clone()),
        Some(remote),
        None,
    )?;
    let head = if same_repo {
        to.clone()
    } else {
        format!("{}:{to}", from.owner)
    };
    let open = from_branch(hub, &head, "open")?;
    let existing = open
        .iter()
        .find(|p| p["base"]["ref"] == base.as_str())
        // Without --base, the one it has is meant, whatever that is to be merged into.
        .or(open.first().filter(|_| new.base.is_none()))
        .cloned();
    let created = existing.is_none();
    let pull = match existing {
        Some(pull) => {
            let mut change = json!({});
            if let Some(title) = new.title {
                change["title"] = title.into();
            }
            if let Some(body) = new.body {
                change["body"] = body.into();
            }
            if change == json!({}) {
                pull
            } else {
                hub.send(
                    "PATCH",
                    &hub.path(&format!("/pulls/{}", pull["number"])),
                    Some(&change),
                )?
            }
        }
        None => {
            let message = repo.git.message(&tip)?;
            let (subject, rest) = message.split_once('\n').unwrap_or((&message, ""));
            let wanted = json!({
                "title": new.title.unwrap_or_else(|| subject.to_string()),
                "body": new.body.unwrap_or_else(|| rest.trim().to_string()),
                "head": head,
                "base": base,
                "draft": new.draft,
            });
            hub.send("POST", &hub.path("/pulls"), Some(&wanted))
                .map_err(|e| {
                    let message =
                        format!("{to} was pushed, but no pull request opened: {}", e.message);
                    Error::new(e.code, message).with(e.details)
                })?
        }
    };
    let mut text = format!(
        "{} #{}: {}",
        if created { "opened" } else { "updated" },
        pull["number"],
        str_of(&pull["html_url"])
    );
    let unlanded = &pushed.json["unlanded_files"];
    if unlanded.as_array().is_some_and(|files| !files.is_empty()) {
        let files: Vec<&str> = unlanded
            .as_array()
            .into_iter()
            .flatten()
            .map(str_of)
            .collect();
        text += &format!(
            "\nnot included, because this workspace has not landed them: {}",
            files.join(", ")
        );
    }
    done(
        json!({
            "pull_request": facts(&pull),
            "created": created,
            "pushed": pushed.json["pushed"],
            "commit": pushed.json["commit"],
            "unlanded_files": unlanded,
        }),
        text,
    )
}

fn review_facts(review: &Value) -> Value {
    json!({
        "id": review["id"],
        "author": review["user"]["login"],
        "state": str_of(&review["state"]).to_lowercase(),
        "body": review["body"],
        "commit": review["commit_id"],
        "submitted_at": review["submitted_at"],
        "url": review["html_url"],
    })
}

fn show(hub: &Hub, pull: &Value) -> Result<Report> {
    let number = &pull["number"];
    let path = hub.path(&format!("/pulls/{number}/reviews"));
    let reviews: Vec<Value> = hub
        .list(&path, None, usize::MAX, |_| true)?
        .iter()
        .map(review_facts)
        .collect();
    let (checks, overall) = checks(hub, str_of(&pull["head"]["sha"]))?;

    let mut all = facts(pull);
    for key in [
        "body",
        "mergeable",
        "mergeable_state",
        "additions",
        "deletions",
        "changed_files",
        "commits",
    ] {
        all[key] = pull[key].clone();
    }
    all["auto_merge"] = (!pull["auto_merge"].is_null()).into();
    all["reviews"] = reviews.clone().into();
    all["checks"] = checks.clone().into();
    all["checks_state"] = overall.into();

    let mut text = line(pull);
    text += &format!(
        "{}\n{}, {}, +{} -{}",
        str_of(&pull["html_url"]),
        names::count(pull["commits"].as_u64().unwrap_or_default(), "commit"),
        names::count(pull["changed_files"].as_u64().unwrap_or_default(), "file"),
        pull["additions"],
        pull["deletions"]
    );
    if pull["mergeable"] == false {
        text += "; conflicts with its base";
    }
    text += &format!("\n\n{}\n", str_of(&pull["body"]));
    if !reviews.is_empty() {
        text += "\nreviews\n";
        for review in &reviews {
            text += &format!(
                "  {}: {}\n{}",
                str_of(&review["author"]),
                str_of(&review["state"]),
                indented(str_of(&review["body"]))
            );
        }
    }
    text += &format!(
        "\nchecks: {}\n{}",
        if overall == "none" {
            "none, so nothing was tested"
        } else {
            overall
        },
        check_lines(&checks)
    );
    done(json!({ "pull_request": all }), text)
}

/// The files that a pull request changes. GitHub names up to 3000.
fn changed_files(hub: &Hub, number: &Value, at: &str, stat: bool) -> Result<Report> {
    let found = hub.list(&format!("{at}/files"), None, usize::MAX, |_| true)?;
    let (mut files, mut text) = (Vec::new(), String::new());
    let (mut added, mut deleted) = (0, 0);
    for file in &found {
        let (more, less) = (&file["additions"], &file["deletions"]);
        added += more.as_u64().unwrap_or_default();
        deleted += less.as_u64().unwrap_or_default();
        let name = str_of(&file["filename"]);
        text += &match stat {
            true => format!("{name}  +{more} -{less}\n"),
            false => format!("{name}\n"),
        };
        files.push(json!({
            "path": name, "status": file["status"], "additions": more, "deletions": less,
        }));
    }
    if stat {
        text += &format!(
            "{}, +{added} -{deleted}\n",
            names::count(files.len() as u64, "file")
        );
    }
    done(json!({ "number": number, "files": files }), text)
}

/// The checks of a commit, and what they amount to: `failed`, `pending`, `passed`,
/// or `none` if nothing was checked.
fn checks(hub: &Hub, commit: &str) -> Result<(Vec<Value>, &'static str)> {
    let at = hub.path(&format!("/commits/{commit}"));
    let mut all = Vec::new();
    for run in hub.list(
        &format!("{at}/check-runs"),
        Some("check_runs"),
        usize::MAX,
        |_| true,
    )? {
        let state = if run["status"] != "completed" {
            "pending"
        } else {
            match str_of(&run["conclusion"]) {
                "success" => "passed",
                "neutral" | "skipped" => "skipped",
                _ => "failed",
            }
        };
        all.push(json!({
            "name": run["name"], "state": state, "conclusion": run["conclusion"],
            "url": run["details_url"],
            // Of a job of GitHub Actions, this is the number of the job too.
            "job": (run["app"]["slug"] == "github-actions").then_some(&run["id"]),
        }));
    }
    // An older way to report results, which some services still use.
    for status in hub.list(
        &format!("{at}/status"),
        Some("statuses"),
        usize::MAX,
        |_| true,
    )? {
        let state = match str_of(&status["state"]) {
            "success" => "passed",
            "pending" => "pending",
            _ => "failed",
        };
        all.push(json!({
            "name": status["context"], "state": state, "conclusion": status["state"],
            "url": status["target_url"],
        }));
    }
    // A workflow that waits for its turn, or for someone to allow it, has no checks
    // yet, and without this it would look as if there were nothing to wait for.
    let path = hub.path(&format!("/actions/runs?head_sha={commit}"));
    let runs = match hub.list(&path, Some("workflow_runs"), usize::MAX, |_| true) {
        Err(e) if matches!(e.code, "not_found" | "forbidden") => Vec::new(),
        found => found?,
    };
    for run in runs {
        let state = match (str_of(&run["status"]), str_of(&run["conclusion"])) {
            ("completed", "action_required" | "startup_failure") => "failed",
            ("completed", _) => continue, // its checks tell more
            _ => "pending",
        };
        all.push(json!({
            "name": format!("workflow {}", str_of(&run["name"])), "state": state,
            "conclusion": run["conclusion"], "url": run["html_url"],
        }));
    }
    let any = |state: &str| all.iter().any(|check| check["state"] == state);
    let overall = if any("failed") {
        "failed"
    } else if any("pending") {
        "pending"
    } else if any("passed") {
        "passed"
    } else {
        "none" // or all were skipped, which proves as little
    };
    Ok((all, overall))
}

fn check_lines(checks: &[Value]) -> String {
    checks
        .iter()
        .map(|c| {
            format!(
                "  {:<8}{}  {}\n",
                str_of(&c["state"]),
                str_of(&c["name"]),
                str_of(&c["url"])
            )
        })
        .collect()
}

/// Of how many failed checks to show the log. With many systems, most fail for one reason.
const LOGS: usize = 3;
/// How many lines of each.
const LINES: usize = 40;

/// Add to failed checks where their log says what failed, and return that as text too.
fn failed_logs(hub: &Hub, mut checks: Vec<Value>, most: usize) -> (Vec<Value>, String) {
    let mut text = String::new();
    let failed = checks
        .iter_mut()
        .filter(|check| check["state"] == "failed" && check["job"].is_u64());
    for (i, check) in failed.enumerate() {
        if i == most {
            text += "\nmore failed; see the log of one with: fit run show <run>\n";
            break;
        }
        let name = str_of(&check["name"]);
        // Without its log, that it failed is still worth to know.
        match super::run::log_of(hub, &check["job"]) {
            Ok(log) => {
                let log = harmless_text(&super::run::end_of(&log, LINES));
                text += &format!("\n{name}:\n{}", indented(&log));
                // As in https://github.com/o/n/actions/runs/<run>/job/<job>
                let run = str_of(&check["url"])
                    .split_once("/actions/runs/")
                    .and_then(|(_, rest)| rest.split('/').next())
                    .filter(|run| run.parse::<u64>().is_ok());
                if let Some(run) = run {
                    text += &format!("  for all of it: fit run show {run} --log\n");
                }
                check["log"] = log.into();
            }
            Err(e) => text += &format!("\n{name}: no log: {}\n", e.message),
        }
    }
    (checks, text)
}

/// How often to look again if there are no checks yet, which GitHub may take a
/// while to start. Not a time, which slow answers alone could use up.
const PATIENCE: u32 = 6;

pub fn wait_for_checks(hub: &Hub, pull: &Value, limit: Option<Duration>) -> Result<Report> {
    wait_and_show(hub, pull, limit, LOGS)
}

/// What can come of checks other than that they passed, the worst first.
const BAD: [&str; 4] = [
    "checks_failed",
    "pr_conflict",
    "checks_pending",
    "no_checks",
];

/// The checks of several pull requests, all waited for at the same time. One that failed does
/// not hide what came of the others.
fn checks_of_several(
    context: &Context,
    given: &[String],
    limit: Option<Duration>,
) -> Result<Report> {
    let hub = &context.hub;
    let mut numbers = Vec::new();
    for name in given {
        let number = context.number(name)?;
        if !numbers.contains(&number) {
            numbers.push(number);
        }
    }
    let found = in_parallel(&numbers, |number| {
        let pull = hub.get(&context.at(*number))?;
        // They often fail for the same reason, so one log of each has to do.
        match wait_and_show(hub, &pull, limit, 1) {
            Ok(one) => Ok((one.json, format!("#{number} {}", one.text), None)),
            Err(e) if BAD.contains(&e.code) => Ok((
                e.details,
                format!("{}\n", e.message.trim_end()),
                Some(e.code),
            )),
            Err(e) => Err(e),
        }
    })?;
    // The worst of them is what counts.
    let code = BAD
        .into_iter()
        .find(|code| found.iter().any(|(_, _, of_one)| *of_one == Some(*code)));
    let any_pending = found.iter().any(|(json, _, _)| json["state"] == "pending");
    let text: Vec<&str> = found.iter().map(|(_, text, _)| text.as_str()).collect();
    let text = text.join("\n");
    let rows: Vec<&Value> = found.iter().map(|(json, _, _)| json).collect();
    match code {
        Some(code) => Err(Error::new(code, text).with(json!({ "pull_requests": rows }))),
        None => {
            let state = if any_pending { "pending" } else { "passed" };
            done(json!({ "state": state, "pull_requests": rows }), text)
        }
    }
}

/// Shows the logs of up to `logs` failed checks.
fn wait_and_show(hub: &Hub, pull: &Value, limit: Option<Duration>, logs: usize) -> Result<Report> {
    let commit = str_of(&pull["head"]["sha"]);
    let start = Instant::now();
    let pause = pause();
    let mut looks = 0;
    let mut before = None;
    loop {
        let answer = checks(hub, commit);
        let (all, overall) = match limit {
            None => answer?,
            Some(limit) => match hub.keep(answer)? {
                Ok(found) => found,
                Err(_) if start.elapsed() + pause <= limit => {
                    std::thread::sleep(pause);
                    continue;
                }
                Err(e) => {
                    let why = format!(
                        "whether the checks of #{} passed is not known after {} seconds: {}",
                        pull["number"],
                        limit.as_secs(),
                        e.message
                    );
                    return Err(
                        Error::new("checks_pending", harmless_text(&why)).with(json!({
                            "number": pull["number"], "commit": commit, "state": "pending",
                            "checks": [],
                        })),
                    );
                }
            },
        };
        let running = all.iter().any(|check| check["state"] == "pending");
        let not_begun = overall == "none" && looks < PATIENCE;
        // One workflow can be over before GitHub has made the checks of the next,
        // so a result only counts if it is still the same after a while.
        let unsure = overall == "passed" && before.as_ref() != Some(&all);
        let facts = json!({
            "number": pull["number"], "commit": commit, "state": overall, "checks": all,
        });
        if let Some(limit) = limit
            && (running || not_begun || unsure)
        {
            if start.elapsed() + pause > limit {
                return Err(Error::new(
                    "checks_pending",
                    format!(
                        "not all checks of #{} were done after {} seconds",
                        pull["number"],
                        limit.as_secs()
                    ),
                )
                .with(facts));
            }
            std::thread::sleep(pause);
            before = Some(all);
            looks += 1;
            continue;
        }
        let lines = check_lines(&all);
        if overall == "failed" {
            let (all, logs) = failed_logs(hub, all, logs);
            let mut facts = facts;
            facts["checks"] = all.into();
            return Err(Error::new(
                "checks_failed",
                format!(
                    "#{} at {} has failed checks\n{lines}{logs}",
                    pull["number"],
                    short(commit)
                ),
            )
            .with(facts));
        }
        if overall == "none" {
            if let Some(e) = in_conflict(hub, pull, &facts) {
                return Err(e);
            }
            return Err(Error::new(
                "no_checks",
                format!(
                    "nothing has checked #{} at {}{}\n{lines}",
                    pull["number"],
                    short(commit),
                    match limit {
                        Some(_) => String::new(),
                        None => format!(
                            "; if it was pushed just now, wait for its checks: fit pr checks {} \
                             --watch{}",
                            pull["number"],
                            hub.flag()
                        ),
                    }
                ),
            )
            .with(facts));
        }
        let mut text = format!("{overall}\n{lines}");
        if overall == "pending" {
            text += &format!(
                "to wait for them: fit pr checks {} --watch{}\n",
                pull["number"],
                hub.flag()
            );
        }
        return done(facts, text);
    }
}

/// Workflows for pull requests do not run on one that conflicts with its base, so that is the
/// likely reason if nothing has checked it.
fn in_conflict(hub: &Hub, pull: &Value, facts: &Value) -> Option<Error> {
    let number = &pull["number"];
    // Without an answer, it is still true that nothing has checked it.
    let Ok(now) = hub.get(&hub.path(&format!("/pulls/{number}"))) else {
        return None;
    };
    if now["mergeable"] != false || now["head"]["sha"] != pull["head"]["sha"] {
        return None;
    }
    let base = str_of(&now["base"]["ref"]);
    let mut facts = facts.clone();
    facts["state"] = "conflict".into();
    facts["base"] = base.into();
    let text = format!(
        "#{number} conflicts with {base}, so nothing has checked it at {}; bring {base} into its \
         branch, in the workspace that lands there: fit fetch, then fit merge origin/{base} (or as the remote is called), \
         which says how to settle the conflict, then fit sync; and push",
        short(str_of(&pull["head"]["sha"]))
    );
    Some(Error::new("pr_conflict", text).with(facts))
}

fn line_comment(comment: &Value) -> Value {
    let mut all = super::issue::comment_facts(comment);
    all["path"] = comment["path"].clone();
    all["line"] = comment["line"].clone();
    all
}

/// The threads on lines of code. Only GraphQL knows which are resolved.
fn threads(hub: &Hub, number: u64) -> Result<Vec<Value>> {
    let query = "query threads($owner: String!, $name: String!, $number: Int!, $after: String) {
        repository(owner: $owner, name: $name) { pullRequest(number: $number) {
            reviewThreads(first: 50, after: $after) {
                pageInfo { hasNextPage endCursor }
                nodes {
                    id isResolved isOutdated path line originalLine
                    comments(first: 100) {
                        totalCount
                        nodes { databaseId: fullDatabaseId author { login } body createdAt url }
                    }
                }
            }
        } }
    }";
    let mut all = Vec::new();
    let mut after = Value::Null;
    loop {
        let variables = json!({
            "owner": hub.site.owner, "name": hub.site.name, "number": number, "after": after,
        });
        let data = hub.graphql(query, variables)?;
        let page = &data["repository"]["pullRequest"]["reviewThreads"];
        all.extend(page["nodes"].as_array().cloned().unwrap_or_default());
        if page["pageInfo"]["hasNextPage"] != true {
            return Ok(all);
        }
        after = page["pageInfo"]["endCursor"].clone();
    }
}

/// A big number that GraphQL gives as a string, because JavaScript would round it.
fn id_of(comment: &Value) -> Option<u64> {
    let id = &comment["databaseId"];
    id.as_u64().or_else(|| id.as_str()?.parse().ok())
}

fn comments(hub: &Hub, number: u64, unresolved: bool) -> Result<Report> {
    let threads: Vec<Value> = threads(hub, number)?
        .iter()
        .filter(|t| !unresolved || t["isResolved"] == false)
        .map(|t| {
            let comments: Vec<Value> = t["comments"]["nodes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| {
                    json!({
                        "id": id_of(c), "author": c["author"]["login"], "body": c["body"],
                        "created_at": c["createdAt"], "url": c["url"],
                    })
                })
                .collect();
            let missing = t["comments"]["totalCount"]
                .as_u64()
                .unwrap_or_default()
                .saturating_sub(comments.len() as u64);
            json!({
                "path": t["path"], "line": t["line"], "original_line": t["originalLine"],
                "resolved": t["isResolved"], "outdated": t["isOutdated"],
                "comments": comments, "comments_left_out": missing,
            })
        })
        .collect();
    let mut text = String::new();
    let mut facts = json!({ "number": number, "threads": threads });
    if !unresolved {
        let said = conversation(hub, number)?;
        let path = hub.path(&format!("/pulls/{number}/reviews"));
        let reviews: Vec<Value> = hub
            .list(&path, None, usize::MAX, |r| !str_of(&r["body"]).is_empty())?
            .iter()
            .map(review_facts)
            .collect();
        for comment in &said {
            text += &comment_text(comment);
        }
        for review in &reviews {
            text += &format!(
                "  {} reviewed: {}\n{}",
                str_of(&review["author"]),
                str_of(&review["state"]),
                indented(str_of(&review["body"]))
            );
        }
        facts["comments"] = said.into();
        facts["reviews"] = reviews.into();
    }
    for t in &threads {
        let at = t["line"].as_u64().or(t["original_line"].as_u64());
        text += &format!(
            "{}:{}{}{}\n",
            str_of(&t["path"]),
            at.map_or("?".into(), |n| n.to_string()),
            if t["resolved"] == true {
                "  (resolved)"
            } else {
                ""
            },
            if t["outdated"] == true {
                "  (outdated)"
            } else {
                ""
            },
        );
        for comment in t["comments"].as_array().into_iter().flatten() {
            text += &comment_text(comment);
        }
    }
    if text.is_empty() {
        text = "no comments".into();
    }
    done(facts, text)
}

fn resolve(hub: &Hub, number: u64, comment: u64, undo: bool) -> Result<Report> {
    let all = threads(hub, number)?;
    let thread = all
        .iter()
        .find(|t| {
            let comments = t["comments"]["nodes"].as_array();
            comments
                .into_iter()
                .flatten()
                .any(|c| id_of(c) == Some(comment))
        })
        .ok_or_else(|| {
            Error::new(
                "not_found",
                format!(
                    "#{number} has no comment {comment} on a line; see: fit pr comments {number}"
                ),
            )
        })?;
    let changed = thread["isResolved"] == undo;
    if changed {
        let name = if undo {
            "unresolveReviewThread"
        } else {
            "resolveReviewThread"
        };
        hub.graphql(
            &format!(
                "mutation {name}($id: ID!) {{ {name}(input: {{threadId: $id}}) {{ \
                 clientMutationId }} }}"
            ),
            json!({ "id": thread["id"] }),
        )?;
    }
    done(
        json!({ "number": number, "comment": comment, "resolved": !undo, "changed": changed }),
        format!(
            "the thread at {} is {}",
            str_of(&thread["path"]),
            if undo { "open" } else { "resolved" }
        ),
    )
}

pub struct Merge {
    pub method: Method,
    pub title: Option<String>,
    pub body: Option<String>,
    pub author_email: Option<String>,
    pub at: Option<String>,
    pub auto: bool,
    pub cancel_auto: bool,
    pub delete_branch: bool,
}

pub fn merge(context: &Context, given: &str, order: Merge) -> Result<Report> {
    let hub = &context.hub;
    let pull = context.find(Some(given.to_string()))?;
    let number = &pull["number"];
    let head = str_of(&pull["head"]["sha"]);
    if order.cancel_auto {
        hub.graphql(
            "mutation disablePullRequestAutoMerge($id: ID!) { \
             disablePullRequestAutoMerge(input: {pullRequestId: $id}) { clientMutationId } }",
            json!({ "id": pull["node_id"] }),
        )?;
        return done(
            json!({ "pull_request": facts(&pull), "merged": false, "auto_merge": false }),
            format!("#{number} will not be merged by itself"),
        );
    }
    if let Some(at) = &order.at
        && (at.len() < 7 || !head.starts_with(at.as_str()))
    {
        return Err(Error::new(
            "target_moved",
            format!("not merged: #{number} is at {}, not {at}", short(head)),
        )
        .with(json!({ "head_commit": head })));
    }

    let mut commit = pull["merge_commit_sha"].clone();
    let newly = !is_merged(&pull);
    if newly {
        if pull["state"] != "open" {
            return Err(Error::new(
                "github_refused",
                format!("#{number} is closed; first run: fit pr reopen {number}"),
            ));
        }
        let mut input = json!({
            "pullRequestId": pull["node_id"],
            "expectedHeadOid": head,
            "mergeMethod": match order.method {
                Method::Merge => "MERGE",
                Method::Squash => "SQUASH",
                Method::Rebase => "REBASE",
            },
        });
        for (key, value) in [
            ("commitHeadline", order.title),
            ("commitBody", order.body),
            ("authorEmail", order.author_email),
        ] {
            if let Some(value) = value {
                input[key] = value.into();
            }
        }
        if order.auto && pull["mergeable_state"] != "clean" {
            let asked = hub.graphql(
                "mutation enablePullRequestAutoMerge($input: EnablePullRequestAutoMergeInput!) { \
                 enablePullRequestAutoMerge(input: $input) { clientMutationId } }",
                json!({ "input": input }),
            );
            match asked {
                Ok(_) => {
                    return done(
                        json!({
                            "pull_request": facts(&pull), "merged": false, "auto_merge": true,
                        }),
                        format!("#{number} will be merged when everything required is there"),
                    );
                }
                // There is nothing left to wait for. GitHub works that out in the
                // background, so we could not know.
                Err(e) if e.message.contains("clean status") => {}
                // Checks are running or failed, but none of them is required.
                Err(e) if e.message.contains("unstable status") => {
                    let base = str_of(&pull["base"]["ref"]);
                    return Err(Error::new(
                        e.code,
                        format!(
                            "#{number} was not merged: {base} requires no checks, so GitHub \
                             would not wait for them; use fit pr checks {number} --watch, then \
                             fit pr merge {number}"
                        ),
                    )
                    .with(e.details));
                }
                Err(e) => return Err(e),
            }
        }
        let data = hub.graphql(
            "mutation mergePullRequest($input: MergePullRequestInput!) { \
             mergePullRequest(input: $input) { pullRequest { merged mergeCommit { oid } } } }",
            json!({ "input": input }),
        )?;
        let result = &data["mergePullRequest"]["pullRequest"];
        if result["merged"] != true {
            // Such as a branch with a merge queue.
            return done(
                json!({ "pull_request": facts(&pull), "merged": false, "auto_merge": false }),
                format!(
                    "GitHub took the order, but #{number} is not merged yet; see fit pr show {number}"
                ),
            );
        }
        commit = result["mergeCommit"]["oid"].clone();
    }

    let mut text = format!(
        "{} #{number} into {} as {}\n  to get the result: fit pull {}",
        if newly { "merged" } else { "already merged:" },
        str_of(&pull["base"]["ref"]),
        short(str_of(&commit)),
        str_of(&pull["base"]["ref"]),
    );
    // The merge is done; trouble after that is no reason to say it failed.
    let mut warning = None;
    if order.delete_branch {
        warning = delete_head(hub, &pull)
            .err()
            .map(|e| format!("the branch was not deleted: {}", e.message));
        if let Some(warning) = &warning {
            text += &format!("\nwarning: {warning}");
        }
    }
    let mut local = json!({ "deleted": false, "commit": null, "kept_because": null });
    if order.delete_branch
        && warning.is_none()
        && let Some(repo) = context.repo
        && remote_for(repo, &hub.site).is_ok()
    {
        let name = str_of(&pull["head"]["ref"]);
        match remote::delete_merged(repo, name, head) {
            Ok(None) => {}
            Ok(Some(tip)) => {
                text += &format!("\ndeleted {name} here too (was {})", short(&tip));
                local["deleted"] = true.into();
                local["commit"] = tip.into();
            }
            // Nothing is wrong: it often still has the workspace it was made in.
            Err(e) => {
                text += &format!(
                    "\nkept your local branch: {}\n  when you are done with it: \
                     fit branch {name} --delete",
                    e.message
                );
                local["kept_because"] = e.message.into();
            }
        }
    }
    let mut after = facts(&pull);
    if newly {
        // GitHub can take a moment to show it everywhere, but we know.
        if let Ok(now) = hub.get(&hub.path(&format!("/pulls/{number}"))) {
            after = facts(&now);
        }
        after["state"] = "merged".into();
        after["merge_commit"] = commit.clone();
    }
    done(
        json!({
            "pull_request": after, "merged": true, "changed": newly, "commit": commit,
            "branch_deleted": order.delete_branch && warning.is_none(), "warning": warning,
            "local_branch": local,
        }),
        text,
    )
}

/// Delete the branch of a merged pull request, if nothing needs it any more.
fn delete_head(hub: &Hub, pull: &Value) -> Result<()> {
    let refuse = |why: String| Err(Error::new("branch_in_use", why));
    let from = str_of(&pull["head"]["repo"]["full_name"]);
    if !from.eq_ignore_ascii_case(&hub.site.full()) {
        return refuse("it is in another repository".into());
    }
    let name = str_of(&pull["head"]["ref"]);
    let encoded_name: Vec<String> = name.split('/').map(encoded).collect();
    let encoded_name = encoded_name.join("/");
    let branch = match hub.get(&hub.path(&format!("/git/ref/heads/{encoded_name}"))) {
        Err(e) if e.code == "not_found" => return Ok(()), // GitHub can do it by itself
        found => found?,
    };
    // Commits pushed after the merge are not in it, and would be lost.
    if branch["object"]["sha"] != pull["head"]["sha"] {
        return refuse(format!("{name} has commits that were not merged"));
    }
    // GitHub closes pull requests whose base disappears.
    let path = hub.path(&format!("/pulls?state=open&base={}", encoded(name)));
    let based: Vec<String> = hub
        .list(&path, None, usize::MAX, |_| true)?
        .iter()
        .map(|p| format!("#{}", p["number"]))
        .collect();
    if !based.is_empty() {
        return refuse(format!("{} is to be merged into {name}", based.join(", ")));
    }
    let path = hub.path(&format!("/git/refs/heads/{encoded_name}"));
    hub.send("DELETE", &path, None).map(drop)
}

fn set_state(
    context: &Context,
    given: &str,
    state: &str,
    comment: Option<String>,
) -> Result<Report> {
    let pull = context.find(Some(given.to_string()))?;
    let number = pull["number"].as_u64().unwrap_or_default();
    if is_merged(&pull) {
        return Err(Error::new(
            "github_refused",
            format!("#{number} is merged; that cannot be changed (see fit revert)"),
        ));
    }
    if pull["state"] == state {
        return done(
            json!({ "pull_request": facts(&pull), "changed": false }),
            format!("#{number} already is {state}"),
        );
    }
    if let Some(comment) = comment {
        post_comment(&context.hub, number, &comment)?;
    }
    let change = json!({ "state": state });
    let after = context
        .hub
        .send("PATCH", &context.at(number), Some(&change))?;
    done(
        json!({ "pull_request": facts(&after), "changed": true }),
        format!("#{number} is now {state}"),
    )
}

fn get(context: &Context, given: &str, name: Option<String>) -> Result<Report> {
    let repo = context.repo()?;
    let pull = context.find(Some(given.to_string()))?;
    let number = &pull["number"];
    let branch = name.unwrap_or_else(|| format!("pr-{number}"));
    remote::check_branch_name(&branch)?;
    let from = remote_for(repo, &context.hub.site)?;
    let theirs = remote::fetch_one(
        repo,
        &from,
        &format!("refs/pull/{number}/head"),
        &format!("#{number}"),
    )?;
    let _lock = repo.lock_repo()?;
    let result = match repo.branch_tip(&branch) {
        Err(_) => {
            repo.git.create_branch(&branch, &theirs)?;
            "created"
        }
        Ok(tip) if repo.git.is_ancestor(&theirs, &tip)? => "up_to_date",
        Ok(tip) if repo.git.is_ancestor(&tip, &theirs)? => {
            repo.advance_branch(&branch, &tip, &theirs)?;
            "fast_forward"
        }
        Ok(tip) => {
            return Err(Error::new(
                "branch_exists",
                format!(
                    "'{branch}' has commits that #{number} lacks; get it under another name with --as"
                ),
            )
            .with(json!({ "commit": tip, "head_commit": theirs })));
        }
    };
    let head = str_of(&pull["head"]["ref"]);
    done(
        json!({
            "pull_request": facts(&pull), "branch": branch, "commit": theirs, "result": result,
        }),
        format!(
            "#{number} is on branch {branch} at {}\n  to work on it: fit spawn <workspace> --onto {branch}\n  \
             to send that, if you may: fit push {branch} --to {head}",
            short(&theirs)
        ),
    )
}
