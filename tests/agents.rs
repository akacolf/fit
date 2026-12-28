//! `fit guide` and `fit agents`, with a home directory of their own.

mod os;

use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn command(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fit"));
    cmd.current_dir(home)
        .args(args)
        .env("HOME", home)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME");
    cmd
}

fn fit(home: &Path, args: &[&str]) -> Value {
    let out = command(home, args).arg("--json").output().unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
}

fn home_with(dirs: &[&str]) -> TempDir {
    let home = TempDir::new().unwrap();
    for dir in dirs {
        fs::create_dir_all(home.path().join(dir)).unwrap();
    }
    home
}

fn states(home: &Path) -> Vec<(String, String)> {
    let text = |v: &Value| v.as_str().unwrap().to_string();
    let list = fit(home, &["agents"]);
    let agents = list["agents"].as_array().unwrap();
    agents
        .iter()
        .map(|a| (text(&a["agent"]), text(&a["state"])))
        .collect()
}

#[test]
fn guide_works_anywhere() {
    let home = home_with(&[]);
    let handbook = command(home.path(), &["guide"]).output().unwrap();
    let handbook = String::from_utf8(handbook.stdout).unwrap();
    assert!(handbook.starts_with("# fit"), "{handbook}");

    let one = fit(home.path(), &["guide", "pr"]);
    let one = one["guide"].as_str().unwrap();
    assert!(one.contains("## fit pr merge"), "{one}");
    assert!(!one.contains("## fit land"), "{one}");

    let none = fit(home.path(), &["guide", "nonsense"]);
    assert_eq!(none["error"]["code"], "unknown_topic");
}

#[test]
fn agents_that_are_here_are_taught() {
    let home = home_with(&[".claude", ".codex", ".cursor", ".gemini/antigravity-cli"]);
    let home = home.path();
    assert!(states(home).iter().all(|(_, state)| state == "missing"));

    let added = fit(home, &["agents", "add"]);
    assert_eq!(added["ok"], true, "{added}");
    for dir in [".claude", ".agents", ".gemini/config"] {
        let dir = home.join(dir).join("skills/fit-vcs");
        let skill = fs::read_to_string(dir.join("SKILL.md")).unwrap();
        assert!(skill.starts_with("---\nname: fit-vcs\n"), "{skill}");
        let commands = fs::read_to_string(dir.join("references/commands.md")).unwrap();
        assert!(commands.contains("## fit land"), "{commands}");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    }
    // Nothing was made for agents that are not here.
    assert!(!home.join(".copilot").exists());
    // Codex would use git without the note.
    let note = fs::read_to_string(home.join(".codex/AGENTS.md")).unwrap();
    assert!(note.contains("fit guide"), "{note}");
    for file in [".claude/CLAUDE.md", ".gemini/GEMINI.md"] {
        assert!(!home.join(file).exists(), "{file}");
    }
    let known = states(home);
    assert!(known.iter().all(|(_, state)| state == "current"));
    assert!(known.iter().any(|(agent, _)| agent == "codex"));

    let again = fit(home, &["agents", "add"]);
    let agents = again["agents"].as_array().unwrap();
    assert!(agents.iter().all(|a| a["changed"] == false), "{again}");
}

#[test]
fn one_agent_can_be_named_and_live_elsewhere() {
    let home = home_with(&[".claude", ".codex", "elsewhere"]);
    let elsewhere = home.path().join("elsewhere");
    let out = command(home.path(), &["agents", "add", "claude"])
        .env("CLAUDE_CONFIG_DIR", &elsewhere)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(elsewhere.join("skills/fit-vcs/SKILL.md").exists());
    assert!(!home.path().join(".claude/skills").exists());
    assert!(!home.path().join(".agents").exists());

    let unknown = fit(home.path(), &["agents", "add", "emacs"]);
    assert_eq!(unknown["error"]["code"], "unknown_agent");
}

#[test]
fn without_agents_the_next_one_will_know() {
    let home = home_with(&[]);
    assert_eq!(states(home.path()), []);
    fit(home.path(), &["agents", "add"]);
    let skill = home.path().join(".agents/skills/fit-vcs/SKILL.md");
    assert!(skill.exists());
}

#[test]
fn refresh_repairs_but_adds_nothing() {
    let home = home_with(&[".claude", ".codex"]);
    let home = home.path();
    let nothing = fit(home, &["agents", "refresh"]);
    assert_eq!(nothing["agents"], serde_json::json!([]), "{nothing}");
    assert!(!home.join(".claude/skills").exists());

    fit(home, &["agents", "add", "claude"]);
    let commands = home.join(".claude/skills/fit-vcs/references/commands.md");
    fs::write(&commands, "old").unwrap();
    assert_eq!(states(home)[0].1, "outdated");
    fit(home, &["agents", "refresh"]);
    assert_eq!(states(home)[0].1, "current");
    assert!(!home.join(".agents").exists());
}

#[test]
fn files_of_others_are_left_alone() {
    let home = home_with(&[".claude/skills/fit-vcs", ".codex"]);
    let home = home.path();
    let theirs = home.join(".claude/skills/fit-vcs/SKILL.md");
    fs::write(&theirs, "mine").unwrap();
    let refused = fit(home, &["agents", "add", "claude"]);
    assert_eq!(refused["error"]["code"], "not_ours");
    // The others are taught all the same.
    let added = fit(home, &["agents", "add"]);
    assert_eq!(added["not_ours"].as_array().unwrap().len(), 1, "{added}");
    let ours = home.join(".agents/skills/fit-vcs");
    assert!(ours.join("SKILL.md").exists());

    fs::write(ours.join("notes.md"), "mine too").unwrap();
    let removed = fit(home, &["agents", "remove"]);
    assert_eq!(removed["removed"].as_array().unwrap().len(), 1);
    assert_eq!(fs::read_to_string(&theirs).unwrap(), "mine");
    assert!(ours.join("notes.md").exists());
    assert!(!ours.join("SKILL.md").exists());
}

#[cfg(unix)]
#[test]
fn instructions_of_the_user_stay_as_they_are() {
    let home = home_with(&[".codex", "dotfiles"]);
    let home = home.path();
    let real = home.join("dotfiles/AGENTS.md");
    let link = home.join(".codex/AGENTS.md");
    fs::write(&real, "# Mine\n\nBe brief.\n").unwrap();
    os::symlink(&real, &link).unwrap();

    fit(home, &["agents", "add"]);
    let noted = fs::read_to_string(&real).unwrap();
    assert!(noted.starts_with("# Mine\n\nBe brief.\n\n<!-- fit: begin"));
    assert!(link.is_symlink());
    fit(home, &["agents", "add"]);
    assert_eq!(fs::read_to_string(&real).unwrap(), noted);

    fit(home, &["agents", "remove"]);
    assert_eq!(fs::read_to_string(&real).unwrap(), "# Mine\n\nBe brief.\n");
    // Whoever takes only the note out does not get it back with an update.
    fit(home, &["agents", "add"]);
    fs::write(&real, "# Mine\n").unwrap();
    fit(home, &["agents", "refresh"]);
    assert_eq!(fs::read_to_string(&real).unwrap(), "# Mine\n");

    // What cannot be read is not replaced.
    fs::write(&real, b"caf\xe9\n").unwrap();
    let failed = fit(home, &["agents", "add"]);
    assert_eq!(failed["error"]["code"], "io", "{failed}");
    assert_eq!(fs::read(&real).unwrap(), b"caf\xe9\n");
}

#[test]
fn permissions_are_printed_and_not_given() {
    let home = home_with(&[".claude", ".codex"]);
    let text = fit(home.path(), &["guide", "permissions"]);
    let text = text["guide"].as_str().unwrap();
    let block = |after: &str, kind: &str| {
        let rest = text.split(&format!("## {after}")).nth(1).unwrap();
        let begin = rest.split(&format!("```{kind}\n")).nth(1).unwrap();
        begin.split("```").next().unwrap().to_string()
    };
    for (agent, rule, never) in [
        ("Claude Code", "Bash(fit status *)", "Bash(fit land"),
        ("Antigravity", "command(fit pr list)", "command(fit push"),
    ] {
        let rules: Value = serde_json::from_str(&block(agent, "json")).unwrap();
        let rules = rules["permissions"]["allow"].as_array().unwrap();
        assert!(rules.iter().any(|r| r == rule), "{rules:?}");
        assert!(rules.iter().all(|r| !r.as_str().unwrap().contains(never)));
    }
    let codex = block("Codex", "python");
    assert!(codex.contains(r#"prefix_rule(pattern = ["fit", "pr", "show"], decision = "allow")"#));
    // Only those that change nothing for others, and run nothing they are given.
    for never in ["merge", "push", "land", "drop", "api", "delete", "start"] {
        assert!(!codex.contains(&format!("\"{never}\"")), "{never}");
    }
    assert_eq!(
        fs::read_dir(home.path().join(".claude")).unwrap().count(),
        0
    );
}
