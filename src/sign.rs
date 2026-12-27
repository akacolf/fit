//! Signing commits and tags with the program that git is configured to use.

use crate::error::{Error, Result};
use crate::git::text;
use crate::store::{Config, Repository};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Whether `commit.gpgsign` or `tag.gpgsign` is on.
pub fn wanted(repo: &Repository, key: &str) -> bool {
    repo.config().and_then(|c| c.get_bool(key)).unwrap_or(false)
}

/// Sign `content` as `who`, which is `Name <email>`.
pub fn sign(repo: &Repository, content: &[u8], who: &str) -> Result<String> {
    let config = repo.config()?;
    let get = |key: &str| config.get_string(key).ok().filter(|v| !v.is_empty());
    let format = get("gpg.format").unwrap_or_else(|| "openpgp".into());
    match format.as_str() {
        "ssh" => with_ssh(repo, &config, content),
        "openpgp" | "x509" => {
            let program = get(&format!("gpg.{format}.program"))
                .or_else(|| get("gpg.program").filter(|_| format == "openpgp"))
                .unwrap_or_else(|| if format == "x509" { "gpgsm" } else { "gpg" }.into());
            let key = get("user.signingkey").unwrap_or_else(|| who.to_string());
            let mut cmd = Command::new(program_path(&program));
            cmd.args(["--status-fd=2", "-bsau", &key]);
            let out = feed(cmd, content)?;
            // It can exit with 0 and still not have signed anything.
            if !text(&out.1).contains("[GNUPG:] SIG_CREATED ") {
                return Err(failed(&out.1));
            }
            Ok(String::from_utf8_lossy(&out.0).replace("\r\n", "\n"))
        }
        other => Err(Error::new(
            "signing_failed",
            format!("gpg.format is '{other}'; fit knows openpgp, x509 and ssh"),
        )),
    }
}

fn with_ssh(repo: &Repository, config: &Config, content: &[u8]) -> Result<String> {
    let get = |key: &str| config.get_string(key).ok().filter(|v| !v.is_empty());
    let key = match get("user.signingkey") {
        Some(key) => key,
        None => {
            let command = get("gpg.ssh.defaultKeyCommand").ok_or_else(|| {
                Error::new(
                    "signing_failed",
                    "to sign with ssh, set the key: fit config user.signingkey <file>",
                )
            })?;
            let out = Command::new("sh").args(["-c", &command]).output()?;
            let found = String::from_utf8_lossy(&out.stdout);
            let line = found.lines().find(|l| is_key(l));
            line.ok_or_else(|| failed(&out.stderr))?.to_string()
        }
    };
    let dir = Scratch::new(repo)?;
    let message = dir.0.join("message");
    fs::write(&message, content)?;
    let program = get("gpg.ssh.program").unwrap_or_else(|| "ssh-keygen".into());
    let mut cmd = Command::new(program_path(&program));
    cmd.args(["-Y", "sign", "-n", "git", "-f"]);
    if is_key(&key) {
        // Only the public half: the agent has the other.
        let file = dir.0.join("key.pub");
        fs::write(&file, key.trim_start_matches("key::"))?;
        cmd.arg(file).arg("-U");
    } else {
        cmd.arg(program_path(&key));
    }
    cmd.arg(&message);
    feed(cmd, b"")?;
    Ok(fs::read_to_string(dir.0.join("message.sig"))?)
}

fn is_key(text: &str) -> bool {
    text.starts_with("key::") || text.starts_with("ssh-") || text.starts_with("ecdsa-sha2-")
}

/// Settings that name a file can start with `~/`.
fn program_path(name: &str) -> PathBuf {
    match (name.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Path::new(&home).join(rest),
        _ => name.into(),
    }
}

/// A directory of our own that is removed again.
struct Scratch(PathBuf);

impl Scratch {
    fn new(repo: &Repository) -> Result<Self> {
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = repo
            .path()
            .join(format!("fit-sign-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn failed(stderr: &[u8]) -> Error {
    Error::new(
        "signing_failed",
        format!("could not sign: {}", text(stderr)),
    )
}

fn feed(mut cmd: Command, input: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| failed(format!("{}: {e}", cmd.get_program().display()).as_bytes()))?;
    let _ = child.stdin.take().expect("stdin is piped").write_all(input);
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(failed(&out.stderr));
    }
    Ok((out.stdout, out.stderr))
}
