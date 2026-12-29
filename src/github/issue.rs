//! Issues, and what pull requests have in common with them.

use super::{Body, Hub, Which, done, encoded, indented, names, str_of};
use crate::commands::Report;
use crate::error::{Error, Result};
use crate::repo::Repo;
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};

#[derive(Args)]
pub struct Issue {
    #[command(flatten)]
    which: Which,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
#[command(defer = true)]
enum Cmd {
    /// List issues, newest first
    List {
        #[arg(long, value_enum, default_value_t = State::Open)]
        state: State,
        /// Only with this label (repeatable)
        #[arg(long)]
        label: Vec<String>,
        /// Only assigned to this user
        #[arg(long)]
        assignee: Option<String>,
        /// Only by this user
        #[arg(long)]
        author: Option<String>,
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,
    },
    /// Show an issue and its comments
    #[command(visible_alias = "view")]
    Show { issue: String },
    /// Open an issue
    Open {
        #[arg(short, long, allow_hyphen_values = true)]
        title: String,
        #[command(flatten)]
        body: Body,
        /// Label (repeatable)
        #[arg(long)]
        label: Vec<String>,
        /// User to assign (repeatable)
        #[arg(long)]
        assignee: Vec<String>,
    },
    /// Change an issue's title, text, labels or assignees
    Edit {
        issue: String,
        #[command(flatten)]
        edit: Changes,
    },
    /// Comment on an issue, or change or delete a comment
    Comment {
        issue: String,
        #[command(flatten)]
        body: Body,
        /// Replace this comment instead
        #[arg(long, value_name = "COMMENT")]
        edit: Option<u64>,
        /// Delete this comment instead
        #[arg(long, value_name = "COMMENT", conflicts_with_all = ["edit", "body", "body_file"])]
        delete: Option<u64>,
    },
    /// Close an issue
    Close {
        issue: String,
        #[arg(long, value_enum, default_value_t = Reason::Completed)]
        reason: Reason,
        /// Say why in a comment first
        #[arg(short, long, value_name = "TEXT", allow_hyphen_values = true)]
        comment: Option<String>,
    },
    /// Open a closed issue again
    Reopen {
        issue: String,
        /// Say why in a comment first
        #[arg(short, long, value_name = "TEXT", allow_hyphen_values = true)]
        comment: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum State {
    Open,
    Closed,
    All,
}

#[derive(Clone, Copy, ValueEnum)]
enum Reason {
    Completed,
    NotPlanned,
}

#[derive(Args)]
pub struct Changes {
    #[arg(short, long, allow_hyphen_values = true)]
    pub title: Option<String>,
    #[command(flatten)]
    pub body: Body,
    /// (repeatable)
    #[arg(long, value_name = "LABEL")]
    pub add_label: Vec<String>,
    /// (repeatable)
    #[arg(long, value_name = "LABEL")]
    pub remove_label: Vec<String>,
    /// (repeatable)
    #[arg(long, value_name = "USER")]
    pub add_assignee: Vec<String>,
    /// (repeatable)
    #[arg(long, value_name = "USER")]
    pub remove_assignee: Vec<String>,
}

impl Changes {
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.title.is_none()
            && self.body.text()?.is_none()
            && [
                &self.add_label,
                &self.remove_label,
                &self.add_assignee,
                &self.remove_assignee,
            ]
            .iter()
            .all(|list| list.is_empty()))
    }

    /// Issues and pull requests share their numbers, and this part of the API.
    pub fn apply(&self, hub: &Hub, number: u64) -> Result<()> {
        let at = hub.path(&format!("/issues/{number}"));
        let mut change = json!({});
        if let Some(title) = &self.title {
            change["title"] = title.clone().into();
        }
        if let Some(body) = self.body.text()? {
            change["body"] = body.into();
        }
        if change != json!({}) {
            hub.send("PATCH", &at, Some(&change))?;
        }
        if !self.add_label.is_empty() {
            let labels = json!({ "labels": self.add_label });
            hub.send("POST", &format!("{at}/labels"), Some(&labels))?;
        }
        for label in &self.remove_label {
            hub.send("DELETE", &format!("{at}/labels/{}", encoded(label)), None)?;
        }
        for (method, users) in [
            ("POST", &self.add_assignee),
            ("DELETE", &self.remove_assignee),
        ] {
            if !users.is_empty() {
                let body = json!({ "assignees": users });
                hub.send(method, &format!("{at}/assignees"), Some(&body))?;
            }
        }
        Ok(())
    }
}

/// The number in `12`, `#12` or the URL of an issue or pull request.
pub fn number_in(hub: &Hub, given: &str, kind: &str) -> Result<Option<u64>> {
    if let Ok(number) = given.trim_start_matches('#').parse() {
        return Ok(Some(number));
    }
    let Some(rest) = given.strip_prefix("https://") else {
        return Ok(None);
    };
    let here = format!("{}/{}/{kind}/", hub.site.host, hub.site.full()).to_lowercase();
    let number = rest
        .to_lowercase()
        .strip_prefix(&here)
        .and_then(|rest| rest.split(['/', '#', '?']).next()?.parse().ok());
    number.map(Some).ok_or_else(|| {
        Error::new(
            "bad_arguments",
            format!("{given} is not in {}; use --repo", hub.site.full()),
        )
    })
}

fn number(hub: &Hub, given: &str) -> Result<u64> {
    number_in(hub, given, "issues")?.ok_or_else(|| {
        Error::new(
            "bad_arguments",
            format!("'{given}' is not the number of an issue"),
        )
    })
}

fn facts(issue: &Value) -> Value {
    json!({
        "number": issue["number"],
        "title": issue["title"],
        "state": issue["state"],
        "state_reason": issue["state_reason"],
        "author": issue["user"]["login"],
        "labels": names(&issue["labels"], "name"),
        "assignees": names(&issue["assignees"], "login"),
        "comments": issue["comments"],
        "created_at": issue["created_at"],
        "updated_at": issue["updated_at"],
        "url": issue["html_url"],
        "is_pull_request": issue["pull_request"].is_object(),
    })
}

fn line(issue: &Value) -> String {
    let labels = names(&issue["labels"], "name");
    let mut line = format!(
        "#{}  {}  {}  ({})",
        issue["number"],
        str_of(&issue["state"]),
        str_of(&issue["title"]),
        str_of(&issue["user"]["login"]),
    );
    if !labels.is_empty() {
        line += &format!("  [{}]", labels.join(", "));
    }
    line + "\n"
}

pub fn comment_facts(comment: &Value) -> Value {
    json!({
        "id": comment["id"],
        "author": comment["user"]["login"],
        "body": comment["body"],
        "created_at": comment["created_at"],
        "url": comment["html_url"],
    })
}

pub fn post_comment(hub: &Hub, number: u64, body: &str) -> Result<Value> {
    let path = hub.path(&format!("/issues/{number}/comments"));
    let made = hub.send("POST", &path, Some(&json!({ "body": body })))?;
    Ok(comment_facts(&made))
}

/// Change or delete a comment, which can be in the conversation or on a line of
/// a pull request. Those have separate ids, so make sure that it is the right one.
pub fn change_comment(hub: &Hub, number: u64, id: u64, body: Option<&str>) -> Result<Report> {
    let mut found = None;
    for (kind, parent) in [("issues", "issue_url"), ("pulls", "pull_request_url")] {
        let path = hub.path(&format!("/{kind}/comments/{id}"));
        match hub.get(&path) {
            Ok(comment) => {
                let parent = str_of(&comment[parent]);
                if parent.rsplit('/').next() == Some(&number.to_string()) {
                    found = Some(path);
                    break;
                }
            }
            Err(e) if e.code == "not_found" => {}
            Err(e) => return Err(e),
        }
    }
    let path = found.ok_or_else(|| {
        Error::new(
            "not_found",
            format!("#{number} has no comment with id {id}"),
        )
    })?;
    match body {
        Some(body) => {
            let changed = hub.send("PATCH", &path, Some(&json!({ "body": body })))?;
            done(
                json!({ "number": number, "comment": comment_facts(&changed) }),
                format!("changed comment {id} on #{number}"),
            )
        }
        None => {
            hub.send("DELETE", &path, None)?;
            done(
                json!({ "number": number, "deleted": id }),
                format!("deleted comment {id} on #{number}"),
            )
        }
    }
}

pub fn conversation(hub: &Hub, number: u64) -> Result<Vec<Value>> {
    let path = hub.path(&format!("/issues/{number}/comments"));
    let all = hub.list(&path, None, usize::MAX, |_| true)?;
    Ok(all.iter().map(comment_facts).collect())
}

pub fn comment_text(comment: &Value) -> String {
    format!(
        "  {} at {}  (comment {})\n{}",
        str_of(&comment["author"]),
        str_of(&comment["created_at"]),
        comment["id"],
        indented(str_of(&comment["body"]))
    )
}

pub fn run(repo: Option<&Repo>, args: Issue) -> Result<Report> {
    let hub = Hub::open(repo, &args.which)?;
    match args.command {
        Cmd::List {
            state,
            label,
            assignee,
            author,
            limit,
        } => {
            let state = match state {
                State::Open => "open",
                State::Closed => "closed",
                State::All => "all",
            };
            let mut query = format!("/issues?state={state}");
            for (key, value) in [
                ("labels", Some(label.join(",")).filter(|l| !l.is_empty())),
                ("assignee", assignee),
                ("creator", author),
            ] {
                if let Some(value) = value {
                    query += &format!("&{key}={}", encoded(&value));
                }
            }
            // To GitHub, pull requests are issues too.
            let found = hub.list(&hub.path(&query), None, limit, |issue| {
                !issue["pull_request"].is_object()
            })?;
            let mut text: String = found.iter().map(line).collect();
            if text.is_empty() {
                text = "no such issues".into();
            }
            let rows: Vec<Value> = found.iter().map(facts).collect();
            done(json!({ "issues": rows }), text)
        }
        Cmd::Show { issue } => {
            let number = number(&hub, &issue)?;
            let found = hub.get(&hub.path(&format!("/issues/{number}")))?;
            let comments = conversation(&hub, number)?;
            let mut all = facts(&found);
            all["body"] = found["body"].clone();
            all["comments"] = comments.clone().into();
            let mut text = line(&found);
            text += &format!(
                "{}\n\n{}\n",
                str_of(&found["html_url"]),
                str_of(&found["body"])
            );
            for comment in &comments {
                text += &format!("\n{}", comment_text(comment));
            }
            done(json!({ "issue": all }), text)
        }
        Cmd::Open {
            title,
            body,
            label,
            assignee,
        } => {
            let new = json!({
                "title": title,
                "body": body.text()?.unwrap_or_default(),
                "labels": label,
                "assignees": assignee,
            });
            let made = hub.send("POST", &hub.path("/issues"), Some(&new))?;
            let text = format!("opened #{}: {}", made["number"], str_of(&made["html_url"]));
            done(json!({ "issue": facts(&made) }), text)
        }
        Cmd::Edit { issue, edit } => {
            let number = number(&hub, &issue)?;
            if edit.is_empty()? {
                return Err(Error::new("bad_arguments", "say what to change"));
            }
            edit.apply(&hub, number)?;
            let found = hub.get(&hub.path(&format!("/issues/{number}")))?;
            done(
                json!({ "issue": facts(&found) }),
                format!("changed {}", line(&found)),
            )
        }
        Cmd::Comment {
            issue,
            body,
            edit,
            delete,
        } => {
            let number = number(&hub, &issue)?;
            match (edit, delete) {
                (_, Some(id)) => change_comment(&hub, number, id, None),
                (Some(id), _) => change_comment(&hub, number, id, Some(&body.required()?)),
                _ => {
                    let comment = post_comment(&hub, number, &body.required()?)?;
                    let text = format!("commented on #{number}: {}", str_of(&comment["url"]));
                    done(json!({ "number": number, "comment": comment }), text)
                }
            }
        }
        Cmd::Close {
            issue,
            reason,
            comment,
        } => {
            let reason = match reason {
                Reason::Completed => "completed",
                Reason::NotPlanned => "not_planned",
            };
            let change = json!({ "state": "closed", "state_reason": reason });
            set_state(&hub, number(&hub, &issue)?, "closed", change, comment)
        }
        Cmd::Reopen { issue, comment } => {
            let change = json!({ "state": "open" });
            set_state(&hub, number(&hub, &issue)?, "open", change, comment)
        }
    }
}

fn set_state(
    hub: &Hub,
    number: u64,
    state: &str,
    change: Value,
    comment: Option<String>,
) -> Result<Report> {
    let at = hub.path(&format!("/issues/{number}"));
    let before = hub.get(&at)?;
    if before["pull_request"].is_object() {
        return Err(Error::new(
            "bad_arguments",
            format!("#{number} is a pull request; use fit pr"),
        ));
    }
    if before["state"] == state {
        return done(
            json!({ "issue": facts(&before), "changed": false }),
            format!("#{number} already is {state}"),
        );
    }
    if let Some(comment) = comment {
        post_comment(hub, number, &comment)?;
    }
    let after = hub.send("PATCH", &at, Some(&change))?;
    done(
        json!({ "issue": facts(&after), "changed": true }),
        format!("#{number} is now {state}"),
    )
}
