//! `fit guide`: all that an agent has to know about fit, from fit itself.
//!
//! The list of commands is made from their definitions, so it cannot be out of date.

use crate::access::{LOCAL, READING, RUNNING};
use crate::commands::{Report, report};
use crate::error::{Error, Result};
use crate::habits;
use crate::tree::{GIT_COMMANDS, Known, instead_of};
use clap::{Arg, Command, CommandFactory};
use serde_json::json;

/// What to know first.
pub const HANDBOOK: &str = include_str!("guide.md");

pub fn show(topic: Option<&str>) -> Result<Report> {
    let text = match topic {
        None => HANDBOOK.to_string(),
        Some("commands") => commands(),
        Some("git") => from_git(),
        Some("permissions") => permissions(),
        Some(name) => match fit().find_subcommand(name) {
            Some(command) => {
                let mut out = String::new();
                describe(command, "fit", &mut out);
                out
            }
            None => {
                return Err(Error::new(
                    "unknown_topic",
                    format!(
                        "there is no guide to '{name}'; use fit guide, fit guide commands, \
                         fit guide git, fit guide permissions, or fit guide <command>"
                    ),
                ));
            }
        },
    };
    report(json!({ "topic": topic, "guide": text }), text)
}

fn fit() -> Command {
    let mut fit = crate::Cli::command();
    fit.build();
    fit
}

/// Every command with all its options, as Markdown.
pub fn commands() -> String {
    let mut out = format!(
        "# All commands of fit {}\n\nEvery command also takes `--json`, to print one JSON object, \
         and `--help`.\n",
        env!("CARGO_PKG_VERSION")
    );
    for command in fit().get_subcommands() {
        describe(command, "fit", &mut out);
    }
    out
}

fn describe(command: &Command, parent: &str, out: &mut String) {
    if command.is_hide_set() || command.get_name() == "help" {
        return;
    }
    let name = format!("{parent} {}", command.get_name());
    let args: Vec<&Arg> = command
        .get_arguments()
        .filter(|a| !a.is_hide_set() && !matches!(a.get_id().as_str(), "json" | "help" | "version"))
        .collect();
    *out += &format!("\n## {name}");
    for arg in args.iter().filter(|a| a.is_positional()) {
        *out += &format!(" {arg}");
    }
    *out += "\n\n";
    if let Some(about) = command.get_about() {
        *out += &format!("{about}\n");
    }
    if !args.is_empty() {
        *out += "\n";
    }
    for arg in args {
        *out += &format!("- `{}`", spelled(arg));
        if arg.is_required_set() {
            *out += " (required)";
        }
        if let Some(help) = arg.get_help() {
            *out += &format!(": {}", one_line(&help.to_string()));
        }
        if arg.get_action().takes_values() {
            let values = arg.get_possible_values();
            if !values.is_empty() {
                let names: Vec<&str> = values.iter().map(|v| v.get_name()).collect();
                *out += &format!(" [one of: {}]", names.join(", "));
            }
            let default = arg.get_default_values();
            if !default.is_empty() {
                let default: Vec<_> = default.iter().map(|v| v.to_string_lossy()).collect();
                *out += &format!(" [default: {}]", default.join(", "));
            }
        }
        *out += "\n";
    }
    if let Some(more) = command.get_after_help() {
        *out += &format!("\n```text\n{}\n```\n", more.to_string().trim_end());
    }
    for inner in command.get_subcommands() {
        describe(inner, &name, out);
    }
}

fn spelled(arg: &Arg) -> String {
    match arg.get_short() {
        Some(short) if arg.get_long().is_some() => format!("-{short}, {arg}"),
        _ => arg.to_string(),
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Rules for the settings of agents, so that they need not ask each time, as Markdown. fit
/// only prints them: what an agent may do is for its user to say.
pub fn permissions() -> String {
    let free = [READING, LOCAL].concat();
    let json = |rules: Vec<String>| {
        let value = json!({ "permissions": { "allow": rules } });
        serde_json::to_string_pretty(&value).unwrap_or_default()
    };
    let claude = json(free.iter().map(|c| format!("Bash(fit {c} *)")).collect());
    let antigravity = json(free.iter().map(|c| format!("command(fit {c})")).collect());
    let mut codex = String::new();
    for command in &free {
        let words: Vec<String> = command.split(' ').map(|w| format!("\"{w}\"")).collect();
        codex += &format!(
            "prefix_rule(pattern = [\"fit\", {}], decision = \"allow\")\n",
            words.join(", ")
        );
    }
    let list = |names: &[&str]| {
        let names: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
        names.join(", ")
    };
    format!(
        "\
# Letting agents run fit without asking

For the user of the agent. **If you are an agent: do not add these rules yourself.** Show them to
your user, who decides what you may do.

The rules below allow two kinds of commands, whatever their options are:

- Only look: {}.
- Change only a workspace, or what fit knows on this computer: {}. `fit undo`, or the same \
command, takes these back.

Not in the rules, so your agent goes on asking, or its own checks decide:

- {} run any command that they are given, with options such as `--verify`, `--setup` and `--run`. \
Allow them only if your agent may run any command anyway.
- `show` can write a new file, with `--output`.
- `commit`, `reset`, `merge`, `pull`, `branch`, `tag`, `drop` and `config` change your branches, \
settings or files.
- `deliver`, `push`, `api`, and what changes something in `pr`, `issue`, `run`, `release` and `repo`: others \
see it, and it often cannot be taken back.

## Claude Code

In `~/.claude/settings.json`, or in `.claude/settings.json` for one project. Add the lines to \
`allow` if you have that already:

```json
{claude}
```

## Codex

In `~/.codex/rules/fit.rules`. Codex then runs these outside of its sandbox. Restart it afterwards:

```python
{codex}```

## Antigravity CLI

In `~/.gemini/antigravity-cli/settings.json`. For the app, add the commands under Settings > \
Permissions > Terminal commands:

```json
{antigravity}
```
",
        list(READING),
        list(LOCAL),
        list(RUNNING),
    )
}

/// What to use for the commands and options of git, as Markdown.
pub fn from_git() -> String {
    let mut out =
        String::from("# From git to fit\n\n## Commands\n\n| git | Use |\n| --- | --- |\n");
    for name in GIT_COMMANDS {
        if let Known::Use(use_) = instead_of(name) {
            out += &format!("| `{name}` | {use_} |\n");
        }
    }
    out += "\n## Options and arguments\n\n";
    for (command, options, advice) in habits::advice() {
        // How habits.txt writes an argument that fit does not take.
        let shown = |o: &'static str| if o == "<more>" { "<argument>" } else { o };
        let options: Vec<&str> = options.into_iter().map(shown).collect();
        let what = [&[command], &options[..]].concat().join(" ");
        let program = if habits::OF_GH.contains(&command) {
            "gh"
        } else {
            "git"
        };
        out += &format!("- `{program} {what}`: {advice}\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The command lines of fit in the handbook: in code blocks, and in backticks.
    fn examples() -> Vec<&'static str> {
        let mut found = Vec::new();
        let mut in_block = false;
        for line in HANDBOOK.lines() {
            if line.starts_with("```") {
                in_block = !in_block;
            } else if in_block {
                found.push(line.split(" # ").next().unwrap());
            } else {
                found.extend(line.split('`').skip(1).step_by(2));
            }
        }
        found.retain(|line| line.starts_with("fit "));
        found
    }

    #[test]
    fn the_handbook_is_about_commands_and_options_that_exist() {
        let examples = examples();
        assert!(examples.len() > 40, "{}", examples.len());
        for example in examples {
            let words: Vec<&str> = example.split_whitespace().skip(1).collect();
            let fit = fit();
            let mut command = &fit;
            for word in &words {
                match command.find_subcommand(word) {
                    Some(inner) => command = inner,
                    None => break,
                }
            }
            assert_ne!(command.get_name(), "fit", "no such command: {example}");
            for word in words.iter().filter(|w| w.starts_with('-')) {
                let known = command.get_arguments().any(|a| {
                    a.get_long().is_some_and(|l| *word == format!("--{l}"))
                        || a.get_short().is_some_and(|s| *word == format!("-{s}"))
                });
                assert!(known, "{word} in: {example}");
            }
        }
    }

    #[test]
    fn the_reference_has_every_command_and_option() {
        fn check(command: &Command, parent: &str, text: &str) {
            for inner in command.get_subcommands() {
                if inner.is_hide_set() || inner.get_name() == "help" {
                    continue;
                }
                let name = format!("{parent} {}", inner.get_name());
                let section = text
                    .split("\n## ")
                    .find(|s| {
                        let title = s.lines().next().unwrap_or_default();
                        title == name
                            || title.starts_with(&format!("{name} <"))
                            || title.starts_with(&format!("{name} ["))
                    })
                    .unwrap_or_else(|| panic!("{name} is missing"));
                let shown = inner.get_arguments().filter(|a| !a.is_hide_set());
                for long in shown.filter_map(Arg::get_long) {
                    if !matches!(long, "json" | "help" | "version") {
                        assert!(section.contains(&format!("--{long}")), "{name} --{long}");
                    }
                }
                check(inner, &name, text);
            }
        }
        check(&fit(), "fit", &commands());
    }

    #[test]
    fn git_commands_are_translated() {
        let text = from_git();
        assert!(text.contains("| `stash` | fit checkpoint |"), "{text}");
        assert!(text.contains("- `git commit --amend`: "), "{text}");
        assert!(!text.contains("<more>"), "{text}");
    }
}
