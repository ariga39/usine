use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

const IDENTIFIER_MAX_BYTES: usize = 128;
const EXACT_SHA_BYTES: usize = 40;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryRegistration {
    pub id: String,
    pub path: String,
    pub owner: Option<String>,
    pub name: Option<String>,
    pub base_branch: Option<String>,
}

impl RepositoryRegistration {
    pub fn validate(&self) -> Result<()> {
        validate_identifier("id", &self.id)?;
        validate_non_blank("path", &self.path)?;
        validate_optional_non_blank("owner", self.owner.as_deref())?;
        validate_optional_non_blank("name", self.name.as_deref())?;
        validate_optional_non_blank("baseBranch", self.base_branch.as_deref())?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryRecord {
    pub id: String,
    pub path: String,
    pub writer_identity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskContract {
    pub id: String,
    pub repository_id: String,
    pub base_sha: String,
    pub instructions: String,
    #[serde(default)]
    pub acceptance: Vec<String>,
}

impl TaskContract {
    pub fn validate(&self) -> Result<()> {
        validate_identifier("id", &self.id)?;
        validate_identifier("repositoryId", &self.repository_id)?;
        validate_exact_sha("baseSha", &self.base_sha)?;
        validate_non_blank("instructions", &self.instructions)?;
        for (index, criterion) in self.acceptance.iter().enumerate() {
            validate_non_blank(&format!("acceptance[{index}]"), criterion)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRecord {
    pub id: String,
    pub repository_id: String,
    pub base_sha: String,
    pub instructions: String,
    pub acceptance: Vec<String>,
}

pub fn validate_identifier(field: &str, value: &str) -> Result<()> {
    let bytes = value.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= IDENTIFIER_MAX_BYTES
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .skip(1)
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(Error::Validation(format!(
            "{field} must be a safe identifier of 1 to {IDENTIFIER_MAX_BYTES} ASCII letters, digits, dots, underscores, or hyphens, starting with a letter or digit"
        )))
    }
}

pub fn validate_exact_sha(field: &str, value: &str) -> Result<()> {
    let valid = value.len() == EXACT_SHA_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'));
    if valid {
        Ok(())
    } else {
        Err(Error::Validation(format!(
            "{field} must be a full 40-character lowercase hexadecimal commit SHA"
        )))
    }
}

pub fn validate_non_blank(field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        Err(Error::Validation(format!("{field} must not be blank")))
    } else {
        Ok(())
    }
}

fn validate_optional_non_blank(field: &str, value: Option<&str>) -> Result<()> {
    match value {
        Some(value) => validate_non_blank(field, value),
        None => Ok(()),
    }
}
