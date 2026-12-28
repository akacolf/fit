//! Signing in to a server, with the passwords that git's credential helpers keep.

use crate::git::Git;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone)]
pub struct Login {
    pub user: String,
    pub password: String,
    /// The helper it came from, if any, which wants to know if it was right.
    helper: Option<String>,
}

/// The parts of a URL such as `https://user:password@host:1/path`.
pub struct Address {
    pub protocol: String,
    pub user: Option<String>,
    password: Option<String>,
    /// With the port.
    pub host: String,
    pub path: String,
}

impl Address {
    pub fn parse(url: &str) -> Option<Self> {
        let (protocol, rest) = url.split_once("://")?;
        let (site, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (login, host) = match site.rsplit_once('@') {
            Some((login, host)) => (Some(login), host),
            None => (None, site),
        };
        let (user, password) = match login.map(|l| l.split_once(':').unwrap_or((l, ""))) {
            Some((user, password)) => (Some(decoded(user)), Some(decoded(password))),
            None => (None, None),
        };
        Some(Self {
            protocol: protocol.to_lowercase(),
            user: user.filter(|u| !u.is_empty()),
            password: password.filter(|p| !p.is_empty()),
            host: host.to_string(),
            path: path.to_string(),
        })
    }

    /// The URL without a login, which must not end up in the arguments of a program.
    pub fn plain(&self) -> String {
        format!("{}://{}/{}", self.protocol, self.host, self.path)
    }
}

/// Undo the encoding of special characters as in `%40`.
fn decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%')
            .then(|| text.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(hex.unwrap_or(bytes[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Everything to try for this address, the most specific first. Each is only looked up
/// when the ones before did not work.
pub fn logins<'a>(git: &'a Git, at: &'a Address) -> impl Iterator<Item = Login> + 'a {
    let given = at.password.as_ref().map(|password| Login {
        user: at.user.clone().unwrap_or_default(),
        password: password.clone(),
        helper: None,
    });
    let from_helpers = helpers(git, at).into_iter().filter_map(|h| ask(&h, at));
    let from_github = std::iter::once_with(|| {
        let token = crate::github::own_token(&at.host)?;
        Some(Login {
            user: "x-access-token".into(),
            password: token,
            helper: None,
        })
    });
    let secure = at.protocol == "https";
    given
        .into_iter()
        .chain(from_helpers)
        .chain(from_github.flatten().filter(move |_| secure))
}

/// The configured helpers. An empty one means: forget those before.
fn helpers(git: &Git, at: &Address) -> Vec<String> {
    let mut all = Vec::new();
    for value in settings(git, "credential", &at.plain(), "helper") {
        if value.is_empty() {
            all.clear();
        } else if !all.contains(&value) {
            all.push(value);
        }
    }
    if all.is_empty() && cfg!(target_os = "macos") {
        // What Apple's git is set up with, in a file that only it reads.
        all.push("osxkeychain".into());
    }
    all
}

/// All values of a setting such as `http.sslCAInfo`, also from `http.<url>.sslCAInfo` if
/// that is about `url`. The more specific ones come last.
pub fn settings(git: &Git, section: &str, url: &str, name: &str) -> Vec<String> {
    let name = name.to_lowercase();
    let found = git.with(|r| {
        let mut all: Vec<(usize, String)> = Vec::new();
        r.config()?.snapshot()?.entries(None)?.for_each(|entry| {
            let key = String::from_utf8_lossy(entry.name_bytes()).into_owned();
            let value = String::from_utf8_lossy(entry.value_bytes()).into_owned();
            let Some(rest) = key.strip_prefix(section).and_then(|r| r.strip_prefix('.')) else {
                return;
            };
            if rest == name {
                all.push((0, value));
            } else if let Some(about) = rest.strip_suffix(&name).and_then(|r| r.strip_suffix('.'))
                && covers(about, url)
            {
                all.push((about.len(), value));
            }
        })?;
        Ok(all)
    });
    let mut all = found.unwrap_or_default();
    all.sort_by_key(|(length, _)| *length);
    all.into_iter().map(|(_, value)| value).collect()
}

/// Whether settings for `about`, such as `https://host/dir`, are for this URL.
fn covers(about: &str, url: &str) -> bool {
    let (Some(about), Some(url)) = (Address::parse(about), Address::parse(url)) else {
        return false;
    };
    let dir = about.path.trim_end_matches('/');
    let below = url.path.strip_prefix(dir);
    about.protocol == url.protocol
        && about.host.eq_ignore_ascii_case(&url.host)
        && below.is_some_and(|rest| dir.is_empty() || rest.is_empty() || rest.starts_with('/'))
}

/// Where helpers are that come with a git, if one happens to be installed.
fn find(name: &str) -> Option<PathBuf> {
    let file = format!("git-credential-{name}{}", crate::sys::EXE);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let known = [
        "/Library/Developer/CommandLineTools/usr/libexec/git-core",
        "/Applications/Xcode.app/Contents/Developer/usr/libexec/git-core",
        "/opt/homebrew/opt/git/libexec/git-core",
        "/usr/local/opt/git/libexec/git-core",
        "/usr/lib/git-core",
        "/usr/libexec/git-core",
        r"C:\Program Files\Git\mingw64\bin",
        r"C:\Program Files\Git\clangarm64\bin",
        r"C:\Program Files\Git\mingw64\libexec\git-core",
    ];
    std::env::split_paths(&path)
        .chain(known.iter().map(PathBuf::from))
        .map(|dir| dir.join(&file))
        .find(|file| file.is_file())
}

fn command(helper: &str, action: &str) -> Option<Command> {
    let mut cmd = if let Some(script) = helper.strip_prefix('!') {
        let mut cmd = crate::sys::sh().ok()?;
        cmd.args(["-c", &format!("{script} {action}")]);
        cmd
    } else if Path::new(helper.split(' ').next()?).is_absolute() {
        let mut cmd = crate::sys::sh().ok()?;
        cmd.args(["-c", &format!("{helper} {action}")]);
        cmd
    } else {
        // It can have options, as in `cache --timeout 60`.
        let mut words = helper.split_whitespace();
        let mut cmd = Command::new(find(words.next()?)?);
        cmd.args(words).arg(action);
        cmd
    };
    // Nobody is there to answer.
    cmd.env("GCM_INTERACTIVE", "never")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS")
        .stderr(Stdio::null());
    Some(cmd)
}

fn tell(helper: &str, action: &str, at: &Address, login: Option<&Login>) -> Option<String> {
    let mut text = format!("protocol={}\nhost={}\n", at.protocol, at.host);
    let user = login.map(|l| &l.user).or(at.user.as_ref());
    if let Some(user) = user {
        text += &format!("username={user}\n");
    }
    if let Some(login) = login {
        text += &format!("password={}\n", login.password);
    }
    // A line break in a URL could pass for another host.
    let clean = |s: &String| !s.contains(['\n', '\0']);
    if !clean(&at.host) || !user.is_none_or(clean) {
        return None;
    }
    let mut child = command(helper, action)?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let _ = child.stdin.take()?.write_all((text + "\n").as_bytes());
    let out = child.wait_with_output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn ask(helper: &str, at: &Address) -> Option<Login> {
    let answer = tell(helper, "get", at, None)?;
    let value = |key: &str| {
        let mut lines = answer.lines().filter_map(|l| l.split_once('='));
        lines.find(|(k, _)| *k == key).map(|(_, v)| v.to_string())
    };
    Some(Login {
        user: value("username").or(at.user.clone())?,
        password: value("password").filter(|p| !p.is_empty())?,
        helper: Some(helper.to_string()),
    })
}

impl Login {
    /// Tell the helper that the server took it, or did not.
    pub fn worked(&self, at: &Address, yes: bool) {
        if let Some(helper) = &self.helper {
            tell(helper, if yes { "store" } else { "erase" }, at, Some(self));
        }
    }
}

/// The password that git would use for a host.
pub fn password(git: &Git, host: &str) -> Option<String> {
    let at = Address::parse(&format!("https://{host}/"))?;
    let mut found = helpers(git, &at).into_iter().filter_map(|h| ask(&h, &at));
    found.next().map(|login| login.password)
}

#[cfg(test)]
mod tests {
    use super::{Address, covers};

    #[test]
    fn addresses_are_taken_apart() {
        let parse = |url| Address::parse(url).unwrap_or_else(|| panic!("{url}"));
        let at = parse("HTTPS://me:p%40ss@h.org:81/o/n.git");
        assert_eq!((&*at.protocol, &*at.host), ("https", "h.org:81"));
        assert_eq!(at.user.as_deref(), Some("me"));
        assert_eq!(at.password.as_deref(), Some("p@ss"));
        assert_eq!(at.plain(), "https://h.org:81/o/n.git");
        assert_eq!(parse("https://h").plain(), "https://h/");
        assert!(Address::parse("git@h:o/n").is_none());
    }

    #[test]
    fn settings_for_a_url_are_only_for_what_is_below_it() {
        let url = "https://h.org/team/n.git";
        for about in ["https://h.org", "https://H.org/", "https://h.org/team/"] {
            assert!(covers(about, url), "{about}");
        }
        for about in ["http://h.org", "https://h.or", "https://h.org/te", "h.org"] {
            assert!(!covers(about, url), "{about}");
        }
    }
}
