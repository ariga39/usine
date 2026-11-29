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

/// Input document for `usine repository register`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct RegistrationInput {
    pub id: String,
    pub path: String,
    pub owner: String,
    pub name: String,
    pub base_branch: String,
}

impl RegistrationInput {
    pub fn validate(&self) -> Result<()> {
        validate_identifier(&self.id).map_err(Error::InvalidRegistration)?;
        validate_text("path", &self.path, 4096).map_err(Error::InvalidRegistration)?;
        validate_label("owner", &self.owner).map_err(Error::InvalidRegistration)?;
        validate_label("name", &self.name).map_err(Error::InvalidRegistration)?;
        validate_label("baseBranch", &self.base_branch).map_err(Error::InvalidRegistration)?;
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
}

impl TaskStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "admitted" => Some(Self::Admitted),
            _ => None,
        }
    }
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
