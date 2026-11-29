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

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskAuthorization {
    #[serde(default)]
    pub merge: bool,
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
    #[serde(default)]
    pub authorization: TaskAuthorization,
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
    pub authorization: TaskAuthorization,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckCommand {
    pub command: String,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

impl CheckCommand {
    pub fn validate(&self, field: &str) -> Result<()> {
        validate_non_blank(&format!("{field}.command"), &self.command)?;
        if self.timeout_seconds == Some(0) {
            return Err(Error::Validation(format!(
                "{field}.timeoutSeconds must be greater than zero"
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryChecksInput {
    pub project_check: CheckCommand,
    #[serde(default)]
    pub acceptance_checks: Vec<CheckCommand>,
}

impl RepositoryChecksInput {
    pub fn validate(&self) -> Result<()> {
        self.project_check.validate("projectCheck")?;
        for (index, check) in self.acceptance_checks.iter().enumerate() {
            check.validate(&format!("acceptanceChecks[{index}]"))?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryChecksRecord {
    pub repository_id: String,
    pub project_check: CheckCommand,
    pub acceptance_checks: Vec<CheckCommand>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LauncherConfig {
    #[serde(default = "default_launcher_kind")]
    pub kind: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            kind: default_launcher_kind(),
            model: None,
            timeout_seconds: None,
        }
    }
}

impl LauncherConfig {
    pub fn validate(&self) -> Result<()> {
        if self.kind != SUPPORTED_LAUNCHER {
            return Err(Error::Validation(format!(
                "launcher kind '{}' is not supported; only '{SUPPORTED_LAUNCHER}' provides the required native write sandbox",
                self.kind
            )));
        }
        if let Some(model) = self.model.as_deref() {
            validate_non_blank("launcher.model", model)?;
        }
        if self.timeout_seconds == Some(0) {
            return Err(Error::Validation(
                "launcher.timeoutSeconds must be greater than zero".to_owned(),
            ));
        }
        Ok(())
    }
}

pub const SUPPORTED_LAUNCHER: &str = "codex";
const DEFAULT_LAUNCHER_TIMEOUT_SECONDS: u64 = 3_600;

pub fn launcher_timeout(launcher: &LauncherConfig) -> u64 {
    launcher
        .timeout_seconds
        .unwrap_or(DEFAULT_LAUNCHER_TIMEOUT_SECONDS)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivationRecord {
    pub id: i64,
    pub task_id: String,
    pub repository_id: String,
    pub purpose: String,
    pub state: String,
    pub terminal_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    pub checks: Vec<CheckResult>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckResult {
    pub kind: String,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
    pub tracked_changes: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrustedReviewer {
    pub id: u64,
    pub login: String,
}

impl TrustedReviewer {
    fn validate(&self, field: &str) -> Result<()> {
        if self.id == 0 {
            return Err(Error::Validation(format!(
                "{field}.id must be a positive GitHub actor id"
            )));
        }
        validate_non_blank(&format!("{field}.login"), &self.login)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryDeliveryInput {
    #[serde(default)]
    pub trusted_reviewers: Vec<TrustedReviewer>,
    #[serde(default)]
    pub required_checks: Vec<String>,
    #[serde(default)]
    pub orchestrator_terminal: Option<String>,
}

impl RepositoryDeliveryInput {
    pub fn validate(&self) -> Result<()> {
        for (index, reviewer) in self.trusted_reviewers.iter().enumerate() {
            reviewer.validate(&format!("trustedReviewers[{index}]"))?;
        }
        for (index, check) in self.required_checks.iter().enumerate() {
            validate_non_blank(&format!("requiredChecks[{index}]"), check)?;
        }
        if let Some(terminal) = self.orchestrator_terminal.as_deref() {
            validate_non_blank("orchestratorTerminal", terminal)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryDeliveryRecord {
    pub repository_id: String,
    pub trusted_reviewers: Vec<TrustedReviewer>,
    pub required_checks: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orchestrator_terminal: Option<String>,
}

pub mod delivery_state {
    pub const PUSHED: &str = "pushed";
    pub const AWAITING_REVIEW: &str = "awaiting_review";
    pub const AWAITING_CHECKS: &str = "awaiting_checks";
    pub const AWAITING_DECISION: &str = "awaiting_decision";
    pub const REVIEWED_PR: &str = "reviewed_pr";
    pub const MERGED: &str = "merged";
    pub const BLOCKED: &str = "blocked";
}

pub mod decision {
    pub const MERGE: &str = "merge";
    pub const REPAIR: &str = "repair";
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryRecord {
    pub task_id: String,
    pub repository_id: String,
    pub branch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub reviews: Vec<DeliveryReviewRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<DeliveryDecisionRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_decision: Option<PendingDecisionRecord>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryReviewRecord {
    pub sha: String,
    pub review_id: i64,
    pub state: String,
    pub author_id: u64,
    pub author_login: String,
    pub trusted: bool,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryDecisionRecord {
    pub sha: String,
    pub review_id: i64,
    pub decision: String,
    pub rationale: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingDecisionRecord {
    pub sha: String,
    pub review_id: i64,
    pub payload_path: String,
    pub woken: bool,
}

#[derive(Debug, Clone)]
pub struct ReviewFeedback {
    pub sha: String,
    pub review_id: i64,
    pub state: String,
    pub author_login: String,
    pub body: String,
    pub comments: Vec<ReviewCommentEvidence>,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct ReviewCommentEvidence {
    pub path: String,
    pub line: Option<u64>,
    pub body: String,
}

impl ReviewFeedback {
    pub fn notice(&self) -> String {
        format!(
            "Review {} ({}) by {} on {}.",
            self.review_id, self.state, self.author_login, self.sha
        )
    }
}

pub mod activation_purpose {
    pub const IMPLEMENTATION: &str = "implementation";
    pub const REPAIR: &str = "repair";
}

#[derive(Debug, Clone)]
pub struct ActivationSeed {
    pub purpose: String,
    pub source_sha: String,
    pub review_id: Option<i64>,
}

pub mod activation_state {
    pub const RUNNING: &str = "running";
    pub const CHECKING: &str = "checking";
    pub const CANCELLING: &str = "cancelling";
    pub const ACCEPTED: &str = "accepted";
    pub const FAILED: &str = "failed";
    pub const CANCELLED: &str = "cancelled";
    pub const TIMED_OUT: &str = "timed_out";
}

fn default_launcher_kind() -> String {
    SUPPORTED_LAUNCHER.to_owned()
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
