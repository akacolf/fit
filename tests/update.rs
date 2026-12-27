//! `fit update`, with a stand-in for GitHub.

use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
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
