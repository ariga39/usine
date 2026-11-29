//! Durable registration, Task, and writer-lease shapes.
//!
//! These are the only persisted concepts in the R1-1 slice. Later slices add
//! roles and gates with their first real caller rather than reserving fields
//! here.

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

pub const EXACT_SHA_LEN: usize = 40;
const MAX_IDENTIFIER_LEN: usize = 128;
const MAX_LABEL_LEN: usize = 200;
const MAX_INSTRUCTIONS_LEN: usize = 64 * 1024;
const MAX_ACCEPTANCE_ITEMS: usize = 100;
const MAX_CHECKS: usize = 32;
const MAX_CHECK_COMMAND_LEN: usize = 4096;
const MAX_CHECK_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;

/// The Repository-owned command that must pass before acceptance checks run.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ProjectCheck {
    pub command: String,
    pub timeout_ms: u64,
}

/// One additional host-owned command run against the exact Candidate.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct AcceptanceCheck {
    pub id: String,
    pub command: String,
    pub timeout_ms: u64,
}

/// A full lowercase Git object name. Abbreviations and uppercase hex are not
/// accepted because every later exact-SHA comparison depends on this shape.
pub fn is_exact_sha(value: &str) -> bool {
    value.len() == EXACT_SHA_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

pub fn validate_identifier(value: &str) -> std::result::Result<(), String> {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return Err("must not be empty".to_owned());
    };
    if !first.is_ascii_alphanumeric() {
        return Err("must start with an ASCII letter or digit".to_owned());
    }
    if value.len() > MAX_IDENTIFIER_LEN {
        return Err(format!("must be at most {MAX_IDENTIFIER_LEN} bytes"));
    }
    if !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')) {
        return Err("may contain only ASCII letters, digits, '.', '_', and '-'".to_owned());
    }
    Ok(())
}

fn validate_label(field: &str, value: &str) -> std::result::Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{field} must not be blank"));
    }
    if value.len() > MAX_LABEL_LEN {
        return Err(format!("{field} must be at most {MAX_LABEL_LEN} bytes"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{field} must not contain control characters"));
    }
    Ok(())
}

fn validate_text(field: &str, value: &str, max_len: usize) -> std::result::Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{field} must not be blank"));
    }
    if value.len() > max_len {
        return Err(format!("{field} must be at most {max_len} bytes"));
    }
    Ok(())
}

fn validate_check_command(
    field: &str,
    command: &str,
    timeout_ms: u64,
) -> std::result::Result<(), String> {
    validate_text(field, command, MAX_CHECK_COMMAND_LEN)?;
    if timeout_ms == 0 {
        return Err(format!("{field} timeoutMs must be positive"));
    }
    if timeout_ms > MAX_CHECK_TIMEOUT_MS {
        return Err(format!(
            "{field} timeoutMs must be at most {MAX_CHECK_TIMEOUT_MS}"
        ));
    }
    Ok(())
}

fn validate_check_set(
    project_check: Option<&ProjectCheck>,
    acceptance_checks: &[AcceptanceCheck],
) -> std::result::Result<(), String> {
    if project_check.is_none() && !acceptance_checks.is_empty() {
        return Err("projectCheck is required when acceptanceChecks are present".to_owned());
    }
    if let Some(check) = project_check {
        validate_check_command("projectCheck", &check.command, check.timeout_ms)?;
    }
    if acceptance_checks.len() > MAX_CHECKS {
        return Err(format!(
            "acceptanceChecks must contain at most {MAX_CHECKS} items"
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for check in acceptance_checks {
        validate_identifier(&check.id)?;
        if !seen.insert(check.id.as_str()) {
            return Err(format!(
                "acceptanceChecks contains duplicate id {}",
                check.id
            ));
        }
        validate_check_command("acceptanceChecks command", &check.command, check.timeout_ms)?;
    }
    Ok(())
}

/// Input document for `usine repository register`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct RegistrationInput {
    pub id: String,
    pub path: String,
    pub owner: String,
    pub name: String,
    pub base_branch: String,
    #[serde(default)]
    pub project_check: Option<ProjectCheck>,
    #[serde(default)]
    pub acceptance_checks: Vec<AcceptanceCheck>,
}

impl RegistrationInput {
    pub fn validate(&self) -> Result<()> {
        validate_identifier(&self.id).map_err(Error::InvalidRegistration)?;
        validate_text("path", &self.path, 4096).map_err(Error::InvalidRegistration)?;
        validate_label("owner", &self.owner).map_err(Error::InvalidRegistration)?;
        validate_label("name", &self.name).map_err(Error::InvalidRegistration)?;
        validate_label("baseBranch", &self.base_branch).map_err(Error::InvalidRegistration)?;
        validate_check_set(self.project_check.as_ref(), &self.acceptance_checks)
            .map_err(Error::InvalidRegistration)?;
        Ok(())
    }
}

/// A registered Repository. `path` is canonical and absolute.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Repository {
    pub id: String,
    pub path: String,
    pub owner: String,
    pub name: String,
    pub base_branch: String,
    pub project_check: Option<ProjectCheck>,
    pub acceptance_checks: Vec<AcceptanceCheck>,
    pub registered_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryView {
    #[serde(flatten)]
    pub repository: Repository,
    pub active_task_id: Option<String>,
}

/// Input document for `usine task submit`.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TaskContract {
    pub id: String,
    pub repository_id: String,
    pub base_sha: String,
    pub instructions: String,
    #[serde(default)]
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub non_goals: Vec<String>,
}

impl TaskContract {
    pub fn validate(&self) -> Result<()> {
        validate_identifier(&self.id).map_err(Error::InvalidTaskContract)?;
        validate_identifier(&self.repository_id).map_err(Error::InvalidTaskContract)?;
        if !is_exact_sha(&self.base_sha) {
            return Err(Error::InvalidTaskContract(
                "baseSha must be a full lowercase 40-character commit SHA".to_owned(),
            ));
        }
        validate_text("instructions", &self.instructions, MAX_INSTRUCTIONS_LEN)
            .map_err(Error::InvalidTaskContract)?;
        if self.acceptance.is_empty() {
            return Err(Error::InvalidTaskContract(
                "acceptance must contain at least one item".to_owned(),
            ));
        }
        if self.acceptance.len() > MAX_ACCEPTANCE_ITEMS {
            return Err(Error::InvalidTaskContract(format!(
                "acceptance must contain at most {MAX_ACCEPTANCE_ITEMS} items"
            )));
        }
        for item in &self.acceptance {
            validate_text("acceptance item", item, 4096).map_err(Error::InvalidTaskContract)?;
        }
        for item in &self.non_goals {
            validate_text("nonGoals item", item, 4096).map_err(Error::InvalidTaskContract)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Admitted,
    Candidate,
    Checked,
}

impl TaskStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::Candidate => "candidate",
            Self::Checked => "checked",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "admitted" => Some(Self::Admitted),
            "candidate" => Some(Self::Candidate),
            "checked" => Some(Self::Checked),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActivationStatus {
    Preparing,
    Running,
    Candidate,
    Checking,
    Checked,
    Failed,
    Cancelled,
    TimedOut,
}

impl ActivationStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Running => "running",
            Self::Candidate => "candidate",
            Self::Checking => "checking",
            Self::Checked => "checked",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "preparing" => Some(Self::Preparing),
            "running" => Some(Self::Running),
            "candidate" => Some(Self::Candidate),
            "checking" => Some(Self::Checking),
            "checked" => Some(Self::Checked),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "timed_out" => Some(Self::TimedOut),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    Project,
    Acceptance,
}

impl CheckKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Acceptance => "acceptance",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "project" => Some(Self::Project),
            "acceptance" => Some(Self::Acceptance),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Passed,
    Failed,
    TimedOut,
}

impl CheckStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "passed" => Some(Self::Passed),
            "failed" => Some(Self::Failed),
            "timed_out" => Some(Self::TimedOut),
            _ => None,
        }
    }
}

/// One implementer activation. Its exact Candidate SHA is recorded only after
/// the host verified the writer worktree.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Activation {
    pub task_id: String,
    pub number: i64,
    pub terminal: String,
    pub worktree: String,
    pub base_sha: String,
    pub status: ActivationStatus,
    pub candidate_sha: Option<String>,
    pub error: Option<String>,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

/// A bounded host check result for one exact Candidate SHA.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CheckResult {
    pub task_id: String,
    pub activation: i64,
    pub candidate_sha: String,
    pub kind: CheckKind,
    pub name: String,
    pub command: String,
    pub status: CheckStatus,
    pub exit_code: Option<i64>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: i64,
    pub created_at_ms: i64,
}

/// One admitted Task. Its contract fields are immutable.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    pub repository_id: String,
    pub base_sha: String,
    pub instructions: String,
    pub acceptance: Vec<String>,
    pub non_goals: Vec<String>,
    pub status: TaskStatus,
    pub admitted_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Lease {
    pub repository_id: String,
    pub task_id: String,
    pub acquired_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TaskView {
    #[serde(flatten)]
    pub task: Task,
    pub lease: Option<Lease>,
    pub activation: Option<Activation>,
    pub checks: Vec<CheckResult>,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn exact_sha_rejects_short_uppercase_and_non_hex_values() {
        assert!(is_exact_sha("0123456789abcdef0123456789abcdef01234567"));
        assert!(!is_exact_sha("0123456789abcdef0123456789abcdef0123456"));
        assert!(!is_exact_sha("0123456789abcdef0123456789abcdef012345678"));
        assert!(!is_exact_sha("0123456789ABCDEF0123456789abcdef01234567"));
        assert!(!is_exact_sha("0123456789abcdef0123456789abcdef0123456g"));
        assert!(!is_exact_sha(""));
    }

    #[test]
    fn identifiers_are_bounded_and_path_like_values_are_not_accepted() {
        assert!(validate_identifier("task-1").is_ok());
        assert!(validate_identifier("a").is_ok());
        assert!(validate_identifier("../task").is_err());
        assert!(validate_identifier("-task").is_err());
        assert!(validate_identifier("").is_err());
        assert!(validate_identifier(&"a".repeat(129)).is_err());
    }
}
