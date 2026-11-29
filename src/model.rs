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
const MAX_TRUSTED_REVIEWERS: usize = 32;
const MAX_PIPELINE_CHECKS: usize = 32;
pub const MAX_REVIEW_BODY_CHARS: usize = 8_000;
pub const MAX_FEEDBACK_COMMENTS: usize = 20;
pub const MAX_FEEDBACK_BODY_CHARS: usize = 4_000;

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

/// How a trusted native review identity is proved.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum TrustedReviewerKind {
    /// A non-Bot GitHub user, trusted by stable numeric user ID.
    User,
    /// A GitHub Bot user, trusted by stable numeric user ID and canonical login.
    Bot,
    /// A GitHub App, trusted by App ID or by resolving the canonical Bot login
    /// through bounded GitHub App metadata.
    App,
}

/// One GitHub-native review identity trusted for delivery.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TrustedReviewer {
    pub kind: TrustedReviewerKind,
    pub id: u64,
    #[serde(default)]
    pub login: Option<String>,
}

impl TrustedReviewer {
    fn validate(&self) -> std::result::Result<(), String> {
        if self.id == 0 {
            return Err("trustedReviewers id must be positive".to_owned());
        }
        match self.kind {
            TrustedReviewerKind::User => {
                if self.login.is_some() {
                    return Err(
                        "trustedReviewers user entries do not accept login; trust is by user ID"
                            .to_owned(),
                    );
                }
            }
            TrustedReviewerKind::Bot => {
                let login = self.login.as_deref().ok_or_else(|| {
                    "trustedReviewers bot entries require the canonical [bot] login".to_owned()
                })?;
                validate_bot_login(login)?;
            }
            TrustedReviewerKind::App => {
                if let Some(login) = self.login.as_deref() {
                    validate_bot_login(login)?;
                }
            }
        }
        Ok(())
    }
}

fn validate_bot_login(login: &str) -> std::result::Result<(), String> {
    validate_label("trustedReviewers login", login)?;
    if !login.ends_with("[bot]") || login.len() <= "[bot]".len() {
        return Err("trustedReviewers login must be a canonical [bot] login".to_owned());
    }
    Ok(())
}

fn validate_trusted_reviewers(reviewers: &[TrustedReviewer]) -> std::result::Result<(), String> {
    if reviewers.len() > MAX_TRUSTED_REVIEWERS {
        return Err(format!(
            "trustedReviewers must contain at most {MAX_TRUSTED_REVIEWERS} entries"
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for reviewer in reviewers {
        reviewer.validate()?;
        if !seen.insert((reviewer.kind, reviewer.id)) {
            return Err(format!(
                "trustedReviewers contains duplicate identity {}",
                reviewer.id
            ));
        }
    }
    Ok(())
}

fn validate_pipeline_checks(checks: &[String]) -> std::result::Result<(), String> {
    if checks.len() > MAX_PIPELINE_CHECKS {
        return Err(format!(
            "pipelineChecks must contain at most {MAX_PIPELINE_CHECKS} entries"
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for name in checks {
        validate_label("pipelineChecks entry", name)?;
        if !seen.insert(name.as_str()) {
            return Err(format!("pipelineChecks contains duplicate name {name}"));
        }
    }
    Ok(())
}

fn validate_merge_method(method: &str) -> std::result::Result<(), String> {
    if matches!(method, "merge" | "squash" | "rebase") {
        Ok(())
    } else {
        Err("mergeMethod must be one of merge, squash, or rebase".to_owned())
    }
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
    #[serde(default)]
    pub trusted_reviewers: Vec<TrustedReviewer>,
    #[serde(default)]
    pub pipeline_checks: Vec<String>,
    #[serde(default = "default_merge_method")]
    pub merge_method: String,
}

pub fn default_merge_method() -> String {
    "merge".to_owned()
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
        validate_trusted_reviewers(&self.trusted_reviewers).map_err(Error::InvalidRegistration)?;
        validate_pipeline_checks(&self.pipeline_checks).map_err(Error::InvalidRegistration)?;
        validate_merge_method(&self.merge_method).map_err(Error::InvalidRegistration)?;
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
    pub trusted_reviewers: Vec<TrustedReviewer>,
    pub pipeline_checks: Vec<String>,
    pub merge_method: String,
    pub registered_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryView {
    #[serde(flatten)]
    pub repository: Repository,
    pub active_task_id: Option<String>,
}

/// Frozen delivery authority from the admitted Task Contract. Merge is never
/// implied by delivery or by an orchestrator decision.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TaskAuthorization {
    #[serde(default)]
    pub merge: bool,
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
    #[serde(default)]
    pub authorization: TaskAuthorization,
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
    ReviewedPr,
    Merged,
}

impl TaskStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::Candidate => "candidate",
            Self::Checked => "checked",
            Self::ReviewedPr => "reviewed_pr",
            Self::Merged => "merged",
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::ReviewedPr | Self::Merged)
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "admitted" => Some(Self::Admitted),
            "candidate" => Some(Self::Candidate),
            "checked" => Some(Self::Checked),
            "reviewed_pr" => Some(Self::ReviewedPr),
            "merged" => Some(Self::Merged),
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

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActivationPurpose {
    Implement,
    Repair,
}

impl ActivationPurpose {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Implement => "implement",
            Self::Repair => "repair",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "implement" => Some(Self::Implement),
            "repair" => Some(Self::Repair),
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
    pub purpose: ActivationPurpose,
    pub review_id: Option<i64>,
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

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Approved,
    ChangesRequested,
    Commented,
}

impl ReviewVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ChangesRequested => "changes_requested",
            Self::Commented => "commented",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "approved" => Some(Self::Approved),
            "changes_requested" => Some(Self::ChangesRequested),
            "commented" => Some(Self::Commented),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryDecision {
    Repair,
    Merge,
}

impl DeliveryDecision {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Repair => "repair",
            Self::Merge => "merge",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "repair" => Some(Self::Repair),
            "merge" => Some(Self::Merge),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DecisionSource {
    Policy,
    Operator,
}

impl DecisionSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Policy => "policy",
            Self::Operator => "operator",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "policy" => Some(Self::Policy),
            "operator" => Some(Self::Operator),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Pushed,
    AwaitingChecks,
    AwaitingReview,
    AwaitingDecision,
    Approved,
    ReviewedPr,
    Merged,
}

impl DeliveryState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pushed => "pushed",
            Self::AwaitingChecks => "awaiting_checks",
            Self::AwaitingReview => "awaiting_review",
            Self::AwaitingDecision => "awaiting_decision",
            Self::Approved => "approved",
            Self::ReviewedPr => "reviewed_pr",
            Self::Merged => "merged",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pushed" => Some(Self::Pushed),
            "awaiting_checks" => Some(Self::AwaitingChecks),
            "awaiting_review" => Some(Self::AwaitingReview),
            "awaiting_decision" => Some(Self::AwaitingDecision),
            "approved" => Some(Self::Approved),
            "reviewed_pr" => Some(Self::ReviewedPr),
            "merged" => Some(Self::Merged),
            _ => None,
        }
    }
}

/// One bounded inline review comment belonging to the actionable review.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct InlineComment {
    pub id: i64,
    pub path: String,
    pub line: Option<i64>,
    pub body: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DeliveryCheck {
    pub name: String,
    pub state: String,
    pub detail: Option<String>,
}

/// Current delivery facts for one Task. It is a projection of the live PR,
/// selected checks, and the actionable trusted review, not a review-thread
/// ledger.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Delivery {
    pub task_id: String,
    pub candidate_sha: String,
    pub branch: String,
    pub pr_number: Option<i64>,
    pub pr_url: Option<String>,
    pub head_sha: Option<String>,
    pub state: DeliveryState,
    pub checks: Vec<DeliveryCheck>,
    pub review_id: Option<i64>,
    pub review_state: Option<ReviewVerdict>,
    pub review_body: Option<String>,
    pub feedback: Vec<InlineComment>,
    pub decision: Option<DeliveryDecision>,
    pub decision_source: Option<DecisionSource>,
    pub merged_commit_sha: Option<String>,
    pub updated_at_ms: i64,
}

/// Durable deduplication and decision fact for one actionable review at one
/// exact candidate SHA.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReviewDecisionRecord {
    pub task_id: String,
    pub candidate_sha: String,
    pub review_id: i64,
    pub review_state: ReviewVerdict,
    pub body: String,
    pub feedback: Vec<InlineComment>,
    pub decision: Option<DeliveryDecision>,
    pub decision_source: Option<DecisionSource>,
    pub wake_started_at_ms: Option<i64>,
    pub repair_activation: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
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
    pub merge_authorized: bool,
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
    pub delivery: Option<Delivery>,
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

    #[test]
    fn trusted_reviewer_shapes_are_explicit() {
        let user: TrustedReviewer =
            serde_json::from_str(r#"{"kind":"user","id":12}"#).expect("user");
        assert!(user.validate().is_ok());

        let bot: TrustedReviewer =
            serde_json::from_str(r#"{"kind":"bot","id":13,"login":"reviewers[bot]"}"#)
                .expect("bot");
        assert!(bot.validate().is_ok());

        let app: TrustedReviewer =
            serde_json::from_str(r#"{"kind":"app","id":14,"login":"reviewers[bot]"}"#)
                .expect("app");
        assert!(app.validate().is_ok());

        let missing_login: TrustedReviewer =
            serde_json::from_str(r#"{"kind":"bot","id":13}"#).expect("bot");
        assert!(missing_login.validate().is_err());

        let non_bot_login: TrustedReviewer =
            serde_json::from_str(r#"{"kind":"app","id":14,"login":"reviewers"}"#).expect("app");
        assert!(non_bot_login.validate().is_err());

        let zero: TrustedReviewer =
            serde_json::from_str(r#"{"kind":"user","id":0}"#).expect("user");
        assert!(zero.validate().is_err());
    }

    #[test]
    fn legacy_task_contracts_default_merge_authority_to_false() {
        let legacy: TaskContract = serde_json::from_str(
            r#"{
                "id":"task-1",
                "repositoryId":"alpha",
                "baseSha":"0123456789abcdef0123456789abcdef01234567",
                "instructions":"Implement the change.",
                "acceptance":["The checks pass"]
            }"#,
        )
        .expect("legacy contract");
        assert!(!legacy.authorization.merge);

        let authorized: TaskContract = serde_json::from_str(
            r#"{
                "id":"task-1",
                "repositoryId":"alpha",
                "baseSha":"0123456789abcdef0123456789abcdef01234567",
                "instructions":"Implement the change.",
                "acceptance":["The checks pass"],
                "authorization":{"merge":true}
            }"#,
        )
        .expect("authorized contract");
        assert!(authorized.authorization.merge);
    }
}
