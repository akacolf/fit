//! GitHub, without needing its command line.
//!
//! Requests go through curl, like those of `update`. It gets the token on its
//! standard input, because other users can see the arguments of a process.

pub mod deliver;
pub mod issue;
pub mod pr;
pub mod release;
pub mod repos;
pub mod run;

use crate::commands::Report;
use crate::error::{Error, Result};
use crate::reach::{self, Tries};
use crate::remote::pick_remote;
use crate::repo::Repo;
use clap::Args;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// Which repository on GitHub a command is about.
#[derive(Args, Default)]
pub struct Which {
    /// Repository, as [HOST/]OWNER/NAME [default: that of the remote `upstream`,
    /// the only remote, or origin]
    #[arg(short = 'R', long = "repo", global = true, value_name = "REPO")]
    // Being global, it must not have the name of any other argument.
    which_repo: Option<String>,
}

// A text to post, which can be long.
#[derive(Args)]
pub struct Body {
    /// Text, in Markdown
    #[arg(short, long, allow_hyphen_values = true)]
    body: Option<String>,
    /// Read the text from this file, or from standard input if it is `-`
    #[arg(long, value_name = "FILE", conflicts_with = "body")]
    body_file: Option<String>,
}

impl Body {
    fn text(&self) -> Result<Option<String>> {
        match (&self.body, &self.body_file) {
            (Some(text), _) => Ok(Some(text.clone())),
            (None, Some(file)) => read_input(file).map(Some),
            (None, None) => Ok(None),
        }
    }

    fn required(&self) -> Result<String> {
        self.text()?
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| {
                Error::new(
                    "empty_message",
                    "there is no text; use --body or --body-file",
                )
            })
    }
}

fn read_input(file: &str) -> Result<String> {
    let mut text = String::new();
    if file == "-" {
        std::io::stdin().read_to_string(&mut text)?;
    } else {
        text = std::fs::read_to_string(file)
            .map_err(|e| Error::new("unknown_file", format!("cannot read {file}: {e}")))?;
    }
    Ok(text)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Site {
    pub host: String,
    pub owner: String,
    pub name: String,
}

impl Site {
    /// From the URL of a remote.
    fn from_url(url: &str) -> Option<Self> {
        let (address, path) = match url.split_once("://") {
            Some((scheme, rest)) if ["https", "http", "ssh", "git"].contains(&scheme) => {
                rest.split_once('/')?
            }
            Some(_) => return None,
            // user@host:path, unless it is a file with a colon in its name.
            None => url
                .split_once(':')
                .filter(|(host, _)| !host.contains('/'))?,
        };
        let host = address.rsplit('@').next()?.split(':').next()?;
        Self::new(host, path)
    }

    /// From `[HOST/]OWNER/NAME`.
    fn from_name(name: &str) -> Option<Self> {
        match name.matches('/').count() {
            1 => Self::new("github.com", name),
            2 => name
                .split_once('/')
                .and_then(|(host, path)| Self::new(host, path)),
            _ => None,
        }
    }

    fn new(host: &str, path: &str) -> Option<Self> {
        let path = path.trim_matches('/');
        let (owner, name) = path.strip_suffix(".git").unwrap_or(path).split_once('/')?;
        let valid = |part: &str| {
            !matches!(part, "" | "." | "..")
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        if ![host, owner, name].into_iter().all(valid) {
            return None;
        }
        let host = match host.to_ascii_lowercase().as_str() {
            "www.github.com" | "ssh.github.com" => "github.com".to_string(),
            host => host.to_string(),
        };
        Some(Self {
            host,
            owner: owner.into(),
            name: name.into(),
        })
    }

    pub fn full(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    fn same(&self, other: &Self) -> bool {
        self.host == other.host && self.full().eq_ignore_ascii_case(&other.full())
    }
}

/// What a request sends.
enum Payload<'a> {
    Nothing,
    Json(&'a Value),
    /// JSON that only asks for something, so it can be sent again like a GET.
    Question(&'a Value),
    File(&'a Path),
}

pub struct Hub {
    pub site: Site,
    token: Option<String>,
    /// Whether it was named with --repo, so that the next command has to name it too.
    named: bool,
    /// Whether an answer ever came. Without one, there may never be any.
    answered: AtomicBool,
    /// Whether the last try to wait for it found trouble.
    down: AtomicBool,
}

impl Hub {
    pub fn open(repo: Option<&Repo>, which: &Which) -> Result<Self> {
        let site = match &which.which_repo {
            Some(name) => Site::from_name(name).ok_or_else(|| {
                Error::new(
                    "bad_arguments",
                    format!("'{name}' is not a repository; write it as OWNER/NAME"),
                )
            })?,
            None => {
                let repo = repo.ok_or_else(|| {
                    Error::new(
                        "not_a_repo",
                        "not inside a git working tree; name a repository with --repo OWNER/NAME",
                    )
                })?;
                let has_upstream = repo.git.remote_url("upstream", false)?.is_some();
                let asked = has_upstream.then(|| "upstream".to_string());
                site_of(repo, &pick_remote(repo, asked, &[])?)?
            }
        };
        let named = which.which_repo.is_some();
        Self::at(site).map(|hub| Self { named, ..hub })
    }

    /// `repo` is optional in the commands that can create one.
    pub fn at(site: Site) -> Result<Self> {
        let token = find_token(&site.host)?;
        // Another forge would not understand us, and must not get our requests.
        let known = site.host == "github.com"
            || site.host.ends_with(".ghe.com")
            || token.is_some()
            || std::env::var("GH_HOST").is_ok_and(|host| host == site.host);
        if !known {
            return Err(Error::new(
                "not_github",
                format!(
                    "{} is not GitHub; if it is a GitHub Enterprise server, set GH_ENTERPRISE_TOKEN",
                    site.host
                ),
            ));
        }
        Ok(Self {
            site,
            token,
            named: false,
            answered: AtomicBool::new(false),
            down: AtomicBool::new(false),
        })
    }

    /// What a command to run next needs to be about this repository.
    fn flag(&self) -> String {
        match (self.named, self.site.host.as_str()) {
            (false, _) => String::new(),
            (true, "github.com") => format!(" --repo {}", self.site.full()),
            (true, host) => format!(" --repo {host}/{}", self.site.full()),
        }
    }

    /// The API path of this repository, with `rest` after it.
    pub fn path(&self, rest: &str) -> String {
        format!("repos/{}/{}{rest}", self.site.owner, self.site.name)
    }

    fn root(&self) -> String {
        match self.site.host.as_str() {
            "github.com" => "https://api.github.com/".into(),
            host if host.ends_with(".ghe.com") => format!("https://api.{host}/"),
            host => format!("https://{host}/api/v3/"),
        }
    }

    fn graphql_url(&self) -> String {
        match self.site.host.as_str() {
            host if host == "github.com" || host.ends_with(".ghe.com") => {
                format!("{}graphql", self.root())
            }
            host => format!("https://{host}/api/graphql"),
        }
    }

    pub fn get(&self, path: &str) -> Result<Value> {
        self.send("GET", path, None)
    }

    pub fn send(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        parse(&self.ask(method, path, body, None)?)
    }

    /// The answer as it came, or nothing if it went to a file.
    fn ask(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        save_as: Option<&Path>,
    ) -> Result<Vec<u8>> {
        let url = if path == "graphql" {
            self.graphql_url()
        } else {
            format!("{}{path}", self.root())
        };
        let payload = body.map_or(Payload::Nothing, Payload::Json);
        self.request(
            method,
            &url,
            "application/vnd.github+json",
            payload,
            save_as,
        )
    }

    /// An answer that is not JSON, such as a diff or a log.
    pub fn text(&self, path: &str, accept: &str) -> Result<String> {
        let url = format!("{}{path}", self.root());
        let bytes = self.request("GET", &url, accept, Payload::Nothing, None)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Up to `limit` items that `keep` wants, from as many pages as that takes.
    /// Some answers have the items in a field, `key`.
    pub fn list(
        &self,
        path: &str,
        key: Option<&str>,
        limit: usize,
        keep: impl Fn(&Value) -> bool,
    ) -> Result<Vec<Value>> {
        let mut all = Vec::new();
        let joint = if path.contains('?') { '&' } else { '?' };
        for page in 1.. {
            let found = self.get(&format!("{path}{joint}per_page=100&page={page}"))?;
            let items = key.map_or(&found, |key| &found[key]);
            let items = items.as_array().cloned().unwrap_or_default();
            let last = items.len() < 100;
            all.extend(items.into_iter().filter(&keep));
            if last || all.len() >= limit {
                break;
            }
        }
        all.truncate(limit);
        Ok(all)
    }

    pub fn graphql(&self, query: &str, variables: Value) -> Result<Value> {
        let body = json!({ "query": query, "variables": variables });
        let payload = match query.trim_start().starts_with("query") {
            true => Payload::Question(&body),
            false => Payload::Json(&body),
        };
        let accept = "application/vnd.github+json";
        let answer = self.request("POST", &self.graphql_url(), accept, payload, None)?;
        let mut answer = parse(&answer)?;
        if let Some(errors) = answer["errors"].as_array().filter(|e| !e.is_empty()) {
            let all: Vec<&str> = errors
                .iter()
                .filter_map(|e| e["message"].as_str())
                .collect();
            return Err(
                Error::new("github_refused", all.join("; ")).with(json!({ "errors": errors }))
            );
        }
        Ok(answer["data"].take())
    }

    /// Send a file to a URL that GitHub gave us.
    fn upload(&self, url: &str, file: &Path) -> Result<Value> {
        self.check_ours(url)?;
        parse(&self.request(
            "POST",
            url,
            "application/vnd.github+json",
            Payload::File(file),
            None,
        )?)
    }

    /// Write what is at a URL that GitHub gave us to a file.
    fn download(&self, url: &str, to: &Path) -> Result<()> {
        self.check_ours(url)?;
        self.request(
            "GET",
            url,
            "application/octet-stream",
            Payload::Nothing,
            Some(to),
        )
        .map(drop)
    }

    /// The token must not go anywhere else.
    fn check_ours(&self, url: &str) -> Result<()> {
        let host = url
            .strip_prefix("https://")
            .and_then(|rest| rest.split('/').next())
            .unwrap_or_default();
        let ours = &self.site.host;
        if host == ours
            || host
                .strip_suffix(ours.as_str())
                .is_some_and(|sub| sub.ends_with('.'))
        {
            return Ok(());
        }
        Err(Error::new(
            "github_failed",
            format!("{url} is not on {ours}"),
        ))
    }

    /// Ask, and ask again after trouble that may pass, if the request does not change
    /// anything or was never sent. curl could do this too, but then the answers of all
    /// tries would come out as one.
    fn request(
        &self,
        method: &str,
        url: &str,
        accept: &str,
        payload: Payload,
        save_as: Option<&Path>,
    ) -> Result<Vec<u8>> {
        let mut tries = Tries::new(pause().min(Duration::from_secs(1)));
        let only_asks = method == "GET" || matches!(payload, Payload::Question(_));
        loop {
            let answer = self.request_once(method, url, accept, &payload, save_as);
            let again = match &answer {
                Ok(_) => {
                    self.answered.store(true, Ordering::Relaxed);
                    self.down.store(false, Ordering::Relaxed);
                    false
                }
                Err(e) if e.details["reached"] == false => tries.reach_again(&self.site.host),
                Err(e) => only_asks && may_pass(e) && tries.again(),
            };
            if !again {
                return answer;
            }
        }
    }

    fn request_once(
        &self,
        method: &str,
        url: &str,
        accept: &str,
        payload: &Payload,
        save_as: Option<&Path>,
    ) -> Result<Vec<u8>> {
        let mut config = String::new();
        let mut set = |key: &str, value: &str| {
            config += &format!("{key} = {}\n", quoted(value));
        };
        set("url", url);
        set("request", method);
        set("header", &format!("Accept: {accept}"));
        set(
            "header",
            concat!("User-Agent: fit/", env!("CARGO_PKG_VERSION")),
        );
        set("header", "X-GitHub-Api-Version: 2022-11-28");
        if let Some(token) = &self.token {
            // curl leaves this header out if it is redirected to another host.
            set("header", &format!("Authorization: Bearer {token}"));
        }
        let mut moves_files = save_as.is_some();
        match payload {
            Payload::Nothing => {}
            Payload::Json(value) | Payload::Question(value) => {
                set("header", "Content-Type: application/json");
                set("data-raw", &value.to_string());
            }
            Payload::File(file) => {
                set("header", "Content-Type: application/octet-stream");
                set("upload-file", &file.to_string_lossy());
                moves_files = true;
            }
        }
        let mut cmd = Command::new("curl");
        cmd.args(["--silent", "--show-error", "--location", "--globoff"])
            .args(["--proto", "=https", "--proto-redir", "=https", "--tlsv1.2"])
            .args(["--connect-timeout", "20", "--write-out", "\n%{http_code}"]);
        if !moves_files {
            cmd.args(["--max-time", "120"]);
        }
        if let Some(path) = save_as {
            cmd.arg("--output").arg(path);
        }
        let mut child = cmd
            .args(["--config", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::new("curl_missing", format!("could not run curl: {e}")))?;
        // If curl exits early, its status tells more than this error would.
        let _ = child
            .stdin
            .take()
            .expect("stdin is piped")
            .write_all(config.as_bytes());
        let out = child.wait_with_output()?;
        if !out.status.success() {
            if let Some(path) = save_as {
                let _ = std::fs::remove_file(path);
            }
            let e = Error::new(
                "remote_failed",
                format!(
                    "could not reach {}: {}",
                    self.site.host,
                    crate::git::text(&out.stderr)
                ),
            );
            return Err(match reach::never_sent(out.status) {
                true => e.with(json!({ "reached": false })),
                false => e,
            });
        }
        let split = out.stdout.iter().rposition(|b| *b == b'\n').unwrap_or(0);
        let status: u16 = String::from_utf8_lossy(&out.stdout[split..])
            .trim()
            .parse()
            .unwrap_or(0);
        let mut body = out.stdout;
        body.truncate(split);
        if (200..300).contains(&status) {
            return Ok(body);
        }
        if let Some(path) = save_as {
            body = std::fs::read(path).unwrap_or_default();
            let _ = std::fs::remove_file(path);
        }
        Err(self.refusal(status, &body))
    }

    /// For a command that waits: what came, or else trouble that may pass, to look again
    /// later. How long it waits is up to whoever started it, so an outage does not end it
    /// sooner. But if there never was an answer, there may never be any.
    fn keep<T>(&self, answer: Result<T>) -> Result<std::result::Result<T, Error>> {
        match answer {
            Err(e) if may_pass(&e) && self.answered.load(Ordering::Relaxed) => {
                if !self.down.swap(true, Ordering::Relaxed) {
                    eprintln!("{}; still waiting", harmless_text(&e.message));
                }
                Ok(Err(e))
            }
            Err(e) => Err(e),
            Ok(answer) => Ok(Ok(answer)),
        }
    }

    /// What to add if GitHub has nothing there, which it also says of what it hides.
    fn perhaps_elsewhere(&self) -> String {
        format!(
            " (is it in {}, and may your account see it?)",
            self.site.full()
        )
    }

    fn refusal(&self, status: u16, body: &[u8]) -> Error {
        let answer: Value = serde_json::from_slice(body).unwrap_or_default();
        let mut why = answer["message"].as_str().unwrap_or_default().to_string();
        for e in answer["errors"].as_array().into_iter().flatten() {
            let more = e["message"].as_str().or(e.as_str());
            let field = || Some(format!("{} {}", e["field"].as_str()?, e["code"].as_str()?));
            if let Some(more) = more.map(String::from).or_else(field) {
                why += &format!("; {more}");
            }
        }
        if why.is_empty() {
            why = format!("status {status}");
        }
        let code = match status {
            401 => "not_signed_in",
            403 | 429 if why.to_lowercase().contains("rate limit") => "rate_limited",
            403 => "forbidden",
            404 | 410 => "not_found",
            405 | 409 | 422 => "github_refused",
            _ => "github_failed",
        };
        let mut message = format!("{} said: {why}", self.site.host);
        if status == 404 {
            message += &self.perhaps_elsewhere();
        }
        if self.token.is_none() || status == 401 {
            message += "; to sign in, set GH_TOKEN, or run: gh auth login";
        }
        Error::new(code, message).with(json!({ "status": status }))
    }
}

/// Whether an error is trouble with the network or the server that may be over soon.
fn may_pass(e: &Error) -> bool {
    e.code == "remote_failed" || matches!(e.details["status"].as_u64(), Some(500 | 502 | 503 | 504))
}

fn parse(bytes: &[u8]) -> Result<Value> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    serde_json::from_slice(bytes)
        .map_err(|e| Error::new("github_failed", format!("the answer was not JSON: {e}")))
}

/// A value in a curl config file.
fn quoted(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out += "\\\"",
            '\\' => out += "\\\\",
            '\n' => out += "\\n",
            '\r' => out += "\\r",
            '\t' => out += "\\t",
            c => out.push(c),
        }
    }
    out + "\""
}

/// Encode a value for use in a URL.
pub fn encoded(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(b).to_string()
            }
            b => format!("%{b:02X}"),
        })
        .collect()
}

pub fn site_of(repo: &Repo, remote: &str) -> Result<Site> {
    let url = repo.git.remote_url(remote, false)?.unwrap_or_default();
    Site::from_url(&url).ok_or_else(|| {
        Error::new(
            "not_github",
            format!(
                "remote '{remote}' is not a repository on GitHub; name one with --repo OWNER/NAME"
            ),
        )
    })
}

/// The remote that is this repository, to fetch from it.
pub fn remote_for(repo: &Repo, site: &Site) -> Result<String> {
    for remote in repo.git.remotes()? {
        if site_of(repo, &remote).is_ok_and(|found| found.same(site)) {
            return Ok(remote);
        }
    }
    Err(Error::new(
        "unknown_remote",
        format!("no remote is {} on {}", site.full(), site.host),
    ))
}

/// A token for this host that is meant for GitHub, to fetch and push with. A variable does
/// not say which server it is for, so only GitHub itself gets it.
pub fn own_token(host: &str) -> Option<String> {
    if host == "github.com" || host.ends_with(".ghe.com") {
        let tokens = ["GH_TOKEN", "GITHUB_TOKEN"].map(|name| std::env::var(name).ok());
        let mut tokens = tokens.into_iter().flatten().map(|t| t.trim().to_string());
        if let Some(token) = tokens.find(|t| !t.is_empty()) {
            return Some(token);
        }
    }
    let out = Command::new("gh")
        .args(["auth", "token", "--hostname", host])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let token = crate::git::text(&out.stdout);
    (out.status.success() && !token.is_empty()).then_some(token)
}

/// A token from the environment, from GitHub's own command line, or as a last
/// resort the one that git pushes with.
fn find_token(host: &str) -> Result<Option<String>> {
    let public = host == "github.com" || host.ends_with(".ghe.com");
    let names = if public {
        ["GH_TOKEN", "GITHUB_TOKEN"]
    } else {
        ["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"]
    };
    let usable = |token: &str| !token.is_empty() && token.chars().all(|c| c.is_ascii_graphic());
    for name in names {
        if let Ok(token) = std::env::var(name)
            && usable(token.trim())
        {
            return Ok(Some(token.trim().to_string()));
        }
    }
    let gh = Command::new("gh")
        .args(["auth", "token", "--hostname", host])
        .stdin(Stdio::null())
        .output();
    if let Ok(out) = gh
        && out.status.success()
    {
        let token = crate::git::text(&out.stdout);
        if usable(&token) {
            return Ok(Some(token));
        }
    }
    if !public {
        return Ok(None); // whatever git has may be for another kind of server
    }
    let git = crate::git::Git::at(std::env::current_dir()?);
    Ok(crate::credential::password(&git, host).filter(|token| usable(token)))
}

/// How long to wait before looking again. Tests are less patient.
fn pause() -> Duration {
    let chosen = std::env::var("FIT_CHECKS_PAUSE_MS").ok();
    let chosen = chosen.filter(|_| cfg!(debug_assertions));
    let ms = chosen.and_then(|ms| ms.parse().ok());
    ms.map_or(Duration::from_secs(10), Duration::from_millis)
}

/// Other people wrote most of this. Keep it from steering the terminal.
fn harmless_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

fn harmless(mut report: Report) -> Report {
    report.text = harmless_text(&report.text);
    report
}

pub fn done(json: Value, text: impl Into<String>) -> Result<Report> {
    crate::commands::report(json, text).map(harmless)
}

/// The names in a list of users, labels or teams.
fn names(list: &Value, key: &str) -> Vec<String> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item[key].as_str().map(String::from))
        .collect()
}

fn str_of(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// Indent a text that belongs to the line above it.
fn indented(text: &str) -> String {
    text.lines().map(|l| format!("    {l}\n")).collect()
}

const METHODS: [&str; 5] = ["GET", "POST", "PUT", "PATCH", "DELETE"];

/// What the paths of GitHub begin with that are about one repository, once `repos/<owner>/<name>/`
/// was left out. None of them is also the beginning of another path.
const OF_A_REPOSITORY: [&str; 18] = [
    "actions",
    "branches",
    "check-runs",
    "check-suites",
    "collaborators",
    "commits",
    "compare",
    "contents",
    "contributors",
    "deployments",
    "git",
    "hooks",
    "labels",
    "milestones",
    "pulls",
    "releases",
    "rulesets",
    "tags",
];

/// The whole of a path that leaves out that it is about a repository, as in `pulls/7`.
fn whole_path(hub: &Hub, path: &str) -> Option<String> {
    let first = path.split(['/', '?']).next().unwrap_or_default();
    // `issues` alone are those of the user, in all repositories.
    let an_issue = path
        .strip_prefix("issues/")
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    let own = format!("{}/", hub.site.full());
    if an_issue || OF_A_REPOSITORY.contains(&first) {
        Some(hub.path(&format!("/{path}")))
    } else if format!("{path}/").starts_with(&own) {
        Some(format!("repos/{path}"))
    } else {
        None
    }
}

/// Say what was asked for if GitHub has nothing there, and what was perhaps meant. The path can
/// be of another repository, or of none.
fn nothing_at(mut error: Error, hub: &Hub, method: &str, path: &str) -> Error {
    if error.details["status"] != 404 {
        return error;
    }
    let meant = whole_path(hub, path);
    let asked = format!(" at {path}");
    let guess = match &meant {
        Some(meant) => format!("{asked}; perhaps you mean: fit api {method} {meant}"),
        // Anything else that GitHub says is an answer, such as "Branch not protected".
        None if !error.message.contains("said: Not Found ") => asked,
        None => format!("{asked} (or your account may not see it)"),
    };
    error.message = error.message.replace(&hub.perhaps_elsewhere(), &guess);
    error.details["path"] = json!(path);
    error.details["use"] = json!(meant);
    error
}

/// `fit api`: whatever has no command of its own.
pub fn api(
    repo: Option<&Repo>,
    which: &Which,
    method: Option<&str>,
    path: &str,
    data: Option<&str>,
    output: Option<&Path>,
) -> Result<Report> {
    let only_a_method = method.is_none() && METHODS.contains(&path.to_ascii_uppercase().as_str());
    // What is sent changes something, and how is not for fit to guess.
    if only_a_method || (method.is_none() && data.is_some()) {
        return Err(Error::new(
            "bad_arguments",
            "say both the method and the path, as in: fit api POST repos/{owner}/{repo}/labels",
        ));
    }
    let hub = Hub::open(repo, which)?;
    let method = method.unwrap_or("GET").to_ascii_uppercase();
    if !METHODS.contains(&method.as_str()) {
        return Err(Error::new(
            "bad_arguments",
            format!(
                "'{method}' is not a method; as in: fit api GET repos/{{owner}}/{{repo}}/labels"
            ),
        ));
    }
    let path = path
        .trim_start_matches('/')
        .replace("{owner}", &hub.site.owner)
        .replace("{repo}", &hub.site.name);
    if path.contains("://") || path.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(Error::new(
            "bad_arguments",
            "give the path only, as in: repos/{owner}/{repo}/labels",
        ));
    }
    if path.split('?').next().is_some_and(|p| p.contains("//")) {
        return Err(Error::new(
            "bad_arguments",
            format!("nothing was asked: a part of {path} is empty; was a variable of the shell?"),
        ));
    }
    // There is nothing else that this could ask for. What changes something is refused instead.
    let path = match whole_path(&hub, &path).filter(|_| method == "GET") {
        Some(whole) => whole,
        None => path,
    };
    let body = match data {
        None => None,
        Some(data) => {
            let text = match data.strip_prefix('@') {
                Some(file) => read_input(file)?,
                None => data.to_string(),
            };
            Some(
                serde_json::from_str::<Value>(&text)
                    .map_err(|e| Error::new("bad_arguments", format!("--data is not JSON: {e}")))?,
            )
        }
    };
    if let Some(file) = output {
        let exists = || Error::new("file_exists", format!("{} already exists", file.display()));
        // Before asking, which may change something.
        if file.symlink_metadata().is_ok() {
            return Err(exists());
        }
        // Under another name until it is complete, as with the files of a release.
        let mut part = file.as_os_str().to_owned();
        part.push(format!(".{}.part", std::process::id()));
        let part = Path::new(&part);
        std::fs::File::create_new(part)?;
        let saved = hub
            .ask(&method, &path, body.as_ref(), Some(part))
            // Unlike renaming, this never replaces a file.
            .and_then(|_| std::fs::hard_link(part, file).map_err(Error::from));
        let _ = std::fs::remove_file(part);
        saved.map_err(|e| nothing_at(e, &hub, &method, &path))?;
        let size = file.metadata()?.len();
        return done(
            json!({ "saved": file, "size": size, "path": path }),
            format!("saved {size} bytes in {}", file.display()),
        );
    }
    let bytes = hub
        .ask(&method, &path, body.as_ref(), None)
        .map_err(|e| nothing_at(e, &hub, &method, &path))?;
    let answer = match parse(&bytes) {
        Ok(answer) => answer,
        // Such as the log of a job.
        Err(_) => {
            let text = String::from_utf8(bytes).map_err(|_| {
                Error::new(
                    "not_text",
                    "the answer is not text; to save it, add --output <file>",
                )
            })?;
            return done(json!({ "response": text, "path": path }), text);
        }
    };
    let text = if answer.is_null() {
        "done".into()
    } else {
        serde_json::to_string_pretty(&answer)?
    };
    // GraphQL reports failures in a successful answer.
    if let Some(errors) = answer["errors"].as_array().filter(|_| path == "graphql") {
        let all = names(&answer["errors"], "message").join("; ");
        return Err(Error::new("github_refused", all).with(json!({ "errors": errors })));
    }
    done(json!({ "response": answer, "path": path }), text)
}

#[cfg(test)]
mod tests {
    use super::{Site, encoded, quoted};

    #[test]
    fn remotes_are_recognised() {
        for url in [
            "https://github.com/o/n.git",
            "https://user:token@github.com/o/n",
            "http://www.github.com/o/n/",
            "git@github.com:o/n.git",
            "ssh://git@github.com:22/o/n.git",
            "ssh://git@ssh.github.com:443/o/n.git",
            "GitHub.com:/o/n",
        ] {
            let site = Site::from_url(url).unwrap_or_else(|| panic!("{url}"));
            assert_eq!(
                (site.host.as_str(), site.full()),
                ("github.com", "o/n".into())
            );
        }
        for url in [
            "/srv/git/o/n.git",
            "../o/n",
            "file:///o/n",
            "https://github.com/o",
            "https://github.com/a/b/c",
            "https://github.com/../n",
            "https://github.com/o/n?x=1",
            "./a:b/c",
        ] {
            assert_eq!(Site::from_url(url), None, "{url}");
        }
        assert_eq!(
            Site::from_name("ghe.example/o/n").unwrap().host,
            "ghe.example"
        );
        assert_eq!(Site::from_name("n"), None);
    }

    #[test]
    fn nothing_escapes_from_a_quoted_value() {
        assert_eq!(quoted("a\"\nurl = \\b"), "\"a\\\"\\nurl = \\\\b\"");
        assert_eq!(encoded("a b/ü&"), "a%20b%2F%C3%BC%26");
    }
}
