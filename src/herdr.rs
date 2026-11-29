//! The `hc` terminal boundary.
//!
//! `hc` owns process lifecycle and the Desktop view. This module only starts,
//! observes, and reclaims Usine's own deterministically named terminal. PTY
//! text and reported status are observations, never Candidate evidence.

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

use crate::environment;
use crate::error::{Error, Result};

const NAME_PREFIX: &str = "usine-";
const MAX_TERMINAL_NAME: usize = 32;
pub const LABEL_OWNER: &str = "usine";
pub const LABEL_OWNER_VALUE: &str = "implementer";
pub const LABEL_TASK: &str = "usine-task";
pub const LABEL_ACTIVATION: &str = "usine-activation";
pub const LABEL_REPOSITORY: &str = "usine-repository";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitOutcome {
    pub ended: bool,
    pub status: Option<String>,
    pub exit_code: Option<i64>,
}

/// A deterministic, `hc`-safe name bounded to 32 characters.
pub fn terminal_name(task_id: &str, activation: i64) -> String {
    let simple = format!("{NAME_PREFIX}{task_id}-{activation}");
    if simple.len() <= MAX_TERMINAL_NAME
        && simple.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
    {
        return simple;
    }

    let safe: String = task_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let hash = fnv1a32(task_id.as_bytes());
    let activation = activation.to_string();
    let reserved = NAME_PREFIX.len() + 1 + 8 + 1 + activation.len();
    let available = MAX_TERMINAL_NAME.saturating_sub(reserved);
    let prefix: String = safe.chars().take(available).collect();
    format!("{NAME_PREFIX}{prefix}-{hash:08x}-{activation}")
}

fn fnv1a32(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c_9dc5_u32;
    for byte in bytes {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

pub struct ImplementerRun<'a> {
    pub terminal: &'a str,
    pub worktree: &'a Path,
    pub worker_home: &'a Path,
    pub repository_id: &'a str,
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
        .arg("--")
        .arg("/usr/bin/env");
    for argument in
        environment::env_command_arguments(&environment::isolated_values(run.worker_home))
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

/// Remove only the terminal carrying this Task's activation labels.
pub fn cleanup(terminal: &str, task_id: &str, activation: i64) -> Result<()> {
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
    if owner != Some(LABEL_OWNER_VALUE)
        || label_task != Some(task_id)
        || label_activation != Some(activation.to_string().as_str())
    {
        return Err(Error::TerminalOwnershipMismatch {
            terminal: terminal.to_owned(),
            detail: "the terminal does not carry this Task activation's Usine labels".to_owned(),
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
    fn terminal_names_are_deterministic_and_hc_safe() {
        assert_eq!(terminal_name("task-1", 3), "usine-task-1-3");
        let long = terminal_name(&"a".repeat(128), 12);
        assert!(long.len() <= MAX_TERMINAL_NAME);
        assert_eq!(long, terminal_name(&"a".repeat(128), 12));
        let upper = terminal_name("Task.One", 1);
        assert!(upper.len() <= MAX_TERMINAL_NAME);
        assert!(upper.bytes().all(|byte| byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || byte == b'-'
            || byte == b'_'));
        assert_ne!(terminal_name("Task.One", 1), terminal_name("task-one", 1));
    }
}
