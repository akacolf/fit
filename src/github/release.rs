//! Releases and their files.

use super::{Body, Hub, Which, done, encoded, str_of};
use crate::commands::Report;
use crate::error::{Error, Result};
use crate::repo::Repo;
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(Args)]
pub struct Release {
    #[command(flatten)]
    which: Which,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
#[command(defer = true)]
enum Cmd {
    /// List releases, newest first
    List {
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,
    },
    /// Show a release and its files
    #[command(visible_alias = "view")]
    Show {
        /// [default: the latest]
        tag: Option<String>,
    },
    /// Publish a release for a tag that was pushed
    Create {
        tag: String,
        /// Files to attach
        files: Vec<PathBuf>,
        /// [default: the tag]
        #[arg(short, long, allow_hyphen_values = true)]
        title: Option<String>,
        #[command(flatten)]
        body: Body,
        /// Let GitHub add a list of what was merged
        #[arg(long)]
        generate_notes: bool,
        /// Do not publish it yet
        #[arg(long)]
        draft: bool,
        #[arg(long)]
        prerelease: bool,
        /// If the tag does not exist, create it at this branch or commit
        #[arg(long, value_name = "COMMIT")]
        target: Option<String>,
    },
    /// Attach files to a release
    Upload {
        tag: String,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Get the files of a release
    Download {
        tag: String,
        /// Only these files [default: all]
        files: Vec<String>,
        /// Where to put them [default: here]
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Delete a release, but not its tag
    Delete { tag: String },
}

fn facts(release: &Value) -> Value {
    let files: Vec<Value> = release["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| json!({ "name": a["name"], "size": a["size"], "downloads": a["download_count"] }))
        .collect();
    json!({
        "tag": release["tag_name"],
        "title": release["name"],
        "body": release["body"],
        "draft": release["draft"],
        "prerelease": release["prerelease"],
        "published_at": release["published_at"],
        "files": files,
        "url": release["html_url"],
    })
}

fn line(release: &Value) -> String {
    let kind = match (&release["draft"], &release["prerelease"]) {
        (Value::Bool(true), _) => "  (draft)",
        (_, Value::Bool(true)) => "  (pre-release)",
        _ => "",
    };
    format!(
        "{}  {}{kind}\n",
        str_of(&release["tag_name"]),
        str_of(&release["name"])
    )
}

fn find(hub: &Hub, tag: &str) -> Result<Value> {
    match hub.get(&hub.path(&format!("/releases/tags/{}", encoded(tag)))) {
        Err(e) if e.code == "not_found" => {}
        found => return found,
    }
    // Drafts can only be found in the list.
    hub.list(&hub.path("/releases"), None, usize::MAX, |r| {
        r["tag_name"] == tag
    })?
    .into_iter()
    .next()
    .ok_or_else(|| Error::new("not_found", format!("there is no release for tag '{tag}'")))
}

fn name_of(file: &Path) -> Result<String> {
    let name = file.file_name().filter(|_| file.is_file());
    name.map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| Error::new("unknown_file", format!("{} is not a file", file.display())))
}

fn attach(hub: &Hub, release: &Value, files: &[PathBuf]) -> Result<()> {
    // It ends in "{?name,label}".
    let url = str_of(&release["upload_url"]);
    let url = url.split('{').next().unwrap_or_default();
    for file in files {
        let name = name_of(file)?;
        hub.upload(&format!("{url}?name={}", encoded(&name)), file)
            .map_err(|e| {
                let message = format!("{name} was not attached: {}", e.message);
                Error::new(e.code, message).with(e.details)
            })?;
    }
    Ok(())
}

pub fn run(repo: Option<&Repo>, cwd: &Path, args: Release) -> Result<Report> {
    let hub = Hub::open(repo, &args.which)?;
    match args.command {
        Cmd::List { limit } => {
            let found = hub.list(&hub.path("/releases"), None, limit, |_| true)?;
            let mut text: String = found.iter().map(line).collect();
            if text.is_empty() {
                text = "no releases".into();
            }
            let rows: Vec<Value> = found.iter().map(facts).collect();
            done(json!({ "releases": rows }), text)
        }
        Cmd::Show { tag } => {
            let release = match tag {
                Some(tag) => find(&hub, &tag)?,
                None => hub.get(&hub.path("/releases/latest"))?,
            };
            let facts = facts(&release);
            let mut text = format!(
                "{}{}\n\n{}\n",
                line(&release),
                str_of(&release["html_url"]),
                str_of(&release["body"])
            );
            for file in facts["files"].as_array().into_iter().flatten() {
                text += &format!("\n{}  ({} bytes)", str_of(&file["name"]), file["size"]);
            }
            done(json!({ "release": facts }), text)
        }
        Cmd::Create {
            tag,
            files,
            title,
            body,
            generate_notes,
            draft,
            prerelease,
            target,
        } => {
            for file in &files {
                name_of(file)?; // before anything is published
            }
            match find(&hub, &tag) {
                Err(e) if e.code == "not_found" => {}
                Err(e) => return Err(e),
                Ok(old) => {
                    let kind = if old["draft"] == true {
                        "draft"
                    } else {
                        "release"
                    };
                    return Err(Error::new(
                        "release_exists",
                        format!(
                            "there already is a {kind} for {tag}; add files with fit release \
                             upload, or remove it with fit release delete {tag}"
                        ),
                    )
                    .with(facts(&old)));
                }
            }
            if target.is_none() {
                // GitHub would create the tag, wherever the main branch is by now.
                let path = hub.path(&format!("/git/ref/tags/{}", encoded(&tag)));
                hub.get(&path).map_err(|e| match e.code {
                    "not_found" => Error::new(
                        "unknown_tag",
                        format!(
                            "there is no tag '{tag}' on GitHub; push it with fit tag {tag} --push, \
                             or say where to create it with --target"
                        ),
                    ),
                    _ => e,
                })?;
            }
            let mut new = json!({
                "tag_name": tag,
                "name": title.unwrap_or_else(|| tag.clone()),
                "body": body.text()?.unwrap_or_default(),
                "generate_release_notes": generate_notes,
                // Nobody should find it before its files are there.
                "draft": draft || !files.is_empty(),
                "prerelease": prerelease,
            });
            if let Some(target) = target {
                new["target_commitish"] = target.into();
            }
            let mut release = hub.send("POST", &hub.path("/releases"), Some(&new))?;
            if !files.is_empty() {
                let at = hub.path(&format!("/releases/{}", release["id"]));
                if let Err(e) = attach(&hub, &release, &files) {
                    // Nobody has seen it, and it would be in the way of another try.
                    let rest = match hub.send("DELETE", &at, None) {
                        Ok(_) => "nothing was published".to_string(),
                        Err(_) => format!(
                            "it is still there as a draft; remove it with fit release delete {tag}"
                        ),
                    };
                    let message = format!("{}; {rest}", e.message);
                    return Err(Error::new(e.code, message).with(e.details));
                }
                release = if draft {
                    hub.get(&at)?
                } else {
                    hub.send("PATCH", &at, Some(&json!({ "draft": false })))?
                };
            }
            let text = format!(
                "{} {tag}: {}",
                if draft { "drafted" } else { "published" },
                str_of(&release["html_url"])
            );
            done(json!({ "release": facts(&release) }), text)
        }
        Cmd::Upload { tag, files } => {
            for file in &files {
                name_of(file)?;
            }
            attach(&hub, &find(&hub, &tag)?, &files)?;
            let release = find(&hub, &tag)?;
            done(
                json!({ "release": facts(&release) }),
                format!(
                    "attached {} to {tag}",
                    crate::names::count(files.len() as u64, "file")
                ),
            )
        }
        Cmd::Download { tag, files, dir } => {
            let release = find(&hub, &tag)?;
            let assets = release["assets"].as_array().cloned().unwrap_or_default();
            let known: Vec<&str> = assets.iter().map(|a| str_of(&a["name"])).collect();
            if let Some(name) = files.iter().find(|f| !known.contains(&f.as_str())) {
                return Err(
                    Error::new("not_found", format!("{tag} has no file '{name}'"))
                        .with(json!({ "files": known })),
                );
            }
            let dir = dir.map_or(cwd.to_path_buf(), |d| cwd.join(d));
            std::fs::create_dir_all(&dir)?;
            let mut saved = Vec::new();
            for asset in &assets {
                let name = str_of(&asset["name"]);
                if !files.is_empty() && !files.iter().any(|f| f == name) {
                    continue;
                }
                // The name comes from others; it must not lead out of `dir`.
                if name.is_empty() || name == ".." || name.contains('/') {
                    return Err(Error::new(
                        "github_failed",
                        format!("odd file name '{name}'"),
                    ));
                }
                let path = dir.join(name);
                if path.exists() {
                    return Err(Error::new(
                        "file_exists",
                        format!("{} already exists", path.display()),
                    ));
                }
                // Under another name until it is complete, or a file that was cut
                // off could be taken for the real one, and be in the way next time.
                let part = dir.join(format!(".{name}.{}.part", std::process::id()));
                hub.download(str_of(&asset["url"]), &part)?;
                crate::sys::replace(&part, &path)?;
                saved.push(path);
            }
            let text = format!(
                "saved {} in {}",
                crate::names::count(saved.len() as u64, "file"),
                dir.display()
            );
            done(json!({ "tag": tag, "files": saved }), text)
        }
        Cmd::Delete { tag } => {
            let release = find(&hub, &tag)?;
            hub.send(
                "DELETE",
                &hub.path(&format!("/releases/{}", release["id"])),
                None,
            )?;
            done(
                json!({ "deleted": tag, "release": facts(&release) }),
                format!("deleted the release {tag}; its tag is still there"),
            )
        }
    }
}
