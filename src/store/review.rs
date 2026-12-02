//! GitHub review/check observations, repair feedback, decisions, and orchestrator wakeups.

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::*;

/// Durable GitHub observation for one native review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewFact {
    pub review_id: i64,
    pub sha: String,
    pub state: String,
    pub author: String,
    pub body: String,
    pub submitted_at: Option<String>,
}

/// Durable GitHub observation for one inline review comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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

/// One durable synchronization attempt for an exact candidate/base pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncAttempt {
    pub candidate_sha: String,
    pub base_sha: String,
    pub status: CodeJobStatus,
    pub failure: Option<String>,
}

/// One verification attempt for an external pull-request head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionAttempt {
    pub head_sha: String,
    pub status: CodeJobStatus,
    pub failure: Option<String>,
}

/// The orchestrator's answer for one exact review, failed-run set, or head.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskDecision {
    Repair,
    Merge,
    Adopt,
}

impl TaskDecision {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Repair => "repair",
            Self::Merge => "merge",
            Self::Adopt => "adopt",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "repair" => Ok(Self::Repair),
            "merge" => Ok(Self::Merge),
            "adopt" => Ok(Self::Adopt),
            other => Err(Error::internal(format!(
                "unsupported task decision {other} in the database"
            ))),
        }
    }
}

/// The exact fact that requires one responsible-orchestrator decision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyAction {
    #[default]
    Review,
    Adopt,
}

/// One recorded decision bound to an exact reviewed commit and review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionFact {
    pub sha: String,
    pub review_id: i64,
    /// Empty for a review decision; the exact failed run IDs for a
    /// terminal-check decision.
    pub failed_run_ids: Vec<i64>,
    pub decision: TaskDecision,
    pub created_at_ms: i64,
}

/// One durable attempt to wake the responsible orchestrator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyAttempt {
    pub sha: String,
    pub review_id: i64,
    /// Empty for a review wakeup; the exact failed run IDs otherwise.
    pub failed_run_ids: Vec<i64>,
    pub status: CodeJobStatus,
}

/// One bounded head check included in an orchestrator wakeup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyHeadCheck {
    pub name: String,
    pub run_id: i64,
    /// The workflow run's check suite. Zero marks a legacy or ungrouped check.
    #[serde(default)]
    pub check_suite_id: i64,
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
    /// Local verification of `sha`, or of `published_sha` for an adoption wakeup.
    pub local_checks: Vec<CheckEvidence>,
    pub head_checks: Vec<NotifyHeadCheck>,
    /// Empty for a review wakeup; the exact failed run IDs otherwise.
    #[serde(default)]
    pub failed_run_ids: Vec<i64>,
    /// The current terminal failures carried by a check-failure wakeup.
    #[serde(default)]
    pub failed_checks: Vec<NotifyHeadCheck>,
    /// The decision this wakeup asks the responsible orchestrator to record.
    #[serde(default)]
    pub action: NotifyAction,
    /// The last locally verified publication, when the pull request head moved
    /// to an external commit.
    #[serde(default)]
    pub published_sha: Option<String>,
}

/// One durable orchestrator wakeup attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotifyJob {
    pub id: i64,
    pub repository_id: i64,
    pub task_id: i64,
    pub sha: String,
    pub review_id: i64,
    /// Empty for a review wakeup; the exact failed run IDs otherwise.
    pub failed_run_ids: Vec<i64>,
    pub status: CodeJobStatus,
    pub payload: NotifyPayload,
    pub failure: Option<String>,
    pub created_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

/// Durable GitHub observation for one selected CI check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckFact {
    pub sha: String,
    pub name: String,
    pub run_id: i64,
    /// The check suite identifies the workflow run whose attempts these runs
    /// belong to. Zero marks a legacy or ungrouped check.
    pub check_suite_id: i64,
    pub status: String,
    pub conclusion: Option<String>,
}

/// Delivery facts for one Task in a repository's delivery or review set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryTaskSnapshot {
    pub task: Task,
    /// The Task was published by a Campaign that has terminally abandoned.
    /// Such a Task must not start new work; it may only observe delivery facts.
    pub campaign_abandoned: bool,
    /// A merge request for this Task is still owned by its dispatched job.
    /// Ordinary reconciliation must wait for a definitive outcome instead of
    /// starting competing work or failing on a reversible observation.
    pub merge_dispatched: bool,
    pub pr: Option<PullRequestFact>,
    pub reviews: Vec<ReviewFact>,
    pub review_comments: Vec<ReviewCommentFact>,
    pub checks: Vec<CheckFact>,
    pub repairs: Vec<RepairAttempt>,
    /// Sync requests recorded by a rejected merge for this exact pair.
    pub sync_requests: Vec<(String, String)>,
    pub syncs: Vec<SyncAttempt>,
    pub adoptions: Vec<AdoptionAttempt>,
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

    /// The newest synchronization attempt for one exact candidate/base pair.
    pub fn sync_attempt(&self, candidate_sha: &str, base_sha: &str) -> Option<&SyncAttempt> {
        self.syncs
            .iter()
            .rev()
            .find(|sync| sync.candidate_sha == candidate_sha && sync.base_sha == base_sha)
    }

    /// Whether a blocked merge requested synchronization for this pair.
    pub fn sync_requested(&self, candidate_sha: &str, base_sha: &str) -> bool {
        self.sync_requests
            .iter()
            .any(|(candidate, base)| candidate == candidate_sha && base == base_sha)
    }

    /// The newest verification attempt for one external pull-request head.
    pub fn adoption_attempt(&self, head_sha: &str) -> Option<&AdoptionAttempt> {
        self.adoptions
            .iter()
            .rev()
            .find(|adoption| adoption.head_sha == head_sha)
    }

    pub fn notification(&self, sha: &str, review_id: i64) -> Option<&NotifyAttempt> {
        self.latest_notification(|notify| {
            notify.sha == sha && notify.review_id == review_id && notify.failed_run_ids.is_empty()
        })
    }

    /// The authoritative check-failure wakeup for one exact failure identity.
    pub fn check_failure_notification(
        &self,
        sha: &str,
        failed_run_ids: &[i64],
    ) -> Option<&NotifyAttempt> {
        self.latest_notification(|notify| {
            notify.sha == sha && notify.review_id == 0 && notify.failed_run_ids == failed_run_ids
        })
    }

    /// The authoritative wakeup for one externally changed head. This is the
    /// zero-review/empty-failed-run identity, distinct from a review or CI
    /// failure on the same SHA.
    pub fn head_change_notification(&self, sha: &str) -> Option<&NotifyAttempt> {
        self.latest_notification(|notify| {
            notify.sha == sha && notify.review_id == 0 && notify.failed_run_ids.is_empty()
        })
    }

    fn latest_notification(
        &self,
        matches: impl Fn(&NotifyAttempt) -> bool,
    ) -> Option<&NotifyAttempt> {
        let mut latest = None;
        for notify in self.notifications.iter().filter(|notify| matches(notify)) {
            match notify.status {
                // A running or successful attempt is authoritative: the
                // trigger must not be woken again while either is durable.
                CodeJobStatus::Running | CodeJobStatus::Succeeded => return Some(notify),
                CodeJobStatus::Failed | CodeJobStatus::Interrupted | CodeJobStatus::Cancelled => {
                    latest = Some(notify)
                }
            }
        }
        latest
    }
}

pub(crate) fn load_delivery_task(
    connection: &Connection,
    task: Task,
) -> Result<DeliveryTaskSnapshot> {
    let pr = connection
        .query_row(
            "SELECT number, url, state, head_sha, head_ref, base_branch, base_sha, \
                    mergeable_state, merged, merge_commit_sha \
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
                    base_sha: row.get(6)?,
                    mergeable_state: row.get(7)?,
                    merged: row.get(8)?,
                    merge_commit_sha: row.get(9)?,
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
    let mut statement = connection.prepare(
        "SELECT source_sha, sync_base_sha, status, failure FROM code_jobs \
         WHERE task_id = ?1 AND sync_base_sha IS NOT NULL AND manual_run IS NULL ORDER BY id",
    )?;
    let syncs = statement
        .query_map([task.id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let syncs = syncs
        .into_iter()
        .map(|(candidate_sha, base_sha, status, failure)| {
            Ok(SyncAttempt {
                candidate_sha,
                base_sha,
                status: CodeJobStatus::parse(&status)?,
                failure,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let mut statement = connection.prepare(
        "SELECT expected_sha, sync_base_sha FROM delivery_jobs \
         WHERE task_id = ?1 AND sync_base_sha IS NOT NULL ORDER BY id",
    )?;
    let sync_requests = statement
        .query_map([task.id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut statement = connection.prepare(
        "SELECT c.source_sha, c.status, c.failure FROM code_jobs c \
         WHERE c.task_id = ?1 AND c.verify_only = 1 AND c.manual_run IS NULL \
         ORDER BY c.id",
    )?;
    let adoptions = statement
        .query_map([task.id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let adoptions = adoptions
        .into_iter()
        .map(|(head_sha, status, failure)| {
            Ok(AdoptionAttempt {
                head_sha,
                status: CodeJobStatus::parse(&status)?,
                failure,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let decisions = load_decision_facts(connection, task.id)?;
    let notifications = load_notify_attempts(connection, task.id)?;
    let mut statement = connection.prepare(
        "SELECT sha, name, run_id, check_suite_id, status, conclusion \
         FROM github_check_runs WHERE task_id = ?1 ORDER BY name, run_id",
    )?;
    let checks = statement
        .query_map([task.id], |row| {
            Ok(CheckFact {
                sha: row.get(0)?,
                name: row.get(1)?,
                run_id: row.get(2)?,
                check_suite_id: row.get(3)?,
                status: row.get(4)?,
                conclusion: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let merge_dispatched = delivery_merge_dispatched(connection, task.id)?;
    Ok(DeliveryTaskSnapshot {
        campaign_abandoned: task_in_abandoned_campaign(connection, task.id)?,
        merge_dispatched,
        task,
        pr,
        reviews,
        review_comments,
        checks,
        repairs,
        sync_requests,
        syncs,
        adoptions,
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
        "SELECT sha, review_id, failed_run_ids, decision, created_at_ms \
         FROM task_decisions WHERE task_id = ?1 ORDER BY created_at_ms, review_id",
    )?;
    let rows = statement
        .query_map([task_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(
            |(sha, review_id, failed_run_ids, decision, created_at_ms)| {
                Ok(DecisionFact {
                    sha,
                    review_id,
                    failed_run_ids: decode_run_ids(&failed_run_ids)?,
                    decision: TaskDecision::parse(&decision)?,
                    created_at_ms,
                })
            },
        )
        .collect()
}

fn load_notify_attempts(connection: &Connection, task_id: i64) -> Result<Vec<NotifyAttempt>> {
    let mut statement = connection.prepare(
        "SELECT sha, review_id, failed_run_ids, status FROM notify_jobs \
         WHERE task_id = ?1 ORDER BY created_at_ms, id",
    )?;
    let rows = statement
        .query_map([task_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(sha, review_id, failed_run_ids, status)| {
            Ok(NotifyAttempt {
                sha,
                review_id,
                failed_run_ids: decode_run_ids(&failed_run_ids)?,
                status: CodeJobStatus::parse(&status)?,
            })
        })
        .collect()
}

fn encode_run_ids(run_ids: &[i64]) -> Result<String> {
    let mut run_ids = run_ids.to_vec();
    run_ids.sort_unstable();
    run_ids.dedup();
    Ok(serde_json::to_string(&run_ids)?)
}

fn decode_run_ids(value: &str) -> Result<Vec<i64>> {
    let mut run_ids = serde_json::from_str::<Vec<i64>>(value)?;
    run_ids.sort_unstable();
    run_ids.dedup();
    Ok(run_ids)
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
                 (task_id, sha, name, run_id, check_suite_id, status, conclusion) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                task_id,
                check.sha,
                check.name,
                check.run_id,
                check.check_suite_id,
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

pub(crate) fn truncate_text(value: String, limit: usize) -> String {
    if value.len() <= limit {
        return value;
    }
    let mut end = limit;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

/// Base delay before retrying a failed orchestrator wakeup.
const NOTIFY_RETRY_BASE_MS: i64 = 1_000;

/// Longest delay between orchestrator wakeup retries.
const NOTIFY_RETRY_MAX_MS: i64 = 5 * 60 * 1_000;

fn notify_retry_delay_ms(failures: i64) -> i64 {
    if failures <= 1 {
        return NOTIFY_RETRY_BASE_MS;
    }
    // Sixteen doublings already exceed the cap, so a huge durable attempt
    // count cannot overflow or make the calculation unbounded.
    let exponent = (failures - 1).min(16) as u32;
    NOTIFY_RETRY_BASE_MS
        .saturating_mul(1_i64 << exponent)
        .min(NOTIFY_RETRY_MAX_MS)
}

/// The exact fact that owns one orchestrator wakeup and its decision.
#[derive(Debug, Clone, PartialEq, Eq)]
enum NotifyTrigger {
    Review(i64),
    CheckFailure(Vec<i64>),
    ExternalHead,
}

impl NotifyTrigger {
    fn review(review_id: i64) -> Self {
        Self::Review(review_id)
    }

    fn check_failure(failed_run_ids: &[i64]) -> Self {
        let mut failed_run_ids = failed_run_ids.to_vec();
        failed_run_ids.sort_unstable();
        failed_run_ids.dedup();
        Self::CheckFailure(failed_run_ids)
    }

    fn review_id(&self) -> i64 {
        match self {
            Self::Review(review_id) => *review_id,
            Self::CheckFailure(_) | Self::ExternalHead => 0,
        }
    }

    fn failed_run_ids(&self) -> &[i64] {
        match self {
            Self::Review(_) | Self::ExternalHead => &[],
            Self::CheckFailure(failed_run_ids) => failed_run_ids,
        }
    }

    fn description(&self) -> String {
        match self {
            Self::Review(review_id) => format!("review {review_id}"),
            Self::CheckFailure(failed_run_ids) => {
                format!("failed checks {failed_run_ids:?}")
            }
            Self::ExternalHead => "the external head".to_owned(),
        }
    }
}

/// Create one retryable `NotifyJob` and keep its Task in `awaiting_decision`.
///
/// Review wakeups and terminal selected-check failures share the durable
/// attempt lifecycle: a running attempt is never duplicated, a successful
/// attempt is terminal, a failed attempt retries after bounded exponential
/// backoff, and an interrupted attempt retries immediately after restart. The
/// trigger identity keeps their facts distinct.
fn start_notify_job_for(
    connection: &mut Connection,
    repository_id: i64,
    task_id: i64,
    sha: &str,
    trigger: NotifyTrigger,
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
    let requested = match &trigger {
        NotifyTrigger::Review(review_id) => matches!(
            crate::reconcile::decide_delivery(&settings, &snapshot),
            crate::reconcile::Decision::StartNotifyJob {
                task_id: decision_task,
                sha: decision_sha,
                review_id: decision_review,
            } if decision_task == task_id
                && decision_sha == sha
                && decision_review == *review_id
        ),
        NotifyTrigger::CheckFailure(failed_run_ids) => matches!(
            crate::reconcile::decide_delivery(&settings, &snapshot),
            crate::reconcile::Decision::StartCheckFailureNotifyJob {
                task_id: decision_task,
                sha: decision_sha,
                failed_run_ids: decision_run_ids,
            } if decision_task == task_id
                && decision_sha == sha
                && decision_run_ids == *failed_run_ids
        ),
        NotifyTrigger::ExternalHead => matches!(
            crate::reconcile::decide_delivery(&settings, &snapshot),
            crate::reconcile::Decision::StartAdoptNotifyJob {
                task_id: decision_task,
                sha: decision_sha,
            } if decision_task == task_id && decision_sha == sha
        ),
    };
    if !requested {
        return Ok(None);
    }
    let now = now_ms()?;
    let encoded = encode_run_ids(trigger.failed_run_ids())?;
    let mut statement = transaction.prepare(
        "SELECT status, created_at_ms, finished_at_ms FROM notify_jobs \
         WHERE task_id = ?1 AND sha = ?2 AND review_id = ?3 AND failed_run_ids = ?4 \
         ORDER BY created_at_ms, id",
    )?;
    let attempts = statement
        .query_map(params![task_id, sha, trigger.review_id(), encoded], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut failures = 0i64;
    let mut latest = None;
    for (status, created_at_ms, finished_at_ms) in attempts {
        let status = CodeJobStatus::parse(&status)?;
        match status {
            CodeJobStatus::Running | CodeJobStatus::Succeeded => return Ok(None),
            CodeJobStatus::Failed => {
                failures += 1;
                latest = Some((status, created_at_ms, finished_at_ms));
            }
            CodeJobStatus::Interrupted | CodeJobStatus::Cancelled => {
                latest = Some((status, created_at_ms, finished_at_ms));
            }
        }
    }
    if let Some((status, created_at_ms, finished_at_ms)) = latest {
        match status {
            // Restart recovery retries an interrupted attempt immediately.
            CodeJobStatus::Interrupted => {}
            CodeJobStatus::Failed => {
                let finished_at_ms = finished_at_ms.unwrap_or(created_at_ms);
                if now < finished_at_ms.saturating_add(notify_retry_delay_ms(failures)) {
                    return Ok(None);
                }
            }
            _ => return Ok(None),
        }
    }
    let payload = match &trigger {
        NotifyTrigger::Review(review_id) => {
            let review = repair_feedback(
                &transaction,
                task_id,
                sha,
                *review_id,
                &settings.trusted_reviewers,
                true,
            )?
            .ok_or_else(|| {
                Error::conflict(format!(
                    "review {review_id} is no longer a trusted COMMENTED review on {sha}"
                ))
            })?;
            notify_payload(&transaction, &snapshot, &settings, review)?
        }
        NotifyTrigger::CheckFailure(failed_run_ids) => {
            check_failure_notify_payload(&transaction, &snapshot, &settings, sha, failed_run_ids)?
        }
        NotifyTrigger::ExternalHead => {
            head_change_notify_payload(&transaction, &snapshot, &settings, sha)?
        }
    };
    let payload = serde_json::to_string(&payload)?;
    if let Err(error) = transaction.execute(
        "INSERT INTO notify_jobs \
             (repository_id, task_id, sha, review_id, failed_run_ids, status, payload, \
              created_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            repository_id,
            task_id,
            sha,
            trigger.review_id(),
            encoded,
            CodeJobStatus::Running.as_str(),
            payload,
            now
        ],
    ) {
        return Err(map_notify_job_error(error, sha, &trigger));
    }
    transaction.execute(
        "UPDATE tasks SET status = ?1 WHERE id = ?2 AND status = ?3",
        params![AWAITING_DECISION, task_id, CHECKED],
    )?;
    let job = get_notify_job(&transaction, transaction.last_insert_rowid())?;
    transaction.commit()?;
    Ok(Some(job))
}

/// Create one retryable orchestrator wakeup for one exact review.
pub fn start_notify_job(
    connection: &mut Connection,
    repository_id: i64,
    task_id: i64,
    sha: &str,
    review_id: i64,
) -> Result<Option<NotifyJob>> {
    start_notify_job_for(
        connection,
        repository_id,
        task_id,
        sha,
        NotifyTrigger::review(review_id),
    )
}

fn map_notify_job_error(error: rusqlite::Error, sha: &str, trigger: &NotifyTrigger) -> Error {
    match &error {
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Error::conflict(format!(
                "an orchestrator wakeup is already running or successful for {} on {sha}",
                trigger.description()
            ))
        }
        _ => Error::Database(error),
    }
}

/// Create one retryable wakeup for the exact terminal selected-check failures.
///
/// The failure identity is the candidate SHA plus its current failed run IDs.
/// A later successful rerun changes that identity, so it neither reuses this
/// wakeup nor inherits its decision.
pub fn start_check_failure_notify_job(
    connection: &mut Connection,
    repository_id: i64,
    task_id: i64,
    sha: &str,
    failed_run_ids: &[i64],
) -> Result<Option<NotifyJob>> {
    start_notify_job_for(
        connection,
        repository_id,
        task_id,
        sha,
        NotifyTrigger::check_failure(failed_run_ids),
    )
}

/// Create one retryable wakeup for an externally changed pull-request head.
///
/// This is the zero-review/empty-failed-run identity on the observed SHA. It
/// shares the same durable retry lifecycle as review and CI-failure wakeups.
pub fn start_head_change_notify_job(
    connection: &mut Connection,
    repository_id: i64,
    task_id: i64,
    sha: &str,
) -> Result<Option<NotifyJob>> {
    start_notify_job_for(
        connection,
        repository_id,
        task_id,
        sha,
        NotifyTrigger::ExternalHead,
    )
}

/// Build the bounded repair brief for the exact current failed selected checks.
pub fn check_failure_repair_feedback(
    snapshot: &DeliveryTaskSnapshot,
    sha: &str,
    failed_run_ids: &[i64],
) -> Option<RepairFeedback> {
    let settings = snapshot.task.delivery.as_ref()?;
    let crate::reconcile::SelectedCheckOutcome::Failed(failures) =
        crate::reconcile::selected_check_outcome(settings, snapshot, sha)
    else {
        return None;
    };
    if crate::reconcile::failed_run_ids(&failures) != failed_run_ids {
        return None;
    }
    let mut body = format!("Selected GitHub checks failed on {sha}:\n");
    for failure in &failures {
        body.push_str(&format!(
            "- {} (run {}): {}\n",
            failure.name,
            failure.run_id,
            failure.conclusion.as_deref().unwrap_or("unknown")
        ));
    }
    Some(RepairFeedback {
        review_id: 0,
        reviewed_sha: sha.to_owned(),
        author: "GitHub checks".to_owned(),
        body,
        comments: Vec::new(),
    })
}

fn check_failure_notify_payload(
    connection: &Connection,
    snapshot: &DeliveryTaskSnapshot,
    settings: &DeliverySettings,
    sha: &str,
    failed_run_ids: &[i64],
) -> Result<NotifyPayload> {
    let review = check_failure_repair_feedback(snapshot, sha, failed_run_ids).ok_or_else(|| {
        Error::conflict(format!(
            "the selected check failures on {sha} changed before the wakeup was recorded"
        ))
    })?;
    let local_checks = bounded_local_checks(connection, snapshot.task.id, Some(sha))?;
    let head_checks = snapshot
        .checks_for(sha)
        .map(notify_head_check)
        .take(MAX_NOTIFY_LOCAL_CHECKS)
        .collect::<Vec<_>>();
    let failed_checks = match crate::reconcile::selected_check_outcome(settings, snapshot, sha) {
        crate::reconcile::SelectedCheckOutcome::Failed(failures) => failures
            .into_iter()
            .map(|failure| NotifyHeadCheck {
                name: failure.name,
                run_id: failure.run_id,
                check_suite_id: failure.check_suite_id,
                status: "completed".to_owned(),
                conclusion: failure.conclusion,
            })
            .take(MAX_NOTIFY_LOCAL_CHECKS)
            .collect(),
        crate::reconcile::SelectedCheckOutcome::Pending
        | crate::reconcile::SelectedCheckOutcome::Passed => Vec::new(),
    };
    Ok(NotifyPayload {
        task_id: snapshot.task.id,
        repository_id: snapshot.task.repository_id,
        sha: sha.to_owned(),
        review_id: 0,
        base_sha: snapshot.task.base_sha.clone(),
        branch: snapshot.task.branch.clone(),
        pr_number: snapshot.task.pr_number,
        pr_url: snapshot.task.pr_url.clone(),
        head_sha: snapshot.pr.as_ref().map(|pr| pr.head_sha.clone()),
        base_branch: settings.base_branch.clone(),
        merge_authorized: snapshot.task.authorization.merge,
        acceptance: snapshot.task.acceptance.clone(),
        review_state: "CHECKS_FAILED".to_owned(),
        review,
        local_checks,
        head_checks,
        failed_run_ids: failed_run_ids.to_vec(),
        failed_checks,
        action: NotifyAction::Review,
        published_sha: snapshot.task.published_sha.clone(),
    })
}

fn bounded_local_checks(
    connection: &Connection,
    task_id: i64,
    verified_sha: Option<&str>,
) -> Result<Vec<CheckEvidence>> {
    let mut local_checks = match verified_code_job(connection, task_id, verified_sha)? {
        Some(job) => job.checks,
        None => Vec::new(),
    };
    local_checks.truncate(MAX_NOTIFY_LOCAL_CHECKS);
    for check in &mut local_checks {
        check.output = truncate_text(std::mem::take(&mut check.output), MAX_NOTIFY_CHECK_OUTPUT);
    }
    Ok(local_checks)
}

fn notify_head_check(check: &CheckFact) -> NotifyHeadCheck {
    NotifyHeadCheck {
        name: check.name.clone(),
        run_id: check.run_id,
        check_suite_id: check.check_suite_id,
        status: check.status.clone(),
        conclusion: check.conclusion.clone(),
    }
}

fn notify_payload(
    connection: &Connection,
    snapshot: &DeliveryTaskSnapshot,
    settings: &DeliverySettings,
    review: RepairFeedback,
) -> Result<NotifyPayload> {
    let local_checks =
        bounded_local_checks(connection, snapshot.task.id, Some(&review.reviewed_sha))?;
    let head_checks = snapshot
        .checks_for(&review.reviewed_sha)
        .map(notify_head_check)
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
        failed_run_ids: Vec::new(),
        failed_checks: Vec::new(),
        action: NotifyAction::Review,
        published_sha: snapshot.task.published_sha.clone(),
    })
}

fn head_change_notify_payload(
    connection: &Connection,
    snapshot: &DeliveryTaskSnapshot,
    settings: &DeliverySettings,
    sha: &str,
) -> Result<NotifyPayload> {
    let published_sha = snapshot.task.published_sha.clone();
    let local_checks =
        bounded_local_checks(connection, snapshot.task.id, published_sha.as_deref())?;
    let head_checks = snapshot
        .checks_for(sha)
        .map(notify_head_check)
        .take(MAX_NOTIFY_LOCAL_CHECKS)
        .collect();
    let review = RepairFeedback {
        review_id: 0,
        reviewed_sha: sha.to_owned(),
        author: "external".to_owned(),
        body: format!(
            "The pull request head moved from {} to external commit {sha}. Usine will not \
             merge or repair an unverified head. Record `adopt` for `{sha}` to fetch this \
             exact head and run the verifier VM before delivery resumes.",
            published_sha
                .as_deref()
                .unwrap_or("the last published commit")
        ),
        comments: Vec::new(),
    };
    Ok(NotifyPayload {
        task_id: snapshot.task.id,
        repository_id: snapshot.task.repository_id,
        sha: sha.to_owned(),
        review_id: 0,
        base_sha: snapshot.task.base_sha.clone(),
        branch: snapshot.task.branch.clone(),
        pr_number: snapshot.task.pr_number,
        pr_url: snapshot.task.pr_url.clone(),
        head_sha: snapshot.pr.as_ref().map(|pr| pr.head_sha.clone()),
        base_branch: settings.base_branch.clone(),
        merge_authorized: snapshot.task.authorization.merge,
        acceptance: snapshot.task.acceptance.clone(),
        review_state: "HEAD_CHANGED".to_owned(),
        review,
        local_checks,
        head_checks,
        failed_run_ids: Vec::new(),
        failed_checks: Vec::new(),
        action: NotifyAction::Adopt,
        published_sha,
    })
}

pub fn get_notify_job(connection: &Connection, id: i64) -> Result<NotifyJob> {
    let stored = connection
        .query_row(
            "SELECT id, repository_id, task_id, sha, review_id, failed_run_ids, status, payload, \
                    failure, created_at_ms, finished_at_ms \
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
        "SELECT id, repository_id, task_id, sha, review_id, failed_run_ids, status, payload, \
                failure, created_at_ms, finished_at_ms \
         FROM notify_jobs WHERE task_id = ?1 ORDER BY id",
    )?;
    let rows = statement
        .query_map([task_id], stored_notify_job_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().map(StoredNotifyJob::into_job).collect()
}

/// Finish one `NotifyJob`.
///
/// Wake diagnostics stay on the attempt rows. The Task remains in
/// `awaiting_decision` after a failure so the verified PR survives a bounded
/// retry, and the Task never inherits a wake failure.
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
    let job = get_notify_job(&transaction, job_id)?;
    transaction.commit()?;
    Ok(job)
}

/// Mark wakeups interrupted by a prior daemon instance.
///
/// Their Task stays in `awaiting_decision`; reconciliation retries the
/// interrupted attempt immediately so a restart preserves the verified PR.
pub fn mark_running_notify_jobs_interrupted(connection: &mut Connection) -> Result<()> {
    let finished_at_ms = now_ms()?;
    connection.execute(
        "UPDATE notify_jobs SET status = ?1, finished_at_ms = ?2 WHERE status = ?3",
        params![INTERRUPTED, finished_at_ms, CodeJobStatus::Running.as_str()],
    )?;
    Ok(())
}

/// The exact fact that owns one recorded decision.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DecisionTrigger {
    Review { id: i64, require_wakeup: bool },
    CheckFailure(Vec<i64>),
    ExternalHead,
}

/// Record one trigger-bound orchestrator decision.
///
/// Review and check-failure decisions share the same current-head, open-PR,
/// trusted-settings, confirmed-wakeup, durable-decision and Task-release
/// policy. Only the trigger evidence and its wakeup identity differ.
fn record_decision_for(
    connection: &mut Connection,
    task_id: i64,
    sha: &str,
    trigger: DecisionTrigger,
    decision: TaskDecision,
) -> Result<Task> {
    if matches!(trigger, DecisionTrigger::CheckFailure(_)) && decision != TaskDecision::Repair {
        return Err(Error::conflict(
            "terminal selected-check failures can only be repaired, not merged",
        ));
    }
    if matches!(trigger, DecisionTrigger::ExternalHead) && decision != TaskDecision::Adopt {
        return Err(Error::conflict(
            "an external pull-request head can only be adopted, not repaired or merged",
        ));
    }
    let created_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, task_id)?;
    let delivery_active = matches!(
        task.status,
        TaskStatus::AwaitingDecision | TaskStatus::Checked
    ) && task.delivery_pending;
    match &trigger {
        DecisionTrigger::Review { .. } if !delivery_active => {
            return Err(Error::conflict(format!(
                "task {task_id} is {} and is not awaiting a decision",
                task.status.as_str()
            )));
        }
        DecisionTrigger::CheckFailure(_) if !delivery_active => {
            return Err(Error::conflict(format!(
                "task {task_id} is {} without active delivery for a check-failure decision",
                task.status.as_str()
            )));
        }
        DecisionTrigger::ExternalHead if !delivery_active => {
            return Err(Error::conflict(format!(
                "task {task_id} is {} without active delivery for an external-head decision",
                task.status.as_str()
            )));
        }
        _ => {}
    }
    if matches!(trigger, DecisionTrigger::ExternalHead) {
        if task.candidate_sha.as_deref() == Some(sha) || task.published_sha.as_deref() == Some(sha)
        {
            return Err(Error::conflict(format!(
                "decision for {sha} is stale; the task already verified that head"
            )));
        }
    } else if task.candidate_sha.as_deref() != Some(sha)
        || task.published_sha.as_deref() != Some(sha)
    {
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
    let require_wakeup = !matches!(
        trigger,
        DecisionTrigger::Review {
            require_wakeup: false,
            ..
        }
    );
    let (review_id, failed_run_ids, description) = match trigger {
        DecisionTrigger::Review { id: review_id, .. } => {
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
            (
                review_id,
                Vec::new(),
                format!("review {review_id} on {sha}"),
            )
        }
        DecisionTrigger::CheckFailure(submitted_run_ids) => {
            let snapshot = load_delivery_task(&transaction, task)?;
            let crate::reconcile::SelectedCheckOutcome::Failed(failures) =
                crate::reconcile::selected_check_outcome(&settings, &snapshot, sha)
            else {
                return Err(Error::conflict(format!(
                    "task {task_id} has no terminal selected-check failure on {sha}"
                )));
            };
            let current_run_ids = crate::reconcile::failed_run_ids(&failures);
            if submitted_run_ids != current_run_ids {
                return Err(Error::conflict(format!(
                    "decision for the failed checks {submitted_run_ids:?} on {sha} is stale;                      the current failed checks are {current_run_ids:?}"
                )));
            }
            let description = format!("the failed checks {current_run_ids:?} on {sha}");
            (0, current_run_ids, description)
        }
        DecisionTrigger::ExternalHead => (0, Vec::new(), format!("the external head {sha}")),
    };
    let encoded = encode_run_ids(&failed_run_ids)?;
    if require_wakeup {
        let wakeup: i64 = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM notify_jobs \
             WHERE task_id = ?1 AND sha = ?2 AND review_id = ?3 AND failed_run_ids = ?4 \
               AND status = ?5)",
            params![
                task_id,
                sha,
                review_id,
                encoded,
                CodeJobStatus::Succeeded.as_str()
            ],
            |row| row.get(0),
        )?;
        if wakeup == 0 {
            return Err(Error::conflict(format!(
                "responsible orchestrator wakeup for {description} is not confirmed"
            )));
        }
    }
    if let Err(error) = transaction.execute(
        "INSERT INTO task_decisions \
             (task_id, sha, review_id, failed_run_ids, decision, created_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            task_id,
            sha,
            review_id,
            encoded,
            decision.as_str(),
            created_at_ms
        ],
    ) {
        return Err(match &error {
            rusqlite::Error::SqliteFailure(code, _)
                if code.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Error::conflict(format!("a decision is already recorded for {description}"))
            }
            _ => Error::Database(error),
        });
    }
    transaction.execute(
        "UPDATE tasks SET status = ?1, failure = NULL WHERE id = ?2 AND status IN (?3, ?4)",
        params![CHECKED, task_id, AWAITING_DECISION, CHECKED],
    )?;
    let task = get_task(&transaction, task_id)?;
    transaction.commit()?;
    Ok(task)
}

/// Record one `(sha, review_id)`-bound orchestrator decision.
///
/// Auto mode requires a delivered wakeup for the exact trusted `COMMENTED`
/// review on the current head.
pub fn record_decision(
    connection: &mut Connection,
    task_id: i64,
    sha: &str,
    review_id: i64,
    decision: TaskDecision,
) -> Result<Task> {
    record_review_decision(connection, task_id, sha, review_id, decision, true)
}

/// Manual mode records the same review decision from observed facts.
pub(crate) fn record_review_decision(
    connection: &mut Connection,
    task_id: i64,
    sha: &str,
    review_id: i64,
    decision: TaskDecision,
    require_wakeup: bool,
) -> Result<Task> {
    if review_id <= 0 {
        return Err(Error::invalid(
            "a review decision requires a positive review identifier",
        ));
    }
    if decision == TaskDecision::Adopt {
        return Err(Error::invalid(
            "an adopt decision belongs to an external head, not a review",
        ));
    }
    record_decision_for(
        connection,
        task_id,
        sha,
        DecisionTrigger::Review {
            id: review_id,
            require_wakeup,
        },
        decision,
    )
}

/// Record a repair decision for the exact terminal selected-check failures.
///
/// The decision is accepted only for the current candidate and only after a
/// successful wakeup for the same failed run IDs. A successful rerun changes
/// the current failure set, so the older decision no longer applies.
pub fn record_check_failure_decision(
    connection: &mut Connection,
    task_id: i64,
    sha: &str,
    failed_run_ids: &[i64],
    decision: TaskDecision,
) -> Result<Task> {
    let mut failed_run_ids = failed_run_ids.to_vec();
    failed_run_ids.sort_unstable();
    failed_run_ids.dedup();
    if failed_run_ids.is_empty() {
        return Err(Error::invalid(
            "a check-failure decision requires at least one failed run identifier",
        ));
    }
    record_decision_for(
        connection,
        task_id,
        sha,
        DecisionTrigger::CheckFailure(failed_run_ids),
        decision,
    )
}

/// Record an explicit adoption decision for one externally changed head.
///
/// The decision is accepted only for the exact open pull-request head after a
/// successful wakeup for that same head. Adoption never changes the trust,
/// merge authority, or selected checks; it only allows the reconciler to fetch
/// and verify the externally pushed commit before delivery resumes.
pub fn record_head_adoption_decision(
    connection: &mut Connection,
    task_id: i64,
    sha: &str,
    decision: TaskDecision,
) -> Result<Task> {
    record_decision_for(
        connection,
        task_id,
        sha,
        DecisionTrigger::ExternalHead,
        decision,
    )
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

struct StoredNotifyJob {
    id: i64,
    repository_id: i64,
    task_id: i64,
    sha: String,
    review_id: i64,
    failed_run_ids: String,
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
            failed_run_ids: decode_run_ids(&self.failed_run_ids)?,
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
        failed_run_ids: row.get(5)?,
        status: row.get(6)?,
        payload: row.get(7)?,
        failure: row.get(8)?,
        created_at_ms: row.get(9)?,
        finished_at_ms: row.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use tempfile::TempDir;

    use crate::store::test_support::*;
    use crate::store::*;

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
                merge_method: Default::default(),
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
        let checked = crate::store::get_task(&connection, task.id).expect("task");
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
        let checked = crate::store::get_task(&connection, task.id).expect("task");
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

    #[test]
    fn commented_review_transitions_to_awaiting_decision_and_deduplicates_wakeups() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = commented_ready(&mut connection);
        local_check_evidence(&connection, task_id);
        fail_manual_follow_up(&mut connection, task_id);

        let job = start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 5)
            .expect("notify")
            .expect("notify started");
        assert_eq!(job.payload.review.review_id, 5);
        assert_eq!(job.payload.review.body, "consider the boundary");
        assert_eq!(job.payload.sha, CANDIDATE);
        assert_eq!(job.payload.head_sha.as_deref(), Some(CANDIDATE));
        assert_eq!(job.payload.local_checks.len(), 1);
        assert_eq!(job.payload.local_checks[0].id, "acceptance");
        assert_eq!(job.payload.local_checks[0].status, CheckStatus::Passed);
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
    fn an_interrupted_wakeup_retries_immediately_on_restart() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = commented_ready(&mut connection);

        let interrupted = start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 5)
            .expect("notify")
            .expect("notify started");
        mark_running_notify_jobs_interrupted(&mut connection)
            .expect("mark interrupted wakeups for restart");
        assert_eq!(
            get_task(&connection, task_id).expect("task").status,
            TaskStatus::AwaitingDecision,
            "restart recovery must preserve the verified PR"
        );

        let retry = start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 5)
            .expect("retry")
            .expect("an interrupted wakeup retries immediately");
        assert_ne!(retry.id, interrupted.id);
        let jobs = list_notify_jobs(&connection, task_id).expect("jobs");
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].status, CodeJobStatus::Interrupted);
        assert_eq!(jobs[1].status, CodeJobStatus::Running);
    }

    #[test]
    fn wakeup_retry_backoff_is_exponential_and_bounded() {
        assert_eq!(super::notify_retry_delay_ms(0), 1_000);
        assert_eq!(super::notify_retry_delay_ms(1), 1_000);
        assert_eq!(super::notify_retry_delay_ms(2), 2_000);
        assert_eq!(super::notify_retry_delay_ms(3), 4_000);
        assert_eq!(super::notify_retry_delay_ms(64), super::NOTIFY_RETRY_MAX_MS);
        assert_eq!(
            super::notify_retry_delay_ms(i64::MAX),
            super::NOTIFY_RETRY_MAX_MS
        );
    }

    #[test]
    fn a_successful_retry_stays_terminal_and_keeps_attempt_diagnostics() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = commented_ready(&mut connection);

        let failed = start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 5)
            .expect("notify")
            .expect("notify started");
        finish_notify_job(
            &mut connection,
            failed.id,
            CodeJobStatus::Failed,
            Some("wake failed"),
        )
        .expect("failed wakeup");
        connection
            .execute(
                "UPDATE notify_jobs SET finished_at_ms = finished_at_ms - 60000 WHERE id = ?1",
                [failed.id],
            )
            .expect("expire backoff");
        let succeeded = start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 5)
            .expect("retry")
            .expect("retry started");
        finish_notify_job(
            &mut connection,
            succeeded.id,
            CodeJobStatus::Succeeded,
            None,
        )
        .expect("successful retry");

        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::AwaitingDecision);
        assert!(task.failure.is_none());
        assert!(
            start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 5)
                .expect("deduplicated wakeup")
                .is_none(),
            "a successful notification is never repeated"
        );
        let jobs = list_notify_jobs(&connection, task_id).expect("jobs");
        assert_eq!(jobs.len(), 2);
        assert_eq!(
            jobs[0].failure.as_deref(),
            Some("wake failed"),
            "the failed attempt keeps its diagnostic"
        );
    }

    #[test]
    fn check_failure_wakeups_share_the_retry_lifecycle_and_keep_failed_evidence() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = check_failure_ready(&mut connection);
        local_check_evidence(&connection, task_id);
        fail_manual_follow_up(&mut connection, task_id);

        let job = start_check_failure_notify_job(
            &mut connection,
            repository_id,
            task_id,
            CANDIDATE,
            &[10],
        )
        .expect("notify")
        .expect("check failure wakeup");
        assert_eq!(job.review_id, 0);
        assert_eq!(job.failed_run_ids, vec![10]);
        assert_eq!(job.payload.failed_run_ids, vec![10]);
        assert_eq!(job.payload.failed_checks.len(), 1);
        assert_eq!(job.payload.failed_checks[0].run_id, 10);
        assert_eq!(job.payload.review_state, "CHECKS_FAILED");
        assert_eq!(job.payload.local_checks.len(), 1);
        assert_eq!(job.payload.local_checks[0].id, "acceptance");
        assert_eq!(
            get_task(&connection, task_id).expect("task").status,
            TaskStatus::AwaitingDecision
        );
        assert!(
            start_check_failure_notify_job(
                &mut connection,
                repository_id,
                task_id,
                CANDIDATE,
                &[10],
            )
            .expect("deduplicated wakeup")
            .is_none()
        );
        finish_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("notify finished");

        replace_observations(
            &mut connection,
            task_id,
            CANDIDATE,
            &[],
            &[],
            &[CheckFact {
                sha: CANDIDATE.to_owned(),
                name: "compte-rendu".to_owned(),
                run_id: 11,
                check_suite_id: 100,
                status: "completed".to_owned(),
                conclusion: Some("failure".to_owned()),
            }],
        )
        .expect("new failed run");
        let next = start_check_failure_notify_job(
            &mut connection,
            repository_id,
            task_id,
            CANDIDATE,
            &[11],
        )
        .expect("notify new identity")
        .expect("a new failed run identity gets its own wakeup");
        assert_ne!(next.id, job.id);
        assert_eq!(next.failed_run_ids, vec![11]);
    }

    #[test]
    fn a_check_failure_repair_decision_releases_a_repair_job() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = check_failure_ready(&mut connection);
        let job = start_check_failure_notify_job(
            &mut connection,
            repository_id,
            task_id,
            CANDIDATE,
            &[10],
        )
        .expect("notify")
        .expect("check failure wakeup");
        finish_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("notify finished");

        let task = record_check_failure_decision(
            &mut connection,
            task_id,
            CANDIDATE,
            &[10],
            TaskDecision::Repair,
        )
        .expect("repair decision");
        assert_eq!(task.status, TaskStatus::Checked);
        let snapshot = load_delivery_task(&connection, task).expect("snapshot");
        assert_eq!(snapshot.decisions.len(), 1);
        assert_eq!(snapshot.decisions[0].review_id, 0);
        assert_eq!(snapshot.decisions[0].failed_run_ids, vec![10]);

        let repair = start_check_failure_repair_code_job(
            &mut connection,
            repository_id,
            task_id,
            CANDIDATE,
            &[10],
            "test-namespace",
        )
        .expect("repair")
        .expect("repair CodeJob");
        assert_eq!(repair.repair_review_id, Some(0));
        assert_eq!(repair.source_sha, CANDIDATE);
        let feedback = repair.repair_feedback.expect("repair feedback");
        assert!(feedback.body.contains("compte-rendu"));
        assert!(feedback.body.contains("run 10"));
        assert!(
            start_check_failure_repair_code_job(
                &mut connection,
                repository_id,
                task_id,
                CANDIDATE,
                &[10],
                "test-namespace",
            )
            .expect("deduplicated repair")
            .is_none()
        );
    }

    #[test]
    fn a_check_failure_decision_rejects_a_replaced_failure_identity() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = check_failure_ready(&mut connection);
        for run_id in [10, 11] {
            replace_observations(
                &mut connection,
                task_id,
                CANDIDATE,
                &[],
                &[],
                &[CheckFact {
                    sha: CANDIDATE.to_owned(),
                    name: "compte-rendu".to_owned(),
                    run_id,
                    check_suite_id: 100,
                    status: "completed".to_owned(),
                    conclusion: Some("failure".to_owned()),
                }],
            )
            .expect("failed checks");
            let job = start_check_failure_notify_job(
                &mut connection,
                repository_id,
                task_id,
                CANDIDATE,
                &[run_id],
            )
            .expect("notify")
            .expect("check failure wakeup");
            finish_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
                .expect("notify finished");
        }

        let stale = record_check_failure_decision(
            &mut connection,
            task_id,
            CANDIDATE,
            &[10],
            TaskDecision::Repair,
        )
        .expect_err("the replaced failure identity is stale");
        assert!(stale.to_string().contains("stale"), "{stale}");
        assert_eq!(
            get_task(&connection, task_id).expect("task").status,
            TaskStatus::AwaitingDecision
        );

        let task = record_check_failure_decision(
            &mut connection,
            task_id,
            CANDIDATE,
            &[11],
            TaskDecision::Repair,
        )
        .expect("current failure identity");
        assert_eq!(task.status, TaskStatus::Checked);
        let snapshot = load_delivery_task(&connection, task).expect("snapshot");
        assert_eq!(snapshot.decisions.len(), 1);
        assert_eq!(snapshot.decisions[0].failed_run_ids, vec![11]);
    }

    #[test]
    fn inverse_delivered_replies_survive_a_rerun_that_clears_the_ci_trigger() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = check_failure_ready(&mut connection);
        let review = ReviewFact {
            review_id: 5,
            sha: CANDIDATE.to_owned(),
            state: "COMMENTED".to_owned(),
            author: "compte-rendu".to_owned(),
            body: "consider the boundary".to_owned(),
            submitted_at: Some("2026-01-01T00:00:01Z".to_owned()),
        };
        upsert_review(&mut connection, task_id, &review).expect("commented review");
        let review_wake = start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 5)
            .expect("review notify")
            .expect("review wakeup");
        finish_notify_job(
            &mut connection,
            review_wake.id,
            CodeJobStatus::Succeeded,
            None,
        )
        .expect("delivered review wakeup");
        let ci_wake = start_check_failure_notify_job(
            &mut connection,
            repository_id,
            task_id,
            CANDIDATE,
            &[10],
        )
        .expect("check failure notify")
        .expect("check failure wakeup");
        finish_notify_job(&mut connection, ci_wake.id, CodeJobStatus::Succeeded, None)
            .expect("delivered check failure wakeup");

        let task = record_check_failure_decision(
            &mut connection,
            task_id,
            CANDIDATE,
            &[10],
            TaskDecision::Repair,
        )
        .expect("CI repair reply first");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);

        // A successful rerun clears the CI trigger before the repair dispatches.
        replace_observations(
            &mut connection,
            task_id,
            CANDIDATE,
            std::slice::from_ref(&review),
            &[],
            &[CheckFact {
                sha: CANDIDATE.to_owned(),
                name: "compte-rendu".to_owned(),
                run_id: 11,
                check_suite_id: 100,
                status: "completed".to_owned(),
                conclusion: Some("success".to_owned()),
            }],
        )
        .expect("successful rerun");

        let task = record_decision(&mut connection, task_id, CANDIDATE, 5, TaskDecision::Merge)
            .expect("the still-current review reply remains eligible");
        assert_eq!(task.status, TaskStatus::Checked);
        let snapshot = load_delivery_task(&connection, task).expect("snapshot");
        assert_eq!(snapshot.decisions.len(), 2);
        assert_eq!(
            snapshot
                .decisions
                .iter()
                .find(|decision| decision.review_id == 0)
                .expect("check failure decision")
                .failed_run_ids,
            vec![10]
        );
        assert_eq!(
            snapshot
                .decisions
                .iter()
                .find(|decision| decision.review_id == 5)
                .expect("review decision")
                .failed_run_ids,
            Vec::<i64>::new()
        );
    }

    #[test]
    fn completed_or_replaced_tasks_cannot_receive_a_check_failure_decision() {
        let completed = TempDir::new().expect("temp");
        let mut connection = open(completed.path()).expect("database");
        let (task_id, repository_id) = check_failure_ready(&mut connection);
        let job = start_check_failure_notify_job(
            &mut connection,
            repository_id,
            task_id,
            CANDIDATE,
            &[10],
        )
        .expect("notify")
        .expect("check failure wakeup");
        finish_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("notify finished");
        connection
            .execute(
                "UPDATE tasks SET status = 'merged' WHERE id = ?1",
                [task_id],
            )
            .expect("completed task");
        let error = record_check_failure_decision(
            &mut connection,
            task_id,
            CANDIDATE,
            &[10],
            TaskDecision::Repair,
        )
        .expect_err("a completed Task cannot receive a decision");
        assert!(
            error.to_string().contains("without active delivery"),
            "{error}"
        );

        let replaced = TempDir::new().expect("temp");
        let mut connection = open(replaced.path()).expect("database");
        let (task_id, repository_id) = check_failure_ready(&mut connection);
        let job = start_check_failure_notify_job(
            &mut connection,
            repository_id,
            task_id,
            CANDIDATE,
            &[10],
        )
        .expect("notify")
        .expect("check failure wakeup");
        finish_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("notify finished");
        connection
            .execute(
                "UPDATE tasks SET candidate_sha = ?1, published_sha = ?1 WHERE id = ?2",
                rusqlite::params![STALE, task_id],
            )
            .expect("replaced task");
        let error = record_check_failure_decision(
            &mut connection,
            task_id,
            CANDIDATE,
            &[10],
            TaskDecision::Repair,
        )
        .expect_err("a replaced Task cannot receive a stale decision");
        assert!(error.to_string().contains("stale"), "{error}");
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
    fn manual_review_decisions_require_the_current_trusted_review_without_a_wakeup() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, _) = commented_ready(&mut connection);
        for (sha, review_id) in [(STALE, 5), (CANDIDATE, 6)] {
            assert!(matches!(
                record_review_decision(
                    &mut connection,
                    task_id,
                    sha,
                    review_id,
                    TaskDecision::Repair,
                    false,
                ),
                Err(Error::Conflict(_))
            ));
        }
        let task = record_review_decision(
            &mut connection,
            task_id,
            CANDIDATE,
            5,
            TaskDecision::Repair,
            false,
        )
        .expect("manual decision");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(list_notify_jobs(&connection, task_id).unwrap().is_empty());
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
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::AwaitingDecision);
        assert!(task.delivery_pending);
        assert!(
            task.failure.is_none(),
            "wake diagnostics stay on the attempt, not the Task"
        );
        assert!(
            start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 5)
                .expect("retry check")
                .is_none(),
            "a failed wakeup waits for its bounded backoff"
        );

        connection
            .execute(
                "UPDATE notify_jobs SET finished_at_ms = finished_at_ms - 60000 WHERE id = ?1",
                [job.id],
            )
            .expect("expire backoff");
        let retry = start_notify_job(&mut connection, repository_id, task_id, CANDIDATE, 5)
            .expect("retry")
            .expect("retry started after backoff");
        assert_ne!(retry.id, job.id, "each retry keeps its own diagnostics");
        let jobs = list_notify_jobs(&connection, task_id).expect("jobs");
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].status, CodeJobStatus::Failed);
        assert_eq!(jobs[0].failure.as_deref(), Some("wake failed"));
        assert_eq!(jobs[1].status, CodeJobStatus::Running);
    }

    #[test]
    fn an_external_head_uses_the_shared_wakeup_lifecycle() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = adoption_ready(&mut connection);
        local_check_evidence(&connection, task_id);
        let follow_up = start_manual_code_job(
            &mut connection,
            task_id,
            CANDIDATE,
            &ManualRun::Feedback {
                feedback: "prepare the next candidate".to_owned(),
            },
            None,
            "test",
        )
        .expect("follow-up");
        let follow_up = finish_code_job(
            &mut connection,
            follow_up.id,
            CodeJobStatus::Succeeded,
            Some(REPAIRED),
            &[],
            None,
            false,
        )
        .expect("verified unpublished candidate");
        assert_eq!(follow_up.status, CodeJobStatus::Succeeded);

        let job = start_head_change_notify_job(&mut connection, repository_id, task_id, STALE)
            .expect("notify")
            .expect("external head wakeup");
        assert_eq!(job.sha, STALE);
        assert_eq!(job.review_id, 0);
        assert!(job.failed_run_ids.is_empty());
        assert_eq!(job.payload.action, NotifyAction::Adopt);
        assert_eq!(job.payload.review_state, "HEAD_CHANGED");
        assert_eq!(job.payload.published_sha.as_deref(), Some(CANDIDATE));
        assert_eq!(job.payload.head_sha.as_deref(), Some(STALE));
        assert_eq!(job.payload.local_checks.len(), 1);
        assert_eq!(job.payload.local_checks[0].id, "acceptance");
        assert_eq!(
            get_task(&connection, task_id).expect("task").status,
            TaskStatus::AwaitingDecision
        );
        assert!(
            start_head_change_notify_job(&mut connection, repository_id, task_id, STALE)
                .expect("deduplicated wakeup")
                .is_none()
        );

        finish_notify_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            Some("wake failed"),
        )
        .expect("failed wakeup");
        assert!(
            start_head_change_notify_job(&mut connection, repository_id, task_id, STALE)
                .expect("backoff check")
                .is_none(),
            "a failed external-head wakeup waits for its bounded backoff"
        );
        connection
            .execute(
                "UPDATE notify_jobs SET finished_at_ms = finished_at_ms - 60000 WHERE id = ?1",
                [job.id],
            )
            .expect("expire backoff");
        let retry = start_head_change_notify_job(&mut connection, repository_id, task_id, STALE)
            .expect("retry")
            .expect("retry started after backoff");
        assert_ne!(retry.id, job.id);
        finish_notify_job(&mut connection, retry.id, CodeJobStatus::Succeeded, None)
            .expect("successful wakeup");
        assert!(
            start_head_change_notify_job(&mut connection, repository_id, task_id, STALE)
                .expect("deduplicated wakeup")
                .is_none(),
            "a successful external-head wakeup is terminal"
        );
        assert_eq!(
            get_task(&connection, task_id).expect("task").status,
            TaskStatus::AwaitingDecision,
            "the Task keeps the verified PR while awaiting adoption"
        );
    }

    #[test]
    fn adoption_decisions_require_a_confirmed_wakeup_and_the_exact_head() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = adoption_ready(&mut connection);
        let job = start_head_change_notify_job(&mut connection, repository_id, task_id, STALE)
            .expect("notify")
            .expect("external head wakeup");

        assert!(matches!(
            record_head_adoption_decision(&mut connection, task_id, STALE, TaskDecision::Adopt),
            Err(crate::error::Error::Conflict(_))
        ));
        finish_notify_job(&mut connection, job.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup finished");

        assert!(matches!(
            record_head_adoption_decision(&mut connection, task_id, STALE, TaskDecision::Merge),
            Err(crate::error::Error::Conflict(_))
        ));
        assert!(matches!(
            record_head_adoption_decision(&mut connection, task_id, REPAIRED, TaskDecision::Adopt),
            Err(crate::error::Error::Conflict(_))
        ));
        let task =
            record_head_adoption_decision(&mut connection, task_id, STALE, TaskDecision::Adopt)
                .expect("adoption decision");
        assert_eq!(task.status, TaskStatus::Checked);
        assert_eq!(task.candidate_sha.as_deref(), Some(CANDIDATE));
        assert_eq!(task.published_sha.as_deref(), Some(CANDIDATE));
        let snapshot =
            load_delivery_task(&connection, get_task(&connection, task_id).expect("task"))
                .expect("snapshot");
        assert_eq!(snapshot.decisions.len(), 1);
        assert_eq!(snapshot.decisions[0].sha, STALE);
        assert_eq!(snapshot.decisions[0].review_id, 0);
        assert!(snapshot.decisions[0].failed_run_ids.is_empty());
        assert_eq!(snapshot.decisions[0].decision, TaskDecision::Adopt);
        assert!(matches!(
            record_head_adoption_decision(&mut connection, task_id, STALE, TaskDecision::Adopt),
            Err(crate::error::Error::Conflict(_))
        ));
    }

    #[test]
    fn a_matching_head_does_not_request_an_adoption_wakeup() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let task_id = checked_task(&mut connection);
        let repository_id: i64 = connection
            .query_row(
                "SELECT repository_id FROM tasks WHERE id = ?1",
                [task_id],
                |row| row.get(0),
            )
            .expect("repository id");
        record_pull_request(
            &mut connection,
            task_id,
            &PullRequestFact {
                number: 12,
                url: "https://example.invalid/pull/12".to_owned(),
                state: "open".to_owned(),
                head_sha: CANDIDATE.to_owned(),
                head_ref: "usine/test/task-1".to_owned(),
                base_branch: "main".to_owned(),
                merged: false,
                merge_commit_sha: None,
                base_sha: String::new(),
                mergeable_state: None,
            },
        )
        .expect("pull request");
        assert!(
            start_head_change_notify_job(&mut connection, repository_id, task_id, CANDIDATE)
                .expect("matching head")
                .is_none()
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
}
