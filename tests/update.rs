//! `fit update`, with a stand-in for GitHub.

#![cfg(unix)] // the stand-in for curl is a script

use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn write(dir: &Path, file: &str, text: &str) {
    fs::write(dir.join(file), text).unwrap();
}

/// Held by each test from start to end. Linux refuses to run a file that anyone
/// has open for writing. A process started by one test briefly inherits the files
/// that another is writing, so its copy of fit could be "busy" when it is run.
fn one_at_a_time() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    // A test that failed is no reason for the others to fail.
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}

/// A copy of fit in `bin`, and a `curl` that finds release `version`, whose
/// binary is a script.
fn release(dir: &Path, version: &str, good_checksum: bool) {
    let script = r#"#!/bin/sh
set -eu
here=$(dirname "$0")/..
out=
head=
while [ $# -gt 0 ]; do
    case "$1" in
        -o) out=$2; shift ;;
        -I) head=1 ;;
        https://*) url=$1 ;;
    esac
    shift
done
if [ -n "$head" ]; then
    printf 'https://github.com/akacolf/fit/releases/tag/vVERSION'
    exit
fi
name=$(basename "${url%.sha256}" .tar.gz)
mkdir -p "$here/$name"
printf '#!/bin/sh\necho fit VERSION\n' > "$here/$name/fit"
chmod 755 "$here/$name/fit"
[ -e "$here/$name.tar.gz" ] || tar -czf "$here/$name.tar.gz" -C "$here" "$name"
case "$url" in
    *.sha256) (cd "$here" && shasum -a 256 "$name.tar.gz" | sed 's/^/BAD/') > "$out" ;;
    *) cp "$here/$name.tar.gz" "$out" ;;
esac
"#;
    let bad = if good_checksum { "" } else { "0" };
    let script = script.replace("VERSION", version).replace("BAD", bad);
    fs::create_dir_all(dir.join("shim")).unwrap();
    fs::create_dir_all(dir.join("bin")).unwrap();
    write(dir, "shim/curl", &script);
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(dir.join("shim/curl"), mode).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_fit"), dir.join("bin/fit")).unwrap();
}

fn update(dir: &Path, args: &[&str]) -> (i32, Value) {
    let path = std::env::var("PATH").unwrap();
    let out = Command::new(dir.join("bin/fit"))
        .args(["--json", "update"])
        .args(args)
        .current_dir(dir)
        .env("PATH", format!("{}:{path}", dir.join("shim").display()))
        .output()
        .unwrap();
    let json = serde_json::from_slice(&out.stdout).unwrap();
    (out.status.code().unwrap(), json)
}

fn version_of(dir: &Path) -> String {
    let out = Command::new(dir.join("bin/fit")).arg("--version").output();
    String::from_utf8(out.unwrap().stdout)
        .unwrap()
        .trim()
        .into()
}

#[test]
fn update_replaces_the_binary() {
    // Not in a repository.
    let _turn = one_at_a_time();
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let old = concat!("fit ", env!("CARGO_PKG_VERSION"));
    release(dir, "99.0.0", true);

    let (code, json) = update(dir, &["--check"]);
    assert_eq!((code, &json["update_available"]), (0, &true.into()));
    assert_eq!(json["latest"], "99.0.0");
    assert_eq!(version_of(dir), old);

    let (code, json) = update(dir, &[]);
    assert_eq!((code, &json["updated"]), (0, &true.into()), "{json}");
    assert_eq!(version_of(dir), "fit 99.0.0");
}

#[test]
fn update_leaves_a_working_fit_alone() {
    let _turn = one_at_a_time();
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let old = concat!("fit ", env!("CARGO_PKG_VERSION"));

    release(dir, "0.0.1", true);
    let (code, json) = update(dir, &[]);
    assert_eq!((code, &json["updated"]), (0, &false.into()), "{json}");

    release(dir, "99.0.0", false);
    let (code, json) = update(dir, &[]);
    assert_eq!((code, &json["error"]["code"]), (1, &"update_failed".into()));
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("checksum")
    );

    write(
        dir,
        ".crates.toml",
        "[v1]\n\"fit-vcs 0.3.0 (git+x)\" = [\"fit\"]\n",
    );
    let (code, json) = update(dir, &[]);
    assert_eq!(code, 1);
    assert_eq!(json["error"]["code"], "installed_by_cargo");
    assert_eq!(version_of(dir), old);
}

/// Run a command that says when there is a newer fit. Returns what it wrote to stderr.
fn noticing(dir: &Path, args: &[&str], vars: &[(&str, &str)]) -> String {
    let path = std::env::var("PATH").unwrap();
    let out = Command::new(dir.join("bin/fit"))
        .args(args)
        .current_dir(dir)
        .env("PATH", format!("{}:{path}", dir.join("shim").display()))
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .env("GIT_CONFIG_GLOBAL", dir.join("gitconfig"))
        .env_remove("FIT_NO_UPDATE_NOTICE")
        .env_remove("CI")
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stderr).unwrap()
}

fn known(dir: &Path) -> Value {
    let bytes = fs::read(dir.join("cache/fit/update.json")).unwrap_or_default();
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn write_known(dir: &Path, looked: u64, said: u64, latest: &str) {
    fs::create_dir_all(dir.join("cache/fit")).unwrap();
    let json = serde_json::json!({ "looked_unix": looked, "said_unix": said, "latest": latest });
    write(dir, "cache/fit/update.json", &json.to_string());
}

fn now() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.unwrap().as_secs()
}

#[test]
fn a_newer_version_is_announced_once_a_day() {
    let _turn = one_at_a_time();
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    release(dir, "99.0.0", true);

    // The first command only looks, without waiting for the answer.
    assert_eq!(noticing(dir, &["guide"], &[]), "");
    let start = Instant::now();
    while known(dir)["latest"] != "99.0.0" {
        assert!(start.elapsed() < Duration::from_secs(20), "{}", known(dir));
        std::thread::sleep(Duration::from_millis(20));
    }
    // Not where a program reads along, and that does not use it up.
    assert_eq!(noticing(dir, &["--json", "guide"], &[]), "");
    let said = noticing(dir, &["guide"], &[]);
    let words = "Run \"fit update\" to update fit to the latest version.";
    assert!(said.contains("fit 99.0.0 is available"), "{said}");
    assert!(said.contains(words), "{said}");
    assert_eq!(noticing(dir, &["guide"], &[]), "");

    write_known(dir, now(), now() - 90_000, "99.0.0");
    assert!(noticing(dir, &["guide"], &[]).contains(words));
    // Someone has updated since.
    write_known(dir, now(), 0, env!("CARGO_PKG_VERSION"));
    assert_eq!(noticing(dir, &["guide"], &[]), "");
}

#[test]
fn the_notice_can_be_turned_off_and_names_the_right_command() {
    let _turn = one_at_a_time();
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    release(dir, "99.0.0", true);

    for var in ["CI", "FIT_NO_UPDATE_NOTICE"] {
        assert_eq!(noticing(dir, &["guide"], &[(var, "1")]), "");
    }
    let setting = "fit.updateNotice";
    noticing(
        dir,
        &["config", "--global", setting, "false"],
        &[("CI", "1")],
    );
    assert_eq!(noticing(dir, &["guide"], &[]), "");
    assert!(!dir.join("cache").exists(), "it looked");

    noticing(
        dir,
        &["config", "--global", "--unset", setting],
        &[("CI", "1")],
    );
    write(
        dir,
        ".crates.toml",
        "\"fit-vcs 0.3.0 (git+x)\" = [\"fit\"]\n",
    );
    write_known(dir, now(), 0, "99.0.0");
    let said = noticing(dir, &["guide"], &[]);
    assert!(said.contains("Run \"cargo install --git"), "{said}");

    write(
        dir,
        ".crates.toml",
        "\"fit-vcs 0.3.0 (registry+https://github.com/rust-lang/crates.io-index)\" = [\"fit\"]\n",
    );
    write_known(dir, now(), 0, "99.0.0");
    let said = noticing(dir, &["guide"], &[]);
    let command = "Run \"cargo install --locked fit-vcs --version 99.0.0\"";
    assert!(said.contains(command), "{said}");
}
