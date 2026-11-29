use std::collections::hash_map::DefaultHasher;
use std::ffi::OsString;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::error::{Error, Result};

const TERMINAL_NAME_BYTES: usize = 32;

#[derive(Debug, Clone)]
pub struct TerminalIdentity {
    pub name: String,
    pub owner_key: String,
    pub task_id: String,
    pub activation_id: i64,
    pub labels: Vec<(String, String)>,
}

impl TerminalIdentity {
    pub fn for_activation(
        state_directory: &Path,
        repository_id: &str,
        task_id: &str,
        activation_id: i64,
    ) -> Self {
        let owner_key = stable_hash(state_directory);
        let owner_short = &owner_key[..4];
        let task_slug = slug(task_id, 10);
        let mut name = format!("usine-{owner_short}-{task_slug}-{activation_id}");
        if name.len() > TERMINAL_NAME_BYTES {
            let suffix = format!("-{activation_id}");
            let prefix = format!("usine-{owner_short}-");
            let available = TERMINAL_NAME_BYTES
                .saturating_sub(prefix.len())
                .saturating_sub(suffix.len());
            name = format!("{prefix}{}{suffix}", slug(task_id, available));
        }
        let labels = vec![
            ("usine".to_owned(), "1".to_owned()),
            ("usine.owner".to_owned(), owner_key.clone()),
            ("usine.repository".to_owned(), repository_id.to_owned()),
            ("usine.task".to_owned(), task_id.to_owned()),
            ("usine.activation".to_owned(), activation_id.to_string()),
        ];
        Self {
            name,
            owner_key,
            task_id: task_id.to_owned(),
            activation_id,
            labels,
        }
    }

    pub fn stored(
        terminal_name: String,
        owner_key: String,
        repository_id: &str,
        task_id: &str,
        activation_id: i64,
    ) -> Self {
        let labels = vec![
            ("usine".to_owned(), "1".to_owned()),
            ("usine.owner".to_owned(), owner_key.clone()),
            ("usine.repository".to_owned(), repository_id.to_owned()),
            ("usine.task".to_owned(), task_id.to_owned()),
            ("usine.activation".to_owned(), activation_id.to_string()),
        ];
        Self {
            name: terminal_name,
            owner_key,
            task_id: task_id.to_owned(),
            activation_id,
            labels,
        }
    }
}

pub enum TerminalOutcome {
    Finished {
        exit_code: Option<i32>,
        reason: Option<String>,
    },
    TimedOut,
    Cancelled,
    Lost,
}

pub struct Terminal {
    binary: OsString,
}

impl Default for Terminal {
    fn default() -> Self {
        Self {
            binary: OsString::from("hc"),
        }
    }
}

impl Terminal {
    pub fn start(
        &self,
        identity: &TerminalIdentity,
        working_directory: &Path,
        program: &[OsString],
    ) -> Result<()> {
        let mut command = Command::new(&self.binary);
        command
            .args(["run", "--bg", "--json", "--no-parent", "--no-notify"])
            .arg("--name")
            .arg(&identity.name)
            .arg("--cwd")
            .arg(working_directory);
        for (key, value) in &identity.labels {
            command.arg("--label").arg(format!("{key}={value}"));
        }
        command.arg("--").args(program);
        let output = command
            .output()
            .map_err(|error| Error::Terminal(format!("could not run hc: {error}")))?;
        if !output.status.success() {
            return Err(Error::Terminal(format!(
                "hc could not start terminal '{}': {}",
                identity.name,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(())
    }

    pub fn wait(
        &self,
        identity: &TerminalIdentity,
        timeout: Duration,
        cancelled: impl Fn() -> Result<bool>,
    ) -> Result<TerminalOutcome> {
        let deadline = Instant::now() + timeout;
        loop {
            if cancelled()? {
                return Ok(TerminalOutcome::Cancelled);
            }
            match self.inspect(identity)? {
                Some(TerminalStatus::NotOwned) => {
                    return Err(Error::Terminal(format!(
                        "terminal '{}' does not carry this activation's labels",
                        identity.name
                    )));
                }
                Some(TerminalStatus::Running) => {}
                Some(TerminalStatus::Finished { exit_code, reason }) => {
                    return Ok(TerminalOutcome::Finished { exit_code, reason });
                }
                None => return Ok(TerminalOutcome::Lost),
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(TerminalOutcome::TimedOut);
            }
            thread::sleep(Duration::from_millis(200).min(deadline - now));
        }
    }

    /// Establish from real hc identity that this activation's terminal is no
    /// longer live, then remove it. Ownership or read failures are returned so
    /// the caller can retain the worktree and lease.
    pub fn settle(&self, identity: &TerminalIdentity) -> Result<Vec<String>> {
        let mut warnings = Vec::new();
        let running = match self.inspect(identity) {
            Ok(Some(TerminalStatus::NotOwned)) => {
                return Err(Error::Terminal(format!(
                    "terminal '{}' does not carry this activation's labels",
                    identity.name
                )));
            }
            Ok(Some(TerminalStatus::Running)) => true,
            Ok(Some(TerminalStatus::Finished { .. })) => false,
            Ok(None) => return Ok(warnings),
            Err(error) => return Err(error),
        };
        if running {
            self.run_hc(&["kill", &identity.name]).map_err(|error| {
                Error::Terminal(format!(
                    "could not confirm terminal '{}' stopped: {error}",
                    identity.name
                ))
            })?;
        }
        if let Err(error) = self.run_hc(&["rm", &identity.name]) {
            warnings.push(format!(
                "could not remove terminal '{}': {error}",
                identity.name
            ));
        }
        Ok(warnings)
    }

    fn inspect(&self, identity: &TerminalIdentity) -> Result<Option<TerminalStatus>> {
        let mut command = Command::new(&self.binary);
        command.args(["get", &identity.name, "--json"]);
        let output = command
            .output()
            .map_err(|error| Error::Terminal(format!("could not run hc: {error}")))?;
        if !output.status.success() {
            return match hc_error_kind(&output) {
                Some(kind) if kind == "not_found" => Ok(None),
                Some(kind) => Err(Error::Terminal(format!(
                    "hc get failed with error kind '{kind}' for terminal '{}'",
                    identity.name
                ))),
                None => Err(Error::Terminal(format!(
                    "hc get failed for terminal '{}' without a recognized error payload",
                    identity.name
                ))),
            };
        }
        let value: Value = serde_json::from_slice(&output.stdout)
            .map_err(|error| Error::Terminal(format!("invalid hc JSON: {error}")))?;
        if !owns(&value, identity) {
            return Ok(Some(TerminalStatus::NotOwned));
        }
        let state = value
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if state == "live" {
            return Ok(Some(TerminalStatus::Running));
        }
        let exit_code = value
            .get("exit_code")
            .and_then(Value::as_i64)
            .and_then(|value| i32::try_from(value).ok());
        let reason = value
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(Some(TerminalStatus::Finished { exit_code, reason }))
    }

    fn run_hc(&self, arguments: &[&str]) -> std::result::Result<(), String> {
        let output = Command::new(&self.binary)
            .args(arguments)
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(())
        } else {
            let message = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            Err(if message.is_empty() {
                format!("hc {} failed", arguments.join(" "))
            } else {
                message
            })
        }
    }
}

enum TerminalStatus {
    Running,
    Finished {
        exit_code: Option<i32>,
        reason: Option<String>,
    },
    NotOwned,
}

fn owns(value: &Value, identity: &TerminalIdentity) -> bool {
    if value.get("name").and_then(Value::as_str) != Some(identity.name.as_str()) {
        return false;
    }
    let Some(labels) = value.get("labels").and_then(Value::as_object) else {
        return false;
    };
    identity
        .labels
        .iter()
        .all(|(key, value)| labels.get(key).and_then(Value::as_str) == Some(value.as_str()))
        && identity.owner_key.len() >= 4
        && !identity.task_id.is_empty()
        && identity.activation_id > 0
}

fn hc_error_kind(output: &std::process::Output) -> Option<String> {
    for bytes in [&output.stderr, &output.stdout] {
        let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
            continue;
        };
        if let Some(kind) = value
            .get("error")
            .and_then(|error| error.get("kind"))
            .and_then(Value::as_str)
        {
            return Some(kind.to_owned());
        }
    }
    None
}

fn stable_hash(path: &Path) -> String {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut hasher = DefaultHasher::new();
    canonical.to_string_lossy().hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn slug(value: &str, limit: usize) -> String {
    let mut slug = String::new();
    for character in value.chars() {
        if slug.len() >= limit {
            break;
        }
        let character = character.to_ascii_lowercase();
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
            slug.push(character);
        } else {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "task".chars().take(limit).collect()
    } else {
        slug.to_owned()
    }
}
