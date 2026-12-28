//! `fit agents`: teach the coding agents on this computer to use fit.
//!
//! All of them read skills: a directory with a `SKILL.md`, whose description they see in
//! every session, and whose text they read when it matters. Most look in `~/.agents/skills`.
//!
//! Codex sees the skill and uses git all the same. It also gets a note of two lines, between
//! marks, in the file with the user's instructions that it always reads.

use crate::commands::{Report, report};
use crate::error::{Error, Result};
use crate::guide;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

/// Not `fit`, which could just as well be about sports.
const SKILL: &str = "fit-vcs";
/// By this fit knows its own files.
const MARK: &str = "<!-- Written by `fit agents add`, which replaces it. Do not edit. -->";
/// Agents decide by this alone whether to read on. Codex allows 1024 characters.
const DESCRIPTION: &str = "Version control with fit, which is installed on this computer and \
    replaces the git and gh commands. Read this before the first version control step in any \
    repository, and before editing files in one: status, diff, log, branch, commit, stash, undo, \
    merge, rebase, conflicts, push, pull, worktrees, pull requests, issues, CI runs and releases. \
    Also when several agents share a repository, or when the user mentions fit.";

/// What stands around the note, and what it says.
const BEGIN: &str = "<!-- fit: begin. `fit agents remove` takes this note out. -->";
const NOTE: &str = "Use `fit` instead of `git` and `gh` for all version control. Before the first \
    version control step or file edit in a repository, read the skill `fit-vcs` or run `fit guide`.";
const END: &str = "<!-- fit: end -->";

struct Agent {
    /// What to type.
    id: &'static str,
    name: &'static str,
    /// It is there if one of these exists, relative to the home directory.
    signs: &'static [&'static str],
    /// Can be set to the first of the signs, if that is elsewhere.
    variable: Option<&'static str>,
    skills: Skills,
}

enum Skills {
    /// In `~/.agents/skills`, which most agents read.
    Shared,
    /// In `skills` in the agent's own directory, the first of the signs.
    Own,
    /// Here, relative to the home directory.
    At(&'static str),
}

const AGENTS: &[Agent] = &[
    Agent {
        id: "claude",
        name: "Claude Code",
        signs: &[".claude"],
        variable: Some("CLAUDE_CONFIG_DIR"),
        skills: Skills::Own,
    },
    Agent {
        id: "codex",
        name: "Codex",
        signs: &[".codex"],
        variable: Some("CODEX_HOME"),
        skills: Skills::Shared,
    },
    Agent {
        id: "antigravity",
        name: "Antigravity",
        signs: &[
            ".gemini/antigravity",
            ".gemini/antigravity-cli",
            ".gemini/antigravity-ide",
        ],
        variable: None,
        // Read by all of its versions, unlike the shared one.
        skills: Skills::At(".gemini/config/skills"),
    },
    Agent {
        id: "gemini",
        name: "Gemini CLI",
        signs: &[".gemini/settings.json"],
        variable: None,
        skills: Skills::Shared,
    },
    Agent {
        id: "cursor",
        name: "Cursor",
        signs: &[".cursor"],
        variable: None,
        skills: Skills::Shared,
    },
    Agent {
        id: "copilot",
        name: "GitHub Copilot",
        signs: &[".copilot"],
        variable: None,
        skills: Skills::Shared,
    },
    Agent {
        id: "opencode",
        name: "OpenCode",
        signs: &[".config/opencode"],
        variable: None,
        skills: Skills::Shared,
    },
    Agent {
        id: "other",
        name: "Other agents",
        signs: &[".agents"],
        variable: None,
        skills: Skills::Shared,
    },
];

impl Agent {
    fn own_directory(&self, home: &Path) -> PathBuf {
        self.variable
            .and_then(std::env::var_os)
            .filter(|dir| !dir.is_empty())
            .map_or_else(|| home.join(self.signs[0]), PathBuf::from)
    }

    fn is_here(&self, home: &Path) -> bool {
        self.own_directory(home).exists() || self.signs.iter().any(|s| home.join(s).exists())
    }

    fn skill(&self, home: &Path) -> PathBuf {
        match self.skills {
            Skills::Shared => home.join(".agents/skills"),
            Skills::Own => self.own_directory(home).join("skills"),
            Skills::At(dir) => home.join(dir),
        }
        .join(SKILL)
    }

    /// The file with the user's instructions, for agents that need the note. Tried on
    /// 2026-12-28: Claude Code and Antigravity use fit with the skill alone, Codex saw it and
    /// planned with git. Do not make such a file for OpenCode: it would then no longer read
    /// the user's `~/.claude/CLAUDE.md`.
    fn instructions(&self, home: &Path) -> Option<PathBuf> {
        if self.id != "codex" {
            return None;
        }
        let dir = self.own_directory(home);
        // If this one says anything, Codex does not read the other.
        let first = dir.join("AGENTS.override.md");
        let counts = fs::read_to_string(&first).is_ok_and(|text| !text.trim().is_empty());
        Some(if counts { first } else { dir.join("AGENTS.md") })
    }
}

/// Where the note begins and ends in a text, with the end of its last line.
fn find_note(text: &str) -> Option<(usize, usize)> {
    let begin = text.find(BEGIN)?;
    let end = begin + text[begin..].find(END)? + END.len();
    let line_end = text[end..].starts_with('\n');
    Some((begin, end + usize::from(line_end)))
}

/// The text with the note as it is now, in the place where it was or else at the end.
fn with_note(text: &str) -> String {
    let note = format!("{BEGIN}\n{NOTE}\n{END}\n");
    match find_note(text) {
        Some((begin, end)) => format!("{}{note}{}", &text[..begin], &text[end..]),
        None if text.is_empty() => note,
        None => format!("{}\n\n{note}", text.trim_end_matches('\n')),
    }
}

fn without_note(text: &str) -> String {
    let Some((begin, end)) = find_note(text) else {
        return text.to_string();
    };
    let (before, after) = (&text[..begin], &text[end..]);
    // Also the empty line that went before it.
    match before.strip_suffix("\n\n") {
        Some(before) => format!("{before}\n{after}"),
        None => format!("{before}{after}"),
    }
}

/// Change the user's instructions, and say whether that made a difference. Only a file that
/// is missing counts as empty: one that cannot be read must not be replaced.
fn edit(path: &Path, change: impl Fn(&str) -> String) -> Result<bool> {
    let old = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            let why = format!("could not read {}: {e}", path.display());
            return Err(Error::new("io", why));
        }
    };
    let new = change(&old);
    if new == old {
        return Ok(false);
    }
    // Often a link into a repository with someone's settings: keep the link.
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if new.is_empty() {
        fs::remove_file(&path)?;
    } else {
        replace(&path, &new)?;
    }
    Ok(true)
}

/// The files of the skill.
fn files() -> [(&'static str, String); 3] {
    let version = env!("CARGO_PKG_VERSION");
    let skill = format!(
        "---\nname: {SKILL}\ndescription: \"{DESCRIPTION}\"\n---\n\n{MARK}\n\n{}\n\
         The same is next to this file: all commands in `references/commands.md`, and \
         git's in `references/git.md`. All of this is about fit {version}. If `fit --version` says \
         something else, believe `fit guide`, and run `fit agents refresh`.\n",
        guide::HANDBOOK
    );
    [
        ("SKILL.md", skill),
        ("references/commands.md", guide::commands()),
        ("references/git.md", guide::from_git()),
    ]
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Missing,
    Current,
    Outdated,
    /// Someone else's skill has the name.
    Foreign,
}

impl State {
    fn of(dir: &Path) -> State {
        let Ok(skill) = fs::read_to_string(dir.join("SKILL.md")) else {
            // Something without a SKILL.md is not ours to replace either.
            return match dir.symlink_metadata() {
                Ok(_) => State::Foreign,
                Err(_) => State::Missing,
            };
        };
        if !skill.contains(MARK) {
            return State::Foreign;
        }
        let same = |(file, text): &(&str, String)| {
            fs::read_to_string(dir.join(file)).is_ok_and(|now| now == *text)
        };
        match files().iter().all(same) {
            true => State::Current,
            false => State::Outdated,
        }
    }

    fn code(self) -> &'static str {
        match self {
            State::Missing => "missing",
            State::Current => "current",
            State::Outdated => "outdated",
            State::Foreign => "not_ours",
        }
    }
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| Error::new("no_home", "HOME is not set, so fit cannot find your agents"))
}

/// Those named, or else those on this computer.
fn choose(home: &Path, names: &[String]) -> Result<Vec<&'static Agent>> {
    if names.is_empty() {
        let mut here: Vec<&Agent> = AGENTS.iter().filter(|a| a.is_here(home)).collect();
        // Not worth a line if one that fit knows by name shares the place.
        if here
            .iter()
            .any(|a| a.id != "other" && matches!(a.skills, Skills::Shared))
        {
            here.retain(|a| a.id != "other");
        }
        return Ok(here);
    }
    let find = |name: &String| {
        AGENTS.iter().find(|a| a.id == name).ok_or_else(|| {
            let known: Vec<&str> = AGENTS.iter().map(|a| a.id).collect();
            Error::new(
                "unknown_agent",
                format!(
                    "fit does not know the agent '{name}', only {}; if yours reads \
                     ~/.agents/skills, use: fit agents add other",
                    known.join(", ")
                ),
            )
        })
    };
    names.iter().map(find).collect()
}

/// Which agents are here, and whether they know fit.
pub fn list() -> Result<Report> {
    let home = home()?;
    let mut text = String::new();
    let mut rows = Vec::new();
    let mut stale = false;
    for agent in choose(&home, &[])? {
        let dir = agent.skill(&home);
        let state = State::of(&dir);
        stale |= matches!(state, State::Missing | State::Outdated);
        let says = match state {
            State::Current => "knows fit",
            State::Outdated => "knows another version of fit",
            State::Missing => "does not know fit",
            State::Foreign => "has something else in the place of fit's skill",
        };
        text += &format!(
            "{} ({}): {says}\n  {}\n",
            agent.name,
            agent.id,
            dir.display()
        );
        rows.push(json!({
            "agent": agent.id, "name": agent.name, "path": dir, "state": state.code(),
        }));
    }
    if rows.is_empty() {
        text = "found no coding agents; to teach one all the same: fit agents add <agent>".into();
    } else if stale {
        text += "to teach them: fit agents add";
    }
    report(json!({ "agents": rows }), text)
}

/// Teach these agents, or all that are here.
pub fn add(names: &[String]) -> Result<Report> {
    let home = home()?;
    let mut agents = choose(&home, names)?;
    if agents.is_empty() {
        // For the agent that is yet to come.
        agents = AGENTS.iter().filter(|a| a.id == "other").collect();
    }
    write(&home, &agents, false)
}

/// Bring what is there up to date, and add nothing: someone may not have wanted it.
pub fn refresh() -> Result<Report> {
    let home = home()?;
    let agents: Vec<&Agent> = AGENTS
        .iter()
        .filter(|a| {
            matches!(State::of(&a.skill(&home)), State::Current | State::Outdated)
                && (a.id == "other" || a.is_here(&home))
        })
        .collect();
    write(&home, &agents, true)
}

fn write(home: &Path, agents: &[&Agent], refresh: bool) -> Result<Report> {
    let mut rows = Vec::new();
    let mut names: Vec<&str> = Vec::new();
    let mut foreign: Vec<PathBuf> = Vec::new();
    let mut notes: Vec<PathBuf> = Vec::new();
    // Several agents share a directory.
    let mut done: Vec<(PathBuf, bool)> = Vec::new();
    for agent in agents {
        let dir = agent.skill(home);
        let known = done
            .iter()
            .find(|(d, _)| *d == dir)
            .map(|(_, changed)| *changed);
        let changed = match known {
            Some(changed) => changed,
            None => match State::of(&dir) {
                State::Foreign => {
                    if !foreign.contains(&dir) {
                        foreign.push(dir);
                    }
                    continue;
                }
                State::Current => false,
                State::Missing | State::Outdated => {
                    for (file, text) in files() {
                        replace(&dir.join(file), &text)?;
                    }
                    true
                }
            },
        };
        let note = agent.instructions(home);
        let mut noted = false;
        if let Some(file) = &note {
            // Someone may have taken it out, so `refresh` does not put it back.
            noted = edit(file, |text| match refresh && find_note(text).is_none() {
                true => text.to_string(),
                false => with_note(text),
            })?;
            if noted && !notes.contains(file) {
                notes.push(file.clone());
            }
        }
        names.push(agent.name);
        rows.push(json!({
            "agent": agent.id, "path": dir, "note": note, "changed": changed || noted,
        }));
        done.push((dir, changed));
    }
    if names.is_empty()
        && let Some(dir) = foreign.first()
    {
        return Err(Error::new(
            "not_ours",
            format!(
                "{} was not written by fit, so it was left alone; move it away first",
                dir.display()
            ),
        )
        .with(json!({ "paths": foreign })));
    }
    let mut text = match names.is_empty() {
        true => "no agent was taught before; to do it: fit agents add".to_string(),
        false => format!(
            "{} now know{} fit {}, in every new session\n  a session that is already open can \
             run: fit guide\n  to take it back: fit agents remove",
            names.join(", "),
            if names.len() == 1 && names[0] != "Other agents" {
                "s"
            } else {
                ""
            },
            env!("CARGO_PKG_VERSION")
        ),
    };
    for file in &notes {
        text += &format!("\n  a short note is now in {}", file.display());
    }
    for dir in &foreign {
        text += &format!("\n  left alone, as fit did not write it: {}", dir.display());
    }
    report(
        json!({ "agents": rows, "refreshed": refresh, "not_ours": foreign }),
        text,
    )
}

/// Write a file in one step, so that no agent reads half of it.
fn replace(path: &Path, text: &str) -> Result<()> {
    let failed =
        |e: std::io::Error| Error::new("io", format!("could not write {}: {e}", path.display()));
    let dir = path.parent().unwrap_or(path);
    fs::create_dir_all(dir).map_err(failed)?;
    let staged = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&staged, text)
        .and_then(|()| match fs::metadata(path) {
            Ok(old) => fs::set_permissions(&staged, old.permissions()),
            Err(_) => Ok(()),
        })
        .and_then(|()| fs::rename(&staged, path))
        .map_err(|e| {
            let _ = fs::remove_file(&staged);
            failed(e)
        })
}

/// Remove what `add` wrote, for these agents or for all.
pub fn remove(names: &[String]) -> Result<Report> {
    let home = home()?;
    let agents = match names.is_empty() {
        true => AGENTS.iter().collect(),
        false => choose(&home, names)?,
    };
    let mut removed: Vec<PathBuf> = Vec::new();
    let mut notes: Vec<PathBuf> = Vec::new();
    for agent in &agents {
        if let Some(file) = agent.instructions(&home)
            && edit(&file, without_note)?
        {
            notes.push(file);
        }
        let dir = agent.skill(&home);
        if !matches!(State::of(&dir), State::Current | State::Outdated) {
            continue;
        }
        for (file, _) in files() {
            match fs::remove_file(dir.join(file)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        // These stay if someone put more in them.
        let _ = fs::remove_dir(dir.join("references"));
        let _ = fs::remove_dir(&dir);
        removed.push(dir);
    }
    let mut text = match removed.is_empty() && notes.is_empty() {
        true => "there was nothing to remove".to_string(),
        false => "removed what fit wrote for agents:".to_string(),
    };
    for dir in &removed {
        text += &format!("\n  {}", dir.display());
        let others: Vec<&str> = AGENTS
            .iter()
            .filter(|a| a.skill(&home) == *dir && a.is_here(&home))
            .filter(|a| !agents.iter().any(|b| b.id == a.id))
            .map(|a| a.name)
            .collect();
        if !others.is_empty() {
            text += &format!(", which {} used too", others.join(", "));
        }
    }
    for file in &notes {
        text += &format!("\n  the note in {}", file.display());
    }
    report(json!({ "removed": removed, "notes": notes }), text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_note_leaves_the_rest_as_it_was() {
        for text in ["", "# Mine\n", "# Mine\n\nBe brief.\n"] {
            let noted = with_note(text);
            assert!(noted.starts_with(text) && noted.contains(NOTE), "{noted}");
            assert_eq!(with_note(&noted), noted);
            assert_eq!(without_note(&noted), text);
            // An older note is replaced where it is.
            let old = noted.replace(NOTE, "Something else.") + "More.\n";
            assert_eq!(with_note(&old), noted.clone() + "More.\n");
        }
        // Without its end, nobody knows what belongs to it.
        let broken = format!("a\n{BEGIN}\nb\n");
        assert_eq!(without_note(&broken), broken);
    }

    #[test]
    fn the_skill_keeps_to_the_limits_of_agents() {
        assert!(DESCRIPTION.len() <= 1024, "{}", DESCRIPTION.len());
        // It is in quotes in YAML.
        assert!(!DESCRIPTION.contains(['"', '\\', '\n']));
        let skill = &files()[0].1;
        assert!(skill.starts_with("---\nname: fit-vcs\ndescription: \""));
        // What the makers of agents recommend at most.
        assert!(skill.lines().count() < 500);
    }
}
