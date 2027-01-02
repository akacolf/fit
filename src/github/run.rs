//! Runs of GitHub Actions.

use super::issue::number_in;
use super::{Hub, Which, done, encoded, harmless_text, indented, pause, str_of};
use crate::commands::{Report, short};
use crate::error::{Error, Result};
use crate::remote::branch_or_default;
use crate::repo::Repo;
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::path::Path;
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
#[command(defer = true)]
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
        /// Its number or URL, or the branch, tag or commit that it is of
        /// [default: the branch you are on or land on]
        run: Option<String>,
        /// Show whole logs, of all jobs
        #[arg(long)]
        log: bool,
        /// The same as without it, for who knows it from GitHub's `gh`
        #[arg(long, hide = true, conflicts_with = "log")]
        log_failed: bool,
    },
    /// Wait until a run is over, then show it; exits with 4 unless it succeeded
    Watch {
        /// Its number or URL, or the branch, tag or commit that it is of
        /// [default: the branch you are on or land on]
        run: Option<String>,
        /// Seconds to wait at most
        #[arg(long, value_name = "SECONDS", default_value_t = 1800)]
        timeout: u64,
    },
    /// Start a workflow that has the trigger `workflow_dispatch`
    Start {
        /// Its file, as in `bench` or `bench.yml`, or its name
        workflow: String,
        /// Branch or tag to run it on [default: the default branch on GitHub]
        #[arg(long, visible_alias = "ref")]
        branch: Option<String>,
        /// An input of the workflow; can be repeated
        #[arg(
            short,
            long,
            value_name = "NAME=VALUE",
            value_parser = input,
            allow_hyphen_values = true
        )]
        input: Vec<(String, String)>,
        /// Wait until the run is over, then show it; exits with 4 unless it succeeded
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

fn input(text: &str) -> std::result::Result<(String, String), String> {
    match text.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name.into(), value.into())),
        _ => Err("write it as NAME=VALUE".into()),
    }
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
///
/// Many test runners go on after a failure. If those lines are too late to show the first one,
/// most of the room goes to the places that look like failures instead.
pub fn end_of(log: &str, most: usize) -> String {
    let lines: Vec<&str> = log.lines().map(without_time).collect();
    let error = lines.iter().rposition(|line| line.starts_with("##[error]"));
    let end = error.map_or(lines.len(), |at| at + 1);
    let lines = &lines[..end];
    let tail = end.saturating_sub(most);
    let failures: Vec<usize> = (0..end).filter(|at| tells_of_failure(lines[*at])).collect();
    if failures.first().is_none_or(|first| *first >= tail) {
        return lines[tail..].join("\n");
    }

    let last = end.saturating_sub(END);
    let mut room = most.saturating_sub(END);
    let mut wanted = vec![false; end];
    wanted[last..].fill(true);
    'all: for at in failures {
        let before = at.saturating_sub(BEFORE);
        let near = wanted[..last].iter_mut().take(at + AFTER + 1).skip(before);
        for wanted in near.filter(|wanted| !**wanted) {
            if room == 0 {
                break 'all;
            }
            *wanted = true;
            room -= 1;
        }
    }
    let mut shown = Vec::new();
    let mut next = 0;
    for at in (0..end).filter(|at| wanted[*at]) {
        if at > next {
            shown.push("[...]");
        }
        shown.push(lines[at]);
        next = at + 1;
    }
    shown.join("\n")
}

/// How many lines to show before and after one that tells of a failure, and at the end.
const BEFORE: usize = 1;
const AFTER: usize = 6;
const END: usize = 4;

/// Whether a line looks like what compilers and test runners print about a failure.
fn tells_of_failure(line: &str) -> bool {
    let line = line.trim_start().trim_start_matches("##[error]");
    [
        "error:", "error[", "Error:", "FAIL ", "FAIL:", "FAILED ", "--- FAIL",
    ]
    .iter()
    .any(|start| line.starts_with(start))
        || [
            "panicked at ",
            "... FAILED",
            ": error: ",
            ": error TS",
            "AssertionError",
        ]
        .iter()
        .any(|part| line.contains(part))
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
    if found["status"] == "completed" {
        let (files, lines) = artifacts(hub, &found["id"]);
        all["artifacts"] = files;
        text += &lines;
    } else {
        text += &format!(
            "to wait for it: fit run watch {}{}\n",
            found["id"],
            hub.flag()
        );
    }
    Ok((all, text))
}

/// The files that a run made, with how to get each. Without them, the rest is still useful.
fn artifacts(hub: &Hub, run: &Value) -> (Value, String) {
    let path = hub.path(&format!("/actions/runs/{run}/artifacts"));
    let kept = |file: &Value| file["expired"] != true;
    let Ok(found) = hub.list(&path, Some("artifacts"), usize::MAX, kept) else {
        return (Value::Null, String::new());
    };
    let mut text = String::new();
    let mut rows = Vec::new();
    for file in &found {
        let get = hub.path(&format!("/actions/artifacts/{}/zip", file["id"]));
        // Not under its own name, which comes from others and could be anything.
        text += &format!(
            "artifact {} ({} bytes): fit api {get} --output artifact-{}.zip\n",
            str_of(&file["name"]),
            file["size_in_bytes"],
            file["id"]
        );
        rows.push(json!({
            "id": file["id"], "name": file["name"], "bytes": file["size_in_bytes"], "path": get,
        }));
    }
    (rows.into(), text)
}

/// How often to look for a run that GitHub may not have made yet.
const PATIENCE: u32 = 6;

/// The number of the run that is meant. A branch, tag or commit stands for the only run of its
/// newest commit: an older run would tell nothing about what was pushed since.
fn number(
    hub: &Hub,
    repo: Option<&Repo>,
    cwd: &Path,
    given: Option<String>,
    wait: bool,
) -> Result<u64> {
    let given = match (given, repo) {
        (Some(given), _) => given,
        (None, Some(repo)) => branch_or_default(repo, cwd, None)?,
        (None, None) => {
            let why = "say which run, as in: fit run show <number>";
            return Err(Error::new("bad_arguments", why));
        }
    };
    if let Some(number) = number_in(hub, &given, "actions/runs")? {
        return Ok(number);
    }
    let mut looks = 0;
    loop {
        let commit = hub.get(&hub.path(&format!("/commits/{}", encoded(&given))))?;
        let commit = str_of(&commit["sha"]).to_string();
        let path = hub.path(&format!("/actions/runs?head_sha={commit}"));
        // Another branch at the same commit has runs of its own.
        let by_commit = given.len() >= 7 && commit.starts_with(&given.to_lowercase());
        let found = hub.list(&path, Some("workflow_runs"), usize::MAX, |run| {
            by_commit || run["head_branch"] == given.as_str()
        })?;
        if let [one] = &found[..] {
            return one["id"]
                .as_u64()
                .ok_or_else(|| Error::new("github_failed", "the run has no number"));
        }
        if !found.is_empty() {
            let runs: String = found.iter().map(line).collect();
            let why = format!(
                "{given} has several runs at {}; name one by its number:\n{runs}",
                short(&commit)
            );
            // The names come from others, and errors are printed as they are.
            return Err(Error::new("bad_arguments", harmless_text(why.trim_end()))
                .with(json!({ "runs": found.iter().map(facts).collect::<Vec<_>>() })));
        }
        if !wait || looks == PATIENCE {
            let why = format!(
                "{given} has no run at {}; to see others: fit run list{}",
                short(&commit),
                hub.flag()
            );
            return Err(Error::new("not_found", harmless_text(&why)));
        }
        looks += 1;
        std::thread::sleep(pause());
    }
}

fn watch(hub: &Hub, run: u64, limit: Duration) -> Result<Report> {
    let start = Instant::now();
    let pause = pause();
    loop {
        let look = || -> Result<_> {
            let found = hub.get(&hub.path(&format!("/actions/runs/{run}")))?;
            let over = found["status"] == "completed";
            let details = over.then(|| details(hub, &found, false)).transpose()?;
            Ok((found, details))
        };
        let (found, details) = match hub.keep(look())? {
            Ok(found) => found,
            Err(_) if start.elapsed() + pause <= limit => {
                std::thread::sleep(pause);
                continue;
            }
            Err(e) => {
                let why = format!(
                    "whether run {run} is over is not known after {} seconds: {}; to go on \
                     waiting: fit run watch {run}{}",
                    limit.as_secs(),
                    e.message,
                    hub.flag()
                );
                return Err(Error::new("run_pending", harmless_text(&why))
                    .with(json!({ "run": { "id": run } })));
            }
        };
        if let Some((all, text)) = details {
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
                    "run {run} was not over after {} seconds: {}; to go on waiting: fit run \
                     watch {run}{}",
                    limit.as_secs(),
                    state(&found),
                    hub.flag()
                ),
            )
            .with(json!({ "run": facts(&found) })));
        }
        std::thread::sleep(pause);
    }
}

/// The workflow that is called this: by its file, or else by its name.
fn workflow(hub: &Hub, wanted: &str) -> Result<Value> {
    let path = hub.path("/actions/workflows");
    let all = hub.list(&path, Some("workflows"), usize::MAX, |_| true)?;
    let file = |flow: &Value| {
        let path = str_of(&flow["path"]);
        path.rsplit('/').next().unwrap_or(path).to_string()
    };
    let by_file = |flow: &&Value| {
        let file = file(flow);
        let stem = file
            .rsplit_once('.')
            .map_or(file.as_str(), |(stem, _)| stem);
        wanted == file || wanted == stem || wanted == str_of(&flow["path"])
    };
    let by_name = |flow: &&Value| str_of(&flow["name"]).eq_ignore_ascii_case(wanted);
    let mut found: Vec<&Value> = all.iter().filter(by_file).collect();
    if found.is_empty() {
        found = all.iter().filter(by_name).collect();
    }
    if let [one] = found[..] {
        return Ok(one.clone());
    }
    let (code, why, choice) = if found.is_empty() {
        let why = format!("{} has no workflow '{wanted}'", hub.site.full());
        ("not_found", why, all.iter().collect())
    } else {
        let why = format!("several workflows are called '{wanted}'");
        ("bad_arguments", why, found)
    };
    let files: Vec<String> = choice.into_iter().map(file).collect();
    let choice = match files.is_empty() {
        true => String::new(),
        false => format!("; choose one of: {}", files.join(", ")),
    };
    // The names come from others, and errors are printed as they are.
    Err(Error::new(code, harmless_text(&format!("{why}{choice}")))
        .with(json!({ "workflows": files })))
}

/// Start a workflow, and wait for its run if there is a limit for that.
fn start(
    hub: &Hub,
    wanted: &str,
    branch: Option<String>,
    inputs: Vec<(String, String)>,
    limit: Option<Duration>,
) -> Result<Report> {
    let flow = workflow(hub, wanted)?;
    let branch = match branch {
        Some(branch) => branch,
        None => str_of(&hub.get(&hub.path(""))?["default_branch"]).to_string(),
    };
    let inputs: serde_json::Map<String, Value> = inputs
        .into_iter()
        .map(|(name, value)| (name, value.into()))
        .collect();
    let path = hub.path(&format!("/actions/workflows/{}/dispatches", flow["id"]));
    let body = json!({ "ref": branch, "inputs": inputs, "return_run_details": true });
    let answer = hub.send("POST", &path, Some(&body))?;
    let name = str_of(&flow["name"]);
    let json = json!({
        "started": true, "workflow": flow["path"], "branch": branch,
        "run": answer["workflow_run_id"], "url": answer["html_url"],
    });
    let Some(run) = answer["workflow_run_id"].as_u64() else {
        // Older servers do not say which run it is.
        let text = format!(
            "started {name} on {branch}, but {} did not say which run it is; \
             to find it: fit run list",
            hub.site.host
        );
        if limit.is_some() {
            return Err(Error::new("github_failed", harmless_text(&text)).with(json));
        }
        return done(json, text);
    };
    match limit {
        Some(limit) => watch(hub, run, limit),
        None => done(
            json,
            format!(
                "started {name} on {branch}: run {run}\n{}\nto wait for it: fit run watch {run}{}",
                str_of(&answer["html_url"]),
                hub.flag()
            ),
        ),
    }
}

pub fn run(repo: Option<&Repo>, cwd: &Path, args: Run) -> Result<Report> {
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
            let run = number(&hub, repo, cwd, run, false)?;
            let (all, text) = details(&hub, &hub.get(&at(run, ""))?, log)?;
            done(json!({ "run": all }), text)
        }
        Cmd::Watch { run, timeout } => {
            let run = number(&hub, repo, cwd, run, true)?;
            watch(&hub, run, Duration::from_secs(timeout))
        }
        Cmd::Start {
            workflow,
            branch,
            input,
            watch,
            timeout,
        } => {
            let limit = watch.then(|| Duration::from_secs(timeout));
            start(&hub, &workflow, branch, input, limit)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_long_before_the_end_is_shown() {
        let passed = |n: usize| {
            (0..n)
                .map(|i| format!("test t{i} ... ok\n"))
                .collect::<String>()
        };
        let failure = "thread 'x' panicked at src/x.rs:1:2:\nleft: 1\nright: 2\n";
        let end = "error: 1 target failed:\n    `--bin fit`\n##[error]Process completed\n";
        let log = format!("{}{failure}{}{end}Cleaning up\n", passed(300), passed(300));
        let shown = end_of(&log, 40);
        assert!(
            shown.starts_with("[...]\ntest t299 ... ok\nthread 'x' panicked"),
            "{shown}"
        );
        assert!(shown.contains("left: 1\nright: 2\n"), "{shown}");
        assert!(
            shown.ends_with("`--bin fit`\n##[error]Process completed"),
            "{shown}"
        );
        assert!(shown.lines().count() <= 42, "{shown}");

        // What the last lines show already is not cut up.
        let log = format!("{}{failure}{}{end}", passed(300), passed(5));
        let shown = end_of(&log, 40);
        assert_eq!(shown.lines().count(), 40);
        assert!(
            !shown.contains("[...]") && shown.contains("right: 2"),
            "{shown}"
        );

        // However much fails, there is a limit.
        let shown = end_of(&format!("{}{end}", failure.repeat(500)), 40);
        assert!(shown.lines().count() <= 42, "{shown}");
        assert!(shown.ends_with("##[error]Process completed"), "{shown}");
    }
}
