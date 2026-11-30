use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Usine database file. The legacy TypeScript database is never opened.
pub const DATABASE_FILE: &str = "usine-v3.sqlite";

const ABANDONED: &str = "abandoned";
const ACCEPTED: &str = "accepted";
const ADMITTED: &str = "admitted";
const AWAITING_DECISION: &str = "awaiting_decision";
const CANCELLED: &str = "cancelled";
const GAPS: &str = "gaps";
const INCONCLUSIVE: &str = "inconclusive";
const PUBLISHED: &str = "published";
const SATISFIED: &str = "satisfied";
const CHECKED: &str = "checked";
const FAILED: &str = "failed";
const REVIEWED_PR: &str = "reviewed_pr";
const MERGED: &str = "merged";
const RUNNING: &str = "running";
const SUCCEEDED: &str = "succeeded";
const INTERRUPTED: &str = "interrupted";
const PUBLISH: &str = "publish";
const MERGE: &str = "merge";
const BASE_SHA_LENGTH: usize = 40;
const TASK_BRANCH_PREFIX: &str = "usine";
const MAX_REPAIR_COMMENTS: usize = 50;
const MAX_REPAIR_COMMENT_LENGTH: usize = 4096;
const MAX_REPAIR_FEEDBACK_LENGTH: usize = 32 * 1024;
const MAX_CAMPAIGN_ASSESSMENT_SUMMARY: usize = 32 * 1024;
const MAX_NOTIFY_CHECK_OUTPUT: usize = 4096;
const MAX_NOTIFY_LOCAL_CHECKS: usize = 50;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS repositories (
    id         INTEGER PRIMARY KEY,
    common_dir TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS database_identity (
    id        INTEGER PRIMARY KEY CHECK (id = 1),
    namespace TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tasks (
    id            INTEGER PRIMARY KEY,
    repository_id INTEGER NOT NULL REFERENCES repositories(id),
    base_sha      TEXT NOT NULL,
    acceptance    TEXT NOT NULL,
    status        TEXT NOT NULL,
    candidate_sha TEXT,
    failure       TEXT
);

CREATE TABLE IF NOT EXISTS repository_configurations (
    repository_id          INTEGER PRIMARY KEY REFERENCES repositories(id),
    image                  TEXT NOT NULL,
    max_duration_seconds   INTEGER NOT NULL,
    project_check          TEXT NOT NULL,
    acceptance_checks      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS repository_delivery (
    repository_id     INTEGER PRIMARY KEY REFERENCES repositories(id),
    owner             TEXT NOT NULL,
    name              TEXT NOT NULL,
    base_branch       TEXT NOT NULL,
    trusted_reviewers TEXT NOT NULL,
    checks            TEXT NOT NULL,
    wake_command      TEXT
);

CREATE TABLE IF NOT EXISTS code_jobs (
    id             INTEGER PRIMARY KEY,
    repository_id  INTEGER NOT NULL REFERENCES repositories(id),
    task_id        INTEGER NOT NULL REFERENCES tasks(id),
    status         TEXT NOT NULL,
    source_sha     TEXT NOT NULL,
    candidate_sha  TEXT,
    implementer_vm TEXT NOT NULL,
    verifier_vm    TEXT NOT NULL,
    checks         TEXT NOT NULL,
    failure        TEXT,
    cleanup_pending INTEGER NOT NULL DEFAULT 0,
    created_at_ms  INTEGER NOT NULL,
    finished_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS delivery_jobs (
    id             INTEGER PRIMARY KEY,
    repository_id  INTEGER NOT NULL REFERENCES repositories(id),
    task_id        INTEGER NOT NULL REFERENCES tasks(id),
    kind           TEXT NOT NULL,
    status         TEXT NOT NULL,
    expected_sha   TEXT NOT NULL,
    pr_number      INTEGER,
    failure        TEXT,
    dispatched     INTEGER NOT NULL DEFAULT 0,
    created_at_ms  INTEGER NOT NULL,
    finished_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS notify_jobs (
    id             INTEGER PRIMARY KEY,
    repository_id  INTEGER NOT NULL REFERENCES repositories(id),
    task_id        INTEGER NOT NULL REFERENCES tasks(id),
    sha            TEXT NOT NULL,
    review_id      INTEGER NOT NULL,
    status         TEXT NOT NULL,
    payload        TEXT NOT NULL,
    failure        TEXT,
    created_at_ms  INTEGER NOT NULL,
    finished_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS task_decisions (
    task_id       INTEGER NOT NULL REFERENCES tasks(id),
    sha           TEXT NOT NULL,
    review_id     INTEGER NOT NULL,
    decision      TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (task_id, sha, review_id)
);

CREATE TABLE IF NOT EXISTS pull_requests (
    task_id     INTEGER PRIMARY KEY REFERENCES tasks(id),
    number      INTEGER NOT NULL,
    url         TEXT NOT NULL,
    state       TEXT NOT NULL,
    head_sha    TEXT NOT NULL,
    head_ref    TEXT NOT NULL,
    base_branch TEXT NOT NULL,
    merged      INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS github_reviews (
    task_id      INTEGER NOT NULL REFERENCES tasks(id),
    review_id    INTEGER NOT NULL,
    sha          TEXT NOT NULL,
    state        TEXT NOT NULL,
    author       TEXT NOT NULL,
    body         TEXT NOT NULL,
    submitted_at TEXT,
    PRIMARY KEY (task_id, review_id)
);

CREATE TABLE IF NOT EXISTS github_review_comments (
    task_id    INTEGER NOT NULL REFERENCES tasks(id),
    comment_id INTEGER NOT NULL,
    review_id  INTEGER NOT NULL,
    sha        TEXT NOT NULL,
    author     TEXT NOT NULL,
    path       TEXT NOT NULL,
    line       INTEGER,
    body       TEXT NOT NULL,
    PRIMARY KEY (task_id, comment_id)
);

CREATE TABLE IF NOT EXISTS github_check_runs (
    task_id    INTEGER NOT NULL REFERENCES tasks(id),
    sha        TEXT NOT NULL,
    name       TEXT NOT NULL,
    run_id     INTEGER NOT NULL,
    status     TEXT NOT NULL,
    conclusion TEXT,
    PRIMARY KEY (task_id, sha, name, run_id)
);

CREATE TABLE IF NOT EXISTS campaigns (
    id            INTEGER PRIMARY KEY,
    repository_id INTEGER NOT NULL REFERENCES repositories(id),
    anchor_sha    TEXT NOT NULL,
    goal          TEXT NOT NULL,
    status        TEXT NOT NULL DEFAULT 'published',
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS campaign_tasks (
    id               INTEGER PRIMARY KEY,
    campaign_id      INTEGER NOT NULL REFERENCES campaigns(id),
    proposal_key     TEXT NOT NULL,
    repository_id    INTEGER NOT NULL REFERENCES repositories(id),
    base_sha         TEXT NOT NULL,
    acceptance       TEXT NOT NULL,
    merge_authorized INTEGER NOT NULL DEFAULT 0,
    dependencies     TEXT NOT NULL,
    task_id          INTEGER REFERENCES tasks(id),
    corrective       INTEGER NOT NULL DEFAULT 0,
    resolves         TEXT,
    assessment_trigger TEXT,
    UNIQUE (campaign_id, proposal_key)
);

CREATE TABLE IF NOT EXISTS campaign_checkpoints (
    id            INTEGER PRIMARY KEY,
    campaign_id   INTEGER NOT NULL REFERENCES campaigns(id),
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS campaign_notify_jobs (
    id            INTEGER PRIMARY KEY,
    campaign_id   INTEGER NOT NULL REFERENCES campaigns(id),
    trigger       TEXT NOT NULL,
    evidence_hash TEXT NOT NULL,
    status        TEXT NOT NULL,
    payload       TEXT NOT NULL,
    failure       TEXT,
    created_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    UNIQUE (campaign_id, trigger)
);

CREATE TABLE IF NOT EXISTS campaign_assessments (
    campaign_id   INTEGER NOT NULL REFERENCES campaigns(id),
    trigger       TEXT NOT NULL,
    evidence_hash TEXT NOT NULL,
    verdict       TEXT NOT NULL,
    summary       TEXT NOT NULL,
    accepted      INTEGER NOT NULL DEFAULT 0,
    confirmed     INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (campaign_id, trigger)
);

CREATE UNIQUE INDEX IF NOT EXISTS campaign_tasks_one_task
    ON campaign_tasks(task_id) WHERE task_id IS NOT NULL;

CREATE UNIQUE INDEX IF NOT EXISTS campaign_notify_jobs_one_running
    ON campaign_notify_jobs(campaign_id) WHERE status = 'running';

CREATE UNIQUE INDEX IF NOT EXISTS code_jobs_one_running_per_repository
    ON code_jobs(repository_id) WHERE status = 'running';

CREATE UNIQUE INDEX IF NOT EXISTS delivery_jobs_one_running_per_repository
    ON delivery_jobs(repository_id) WHERE status = 'running';

CREATE UNIQUE INDEX IF NOT EXISTS notify_jobs_one_per_review
    ON notify_jobs(task_id, sha, review_id);

CREATE UNIQUE INDEX IF NOT EXISTS notify_jobs_one_running_per_repository
    ON notify_jobs(repository_id) WHERE status = 'running';
"#;

#[derive(Debug, Serialize)]
pub struct Repository {
    pub id: i64,
    pub common_dir: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Admitted,
    AwaitingDecision,
    Cancelled,
    Checked,
    Failed,
    ReviewedPr,
    Merged,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => ADMITTED,
            Self::AwaitingDecision => AWAITING_DECISION,
            Self::Cancelled => CANCELLED,
            Self::Checked => CHECKED,
            Self::Failed => FAILED,
            Self::ReviewedPr => REVIEWED_PR,
            Self::Merged => MERGED,
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            ADMITTED => Ok(Self::Admitted),
            AWAITING_DECISION => Ok(Self::AwaitingDecision),
            CANCELLED => Ok(Self::Cancelled),
            CHECKED => Ok(Self::Checked),
            FAILED => Ok(Self::Failed),
            REVIEWED_PR => Ok(Self::ReviewedPr),
            MERGED => Ok(Self::Merged),
            other => Err(Error::internal(format!(
                "unsupported task status {other} in the database"
            ))),
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Cancelled | Self::Failed | Self::ReviewedPr | Self::Merged
        )
    }
}

/// Repository delivery consent recorded on each admitted Task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAuthorization {
    pub merge: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Task {
    pub id: i64,
    pub repository_id: i64,
    pub base_sha: String,
    pub acceptance: Vec<String>,
    pub status: TaskStatus,
    pub candidate_sha: Option<String>,
    pub published_sha: Option<String>,
    pub pr_number: Option<i64>,
    pub pr_url: Option<String>,
    pub branch: Option<String>,
    pub delivery: Option<DeliverySettings>,
    pub delivery_pending: bool,
    pub authorization: TaskAuthorization,
    pub failure: Option<String>,
}

/// One Task proposal in an immutable Campaign Goal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCampaignTask {
    pub key: String,
    pub repository_id: i64,
    pub base_sha: String,
    pub acceptance: Vec<String>,
    pub authorization: TaskAuthorization,
    pub dependencies: Vec<String>,
    /// Original proposal key whose failed gap this corrective Task resolves.
    pub resolves: Option<String>,
}

/// A Goal publication request before any durable fact is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCampaign {
    pub repository_id: i64,
    pub anchor_sha: String,
    pub goal: String,
    pub proposals: Vec<NewCampaignTask>,
}

/// Lifecycle of one immutable Campaign Goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignStatus {
    Published,
    Accepted,
    Abandoned,
}

impl CampaignStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Published => PUBLISHED,
            Self::Accepted => ACCEPTED,
            Self::Abandoned => ABANDONED,
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            PUBLISHED => Ok(Self::Published),
            ACCEPTED => Ok(Self::Accepted),
            ABANDONED => Ok(Self::Abandoned),
            other => Err(Error::internal(format!(
                "unsupported campaign status {other} in the database"
            ))),
        }
    }
}

/// The responsible orchestrator's bounded verdict for one evidence frontier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignVerdict {
    Satisfied,
    Gaps,
    Inconclusive,
}

impl CampaignVerdict {
    fn as_str(self) -> &'static str {
        match self {
            Self::Satisfied => SATISFIED,
            Self::Gaps => GAPS,
            Self::Inconclusive => INCONCLUSIVE,
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            SATISFIED => Ok(Self::Satisfied),
            GAPS => Ok(Self::Gaps),
            INCONCLUSIVE => Ok(Self::Inconclusive),
            other => Err(Error::internal(format!(
                "unsupported campaign verdict {other} in the database"
            ))),
        }
    }
}

/// Exact-SHA delivery evidence recorded on one released proposal Task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CampaignDeliveryEvidence {
    pub branch: Option<String>,
    pub published_sha: Option<String>,
    pub pr_number: Option<i64>,
    pub pr_url: Option<String>,
    pub pr_state: Option<String>,
    pub pr_head_sha: Option<String>,
    pub pr_head_ref: Option<String>,
    pub pr_base_branch: Option<String>,
    pub pr_merged: bool,
}

/// One immutable Task proposal with its released Task and delivery evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CampaignTask {
    pub id: i64,
    pub key: String,
    pub repository_id: i64,
    pub base_sha: String,
    pub acceptance: Vec<String>,
    pub authorization: TaskAuthorization,
    pub dependencies: Vec<String>,
    pub corrective: bool,
    pub resolves: Option<String>,
    pub assessment_trigger: Option<String>,
    pub task_id: Option<i64>,
    pub task_status: Option<TaskStatus>,
    pub task_candidate_sha: Option<String>,
    pub task_failure: Option<String>,
    pub delivery_configured: bool,
    pub delivery_base_branch: Option<String>,
    pub required_checks: Vec<String>,
    pub delivery: Option<CampaignDeliveryEvidence>,
    pub checks: Vec<CheckEvidence>,
    pub head_checks: Vec<NotifyHeadCheck>,
}

/// One recorded assessment of an exact Campaign evidence frontier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CampaignAssessment {
    pub trigger: String,
    pub evidence_hash: String,
    pub verdict: CampaignVerdict,
    pub summary: String,
    pub accepted: bool,
    pub created_at_ms: i64,
}

/// One deduplicated Campaign assessment wakeup attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CampaignNotifyAttempt {
    pub trigger: String,
    pub evidence_hash: String,
    pub status: CodeJobStatus,
}

/// One published Campaign Goal and its Task proposals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Campaign {
    pub id: i64,
    pub repository_id: i64,
    pub anchor_sha: String,
    pub goal: String,
    pub status: CampaignStatus,
    pub created_at_ms: i64,
    pub checkpoints: Vec<i64>,
    pub assessment: Option<CampaignAssessment>,
    pub notifications: Vec<CampaignNotifyAttempt>,
    pub proposals: Vec<CampaignTask>,
}

/// One bounded evidence item delivered to the responsible orchestrator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CampaignNotifyPayload {
    pub campaign_id: i64,
    pub goal: String,
    pub trigger: String,
    pub evidence_hash: String,
    pub anchor_sha: String,
    pub proposals: Vec<CampaignTask>,
}

/// One single-shot, deduplicated Campaign assessment wakeup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CampaignNotifyJob {
    pub id: i64,
    pub campaign_id: i64,
    pub trigger: String,
    pub evidence_hash: String,
    pub status: CodeJobStatus,
    pub payload: CampaignNotifyPayload,
    pub failure: Option<String>,
    pub created_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

/// Host facts needed to release one ready Task proposal.
///
/// The proposal's `base_sha` remains the immutable publication base. When a
/// dependent follows same-repository predecessors, `same_repository_candidates`
/// names the exact merged commits its admitted Task base must contain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CampaignRelease {
    pub campaign_task_id: i64,
    pub key: String,
    pub repository_id: i64,
    pub base_sha: String,
    pub acceptance: Vec<String>,
    pub authorization: TaskAuthorization,
    pub delivery: Option<DeliverySettings>,
    pub same_repository_candidates: Vec<String>,
}

/// Stable task branch namespaced by state directory and Task identifier.
pub fn task_branch(namespace: &str, task_id: i64) -> String {
    format!("{TASK_BRANCH_PREFIX}/{namespace}/task-{task_id}")
}

/// GitHub delivery settings used by future publication and merge jobs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverySettings {
    pub owner: String,
    pub name: String,
    pub base_branch: String,
    pub trusted_reviewers: Vec<String>,
    pub checks: Vec<String>,
    /// Host command that wakes the responsible AI orchestrator for a
    /// `COMMENTED`-only review. The bounded payload is written to its stdin.
    #[serde(default)]
    pub wake_command: Option<String>,
}

impl DeliverySettings {
    pub fn validate(&self) -> Result<()> {
        validate_text("owner", &self.owner)?;
        validate_text("name", &self.name)?;
        validate_text("base_branch", &self.base_branch)?;
        for reviewer in &self.trusted_reviewers {
            validate_text("trusted_reviewers", reviewer)?;
        }
        for check in &self.checks {
            validate_text("checks", check)?;
        }
        if let Some(command) = &self.wake_command {
            validate_text("wake_command", command)?;
        }
        Ok(())
    }
}

/// One repository-owned command that must pass before acceptance checks run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectCheck {
    pub command: String,
    pub timeout_ms: u64,
}

/// One additional repository-owned command run against the frozen candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceCheck {
    pub id: String,
    pub command: String,
    pub timeout_ms: u64,
}

/// Sandbox and check settings used by future `CodeJob`s.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryConfiguration {
    pub image: String,
    pub max_duration_seconds: u64,
    pub project_check: ProjectCheck,
    pub acceptance_checks: Vec<AcceptanceCheck>,
}

impl RepositoryConfiguration {
    pub fn validate(&self) -> Result<()> {
        validate_text("image", &self.image)?;
        if self.max_duration_seconds == 0 {
            return Err(Error::invalid("max_duration_seconds must be positive"));
        }
        validate_check(
            "project_check",
            &self.project_check.command,
            self.project_check.timeout_ms,
        )?;
        for check in &self.acceptance_checks {
            validate_text("acceptance_checks id", &check.id)?;
            validate_check(
                "acceptance_checks command",
                &check.command,
                check.timeout_ms,
            )?;
        }
        Ok(())
    }
}

/// Reject an empty value without restricting the operator's command text.
fn validate_text(field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(Error::invalid(format!("{field} must not be blank")));
    }
    Ok(())
}

fn validate_check(field: &str, command: &str, timeout_ms: u64) -> Result<()> {
    validate_text(field, command)?;
    if timeout_ms == 0 {
        return Err(Error::invalid(format!(
            "{field} timeout_ms must be positive"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodeJobStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
}

impl CodeJobStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => RUNNING,
            Self::Succeeded => SUCCEEDED,
            Self::Failed => FAILED,
            Self::Cancelled => CANCELLED,
            Self::Interrupted => INTERRUPTED,
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            RUNNING => Ok(Self::Running),
            SUCCEEDED => Ok(Self::Succeeded),
            FAILED => Ok(Self::Failed),
            CANCELLED => Ok(Self::Cancelled),
            INTERRUPTED => Ok(Self::Interrupted),
            other => Err(Error::internal(format!(
                "unsupported code job status {other} in the database"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckKind {
    Project,
    Acceptance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Passed,
    Failed,
}

/// Durable evidence for one repository-owned check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckEvidence {
    pub id: String,
    pub kind: CheckKind,
    pub command: String,
    pub status: CheckStatus,
    pub exit_code: Option<i32>,
    pub output: String,
}

/// One single-shot `CodeJob` attempt.
#[derive(Debug, Serialize)]
pub struct CodeJob {
    pub id: i64,
    pub repository_id: i64,
    pub task_id: i64,
    pub status: CodeJobStatus,
    pub source_sha: String,
    pub candidate_sha: Option<String>,
    pub implementer_vm: String,
    pub verifier_vm: String,
    pub checks: Vec<CheckEvidence>,
    pub failure: Option<String>,
    pub cleanup_pending: bool,
    pub repair_review_id: Option<i64>,
    pub repair_feedback: Option<RepairFeedback>,
    pub created_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryJobKind {
    Publish,
    Merge,
}

impl DeliveryJobKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Publish => PUBLISH,
            Self::Merge => MERGE,
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            PUBLISH => Ok(Self::Publish),
            MERGE => Ok(Self::Merge),
            other => Err(Error::internal(format!(
                "unsupported delivery job kind {other} in the database"
            ))),
        }
    }
}

/// One single-shot `PublishJob` or `MergeJob`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeliveryJob {
    pub id: i64,
    pub repository_id: i64,
    pub task_id: i64,
    pub kind: DeliveryJobKind,
    pub status: CodeJobStatus,
    pub expected_sha: String,
    pub pr_number: Option<i64>,
    pub failure: Option<String>,
    pub dispatched: bool,
    pub created_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

/// Durable GitHub observation for one native review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewFact {
    pub review_id: i64,
    pub sha: String,
    pub state: String,
    pub author: String,
    pub body: String,
    pub submitted_at: Option<String>,
}

/// Durable GitHub observation for one inline review comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewCommentFact {
    pub comment_id: i64,
    pub review_id: i64,
    pub sha: String,
    pub author: String,
    pub path: String,
    pub line: Option<i64>,
    pub body: String,
}

/// One bounded inline comment included in a repair brief.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairComment {
    pub path: String,
    pub line: Option<i64>,
    pub body: String,
}

/// The exact untrusted feedback that triggered one repair round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairFeedback {
    pub review_id: i64,
    pub reviewed_sha: String,
    pub author: String,
    pub body: String,
    pub comments: Vec<RepairComment>,
}

/// One durable repair attempt linked to its triggering review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairAttempt {
    pub source_sha: String,
    pub review_id: i64,
    pub status: CodeJobStatus,
}

/// The orchestrator's answer for one exact `(sha, review_id)` review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskDecision {
    Repair,
    Merge,
}

impl TaskDecision {
    fn as_str(self) -> &'static str {
        match self {
            Self::Repair => "repair",
            Self::Merge => "merge",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "repair" => Ok(Self::Repair),
            "merge" => Ok(Self::Merge),
            other => Err(Error::internal(format!(
                "unsupported task decision {other} in the database"
            ))),
        }
    }
}

/// One recorded decision bound to an exact reviewed commit and review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionFact {
    pub sha: String,
    pub review_id: i64,
    pub decision: TaskDecision,
    pub created_at_ms: i64,
}

/// One durable attempt to wake the responsible orchestrator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyAttempt {
    pub sha: String,
    pub review_id: i64,
    pub status: CodeJobStatus,
}

/// One bounded head check included in an orchestrator wakeup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyHeadCheck {
    pub name: String,
    pub run_id: i64,
    pub status: String,
    pub conclusion: Option<String>,
}

/// The bounded facts delivered to the responsible orchestrator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyPayload {
    pub task_id: i64,
    pub repository_id: i64,
    pub sha: String,
    pub review_id: i64,
    pub base_sha: String,
    pub branch: Option<String>,
    pub pr_number: Option<i64>,
    pub pr_url: Option<String>,
    pub head_sha: Option<String>,
    pub base_branch: String,
    pub merge_authorized: bool,
    pub acceptance: Vec<String>,
    pub review_state: String,
    pub review: RepairFeedback,
    pub local_checks: Vec<CheckEvidence>,
    pub head_checks: Vec<NotifyHeadCheck>,
}

/// One single-shot, deduplicated `NotifyJob`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotifyJob {
    pub id: i64,
    pub repository_id: i64,
    pub task_id: i64,
    pub sha: String,
    pub review_id: i64,
    pub status: CodeJobStatus,
    pub payload: NotifyPayload,
    pub failure: Option<String>,
    pub created_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

/// Durable GitHub observation for one selected CI check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckFact {
    pub sha: String,
    pub name: String,
    pub run_id: i64,
    pub status: String,
    pub conclusion: Option<String>,
}

/// Durable observed state of the Task's pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestFact {
    pub number: i64,
    pub url: String,
    pub state: String,
    pub head_sha: String,
    pub head_ref: String,
    pub base_branch: String,
    pub merged: bool,
}

/// Delivery facts for the one Task holding a repository's exclusivity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryTaskSnapshot {
    pub task: Task,
    /// The Task was published by a Campaign that has terminally abandoned.
    /// Such a Task must not start new work; it may only observe delivery facts.
    pub campaign_abandoned: bool,
    pub pr: Option<PullRequestFact>,
    pub reviews: Vec<ReviewFact>,
    pub review_comments: Vec<ReviewCommentFact>,
    pub checks: Vec<CheckFact>,
    pub repairs: Vec<RepairAttempt>,
    pub decisions: Vec<DecisionFact>,
    pub notifications: Vec<NotifyAttempt>,
}

impl DeliveryTaskSnapshot {
    pub fn reviews_for(&self, sha: &str) -> impl Iterator<Item = &ReviewFact> {
        self.reviews.iter().filter(move |review| review.sha == sha)
    }

    pub fn checks_for(&self, sha: &str) -> impl Iterator<Item = &CheckFact> {
        self.checks.iter().filter(move |check| check.sha == sha)
    }

    pub fn repair_attempt(&self, sha: &str, review_id: i64) -> Option<&RepairAttempt> {
        self.repairs
            .iter()
            .find(|repair| repair.source_sha == sha && repair.review_id == review_id)
    }

    pub fn notification(&self, sha: &str, review_id: i64) -> Option<&NotifyAttempt> {
        self.notifications
            .iter()
            .find(|notify| notify.sha == sha && notify.review_id == review_id)
    }
}

/// One admitted Task waiting for its repository's reconciler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedTask {
    pub id: i64,
    pub base_sha: String,
}

/// Durable facts that decide the next action for one repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositorySnapshot {
    pub repository_id: i64,
    pub configured: bool,
    pub active_job: bool,
    pub cleanup_pending: bool,
    pub queued: Vec<QueuedTask>,
    pub delivery: Option<DeliverySettings>,
    pub delivery_task: Option<DeliveryTaskSnapshot>,
}

/// Open the Rust-only database with user-private permissions.
///
/// The file is created before SQLite opens it so an existing permissive mode
/// or umask cannot widen access, and it is narrowed back to `0600` on every
/// open. The state directory itself is left untouched.
pub fn open(state_dir: &Path) -> Result<Connection> {
    let path = state_dir.join(DATABASE_FILE);
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|error| {
            Error::internal(format!(
                "cannot create database {}: {error}",
                path.display()
            ))
        })?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(|error| {
        Error::internal(format!(
            "cannot restrict database {}: {error}",
            path.display()
        ))
    })?;

    let connection = Connection::open(&path)
        .map_err(|error| Error::internal(format!("cannot open {}: {error}", path.display())))?;
    connection
        .execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(|error| {
            Error::internal(format!("cannot configure {}: {error}", path.display()))
        })?;
    connection.execute_batch(SCHEMA).map_err(|error| {
        Error::internal(format!("cannot initialize {}: {error}", path.display()))
    })?;
    ensure_column(&connection, "tasks", "candidate_sha", "TEXT")?;
    ensure_column(&connection, "tasks", "failure", "TEXT")?;
    ensure_column(&connection, "tasks", "published_sha", "TEXT")?;
    ensure_column(&connection, "tasks", "pr_number", "INTEGER")?;
    ensure_column(&connection, "tasks", "pr_url", "TEXT")?;
    ensure_column(&connection, "tasks", "branch", "TEXT")?;
    ensure_column(&connection, "tasks", "delivery", "TEXT")?;
    ensure_column(
        &connection,
        "tasks",
        "delivery_pending",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        &connection,
        "tasks",
        "merge_authorized",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        &connection,
        "code_jobs",
        "cleanup_pending",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(&connection, "code_jobs", "repair_review_id", "INTEGER")?;
    ensure_column(&connection, "code_jobs", "repair_feedback", "TEXT")?;
    connection
        .execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS code_jobs_one_repair_per_review \
                ON code_jobs(task_id, source_sha, repair_review_id) \
                WHERE repair_review_id IS NOT NULL;",
        )
        .map_err(|error| {
            Error::internal(format!(
                "cannot initialize repair deduplication in {}: {error}",
                path.display()
            ))
        })?;
    ensure_column(
        &connection,
        "pull_requests",
        "merged",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        &connection,
        "delivery_jobs",
        "dispatched",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(&connection, "github_reviews", "submitted_at", "TEXT")?;
    ensure_column(&connection, "repository_delivery", "wake_command", "TEXT")?;
    ensure_column(
        &connection,
        "campaigns",
        "status",
        "TEXT NOT NULL DEFAULT 'published'",
    )?;
    ensure_column(
        &connection,
        "campaign_tasks",
        "corrective",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(&connection, "campaign_tasks", "resolves", "TEXT")?;
    ensure_column(&connection, "campaign_tasks", "assessment_trigger", "TEXT")?;
    ensure_column(
        &connection,
        "campaign_assessments",
        "confirmed",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    connection
        .execute(
            "INSERT OR IGNORE INTO database_identity (id, namespace) \
             VALUES (1, lower(hex(randomblob(16))))",
            [],
        )
        .map_err(|error| {
            Error::internal(format!(
                "cannot initialize database identity in {}: {error}",
                path.display()
            ))
        })?;
    Ok(connection)
}

/// Durable identity of this SQLite database, stable across restarts.
pub fn database_namespace(connection: &Connection) -> Result<String> {
    connection
        .query_row(
            "SELECT namespace FROM database_identity WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .map_err(|error| Error::internal(format!("cannot read database identity: {error}")))
}

/// Add a column to a database created by an earlier slice.
fn ensure_column(
    connection: &Connection,
    table: &str,
    column: &str,
    declaration: &str,
) -> Result<()> {
    let mut statement = connection
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|error| Error::internal(format!("cannot inspect {table}: {error}")))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|error| Error::internal(format!("cannot inspect {table}: {error}")))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| Error::internal(format!("cannot inspect {table}: {error}")))?;
    drop(statement);
    if columns.iter().any(|name| name == column) {
        return Ok(());
    }
    connection
        .execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {declaration}"
        ))
        .map_err(|error| Error::internal(format!("cannot add {table}.{column}: {error}")))
}

/// Register a canonical common Git directory and return its durable identity.
pub fn register_repository(connection: &mut Connection, common_dir: &str) -> Result<Repository> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "INSERT INTO repositories (common_dir) VALUES (?1) \
         ON CONFLICT(common_dir) DO NOTHING",
        [common_dir],
    )?;
    let repository = transaction.query_row(
        "SELECT id, common_dir FROM repositories WHERE common_dir = ?1",
        [common_dir],
        repository_row,
    )?;
    transaction.commit()?;
    Ok(repository)
}

pub fn get_repository(connection: &Connection, id: i64) -> Result<Repository> {
    connection
        .query_row(
            "SELECT id, common_dir FROM repositories WHERE id = ?1",
            [id],
            repository_row,
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("repository {id} does not exist")))
}

/// Return whether this state directory still owns an uncleaned VM.
pub fn repository_cleanup_pending(connection: &Connection, repository_id: i64) -> Result<bool> {
    let pending: i64 = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM code_jobs \
         WHERE repository_id = ?1 AND cleanup_pending = 1)",
        [repository_id],
        |row| row.get(0),
    )?;
    Ok(pending != 0)
}

fn repository_row(row: &Row<'_>) -> rusqlite::Result<Repository> {
    Ok(Repository {
        id: row.get(0)?,
        common_dir: row.get(1)?,
    })
}

/// Read the sandbox and check settings for one repository, if configured.
pub fn get_repository_configuration(
    connection: &Connection,
    repository_id: i64,
) -> Result<Option<RepositoryConfiguration>> {
    get_repository(connection, repository_id)?;
    let stored = connection
        .query_row(
            "SELECT image, max_duration_seconds, project_check, acceptance_checks \
             FROM repository_configurations WHERE repository_id = ?1",
            [repository_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((image, max_duration_seconds, project_check, acceptance_checks)) = stored else {
        return Ok(None);
    };
    Ok(Some(RepositoryConfiguration {
        image,
        max_duration_seconds: u64::try_from(max_duration_seconds).map_err(|_| {
            Error::internal("stored max_duration_seconds is not a positive integer")
        })?,
        project_check: serde_json::from_str(&project_check)?,
        acceptance_checks: serde_json::from_str(&acceptance_checks)?,
    }))
}

/// Replace the sandbox and check settings used by future jobs.
pub fn set_repository_configuration(
    connection: &mut Connection,
    repository_id: i64,
    configuration: &RepositoryConfiguration,
) -> Result<RepositoryConfiguration> {
    configuration.validate()?;
    let project_check = serde_json::to_string(&configuration.project_check)?;
    let acceptance_checks = serde_json::to_string(&configuration.acceptance_checks)?;
    let max_duration_seconds = i64::try_from(configuration.max_duration_seconds)
        .map_err(|_| Error::invalid("max_duration_seconds is too large"))?;

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    get_repository(&transaction, repository_id)?;
    transaction.execute(
        "INSERT INTO repository_configurations \
             (repository_id, image, max_duration_seconds, project_check, acceptance_checks) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(repository_id) DO UPDATE SET \
             image = excluded.image, \
             max_duration_seconds = excluded.max_duration_seconds, \
             project_check = excluded.project_check, \
             acceptance_checks = excluded.acceptance_checks",
        params![
            repository_id,
            configuration.image,
            max_duration_seconds,
            project_check,
            acceptance_checks
        ],
    )?;
    transaction.commit()?;
    Ok(configuration.clone())
}

/// Read the GitHub delivery settings for one repository, if configured.
pub fn get_delivery_settings(
    connection: &Connection,
    repository_id: i64,
) -> Result<Option<DeliverySettings>> {
    get_repository(connection, repository_id)?;
    let stored = connection
        .query_row(
            "SELECT owner, name, base_branch, trusted_reviewers, checks, wake_command \
             FROM repository_delivery WHERE repository_id = ?1",
            [repository_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((owner, name, base_branch, trusted_reviewers, checks, wake_command)) = stored else {
        return Ok(None);
    };
    Ok(Some(DeliverySettings {
        owner,
        name,
        base_branch,
        trusted_reviewers: serde_json::from_str(&trusted_reviewers)?,
        checks: serde_json::from_str(&checks)?,
        wake_command,
    }))
}

/// Replace the GitHub delivery settings used by future jobs.
pub fn set_delivery_settings(
    connection: &mut Connection,
    repository_id: i64,
    settings: &DeliverySettings,
) -> Result<DeliverySettings> {
    settings.validate()?;
    let trusted_reviewers = serde_json::to_string(&settings.trusted_reviewers)?;
    let checks = serde_json::to_string(&settings.checks)?;

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    get_repository(&transaction, repository_id)?;
    transaction.execute(
        "INSERT INTO repository_delivery \
             (repository_id, owner, name, base_branch, trusted_reviewers, checks, wake_command) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT(repository_id) DO UPDATE SET \
             owner = excluded.owner, \
             name = excluded.name, \
             base_branch = excluded.base_branch, \
             trusted_reviewers = excluded.trusted_reviewers, \
             checks = excluded.checks, \
             wake_command = excluded.wake_command",
        params![
            repository_id,
            settings.owner,
            settings.name,
            settings.base_branch,
            trusted_reviewers,
            checks,
            settings.wake_command
        ],
    )?;
    transaction.commit()?;
    Ok(settings.clone())
}

/// Load the facts that decide the next action for every registered repository.
///
/// The returned snapshots are owned domain data; reconciliation itself stays a
/// pure decision over them.
pub fn reconciliation_snapshots(connection: &Connection) -> Result<Vec<RepositorySnapshot>> {
    // One read snapshot keeps the Task, PR head, reviews, comments, and checks
    // mutually coherent while a publication or observation commits.
    let transaction = connection.unchecked_transaction()?;
    let connection = &transaction;
    let mut statement = connection.prepare("SELECT id FROM repositories ORDER BY id")?;
    let ids = statement
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);

    let mut snapshots = Vec::with_capacity(ids.len());
    for repository_id in ids {
        let configured: i64 = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM repository_configurations WHERE repository_id = ?1)",
            [repository_id],
            |row| row.get(0),
        )?;
        let active_job: i64 = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM code_jobs WHERE repository_id = ?1 AND status = ?2) \
             OR EXISTS(SELECT 1 FROM delivery_jobs WHERE repository_id = ?1 AND status = ?2) \
             OR EXISTS(SELECT 1 FROM notify_jobs WHERE repository_id = ?1 AND status = ?2)",
            params![repository_id, RUNNING],
            |row| row.get(0),
        )?;
        let cleanup_pending: i64 = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM code_jobs \
             WHERE repository_id = ?1 AND cleanup_pending = 1)",
            [repository_id],
            |row| row.get(0),
        )?;
        let mut statement = connection.prepare(
            "SELECT id, base_sha FROM tasks \
             WHERE repository_id = ?1 AND status = ?2 ORDER BY id",
        )?;
        let queued = statement
            .query_map(params![repository_id, ADMITTED], |row| {
                Ok(QueuedTask {
                    id: row.get(0)?,
                    base_sha: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);

        let delivery = get_delivery_settings(connection, repository_id)?;
        let delivery_task = match get_checked_task(connection, repository_id)? {
            Some(task) => Some(load_delivery_task(connection, task)?),
            None => None,
        };
        snapshots.push(RepositorySnapshot {
            repository_id,
            configured: configured != 0,
            active_job: active_job != 0,
            cleanup_pending: cleanup_pending != 0,
            queued,
            delivery,
            delivery_task,
        });
    }
    transaction.commit()?;
    Ok(snapshots)
}

fn get_checked_task(connection: &Connection, repository_id: i64) -> Result<Option<Task>> {
    connection
        .query_row(
            "SELECT id, repository_id, base_sha, acceptance, status, candidate_sha, failure, \
                    published_sha, pr_number, pr_url, branch, delivery, delivery_pending, merge_authorized \
             FROM tasks WHERE repository_id = ?1 AND status IN (?2, ?3) AND delivery_pending = 1 \
             ORDER BY id LIMIT 1",
            params![repository_id, CHECKED, AWAITING_DECISION],
            stored_task_row,
        )
        .optional()?
        .map(StoredTask::into_task)
        .transpose()
}

pub(crate) fn load_delivery_task(
    connection: &Connection,
    task: Task,
) -> Result<DeliveryTaskSnapshot> {
    let pr = connection
        .query_row(
            "SELECT number, url, state, head_sha, head_ref, base_branch, merged \
             FROM pull_requests WHERE task_id = ?1",
            [task.id],
            |row| {
                Ok(PullRequestFact {
                    number: row.get(0)?,
                    url: row.get(1)?,
                    state: row.get(2)?,
                    head_sha: row.get(3)?,
                    head_ref: row.get(4)?,
                    base_branch: row.get(5)?,
                    merged: row.get(6)?,
                })
            },
        )
        .optional()?;
    let reviews = load_review_facts(connection, task.id)?;
    let mut statement = connection.prepare(
        "SELECT comment_id, review_id, sha, author, path, line, body \
         FROM github_review_comments WHERE task_id = ?1 ORDER BY comment_id",
    )?;
    let review_comments = statement
        .query_map([task.id], |row| {
            Ok(ReviewCommentFact {
                comment_id: row.get(0)?,
                review_id: row.get(1)?,
                sha: row.get(2)?,
                author: row.get(3)?,
                path: row.get(4)?,
                line: row.get(5)?,
                body: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut statement = connection.prepare(
        "SELECT source_sha, repair_review_id, status FROM code_jobs \
         WHERE task_id = ?1 AND repair_review_id IS NOT NULL ORDER BY id",
    )?;
    let repairs = statement
        .query_map([task.id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let repairs = repairs
        .into_iter()
        .map(|(source_sha, review_id, status)| {
            Ok(RepairAttempt {
                source_sha,
                review_id,
                status: CodeJobStatus::parse(&status)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let decisions = load_decision_facts(connection, task.id)?;
    let notifications = load_notify_attempts(connection, task.id)?;
    let mut statement = connection.prepare(
        "SELECT sha, name, run_id, status, conclusion \
         FROM github_check_runs WHERE task_id = ?1 ORDER BY name, run_id",
    )?;
    let checks = statement
        .query_map([task.id], |row| {
            Ok(CheckFact {
                sha: row.get(0)?,
                name: row.get(1)?,
                run_id: row.get(2)?,
                status: row.get(3)?,
                conclusion: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    Ok(DeliveryTaskSnapshot {
        campaign_abandoned: task_in_abandoned_campaign(connection, task.id)?,
        task,
        pr,
        reviews,
        review_comments,
        checks,
        repairs,
        decisions,
        notifications,
    })
}

fn load_review_facts(connection: &Connection, task_id: i64) -> Result<Vec<ReviewFact>> {
    let mut statement = connection.prepare(
        "SELECT review_id, sha, state, author, body, submitted_at \
         FROM github_reviews WHERE task_id = ?1 ORDER BY review_id",
    )?;
    let reviews = statement
        .query_map([task_id], |row| {
            Ok(ReviewFact {
                review_id: row.get(0)?,
                sha: row.get(1)?,
                state: row.get(2)?,
                author: row.get(3)?,
                body: row.get(4)?,
                submitted_at: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(reviews)
}

fn load_decision_facts(connection: &Connection, task_id: i64) -> Result<Vec<DecisionFact>> {
    let mut statement = connection.prepare(
        "SELECT sha, review_id, decision, created_at_ms \
         FROM task_decisions WHERE task_id = ?1 ORDER BY created_at_ms, review_id",
    )?;
    let rows = statement
        .query_map([task_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(sha, review_id, decision, created_at_ms)| {
            Ok(DecisionFact {
                sha,
                review_id,
                decision: TaskDecision::parse(&decision)?,
                created_at_ms,
            })
        })
        .collect()
}

fn load_notify_attempts(connection: &Connection, task_id: i64) -> Result<Vec<NotifyAttempt>> {
    let mut statement = connection.prepare(
        "SELECT sha, review_id, status FROM notify_jobs \
         WHERE task_id = ?1 ORDER BY created_at_ms, id",
    )?;
    let rows = statement
        .query_map([task_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(sha, review_id, status)| {
            Ok(NotifyAttempt {
                sha,
                review_id,
                status: CodeJobStatus::parse(&status)?,
            })
        })
        .collect()
}

/// Load exactly the decision and wakeup facts that gate one delivery action.
pub fn delivery_control_facts(
    connection: &Connection,
    task_id: i64,
) -> Result<(Vec<DecisionFact>, Vec<NotifyAttempt>)> {
    Ok((
        load_decision_facts(connection, task_id)?,
        load_notify_attempts(connection, task_id)?,
    ))
}

pub fn admit_task(
    connection: &mut Connection,
    repository_id: i64,
    base_sha: &str,
    acceptance: Vec<String>,
    authorization: TaskAuthorization,
) -> Result<Task> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = admit_task_in(
        &transaction,
        repository_id,
        base_sha,
        acceptance,
        authorization,
    )?;
    transaction.commit()?;
    Ok(task)
}

/// Admit one Task inside an existing transaction.
fn admit_task_in(
    connection: &Connection,
    repository_id: i64,
    base_sha: &str,
    acceptance: Vec<String>,
    authorization: TaskAuthorization,
) -> Result<Task> {
    validate_base_sha(base_sha)?;
    let acceptance = normalize_acceptance(acceptance)?;
    let stored_acceptance = serde_json::to_string(&acceptance)?;
    get_repository(connection, repository_id)?;
    connection.execute(
        "INSERT INTO tasks (repository_id, base_sha, acceptance, status, merge_authorized) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            repository_id,
            base_sha,
            stored_acceptance,
            TaskStatus::Admitted.as_str(),
            i64::from(authorization.merge)
        ],
    )?;
    get_task(connection, connection.last_insert_rowid())
}

fn validate_base_sha(base_sha: &str) -> Result<()> {
    validate_exact_sha("base_sha", base_sha)
}

pub(crate) fn validate_exact_sha(field: &str, value: &str) -> Result<()> {
    let valid = value.len() == BASE_SHA_LENGTH
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if valid {
        Ok(())
    } else {
        Err(Error::invalid(format!(
            "{field} must be exactly {BASE_SHA_LENGTH} lowercase hexadecimal characters"
        )))
    }
}

fn normalize_acceptance(acceptance: Vec<String>) -> Result<Vec<String>> {
    if acceptance.iter().any(|item| item.trim().is_empty()) {
        return Err(Error::invalid("acceptance items must not be empty"));
    }
    Ok(acceptance)
}

pub fn get_task(connection: &Connection, id: i64) -> Result<Task> {
    let stored = connection
        .query_row(
            "SELECT id, repository_id, base_sha, acceptance, status, candidate_sha, failure, \
                    published_sha, pr_number, pr_url, branch, delivery, delivery_pending, merge_authorized \
             FROM tasks WHERE id = ?1",
            [id],
            stored_task_row,
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("task {id} does not exist")))?;
    stored.into_task()
}

/// Cancel one Task, whether it is queued or waiting on delivery.
pub fn cancel_task(connection: &mut Connection, id: i64) -> Result<Task> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, id)?;
    if task.status == TaskStatus::Cancelled {
        return Err(Error::conflict(format!("task {id} is already cancelled")));
    }
    let merge_dispatched: i64 = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM delivery_jobs \
         WHERE task_id = ?1 AND kind = ?2 AND dispatched = 1 \
           AND status IN (?3, ?4))",
        params![
            id,
            DeliveryJobKind::Merge.as_str(),
            CodeJobStatus::Running.as_str(),
            INTERRUPTED
        ],
        |row| row.get(0),
    )?;
    if merge_dispatched != 0 {
        return Err(Error::conflict(format!(
            "task {id} has already dispatched a merge and cannot be cancelled"
        )));
    }
    if !matches!(
        task.status,
        TaskStatus::Admitted | TaskStatus::AwaitingDecision
    ) && !(task.status == TaskStatus::Checked && task.delivery_pending)
    {
        return Err(Error::conflict(format!(
            "task {id} is {} and cannot be cancelled",
            task.status.as_str()
        )));
    }

    transaction.execute(
        "UPDATE tasks SET status = ?1 WHERE id = ?2",
        params![TaskStatus::Cancelled.as_str(), id],
    )?;
    let task = get_task(&transaction, id)?;
    transaction.commit()?;
    Ok(task)
}

/// Mark a queued Task terminally failed after a pre-flight rejection.
pub fn fail_task(connection: &mut Connection, id: i64, failure: &str) -> Result<Task> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, id)?;
    if task.status != TaskStatus::Admitted {
        transaction.commit()?;
        return Ok(task);
    }
    transaction.execute(
        "UPDATE tasks SET status = ?1, failure = ?2 WHERE id = ?3 AND status = ?4",
        params![
            TaskStatus::Failed.as_str(),
            failure,
            id,
            TaskStatus::Admitted.as_str()
        ],
    )?;
    let task = get_task(&transaction, id)?;
    transaction.commit()?;
    Ok(task)
}

/// Mark a Task terminally failed while it is queued or waiting on delivery.
pub fn fail_delivery_task(connection: &mut Connection, id: i64, failure: &str) -> Result<Task> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, id)?;
    if task.status.is_terminal() {
        transaction.commit()?;
        return Ok(task);
    }
    transaction.execute(
        "UPDATE tasks SET status = ?1, failure = ?2, delivery_pending = 0 \
         WHERE id = ?3 AND (status = ?4 \
             OR (status IN (?5, ?6) AND delivery_pending = 1))",
        params![
            TaskStatus::Failed.as_str(),
            failure,
            id,
            TaskStatus::Admitted.as_str(),
            TaskStatus::Checked.as_str(),
            TaskStatus::AwaitingDecision.as_str()
        ],
    )?;
    let task = get_task(&transaction, id)?;
    transaction.commit()?;
    Ok(task)
}

/// Release a cleared Task without merging.
pub fn mark_task_reviewed_pr(connection: &mut Connection, id: i64) -> Result<Task> {
    finish_task_status(connection, id, TaskStatus::ReviewedPr)
}

/// Record a successful expected-SHA merge.
pub fn mark_task_merged(connection: &mut Connection, id: i64) -> Result<Task> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, id)?;
    if !matches!(
        task.status,
        TaskStatus::Checked | TaskStatus::AwaitingDecision | TaskStatus::Cancelled
    ) {
        return Err(Error::conflict(format!(
            "task {id} is {} and cannot record a merge",
            task.status.as_str()
        )));
    }
    transaction.execute(
        "UPDATE tasks SET status = ?1, delivery_pending = 0, failure = NULL WHERE id = ?2",
        params![TaskStatus::Merged.as_str(), id],
    )?;
    transaction.execute(
        "UPDATE pull_requests SET state = 'closed', merged = 1 WHERE task_id = ?1",
        [id],
    )?;
    let task = get_task(&transaction, id)?;
    transaction.commit()?;
    Ok(task)
}

fn finish_task_status(connection: &mut Connection, id: i64, status: TaskStatus) -> Result<Task> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, id)?;
    if task.status == TaskStatus::Cancelled {
        transaction.commit()?;
        return Ok(task);
    }
    if !matches!(
        task.status,
        TaskStatus::Checked | TaskStatus::AwaitingDecision
    ) || !task.delivery_pending
    {
        return Err(Error::conflict(format!(
            "task {id} is {} without pending delivery and cannot finish delivery",
            task.status.as_str()
        )));
    }
    transaction.execute(
        "UPDATE tasks SET status = ?1, delivery_pending = 0 WHERE id = ?2",
        params![status.as_str(), id],
    )?;
    let task = get_task(&transaction, id)?;
    transaction.commit()?;
    Ok(task)
}

/// Create the durable `PublishJob` or `MergeJob` before network work starts.
pub fn start_delivery_job(
    connection: &mut Connection,
    repository_id: i64,
    task_id: i64,
    kind: DeliveryJobKind,
    expected_sha: &str,
    pr_number: Option<i64>,
) -> Result<DeliveryJob> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, task_id)?;
    if task.repository_id != repository_id {
        return Err(Error::invalid(format!(
            "task {task_id} does not belong to repository {repository_id}"
        )));
    }
    if !matches!(
        task.status,
        TaskStatus::Checked | TaskStatus::AwaitingDecision
    ) || !task.delivery_pending
    {
        return Err(Error::conflict(format!(
            "task {task_id} is {} without pending delivery and cannot start delivery",
            task.status.as_str()
        )));
    }
    if task_in_abandoned_campaign(&transaction, task_id)? {
        return Err(Error::busy(format!(
            "task {task_id} belongs to an abandoned campaign and cannot start new delivery work"
        )));
    }
    let created_at_ms = now_ms()?;
    if let Err(error) = transaction.execute(
        "INSERT INTO delivery_jobs \
             (repository_id, task_id, kind, status, expected_sha, pr_number, created_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            repository_id,
            task_id,
            kind.as_str(),
            CodeJobStatus::Running.as_str(),
            expected_sha,
            pr_number,
            created_at_ms
        ],
    ) {
        return Err(map_delivery_job_error(error, repository_id));
    }
    let job = get_delivery_job(&transaction, transaction.last_insert_rowid())?;
    transaction.commit()?;
    Ok(job)
}

fn map_delivery_job_error(error: rusqlite::Error, repository_id: i64) -> Error {
    match &error {
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Error::conflict(format!(
                "repository {repository_id} already has an active delivery job"
            ))
        }
        _ => Error::Database(error),
    }
}

/// Durably record that a MergeJob is about to call the GitHub merge API.
///
/// The transaction refuses to dispatch after cancellation, so cancellation and
/// dispatch cannot both win.
pub fn dispatch_delivery_job(connection: &mut Connection, job_id: i64) -> Result<DeliveryJob> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let job = get_delivery_job(&transaction, job_id)?;
    if job.status != CodeJobStatus::Running || job.kind != DeliveryJobKind::Merge {
        return Err(Error::conflict(format!(
            "delivery job {job_id} cannot be dispatched"
        )));
    }
    let task = get_task(&transaction, job.task_id)?;
    if !matches!(
        task.status,
        TaskStatus::Checked | TaskStatus::AwaitingDecision
    ) || !task.delivery_pending
    {
        return Err(Error::conflict(format!(
            "task {} is not awaiting merge dispatch",
            job.task_id
        )));
    }
    transaction.execute(
        "UPDATE delivery_jobs SET dispatched = 1 WHERE id = ?1",
        [job_id],
    )?;
    let job = get_delivery_job(&transaction, job_id)?;
    transaction.commit()?;
    Ok(job)
}

/// Clear every dispatched flag for a Task once its merge outcome is verified.
pub fn clear_task_dispatches(connection: &mut Connection, task_id: i64) -> Result<()> {
    connection.execute(
        "UPDATE delivery_jobs SET dispatched = 0 WHERE task_id = ?1",
        [task_id],
    )?;
    Ok(())
}

/// Whether this Task has a dispatched merge whose outcome is still unknown.
pub fn delivery_merge_dispatched(connection: &Connection, task_id: i64) -> Result<bool> {
    let dispatched: i64 = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM delivery_jobs \
         WHERE task_id = ?1 AND kind = ?2 AND dispatched = 1 \
           AND status IN (?3, ?4))",
        params![
            task_id,
            DeliveryJobKind::Merge.as_str(),
            CodeJobStatus::Running.as_str(),
            INTERRUPTED
        ],
        |row| row.get(0),
    )?;
    Ok(dispatched != 0)
}

pub fn finish_delivery_job(
    connection: &mut Connection,
    job_id: i64,
    status: CodeJobStatus,
    failure: Option<&str>,
) -> Result<DeliveryJob> {
    if status == CodeJobStatus::Running {
        return Err(Error::internal("cannot finish a delivery job as running"));
    }
    let finished_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let job = get_delivery_job(&transaction, job_id)?;
    if job.status != CodeJobStatus::Running {
        return Err(Error::conflict(format!(
            "delivery job {job_id} is already terminal"
        )));
    }
    let task = get_task(&transaction, job.task_id)?;
    let status = if job.kind == DeliveryJobKind::Publish
        && task.status == TaskStatus::Cancelled
        && status == CodeJobStatus::Succeeded
    {
        CodeJobStatus::Cancelled
    } else {
        status
    };
    transaction.execute(
        "UPDATE delivery_jobs SET status = ?1, failure = ?2, finished_at_ms = ?3 WHERE id = ?4",
        params![status.as_str(), failure, finished_at_ms, job_id],
    )?;
    let job = get_delivery_job(&transaction, job_id)?;
    transaction.commit()?;
    Ok(job)
}

pub fn get_delivery_job(connection: &Connection, id: i64) -> Result<DeliveryJob> {
    let stored = connection
        .query_row(
            "SELECT id, repository_id, task_id, kind, status, expected_sha, pr_number, failure, \
                    dispatched, created_at_ms, finished_at_ms \
             FROM delivery_jobs WHERE id = ?1",
            [id],
            delivery_job_row,
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("delivery job {id} does not exist")))?;
    stored.into_job()
}

/// Settle a MergeJob that was interrupted while its GitHub outcome was unknown.
pub fn settle_interrupted_merge(
    connection: &mut Connection,
    job_id: i64,
    status: CodeJobStatus,
    failure: Option<&str>,
) -> Result<()> {
    if !matches!(status, CodeJobStatus::Succeeded | CodeJobStatus::Failed) {
        return Err(Error::internal(
            "an interrupted merge can only settle as succeeded or failed",
        ));
    }
    let finished_at_ms = now_ms()?;
    connection.execute(
        "UPDATE delivery_jobs SET status = ?1, failure = ?2, finished_at_ms = ?3 \
         WHERE id = ?4 AND kind = ?5 AND status = ?6",
        params![
            status.as_str(),
            failure,
            finished_at_ms,
            job_id,
            DeliveryJobKind::Merge.as_str(),
            INTERRUPTED
        ],
    )?;
    Ok(())
}

/// Mark every running delivery job interrupted so restart re-entry is idempotent.
pub fn mark_running_delivery_jobs_interrupted(
    connection: &mut Connection,
) -> Result<Vec<DeliveryJob>> {
    let finished_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "UPDATE delivery_jobs SET status = ?1, finished_at_ms = ?2 WHERE status = ?3",
        params![INTERRUPTED, finished_at_ms, CodeJobStatus::Running.as_str()],
    )?;
    let mut statement = transaction.prepare(
        "SELECT id, repository_id, task_id, kind, status, expected_sha, pr_number, failure, \
                dispatched, created_at_ms, finished_at_ms \
         FROM delivery_jobs WHERE status = ?1 ORDER BY id",
    )?;
    let jobs = statement
        .query_map([INTERRUPTED], delivery_job_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let jobs = jobs
        .into_iter()
        .map(StoredDeliveryJob::into_job)
        .collect::<Result<Vec<_>>>()?;
    transaction.commit()?;
    Ok(jobs)
}

pub fn record_pull_request(
    connection: &mut Connection,
    task_id: i64,
    pr: &PullRequestFact,
) -> Result<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    record_pull_request_in(&transaction, task_id, pr)?;
    transaction.commit()?;
    Ok(())
}

fn record_pull_request_in(
    connection: &Connection,
    task_id: i64,
    pr: &PullRequestFact,
) -> Result<()> {
    connection.execute(
        "INSERT INTO pull_requests \
             (task_id, number, url, state, head_sha, head_ref, base_branch, merged) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
         ON CONFLICT(task_id) DO UPDATE SET \
             number = excluded.number, \
             url = excluded.url, \
             state = excluded.state, \
             head_sha = excluded.head_sha, \
             head_ref = excluded.head_ref, \
             base_branch = excluded.base_branch, \
             merged = excluded.merged",
        params![
            task_id,
            pr.number,
            pr.url,
            pr.state,
            pr.head_sha,
            pr.head_ref,
            pr.base_branch,
            i64::from(pr.merged)
        ],
    )?;
    connection.execute(
        "UPDATE tasks SET pr_number = ?1, pr_url = ?2 WHERE id = ?3",
        params![pr.number, pr.url, task_id],
    )?;
    Ok(())
}

/// Record a successful push and the reused pull request in one transaction.
///
/// A crash between these facts previously left the Task published at a new SHA
/// while its PR row still described the old head. Re-entry now either sees the
/// complete new state or the complete old state.
pub fn record_published_pull_request(
    connection: &mut Connection,
    task_id: i64,
    published_sha: &str,
    pr: &PullRequestFact,
) -> Result<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "UPDATE tasks SET published_sha = ?1 WHERE id = ?2",
        params![published_sha, task_id],
    )?;
    record_pull_request_in(&transaction, task_id, pr)?;
    transaction.commit()?;
    Ok(())
}

pub fn upsert_review(connection: &mut Connection, task_id: i64, review: &ReviewFact) -> Result<()> {
    connection.execute(
        "INSERT INTO github_reviews \
             (task_id, review_id, sha, state, author, body, submitted_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT(task_id, review_id) DO UPDATE SET \
             sha = excluded.sha, \
             state = excluded.state, \
             author = excluded.author, \
             body = excluded.body, \
             submitted_at = excluded.submitted_at",
        params![
            task_id,
            review.review_id,
            review.sha,
            review.state,
            review.author,
            review.body,
            review.submitted_at
        ],
    )?;
    Ok(())
}

/// Replace complete GitHub observation facts for one Task and PR head.
///
/// Dismissed reviews and re-run checks must supersede older facts, and an
/// observation that disappears from the current listing must not linger.
pub fn replace_observations(
    connection: &mut Connection,
    task_id: i64,
    head_sha: &str,
    reviews: &[ReviewFact],
    comments: &[ReviewCommentFact],
    checks: &[CheckFact],
) -> Result<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    replace_observations_in(&transaction, task_id, head_sha, reviews, comments, checks)?;
    transaction.commit()?;
    Ok(())
}

fn replace_observations_in(
    connection: &Connection,
    task_id: i64,
    head_sha: &str,
    reviews: &[ReviewFact],
    comments: &[ReviewCommentFact],
    checks: &[CheckFact],
) -> Result<()> {
    connection.execute("DELETE FROM github_reviews WHERE task_id = ?1", [task_id])?;
    connection.execute(
        "DELETE FROM github_review_comments WHERE task_id = ?1",
        [task_id],
    )?;
    for review in reviews {
        connection.execute(
            "INSERT INTO github_reviews \
                 (task_id, review_id, sha, state, author, body, submitted_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                task_id,
                review.review_id,
                review.sha,
                review.state,
                review.author,
                review.body,
                review.submitted_at
            ],
        )?;
    }
    for comment in comments {
        connection.execute(
            "INSERT OR REPLACE INTO github_review_comments \
                 (task_id, comment_id, review_id, sha, author, path, line, body) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                task_id,
                comment.comment_id,
                comment.review_id,
                comment.sha,
                comment.author,
                comment.path,
                comment.line,
                comment.body
            ],
        )?;
    }
    replace_checks_in(connection, task_id, head_sha, checks)
}

fn replace_checks_in(
    connection: &Connection,
    task_id: i64,
    head_sha: &str,
    checks: &[CheckFact],
) -> Result<()> {
    connection.execute(
        "DELETE FROM github_check_runs WHERE task_id = ?1 AND sha = ?2",
        params![task_id, head_sha],
    )?;
    for check in checks {
        connection.execute(
            "INSERT OR REPLACE INTO github_check_runs \
                 (task_id, sha, name, run_id, status, conclusion) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                task_id,
                check.sha,
                check.name,
                check.run_id,
                check.status,
                check.conclusion
            ],
        )?;
    }
    Ok(())
}

/// Commit one complete GitHub observation only against the publication it saw.
///
/// A poll that started before a repair publication carries the old published
/// SHA. When it finishes after the push, the task's published SHA has moved, so
/// the whole observation is discarded instead of overwriting the newer PR head
/// and review facts. A genuine external divergence observed after publication
/// still commits and fails closed during reconciliation.
#[allow(clippy::too_many_arguments)]
pub fn record_observation(
    connection: &mut Connection,
    task_id: i64,
    expected_published_sha: Option<&str>,
    head_sha: &str,
    reviews: &[ReviewFact],
    comments: &[ReviewCommentFact],
    checks: &[CheckFact],
    pr: &PullRequestFact,
) -> Result<bool> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, task_id)?;
    if !matches!(
        task.status,
        TaskStatus::Checked | TaskStatus::AwaitingDecision
    ) || !task.delivery_pending
        || task.published_sha.as_deref() != expected_published_sha
    {
        return Ok(false);
    }
    replace_observations_in(&transaction, task_id, head_sha, reviews, comments, checks)?;
    record_pull_request_in(&transaction, task_id, pr)?;
    transaction.commit()?;
    Ok(true)
}

/// Refresh one still-open `reviewed_pr` delivery before Campaign acceptance.
///
/// Only the exact observed candidate's selected checks and pull-request state
/// are replaced. Merged deliveries are immutable and are never reread.
pub fn refresh_campaign_observation(
    connection: &mut Connection,
    task_id: i64,
    expected_published_sha: Option<&str>,
    head_sha: &str,
    checks: &[CheckFact],
    pr: &PullRequestFact,
) -> Result<bool> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, task_id)?;
    if task.status != TaskStatus::ReviewedPr
        || task.published_sha.as_deref() != expected_published_sha
        || pr.head_sha != head_sha
    {
        return Ok(false);
    }
    replace_checks_in(&transaction, task_id, head_sha, checks)?;
    record_pull_request_in(&transaction, task_id, pr)?;
    transaction.commit()?;
    Ok(true)
}

/// Collect only the triggering review's body and inline comments.
///
/// Ordinary issue comments never reach this table, and comments for another
/// review or another commit are excluded here even when they were observed for
/// the same pull request.
pub fn repair_feedback(
    connection: &Connection,
    task_id: i64,
    reviewed_sha: &str,
    review_id: i64,
    trusted_reviewers: &[String],
    allow_commented: bool,
) -> Result<Option<RepairFeedback>> {
    let review = connection
        .query_row(
            "SELECT review_id, sha, state, author, body \
             FROM github_reviews WHERE task_id = ?1 AND review_id = ?2 AND sha = ?3",
            params![task_id, review_id, reviewed_sha],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((review_id, sha, state, author, body)) = review else {
        return Ok(None);
    };
    let allowed = state == "CHANGES_REQUESTED" || (allow_commented && state == "COMMENTED");
    if !allowed
        || !trusted_reviewers
            .iter()
            .any(|trusted| trusted.eq_ignore_ascii_case(&author))
    {
        return Ok(None);
    }
    let mut statement = connection.prepare(
        "SELECT path, line, body FROM github_review_comments \
         WHERE task_id = ?1 AND review_id = ?2 AND sha = ?3 AND author = ?4 COLLATE NOCASE \
         ORDER BY comment_id",
    )?;
    let rows = statement
        .query_map(params![task_id, review_id, sha, author], |row| {
            Ok(RepairComment {
                path: row.get(0)?,
                line: row.get(1)?,
                body: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    Ok(Some(bound_repair_feedback(RepairFeedback {
        review_id,
        reviewed_sha: sha,
        author,
        body,
        comments: rows,
    })))
}

fn bound_repair_feedback(mut feedback: RepairFeedback) -> RepairFeedback {
    feedback.body = truncate_text(feedback.body, MAX_REPAIR_FEEDBACK_LENGTH);
    feedback.comments.truncate(MAX_REPAIR_COMMENTS);
    let mut total = feedback.body.len();
    feedback.comments = feedback
        .comments
        .into_iter()
        .take_while(|comment| {
            let body = truncate_text(comment.body.clone(), MAX_REPAIR_COMMENT_LENGTH);
            let size = body.len() + comment.path.len() + 32;
            if total.saturating_add(size) > MAX_REPAIR_FEEDBACK_LENGTH {
                return false;
            }
            total += size;
            true
        })
        .map(|mut comment| {
            comment.body = truncate_text(comment.body, MAX_REPAIR_COMMENT_LENGTH);
            comment
        })
        .collect();
    feedback
}

fn truncate_text(value: String, limit: usize) -> String {
    if value.len() <= limit {
        return value;
    }
    let mut end = limit;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}
/// Return the Task that currently owns durable delivery for a repository.
///
/// Terminal Tasks and Tasks without pending delivery never own the repository,
/// so cancellation and settlement release the slot with their own durable
/// status transition.
pub fn repository_delivery_owner(
    connection: &Connection,
    repository_id: i64,
) -> Result<Option<i64>> {
    connection
        .query_row(
            "SELECT id FROM tasks \
             WHERE repository_id = ?1 AND status IN (?2, ?3) AND delivery_pending = 1 \
             ORDER BY id LIMIT 1",
            params![repository_id, CHECKED, AWAITING_DECISION],
            |row| row.get(0),
        )
        .optional()
        .map_err(Error::from)
}

/// Tasks whose open pull request still needs GitHub review and check facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryObservation {
    pub task_id: i64,
    pub settings: DeliverySettings,
    pub pr_number: i64,
    pub published_sha: Option<String>,
}

pub fn delivery_observations(connection: &Connection) -> Result<Vec<DeliveryObservation>> {
    let mut statement = connection.prepare(
        "SELECT t.id, t.repository_id, p.number, t.delivery, t.published_sha \
         FROM tasks t \
         JOIN repository_delivery d ON d.repository_id = t.repository_id \
         JOIN pull_requests p ON p.task_id = t.id \
         WHERE t.status IN (?1, ?2) AND t.delivery_pending = 1 ORDER BY t.id",
    )?;
    let rows = statement
        .query_map(params![CHECKED, AWAITING_DECISION], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut observations = Vec::with_capacity(rows.len());
    for (task_id, repository_id, pr_number, delivery, published_sha) in rows {
        let Some(delivery) = delivery else {
            continue;
        };
        let settings = serde_json::from_str::<DeliverySettings>(&delivery)?;
        get_repository(connection, repository_id)?;
        observations.push(DeliveryObservation {
            task_id,
            settings,
            pr_number,
            published_sha,
        });
    }
    Ok(observations)
}

/// The still-open `reviewed_pr` deliveries that one Campaign assessment needs.
///
/// Merged deliveries are immutable and absent, so historical accepted work is
/// never polled or reread.
pub fn campaign_delivery_observations(
    connection: &Connection,
    campaign_id: i64,
) -> Result<Vec<DeliveryObservation>> {
    let mut statement = connection.prepare(
        "SELECT t.id, t.repository_id, p.number, t.delivery, t.published_sha \
         FROM campaign_tasks ct \
         JOIN tasks t ON t.id = ct.task_id \
         JOIN pull_requests p ON p.task_id = t.id \
         WHERE ct.campaign_id = ?1 AND t.status = ?2 AND t.delivery IS NOT NULL \
         ORDER BY t.id",
    )?;
    let rows = statement
        .query_map(params![campaign_id, REVIEWED_PR], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut observations = Vec::with_capacity(rows.len());
    for (task_id, repository_id, pr_number, delivery, published_sha) in rows {
        let settings = serde_json::from_str::<DeliverySettings>(&delivery)?;
        get_repository(connection, repository_id)?;
        observations.push(DeliveryObservation {
            task_id,
            settings,
            pr_number,
            published_sha,
        });
    }
    Ok(observations)
}

/// Create one deduplicated `NotifyJob` and move its Task to `awaiting_decision`.
///
/// The transaction re-evaluates the pure delivery decision so a poll that
/// already moved the facts cannot wake the orchestrator for a stale review.
/// The unique `(task_id, sha, review_id)` index is the authority for
/// at-most-once wakeup per review.
pub fn start_notify_job(
    connection: &mut Connection,
    repository_id: i64,
    task_id: i64,
    sha: &str,
    review_id: i64,
) -> Result<Option<NotifyJob>> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, task_id)?;
    if task.repository_id != repository_id {
        return Err(Error::invalid(format!(
            "task {task_id} does not belong to repository {repository_id}"
        )));
    }
    if task_in_abandoned_campaign(&transaction, task_id)? {
        return Ok(None);
    }
    let snapshot = load_delivery_task(&transaction, task)?;
    let settings = snapshot.task.delivery.clone().ok_or_else(|| {
        Error::invalid(format!(
            "task {task_id} has no bound GitHub delivery settings"
        ))
    })?;
    let requested = matches!(
        crate::reconcile::decide_delivery(&settings, &snapshot),
        crate::reconcile::Decision::StartNotifyJob {
            task_id: decision_task,
            sha: decision_sha,
            review_id: decision_review,
        } if decision_task == task_id
            && decision_sha == sha
            && decision_review == review_id
    );
    if !requested {
        return Ok(None);
    }
    let review = repair_feedback(
        &transaction,
        task_id,
        sha,
        review_id,
        &settings.trusted_reviewers,
        true,
    )?
    .ok_or_else(|| {
        Error::conflict(format!(
            "review {review_id} is no longer a trusted COMMENTED review on {sha}"
        ))
    })?;
    let payload = notify_payload(&transaction, &snapshot, &settings, review)?;
    let payload = serde_json::to_string(&payload)?;
    let created_at_ms = now_ms()?;
    if let Err(error) = transaction.execute(
        "INSERT INTO notify_jobs \
             (repository_id, task_id, sha, review_id, status, payload, created_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            repository_id,
            task_id,
            sha,
            review_id,
            CodeJobStatus::Running.as_str(),
            payload,
            created_at_ms
        ],
    ) {
        return Err(map_notify_job_error(error, sha, review_id));
    }
    transaction.execute(
        "UPDATE tasks SET status = ?1 WHERE id = ?2 AND status = ?3",
        params![AWAITING_DECISION, task_id, CHECKED],
    )?;
    let job = get_notify_job(&transaction, transaction.last_insert_rowid())?;
    transaction.commit()?;
    Ok(Some(job))
}

fn map_notify_job_error(error: rusqlite::Error, sha: &str, review_id: i64) -> Error {
    match &error {
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Error::conflict(format!(
                "an orchestrator wakeup is already recorded for review {review_id} on {sha}"
            ))
        }
        _ => Error::Database(error),
    }
}

fn notify_payload(
    connection: &Connection,
    snapshot: &DeliveryTaskSnapshot,
    settings: &DeliverySettings,
    review: RepairFeedback,
) -> Result<NotifyPayload> {
    let mut local_checks = match latest_code_job_for_task(connection, snapshot.task.id)? {
        Some(job) => job.checks,
        None => Vec::new(),
    };
    local_checks.truncate(MAX_NOTIFY_LOCAL_CHECKS);
    for check in &mut local_checks {
        check.output = truncate_text(std::mem::take(&mut check.output), MAX_NOTIFY_CHECK_OUTPUT);
    }
    let head_checks = snapshot
        .checks_for(&review.reviewed_sha)
        .map(|check| NotifyHeadCheck {
            name: check.name.clone(),
            run_id: check.run_id,
            status: check.status.clone(),
            conclusion: check.conclusion.clone(),
        })
        .take(MAX_NOTIFY_LOCAL_CHECKS)
        .collect();
    Ok(NotifyPayload {
        task_id: snapshot.task.id,
        repository_id: snapshot.task.repository_id,
        sha: review.reviewed_sha.clone(),
        review_id: review.review_id,
        base_sha: snapshot.task.base_sha.clone(),
        branch: snapshot.task.branch.clone(),
        pr_number: snapshot.task.pr_number,
        pr_url: snapshot.task.pr_url.clone(),
        head_sha: snapshot.pr.as_ref().map(|pr| pr.head_sha.clone()),
        base_branch: settings.base_branch.clone(),
        merge_authorized: snapshot.task.authorization.merge,
        acceptance: snapshot.task.acceptance.clone(),
        review_state: "COMMENTED".to_owned(),
        review,
        local_checks,
        head_checks,
    })
}

pub fn get_notify_job(connection: &Connection, id: i64) -> Result<NotifyJob> {
    let stored = connection
        .query_row(
            "SELECT id, repository_id, task_id, sha, review_id, status, payload, failure, \
                    created_at_ms, finished_at_ms \
             FROM notify_jobs WHERE id = ?1",
            [id],
            stored_notify_job_row,
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("notify job {id} does not exist")))?;
    stored.into_job()
}

pub fn list_notify_jobs(connection: &Connection, task_id: i64) -> Result<Vec<NotifyJob>> {
    let mut statement = connection.prepare(
        "SELECT id, repository_id, task_id, sha, review_id, status, payload, failure, \
                created_at_ms, finished_at_ms \
         FROM notify_jobs WHERE task_id = ?1 ORDER BY id",
    )?;
    let rows = statement
        .query_map([task_id], stored_notify_job_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().map(StoredNotifyJob::into_job).collect()
}

/// Finish one `NotifyJob`; a genuine wakeup failure also fails its Task.
pub fn finish_notify_job(
    connection: &mut Connection,
    job_id: i64,
    status: CodeJobStatus,
    failure: Option<&str>,
) -> Result<NotifyJob> {
    if status == CodeJobStatus::Running {
        return Err(Error::internal("cannot finish a notify job as running"));
    }
    let finished_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let job = get_notify_job(&transaction, job_id)?;
    if job.status != CodeJobStatus::Running {
        return Err(Error::conflict(format!(
            "notify job {job_id} is already terminal"
        )));
    }
    transaction.execute(
        "UPDATE notify_jobs SET status = ?1, failure = ?2, finished_at_ms = ?3 WHERE id = ?4",
        params![status.as_str(), failure, finished_at_ms, job_id],
    )?;
    if status == CodeJobStatus::Failed {
        transaction.execute(
            "UPDATE tasks SET status = ?1, failure = ?2, delivery_pending = 0 \
             WHERE id = ?3 AND status = ?4",
            params![
                FAILED,
                failure.unwrap_or("responsible orchestrator wakeup failed"),
                job.task_id,
                AWAITING_DECISION
            ],
        )?;
    }
    let job = get_notify_job(&transaction, job_id)?;
    transaction.commit()?;
    Ok(job)
}

/// Mark wakeups interrupted by a prior daemon instance.
///
/// Their Task stays in `awaiting_decision` until the reconciler fails it
/// closed: an unconfirmed wakeup must never silently wait for a human.
pub fn mark_running_notify_jobs_interrupted(connection: &mut Connection) -> Result<()> {
    let finished_at_ms = now_ms()?;
    connection.execute(
        "UPDATE notify_jobs SET status = ?1, finished_at_ms = ?2 WHERE status = ?3",
        params![INTERRUPTED, finished_at_ms, CodeJobStatus::Running.as_str()],
    )?;
    Ok(())
}

/// Record one `(sha, review_id)`-bound orchestrator decision.
///
/// The decision is accepted only after a successful wakeup for that exact
/// trusted `COMMENTED` review on the exact current head. It cannot change the
/// review fact, repository trust, merge authority, or selected checks.
pub fn record_decision(
    connection: &mut Connection,
    task_id: i64,
    sha: &str,
    review_id: i64,
    decision: TaskDecision,
) -> Result<Task> {
    let created_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, task_id)?;
    if task.status != TaskStatus::AwaitingDecision {
        return Err(Error::conflict(format!(
            "task {task_id} is {} and is not awaiting a decision",
            task.status.as_str()
        )));
    }
    if task.candidate_sha.as_deref() != Some(sha) || task.published_sha.as_deref() != Some(sha) {
        return Err(Error::conflict(format!(
            "decision for {sha} is stale; task {task_id} is bound to a different head"
        )));
    }
    let pr = transaction
        .query_row(
            "SELECT state, head_sha, merged FROM pull_requests WHERE task_id = ?1",
            [task_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| {
            Error::conflict(format!(
                "task {task_id} has no pull request for decision {sha}"
            ))
        })?;
    if pr.0 != "open" || pr.2 || pr.1 != sha {
        return Err(Error::conflict(format!(
            "decision for {sha} is stale; the task pull request is not open at that head"
        )));
    }
    let settings = task.delivery.clone().ok_or_else(|| {
        Error::conflict(format!(
            "task {task_id} has no trusted delivery settings for a decision"
        ))
    })?;
    let review = transaction
        .query_row(
            "SELECT sha, state, author FROM github_reviews \
             WHERE task_id = ?1 AND review_id = ?2",
            params![task_id, review_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| {
            Error::conflict(format!(
                "review {review_id} does not exist for task {task_id}"
            ))
        })?;
    if review.0 != sha || review.1 != "COMMENTED" {
        return Err(Error::conflict(format!(
            "review {review_id} is not a COMMENTED review on {sha}"
        )));
    }
    if !settings
        .trusted_reviewers
        .iter()
        .any(|trusted| trusted.eq_ignore_ascii_case(&review.2))
    {
        return Err(Error::conflict(format!(
            "review {review_id} is not from a trusted reviewer"
        )));
    }
    let reviews = load_review_facts(&transaction, task_id)?;
    let newest = crate::reconcile::latest_commented(
        reviews.iter().filter(|review| review.sha == sha),
        &settings.trusted_reviewers,
    )
    .ok_or_else(|| {
        Error::conflict(format!(
            "task {task_id} has no trusted COMMENTED review on {sha}"
        ))
    })?;
    if newest.review_id != review_id {
        return Err(Error::conflict(format!(
            "review {review_id} was superseded by COMMENTED review {} on {sha}",
            newest.review_id
        )));
    }
    let wakeup: i64 = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM notify_jobs \
         WHERE task_id = ?1 AND sha = ?2 AND review_id = ?3 AND status = ?4)",
        params![task_id, sha, review_id, CodeJobStatus::Succeeded.as_str()],
        |row| row.get(0),
    )?;
    if wakeup == 0 {
        return Err(Error::conflict(format!(
            "responsible orchestrator wakeup for review {review_id} on {sha} is not confirmed"
        )));
    }
    if let Err(error) = transaction.execute(
        "INSERT INTO task_decisions (task_id, sha, review_id, decision, created_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![task_id, sha, review_id, decision.as_str(), created_at_ms],
    ) {
        return Err(match &error {
            rusqlite::Error::SqliteFailure(code, _)
                if code.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Error::conflict(format!(
                    "a decision is already recorded for review {review_id} on {sha}"
                ))
            }
            _ => Error::Database(error),
        });
    }
    transaction.execute(
        "UPDATE tasks SET status = ?1 WHERE id = ?2 AND status = ?3",
        params![CHECKED, task_id, AWAITING_DECISION],
    )?;
    let task = get_task(&transaction, task_id)?;
    transaction.commit()?;
    Ok(task)
}

/// Whether an exact repair decision exists for this review.
pub fn repair_decision_exists(
    connection: &Connection,
    task_id: i64,
    sha: &str,
    review_id: i64,
) -> Result<bool> {
    let found: i64 = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_decisions \
         WHERE task_id = ?1 AND sha = ?2 AND review_id = ?3 AND decision = ?4)",
        params![task_id, sha, review_id, TaskDecision::Repair.as_str()],
        |row| row.get(0),
    )?;
    Ok(found != 0)
}

/// Create the durable `CodeJob` record before any VM is created.
///
/// The partial unique index on running jobs is the authority for
/// per-repository exclusivity, including tasks admitted through linked
/// worktrees that share one canonical repository.
pub fn start_code_job(
    connection: &mut Connection,
    repository_id: i64,
    task_id: i64,
    source_sha: &str,
    vm_namespace: &str,
) -> Result<CodeJob> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, task_id)?;
    if task.repository_id != repository_id {
        return Err(Error::invalid(format!(
            "task {task_id} does not belong to repository {repository_id}"
        )));
    }
    if task.status != TaskStatus::Admitted {
        return Err(Error::conflict(format!(
            "task {task_id} is {} and cannot run",
            task.status.as_str()
        )));
    }
    let branch = task_branch(&database_namespace(&transaction)?, task_id);
    transaction.execute(
        "UPDATE tasks SET candidate_sha = NULL, delivery_pending = 0, \
             branch = COALESCE(branch, ?1) WHERE id = ?2",
        params![branch, task_id],
    )?;
    let job = insert_code_job(
        &transaction,
        repository_id,
        task_id,
        source_sha,
        vm_namespace,
        None,
    )?;
    transaction.commit()?;
    Ok(job)
}

/// Create one durable repair `CodeJob` for its exact triggering review.
///
/// The insertion transaction re-evaluates the effective delivery decision over
/// the current durable facts, so an asynchronous preflight cannot start a
/// repair after the head moved or a trusted approval superseded the review.
/// The partial unique index on `(task_id, source_sha, repair_review_id)` is the
/// authority for at-most-once repair dispatch per `(sha, review_id)`.
pub fn start_repair_code_job(
    connection: &mut Connection,
    repository_id: i64,
    task_id: i64,
    feedback: &RepairFeedback,
    vm_namespace: &str,
) -> Result<Option<CodeJob>> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, task_id)?;
    if task.repository_id != repository_id {
        return Err(Error::invalid(format!(
            "task {task_id} does not belong to repository {repository_id}"
        )));
    }
    if task_in_abandoned_campaign(&transaction, task_id)? {
        return Ok(None);
    }
    let snapshot = load_delivery_task(&transaction, task)?;
    let settings = snapshot.task.delivery.clone().ok_or_else(|| {
        Error::invalid(format!(
            "task {task_id} has no bound GitHub delivery settings"
        ))
    })?;
    let decision = crate::reconcile::decide_delivery(&settings, &snapshot);
    let requested = matches!(
        decision,
        crate::reconcile::Decision::StartRepairCodeJob {
            task_id: decision_task,
            ref reviewed_sha,
            review_id: decision_review,
        } if decision_task == task_id
            && reviewed_sha == &feedback.reviewed_sha
            && decision_review == feedback.review_id
    );
    if !requested {
        return Ok(None);
    }
    let allow_commented = repair_decision_exists(
        &transaction,
        task_id,
        &feedback.reviewed_sha,
        feedback.review_id,
    )?;
    let Some(feedback) = repair_feedback(
        &transaction,
        task_id,
        &feedback.reviewed_sha,
        feedback.review_id,
        &settings.trusted_reviewers,
        allow_commented,
    )?
    else {
        return Ok(None);
    };
    let job = insert_code_job(
        &transaction,
        repository_id,
        task_id,
        &feedback.reviewed_sha,
        vm_namespace,
        Some(&feedback),
    )?;
    // A newer `CHANGES_REQUESTED` supersedes an outstanding COMMENTED
    // decision, so the freshly inserted repair must be executable immediately.
    transaction.execute(
        "UPDATE tasks SET status = ?1 WHERE id = ?2 AND status = ?3",
        params![CHECKED, task_id, AWAITING_DECISION],
    )?;
    transaction.commit()?;
    Ok(Some(job))
}

fn insert_code_job(
    connection: &Connection,
    repository_id: i64,
    task_id: i64,
    source_sha: &str,
    vm_namespace: &str,
    repair: Option<&RepairFeedback>,
) -> Result<CodeJob> {
    let created_at_ms = now_ms()?;
    let repair_review_id = repair.map(|feedback| feedback.review_id);
    let repair_feedback = repair.map(serde_json::to_string).transpose()?;
    if let Err(error) = connection.execute(
        "INSERT INTO code_jobs \
             (repository_id, task_id, status, source_sha, implementer_vm, verifier_vm, \
              checks, repair_review_id, repair_feedback, created_at_ms) \
         VALUES (?1, ?2, ?3, ?4, '', '', '[]', ?5, ?6, ?7)",
        params![
            repository_id,
            task_id,
            CodeJobStatus::Running.as_str(),
            source_sha,
            repair_review_id,
            repair_feedback,
            created_at_ms
        ],
    ) {
        return Err(map_code_job_error(error, repository_id, repair.is_some()));
    }
    let job_id = connection.last_insert_rowid();
    let implementer_vm = format!("{vm_namespace}-{job_id}-implementer");
    let verifier_vm = format!("{vm_namespace}-{job_id}-verifier");
    connection.execute(
        "UPDATE code_jobs SET implementer_vm = ?1, verifier_vm = ?2 WHERE id = ?3",
        params![implementer_vm, verifier_vm, job_id],
    )?;
    let job = get_code_job(connection, job_id)?;
    Ok(job)
}

fn map_code_job_error(error: rusqlite::Error, repository_id: i64, repair: bool) -> Error {
    match &error {
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            if repair {
                Error::conflict("this review already has a repair CodeJob")
            } else {
                Error::conflict(format!(
                    "repository {repository_id} already has an active CodeJob"
                ))
            }
        }
        _ => Error::Database(error),
    }
}

/// Record the host-verified frozen candidate while the job is still running.
pub fn record_code_job_candidate(
    connection: &mut Connection,
    job_id: i64,
    candidate_sha: &str,
) -> Result<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let job = get_code_job(&transaction, job_id)?;
    if job.status != CodeJobStatus::Running {
        return Err(Error::conflict(format!(
            "code job {job_id} is already terminal"
        )));
    }
    transaction.execute(
        "UPDATE code_jobs SET candidate_sha = ?1 WHERE id = ?2",
        params![candidate_sha, job_id],
    )?;
    // Only an abandoned Campaign pins the Task to its dispatched merge SHA;
    // ordinary Campaigns keep the successful repair's candidate.
    let abandoned = task_in_abandoned_campaign(&transaction, job.task_id)?;
    if !abandoned || !delivery_merge_dispatched(&transaction, job.task_id)? {
        transaction.execute(
            "UPDATE tasks SET candidate_sha = ?1 WHERE id = ?2",
            params![candidate_sha, job.task_id],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

/// Finish one `CodeJob` and its Task in a single transaction.
///
/// Cancellation recorded on the Task wins over a success or failure that was
/// already being finalized, and `interrupted` leaves the Task admitted so the
/// reconciler can retry it after a daemon restart.
pub fn finish_code_job(
    connection: &mut Connection,
    job_id: i64,
    status: CodeJobStatus,
    candidate_sha: Option<&str>,
    checks: &[CheckEvidence],
    failure: Option<&str>,
    cleanup_pending: bool,
) -> Result<CodeJob> {
    if status == CodeJobStatus::Running {
        return Err(Error::internal("cannot finish a job as running"));
    }
    let checks = serde_json::to_string(checks)?;
    let finished_at_ms = now_ms()?;

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let job = get_code_job(&transaction, job_id)?;
    if job.status != CodeJobStatus::Running {
        return Err(Error::conflict(format!(
            "code job {job_id} is already terminal"
        )));
    }
    let task = get_task(&transaction, job.task_id)?;
    let cancelled = task.status == TaskStatus::Cancelled;
    let status = if cancelled && status != CodeJobStatus::Interrupted {
        CodeJobStatus::Cancelled
    } else {
        status
    };
    transaction.execute(
        "UPDATE code_jobs SET status = ?1, candidate_sha = COALESCE(?2, candidate_sha), \
             checks = ?3, failure = ?4, cleanup_pending = ?5, finished_at_ms = ?6 \
         WHERE id = ?7",
        params![
            status.as_str(),
            candidate_sha,
            checks,
            failure,
            cleanup_pending,
            finished_at_ms,
            job_id
        ],
    )?;

    if status == CodeJobStatus::Interrupted && task.status == TaskStatus::Admitted {
        transaction.execute(
            "UPDATE tasks SET candidate_sha = NULL WHERE id = ?1",
            [job.task_id],
        )?;
    }
    if status != CodeJobStatus::Interrupted && task.status == TaskStatus::Admitted {
        let task_status = match status {
            CodeJobStatus::Succeeded => TaskStatus::Checked,
            CodeJobStatus::Failed => TaskStatus::Failed,
            CodeJobStatus::Cancelled => TaskStatus::Cancelled,
            CodeJobStatus::Running | CodeJobStatus::Interrupted => TaskStatus::Admitted,
        };
        let task_failure = if status == CodeJobStatus::Failed {
            failure
        } else {
            None
        };
        let delivery = if task_status == TaskStatus::Checked {
            get_delivery_settings(&transaction, job.repository_id)?
        } else {
            None
        };
        let delivery_pending = delivery.is_some();
        let delivery = delivery
            .map(|settings| serde_json::to_string(&settings))
            .transpose()?;
        transaction.execute(
            "UPDATE tasks SET status = ?1, candidate_sha = COALESCE(?2, candidate_sha), \
                 failure = COALESCE(?3, failure), delivery_pending = ?4, delivery = ?5 \
             WHERE id = ?6 AND status = ?7",
            params![
                task_status.as_str(),
                candidate_sha,
                task_failure,
                i64::from(delivery_pending),
                delivery,
                job.task_id,
                TaskStatus::Admitted.as_str()
            ],
        )?;
    }
    if job.repair_review_id.is_some() && task.status == TaskStatus::Checked {
        let repair_failure = match status {
            CodeJobStatus::Failed => Some(failure.unwrap_or("repair CodeJob failed")),
            CodeJobStatus::Interrupted => Some(
                "repair CodeJob was interrupted before its candidate was verified; \
                 the task is failed rather than publishing an unverified commit",
            ),
            _ => None,
        };
        if let Some(repair_failure) = repair_failure {
            transaction.execute(
                "UPDATE tasks SET status = ?1, candidate_sha = ?2, failure = ?3, \
                     delivery_pending = 0 WHERE id = ?4 AND status = ?5",
                params![
                    TaskStatus::Failed.as_str(),
                    job.source_sha,
                    repair_failure,
                    job.task_id,
                    TaskStatus::Checked.as_str()
                ],
            )?;
        }
    }
    let job = get_code_job(&transaction, job_id)?;
    transaction.commit()?;
    Ok(job)
}

/// Mark every running job as interrupted and return all jobs whose VMs still
/// need exact-name removal, including failed or cancelled jobs from an earlier
/// daemon instance. Only this state directory's jobs are visible here.
pub fn mark_running_jobs_interrupted(connection: &mut Connection) -> Result<Vec<CodeJob>> {
    let finished_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "UPDATE code_jobs SET status = ?1, cleanup_pending = 1, finished_at_ms = ?2 \
         WHERE status = ?3",
        params![INTERRUPTED, finished_at_ms, CodeJobStatus::Running.as_str()],
    )?;
    transaction.execute(
        "UPDATE tasks SET candidate_sha = NULL WHERE status = ?1 AND id IN (\
             SELECT task_id FROM code_jobs WHERE status = ?2)",
        params![ADMITTED, INTERRUPTED],
    )?;
    transaction.execute(
        "UPDATE tasks SET status = ?1, candidate_sha = (\
             SELECT source_sha FROM code_jobs c WHERE c.task_id = tasks.id \
             AND c.repair_review_id IS NOT NULL ORDER BY c.id DESC LIMIT 1\
         ), failure = ?2, delivery_pending = 0 \
         WHERE status = ?3 AND id IN (\
             SELECT task_id FROM code_jobs \
             WHERE status = ?4 AND repair_review_id IS NOT NULL)",
        params![
            FAILED,
            "repair CodeJob was interrupted before its candidate was verified; \
             the task is failed rather than publishing an unverified commit",
            CHECKED,
            INTERRUPTED
        ],
    )?;
    let mut statement = transaction.prepare(
        "SELECT id, repository_id, task_id, status, source_sha, candidate_sha, \
                implementer_vm, verifier_vm, checks, failure, cleanup_pending, \
                repair_review_id, repair_feedback, created_at_ms, finished_at_ms \
         FROM code_jobs WHERE cleanup_pending = 1 ORDER BY id",
    )?;
    let jobs = statement
        .query_map([], stored_code_job_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let jobs = jobs
        .into_iter()
        .map(StoredCodeJob::into_job)
        .collect::<Result<Vec<_>>>()?;
    transaction.commit()?;
    Ok(jobs)
}

pub fn clear_cleanup_pending(connection: &mut Connection, job_id: i64) -> Result<()> {
    connection.execute(
        "UPDATE code_jobs SET cleanup_pending = 0 WHERE id = ?1",
        [job_id],
    )?;
    Ok(())
}

pub fn latest_code_job_for_task(connection: &Connection, task_id: i64) -> Result<Option<CodeJob>> {
    connection
        .query_row(
            "SELECT id, repository_id, task_id, status, source_sha, candidate_sha, \
                    implementer_vm, verifier_vm, checks, failure, cleanup_pending, \
                    repair_review_id, repair_feedback, created_at_ms, finished_at_ms \
             FROM code_jobs WHERE task_id = ?1 ORDER BY id DESC LIMIT 1",
            [task_id],
            stored_code_job_row,
        )
        .optional()?
        .map(StoredCodeJob::into_job)
        .transpose()
}

pub fn get_code_job(connection: &Connection, id: i64) -> Result<CodeJob> {
    let stored = connection
        .query_row(
            "SELECT id, repository_id, task_id, status, source_sha, candidate_sha, \
                    implementer_vm, verifier_vm, checks, failure, cleanup_pending, \
                    repair_review_id, repair_feedback, created_at_ms, finished_at_ms \
             FROM code_jobs WHERE id = ?1",
            [id],
            stored_code_job_row,
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("code job {id} does not exist")))?;
    stored.into_job()
}

pub fn list_code_jobs(connection: &Connection, task_id: Option<i64>) -> Result<Vec<CodeJob>> {
    let mut jobs = Vec::new();
    match task_id {
        Some(task_id) => {
            let mut statement = connection.prepare(
                "SELECT id, repository_id, task_id, status, source_sha, candidate_sha, \
                        implementer_vm, verifier_vm, checks, failure, cleanup_pending, \
                        repair_review_id, repair_feedback, created_at_ms, finished_at_ms \
                 FROM code_jobs WHERE task_id = ?1 ORDER BY id",
            )?;
            let rows = statement.query_map([task_id], stored_code_job_row)?;
            for row in rows {
                jobs.push(row?.into_job()?);
            }
        }
        None => {
            let mut statement = connection.prepare(
                "SELECT id, repository_id, task_id, status, source_sha, candidate_sha, \
                        implementer_vm, verifier_vm, checks, failure, cleanup_pending, \
                        repair_review_id, repair_feedback, created_at_ms, finished_at_ms \
                 FROM code_jobs ORDER BY id",
            )?;
            let rows = statement.query_map([], stored_code_job_row)?;
            for row in rows {
                jobs.push(row?.into_job()?);
            }
        }
    }
    Ok(jobs)
}

/// Validate one Campaign Goal and its proposal DAG before publication.
pub(crate) fn validate_new_campaign(campaign: &NewCampaign) -> Result<()> {
    validate_exact_sha("anchor_sha", &campaign.anchor_sha)?;
    validate_text("goal", &campaign.goal)?;
    let mut proposals_by_key = std::collections::HashMap::new();
    for proposal in &campaign.proposals {
        validate_text("proposal key", &proposal.key)?;
        validate_exact_sha("base_sha", &proposal.base_sha)?;
        normalize_acceptance(proposal.acceptance.clone())?;
        if proposal.resolves.is_some() {
            return Err(Error::invalid(format!(
                "initial proposal {} cannot resolve an earlier gap",
                proposal.key
            )));
        }
        if proposals_by_key
            .insert(proposal.key.as_str(), proposal)
            .is_some()
        {
            return Err(Error::invalid(format!(
                "proposal key {} is duplicated",
                proposal.key
            )));
        }
    }
    for proposal in &campaign.proposals {
        let mut seen = std::collections::HashSet::new();
        for dependency in &proposal.dependencies {
            validate_text("dependency", dependency)?;
            if !seen.insert(dependency.as_str()) {
                return Err(Error::invalid(format!(
                    "proposal {} lists dependency {} more than once",
                    proposal.key, dependency
                )));
            }
            if dependency == &proposal.key {
                return Err(Error::invalid(format!(
                    "proposal {} cannot depend on itself",
                    proposal.key
                )));
            }
            if !proposals_by_key.contains_key(dependency.as_str()) {
                return Err(Error::invalid(format!(
                    "proposal {} depends on unknown proposal {}",
                    proposal.key, dependency
                )));
            }
        }
    }
    let mut visiting = std::collections::HashSet::new();
    let mut visited = std::collections::HashSet::new();
    for proposal in &campaign.proposals {
        visit_campaign_proposal(
            &proposal.key,
            &proposals_by_key,
            &mut visiting,
            &mut visited,
        )?;
    }
    Ok(())
}

fn visit_campaign_proposal<'a>(
    key: &'a str,
    proposals: &std::collections::HashMap<&'a str, &'a NewCampaignTask>,
    visiting: &mut std::collections::HashSet<&'a str>,
    visited: &mut std::collections::HashSet<&'a str>,
) -> Result<()> {
    if visited.contains(key) {
        return Ok(());
    }
    if !visiting.insert(key) {
        return Err(Error::invalid(format!(
            "campaign dependency cycle includes proposal {key}"
        )));
    }
    let proposal = proposals.get(key).ok_or_else(|| {
        Error::internal(format!(
            "proposal {key} disappeared during campaign validation"
        ))
    })?;
    for dependency in &proposal.dependencies {
        visit_campaign_proposal(dependency, proposals, visiting, visited)?;
    }
    visiting.remove(key);
    visited.insert(key);
    Ok(())
}

/// Publish one immutable Campaign Goal and its Task proposals.
pub fn publish_campaign(connection: &mut Connection, campaign: &NewCampaign) -> Result<Campaign> {
    validate_new_campaign(campaign)?;
    let created_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    get_repository(&transaction, campaign.repository_id)?;
    for proposal in &campaign.proposals {
        get_repository(&transaction, proposal.repository_id)?;
    }
    transaction.execute(
        "INSERT INTO campaigns (repository_id, anchor_sha, goal, created_at_ms) \
         VALUES (?1, ?2, ?3, ?4)",
        params![
            campaign.repository_id,
            campaign.anchor_sha,
            campaign.goal,
            created_at_ms
        ],
    )?;
    let campaign_id = transaction.last_insert_rowid();
    for proposal in &campaign.proposals {
        let acceptance =
            serde_json::to_string(&normalize_acceptance(proposal.acceptance.clone())?)?;
        let dependencies = serde_json::to_string(&proposal.dependencies)?;
        transaction.execute(
            "INSERT INTO campaign_tasks \
                 (campaign_id, proposal_key, repository_id, base_sha, acceptance, \
                  merge_authorized, dependencies) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                campaign_id,
                proposal.key,
                proposal.repository_id,
                proposal.base_sha,
                acceptance,
                i64::from(proposal.authorization.merge),
                dependencies
            ],
        )?;
    }
    let campaign = load_campaign(&transaction, campaign_id)?;
    transaction.commit()?;
    Ok(campaign)
}

/// Load one published Campaign and the current state of its proposals.
pub fn get_campaign(connection: &Connection, id: i64) -> Result<Campaign> {
    load_campaign(connection, id)
}

fn load_campaign(connection: &Connection, id: i64) -> Result<Campaign> {
    let stored = connection
        .query_row(
            "SELECT id, repository_id, anchor_sha, goal, status, created_at_ms \
             FROM campaigns WHERE id = ?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("campaign {id} does not exist")))?;
    let mut statement = connection.prepare(
        "SELECT ct.id, ct.proposal_key, ct.repository_id, ct.base_sha, ct.acceptance, \
                ct.merge_authorized, ct.dependencies, ct.corrective, ct.resolves, \
                ct.assessment_trigger, ct.task_id, t.status, t.candidate_sha, t.failure, \
                t.branch, t.published_sha, t.delivery \
         FROM campaign_tasks ct LEFT JOIN tasks t ON t.id = ct.task_id \
         WHERE ct.campaign_id = ?1 ORDER BY ct.id",
    )?;
    let rows = statement
        .query_map([id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, bool>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, bool>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<i64>>(10)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, Option<String>>(13)?,
                row.get::<_, Option<String>>(14)?,
                row.get::<_, Option<String>>(15)?,
                row.get::<_, Option<String>>(16)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut proposals = Vec::with_capacity(rows.len());
    for (
        proposal_id,
        key,
        repository_id,
        base_sha,
        acceptance,
        merge_authorized,
        dependencies,
        corrective,
        resolves,
        assessment_trigger,
        task_id,
        task_status,
        task_candidate_sha,
        task_failure,
        task_branch,
        task_published_sha,
        task_delivery,
    ) in rows
    {
        // Requirements are bound to the Task when its CodeJob finishes. A
        // later repository-delivery change never rewrites an existing Task.
        let delivery_settings = match task_delivery {
            Some(delivery) => Some(serde_json::from_str::<DeliverySettings>(&delivery)?),
            None => None,
        };
        let delivery_configured = delivery_settings.is_some();
        let required_checks = delivery_settings
            .as_ref()
            .map(|settings| settings.checks.clone())
            .unwrap_or_default();
        let delivery_base_branch = delivery_settings
            .as_ref()
            .map(|settings| settings.base_branch.clone());
        let mut delivery = None;
        let mut checks = Vec::new();
        let mut head_checks = Vec::new();
        if let Some(task_id) = task_id {
            if let Some(pr) = connection
                .query_row(
                    "SELECT number, url, state, head_sha, head_ref, base_branch, merged \
                     FROM pull_requests WHERE task_id = ?1",
                    [task_id],
                    |row| {
                        Ok(CampaignDeliveryEvidence {
                            branch: None,
                            published_sha: None,
                            pr_number: Some(row.get(0)?),
                            pr_url: Some(row.get(1)?),
                            pr_state: Some(row.get(2)?),
                            pr_head_sha: Some(row.get(3)?),
                            pr_head_ref: Some(row.get(4)?),
                            pr_base_branch: Some(row.get(5)?),
                            pr_merged: row.get(6)?,
                        })
                    },
                )
                .optional()?
            {
                delivery = Some(pr);
            }
            if let Some(job) = latest_code_job_for_task(connection, task_id)? {
                checks = job.checks;
            }
            let mut statement = connection.prepare(
                "SELECT name, run_id, status, conclusion FROM github_check_runs \
                 WHERE task_id = ?1 AND sha = COALESCE(?2, sha) ORDER BY name, run_id",
            )?;
            head_checks = statement
                .query_map(params![task_id, task_candidate_sha], |row| {
                    Ok(NotifyHeadCheck {
                        name: row.get(0)?,
                        run_id: row.get(1)?,
                        status: row.get(2)?,
                        conclusion: row.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
        }
        if task_id.is_some() {
            let entry = delivery.get_or_insert(CampaignDeliveryEvidence {
                branch: None,
                published_sha: None,
                pr_number: None,
                pr_url: None,
                pr_state: None,
                pr_head_sha: None,
                pr_head_ref: None,
                pr_base_branch: None,
                pr_merged: false,
            });
            entry.branch = task_branch;
            entry.published_sha = task_published_sha;
        }
        proposals.push(CampaignTask {
            id: proposal_id,
            key,
            repository_id,
            base_sha,
            acceptance: serde_json::from_str(&acceptance)?,
            authorization: TaskAuthorization {
                merge: merge_authorized,
            },
            dependencies: serde_json::from_str(&dependencies)?,
            corrective,
            resolves,
            assessment_trigger,
            task_id,
            task_status: task_status
                .map(|status| TaskStatus::parse(&status))
                .transpose()?,
            task_candidate_sha,
            task_failure,
            delivery_configured,
            delivery_base_branch,
            required_checks,
            delivery,
            checks,
            head_checks,
        });
    }
    let mut statement = connection
        .prepare("SELECT id FROM campaign_checkpoints WHERE campaign_id = ?1 ORDER BY id")?;
    let checkpoints = statement
        .query_map([id], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut statement = connection.prepare(
        "SELECT trigger, evidence_hash, status FROM campaign_notify_jobs \
         WHERE campaign_id = ?1 ORDER BY id",
    )?;
    let notifications = statement
        .query_map([id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let notifications = notifications
        .into_iter()
        .map(|(trigger, evidence_hash, status)| {
            Ok(CampaignNotifyAttempt {
                trigger,
                evidence_hash,
                status: CodeJobStatus::parse(&status)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let assessment = connection
        .query_row(
            "SELECT trigger, evidence_hash, verdict, summary, accepted, created_at_ms \
             FROM campaign_assessments WHERE campaign_id = ?1 AND confirmed = 1 \
             ORDER BY created_at_ms DESC, trigger DESC LIMIT 1",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, bool>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()?;
    let assessment = match assessment {
        Some((trigger, evidence_hash, verdict, summary, accepted, created_at_ms)) => {
            Some(CampaignAssessment {
                trigger,
                evidence_hash,
                verdict: CampaignVerdict::parse(&verdict)?,
                summary,
                accepted,
                created_at_ms,
            })
        }
        None => None,
    };
    Ok(Campaign {
        id: stored.0,
        repository_id: stored.1,
        anchor_sha: stored.2,
        goal: stored.3,
        status: CampaignStatus::parse(&stored.4)?,
        created_at_ms: stored.5,
        checkpoints,
        assessment,
        notifications,
        proposals,
    })
}

/// Load every published Campaign for level-triggered release decisions.
pub fn campaign_snapshots(connection: &Connection) -> Result<Vec<Campaign>> {
    let transaction = connection.unchecked_transaction()?;
    let mut statement = transaction.prepare("SELECT id FROM campaigns ORDER BY id")?;
    let ids = statement
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let campaigns = ids
        .into_iter()
        .map(|id| load_campaign(&transaction, id))
        .collect::<Result<Vec<_>>>()?;
    transaction.commit()?;
    Ok(campaigns)
}

/// Load the exact host facts needed to release one ready Campaign proposal.
///
/// Returns `None` while the proposal is not the next ready release or has
/// already been admitted. Same-repository dependencies contribute their merged
/// candidate SHAs; cross-repository dependencies deliberately contribute none.
pub fn campaign_release(
    connection: &Connection,
    campaign_task_id: i64,
) -> Result<Option<CampaignRelease>> {
    let campaign_id = connection
        .query_row(
            "SELECT campaign_id FROM campaign_tasks WHERE id = ?1",
            [campaign_task_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .ok_or_else(|| {
            Error::not_found(format!("campaign task {campaign_task_id} does not exist"))
        })?;
    let campaign = load_campaign(connection, campaign_id)?;
    if !crate::reconcile::campaign_task_ready(&campaign, campaign_task_id) {
        return Ok(None);
    }
    let proposal = campaign
        .proposals
        .iter()
        .find(|proposal| proposal.id == campaign_task_id)
        .ok_or_else(|| {
            Error::internal(format!(
                "campaign task {campaign_task_id} disappeared from its campaign"
            ))
        })?;
    if proposal.task_id.is_some() {
        return Ok(None);
    }
    let mut same_repository_candidates = Vec::new();
    for dependency in &proposal.dependencies {
        let predecessors = crate::reconcile::campaign_effective_predecessors(
            &campaign,
            dependency,
            proposal.repository_id,
        );
        if predecessors.is_empty() {
            return Err(Error::internal(format!(
                "proposal {} has no delivered predecessor for {dependency}",
                proposal.key
            )));
        }
        for predecessor in predecessors {
            if predecessor.repository_id != proposal.repository_id {
                continue;
            }
            let task_id = predecessor.task_id.ok_or_else(|| {
                Error::internal(format!(
                    "same-repository predecessor {} is not released",
                    predecessor.key
                ))
            })?;
            let candidate_sha = connection
                .query_row(
                    "SELECT candidate_sha FROM tasks WHERE id = ?1",
                    [task_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
                .ok_or_else(|| {
                    Error::invalid(format!(
                        "merged same-repository predecessor {} has no candidate SHA",
                        predecessor.key
                    ))
                })?;
            same_repository_candidates.push(candidate_sha);
        }
    }
    same_repository_candidates.sort();
    same_repository_candidates.dedup();
    Ok(Some(CampaignRelease {
        campaign_task_id,
        key: proposal.key.clone(),
        repository_id: proposal.repository_id,
        base_sha: proposal.base_sha.clone(),
        acceptance: proposal.acceptance.clone(),
        authorization: proposal.authorization,
        delivery: get_delivery_settings(connection, proposal.repository_id)?,
        same_repository_candidates,
    }))
}

/// Release one ready Task proposal into a normal queued Task.
///
/// The transaction re-evaluates the pure Campaign decision over current durable
/// facts so a dependency that moved after the reconcile snapshot cannot release
/// a downstream Task early. `campaign_tasks.task_id` is the at-most-once
/// authority for one released Task per proposal.
pub fn release_campaign_task(
    connection: &mut Connection,
    campaign_task_id: i64,
) -> Result<Option<Task>> {
    release_campaign_task_at(connection, campaign_task_id, None)
}

/// Release one ready proposal at an exact already-verified integrated base.
///
/// The immutable proposal keeps its publication `base_sha`; only the admitted
/// Task records the host base that contains same-repository predecessor merges.
pub(crate) fn release_campaign_task_at(
    connection: &mut Connection,
    campaign_task_id: i64,
    integrated_base: Option<&str>,
) -> Result<Option<Task>> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(release) = campaign_release(&transaction, campaign_task_id)? else {
        transaction.commit()?;
        return Ok(None);
    };
    let base_sha = match (
        integrated_base,
        release.same_repository_candidates.is_empty(),
    ) {
        (Some(base_sha), _) => base_sha,
        (None, true) => release.base_sha.as_str(),
        (None, false) => {
            return Err(Error::invalid(format!(
                "campaign task {} requires an integrated base containing same-repository \
                 predecessor merges",
                release.key
            )));
        }
    };
    let task = admit_task_in(
        &transaction,
        release.repository_id,
        base_sha,
        release.acceptance,
        release.authorization,
    )?;
    transaction.execute(
        "UPDATE campaign_tasks SET task_id = ?1 WHERE id = ?2 AND task_id IS NULL",
        params![task.id, campaign_task_id],
    )?;
    transaction.commit()?;
    Ok(Some(task))
}

/// Append authorized corrective Task proposals to one published Goal.
///
/// Publication stays immutable: existing proposals are never rewritten. New
/// proposals may only target a repository already named by the Goal and may
/// claim merge authority only where the original Goal already carried it.
pub fn propose_campaign_tasks(
    connection: &mut Connection,
    campaign_id: i64,
    proposals: &[NewCampaignTask],
) -> Result<Campaign> {
    if proposals.is_empty() {
        return Err(Error::invalid(
            "corrective proposals must contain at least one proposal",
        ));
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let campaign = load_campaign(&transaction, campaign_id)?;
    if campaign.status != CampaignStatus::Published {
        return Err(Error::conflict(format!(
            "campaign {campaign_id} is {} and cannot admit corrective proposals",
            campaign.status.as_str()
        )));
    }
    let assessment = campaign.assessment.as_ref().ok_or_else(|| {
        Error::conflict(format!(
            "campaign {campaign_id} has no recorded assessment to correct"
        ))
    })?;
    if assessment.verdict != CampaignVerdict::Gaps {
        return Err(Error::conflict(format!(
            "campaign {campaign_id} assessment is {} and does not request correction",
            assessment.verdict.as_str()
        )));
    }
    if assessment.evidence_hash != crate::reconcile::campaign_evidence_hash(&campaign) {
        return Err(Error::conflict(format!(
            "campaign {campaign_id} assessment is stale; the evidence frontier changed"
        )));
    }
    let mut repositories = std::collections::HashSet::new();
    repositories.insert(campaign.repository_id);
    let mut merge_authority = std::collections::HashSet::new();
    let mut dependencies = std::collections::HashMap::new();
    for proposal in &campaign.proposals {
        if !proposal.corrective {
            repositories.insert(proposal.repository_id);
            if proposal.authorization.merge {
                merge_authority.insert(proposal.repository_id);
            }
        }
        dependencies.insert(proposal.key.clone(), proposal.dependencies.clone());
    }
    let attempt_keys = campaign
        .proposals
        .iter()
        .filter(|proposal| proposal.corrective && proposal.resolves.is_some())
        .map(|proposal| proposal.key.clone())
        .collect::<std::collections::HashSet<_>>();
    let mut new_keys = std::collections::HashSet::new();
    let mut new_attempt_keys = std::collections::HashSet::new();
    for proposal in proposals {
        validate_text("proposal key", &proposal.key)?;
        validate_exact_sha("base_sha", &proposal.base_sha)?;
        normalize_acceptance(proposal.acceptance.clone())?;
        if dependencies.contains_key(&proposal.key) || !new_keys.insert(proposal.key.clone()) {
            return Err(Error::invalid(format!(
                "proposal key {} is duplicated",
                proposal.key
            )));
        }
        if proposal.resolves.is_some() {
            new_attempt_keys.insert(proposal.key.clone());
        }
        if !repositories.contains(&proposal.repository_id) {
            return Err(Error::invalid(format!(
                "corrective proposal {} targets repository {} outside the Goal scope",
                proposal.key, proposal.repository_id
            )));
        }
        if proposal.authorization.merge && !merge_authority.contains(&proposal.repository_id) {
            return Err(Error::invalid(format!(
                "corrective proposal {} expands merge authority outside the Goal",
                proposal.key
            )));
        }
        if let Some(target_key) = &proposal.resolves {
            validate_text("resolves", target_key)?;
            if target_key == &proposal.key {
                return Err(Error::invalid(format!(
                    "proposal {} cannot resolve itself",
                    proposal.key
                )));
            }
            let target = campaign
                .proposals
                .iter()
                .find(|candidate| &candidate.key == target_key)
                .ok_or_else(|| {
                    Error::invalid(format!(
                        "proposal {} resolves unknown proposal {target_key}",
                        proposal.key
                    ))
                })?;
            if target.corrective && target.resolves.is_some() {
                return Err(Error::invalid(format!(
                    "proposal {} must replace required work, not replacement attempt {target_key}",
                    proposal.key
                )));
            }
            if !crate::reconcile::campaign_proposal_replaceable(target) {
                return Err(Error::conflict(format!(
                    "proposal {} can only replace settled required work whose evidence is \
                     unsatisfied; {target_key} is {}",
                    proposal.key,
                    target
                        .task_status
                        .map_or("unreleased".to_owned(), |status| status.as_str().to_owned())
                )));
            }
            if target.repository_id != proposal.repository_id {
                return Err(Error::invalid(format!(
                    "proposal {} must resolve {target_key} in its original repository",
                    proposal.key
                )));
            }
            if proposal
                .dependencies
                .iter()
                .any(|dependency| dependency == target_key)
            {
                return Err(Error::invalid(format!(
                    "proposal {} cannot depend on the gap it resolves",
                    proposal.key
                )));
            }
            if proposal.authorization.merge && !target.authorization.merge {
                return Err(Error::invalid(format!(
                    "proposal {} expands merge authority beyond {target_key}",
                    proposal.key
                )));
            }
        }
        let mut seen = std::collections::HashSet::new();
        for dependency in &proposal.dependencies {
            validate_text("dependency", dependency)?;
            if !seen.insert(dependency.as_str()) {
                return Err(Error::invalid(format!(
                    "proposal {} lists dependency {} more than once",
                    proposal.key, dependency
                )));
            }
            if dependency == &proposal.key {
                return Err(Error::invalid(format!(
                    "proposal {} cannot depend on itself",
                    proposal.key
                )));
            }
        }
    }
    for proposal in proposals {
        for dependency in &proposal.dependencies {
            if attempt_keys.contains(dependency) || new_attempt_keys.contains(dependency.as_str()) {
                return Err(Error::invalid(format!(
                    "proposal {} cannot depend on replacement attempt {dependency}",
                    proposal.key
                )));
            }
            if !dependencies.contains_key(dependency) && !new_keys.contains(dependency.as_str()) {
                return Err(Error::invalid(format!(
                    "proposal {} depends on unknown proposal {}",
                    proposal.key, dependency
                )));
            }
        }
        dependencies.insert(proposal.key.clone(), proposal.dependencies.clone());
    }
    let mut visiting = std::collections::HashSet::new();
    let mut visited = std::collections::HashSet::new();
    for proposal in proposals {
        visit_campaign_dependencies(&proposal.key, &dependencies, &mut visiting, &mut visited)?;
    }
    for proposal in proposals {
        get_repository(&transaction, proposal.repository_id)?;
        let acceptance =
            serde_json::to_string(&normalize_acceptance(proposal.acceptance.clone())?)?;
        let dependencies = serde_json::to_string(&proposal.dependencies)?;
        transaction.execute(
            "INSERT INTO campaign_tasks \
                 (campaign_id, proposal_key, repository_id, base_sha, acceptance, \
                  merge_authorized, dependencies, corrective, resolves, assessment_trigger) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9)",
            params![
                campaign_id,
                proposal.key,
                proposal.repository_id,
                proposal.base_sha,
                acceptance,
                i64::from(proposal.authorization.merge),
                dependencies,
                proposal.resolves,
                assessment.trigger
            ],
        )?;
    }
    let campaign = load_campaign(&transaction, campaign_id)?;
    transaction.commit()?;
    Ok(campaign)
}

fn visit_campaign_dependencies(
    key: &str,
    dependencies: &std::collections::HashMap<String, Vec<String>>,
    visiting: &mut std::collections::HashSet<String>,
    visited: &mut std::collections::HashSet<String>,
) -> Result<()> {
    if visited.contains(key) {
        return Ok(());
    }
    if !visiting.insert(key.to_owned()) {
        return Err(Error::invalid(format!(
            "campaign dependency cycle includes proposal {key}"
        )));
    }
    if let Some(items) = dependencies.get(key) {
        for dependency in items {
            visit_campaign_dependencies(dependency, dependencies, visiting, visited)?;
        }
    }
    visiting.remove(key);
    visited.insert(key.to_owned());
    Ok(())
}

/// Whether one Task belongs to a terminally abandoned Campaign.
///
/// A Task in this state may keep observing its already dispatched delivery
/// outcome, but every new CodeJob, repair, wakeup, publication, or merge is
/// refused.
pub fn task_in_abandoned_campaign(connection: &Connection, task_id: i64) -> Result<bool> {
    let abandoned: i64 = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM campaign_tasks ct \
         JOIN campaigns c ON c.id = ct.campaign_id \
         WHERE ct.task_id = ?1 AND c.status = ?2)",
        params![task_id, ABANDONED],
        |row| row.get(0),
    )?;
    Ok(abandoned != 0)
}

/// Record terminal Campaign abandonment and cancel its withdrawable Tasks.
///
/// The status change and every member Task cancellation commit in one
/// transaction, so once abandonment is visible no new CodeJob, publication, or
/// merge can start for the Campaign. A Task whose merge request was already
/// dispatched cannot be withdrawn; its original candidate is restored so the
/// immutable merge outcome stays observable. Repeated abandonment returns the
/// current terminal Campaign without changing any durable fact.
pub fn abandon_campaign(connection: &mut Connection, campaign_id: i64) -> Result<Campaign> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let campaign = load_campaign(&transaction, campaign_id)?;
    match campaign.status {
        CampaignStatus::Abandoned => {
            transaction.commit()?;
            return Ok(campaign);
        }
        CampaignStatus::Accepted => {
            return Err(Error::conflict(format!(
                "campaign {campaign_id} is accepted and cannot be abandoned"
            )));
        }
        CampaignStatus::Published => {}
    }
    transaction.execute(
        "UPDATE campaigns SET status = ?1 WHERE id = ?2 AND status = ?3",
        params![ABANDONED, campaign_id, PUBLISHED],
    )?;
    transaction.execute(
        "UPDATE tasks SET status = ?1 \
         WHERE id IN (SELECT task_id FROM campaign_tasks \
                      WHERE campaign_id = ?2 AND task_id IS NOT NULL) \
           AND (status IN (?3, ?4) OR (status = ?5 AND delivery_pending = 1)) \
           AND NOT EXISTS (SELECT 1 FROM delivery_jobs dj \
                           WHERE dj.task_id = tasks.id AND dj.kind = ?6 \
                             AND dj.dispatched = 1 AND dj.status IN (?7, ?8))",
        params![
            CANCELLED,
            campaign_id,
            ADMITTED,
            AWAITING_DECISION,
            CHECKED,
            MERGE,
            RUNNING,
            INTERRUPTED
        ],
    )?;
    transaction.execute(
        "UPDATE tasks SET candidate_sha = (\
             SELECT expected_sha FROM delivery_jobs dj \
             WHERE dj.task_id = tasks.id AND dj.kind = ?2 AND dj.dispatched = 1 \
               AND dj.status IN (?3, ?4) ORDER BY dj.id DESC LIMIT 1) \
         WHERE id IN (SELECT task_id FROM campaign_tasks \
                      WHERE campaign_id = ?1 AND task_id IS NOT NULL) \
           AND EXISTS (SELECT 1 FROM delivery_jobs dj \
                       WHERE dj.task_id = tasks.id AND dj.kind = ?2 \
                         AND dj.dispatched = 1 AND dj.status IN (?3, ?4))",
        params![
            campaign_id,
            DeliveryJobKind::Merge.as_str(),
            RUNNING,
            INTERRUPTED
        ],
    )?;
    let campaign = load_campaign(&transaction, campaign_id)?;
    transaction.commit()?;
    Ok(campaign)
}

/// Record one explicit assessment checkpoint for the current frontier.
pub fn checkpoint_campaign(connection: &mut Connection, campaign_id: i64) -> Result<Campaign> {
    let created_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let campaign = load_campaign(&transaction, campaign_id)?;
    if campaign.status != CampaignStatus::Published {
        return Err(Error::conflict(format!(
            "campaign {campaign_id} is {} and cannot checkpoint",
            campaign.status.as_str()
        )));
    }
    transaction.execute(
        "INSERT INTO campaign_checkpoints (campaign_id, created_at_ms) VALUES (?1, ?2)",
        params![campaign_id, created_at_ms],
    )?;
    let campaign = load_campaign(&transaction, campaign_id)?;
    transaction.commit()?;
    Ok(campaign)
}

/// The host wake command that serves this Campaign's anchor repository.
pub fn campaign_wake_command(connection: &Connection, campaign_id: i64) -> Result<Option<String>> {
    let campaign = load_campaign(connection, campaign_id)?;
    let anchor = get_delivery_settings(connection, campaign.repository_id)?;
    if let Some(command) = anchor.and_then(|settings| settings.wake_command) {
        return Ok(Some(command));
    }
    for proposal in &campaign.proposals {
        if let Some(command) = get_delivery_settings(connection, proposal.repository_id)?
            .and_then(|settings| settings.wake_command)
        {
            return Ok(Some(command));
        }
    }
    Ok(None)
}

/// Create one deduplicated Campaign assessment wakeup for the exact trigger
/// observed by the caller.
///
/// The transaction re-evaluates the pure decision over current durable facts.
/// A stale snapshot whose expected trigger no longer matches starts nothing,
/// so it cannot leave an orphan `running` notification behind.
pub fn start_campaign_notify_job(
    connection: &mut Connection,
    campaign_id: i64,
    expected_trigger: &str,
) -> Result<Option<CampaignNotifyJob>> {
    let created_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let campaign = load_campaign(&transaction, campaign_id)?;
    let crate::reconcile::CampaignDecision::StartAssessment {
        campaign_id: decision_campaign,
        trigger,
    } = crate::reconcile::decide_campaign(&campaign)
    else {
        return Ok(None);
    };
    if decision_campaign != campaign_id || trigger != expected_trigger {
        return Ok(None);
    }
    let evidence_hash = crate::reconcile::campaign_evidence_hash(&campaign);
    let mut proposals = campaign.proposals.clone();
    for proposal in &mut proposals {
        proposal.checks.truncate(MAX_NOTIFY_LOCAL_CHECKS);
        for check in &mut proposal.checks {
            check.output =
                truncate_text(std::mem::take(&mut check.output), MAX_NOTIFY_CHECK_OUTPUT);
        }
        proposal.head_checks.truncate(MAX_NOTIFY_LOCAL_CHECKS);
    }
    let payload = CampaignNotifyPayload {
        campaign_id,
        goal: campaign.goal.clone(),
        trigger: trigger.clone(),
        evidence_hash: evidence_hash.clone(),
        anchor_sha: campaign.anchor_sha.clone(),
        proposals,
    };
    let payload = serde_json::to_string(&payload)?;
    if let Err(error) = transaction.execute(
        "INSERT INTO campaign_notify_jobs \
             (campaign_id, trigger, evidence_hash, status, payload, created_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            campaign_id,
            trigger,
            evidence_hash,
            CodeJobStatus::Running.as_str(),
            payload,
            created_at_ms
        ],
    ) {
        return Err(match &error {
            rusqlite::Error::SqliteFailure(code, _)
                if code.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Error::conflict(format!(
                    "a campaign wakeup is already recorded for {trigger}"
                ))
            }
            _ => Error::Database(error),
        });
    }
    let job = get_campaign_notify_job(&transaction, transaction.last_insert_rowid())?;
    transaction.commit()?;
    Ok(Some(job))
}

pub fn get_campaign_notify_job(connection: &Connection, id: i64) -> Result<CampaignNotifyJob> {
    let stored = connection
        .query_row(
            "SELECT id, campaign_id, trigger, evidence_hash, status, payload, failure, \
                    created_at_ms, finished_at_ms \
             FROM campaign_notify_jobs WHERE id = ?1",
            [id],
            stored_campaign_notify_job_row,
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("campaign notify job {id} does not exist")))?;
    stored.into_job()
}

pub fn list_campaign_notify_jobs(
    connection: &Connection,
    campaign_id: i64,
) -> Result<Vec<CampaignNotifyJob>> {
    let mut statement = connection.prepare(
        "SELECT id, campaign_id, trigger, evidence_hash, status, payload, failure, \
                created_at_ms, finished_at_ms \
         FROM campaign_notify_jobs WHERE campaign_id = ?1 ORDER BY id",
    )?;
    let rows = statement
        .query_map([campaign_id], stored_campaign_notify_job_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(StoredCampaignNotifyJob::into_job)
        .collect()
}

/// Finish one Campaign wakeup. A failed wakeup never accepts the Goal.
pub fn finish_campaign_notify_job(
    connection: &mut Connection,
    job_id: i64,
    status: CodeJobStatus,
    failure: Option<&str>,
) -> Result<CampaignNotifyJob> {
    if status == CodeJobStatus::Running {
        return Err(Error::internal(
            "cannot finish a campaign notify job as running",
        ));
    }
    let finished_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let job = get_campaign_notify_job(&transaction, job_id)?;
    if job.status != CodeJobStatus::Running {
        return Err(Error::conflict(format!(
            "campaign notify job {job_id} is already terminal"
        )));
    }
    transaction.execute(
        "UPDATE campaign_notify_jobs SET status = ?1, failure = ?2, finished_at_ms = ?3 \
         WHERE id = ?4",
        params![status.as_str(), failure, finished_at_ms, job_id],
    )?;
    if status == CodeJobStatus::Succeeded {
        confirm_pending_campaign_assessment(&transaction, &job)?;
    }
    let job = get_campaign_notify_job(&transaction, job_id)?;
    transaction.commit()?;
    Ok(job)
}

/// Confirm an assessment submitted synchronously by a successful wake command.
///
/// Acceptance and corrective authority remain unavailable while the wakeup is
/// running. They only become durable when the wake succeeds and the exact
/// evidence still matches the delivered frontier.
fn confirm_pending_campaign_assessment(
    connection: &Connection,
    job: &CampaignNotifyJob,
) -> Result<()> {
    let campaign = load_campaign(connection, job.campaign_id)?;
    if campaign.status != CampaignStatus::Published {
        return Ok(());
    }
    if crate::reconcile::campaign_evidence_hash(&campaign) != job.evidence_hash {
        return Ok(());
    }
    let verdict = connection
        .query_row(
            "SELECT verdict FROM campaign_assessments \
             WHERE campaign_id = ?1 AND trigger = ?2 AND evidence_hash = ?3 AND confirmed = 0",
            params![job.campaign_id, job.trigger, job.evidence_hash],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let Some(verdict) = verdict else {
        return Ok(());
    };
    let accepted = verdict == SATISFIED && crate::reconcile::campaign_evidence_satisfied(&campaign);
    connection.execute(
        "UPDATE campaign_assessments SET confirmed = 1, accepted = ?1 \
         WHERE campaign_id = ?2 AND trigger = ?3",
        params![i64::from(accepted), job.campaign_id, job.trigger],
    )?;
    if accepted {
        connection.execute(
            "UPDATE campaigns SET status = ?1 WHERE id = ?2 AND status = ?3",
            params![ACCEPTED, job.campaign_id, PUBLISHED],
        )?;
    }
    Ok(())
}

/// Mark Campaign wakeups interrupted by a prior daemon instance.
pub fn mark_running_campaign_notify_jobs_interrupted(connection: &mut Connection) -> Result<()> {
    let finished_at_ms = now_ms()?;
    connection.execute(
        "UPDATE campaign_notify_jobs SET status = ?1, finished_at_ms = ?2 WHERE status = ?3",
        params![INTERRUPTED, finished_at_ms, CodeJobStatus::Running.as_str()],
    )?;
    Ok(())
}

/// Record the orchestrator's verdict for one confirmed Campaign wakeup.
///
/// The verdict is bound to the exact evidence delivered to the orchestrator.
/// The Goal only reaches `accepted` when the verdict is `satisfied` and the
/// deterministic evidence checks agree at recording time.
pub fn record_campaign_assessment(
    connection: &mut Connection,
    campaign_id: i64,
    trigger: Option<&str>,
    verdict: CampaignVerdict,
    summary: &str,
) -> Result<Campaign> {
    let created_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let campaign = load_campaign(&transaction, campaign_id)?;
    if campaign.status != CampaignStatus::Published {
        return Err(Error::conflict(format!(
            "campaign {campaign_id} is {} and cannot be assessed",
            campaign.status.as_str()
        )));
    }
    let evidence_hash = crate::reconcile::campaign_evidence_hash(&campaign);
    let (trigger, notification_evidence, notification_status) = match trigger {
        Some(trigger) => transaction
            .query_row(
                "SELECT trigger, evidence_hash, status FROM campaign_notify_jobs \
                 WHERE campaign_id = ?1 AND trigger = ?2 AND status IN (?3, ?4)",
                params![
                    campaign_id,
                    trigger,
                    CodeJobStatus::Running.as_str(),
                    CodeJobStatus::Succeeded.as_str()
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?,
        None => transaction
            .query_row(
                "SELECT trigger, evidence_hash, status FROM campaign_notify_jobs \
                 WHERE campaign_id = ?1 AND status IN (?2, ?3) AND evidence_hash = ?4 \
                 ORDER BY id DESC LIMIT 1",
                params![
                    campaign_id,
                    CodeJobStatus::Running.as_str(),
                    CodeJobStatus::Succeeded.as_str(),
                    evidence_hash
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?,
    }
    .ok_or_else(|| {
        Error::conflict(format!(
            "campaign {campaign_id} has no running or confirmed wakeup for the requested evidence"
        ))
    })?;
    if notification_evidence != evidence_hash {
        return Err(Error::conflict(format!(
            "assessment for campaign {campaign_id} is stale; the evidence frontier changed"
        )));
    }
    let confirmed = notification_status == CodeJobStatus::Succeeded.as_str();
    let trigger_matches = trigger == format!("frontier:{evidence_hash}")
        || trigger
            .strip_prefix("checkpoint:")
            .is_some_and(|rest| rest.ends_with(&format!(":{evidence_hash}")));
    if !trigger_matches {
        return Err(Error::conflict(format!(
            "assessment trigger {trigger} does not match the current campaign evidence"
        )));
    }
    let accepted = confirmed
        && verdict == CampaignVerdict::Satisfied
        && crate::reconcile::campaign_evidence_satisfied(&campaign);
    let summary = truncate_text(summary.to_owned(), MAX_CAMPAIGN_ASSESSMENT_SUMMARY);
    if let Err(error) = transaction.execute(
        "INSERT INTO campaign_assessments \
             (campaign_id, trigger, evidence_hash, verdict, summary, accepted, confirmed, \
              created_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            campaign_id,
            trigger,
            evidence_hash,
            verdict.as_str(),
            summary,
            i64::from(accepted),
            i64::from(confirmed),
            created_at_ms
        ],
    ) {
        return Err(match &error {
            rusqlite::Error::SqliteFailure(code, _)
                if code.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Error::conflict(format!(
                    "an assessment is already recorded for campaign {campaign_id} at {trigger}"
                ))
            }
            _ => Error::Database(error),
        });
    }
    if accepted {
        transaction.execute(
            "UPDATE campaigns SET status = ?1 WHERE id = ?2 AND status = ?3",
            params![ACCEPTED, campaign_id, PUBLISHED],
        )?;
    }
    let campaign = load_campaign(&transaction, campaign_id)?;
    transaction.commit()?;
    Ok(campaign)
}

struct StoredCampaignNotifyJob {
    id: i64,
    campaign_id: i64,
    trigger: String,
    evidence_hash: String,
    status: String,
    payload: String,
    failure: Option<String>,
    created_at_ms: i64,
    finished_at_ms: Option<i64>,
}

fn stored_campaign_notify_job_row(row: &Row<'_>) -> rusqlite::Result<StoredCampaignNotifyJob> {
    Ok(StoredCampaignNotifyJob {
        id: row.get(0)?,
        campaign_id: row.get(1)?,
        trigger: row.get(2)?,
        evidence_hash: row.get(3)?,
        status: row.get(4)?,
        payload: row.get(5)?,
        failure: row.get(6)?,
        created_at_ms: row.get(7)?,
        finished_at_ms: row.get(8)?,
    })
}

impl StoredCampaignNotifyJob {
    fn into_job(self) -> Result<CampaignNotifyJob> {
        Ok(CampaignNotifyJob {
            id: self.id,
            campaign_id: self.campaign_id,
            trigger: self.trigger,
            evidence_hash: self.evidence_hash,
            status: CodeJobStatus::parse(&self.status)?,
            payload: serde_json::from_str(&self.payload)?,
            failure: self.failure,
            created_at_ms: self.created_at_ms,
            finished_at_ms: self.finished_at_ms,
        })
    }
}

fn now_ms() -> Result<i64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| Error::internal(format!("system clock is before the epoch: {error}")))?;
    i64::try_from(elapsed.as_millis())
        .map_err(|_| Error::internal("system clock is too far in the future"))
}

struct StoredTask {
    id: i64,
    repository_id: i64,
    base_sha: String,
    acceptance: String,
    status: String,
    candidate_sha: Option<String>,
    failure: Option<String>,
    published_sha: Option<String>,
    pr_number: Option<i64>,
    pr_url: Option<String>,
    branch: Option<String>,
    delivery: Option<String>,
    delivery_pending: bool,
    merge_authorized: bool,
}

impl StoredTask {
    fn into_task(self) -> Result<Task> {
        Ok(Task {
            id: self.id,
            repository_id: self.repository_id,
            base_sha: self.base_sha,
            acceptance: serde_json::from_str(&self.acceptance)?,
            status: TaskStatus::parse(&self.status)?,
            candidate_sha: self.candidate_sha,
            published_sha: self.published_sha,
            pr_number: self.pr_number,
            pr_url: self.pr_url,
            branch: self.branch,
            delivery: self
                .delivery
                .map(|delivery| serde_json::from_str(&delivery))
                .transpose()?,
            delivery_pending: self.delivery_pending,
            authorization: TaskAuthorization {
                merge: self.merge_authorized,
            },
            failure: self.failure,
        })
    }
}

fn stored_task_row(row: &Row<'_>) -> rusqlite::Result<StoredTask> {
    Ok(StoredTask {
        id: row.get(0)?,
        repository_id: row.get(1)?,
        base_sha: row.get(2)?,
        acceptance: row.get(3)?,
        status: row.get(4)?,
        candidate_sha: row.get(5)?,
        failure: row.get(6)?,
        published_sha: row.get(7)?,
        pr_number: row.get(8)?,
        pr_url: row.get(9)?,
        branch: row.get(10)?,
        delivery: row.get(11)?,
        delivery_pending: row.get(12)?,
        merge_authorized: row.get(13)?,
    })
}

struct StoredDeliveryJob {
    id: i64,
    repository_id: i64,
    task_id: i64,
    kind: String,
    status: String,
    expected_sha: String,
    pr_number: Option<i64>,
    failure: Option<String>,
    dispatched: bool,
    created_at_ms: i64,
    finished_at_ms: Option<i64>,
}

impl StoredDeliveryJob {
    fn into_job(self) -> Result<DeliveryJob> {
        Ok(DeliveryJob {
            id: self.id,
            repository_id: self.repository_id,
            task_id: self.task_id,
            kind: DeliveryJobKind::parse(&self.kind)?,
            status: CodeJobStatus::parse(&self.status)?,
            expected_sha: self.expected_sha,
            pr_number: self.pr_number,
            failure: self.failure,
            dispatched: self.dispatched,
            created_at_ms: self.created_at_ms,
            finished_at_ms: self.finished_at_ms,
        })
    }
}

fn delivery_job_row(row: &Row<'_>) -> rusqlite::Result<StoredDeliveryJob> {
    Ok(StoredDeliveryJob {
        id: row.get(0)?,
        repository_id: row.get(1)?,
        task_id: row.get(2)?,
        kind: row.get(3)?,
        status: row.get(4)?,
        expected_sha: row.get(5)?,
        pr_number: row.get(6)?,
        failure: row.get(7)?,
        dispatched: row.get(8)?,
        created_at_ms: row.get(9)?,
        finished_at_ms: row.get(10)?,
    })
}

struct StoredNotifyJob {
    id: i64,
    repository_id: i64,
    task_id: i64,
    sha: String,
    review_id: i64,
    status: String,
    payload: String,
    failure: Option<String>,
    created_at_ms: i64,
    finished_at_ms: Option<i64>,
}

impl StoredNotifyJob {
    fn into_job(self) -> Result<NotifyJob> {
        Ok(NotifyJob {
            id: self.id,
            repository_id: self.repository_id,
            task_id: self.task_id,
            sha: self.sha,
            review_id: self.review_id,
            status: CodeJobStatus::parse(&self.status)?,
            payload: serde_json::from_str(&self.payload)?,
            failure: self.failure,
            created_at_ms: self.created_at_ms,
            finished_at_ms: self.finished_at_ms,
        })
    }
}

fn stored_notify_job_row(row: &Row<'_>) -> rusqlite::Result<StoredNotifyJob> {
    Ok(StoredNotifyJob {
        id: row.get(0)?,
        repository_id: row.get(1)?,
        task_id: row.get(2)?,
        sha: row.get(3)?,
        review_id: row.get(4)?,
        status: row.get(5)?,
        payload: row.get(6)?,
        failure: row.get(7)?,
        created_at_ms: row.get(8)?,
        finished_at_ms: row.get(9)?,
    })
}

struct StoredCodeJob {
    id: i64,
    repository_id: i64,
    task_id: i64,
    status: String,
    source_sha: String,
    candidate_sha: Option<String>,
    implementer_vm: String,
    verifier_vm: String,
    checks: String,
    failure: Option<String>,
    cleanup_pending: bool,
    repair_review_id: Option<i64>,
    repair_feedback: Option<String>,
    created_at_ms: i64,
    finished_at_ms: Option<i64>,
}

impl StoredCodeJob {
    fn into_job(self) -> Result<CodeJob> {
        Ok(CodeJob {
            id: self.id,
            repository_id: self.repository_id,
            task_id: self.task_id,
            status: CodeJobStatus::parse(&self.status)?,
            source_sha: self.source_sha,
            candidate_sha: self.candidate_sha,
            implementer_vm: self.implementer_vm,
            verifier_vm: self.verifier_vm,
            checks: serde_json::from_str(&self.checks)?,
            failure: self.failure,
            cleanup_pending: self.cleanup_pending,
            repair_review_id: self.repair_review_id,
            repair_feedback: self
                .repair_feedback
                .map(|feedback| serde_json::from_str(&feedback))
                .transpose()?,
            created_at_ms: self.created_at_ms,
            finished_at_ms: self.finished_at_ms,
        })
    }
}

fn stored_code_job_row(row: &Row<'_>) -> rusqlite::Result<StoredCodeJob> {
    Ok(StoredCodeJob {
        id: row.get(0)?,
        repository_id: row.get(1)?,
        task_id: row.get(2)?,
        status: row.get(3)?,
        source_sha: row.get(4)?,
        candidate_sha: row.get(5)?,
        implementer_vm: row.get(6)?,
        verifier_vm: row.get(7)?,
        checks: row.get(8)?,
        failure: row.get(9)?,
        cleanup_pending: row.get(10)?,
        repair_review_id: row.get(11)?,
        repair_feedback: row.get(12)?,
        created_at_ms: row.get(13)?,
        finished_at_ms: row.get(14)?,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use rusqlite::{Connection, params};
    use tempfile::TempDir;

    use super::{
        Campaign, CampaignStatus, CampaignVerdict, CheckEvidence, CheckFact, CheckKind,
        CheckStatus, CodeJobStatus, DeliveryJobKind, DeliverySettings, NewCampaign,
        NewCampaignTask, ProjectCheck, PullRequestFact, RepairComment, RepairFeedback, Repository,
        RepositoryConfiguration, ReviewCommentFact, ReviewFact, Task, TaskAuthorization,
        TaskDecision, TaskStatus, abandon_campaign, admit_task, checkpoint_campaign,
        dispatch_delivery_job, finish_campaign_notify_job, finish_code_job, finish_notify_job,
        get_campaign, get_checked_task, get_task, list_campaign_notify_jobs, list_code_jobs,
        list_notify_jobs, load_delivery_task, open, propose_campaign_tasks, publish_campaign,
        reconciliation_snapshots, record_campaign_assessment, record_code_job_candidate,
        record_decision, record_published_pull_request, record_pull_request, register_repository,
        release_campaign_task, repair_feedback, replace_observations, set_delivery_settings,
        set_repository_configuration, start_campaign_notify_job, start_code_job,
        start_delivery_job, start_notify_job, start_repair_code_job, upsert_review,
    };

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const CANDIDATE: &str = "2222222222222222222222222222222222222222";
    const REPAIRED: &str = "4444444444444444444444444444444444444444";
    const STALE: &str = "3333333333333333333333333333333333333333";

    #[test]
    fn fresh_databases_reusing_a_path_get_distinct_task_branches() {
        let temporary = TempDir::new().expect("temp");
        let state = temporary.path();
        let first_branch = {
            let mut connection = open(state).expect("database");
            let repository = register_repository(&mut connection, "/tmp/usine-test-repository")
                .expect("repository");
            let task = admit_task(
                &mut connection,
                repository.id,
                SHA,
                Vec::new(),
                TaskAuthorization { merge: false },
            )
            .expect("task");
            let job = start_code_job(&mut connection, repository.id, task.id, SHA, "namespace")
                .expect("job");
            assert_eq!(job.task_id, task.id);
            get_task(&connection, task.id)
                .expect("task")
                .branch
                .expect("branch")
        };
        let reopened_branch = {
            let connection = open(state).expect("database");
            get_task(&connection, 1)
                .expect("task")
                .branch
                .expect("branch")
        };
        assert_eq!(
            reopened_branch, first_branch,
            "existing tasks keep their branch"
        );
        std::fs::remove_file(state.join(super::DATABASE_FILE)).expect("remove database");
        let second_branch = {
            let mut connection = open(state).expect("database");
            let repository = register_repository(&mut connection, "/tmp/usine-test-repository")
                .expect("repository");
            let task = admit_task(
                &mut connection,
                repository.id,
                SHA,
                Vec::new(),
                TaskAuthorization { merge: false },
            )
            .expect("task");
            start_code_job(&mut connection, repository.id, task.id, SHA, "namespace").expect("job");
            get_task(&connection, task.id)
                .expect("task")
                .branch
                .expect("branch")
        };
        assert_ne!(first_branch, second_branch);
    }

    #[test]
    fn enabling_delivery_after_a_local_checked_task_keeps_it_terminal() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-test-repository").expect("repository");
        set_repository_configuration(
            &mut connection,
            repository.id,
            &RepositoryConfiguration {
                image: "image".to_owned(),
                max_duration_seconds: 60,
                project_check: ProjectCheck {
                    command: "true".to_owned(),
                    timeout_ms: 1000,
                },
                acceptance_checks: Vec::new(),
            },
        )
        .expect("configuration");

        let first = admit_task(
            &mut connection,
            repository.id,
            SHA,
            Vec::new(),
            TaskAuthorization { merge: false },
        )
        .expect("first task");
        let job = start_code_job(
            &mut connection,
            repository.id,
            first.id,
            SHA,
            "test-namespace",
        )
        .expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("finish code job");
        let first = get_task(&connection, first.id).expect("first task");
        assert_eq!(first.status, super::TaskStatus::Checked);
        assert!(!first.delivery_pending);

        set_delivery_settings(
            &mut connection,
            repository.id,
            &DeliverySettings {
                owner: "owner".to_owned(),
                name: "repository".to_owned(),
                base_branch: "main".to_owned(),
                trusted_reviewers: vec!["compte-rendu".to_owned()],
                checks: vec!["compte-rendu".to_owned()],
                wake_command: None,
            },
        )
        .expect("delivery settings");
        let second = admit_task(
            &mut connection,
            repository.id,
            SHA,
            Vec::new(),
            TaskAuthorization { merge: false },
        )
        .expect("second task");

        let snapshot = reconciliation_snapshots(&connection)
            .expect("snapshots")
            .into_iter()
            .find(|snapshot| snapshot.repository_id == repository.id)
            .expect("repository snapshot");
        assert!(snapshot.delivery.is_some());
        assert!(
            snapshot.delivery_task.is_none(),
            "a terminal local-only checked task must not become delivery work"
        );
        assert_eq!(
            snapshot
                .queued
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![second.id]
        );
        assert_eq!(
            crate::reconcile::decide(&snapshot),
            crate::reconcile::Decision::StartCodeJob { task_id: second.id }
        );
        assert_eq!(
            get_task(&connection, first.id).expect("first task").status,
            super::TaskStatus::Checked
        );
    }

    #[test]
    fn pending_review_updates_when_it_is_submitted() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-test-repository").expect("repository");
        set_delivery_settings(
            &mut connection,
            repository.id,
            &DeliverySettings {
                owner: "owner".to_owned(),
                name: "repository".to_owned(),
                base_branch: "main".to_owned(),
                trusted_reviewers: vec!["compte-rendu".to_owned()],
                checks: vec!["compte-rendu".to_owned()],
                wake_command: None,
            },
        )
        .expect("delivery settings");
        let task = admit_task(
            &mut connection,
            repository.id,
            SHA,
            Vec::new(),
            TaskAuthorization { merge: true },
        )
        .expect("task");
        assert!(task.authorization.merge);
        connection
            .execute(
                "UPDATE tasks SET status = 'checked', candidate_sha = ?1, published_sha = ?1, \
                 delivery_pending = 1 WHERE id = ?2",
                rusqlite::params![SHA, task.id],
            )
            .expect("checked task");

        upsert_review(
            &mut connection,
            task.id,
            &ReviewFact {
                review_id: 9,
                sha: SHA.to_owned(),
                state: "PENDING".to_owned(),
                author: "compte-rendu".to_owned(),
                body: String::new(),
                submitted_at: None,
            },
        )
        .expect("pending review");
        let checked = get_checked_task(&connection, repository.id)
            .expect("checked")
            .expect("task");
        let snapshot = load_delivery_task(&connection, checked).expect("snapshot");
        assert_eq!(snapshot.reviews[0].state, "PENDING");
        assert!(snapshot.reviews[0].submitted_at.is_none());

        upsert_review(
            &mut connection,
            task.id,
            &ReviewFact {
                review_id: 9,
                sha: SHA.to_owned(),
                state: "APPROVED".to_owned(),
                author: "compte-rendu".to_owned(),
                body: "cleared".to_owned(),
                submitted_at: Some("2026-01-02T03:04:05Z".to_owned()),
            },
        )
        .expect("submitted review");
        let checked = get_checked_task(&connection, repository.id)
            .expect("checked")
            .expect("task");
        let snapshot = load_delivery_task(&connection, checked).expect("snapshot");
        assert_eq!(snapshot.reviews.len(), 1);
        assert_eq!(snapshot.reviews[0].state, "APPROVED");
        assert_eq!(
            snapshot.reviews[0].submitted_at.as_deref(),
            Some("2026-01-02T03:04:05Z")
        );

        let reloaded = get_task(&connection, task.id).expect("task");
        assert!(reloaded.authorization.merge);
    }

    #[test]
    fn rejects_blank_delivery_coordinates() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-test-repository").expect("repository");
        let error = set_delivery_settings(
            &mut connection,
            repository.id,
            &DeliverySettings {
                owner: " ".to_owned(),
                name: "repository".to_owned(),
                base_branch: "main".to_owned(),
                trusted_reviewers: Vec::new(),
                checks: Vec::new(),
                wake_command: None,
            },
        )
        .expect_err("blank owner");
        assert!(matches!(error, crate::error::Error::Invalid(_)));
    }

    fn checked_task(connection: &mut rusqlite::Connection) -> i64 {
        let repository =
            register_repository(connection, "/tmp/usine-repair-repository").expect("repository");
        set_delivery_settings(
            connection,
            repository.id,
            &DeliverySettings {
                owner: "owner".to_owned(),
                name: "repository".to_owned(),
                base_branch: "main".to_owned(),
                trusted_reviewers: vec!["compte-rendu".to_owned()],
                checks: vec!["compte-rendu".to_owned()],
                wake_command: None,
            },
        )
        .expect("delivery settings");
        let task = admit_task(
            connection,
            repository.id,
            SHA,
            vec!["keep the original behavior".to_owned()],
            TaskAuthorization { merge: false },
        )
        .expect("task");
        let settings = super::get_delivery_settings(connection, repository.id)
            .expect("delivery settings")
            .expect("bound delivery");
        let delivery = serde_json::to_string(&settings).expect("delivery json");
        connection
            .execute(
                "UPDATE tasks SET status = 'checked', candidate_sha = ?1, published_sha = ?1, \
                 branch = 'usine/test/task-1', delivery_pending = 1, delivery = ?2 WHERE id = ?3",
                rusqlite::params![CANDIDATE, delivery, task.id],
            )
            .expect("checked task");
        task.id
    }

    fn repair_ready(connection: &mut rusqlite::Connection) -> (i64, i64) {
        let task_id = checked_task(connection);
        let repository_id = connection
            .query_row(
                "SELECT repository_id FROM tasks WHERE id = ?1",
                [task_id],
                |row| row.get::<_, i64>(0),
            )
            .expect("repository id");
        record_pull_request(
            connection,
            task_id,
            &PullRequestFact {
                number: 12,
                url: "https://example.invalid/pull/12".to_owned(),
                state: "open".to_owned(),
                head_sha: CANDIDATE.to_owned(),
                head_ref: "usine/test/task-1".to_owned(),
                base_branch: "main".to_owned(),
                merged: false,
            },
        )
        .expect("pull request");
        upsert_review(
            connection,
            task_id,
            &ReviewFact {
                review_id: 5,
                sha: CANDIDATE.to_owned(),
                state: "CHANGES_REQUESTED".to_owned(),
                author: "compte-rendu".to_owned(),
                body: "fix".to_owned(),
                submitted_at: Some("2026-01-01T00:00:01Z".to_owned()),
            },
        )
        .expect("triggering review");
        (task_id, repository_id)
    }

    fn feedback() -> RepairFeedback {
        RepairFeedback {
            review_id: 5,
            reviewed_sha: CANDIDATE.to_owned(),
            author: "compte-rendu".to_owned(),
            body: "fix".to_owned(),
            comments: Vec::new(),
        }
    }

    fn repair_job_count(connection: &rusqlite::Connection, task_id: i64) -> usize {
        list_code_jobs(connection, Some(task_id))
            .expect("code jobs")
            .into_iter()
            .filter(|job| job.repair_review_id.is_some())
            .count()
    }

    fn comment(
        connection: &mut rusqlite::Connection,
        task_id: i64,
        comment_id: i64,
        review_id: i64,
        sha: &str,
        body: &str,
    ) {
        comment_by(
            connection,
            task_id,
            comment_id,
            review_id,
            sha,
            "compte-rendu",
            body,
        );
    }

    fn comment_by(
        connection: &mut rusqlite::Connection,
        task_id: i64,
        comment_id: i64,
        review_id: i64,
        sha: &str,
        author: &str,
        body: &str,
    ) {
        connection
            .execute(
                "INSERT INTO github_review_comments \
                     (task_id, comment_id, review_id, sha, author, path, line, body) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 'src/lib.rs', 7, ?6)",
                rusqlite::params![task_id, comment_id, review_id, sha, author, body],
            )
            .expect("comment");
    }

    #[test]
    fn repair_feedback_keeps_only_the_triggering_review_on_the_reviewed_sha() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let task_id = checked_task(&mut connection);
        upsert_review(
            &mut connection,
            task_id,
            &ReviewFact {
                review_id: 5,
                sha: CANDIDATE.to_owned(),
                state: "CHANGES_REQUESTED".to_owned(),
                author: "compte-rendu".to_owned(),
                body: "please fix the boundary".to_owned(),
                submitted_at: Some("2026-01-01T00:00:01Z".to_owned()),
            },
        )
        .expect("triggering review");
        upsert_review(
            &mut connection,
            task_id,
            &ReviewFact {
                review_id: 6,
                sha: CANDIDATE.to_owned(),
                state: "CHANGES_REQUESTED".to_owned(),
                author: "bystander".to_owned(),
                body: "ignore this review".to_owned(),
                submitted_at: Some("2026-01-01T00:00:02Z".to_owned()),
            },
        )
        .expect("bystander review");
        comment(
            &mut connection,
            task_id,
            100,
            5,
            CANDIDATE,
            "fix the edge case",
        );
        comment(
            &mut connection,
            task_id,
            101,
            6,
            CANDIDATE,
            "bystander comment",
        );
        comment(
            &mut connection,
            task_id,
            102,
            5,
            STALE,
            "comment on an older head",
        );
        comment_by(
            &mut connection,
            task_id,
            103,
            5,
            CANDIDATE,
            "bystander",
            "same review id and commit, different author",
        );

        let feedback = repair_feedback(
            &connection,
            task_id,
            CANDIDATE,
            5,
            &["compte-rendu".to_owned()],
            false,
        )
        .expect("feedback")
        .expect("triggering feedback");
        assert_eq!(feedback.review_id, 5);
        assert_eq!(feedback.reviewed_sha, CANDIDATE);
        assert_eq!(feedback.body, "please fix the boundary");
        assert_eq!(
            feedback.comments,
            vec![RepairComment {
                path: "src/lib.rs".to_owned(),
                line: Some(7),
                body: "fix the edge case".to_owned(),
            }],
            "only the triggering review's comments on the reviewed head may be used"
        );
    }

    #[test]
    fn repair_feedback_requires_a_trusted_changes_requested_review() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let task_id = checked_task(&mut connection);
        upsert_review(
            &mut connection,
            task_id,
            &ReviewFact {
                review_id: 5,
                sha: CANDIDATE.to_owned(),
                state: "APPROVED".to_owned(),
                author: "compte-rendu".to_owned(),
                body: "cleared".to_owned(),
                submitted_at: Some("2026-01-01T00:00:01Z".to_owned()),
            },
        )
        .expect("approved review");
        assert!(
            repair_feedback(
                &connection,
                task_id,
                CANDIDATE,
                5,
                &["compte-rendu".to_owned()],
                false,
            )
            .expect("feedback")
            .is_none()
        );
        assert!(
            repair_feedback(
                &connection,
                task_id,
                CANDIDATE,
                5,
                &["someone-else".to_owned()],
                false,
            )
            .expect("feedback")
            .is_none()
        );
    }

    #[test]
    fn a_review_can_trigger_only_one_repair_code_job() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = repair_ready(&mut connection);
        let feedback = feedback();
        let first = start_repair_code_job(
            &mut connection,
            repository_id,
            task_id,
            &feedback,
            "namespace",
        )
        .expect("first repair")
        .expect("repair started");
        assert_eq!(first.source_sha, CANDIDATE);
        assert_eq!(first.repair_review_id, Some(5));
        let second = start_repair_code_job(
            &mut connection,
            repository_id,
            task_id,
            &feedback,
            "namespace",
        )
        .expect("deduplicated repair is not an error");
        assert!(second.is_none(), "a repair attempt already exists");
        assert_eq!(repair_job_count(&connection, task_id), 1);

        finish_code_job(
            &mut connection,
            first.id,
            CodeJobStatus::Failed,
            None,
            &[],
            Some("acceptance check failed"),
            false,
        )
        .expect("failed repair");
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::Failed);
        assert!(
            task.failure
                .as_deref()
                .is_some_and(|failure| failure.contains("acceptance check failed")),
            "repair failure evidence must remain durable"
        );
        assert!(!task.delivery_pending);
    }

    #[test]
    fn a_moved_head_abandons_a_prepared_repair_without_failing_the_task() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = repair_ready(&mut connection);
        let feedback = repair_feedback(
            &connection,
            task_id,
            CANDIDATE,
            5,
            &["compte-rendu".to_owned()],
            false,
        )
        .expect("feedback")
        .expect("prepared feedback");
        connection
            .execute(
                "UPDATE tasks SET candidate_sha = ?1 WHERE id = ?2",
                rusqlite::params![REPAIRED, task_id],
            )
            .expect("moved head");
        let started = start_repair_code_job(
            &mut connection,
            repository_id,
            task_id,
            &feedback,
            "namespace",
        )
        .expect("stale repair is not an error");
        assert!(started.is_none());
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert_eq!(task.candidate_sha.as_deref(), Some(REPAIRED));
        assert_eq!(repair_job_count(&connection, task_id), 0);
    }

    #[test]
    fn a_superseding_approval_abandons_a_prepared_repair_without_failing_the_task() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = repair_ready(&mut connection);
        let feedback = repair_feedback(
            &connection,
            task_id,
            CANDIDATE,
            5,
            &["compte-rendu".to_owned()],
            false,
        )
        .expect("feedback")
        .expect("prepared feedback");
        upsert_review(
            &mut connection,
            task_id,
            &ReviewFact {
                review_id: 6,
                sha: CANDIDATE.to_owned(),
                state: "APPROVED".to_owned(),
                author: "compte-rendu".to_owned(),
                body: "cleared".to_owned(),
                submitted_at: Some("2026-01-01T00:00:02Z".to_owned()),
            },
        )
        .expect("superseding approval");
        let started = start_repair_code_job(
            &mut connection,
            repository_id,
            task_id,
            &feedback,
            "namespace",
        )
        .expect("stale repair is not an error");
        assert!(started.is_none());
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert_eq!(repair_job_count(&connection, task_id), 0);
    }

    #[test]
    fn an_interrupted_repair_never_publishes_its_unverified_candidate() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = repair_ready(&mut connection);
        let feedback = feedback();
        let job = start_repair_code_job(
            &mut connection,
            repository_id,
            task_id,
            &feedback,
            "namespace",
        )
        .expect("repair")
        .expect("repair started");
        record_code_job_candidate(&mut connection, job.id, REPAIRED).expect("candidate");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Interrupted,
            Some(REPAIRED),
            &[],
            None,
            false,
        )
        .expect("interrupted repair");
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::Failed);
        assert_eq!(task.candidate_sha.as_deref(), Some(CANDIDATE));
        assert!(!task.delivery_pending);
    }

    #[test]
    fn observed_review_comments_are_replaced_with_the_latest_facts() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let task_id = checked_task(&mut connection);
        super::replace_observations(
            &mut connection,
            task_id,
            CANDIDATE,
            &[],
            &[
                ReviewCommentFact {
                    comment_id: 1,
                    review_id: 5,
                    sha: CANDIDATE.to_owned(),
                    author: "compte-rendu".to_owned(),
                    path: "src/lib.rs".to_owned(),
                    line: Some(3),
                    body: "old".to_owned(),
                },
                ReviewCommentFact {
                    comment_id: 2,
                    review_id: 5,
                    sha: CANDIDATE.to_owned(),
                    author: "compte-rendu".to_owned(),
                    path: "src/lib.rs".to_owned(),
                    line: Some(4),
                    body: "removed".to_owned(),
                },
            ],
            &[],
        )
        .expect("first observations");
        super::replace_observations(
            &mut connection,
            task_id,
            CANDIDATE,
            &[],
            &[ReviewCommentFact {
                comment_id: 1,
                review_id: 5,
                sha: CANDIDATE.to_owned(),
                author: "compte-rendu".to_owned(),
                path: "src/lib.rs".to_owned(),
                line: Some(3),
                body: "updated".to_owned(),
            }],
            &[],
        )
        .expect("second observations");
        let task = get_task(&connection, task_id).expect("task");
        let snapshot = load_delivery_task(&connection, task).expect("snapshot");
        assert_eq!(snapshot.review_comments.len(), 1);
        assert_eq!(snapshot.review_comments[0].body, "updated");
    }

    fn commented_ready(connection: &mut rusqlite::Connection) -> (i64, i64) {
        let task_id = checked_task(connection);
        let repository_id = connection
            .query_row(
                "SELECT repository_id FROM tasks WHERE id = ?1",
                [task_id],
                |row| row.get::<_, i64>(0),
            )
            .expect("repository id");
        record_pull_request(
            connection,
            task_id,
            &PullRequestFact {
                number: 12,
                url: "https://example.invalid/pull/12".to_owned(),
                state: "open".to_owned(),
                head_sha: CANDIDATE.to_owned(),
                head_ref: "usine/test/task-1".to_owned(),
                base_branch: "main".to_owned(),
                merged: false,
            },
        )
        .expect("pull request");
        upsert_review(
            connection,
            task_id,
            &ReviewFact {
                review_id: 5,
                sha: CANDIDATE.to_owned(),
                state: "COMMENTED".to_owned(),
                author: "compte-rendu".to_owned(),
                body: "consider the boundary".to_owned(),
                submitted_at: Some("2026-01-01T00:00:01Z".to_owned()),
            },
        )
        .expect("commented review");
        (task_id, repository_id)
    }

    fn local_check_evidence(connection: &rusqlite::Connection, task_id: i64) {
        let repository_id: i64 = connection
            .query_row(
                "SELECT repository_id FROM tasks WHERE id = ?1",
                [task_id],
                |row| row.get(0),
            )
            .expect("repository id");
        let checks = serde_json::to_string(&vec![CheckEvidence {
            id: "acceptance".to_owned(),
            kind: CheckKind::Acceptance,
            command: "true".to_owned(),
            status: CheckStatus::Passed,
            exit_code: Some(0),
            output: "passed".to_owned(),
        }])
        .expect("checks json");
        connection
            .execute(
                "INSERT INTO code_jobs \
                     (repository_id, task_id, status, source_sha, candidate_sha, \
                      implementer_vm, verifier_vm, checks, created_at_ms) \
                 VALUES (?1, ?2, 'succeeded', ?3, ?3, 'implementer', 'verifier', ?4, 1)",
                rusqlite::params![repository_id, task_id, SHA, checks],
            )
            .expect("code job evidence");
    }

    fn wake(connection: &mut rusqlite::Connection, task_id: i64, repository_id: i64) {
        let job = start_notify_job(connection, repository_id, task_id, CANDIDATE, 5)
            .expect("notify")
            .expect("notify started");
        finish_notify_job(connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("notify finished");
    }

    #[test]
    fn commented_review_transitions_to_awaiting_decision_and_deduplicates_wakeups() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = commented_ready(&mut connection);
        local_check_evidence(&connection, task_id);

        let job = start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 5)
            .expect("notify")
            .expect("notify started");
        assert_eq!(job.payload.review.review_id, 5);
        assert_eq!(job.payload.review.body, "consider the boundary");
        assert_eq!(job.payload.sha, CANDIDATE);
        assert_eq!(job.payload.head_sha.as_deref(), Some(CANDIDATE));
        assert_eq!(job.payload.local_checks.len(), 1);
        assert_eq!(job.payload.local_checks[0].id, "acceptance");
        assert_eq!(
            get_task(&connection, task_id).expect("task").status,
            TaskStatus::AwaitingDecision
        );

        assert!(
            start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 5)
                .expect("deduplicated wakeup is not an error")
                .is_none()
        );
        finish_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("notify finished");
        assert!(
            start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 5)
                .expect("completed wakeup is not repeated")
                .is_none()
        );
        assert_eq!(
            list_notify_jobs(&connection, task_id).expect("jobs").len(),
            1
        );
    }

    #[test]
    fn a_decision_is_bound_to_its_sha_and_preserves_the_commented_fact() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = commented_ready(&mut connection);
        wake(&mut connection, task_id, repository_id);

        let task = record_decision(&mut connection, task_id, CANDIDATE, 5, TaskDecision::Merge)
            .expect("decision");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
        let snapshot =
            load_delivery_task(&connection, get_task(&connection, task_id).expect("task"))
                .expect("snapshot");
        assert_eq!(snapshot.reviews[0].state, "COMMENTED");
        assert_eq!(snapshot.decisions.len(), 1);
        assert_eq!(snapshot.decisions[0].sha, CANDIDATE);
        assert_eq!(snapshot.decisions[0].review_id, 5);
        assert_eq!(snapshot.decisions[0].decision, TaskDecision::Merge);
        assert!(matches!(
            record_decision(&mut connection, task_id, CANDIDATE, 5, TaskDecision::Merge),
            Err(crate::error::Error::Conflict(_))
        ));
    }

    #[test]
    fn stale_and_unauthorized_decisions_are_rejected() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = commented_ready(&mut connection);

        let stale = record_decision(&mut connection, task_id, STALE, 5, TaskDecision::Merge)
            .expect_err("stale head");
        assert!(matches!(stale, crate::error::Error::Conflict(_)));
        assert_eq!(
            get_task(&connection, task_id).expect("task").status,
            TaskStatus::Checked,
            "a rejected decision must not move the Task"
        );

        upsert_review(
            &mut connection,
            task_id,
            &ReviewFact {
                review_id: 6,
                sha: CANDIDATE.to_owned(),
                state: "COMMENTED".to_owned(),
                author: "bystander".to_owned(),
                body: "untrusted".to_owned(),
                submitted_at: Some("2026-01-01T00:00:02Z".to_owned()),
            },
        )
        .expect("bystander review");
        wake(&mut connection, task_id, repository_id);
        let unauthorized =
            record_decision(&mut connection, task_id, CANDIDATE, 6, TaskDecision::Merge)
                .expect_err("untrusted reviewer");
        assert!(matches!(unauthorized, crate::error::Error::Conflict(_)));

        let stale_review = record_decision(
            &mut connection,
            task_id,
            CANDIDATE,
            99,
            TaskDecision::Repair,
        )
        .expect_err("unknown review");
        assert!(matches!(stale_review, crate::error::Error::Conflict(_)));
    }

    #[test]
    fn a_decision_for_a_superseded_commented_review_is_rejected() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = commented_ready(&mut connection);
        wake(&mut connection, task_id, repository_id);
        upsert_review(
            &mut connection,
            task_id,
            &ReviewFact {
                review_id: 6,
                sha: CANDIDATE.to_owned(),
                state: "COMMENTED".to_owned(),
                author: "compte-rendu".to_owned(),
                body: "newer feedback".to_owned(),
                submitted_at: Some("2026-01-02T00:00:00Z".to_owned()),
            },
        )
        .expect("newer COMMENTED review");
        let job = start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 6)
            .expect("notify newer review")
            .expect("newer review notified");
        finish_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("newer notification finished");

        let superseded =
            record_decision(&mut connection, task_id, CANDIDATE, 5, TaskDecision::Merge)
                .expect_err("a superseded review cannot decide the head");
        assert!(matches!(superseded, crate::error::Error::Conflict(_)));
        assert_eq!(
            get_task(&connection, task_id).expect("task").status,
            TaskStatus::AwaitingDecision,
            "the Task must keep waiting for the newest review's decision"
        );

        let task = record_decision(&mut connection, task_id, CANDIDATE, 6, TaskDecision::Merge)
            .expect("newest decision");
        assert_eq!(task.status, TaskStatus::Checked);
        let snapshot = load_delivery_task(&connection, task).expect("snapshot");
        assert_eq!(snapshot.decisions.len(), 1);
        assert_eq!(snapshot.decisions[0].review_id, 6);
    }

    #[test]
    fn changes_requested_while_awaiting_decision_inserts_an_executable_repair() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = commented_ready(&mut connection);
        wake(&mut connection, task_id, repository_id);
        assert_eq!(
            get_task(&connection, task_id).expect("task").status,
            TaskStatus::AwaitingDecision
        );
        upsert_review(
            &mut connection,
            task_id,
            &ReviewFact {
                review_id: 6,
                sha: CANDIDATE.to_owned(),
                state: "CHANGES_REQUESTED".to_owned(),
                author: "compte-rendu".to_owned(),
                body: "blocking change".to_owned(),
                submitted_at: Some("2026-01-02T00:00:00Z".to_owned()),
            },
        )
        .expect("newer changes requested");
        let feedback = repair_feedback(
            &connection,
            task_id,
            CANDIDATE,
            6,
            &["compte-rendu".to_owned()],
            false,
        )
        .expect("feedback")
        .expect("changes requested feedback");
        let job = start_repair_code_job(
            &mut connection,
            repository_id,
            task_id,
            &feedback,
            "namespace",
        )
        .expect("repair")
        .expect("repair job inserted");
        assert_eq!(job.repair_review_id, Some(6));
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
    }

    #[test]
    fn a_decision_before_a_confirmed_wakeup_is_rejected() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = commented_ready(&mut connection);
        let job = start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 5)
            .expect("notify")
            .expect("notify started");
        assert!(matches!(
            record_decision(&mut connection, task_id, CANDIDATE, 5, TaskDecision::Repair),
            Err(crate::error::Error::Conflict(_))
        ));
        finish_notify_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            Some("wake failed"),
        )
        .expect("failed notify");
        assert_eq!(
            get_task(&connection, task_id).expect("task").status,
            TaskStatus::Failed
        );
    }

    #[test]
    fn the_orchestrator_payload_is_bounded() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = commented_ready(&mut connection);
        connection
            .execute(
                "UPDATE github_reviews SET body = ?1 WHERE task_id = ?2 AND review_id = 5",
                rusqlite::params!["x".repeat(super::MAX_REPAIR_FEEDBACK_LENGTH * 2), task_id],
            )
            .expect("large review body");
        for comment_id in 0i64..100 {
            comment(
                &mut connection,
                task_id,
                comment_id,
                5,
                CANDIDATE,
                &"y".repeat(10_000),
            );
        }
        let job = start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 5)
            .expect("notify")
            .expect("notify started");
        assert!(
            job.payload.review.body.len() <= super::MAX_REPAIR_FEEDBACK_LENGTH + 4,
            "review feedback must be bounded"
        );
        assert!(job.payload.review.comments.len() <= super::MAX_REPAIR_COMMENTS);
        assert!(
            serde_json::to_string(&job.payload)
                .expect("payload json")
                .len()
                < 128 * 1024
        );
    }

    fn proposal(key: &str, repository_id: i64, dependencies: Vec<&str>) -> NewCampaignTask {
        NewCampaignTask {
            key: key.to_owned(),
            repository_id,
            base_sha: SHA.to_owned(),
            acceptance: vec![format!("{key} is accepted")],
            authorization: TaskAuthorization { merge: false },
            dependencies: dependencies.into_iter().map(str::to_owned).collect(),
            resolves: None,
        }
    }

    fn campaign_plan(repository_id: i64, proposals: Vec<NewCampaignTask>) -> NewCampaign {
        NewCampaign {
            repository_id,
            anchor_sha: SHA.to_owned(),
            goal: "deliver the campaign goal".to_owned(),
            proposals,
        }
    }

    #[test]
    fn publishes_a_campaign_and_releases_same_repository_dependents_after_merge() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-repository").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![
                    proposal("root", repository.id, Vec::new()),
                    proposal("after", repository.id, vec!["root"]),
                ],
            ),
        )
        .expect("campaign");
        assert_eq!(campaign.goal, "deliver the campaign goal");
        assert_eq!(campaign.anchor_sha, SHA);
        assert!(campaign.proposals[0].task_id.is_none());
        assert!(campaign.proposals[1].task_id.is_none());
        assert!(crate::reconcile::campaign_task_ready(
            &campaign,
            campaign.proposals[0].id
        ));

        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release root")
            .expect("root released");
        assert_eq!(root.status, TaskStatus::Admitted);
        assert!(
            release_campaign_task(&mut connection, campaign.proposals[0].id)
                .expect("deduplicated release")
                .is_none()
        );
        let job = start_code_job(&mut connection, repository.id, root.id, SHA, "namespace")
            .expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("finish code job");
        super::mark_task_merged(&mut connection, root.id).expect("merged");

        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert_eq!(campaign.proposals[0].task_status, Some(TaskStatus::Merged));
        let release = super::campaign_release(&connection, campaign.proposals[1].id)
            .expect("release facts")
            .expect("dependent is ready");
        assert_eq!(release.base_sha, SHA);
        assert_eq!(release.same_repository_candidates, vec![CANDIDATE]);
        assert!(crate::reconcile::campaign_task_ready(
            &campaign,
            campaign.proposals[1].id
        ));
        assert!(matches!(
            release_campaign_task(&mut connection, campaign.proposals[1].id),
            Err(crate::error::Error::Invalid(_))
        ));
        let after = super::release_campaign_task_at(
            &mut connection,
            campaign.proposals[1].id,
            Some(CANDIDATE),
        )
        .expect("release dependent")
        .expect("dependent released");
        assert_eq!(after.status, TaskStatus::Admitted);
        assert_eq!(after.base_sha, CANDIDATE);
        assert_eq!(after.acceptance, vec!["after is accepted".to_owned()]);
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert_eq!(
            campaign.proposals[1].base_sha, SHA,
            "the immutable proposal keeps its publication base"
        );
        assert_eq!(
            campaign.proposals[1].task_status,
            Some(TaskStatus::Admitted)
        );
    }

    #[test]
    fn a_cross_repository_dependent_releases_at_reviewed_pr() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let first =
            register_repository(&mut connection, "/tmp/usine-campaign-first").expect("first");
        let second =
            register_repository(&mut connection, "/tmp/usine-campaign-second").expect("second");
        set_delivery_settings(
            &mut connection,
            first.id,
            &DeliverySettings {
                owner: "owner".to_owned(),
                name: "repository".to_owned(),
                base_branch: "main".to_owned(),
                trusted_reviewers: vec!["compte-rendu".to_owned()],
                checks: vec!["compte-rendu".to_owned()],
                wake_command: None,
            },
        )
        .expect("delivery settings");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                first.id,
                vec![
                    proposal("root", first.id, Vec::new()),
                    proposal("after", second.id, vec!["root"]),
                ],
            ),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release root")
            .expect("root released");
        let job =
            start_code_job(&mut connection, first.id, root.id, SHA, "namespace").expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("finish code job");
        super::mark_task_reviewed_pr(&mut connection, root.id).expect("reviewed PR");

        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert_eq!(
            campaign.proposals[0].task_status,
            Some(TaskStatus::ReviewedPr)
        );
        assert!(crate::reconcile::campaign_task_ready(
            &campaign,
            campaign.proposals[1].id
        ));
        let after = release_campaign_task(&mut connection, campaign.proposals[1].id)
            .expect("release dependent")
            .expect("dependent released");
        assert_eq!(after.repository_id, second.id);
        assert_eq!(after.status, TaskStatus::Admitted);
        assert_eq!(
            after.base_sha, SHA,
            "cross-repository predecessors do not change the dependent base"
        );
    }

    #[test]
    fn campaign_publication_rejects_invalid_dependency_graphs() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-invalid").expect("repo");

        let cycle = campaign_plan(
            repository.id,
            vec![
                proposal("first", repository.id, vec!["second"]),
                proposal("second", repository.id, vec!["first"]),
            ],
        );
        assert!(matches!(
            publish_campaign(&mut connection, &cycle),
            Err(crate::error::Error::Invalid(_))
        ));

        let unknown = campaign_plan(
            repository.id,
            vec![proposal("first", repository.id, vec!["missing"])],
        );
        assert!(matches!(
            publish_campaign(&mut connection, &unknown),
            Err(crate::error::Error::Invalid(_))
        ));

        let duplicate = campaign_plan(
            repository.id,
            vec![
                proposal("first", repository.id, Vec::new()),
                proposal("first", repository.id, Vec::new()),
            ],
        );
        assert!(matches!(
            publish_campaign(&mut connection, &duplicate),
            Err(crate::error::Error::Invalid(_))
        ));

        let mut blank_goal = campaign_plan(repository.id, Vec::new());
        blank_goal.goal = "   ".to_owned();
        assert!(matches!(
            publish_campaign(&mut connection, &blank_goal),
            Err(crate::error::Error::Invalid(_))
        ));
        assert!(get_campaign(&connection, 1).is_err());
    }

    #[test]
    fn campaign_publication_has_no_hidden_proposal_quota() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-many").expect("repo");
        let proposals = (0..64)
            .map(|index| proposal(&format!("task-{index}"), repository.id, Vec::new()))
            .collect();
        let campaign = publish_campaign(&mut connection, &campaign_plan(repository.id, proposals))
            .expect("campaign");
        assert_eq!(campaign.proposals.len(), 64);

        let mut released = 0;
        loop {
            let campaign = get_campaign(&connection, campaign.id).expect("campaign");
            let Some(campaign_task_id) = campaign
                .proposals
                .iter()
                .find(|proposal| crate::reconcile::campaign_task_ready(&campaign, proposal.id))
                .map(|proposal| proposal.id)
            else {
                break;
            };
            assert!(
                release_campaign_task(&mut connection, campaign_task_id)
                    .expect("release")
                    .is_some()
            );
            released += 1;
        }
        assert_eq!(released, 64);
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert!(
            campaign
                .proposals
                .iter()
                .all(|proposal| proposal.task_id.is_some())
        );
    }

    #[test]
    fn releases_an_independent_ready_proposal_without_ordering_rank() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-order").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![
                    proposal("first", repository.id, Vec::new()),
                    proposal("second", repository.id, Vec::new()),
                ],
            ),
        )
        .expect("campaign");
        let release = super::campaign_release(&connection, campaign.proposals[1].id)
            .expect("release facts")
            .expect("the selected proposal is independently ready");
        assert_eq!(release.campaign_task_id, campaign.proposals[1].id);
        let task = release_campaign_task(&mut connection, campaign.proposals[1].id)
            .expect("release second")
            .expect("second released");
        assert_eq!(task.acceptance, vec!["second is accepted".to_owned()]);
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert!(campaign.proposals[0].task_id.is_none());
        assert_eq!(
            campaign.proposals[1].task_status,
            Some(TaskStatus::Admitted)
        );
    }

    fn settled_local_campaign(
        connection: &mut Connection,
        name: &str,
    ) -> (Repository, Campaign, Task) {
        let repository = register_repository(connection, name).expect("repo");
        let campaign = publish_campaign(
            connection,
            &campaign_plan(
                repository.id,
                vec![proposal("root", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        let task = release_campaign_task(connection, campaign.proposals[0].id)
            .expect("release")
            .expect("released");
        let job =
            start_code_job(connection, repository.id, task.id, SHA, "namespace").expect("code job");
        finish_code_job(
            connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("finish code job");
        let campaign = get_campaign(connection, campaign.id).expect("campaign");
        let task = get_task(connection, task.id).expect("settled task");
        (repository, campaign, task)
    }

    #[test]
    fn campaign_assessment_accepts_only_confirmed_satisfied_evidence() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (repository, campaign, task) =
            settled_local_campaign(&mut connection, "/tmp/usine-campaign-assessment");
        assert_eq!(task.status, TaskStatus::Checked);
        let crate::reconcile::CampaignDecision::StartAssessment {
            campaign_id,
            trigger,
        } = crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the settled frontier must request an assessment");
        };
        assert_eq!(campaign_id, campaign.id);
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("assessment wakeup");
        assert_eq!(job.trigger, trigger);
        assert_eq!(
            job.payload.proposals[0].task_candidate_sha.as_deref(),
            Some(CANDIDATE)
        );
        assert!(
            start_campaign_notify_job(&mut connection, campaign.id, &trigger)
                .expect("deduplicated notify")
                .is_none(),
            "one wakeup per exact evidence frontier"
        );
        let pending = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "every proposal is delivered",
        )
        .expect("synchronous assessment");
        assert_eq!(pending.status, CampaignStatus::Published);
        assert!(pending.assessment.is_none());
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = get_campaign(&connection, campaign.id).expect("confirmed campaign");
        assert_eq!(campaign.status, CampaignStatus::Accepted);
        assert!(
            campaign
                .assessment
                .as_ref()
                .is_some_and(|done| done.accepted)
        );
        assert_eq!(
            crate::reconcile::decide_campaign(&campaign),
            crate::reconcile::CampaignDecision::Idle
        );
        assert_eq!(
            get_task(&connection, task.id).expect("task").status,
            TaskStatus::Checked,
            "acceptance belongs to the Campaign, not the delivered Task"
        );
        assert_eq!(repository.id, campaign.repository_id);
    }

    #[test]
    fn a_failed_wake_never_confirms_an_assessment_or_correction() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (repository, campaign, _task) =
            settled_local_campaign(&mut connection, "/tmp/usine-campaign-failed-sync");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("assessment required");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("wakeup");
        let pending = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "remaining work is still required",
        )
        .expect("synchronous assessment");
        assert_eq!(pending.status, CampaignStatus::Published);
        assert!(pending.assessment.is_none());
        finish_campaign_notify_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            Some("wake command failed"),
        )
        .expect("failed wakeup");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert_eq!(campaign.status, CampaignStatus::Published);
        assert!(campaign.assessment.is_none());
        assert!(matches!(
            propose_campaign_tasks(
                &mut connection,
                campaign.id,
                &[proposal("remaining", repository.id, Vec::new())]
            ),
            Err(crate::error::Error::Conflict(_))
        ));
    }

    #[test]
    fn a_synchronous_assessment_cannot_accept_changed_evidence() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (_repository, campaign, task) =
            settled_local_campaign(&mut connection, "/tmp/usine-campaign-sync-stale");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("assessment required");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("wakeup");
        record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "satisfied before the wake returned",
        )
        .expect("synchronous assessment");
        connection
            .execute(
                "UPDATE tasks SET candidate_sha = ?1 WHERE id = ?2",
                params![SHA, task.id],
            )
            .expect("move evidence");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert_eq!(campaign.status, CampaignStatus::Published);
        assert!(campaign.assessment.is_none());
    }

    #[test]
    fn a_satisfied_verdict_cannot_substitute_for_changed_evidence() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (_repository, campaign, task) =
            settled_local_campaign(&mut connection, "/tmp/usine-campaign-stale-evidence");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("assessment required");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("started");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        connection
            .execute(
                "UPDATE tasks SET candidate_sha = ?1 WHERE id = ?2",
                params![SHA, task.id],
            )
            .expect("move evidence");
        assert!(matches!(
            record_campaign_assessment(
                &mut connection,
                campaign.id,
                Some(&trigger),
                CampaignVerdict::Satisfied,
                "stale",
            ),
            Err(crate::error::Error::Conflict(_))
        ));
        assert_eq!(
            get_campaign(&connection, campaign.id)
                .expect("campaign")
                .status,
            CampaignStatus::Published
        );
    }

    #[test]
    fn a_checkpoint_requests_a_fresh_assessment_of_unchanged_evidence() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-checkpoint").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("root", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        assert_eq!(
            crate::reconcile::decide_campaign(&campaign),
            crate::reconcile::CampaignDecision::Idle,
            "an unreleased frontier does not wake the orchestrator"
        );
        let campaign = checkpoint_campaign(&mut connection, campaign.id).expect("checkpoint");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("checkpoint must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("checkpoint wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "no delivery yet",
        )
        .expect("gaps assessment");
        assert_eq!(campaign.status, CampaignStatus::Published);
        let campaign = checkpoint_campaign(&mut connection, campaign.id).expect("checkpoint");
        assert!(matches!(
            crate::reconcile::decide_campaign(&campaign),
            crate::reconcile::CampaignDecision::StartAssessment { trigger, .. }
                if trigger.starts_with("checkpoint:")
        ));
    }

    #[test]
    fn a_stale_expected_trigger_never_inserts_a_running_wakeup() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (_repository, campaign, _task) =
            settled_local_campaign(&mut connection, "/tmp/usine-campaign-stale-trigger");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("assessment required");
        };
        let campaign = checkpoint_campaign(&mut connection, campaign.id).expect("checkpoint");
        assert!(
            start_campaign_notify_job(&mut connection, campaign.id, &trigger)
                .expect("stale claim")
                .is_none(),
            "a snapshot for the old frontier must not start a wakeup"
        );
        assert!(
            list_campaign_notify_jobs(&connection, campaign.id)
                .expect("notifications")
                .is_empty(),
            "the stale claim must leave no orphan running notification"
        );
    }

    #[test]
    fn post_delivery_configuration_does_not_change_bound_task_requirements() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-bound").expect("repo");
        let old = DeliverySettings {
            owner: "acme".to_owned(),
            name: "widgets".to_owned(),
            base_branch: "main".to_owned(),
            trusted_reviewers: vec!["compte-rendu".to_owned()],
            checks: vec!["old-check".to_owned()],
            wake_command: None,
        };
        set_delivery_settings(&mut connection, repository.id, &old).expect("old delivery");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("root", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        let task = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("released");
        let job = start_code_job(&mut connection, repository.id, task.id, SHA, "namespace")
            .expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("verified candidate");
        let branch = get_task(&connection, task.id)
            .expect("verified task")
            .branch
            .expect("task branch");
        record_published_pull_request(
            &mut connection,
            task.id,
            CANDIDATE,
            &PullRequestFact {
                number: 9,
                url: "https://github.com/acme/widgets/pull/9".to_owned(),
                state: "open".to_owned(),
                head_sha: CANDIDATE.to_owned(),
                head_ref: branch.clone(),
                base_branch: "main".to_owned(),
                merged: false,
            },
        )
        .expect("published PR");
        replace_observations(
            &mut connection,
            task.id,
            CANDIDATE,
            &[],
            &[],
            &[CheckFact {
                sha: CANDIDATE.to_owned(),
                name: "old-check".to_owned(),
                run_id: 1,
                status: "completed".to_owned(),
                conclusion: Some("success".to_owned()),
            }],
        )
        .expect("old check");
        super::mark_task_reviewed_pr(&mut connection, task.id).expect("reviewed PR");
        set_delivery_settings(
            &mut connection,
            repository.id,
            &DeliverySettings {
                checks: vec!["new-check".to_owned()],
                ..old
            },
        )
        .expect("new delivery");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert_eq!(
            campaign.proposals[0].required_checks,
            vec!["old-check".to_owned()]
        );
        assert!(
            crate::reconcile::campaign_evidence_satisfied(&campaign),
            "the Task keeps the checks bound when it was delivered"
        );
        replace_observations(&mut connection, task.id, CANDIDATE, &[], &[], &[])
            .expect("missing check");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert!(
            !crate::reconcile::campaign_evidence_satisfied(&campaign),
            "a missing selected check is not a passing run"
        );
        let passing = [CheckFact {
            sha: CANDIDATE.to_owned(),
            name: "old-check".to_owned(),
            run_id: 1,
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
        }];
        replace_observations(&mut connection, task.id, CANDIDATE, &[], &[], &passing)
            .expect("restored check");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the delivered frontier must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("assessment wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let failing = [CheckFact {
            conclusion: Some("failure".to_owned()),
            ..passing[0].clone()
        }];
        replace_observations(&mut connection, task.id, CANDIDATE, &[], &[], &failing)
            .expect("failing check");
        assert!(matches!(
            record_campaign_assessment(
                &mut connection,
                campaign.id,
                Some(&trigger),
                CampaignVerdict::Satisfied,
                "the selected check changed",
            ),
            Err(crate::error::Error::Conflict(_))
        ));

        replace_observations(&mut connection, task.id, CANDIDATE, &[], &[], &passing)
            .expect("restored passing check");
        let refreshed = super::refresh_campaign_observation(
            &mut connection,
            task.id,
            Some(CANDIDATE),
            SHA,
            &[CheckFact {
                sha: SHA.to_owned(),
                name: "old-check".to_owned(),
                run_id: 2,
                status: "completed".to_owned(),
                conclusion: Some("success".to_owned()),
            }],
            &PullRequestFact {
                number: 9,
                url: "https://github.com/acme/widgets/pull/9".to_owned(),
                state: "open".to_owned(),
                head_sha: SHA.to_owned(),
                head_ref: branch.clone(),
                base_branch: "main".to_owned(),
                merged: false,
            },
        )
        .expect("refresh reviewed PR");
        assert!(refreshed);
        assert!(
            !crate::reconcile::campaign_evidence_satisfied(
                &get_campaign(&connection, campaign.id).expect("refreshed campaign")
            ),
            "a moved reviewed PR head is not accepted evidence"
        );
        assert!(matches!(
            record_campaign_assessment(
                &mut connection,
                campaign.id,
                Some(&trigger),
                CampaignVerdict::Satisfied,
                "the pull request moved",
            ),
            Err(crate::error::Error::Conflict(_))
        ));
        let mut merged_externally = PullRequestFact {
            number: 9,
            url: "https://github.com/acme/widgets/pull/9".to_owned(),
            state: "closed".to_owned(),
            head_sha: CANDIDATE.to_owned(),
            head_ref: branch.clone(),
            base_branch: "main".to_owned(),
            merged: true,
        };
        assert!(
            super::refresh_campaign_observation(
                &mut connection,
                task.id,
                Some(CANDIDATE),
                CANDIDATE,
                &passing,
                &merged_externally,
            )
            .expect("external merge refresh")
        );
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert!(
            crate::reconcile::campaign_evidence_satisfied(&campaign),
            "an exact terminal reviewed_pr that later merged is valid delivery evidence"
        );
        assert!(
            !get_task(&connection, task.id)
                .expect("task")
                .authorization
                .merge,
            "external merge evidence does not grant merge authority"
        );
        merged_externally.base_branch = "other".to_owned();
        assert!(
            super::refresh_campaign_observation(
                &mut connection,
                task.id,
                Some(CANDIDATE),
                CANDIDATE,
                &passing,
                &merged_externally,
            )
            .expect("retargeted refresh")
        );
        assert!(
            !crate::reconcile::campaign_evidence_satisfied(
                &get_campaign(&connection, campaign.id).expect("retargeted campaign")
            ),
            "a retargeted base branch is not accepted delivery evidence"
        );
        merged_externally.base_branch = "main".to_owned();
        merged_externally.head_ref = "other".to_owned();
        assert!(
            super::refresh_campaign_observation(
                &mut connection,
                task.id,
                Some(CANDIDATE),
                CANDIDATE,
                &passing,
                &merged_externally,
            )
            .expect("retargeted branch refresh")
        );
        assert!(
            !crate::reconcile::campaign_evidence_satisfied(
                &get_campaign(&connection, campaign.id).expect("retargeted branch campaign")
            ),
            "a retargeted head branch is not accepted delivery evidence"
        );
        merged_externally.head_ref = branch;
        super::refresh_campaign_observation(
            &mut connection,
            task.id,
            Some(CANDIDATE),
            CANDIDATE,
            &passing,
            &merged_externally,
        )
        .expect("restored merge refresh");
        let campaign = get_campaign(&connection, campaign.id).expect("merged campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the externally merged frontier must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("external merge wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "the terminal reviewed_pr later merged externally",
        )
        .expect("external merge assessment");
        assert_eq!(campaign.status, CampaignStatus::Accepted);
        let accepted_task = get_task(&connection, task.id).expect("accepted task");
        assert_eq!(accepted_task.status, TaskStatus::ReviewedPr);
        assert!(
            !accepted_task.authorization.merge,
            "accepting external merge evidence grants no merge permission"
        );
        connection
            .execute(
                "UPDATE tasks SET status = ?1 WHERE id = ?2",
                params![TaskStatus::Merged.as_str(), task.id],
            )
            .expect("merged task");
        assert!(
            super::campaign_delivery_observations(&connection, campaign.id)
                .expect("campaign observations")
                .is_empty(),
            "merged deliveries are immutable and are not reread"
        );
    }

    #[test]
    fn a_satisfied_verdict_without_settled_evidence_never_accepts() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-unsettled").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("root", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        let campaign = checkpoint_campaign(&mut connection, campaign.id).expect("checkpoint");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("checkpoint must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("checkpoint wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "the orchestrator claims success",
        )
        .expect("assessment recorded");
        assert_eq!(campaign.status, CampaignStatus::Published);
        assert!(
            campaign
                .assessment
                .as_ref()
                .is_some_and(|done| !done.accepted),
            "the verdict cannot substitute for missing exact-SHA evidence"
        );
    }

    #[test]
    fn verified_corrective_work_resolves_only_its_assessed_failed_gap() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let first =
            register_repository(&mut connection, "/tmp/usine-campaign-corrective").expect("first");
        let second =
            register_repository(&mut connection, "/tmp/usine-campaign-outside").expect("second");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(first.id, vec![proposal("root", first.id, Vec::new())]),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("root released");
        let job =
            start_code_job(&mut connection, first.id, root.id, SHA, "namespace").expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            None,
            &[],
            Some("implementer failed"),
            false,
        )
        .expect("failed code job");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let mut premature = proposal("premature", first.id, Vec::new());
        premature.resolves = Some("root".to_owned());
        assert!(matches!(
            propose_campaign_tasks(&mut connection, campaign.id, &[premature]),
            Err(crate::error::Error::Conflict(_))
        ));
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the failed frontier must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("assessment wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "the root failed",
        )
        .expect("gaps assessment");

        let mut outside = proposal("outside", second.id, Vec::new());
        outside.resolves = Some("root".to_owned());
        assert!(matches!(
            propose_campaign_tasks(&mut connection, campaign.id, &[outside]),
            Err(crate::error::Error::Invalid(_))
        ));
        let mut expanded = proposal("expanded", first.id, Vec::new());
        expanded.authorization.merge = true;
        expanded.resolves = Some("root".to_owned());
        assert!(matches!(
            propose_campaign_tasks(&mut connection, campaign.id, &[expanded]),
            Err(crate::error::Error::Invalid(_))
        ));
        let mut attempt = proposal("attempt", first.id, Vec::new());
        attempt.resolves = Some("root".to_owned());
        let dependent = proposal("depends-attempt", first.id, vec!["attempt"]);
        assert!(matches!(
            propose_campaign_tasks(&mut connection, campaign.id, &[attempt, dependent]),
            Err(crate::error::Error::Invalid(_))
        ));
        let mut corrective = proposal("corrective", first.id, Vec::new());
        corrective.resolves = Some("root".to_owned());
        let campaign = propose_campaign_tasks(&mut connection, campaign.id, &[corrective])
            .expect("corrective proposal");
        let proposal = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "corrective")
            .expect("appended proposal");
        assert!(proposal.corrective);
        assert_eq!(proposal.resolves.as_deref(), Some("root"));
        assert_eq!(
            proposal.assessment_trigger.as_deref(),
            Some(trigger.as_str())
        );
        assert_eq!(
            campaign
                .proposals
                .iter()
                .find(|proposal| proposal.key == "root")
                .expect("original proposal")
                .task_status,
            Some(TaskStatus::Failed),
            "the failed original remains in the immutable history"
        );
        let task = release_campaign_task(&mut connection, proposal.id)
            .expect("release")
            .expect("corrective Task admitted");
        assert_eq!(task.acceptance, vec!["corrective is accepted".to_owned()]);
        let job = start_code_job(&mut connection, first.id, task.id, SHA, "namespace")
            .expect("corrective code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("corrective code job succeeded");

        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the corrected frontier must request a fresh assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("fresh assessment wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("fresh wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "the corrective resolved the failed root",
        )
        .expect("satisfied assessment");
        assert_eq!(campaign.status, CampaignStatus::Accepted);
        assert_eq!(
            campaign
                .proposals
                .iter()
                .find(|proposal| proposal.key == "root")
                .expect("root")
                .task_status,
            Some(TaskStatus::Failed)
        );
        assert_eq!(
            campaign
                .proposals
                .iter()
                .find(|proposal| proposal.key == "corrective")
                .expect("corrective")
                .task_status,
            Some(TaskStatus::Checked)
        );
    }

    #[test]
    fn gaps_can_add_authorized_work_after_every_original_task_succeeded() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-remaining").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("root", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("root released");
        let job = start_code_job(&mut connection, repository.id, root.id, SHA, "namespace")
            .expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("root verification");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("assessment required");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "the Goal still needs remaining work",
        )
        .expect("gaps assessment");

        let remaining = proposal("remaining", repository.id, Vec::new());
        let campaign = propose_campaign_tasks(&mut connection, campaign.id, &[remaining])
            .expect("remaining Goal work");
        let remaining = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "remaining")
            .expect("remaining proposal");
        assert!(remaining.corrective);
        assert!(remaining.resolves.is_none());
        let task = release_campaign_task(&mut connection, remaining.id)
            .expect("release")
            .expect("remaining work admitted");
        let job = start_code_job(&mut connection, repository.id, task.id, SHA, "namespace")
            .expect("remaining code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            None,
            &[],
            Some("remaining work failed"),
            false,
        )
        .expect("remaining failure");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the failed remaining frontier must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "the remaining Goal work failed",
        )
        .expect("replacement gaps assessment");

        let mut replacement = proposal("remaining-fix", repository.id, Vec::new());
        replacement.resolves = Some("remaining".to_owned());
        let campaign = propose_campaign_tasks(&mut connection, campaign.id, &[replacement])
            .expect("remaining replacement");
        let replacement = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "remaining-fix")
            .expect("replacement proposal");
        let task = release_campaign_task(&mut connection, replacement.id)
            .expect("release")
            .expect("replacement admitted");
        let job = start_code_job(&mut connection, repository.id, task.id, SHA, "namespace")
            .expect("replacement code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(REPAIRED),
            &[],
            None,
            false,
        )
        .expect("replacement verification");

        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("the completed frontier must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("fresh wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "the remaining Goal work is verified by its replacement",
        )
        .expect("satisfied assessment");
        assert_eq!(campaign.status, CampaignStatus::Accepted);
        assert_eq!(
            campaign
                .proposals
                .iter()
                .find(|proposal| proposal.key == "remaining")
                .expect("remaining")
                .task_status,
            Some(TaskStatus::Failed)
        );
    }

    #[test]
    fn a_cancelled_required_task_can_be_replaced_without_erasing_it() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-cancelled").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("root", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("root released");
        super::cancel_task(&mut connection, root.id).expect("cancelled root");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("cancelled frontier must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "the cancelled Task leaves required work",
        )
        .expect("gaps assessment");
        let mut replacement = proposal("replacement", repository.id, Vec::new());
        replacement.resolves = Some("root".to_owned());
        let campaign = propose_campaign_tasks(&mut connection, campaign.id, &[replacement])
            .expect("cancellation replacement");
        let replacement = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "replacement")
            .expect("replacement proposal");
        let task = release_campaign_task(&mut connection, replacement.id)
            .expect("release")
            .expect("replacement admitted");
        let job = start_code_job(&mut connection, repository.id, task.id, SHA, "namespace")
            .expect("replacement code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("replacement verification");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("replacement frontier must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("fresh wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "the verified replacement covers the cancelled work",
        )
        .expect("satisfied assessment");
        assert_eq!(campaign.status, CampaignStatus::Accepted);
        assert_eq!(
            campaign
                .proposals
                .iter()
                .find(|proposal| proposal.key == "root")
                .expect("root")
                .task_status,
            Some(TaskStatus::Cancelled)
        );
    }

    #[test]
    fn abandonment_cancels_released_work_and_blocks_release_and_assessment() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-abandon").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![
                    proposal("root", repository.id, Vec::new()),
                    proposal("child", repository.id, vec!["root"]),
                ],
            ),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("root released");
        let child_id = campaign.proposals[1].id;
        let independent_repository =
            register_repository(&mut connection, "/tmp/usine-campaign-abandon-independent")
                .expect("independent repo");
        let independent = publish_campaign(
            &mut connection,
            &campaign_plan(
                independent_repository.id,
                vec![proposal(
                    "independent",
                    independent_repository.id,
                    Vec::new(),
                )],
            ),
        )
        .expect("independent campaign");
        let independent_root = release_campaign_task(&mut connection, independent.proposals[0].id)
            .expect("release")
            .expect("independent task");

        let abandoned = abandon_campaign(&mut connection, campaign.id).expect("abandoned campaign");
        assert_eq!(abandoned.status, CampaignStatus::Abandoned);
        assert_eq!(
            get_campaign(&connection, independent.id)
                .expect("independent campaign")
                .status,
            CampaignStatus::Published,
            "abandonment is scoped to the selected Campaign"
        );
        assert_eq!(
            get_task(&connection, independent_root.id)
                .expect("independent task")
                .status,
            TaskStatus::Admitted,
            "abandonment must not cancel unrelated Campaign work"
        );
        assert_eq!(
            get_task(&connection, root.id).expect("root").status,
            TaskStatus::Cancelled
        );
        assert!(!crate::reconcile::campaign_task_ready(&abandoned, child_id));
        assert!(
            release_campaign_task(&mut connection, child_id)
                .expect("release decision")
                .is_none(),
            "abandonment must not release dependent work"
        );
        assert!(matches!(
            crate::reconcile::decide_campaign(&abandoned),
            crate::reconcile::CampaignDecision::Idle
        ));
        let checkpoint = checkpoint_campaign(&mut connection, campaign.id)
            .expect_err("abandoned campaign cannot checkpoint")
            .to_string();
        assert!(checkpoint.contains("abandoned"), "{checkpoint}");
        let assessment = record_campaign_assessment(
            &mut connection,
            campaign.id,
            None,
            CampaignVerdict::Satisfied,
            "must not be recorded",
        )
        .expect_err("abandoned campaign cannot be assessed")
        .to_string();
        assert!(assessment.contains("abandoned"), "{assessment}");
        let proposal_error = propose_campaign_tasks(
            &mut connection,
            campaign.id,
            &[proposal("late", repository.id, Vec::new())],
        )
        .expect_err("abandoned campaign cannot admit corrective work")
        .to_string();
        assert!(proposal_error.contains("abandoned"), "{proposal_error}");
        assert_eq!(
            abandon_campaign(&mut connection, campaign.id)
                .expect("repeated abandonment")
                .status,
            CampaignStatus::Abandoned
        );
    }

    #[test]
    fn abandonment_cancels_pending_delivery_and_preserves_a_dispatched_merge() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository = register_repository(&mut connection, "/tmp/usine-campaign-abandon-merge")
            .expect("repo");
        set_delivery_settings(
            &mut connection,
            repository.id,
            &DeliverySettings {
                owner: "acme".to_owned(),
                name: "widgets".to_owned(),
                base_branch: "main".to_owned(),
                trusted_reviewers: vec!["compte-rendu".to_owned()],
                checks: Vec::new(),
                wake_command: None,
            },
        )
        .expect("delivery settings");

        let first = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("pending", repository.id, Vec::new())],
            ),
        )
        .expect("pending campaign");
        let pending = release_campaign_task(&mut connection, first.proposals[0].id)
            .expect("release")
            .expect("pending task");
        let job = start_code_job(&mut connection, repository.id, pending.id, SHA, "namespace")
            .expect("pending code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("pending verification");
        abandon_campaign(&mut connection, first.id).expect("pending abandonment");
        assert_eq!(
            get_task(&connection, pending.id).expect("pending").status,
            TaskStatus::Cancelled
        );
        let refused = start_delivery_job(
            &mut connection,
            repository.id,
            pending.id,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(1),
        )
        .expect_err("cancelled pending delivery must not start")
        .to_string();
        assert!(refused.contains("cancelled"), "{refused}");

        let second = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("dispatched", repository.id, Vec::new())],
            ),
        )
        .expect("dispatched campaign");
        let dispatched = release_campaign_task(&mut connection, second.proposals[0].id)
            .expect("release")
            .expect("dispatched task");
        let job = start_code_job(
            &mut connection,
            repository.id,
            dispatched.id,
            SHA,
            "namespace",
        )
        .expect("dispatched code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("dispatched verification");
        let branch = get_task(&connection, dispatched.id)
            .expect("dispatched task")
            .branch
            .expect("dispatched branch");
        record_published_pull_request(
            &mut connection,
            dispatched.id,
            CANDIDATE,
            &PullRequestFact {
                number: 2,
                url: "https://github.com/acme/widgets/pull/2".to_owned(),
                state: "open".to_owned(),
                head_sha: CANDIDATE.to_owned(),
                head_ref: branch,
                base_branch: "main".to_owned(),
                merged: false,
            },
        )
        .expect("dispatched publication");
        let job = start_delivery_job(
            &mut connection,
            repository.id,
            dispatched.id,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(2),
        )
        .expect("merge job");
        dispatch_delivery_job(&mut connection, job.id).expect("merge dispatched");
        upsert_review(
            &mut connection,
            dispatched.id,
            &ReviewFact {
                review_id: 5,
                sha: CANDIDATE.to_owned(),
                state: "CHANGES_REQUESTED".to_owned(),
                author: "compte-rendu".to_owned(),
                body: "please change the dispatched work".to_owned(),
                submitted_at: Some("2026-01-01T00:00:05Z".to_owned()),
            },
        )
        .expect("changes requested review");
        let repair = start_repair_code_job(
            &mut connection,
            repository.id,
            dispatched.id,
            &RepairFeedback {
                review_id: 5,
                reviewed_sha: CANDIDATE.to_owned(),
                author: "compte-rendu".to_owned(),
                body: "please change the dispatched work".to_owned(),
                comments: Vec::new(),
            },
            "namespace",
        )
        .expect("repair decision")
        .expect("active repair");
        record_code_job_candidate(&mut connection, repair.id, STALE).expect("repair candidate");
        finish_code_job(
            &mut connection,
            repair.id,
            CodeJobStatus::Succeeded,
            Some(STALE),
            &[],
            None,
            false,
        )
        .expect("successful repair");
        assert_eq!(
            get_task(&connection, dispatched.id)
                .expect("dispatched")
                .candidate_sha
                .as_deref(),
            Some(STALE),
            "an ordinary campaign must retain a successful repair candidate"
        );
        abandon_campaign(&mut connection, second.id).expect("dispatched abandonment");
        let task = get_task(&connection, dispatched.id).expect("dispatched");
        assert_eq!(
            task.status,
            TaskStatus::Checked,
            "an already dispatched merge cannot be withdrawn"
        );
        assert_eq!(
            task.candidate_sha.as_deref(),
            Some(CANDIDATE),
            "abandonment must keep the dispatched merge candidate observable"
        );
        assert!(
            super::delivery_merge_dispatched(&connection, dispatched.id)
                .expect("merge dispatch fact")
        );
        let snapshot = load_delivery_task(
            &connection,
            get_task(&connection, dispatched.id).expect("dispatched"),
        )
        .expect("delivery snapshot");
        assert!(snapshot.campaign_abandoned);
        assert_eq!(
            crate::reconcile::decide_delivery(
                snapshot.task.delivery.as_ref().expect("delivery settings"),
                &snapshot
            ),
            crate::reconcile::Decision::Idle,
            "an abandoned Campaign Task may only observe its merge outcome"
        );
        assert!(
            start_repair_code_job(
                &mut connection,
                repository.id,
                dispatched.id,
                &RepairFeedback {
                    review_id: 5,
                    reviewed_sha: CANDIDATE.to_owned(),
                    author: "compte-rendu".to_owned(),
                    body: "please change the dispatched work".to_owned(),
                    comments: Vec::new(),
                },
                "namespace",
            )
            .expect("repair decision")
            .is_none(),
            "a later changes-requested review must not start a repair"
        );
        for kind in [DeliveryJobKind::Publish, DeliveryJobKind::Merge] {
            let refused = start_delivery_job(
                &mut connection,
                repository.id,
                dispatched.id,
                kind,
                CANDIDATE,
                Some(2),
            )
            .expect_err("abandoned delivery work must not start")
            .to_string();
            assert!(refused.contains("abandoned campaign"), "{refused}");
        }
        assert_eq!(
            super::mark_task_merged(&mut connection, dispatched.id)
                .expect("merge observation")
                .status,
            TaskStatus::Merged
        );
    }

    #[test]
    fn an_active_second_attempt_blocks_campaign_acceptance_at_checkpoint() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository = register_repository(&mut connection, "/tmp/usine-campaign-active-attempt")
            .expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![proposal("root", repository.id, Vec::new())],
            ),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("root released");
        let job = start_code_job(&mut connection, repository.id, root.id, SHA, "namespace")
            .expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            None,
            &[],
            Some("root failed"),
            false,
        )
        .expect("failed root");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("assessment required");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "root failed",
        )
        .expect("gaps assessment");
        let mut first = proposal("first", repository.id, Vec::new());
        first.resolves = Some("root".to_owned());
        let mut second = proposal("second", repository.id, Vec::new());
        second.resolves = Some("root".to_owned());
        let campaign = propose_campaign_tasks(&mut connection, campaign.id, &[first, second])
            .expect("two attempts");
        let first = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "first")
            .expect("first attempt");
        let second = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "second")
            .expect("second attempt");
        let first_task = release_campaign_task(&mut connection, first.id)
            .expect("release")
            .expect("first admitted");
        let second_task = release_campaign_task(&mut connection, second.id)
            .expect("release")
            .expect("second admitted");
        let job = start_code_job(
            &mut connection,
            repository.id,
            first_task.id,
            SHA,
            "namespace",
        )
        .expect("first code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("first verified");
        assert_eq!(
            get_task(&connection, second_task.id)
                .expect("second task")
                .status,
            TaskStatus::Admitted
        );
        assert!(
            !crate::reconcile::campaign_evidence_satisfied(
                &get_campaign(&connection, campaign.id).expect("campaign")
            ),
            "an active replacement attempt still requires execution"
        );
        let campaign = checkpoint_campaign(&mut connection, campaign.id).expect("checkpoint");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("checkpoint must request an assessment");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("checkpoint wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        let campaign = record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Satisfied,
            "the first attempt passed",
        )
        .expect("assessment recorded");
        assert_eq!(campaign.status, CampaignStatus::Published);
        assert!(
            campaign
                .assessment
                .as_ref()
                .is_some_and(|assessment| !assessment.accepted),
            "an admitted second attempt prevents acceptance"
        );
    }

    #[test]
    fn a_merged_correction_supplies_the_integrated_base_for_a_same_repository_dependent() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/usine-campaign-merged-base").expect("repo");
        let campaign = publish_campaign(
            &mut connection,
            &campaign_plan(
                repository.id,
                vec![
                    proposal("root", repository.id, Vec::new()),
                    proposal("child", repository.id, vec!["root"]),
                ],
            ),
        )
        .expect("campaign");
        let root = release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("root released");
        let job = start_code_job(&mut connection, repository.id, root.id, SHA, "namespace")
            .expect("code job");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            None,
            &[],
            Some("implementer failed"),
            false,
        )
        .expect("failed root");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        let crate::reconcile::CampaignDecision::StartAssessment { trigger, .. } =
            crate::reconcile::decide_campaign(&campaign)
        else {
            panic!("assessment required");
        };
        let job = start_campaign_notify_job(&mut connection, campaign.id, &trigger)
            .expect("notify")
            .expect("wakeup");
        finish_campaign_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup succeeded");
        record_campaign_assessment(
            &mut connection,
            campaign.id,
            Some(&trigger),
            CampaignVerdict::Gaps,
            "root failed",
        )
        .expect("gaps assessment");
        let mut reviewed = proposal("reviewed-fix", repository.id, Vec::new());
        reviewed.resolves = Some("root".to_owned());
        let mut merged = proposal("merged-fix", repository.id, Vec::new());
        merged.resolves = Some("root".to_owned());
        let campaign = propose_campaign_tasks(&mut connection, campaign.id, &[reviewed, merged])
            .expect("corrective attempts");
        let reviewed_id = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "reviewed-fix")
            .map(|proposal| proposal.id)
            .expect("reviewed correction");
        let merged_id = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "merged-fix")
            .map(|proposal| proposal.id)
            .expect("merged correction");
        let child_id = campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == "child")
            .map(|proposal| proposal.id)
            .expect("child");
        let reviewed_task = release_campaign_task(&mut connection, reviewed_id)
            .expect("release")
            .expect("reviewed correction released");
        let merged_task = release_campaign_task(&mut connection, merged_id)
            .expect("release")
            .expect("merged correction released");
        for (task_id, candidate) in [(reviewed_task.id, REPAIRED), (merged_task.id, CANDIDATE)] {
            let job = start_code_job(&mut connection, repository.id, task_id, SHA, "namespace")
                .expect("code job");
            finish_code_job(
                &mut connection,
                job.id,
                CodeJobStatus::Succeeded,
                Some(candidate),
                &[],
                None,
                false,
            )
            .expect("verified correction");
        }
        connection
            .execute(
                "UPDATE tasks SET status = ?1 WHERE id = ?2",
                params![TaskStatus::ReviewedPr.as_str(), reviewed_task.id],
            )
            .expect("reviewed correction status");
        connection
            .execute(
                "UPDATE tasks SET status = ?1 WHERE id = ?2",
                params![TaskStatus::Merged.as_str(), merged_task.id],
            )
            .expect("merged correction status");
        let campaign = get_campaign(&connection, campaign.id).expect("campaign");
        assert!(crate::reconcile::campaign_task_ready(&campaign, child_id));
        let release = super::campaign_release(&connection, child_id)
            .expect("release facts")
            .expect("child ready");
        assert_eq!(
            release.same_repository_candidates,
            vec![CANDIDATE.to_owned()],
            "the earlier reviewed_pr attempt must not shadow the merged correction"
        );
        let child = super::release_campaign_task_at(&mut connection, child_id, Some(CANDIDATE))
            .expect("release child")
            .expect("child released");
        assert_eq!(child.status, TaskStatus::Admitted);
        assert_eq!(child.base_sha, CANDIDATE);
    }
}
