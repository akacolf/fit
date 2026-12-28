//! Replacing fit with the latest release.
//!
//! This runs the same script that people install fit with, which checks the
//! download and swaps the binary in one step.

use crate::commands::{Report, report};
use crate::error::{Error, Result};
use serde_json::json;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;

const INSTALL: &str = include_str!("../install.sh");
const REPO: &str = env!("CARGO_PKG_REPOSITORY");
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

pub fn update(check_only: bool) -> Result<Report> {
    let latest = latest()?;
    let available = is_newer(&latest, CURRENT)
        .ok_or_else(|| failed(format!("cannot compare version {latest} with {CURRENT}")))?;
    let mut facts = json!({
        "current": CURRENT,
        "latest": latest,
        "update_available": available,
        "updated": false,
    });
    if !available {
        return report(facts, format!("fit {CURRENT} is up to date"));
    }
    if check_only {
        let text = format!("fit {latest} is available, you have {CURRENT}; run: fit update");
        return report(facts, text);
    }

    // Behind a symbolic link, replace the real file.
    let exe = fs::canonicalize(std::env::current_exe()?)?;
    let dir = exe.parent().ok_or_else(|| failed("fit has no directory"))?;
    if installed_by_cargo(dir) {
        let command = with_cargo(&latest);
        return Err(Error::new(
            "installed_by_cargo",
            format!("cargo installed this fit; to update it, run: {command}"),
        )
        .with(json!({ "command": command, "latest": latest })));
    }
    if exe.file_name() != Some(OsStr::new("fit")) {
        return Err(failed(format!(
            "{} is not named fit, so the update would not replace it",
            exe.display()
        )));
    }
    let out = Command::new("sh")
        .args(["-c", INSTALL])
        .env("FIT_VERSION", &latest)
        .env("FIT_INSTALL_DIR", dir)
        // Whoever did not want agents to be taught does not want it now either.
        .env("FIT_AGENTS", "refresh")
        .output()?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(failed(why));
    }
    facts["updated"] = json!(true);
    facts["path"] = json!(exe);
    report(
        facts,
        format!(
            "updated fit {CURRENT} to {latest} at {}\n  what is new: {REPO}/releases/tag/v{latest}",
            exe.display()
        ),
    )
}

fn with_cargo(latest: &str) -> String {
    format!("cargo install --git {REPO} --tag v{latest} fit-vcs")
}

/// What to run to get this version.
pub fn command(latest: &str) -> String {
    let exe = std::env::current_exe().and_then(fs::canonicalize);
    match exe.as_deref().map(Path::parent) {
        Ok(Some(dir)) if installed_by_cargo(dir) => with_cargo(latest),
        _ => "fit update".into(),
    }
}

fn failed(message: impl Into<String>) -> Error {
    Error::new("update_failed", message)
}

/// The version that `releases/latest` redirects to.
pub fn latest() -> Result<String> {
    let page = format!("{REPO}/releases/latest");
    let out = Command::new("curl")
        .args(["--proto", "=https", "--tlsv1.2", "-fsSL", "--retry", "3"])
        .args([
            "--connect-timeout",
            "20",
            "--max-time",
            "60",
            "-I",
            "-o",
            "/dev/null",
        ])
        .args(["-w", "%{url_effective}", &page])
        .output()
        .map_err(|e| failed(format!("could not run curl: {e}")))?;
    let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        return Err(failed(format!(
            "could not look up the latest release: {why}"
        )));
    }
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    url.rsplit_once("/v")
        .map(|(_, version)| version.to_string())
        .filter(|version| parse(version).is_some())
        .ok_or_else(|| failed(format!("could not find the latest release at {url}")))
}

fn parse(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.').map(|n| n.parse().ok());
    let numbers = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(numbers)
}

pub fn is_newer(version: &str, than: &str) -> Option<bool> {
    // A pre-release such as 1.0.0-rc.1 comes before 1.0.0.
    let (number, pre) = match than.split_once('-') {
        Some((number, _)) => (number, true),
        None => (than, false),
    };
    let (new, old) = (parse(version)?, parse(number)?);
    Some(new > old || (new == old && pre))
}

/// Cargo keeps a list of what it installed next to its `bin` directory.
fn installed_by_cargo(dir: &Path) -> bool {
    dir.parent()
        .and_then(|root| fs::read_to_string(root.join(".crates.toml")).ok())
        .is_some_and(|list| list.contains("\"fit-vcs "))
}

#[cfg(test)]
mod tests {
    use super::is_newer;

    #[test]
    fn versions_are_compared_by_number() {
        assert_eq!(is_newer("0.10.0", "0.9.9"), Some(true));
        assert_eq!(is_newer("0.3.0", "0.3.0"), Some(false));
        assert_eq!(is_newer("0.3.0", "0.4.0"), Some(false));
        assert_eq!(is_newer("0.4.0", "0.4.0-dev"), Some(true));
        assert_eq!(is_newer("latest", "0.4.0"), None);
    }
}
