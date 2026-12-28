use crate::store;
use serde_json::{Value, json};

pub type Result<T> = std::result::Result<T, Error>;

/// An error with a stable `code` that agents can branch on.
#[derive(Debug, Clone)]
pub struct Error {
    pub code: &'static str,
    pub message: String,
    pub details: Value,
}

impl Error {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: json!({}),
        }
    }

    pub fn with(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    pub fn exit_code(&self) -> u8 {
        match self.code {
            "conflict" | "pull_conflict" | "merge_conflict" | "pick_conflict"
            | "revert_conflict" => 3,
            "verify_failed" | "changed_during_verify" | "checks_failed" | "run_failed" => 4,
            "unknown_command" | "unknown_option" | "bad_usage" => 2,
            _ => 1,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "ok": false,
            "error": { "code": self.code, "message": self.message, "details": self.details },
        })
    }
}

/// What to add if the system did not let fit write. Agents often run in a sandbox that keeps
/// `.git` from being changed, and give up unless they are told what to ask for.
fn about_sandbox(message: &str) -> &'static str {
    let refused = [
        "Operation not permitted",
        "Permission denied",
        "Read-only file system",
    ];
    match refused.iter().any(|why| message.contains(why)) {
        true => {
            "; if you are in a sandbox, ask to run fit outside of it: also to look around, it \
             writes to .git, and workspaces are in ../<repo>.fit"
        }
        false => "",
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        let why = e.to_string();
        let more = about_sandbox(&why);
        Error::new("io", why + more)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::new("corrupt_state", e.to_string())
    }
}

impl From<store::Error> for Error {
    fn from(e: store::Error) -> Self {
        if e.message().contains("extension: 'link'") {
            return Error::new(
                "split_index",
                "the index here is split in two files, which fit cannot read; to join them: git \
                 update-index --no-split-index",
            );
        }
        let more = about_sandbox(e.message());
        Error::new("git_failed", format!("{}{more}", e.message()))
    }
}
