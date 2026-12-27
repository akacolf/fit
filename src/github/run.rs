//! Runs of GitHub Actions.

use super::{Hub, Which, done, encoded, indented, str_of};
use crate::commands::Report;
use crate::error::{Error, Result};
use crate::repo::Repo;
use clap::{Args, Subcommand};
use serde_json::{Value, json};

/// How much of the log of a job to show: errors are at the end.
const TAIL: usize = 100;

#[derive(Args)]
pub struct Run {
    #[command(flatten)]
    which: Which,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List runs, newest first
    List {
        /// Only for this branch
        #[arg(long)]
        branch: Option<String>,
        /// Only for this commit
        #[arg(long)]
        commit: Option<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Show a run, its jobs, and the end of the log of those that failed
    #[command(visible_alias = "view")]
    Show {
        run: u64,
        /// Show whole logs, of all jobs
        #[arg(long)]
        log: bool,
    },
    /// Run it again
    Rerun {
        run: u64,
        /// Only the jobs that failed
        #[arg(long)]
        failed: bool,
    },
    /// Stop a run
    Cancel { run: u64 },
}

fn state(item: &Value) -> &str {
    match str_of(&item["conclusion"]) {
        "" => str_of(&item["status"]),
        conclusion => conclusion,
    }
}

fn facts(run: &Value) -> Value {
    json!({
        "id": run["id"],
        "name": run["name"],
        "title": run["display_title"],
        "event": run["event"],
        "branch": run["head_branch"],
        "commit": run["head_sha"],
        "status": run["status"],
        "conclusion": run["conclusion"],
        "created_at": run["created_at"],
        "url": run["html_url"],
    })
}

fn line(run: &Value) -> String {
    format!(
        "{}  {}  {}: {}  ({})\n",
        run["id"],
        state(run),
        str_of(&run["name"]),
        str_of(&run["display_title"]),
        str_of(&run["head_branch"])
    )
}

pub fn run(repo: Option<&Repo>, args: Run) -> Result<Report> {
    let hub = Hub::open(repo, &args.which)?;
    let at = |id: u64, rest: &str| hub.path(&format!("/actions/runs/{id}{rest}"));
    match args.command {
        Cmd::List {
            branch,
            commit,
            limit,
        } => {
            let mut query = "/actions/runs?".to_string();
            for (key, value) in [("branch", branch), ("head_sha", commit)] {
                if let Some(value) = value {
                    query += &format!("{key}={}&", encoded(&value));
                }
            }
            let path = hub.path(query.trim_end_matches(['?', '&']));
            let found = hub.list(&path, Some("workflow_runs"), limit, |_| true)?;
            let mut text: String = found.iter().map(line).collect();
            if text.is_empty() {
                text = "no such runs".into();
            }
            let rows: Vec<Value> = found.iter().map(facts).collect();
            done(json!({ "runs": rows }), text)
        }
        Cmd::Show { run, log } => {
            let found = hub.get(&at(run, ""))?;
            let jobs = hub.list(&at(run, "/jobs"), Some("jobs"), usize::MAX, |_| true)?;
            let mut text = format!("{}{}\n\n", line(&found), str_of(&found["html_url"]));
            let mut rows = Vec::new();
            for job in &jobs {
                let failed_steps: Vec<&str> = job["steps"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|s| s["conclusion"] == "failure")
                    .map(|s| str_of(&s["name"]))
                    .collect();
                text += &format!("{}  {}", state(job), str_of(&job["name"]));
                if !failed_steps.is_empty() {
                    text += &format!("  (failed at: {})", failed_steps.join(", "));
                }
                text.push('\n');
                let mut output = Value::Null;
                if job["status"] == "completed" && (log || job["conclusion"] == "failure") {
                    let path = hub.path(&format!("/actions/jobs/{}/logs", job["id"]));
                    // Logs are deleted after a while; the rest is still useful.
                    match hub.text(&path, "application/vnd.github+json") {
                        Ok(all) => {
                            let lines: Vec<&str> = all.lines().collect();
                            let from = if log {
                                0
                            } else {
                                lines.len().saturating_sub(TAIL)
                            };
                            let shown = lines[from..].join("\n");
                            text += &indented(&shown);
                            output = shown.into();
                        }
                        Err(e) => text += &format!("    (no log: {})\n", e.message),
                    }
                }
                rows.push(json!({
                    "id": job["id"], "name": job["name"], "status": job["status"],
                    "conclusion": job["conclusion"], "failed_steps": failed_steps,
                    "url": job["html_url"], "log": output,
                }));
            }
            let mut all = facts(&found);
            all["jobs"] = rows.into();
            done(json!({ "run": all }), text)
        }
        Cmd::Rerun { run, failed } => {
            let what = if failed {
                "/rerun-failed-jobs"
            } else {
                "/rerun"
            };
            hub.send("POST", &at(run, what), None)?;
            done(
                json!({ "run": run, "rerun": true }),
                format!("started run {run} again"),
            )
        }
        Cmd::Cancel { run } => {
            let found = hub.get(&at(run, ""))?;
            if found["status"] == "completed" {
                return Err(Error::new(
                    "github_refused",
                    format!("run {run} is already over: {}", state(&found)),
                ));
            }
            hub.send("POST", &at(run, "/cancel"), None)?;
            done(
                json!({ "run": run, "cancelled": true }),
                format!("asked GitHub to stop run {run}"),
            )
        }
    }
}
