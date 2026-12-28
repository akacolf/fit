//! Runs of GitHub Actions.

use super::{Hub, Which, done, encoded, harmless_text, indented, pause, str_of};
use crate::commands::Report;
use crate::error::{Error, Result};
use crate::repo::Repo;
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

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
        /// The same as without it, for who knows it from GitHub's `gh`
        #[arg(long, hide = true, conflicts_with = "log")]
        log_failed: bool,
    },
    /// Wait until a run is over, then show it; exits with 4 unless it succeeded
    Watch {
        run: u64,
        /// Seconds to wait at most
        #[arg(long, value_name = "SECONDS", default_value_t = 1800)]
        timeout: u64,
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

/// All that a job printed.
pub fn log_of(hub: &Hub, job: &Value) -> Result<String> {
    let path = hub.path(&format!("/actions/jobs/{job}/logs"));
    hub.text(&path, "application/vnd.github+json")
}

/// The last lines up to the error that ended a job, without the time before each. What comes
/// after that error is only GitHub cleaning up.
pub fn end_of(log: &str, most: usize) -> String {
    let lines: Vec<&str> = log.lines().map(without_time).collect();
    let error = lines.iter().rposition(|line| line.starts_with("##[error]"));
    let end = error.map_or(lines.len(), |at| at + 1);
    lines[end.saturating_sub(most)..end].join("\n")
}

/// GitHub begins each line like this: `2026-12-28T19:07:01.1234567Z `.
fn without_time(line: &str) -> &str {
    let line = line.trim_start_matches('\u{feff}');
    match line.split_once(' ') {
        Some((time, rest))
            if time.len() >= 20
                && time.ends_with('Z')
                && time.as_bytes()[10] == b'T'
                && time.starts_with(|c: char| c.is_ascii_digit()) =>
        {
            rest
        }
        _ => line,
    }
}

/// A run and its jobs, with the logs of those that failed, or of all.
fn details(hub: &Hub, found: &Value, log: bool) -> Result<(Value, String)> {
    let path = hub.path(&format!("/actions/runs/{}/jobs", found["id"]));
    let jobs = hub.list(&path, Some("jobs"), usize::MAX, |_| true)?;
    let mut text = format!("{}{}\n\n", line(found), str_of(&found["html_url"]));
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
            // Logs are deleted after a while; the rest is still useful.
            match log_of(hub, &job["id"]) {
                Ok(all) => {
                    let shown = match log {
                        true => all.lines().collect::<Vec<_>>().join("\n"),
                        false => end_of(&all, TAIL),
                    };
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
    let mut all = facts(found);
    all["jobs"] = rows.into();
    Ok((all, text))
}

fn watch(hub: &Hub, run: u64, limit: Duration) -> Result<Report> {
    let start = Instant::now();
    let pause = pause();
    loop {
        let found = hub.get(&hub.path(&format!("/actions/runs/{run}")))?;
        if found["status"] == "completed" {
            let (all, text) = details(hub, &found, false)?;
            if found["conclusion"] == "success" {
                return done(json!({ "run": all }), text);
            }
            // Logs come from others, and errors are printed as they are.
            let text = harmless_text(&text);
            return Err(Error::new(
                "run_failed",
                format!(
                    "run {run} ended with {}\n{}",
                    state(&found),
                    text.trim_end()
                ),
            )
            .with(json!({ "run": all })));
        }
        if start.elapsed() + pause > limit {
            return Err(Error::new(
                "run_pending",
                format!(
                    "run {run} was not over after {} seconds: {}",
                    limit.as_secs(),
                    state(&found)
                ),
            )
            .with(json!({ "run": facts(&found) })));
        }
        std::thread::sleep(pause);
    }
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
        Cmd::Show { run, log, .. } => {
            let (all, text) = details(&hub, &hub.get(&at(run, ""))?, log)?;
            done(json!({ "run": all }), text)
        }
        Cmd::Watch { run, timeout } => watch(&hub, run, Duration::from_secs(timeout)),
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
