//! Repositories on GitHub.

use super::{Hub, Site, Which, done, str_of};
use crate::commands::Report;
use crate::error::{Error, Result};
use crate::repo::Repo;
use clap::{Args, Subcommand};
use serde_json::{Value, json};

#[derive(Args)]
pub struct Repos {
    #[command(flatten)]
    which: Which,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
#[command(defer = true)]
enum Cmd {
    /// Show a repository
    #[command(visible_alias = "view")]
    Show,
    /// Create a repository, private unless told otherwise, and add it as `origin`
    /// if there is no such remote
    Create {
        /// NAME, or ORG/NAME for an organization
        name: String,
        /// Anyone may see it
        #[arg(long)]
        public: bool,
        #[arg(long, allow_hyphen_values = true)]
        description: Option<String>,
    },
    /// Make a copy under your account, and add it as the remote `fork`
    Fork,
}

fn facts(repo: &Value) -> Value {
    json!({
        "name": repo["full_name"],
        "description": repo["description"],
        "private": repo["private"],
        "archived": repo["archived"],
        "default_branch": repo["default_branch"],
        "fork_of": repo["parent"]["full_name"],
        "open_issues_and_pull_requests": repo["open_issues_count"],
        "clone_url": repo["clone_url"],
        "url": repo["html_url"],
    })
}

/// Add a remote, unless there already is one of that name.
fn add_remote(repo: Option<&Repo>, name: &str, made: &Value) -> Result<bool> {
    let Some(repo) = repo else { return Ok(false) };
    if repo.git.remote_url(name, false)?.is_some() {
        return Ok(false);
    }
    // The same way of access as the remotes that are there.
    let mut ssh = false;
    for other in repo.git.remotes()? {
        let url = repo.git.remote_url(&other, false)?.unwrap_or_default();
        ssh |= url.contains("git@") || url.contains("ssh://");
    }
    let url = &made[if ssh { "ssh_url" } else { "clone_url" }];
    repo.git
        .with(|r| Ok(r.remote(name, str_of(url)).map(drop)?))?;
    Ok(true)
}

pub fn run(repo: Option<&Repo>, args: Repos) -> Result<Report> {
    match args.command {
        Cmd::Show => {
            let hub = Hub::open(repo, &args.which)?;
            let found = hub.get(&hub.path(""))?;
            let kind = if found["private"] == true {
                "private"
            } else {
                "public"
            };
            let text = format!(
                "{}  ({kind}, main branch {})\n{}\n{}",
                str_of(&found["full_name"]),
                str_of(&found["default_branch"]),
                str_of(&found["html_url"]),
                str_of(&found["description"])
            );
            done(json!({ "repo": facts(&found) }), text)
        }
        Cmd::Create {
            name,
            public,
            description,
        } => {
            let (owner, short_name) = match name.split_once('/') {
                Some((owner, name)) => (Some(owner), name),
                None => (None, name.as_str()),
            };
            let site = Site::new(
                "github.com",
                &format!("{}/{short_name}", owner.unwrap_or("x")),
            )
            .ok_or_else(|| {
                Error::new(
                    "invalid_name",
                    format!("'{name}' is not a valid name for a repository"),
                )
            })?;
            let hub = Hub::at(site)?;
            let path = match owner {
                Some(owner) => {
                    // An account of your own is not an organization.
                    let me = hub.get("user")?;
                    if str_of(&me["login"]).eq_ignore_ascii_case(owner) {
                        "user/repos".to_string()
                    } else {
                        format!("orgs/{owner}/repos")
                    }
                }
                None => "user/repos".into(),
            };
            let new = json!({
                "name": short_name, "private": !public,
                "description": description.unwrap_or_default(),
            });
            let made = hub.send("POST", &path, Some(&new))?;
            let added = add_remote(repo, "origin", &made)?;
            let mut text = format!("created {}", str_of(&made["html_url"]));
            if added {
                text += "\n  it is the remote origin; to send your branch: fit push";
            }
            done(json!({ "repo": facts(&made), "remote_added": added }), text)
        }
        Cmd::Fork => {
            let hub = Hub::open(repo, &args.which)?;
            let made = hub.send("POST", &hub.path("/forks"), Some(&json!({})))?;
            // With --repo, the one we are in may have nothing to do with it.
            let here = repo.filter(|r| super::remote_for(r, &hub.site).is_ok());
            let added = add_remote(here, "fork", &made)?;
            let mut text = format!("forked to {}", str_of(&made["html_url"]));
            if added {
                text += "\n  it is the remote fork; to offer a branch: fit pr open <branch> --remote fork";
            }
            done(json!({ "repo": facts(&made), "remote_added": added }), text)
        }
    }
}
