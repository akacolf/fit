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

#[cfg(unix)]
const INSTALL: &str = include_str!("../install.sh");
#[cfg(windows)]
const INSTALL: &str = include_str!("../install.ps1");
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
    let exe = crate::sys::canonicalize(std::env::current_exe()?)?;
    let dir = exe.parent().ok_or_else(|| failed("fit has no directory"))?;
    if let Some((manager, command)) = managed(&exe, &latest) {
        let code = match manager {
            "cargo" => "installed_by_cargo",
            _ => "installed_by_package_manager",
        };
        return Err(Error::new(
            code,
            format!("{manager} installed this fit; to update it, run: {command}"),
        )
        .with(json!({ "command": command, "latest": latest })));
    }
    if exe.file_name() != Some(OsStr::new(NAME)) {
        return Err(failed(format!(
            "{} is not named {NAME}, so the update would not replace it",
            exe.display()
        )));
    }
    let out = installer()?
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

/// Who installed this fit, if not our own script, and what to run to get a version from there.
/// They would not know if we replaced it ourselves.
fn managed(exe: &Path, latest: &str) -> Option<(&'static str, String)> {
    let within = |name: &str| {
        exe.components()
            .any(|part| part.as_os_str().eq_ignore_ascii_case(name))
    };
    if within("Cellar") {
        // The full name, as others may have a fit too.
        return Some(("Homebrew", "brew upgrade akacolf/fit/fit".into()));
    }
    if within("WinGet") {
        return Some(("winget", "winget upgrade akacolf.fit".into()));
    }
    if within("scoop") && within("apps") {
        return Some(("Scoop", "scoop update fit".into()));
    }
    if exe == Path::new("/usr/bin/fit") {
        let files = format!("{REPO}/releases/download/v{latest}");
        let arm = cfg!(target_arch = "aarch64");
        if Path::new("/var/lib/dpkg/info/fit-vcs.list").exists() {
            let file = format!(
                "fit-vcs_{latest}_{}.deb",
                if arm { "arm64" } else { "amd64" }
            );
            let get = format!("curl -fsSL -o /tmp/{file} {files}/{file}");
            return Some(("apt", format!("{get} && sudo apt install /tmp/{file}")));
        }
        let arch = if arm { "aarch64" } else { "x86_64" };
        let command = format!("sudo dnf install {files}/fit-vcs-{latest}-1.{arch}.rpm");
        return Some(("dnf", command));
    }
    let command = match installed_by_cargo(exe.parent()?)? {
        Source::Registry => format!("cargo install --locked fit-vcs --version {latest}"),
        Source::Repository => format!("cargo install --git {REPO} --tag v{latest} fit-vcs"),
    };
    Some(("cargo", command))
}

#[cfg(unix)]
const NAME: &str = "fit";
#[cfg(windows)]
const NAME: &str = "fit.exe";

#[cfg(unix)]
fn installer() -> Result<Command> {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", INSTALL]);
    Ok(cmd)
}

#[cfg(windows)]
fn installer() -> Result<Command> {
    use std::io::{Seek, Write};
    // As text for -Command it would have to be quoted. PowerShell reads it from here instead.
    let path = std::env::temp_dir().join(format!("fit-update-{}.ps1", std::process::id()));
    let mut script = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)?;
    // It goes away as soon as nobody reads it any more.
    std::fs::remove_file(&path)?;
    script.write_all(INSTALL.as_bytes())?;
    script.rewind()?;
    let mut cmd = Command::new("powershell.exe");
    let run = "$ErrorActionPreference = 'Stop'; [Console]::In.ReadToEnd() | Invoke-Expression";
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
    ])
    .args(["-Command", run])
    .stdin(script);
    Ok(cmd)
}

/// What to run to get this version.
pub fn command(latest: &str) -> String {
    let exe = std::env::current_exe().and_then(crate::sys::canonicalize);
    let managed = exe.ok().and_then(|exe| managed(&exe, latest));
    managed.map_or("fit update".into(), |(_, command)| command)
}

fn failed(message: impl Into<String>) -> Error {
    Error::new("update_failed", message)
}

const NOWHERE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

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
            NOWHERE,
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

/// Where cargo got fit from.
enum Source {
    /// crates.io
    Registry,
    Repository,
}

/// Cargo keeps a list of what it installed next to its `bin` directory, with lines such as
/// `"fit-vcs 0.17.1 (registry+https://github.com/rust-lang/crates.io-index)" = ["fit"]`.
fn installed_by_cargo(dir: &Path) -> Option<Source> {
    let list = fs::read_to_string(dir.parent()?.join(".crates.toml")).ok()?;
    let ours = list.lines().find(|line| line.starts_with("\"fit-vcs "))?;
    Some(match ours.contains("(registry+") {
        true => Source::Registry,
        false => Source::Repository,
    })
}

#[cfg(test)]
mod tests {
    use super::{is_newer, managed};
    use std::path::Path;

    #[test]
    fn a_package_manager_is_known_by_where_it_puts_files() {
        for (exe, manager) in [
            ("/opt/homebrew/Cellar/fit/0.14.0/bin/fit", Some("Homebrew")),
            (
                "/home/linuxbrew/.linuxbrew/Cellar/fit/0.14.0/bin/fit",
                Some("Homebrew"),
            ),
            (
                "/u/AppData/Local/Microsoft/WinGet/Packages/akacolf.fit_x/fit.exe",
                Some("winget"),
            ),
            ("/u/scoop/apps/fit/0.14.0/fit.exe", Some("Scoop")),
            ("/u/.local/bin/fit", None),
            ("/usr/local/bin/fit", None),
        ] {
            let found = managed(Path::new(exe), "0.15.0").map(|(manager, _)| manager);
            assert_eq!(found, manager, "{exe}");
        }
    }

    #[test]
    fn versions_are_compared_by_number() {
        assert_eq!(is_newer("0.10.0", "0.9.9"), Some(true));
        assert_eq!(is_newer("0.3.0", "0.3.0"), Some(false));
        assert_eq!(is_newer("0.3.0", "0.4.0"), Some(false));
        assert_eq!(is_newer("0.4.0", "0.4.0-dev"), Some(true));
        assert_eq!(is_newer("latest", "0.4.0"), None);
    }
}
