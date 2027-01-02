//! Talking to servers: over HTTP with `curl`, and over ssh with `ssh`.
//!
//! libgit2 speaks git's protocol, and these carry it. Both programs are there on nearly
//! every system and know its certificates, proxies, keys and agents.

use crate::credential::{Address, Login, logins, settings};
use crate::git::{Git, text};
use crate::reach::{self, Tries};
use crate::store::{
    self,
    transport::{Service, SmartSubtransport, SmartSubtransportStream, Transport},
};
use std::fs::{File, OpenOptions};
use std::io::{Error as IoError, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, Weak};

type Stream = Box<dyn SmartSubtransportStream>;
type GitResult<T> = std::result::Result<T, store::Error>;

fn failed(why: impl AsRef<str>) -> store::Error {
    store::Error::from_str(why.as_ref())
}

/// Have libgit2 use these. Settings are those of the repository a remote belongs to.
pub fn register() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // The factory is not told which repository it is for, only the thread knows.
        let dir = || DIR.with(|d| d.borrow().clone());
        // SAFETY: only once, before any transport is made.
        unsafe {
            for prefix in ["http", "https"] {
                let made = store::transport::register(prefix, move |remote| {
                    Transport::smart(remote, true, Http::new(dir()))
                });
                made.expect("the prefix is a valid text");
            }
            for prefix in ["ssh", "git+ssh", "ssh+git"] {
                let made = store::transport::register(prefix, move |remote| {
                    Transport::smart(remote, false, Ssh::new(dir()))
                });
                made.expect("the prefix is a valid text");
            }
        }
    });
}

thread_local! {
    static DIR: std::cell::RefCell<PathBuf> = std::cell::RefCell::default();
    /// The server this thread last asked what it has, to fetch from there.
    static LISTED: std::cell::RefCell<Option<Listed>> = const { std::cell::RefCell::new(None) };
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(|e| e.into_inner())
}

/// Only as long as libgit2 keeps the connection.
enum Listed {
    Http(Weak<Site>),
    Ssh(Weak<Mutex<Session>>),
}

/// The server that this thread listed last, over the connection it has open.
pub enum Server {
    Http(Arc<Site>),
    Ssh(Arc<Mutex<Session>>),
}

/// `None` if there is none, or the connection was closed.
pub fn server() -> Option<Server> {
    LISTED.with(|l| match &*l.borrow() {
        Some(Listed::Http(site)) => site.upgrade().map(Server::Http),
        Some(Listed::Ssh(session)) => session.upgrade().map(Server::Ssh),
        None => None,
    })
}

impl Server {
    /// What the server said it can do, along with its list.
    pub fn abilities(&self) -> Vec<String> {
        let words = |list: &[u8]| {
            // After the first ref, behind a zero byte.
            let from = list.iter().position(|b| *b == 0)?;
            let line = list[from + 1..].split(|b| *b == b'\n').next()?;
            let line = String::from_utf8_lossy(line).into_owned();
            Some(line.split_whitespace().map(String::from).collect())
        };
        let found = match self {
            Self::Http(site) => words(&lock(&site.start_of_list)),
            Self::Ssh(session) => words(&lock(session).start),
        };
        found.unwrap_or_default()
    }

    /// Send the only request for a pack, and return what there is to read. libgit2 cannot
    /// use the connection afterwards.
    pub fn ask(self, request: Vec<u8>) -> std::io::Result<Box<dyn Read>> {
        match self {
            Self::Http(site) => {
                let mut exchange = Exchange {
                    url: String::new(), // the one that was found for the list is used
                    site,
                    name: "git-upload-pack",
                    body: Some(Spool::new()?),
                    running: None,
                };
                exchange.write_all(&request)?;
                Ok(Box::new(exchange))
            }
            Self::Ssh(session) => {
                let to = lock(&session).to.take();
                let mut to = to.ok_or_else(|| IoError::other("the connection was closed"))?;
                // The server may answer before it has read all, and both would wait.
                std::thread::spawn(move || drop(to.write_all(&request)));
                Ok(Box::new(Shared(session)))
            }
        }
    }
}

/// Use the settings of the repository in `dir` for what this thread does next.
pub fn use_settings_of(dir: &std::path::Path) {
    DIR.with(|d| *d.borrow_mut() = dir.to_path_buf());
}

// --- HTTP

struct Http(Arc<Site>);

pub struct Site {
    git: Git,
    /// As much of the list as says what the server can do.
    start_of_list: Mutex<Vec<u8>>,
    /// Where the repository turned out to be, and with which login.
    found: Mutex<Option<(String, Option<Login>)>>,
}

impl Http {
    fn new(dir: PathBuf) -> Self {
        Self(Arc::new(Site {
            git: Git::at(dir),
            start_of_list: Mutex::default(),
            found: Mutex::new(None),
        }))
    }
}

impl SmartSubtransport for Http {
    fn action(&self, url: &str, action: Service) -> GitResult<Stream> {
        let (name, listing) = match action {
            Service::UploadPackLs => ("git-upload-pack", true),
            Service::UploadPack => ("git-upload-pack", false),
            Service::ReceivePackLs => ("git-receive-pack", true),
            Service::ReceivePack => ("git-receive-pack", false),
        };
        if listing {
            let answer = self.0.list(url, name)?;
            *lock(&self.0.start_of_list) = answer[..answer.len().min(START)].to_vec();
            LISTED.with(|l| *l.borrow_mut() = Some(Listed::Http(Arc::downgrade(&self.0))));
            return Ok(Box::new(std::io::Cursor::new(answer)));
        }
        Ok(Box::new(Exchange {
            site: self.0.clone(),
            url: url.to_string(),
            name,
            body: Some(Spool::new().map_err(|e| failed(e.to_string()))?),
            running: None,
        }))
    }

    fn close(&self) -> GitResult<()> {
        Ok(())
    }
}

/// More than any server needs to say what it can do.
const START: usize = 16 << 10;

/// Quote a value for a file of settings for curl.
fn quoted(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\n' => out += "\\n",
            '\r' => out += "\\r",
            c => out.push(c),
        }
    }
    out + "\""
}

impl Site {
    /// The curl for a request. What is secret goes to its standard input, not into its
    /// arguments, which others on the computer can see.
    fn start(&self, url: &str, login: Option<&Login>, more: &[(&str, &str)]) -> GitResult<Child> {
        let mut config = format!("url = {}\n", quoted(url));
        let mut set = |name: &str, value: &str| {
            config += &format!("{name} = {}\n", quoted(value));
        };
        if let Some(login) = login {
            set("user", &format!("{}:{}", login.user, login.password));
        }
        let setting = |name: &str| settings(&self.git, "http", url, name);
        let mut headers = Vec::new();
        for header in setting("extraHeader") {
            // An empty one means: forget those before.
            if header.is_empty() {
                headers.clear();
            } else {
                headers.push(header);
            }
        }
        for header in &headers {
            set("header", header);
        }
        for (ours, theirs) in [
            ("proxy", "proxy"),
            ("sslCAInfo", "cacert"),
            ("sslCAPath", "capath"),
            ("sslCert", "cert"),
            ("sslKey", "key"),
        ] {
            if let Some(value) = setting(ours).pop().filter(|v| !v.is_empty()) {
                let home = crate::sys::home().unwrap_or_default();
                let home = home.display();
                let value = match value.strip_prefix("~/") {
                    Some(rest) => format!("{home}/{rest}"),
                    None => value,
                };
                set(theirs, &value);
            }
        }
        for (name, value) in more {
            set(name, value);
        }
        let mut cmd = Command::new("curl");
        // Nothing of the user's own settings for curl, which could print more.
        cmd.args([
            "--disable",
            "--silent",
            "--show-error",
            "--fail",
            "--globoff",
        ])
        .args([
            "--connect-timeout",
            "20",
            "--speed-limit",
            "1",
            "--speed-time",
            "120",
        ])
        .args([
            "--user-agent",
            concat!("git/fit-", env!("CARGO_PKG_VERSION")),
        ])
        .args(["--config", "-"]);
        // Never go on without encryption, where a login could be read.
        let secure = url.starts_with("https://");
        let allowed = if secure { "=https" } else { "=http,https" };
        cmd.args(["--proto", allowed, "--proto-redir", allowed]);
        let off = |v: String| crate::rules::parse_bool(&v) == Some(false);
        if std::env::var_os("GIT_SSL_NO_VERIFY").is_some()
            || setting("sslVerify").pop().is_some_and(off)
        {
            cmd.arg("--insecure");
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| failed(format!("could not run curl: {e}")))?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        // If curl exits early, its status tells more than this error would.
        let _ = stdin.write_all(config.as_bytes());
        Ok(child)
    }

    /// Ask what a repository has, signing in if that is needed.
    fn list(&self, url: &str, name: &str) -> GitResult<Vec<u8>> {
        let bad = || failed(format!("'{url}' is not a URL"));
        let at = Address::parse(url).ok_or_else(bad)?;
        let base = at.plain().trim_end_matches('/').to_string();
        let asked = format!("{base}/info/refs?service={name}");
        let mut logins = logins(&self.git, &at);
        let mut login: Option<Login> = None;
        let mut tries = Tries::new(std::time::Duration::from_secs(1));
        loop {
            // At the end of what it prints: where redirections led, and the status.
            let out = self
                .start(
                    &asked,
                    login.as_ref(),
                    &[
                        ("location", ""),
                        ("write-out", "\n%{url_effective}\n%{http_code}"),
                    ],
                )?
                .wait_with_output()
                .map_err(|e| failed(e.to_string()))?;
            let mut body = out.stdout;
            let mut last_line = || {
                let split = body.iter().rposition(|b| *b == b'\n').unwrap_or(0);
                let line = String::from_utf8_lossy(&body[split..]).trim().to_string();
                body.truncate(split);
                line
            };
            let (status, last) = (last_line(), last_line());
            if status == "401" {
                if let Some(old) = &login {
                    old.worked(&at, false);
                }
                login = Some(logins.next().ok_or_else(|| {
                    failed(format!(
                        "{} wants a sign-in, and none is known or worked: set GH_TOKEN for GitHub, \
                         or configure credential.helper",
                        at.host
                    ))
                })?);
                continue;
            }
            if reach::never_sent(out.status) && tries.reach_again(&at.host) {
                continue;
            }
            if !out.status.success() {
                let why = if status == "404" {
                    format!("{} is not there, or needs another sign-in", at.plain())
                } else {
                    text(&out.stderr)
                };
                return Err(failed(why));
            }
            if let Some(login) = &login {
                login.worked(&at, true);
            }
            let end = format!("/info/refs?service={name}");
            let real = last.strip_suffix(&end).unwrap_or(&base).to_string();
            // The login is for the host it was looked up for, and no other.
            let host = |url: &str| Address::parse(url).map(|a| (a.protocol, a.host));
            let same = host(&real) == host(&base);
            let known = (real, login.filter(|_| same));
            *lock(&self.found) = Some(known);
            return Ok(body);
        }
    }
}

/// A file for what is to be sent, which can be big. It is removed at the end.
struct Spool {
    file: File,
    path: PathBuf,
}

impl Spool {
    fn new() -> std::io::Result<Self> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("fit-send-{}-{n}", std::process::id()));
        let file =
            crate::sys::private(OpenOptions::new().write(true).create_new(true)).open(&path)?;
        Ok(Self { file, path })
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// One request: all of it is written before the first byte of the answer is read.
struct Exchange {
    site: Arc<Site>,
    url: String,
    name: &'static str,
    body: Option<Spool>,
    running: Option<(Child, ChildStdout, Spool)>,
}

impl Write for Exchange {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        match &mut self.body {
            Some(body) => body.file.write(data),
            None => Err(IoError::other("the request was sent already")),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Read for Exchange {
    fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
        if let Some(body) = self.body.take() {
            let found = lock(&self.site.found);
            let (base, login) = match &*found {
                Some((base, login)) => (base.clone(), login.clone()),
                None => (self.url.clone(), None),
            };
            drop(found);
            let kind = |what: &str| format!("application/x-{}-{what}", self.name);
            let mut child = self
                .site
                .start(
                    &format!("{base}/{}", self.name),
                    login.as_ref(),
                    &[
                        ("header", &format!("Content-Type: {}", kind("request"))),
                        ("header", &format!("Accept: {}", kind("result"))),
                        // Do not wait for a permission to send.
                        ("header", "Expect:"),
                        ("data-binary", &format!("@{}", body.path.display())),
                    ],
                )
                .map_err(IoError::other)?;
            let answer = child.stdout.take().expect("stdout is piped");
            self.running = Some((child, answer, body));
        }
        let Some((child, answer, _)) = &mut self.running else {
            return Ok(0);
        };
        let n = answer.read(data)?;
        if n == 0 && !data.is_empty() {
            let status = child.wait()?;
            let mut why = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                stderr.read_to_string(&mut why)?;
            }
            self.running = None;
            if !status.success() {
                return Err(IoError::other(why.trim_end().to_string()));
            }
        }
        Ok(n)
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        if let Some((mut child, answer, _)) = self.running.take() {
            // It ends when nobody reads any more.
            drop(answer);
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// --- ssh

struct Ssh {
    git: Git,
}

/// What to call: the arguments that name the server, and the path there.
fn ssh_target(url: &str) -> Option<(Vec<String>, String)> {
    let (site, path) = match url.split_once("://") {
        Some((_, rest)) => {
            let (site, path) = rest.split_once('/')?;
            // `/~me/x` is in the home of a user, and all else starts at the root.
            let path = if path.starts_with('~') {
                path.to_string()
            } else {
                format!("/{path}")
            };
            (site.to_string(), path)
        }
        None => {
            // `[::1]:path` has colons that do not end the host.
            let end = url.find(']').unwrap_or(0);
            let split = end + url[end..].find(':')?;
            (url[..split].to_string(), url[split + 1..].to_string())
        }
    };
    let (user, host) = match site.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, site.as_str()),
    };
    let (host, port) = match host.strip_prefix('[') {
        Some(rest) => {
            let (host, after) = rest.split_once(']')?;
            (host, after.strip_prefix(':'))
        }
        None => match host.split_once(':') {
            Some((host, port)) if url.contains("://") => (host, Some(port)),
            _ => (host, None),
        },
    };
    let user = user.map(|u| u.split(':').next().unwrap_or(u));
    // They would be options, which can run any command.
    let odd = |word: &str| word.is_empty() || word.starts_with('-');
    if odd(host) || user.is_some_and(odd) || path.starts_with('-') {
        return None;
    }
    let mut args = Vec::new();
    if let Some(port) = port.filter(|p| !p.is_empty()) {
        port.parse::<u16>().ok()?;
        args.extend(["-p".to_string(), port.to_string()]);
    }
    args.push(match user {
        Some(user) => format!("{user}@{host}"),
        None => host.to_string(),
    });
    Some((args, path))
}

impl Ssh {
    fn new(dir: PathBuf) -> Self {
        Self { git: Git::at(dir) }
    }

    fn command(&self) -> std::io::Result<Command> {
        let own = std::env::var("GIT_SSH_COMMAND")
            .ok()
            .or_else(|| self.git.config("core.sshCommand").ok().flatten());
        if let Some(own) = own {
            // It can have arguments, quoted for a shell.
            let mut cmd = crate::sys::sh()?;
            cmd.args(["-c", &format!("{own} \"$@\""), "ssh"]);
            return Ok(cmd);
        }
        if let Some(program) = std::env::var_os("GIT_SSH") {
            return Ok(Command::new(program));
        }
        let mut cmd = Command::new("ssh");
        // Nobody is there to give a passphrase, or to say whether a new host is right.
        cmd.arg("-oBatchMode=yes");
        Ok(cmd)
    }
}

impl SmartSubtransport for Ssh {
    fn action(&self, url: &str, action: Service) -> GitResult<Stream> {
        let name = match action {
            Service::UploadPackLs | Service::UploadPack => "git-upload-pack",
            Service::ReceivePackLs | Service::ReceivePack => "git-receive-pack",
        };
        let (args, path) =
            ssh_target(url).ok_or_else(|| failed(format!("'{url}' is not a usable address")))?;
        let mut child = self
            .command()
            .map_err(|e| failed(e.to_string()))?
            .args(args)
            .arg(format!("{name} '{}'", path.replace('\'', "'\\''")))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| failed(format!("could not run ssh: {e}")))?;
        // Read all along, as it would block if nobody did.
        let mut stderr = child.stderr.take().expect("stderr is piped");
        let said = std::thread::spawn(move || {
            let mut all = Vec::new();
            let _ = stderr.read_to_end(&mut all);
            all
        });
        let session = Arc::new(Mutex::new(Session {
            to: child.stdin.take(),
            from: child.stdout.take().expect("stdout is piped"),
            child,
            said: Some(said),
            start: Vec::new(),
        }));
        LISTED.with(|l| *l.borrow_mut() = Some(Listed::Ssh(Arc::downgrade(&session))));
        Ok(Box::new(Shared(session)))
    }

    fn close(&self) -> GitResult<()> {
        Ok(())
    }
}

pub struct Session {
    child: Child,
    /// `None` once `ask` has sent all that there is to send.
    to: Option<ChildStdin>,
    from: ChildStdout,
    said: Option<std::thread::JoinHandle<Vec<u8>>>,
    /// The first of what the server sent, which says what it can do.
    start: Vec<u8>,
}

/// The same session for libgit2 and for `ask`.
struct Shared(Arc<Mutex<Session>>);

impl Write for Shared {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        // libgit2 says goodbye at the end, which nobody waits for after `ask`.
        lock(&self.0)
            .to
            .as_mut()
            .map_or(Ok(data.len()), |to| to.write(data))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        lock(&self.0).to.as_mut().map_or(Ok(()), Write::flush)
    }
}

impl Read for Shared {
    fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
        lock(&self.0).read(data)
    }
}

impl Read for Session {
    fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
        let n = self.from.read(data)?;
        let more = n.min(START - self.start.len());
        self.start.extend_from_slice(&data[..more]);
        if n == 0 && !data.is_empty() && self.start.is_empty() {
            // Not a word: ssh itself or the server says why on the side.
            self.to = None;
            let _ = self.child.wait();
            let said = self.said.take().and_then(|s| s.join().ok());
            return Err(IoError::other(text(&said.unwrap_or_default())));
        }
        Ok(n)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Closing its input ends it.
        self.to = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::ssh_target;

    #[test]
    fn addresses_for_ssh_are_understood() {
        let target = |url: &str| ssh_target(url).map(|(args, path)| (args.join(" "), path));
        for (url, args, path) in [
            ("git@h.org:o/n.git", "git@h.org", "o/n.git"),
            ("h:/abs/n", "h", "/abs/n"),
            ("ssh://git@h.org:22/o/n", "-p 22 git@h.org", "/o/n"),
            ("ssh://h/~me/n", "h", "~me/n"),
            ("ssh://[::1]:22/n", "-p 22 ::1", "/n"),
            ("me@[::1]:n", "me@::1", "n"),
        ] {
            assert_eq!(target(url), Some((args.into(), path.into())), "{url}");
        }
        // These would be options for ssh, and could run a command here.
        for url in [
            "ssh://-oProxyCommand=x/n",
            "-oProxyCommand=x:n",
            "ssh://-x@h/n",
            "h:-x",
            "ssh://h:-1/n",
            "ssh://h",
        ] {
            assert_eq!(target(url), None, "{url}");
        }
    }
}
