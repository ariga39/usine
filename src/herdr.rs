//! The `hc` terminal boundary.
//!
//! `hc` owns process lifecycle and the Desktop view. This module only starts,
//! observes, and reclaims Usine's own deterministically named terminal. PTY
//! text and reported status are observations, never Candidate evidence.

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

use crate::environment;
use crate::error::{Error, Result};

const NAME_PREFIX: &str = "usine-";
#[cfg(test)]
const MAX_TERMINAL_NAME: usize = 32;
pub const LABEL_OWNER: &str = "usine";
pub const LABEL_OWNER_VALUE: &str = "implementer";
pub const LABEL_TASK: &str = "usine-task";
pub const LABEL_ACTIVATION: &str = "usine-activation";
pub const LABEL_REPOSITORY: &str = "usine-repository";
pub const LABEL_REPOSITORY_IDENTITY: &str = "usine-repository-identity";
pub const LABEL_STATE: &str = "usine-state";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitOutcome {
    pub ended: bool,
    pub status: Option<String>,
    pub exit_code: Option<i64>,
}

/// Stable token for one canonical state directory.
pub fn state_token(state_dir: &Path) -> String {
    let path = fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
    format!("{:016x}", fnv1a64(path.as_os_str().as_encoded_bytes()))
}

/// A deterministic, `hc`-safe name bounded to 32 characters. One hash covers
/// the canonical state directory, Repository, Task, and activation; the short
/// task prefix is only for operator recognition.
pub fn terminal_name(
    state_dir: &Path,
    repository_id: &str,
    task_id: &str,
    activation: i64,
) -> String {
    let canonical = fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
    let mut input = canonical.as_os_str().as_encoded_bytes().to_vec();
    for part in [repository_id, task_id] {
        input.push(0);
        input.extend_from_slice(part.as_bytes());
    }
    input.push(0);
    input.extend_from_slice(activation.to_string().as_bytes());
    let hash = fnv1a64(&input);
    let prefix: String = task_id
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
        .take(8)
        .map(|character| character.to_ascii_lowercase())
        .collect();
    if prefix.is_empty() {
        format!("{NAME_PREFIX}{hash:016x}")
    } else {
        format!("{NAME_PREFIX}{prefix}-{hash:016x}")
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub struct TerminalIdentity<'a> {
    pub terminal: &'a str,
    pub state_token: &'a str,
    pub repository_id: &'a str,
    pub repository_identity: &'a str,
    pub task_id: &'a str,
    pub activation: i64,
}

pub struct ImplementerRun<'a> {
    pub terminal: &'a str,
    pub worktree: &'a Path,
    pub worker_home: &'a Path,
    pub state_token: &'a str,
    pub repository_id: &'a str,
    pub repository_identity: &'a str,
    pub task_id: &'a str,
    pub activation: i64,
}

pub fn run_implementer(
    run: &ImplementerRun<'_>,
    program: &Path,
    arguments: &[OsString],
) -> Result<()> {
    let mut command = Command::new("hc");
    command
        .arg("run")
        .arg("--bg")
        .arg("--json")
        .arg("--no-parent")
        .arg("--name")
        .arg(run.terminal)
        .arg("--cwd")
        .arg(run.worktree)
        .arg("--label")
        .arg(format!("{LABEL_OWNER}={LABEL_OWNER_VALUE}"))
        .arg("--label")
        .arg(format!("{LABEL_TASK}={}", run.task_id))
        .arg("--label")
        .arg(format!("{LABEL_ACTIVATION}={}", run.activation))
        .arg("--label")
        .arg(format!("{LABEL_REPOSITORY}={}", run.repository_id))
        .arg("--label")
        .arg(format!(
            "{LABEL_REPOSITORY_IDENTITY}={}",
            run.repository_identity
        ))
        .arg("--label")
        .arg(format!("{LABEL_STATE}={}", run.state_token))
        .arg("--")
        .arg("/usr/bin/env");
    for argument in environment::env_command_arguments(&environment::worker_values(run.worker_home))
    {
        command.arg(argument);
    }
    command.arg(program);
    command.args(arguments);

    let output = command.output().map_err(|source| Error::Io {
        action: "start hc implementer terminal",
        path: "hc".into(),
        source,
    })?;
    if !output.status.success() {
        return Err(Error::Herdr {
            action: "run",
            detail: bounded_detail(&output.stdout, &output.stderr),
        });
    }
    let value = parse_json(&output.stdout).ok_or_else(|| Error::Herdr {
        action: "run",
        detail: "hc returned no readable JSON".to_owned(),
    })?;
    if let Some(name) = value.get("name").and_then(Value::as_str) {
        if name != run.terminal {
            return Err(Error::Herdr {
                action: "run",
                detail: format!("hc reported terminal {name} instead of {}", run.terminal),
            });
        }
    }
    Ok(())
}

pub fn wait(terminal: &str, seconds: u64) -> Result<WaitOutcome> {
    let output = Command::new("hc")
        .args(["wait", terminal, "--json", "--timeout"])
        .arg(seconds.to_string())
        .output()
        .map_err(|source| Error::Io {
            action: "wait on hc implementer terminal",
            path: "hc".into(),
            source,
        })?;
    if !output.status.success() {
        return Err(Error::Herdr {
            action: "wait",
            detail: bounded_detail(&output.stdout, &output.stderr),
        });
    }
    let value = parse_json(&output.stdout).ok_or_else(|| Error::Herdr {
        action: "wait",
        detail: "hc returned no readable JSON".to_owned(),
    })?;
    let Some(ended) = value.get("ended").and_then(Value::as_bool) else {
        return Err(Error::Herdr {
            action: "wait",
            detail: "hc result did not contain ended".to_owned(),
        });
    };
    Ok(WaitOutcome {
        ended,
        status: value
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned),
        exit_code: value.get("exit_code").and_then(Value::as_i64),
    })
}

/// Remove only the terminal carrying this state, Repository, and activation.
pub fn cleanup(identity: &TerminalIdentity<'_>) -> Result<()> {
    let terminal = identity.terminal;
    let output = Command::new("hc")
        .args(["get", terminal, "--json"])
        .output()
        .map_err(|source| Error::Io {
            action: "inspect hc implementer terminal",
            path: "hc".into(),
            source,
        })?;
    if !output.status.success() {
        let detail = bounded_detail(&output.stdout, &output.stderr);
        if detail.contains("not_found") {
            return Ok(());
        }
        return Err(Error::Herdr {
            action: "get",
            detail,
        });
    }
    let value = parse_json(&output.stdout).ok_or_else(|| Error::Herdr {
        action: "get",
        detail: "hc returned no readable JSON".to_owned(),
    })?;
    let labels = value.get("labels").and_then(Value::as_object);
    let owner = labels
        .and_then(|labels| labels.get(LABEL_OWNER))
        .and_then(Value::as_str);
    let label_task = labels
        .and_then(|labels| labels.get(LABEL_TASK))
        .and_then(Value::as_str);
    let label_activation = labels
        .and_then(|labels| labels.get(LABEL_ACTIVATION))
        .and_then(Value::as_str);
    let label_state = labels
        .and_then(|labels| labels.get(LABEL_STATE))
        .and_then(Value::as_str);
    let label_repository = labels
        .and_then(|labels| labels.get(LABEL_REPOSITORY))
        .and_then(Value::as_str);
    let label_repository_identity = labels
        .and_then(|labels| labels.get(LABEL_REPOSITORY_IDENTITY))
        .and_then(Value::as_str);
    let expected_activation = identity.activation.to_string();
    if owner != Some(LABEL_OWNER_VALUE)
        || label_task != Some(identity.task_id)
        || label_activation != Some(expected_activation.as_str())
        || label_state != Some(identity.state_token)
        || label_repository != Some(identity.repository_id)
        || label_repository_identity != Some(identity.repository_identity)
    {
        return Err(Error::TerminalOwnershipMismatch {
            terminal: terminal.to_owned(),
            detail: "the terminal does not carry this state, Repository, and activation".to_owned(),
        });
    }

    let killed = Command::new("hc")
        .args(["kill", terminal])
        .output()
        .map_err(|source| Error::Io {
            action: "kill hc implementer terminal",
            path: "hc".into(),
            source,
        })?;
    if !killed.status.success()
        && !bounded_detail(&killed.stdout, &killed.stderr).contains("not_found")
    {
        return Err(Error::Herdr {
            action: "kill",
            detail: bounded_detail(&killed.stdout, &killed.stderr),
        });
    }

    let removed = Command::new("hc")
        .args(["rm", terminal])
        .output()
        .map_err(|source| Error::Io {
            action: "remove hc implementer terminal",
            path: "hc".into(),
            source,
        })?;
    if !removed.status.success()
        && !bounded_detail(&removed.stdout, &removed.stderr).contains("not_found")
    {
        return Err(Error::Herdr {
            action: "rm",
            detail: bounded_detail(&removed.stdout, &removed.stderr),
        });
    }
    Ok(())
}

fn parse_json(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice(bytes).ok()
}

fn bounded_detail(stdout: &[u8], stderr: &[u8]) -> String {
    let mut detail = String::from_utf8_lossy(stderr).trim().to_owned();
    if detail.is_empty() {
        detail = String::from_utf8_lossy(stdout).trim().to_owned();
    }
    detail.chars().take(2000).collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn terminal_names_are_deterministic_and_scope_bound() {
        let first = terminal_name(Path::new("/state/a"), "repo", "task-1", 3);
        assert!(first.len() <= MAX_TERMINAL_NAME);
        assert_eq!(
            first,
            terminal_name(Path::new("/state/a"), "repo", "task-1", 3)
        );
        assert_ne!(
            first,
            terminal_name(Path::new("/state/b"), "repo", "task-1", 3)
        );
        assert_ne!(
            first,
            terminal_name(Path::new("/state/a"), "other", "task-1", 3)
        );
        assert_ne!(
            first,
            terminal_name(Path::new("/state/a"), "repo", "task-2", 3)
        );
        assert_ne!(
            first,
            terminal_name(Path::new("/state/a"), "repo", "task-1", 4)
        );
        let long = terminal_name(Path::new("/state/a"), "repo", &"a".repeat(128), 12);
        assert!(long.len() <= MAX_TERMINAL_NAME);
        assert!(long.bytes().all(|byte| byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || byte == b'-'
            || byte == b'_'));
    }

    #[test]
    fn maximum_state_token_is_bounded() {
        let token = state_token(Path::new("/state/a"));
        assert_eq!(token.len(), 16);
        assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
}
