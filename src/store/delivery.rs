//! `PublishJob` / `MergeJob` records and pull-request publication facts.

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryJobKind {
    Publish,
    Merge,
}

impl DeliveryJobKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Publish => PUBLISH,
            Self::Merge => MERGE,
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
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
    /// The base commit that made a rejected merge recoverable by
    /// synchronization. Definitive rejections keep this `None`.
    pub sync_base_sha: Option<String>,
    pub created_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

/// Durable observed state of the Task's pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PullRequestFact {
    pub number: i64,
    pub url: String,
    pub state: String,
    pub head_sha: String,
    pub head_ref: String,
    pub base_branch: String,
    /// Commit the base branch had advanced to when this fact was observed.
    pub base_sha: String,
    /// GitHub's mergeability verdict for this exact head and base.
    pub mergeable_state: Option<String>,
    pub merged: bool,
    /// Commit GitHub placed on the base branch when the pull request merged.
    pub merge_commit_sha: Option<String>,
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
    if kind == DeliveryJobKind::Publish && delivery_merge_dispatched(&transaction, task_id)? {
        return Err(Error::conflict(format!(
            "task {task_id} has a dispatched merge awaiting an outcome"
        )));
    }
    if kind == DeliveryJobKind::Merge {
        let pending: i64 = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM delivery_jobs \
             WHERE repository_id = ?1 AND kind = ?2 \
               AND (status = ?3 OR dispatched = 1))",
            params![
                repository_id,
                DeliveryJobKind::Merge.as_str(),
                CodeJobStatus::Running.as_str()
            ],
            |row| row.get(0),
        )?;
        if pending != 0 {
            return Err(Error::conflict(format!(
                "repository {repository_id} already has a MergeJob awaiting an outcome"
            )));
        }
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
        return Err(map_delivery_job_error(error, repository_id, kind));
    }
    let job = get_delivery_job(&transaction, transaction.last_insert_rowid())?;
    transaction.commit()?;
    Ok(job)
}

fn map_delivery_job_error(
    error: rusqlite::Error,
    repository_id: i64,
    kind: DeliveryJobKind,
) -> Error {
    match &error {
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            if kind == DeliveryJobKind::Merge {
                Error::conflict(format!(
                    "repository {repository_id} already has an active MergeJob"
                ))
            } else {
                Error::conflict(format!(
                    "task in repository {repository_id} already has an active delivery job"
                ))
            }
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

/// Settle a merge GitHub rejected for synchronization in one durable fact.
///
/// The rejected job, its cleared dispatch marker, and the exact candidate/base
/// pair commit atomically. A restart can therefore never read the job as a
/// definitive rejection and fail the Task before the pair that makes it
/// recoverable is visible.
pub fn settle_merge_sync_request(
    connection: &mut Connection,
    job_id: i64,
    failure: &str,
    base_sha: &str,
) -> Result<DeliveryJob> {
    let finished_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let job = get_delivery_job(&transaction, job_id)?;
    if job.kind != DeliveryJobKind::Merge {
        return Err(Error::internal(format!(
            "delivery job {job_id} is not a merge job"
        )));
    }
    match job.status {
        CodeJobStatus::Running | CodeJobStatus::Interrupted => {
            transaction.execute(
                "UPDATE delivery_jobs \
                 SET status = ?1, failure = ?2, finished_at_ms = ?3, dispatched = 0, \
                     sync_base_sha = ?4 \
                 WHERE id = ?5 AND status IN (?6, ?7)",
                params![
                    CodeJobStatus::Failed.as_str(),
                    failure,
                    finished_at_ms,
                    base_sha,
                    job_id,
                    CodeJobStatus::Running.as_str(),
                    INTERRUPTED
                ],
            )?;
        }
        CodeJobStatus::Failed | CodeJobStatus::Succeeded => {
            // A repeated observation of the same rejection converges on the
            // already recorded recoverable pair instead of failing the Task.
            transaction.execute(
                "UPDATE delivery_jobs SET dispatched = 0, sync_base_sha = ?1 \
                 WHERE id = ?2 AND sync_base_sha IS NULL",
                params![base_sha, job_id],
            )?;
        }
        _ => {
            return Err(Error::conflict(format!(
                "delivery job {job_id} has no known merge outcome to settle"
            )));
        }
    }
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

/// Whether this Task has a dispatched merge that has not settled its Task.
///
/// A successful response stays dispatched until the Task records that merge,
/// so a restart between those facts cannot dispatch the same merge again.
pub fn delivery_merge_dispatched(connection: &Connection, task_id: i64) -> Result<bool> {
    let dispatched: i64 = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM delivery_jobs \
         WHERE task_id = ?1 AND kind = ?2 AND dispatched = 1 \
           AND status IN (?3, ?4, ?5))",
        params![
            task_id,
            DeliveryJobKind::Merge.as_str(),
            CodeJobStatus::Running.as_str(),
            INTERRUPTED,
            CodeJobStatus::Succeeded.as_str()
        ],
        |row| row.get(0),
    )?;
    Ok(dispatched != 0)
}

/// Whether a merge job still describes the Task's current delivery attempt.
///
/// A Task can outlive the candidate or pull request named by an older merge
/// job, especially on a database upgraded from a partial settlement. Only the
/// newest merge job for the current candidate may settle the Task; an older
/// job can release its own dispatch without speaking for the current work.
pub(crate) fn merge_job_is_current(connection: &Connection, job: &DeliveryJob) -> Result<bool> {
    let task = get_task(connection, job.task_id)?;
    merge_job_is_current_for(connection, job, &task)
}

fn merge_job_is_current_for(
    connection: &Connection,
    job: &DeliveryJob,
    task: &Task,
) -> Result<bool> {
    if job.expected_sha != task.candidate_sha.as_deref().unwrap_or_default() {
        return Ok(false);
    }
    if let (Some(job_pr), Some(task_pr)) = (job.pr_number, task.pr_number) {
        if job_pr != task_pr {
            return Ok(false);
        }
    }
    let newer: i64 = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM delivery_jobs \
         WHERE task_id = ?1 AND kind = ?2 AND id > ?3 AND expected_sha = ?4 \
           AND (?5 IS NULL OR pr_number IS NULL OR pr_number = ?5))",
        params![
            job.task_id,
            DeliveryJobKind::Merge.as_str(),
            job.id,
            job.expected_sha,
            job.pr_number
        ],
        |row| row.get(0),
    )?;
    Ok(newer == 0)
}

/// Dispatched merge jobs that still need their GitHub outcome observed.
///
/// Only the newest merge job for each Task can speak for its current delivery
/// attempt. An older interrupted job stays untouched instead of being mistaken
/// for a newer candidate's merge.
pub fn uncertain_merge_jobs(connection: &Connection) -> Result<Vec<DeliveryJob>> {
    let mut statement = connection.prepare(
        "SELECT j.id, j.repository_id, j.task_id, j.kind, j.status, j.expected_sha, \
                j.pr_number, j.failure, j.dispatched, j.sync_base_sha, j.created_at_ms, j.finished_at_ms \
         FROM delivery_jobs j \
         WHERE j.kind = ?1 AND j.status IN (?2, ?3) AND j.dispatched = 1 \
           AND NOT EXISTS (SELECT 1 FROM delivery_jobs newer \
                           WHERE newer.task_id = j.task_id AND newer.kind = j.kind \
                             AND newer.id > j.id \
                             AND newer.expected_sha = j.expected_sha \
                             AND (j.pr_number IS NULL OR newer.pr_number IS NULL \
                                  OR newer.pr_number = j.pr_number) \
                             AND newer.status IN (?4, ?5, ?6)) \
         ORDER BY j.id",
    )?;
    let jobs = statement
        .query_map(
            params![
                DeliveryJobKind::Merge.as_str(),
                INTERRUPTED,
                CodeJobStatus::Succeeded.as_str(),
                CodeJobStatus::Running.as_str(),
                INTERRUPTED,
                CodeJobStatus::Succeeded.as_str()
            ],
            delivery_job_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    jobs.into_iter().map(StoredDeliveryJob::into_job).collect()
}

/// Release one merge job's dispatch marker without changing its Task.
pub fn clear_delivery_job_dispatch(connection: &mut Connection, job_id: i64) -> Result<()> {
    connection.execute(
        "UPDATE delivery_jobs SET dispatched = 0 WHERE id = ?1",
        [job_id],
    )?;
    Ok(())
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
                    dispatched, sync_base_sha, created_at_ms, finished_at_ms \
             FROM delivery_jobs WHERE id = ?1",
            [id],
            delivery_job_row,
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("delivery job {id} does not exist")))?;
    stored.into_job()
}

/// Settle a MergeJob whose final GitHub outcome is not a merge of its head.
///
/// The job status, its dispatched marker, and the Task failure commit in one
/// transaction. A crash can therefore never leave a checked Task owning the
/// repository after its dispatched merge was definitively rejected or a final
/// observation disproved an earlier successful response.
pub fn settle_merge_failure(connection: &mut Connection, job_id: i64, failure: &str) -> Result<()> {
    let finished_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let job = get_delivery_job(&transaction, job_id)?;
    if job.kind != DeliveryJobKind::Merge {
        return Err(Error::internal(format!(
            "delivery job {job_id} is not a merge job"
        )));
    }
    let task = get_task(&transaction, job.task_id)?;
    let current = merge_job_is_current_for(&transaction, &job, &task)?;
    match job.status {
        CodeJobStatus::Running | CodeJobStatus::Interrupted => {
            transaction.execute(
                "UPDATE delivery_jobs \
                 SET status = ?1, failure = ?2, finished_at_ms = ?3, dispatched = 0 \
                 WHERE id = ?4 AND status IN (?5, ?6)",
                params![
                    CodeJobStatus::Failed.as_str(),
                    failure,
                    finished_at_ms,
                    job_id,
                    CodeJobStatus::Running.as_str(),
                    INTERRUPTED
                ],
            )?;
        }
        CodeJobStatus::Failed | CodeJobStatus::Succeeded => {
            // A previous daemon settled the job but crashed before the Task, or
            // a definitive observation disproved an earlier successful response.
            transaction.execute(
                "UPDATE delivery_jobs SET dispatched = 0 WHERE id = ?1",
                [job_id],
            )?;
        }
        _ => {
            return Err(Error::conflict(format!(
                "delivery job {job_id} has no known merge outcome to settle"
            )));
        }
    }
    if current {
        transaction.execute(
            "UPDATE tasks SET status = ?1, failure = ?2, delivery_pending = 0 \
             WHERE id = ?3 AND status IN (?4, ?5) AND delivery_pending = 1",
            params![
                TaskStatus::Failed.as_str(),
                failure,
                job.task_id,
                TaskStatus::Checked.as_str(),
                TaskStatus::AwaitingDecision.as_str()
            ],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

/// Merge jobs already recorded as failed whose Task still owns delivery.
///
/// These are the durable evidence of a crash between the job's settlement and
/// the Task's settlement. The rejection is known, so restart settles them
/// without waiting for another GitHub response.
pub fn failed_merge_jobs_awaiting_task_settlement(
    connection: &Connection,
) -> Result<Vec<DeliveryJob>> {
    let mut statement = connection.prepare(
        "SELECT j.id, j.repository_id, j.task_id, j.kind, j.status, j.expected_sha, \
                j.pr_number, j.failure, j.dispatched, j.sync_base_sha, j.created_at_ms, j.finished_at_ms \
         FROM delivery_jobs j \
         JOIN tasks t ON t.id = j.task_id \
         WHERE j.kind = ?1 AND j.status = ?2 \
           AND j.sync_base_sha IS NULL \
           AND t.status IN (?3, ?4) AND t.delivery_pending = 1 \
         ORDER BY j.id",
    )?;
    let jobs = statement
        .query_map(
            params![
                DeliveryJobKind::Merge.as_str(),
                CodeJobStatus::Failed.as_str(),
                CHECKED,
                AWAITING_DECISION
            ],
            delivery_job_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    jobs.into_iter().map(StoredDeliveryJob::into_job).collect()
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
                dispatched, sync_base_sha, created_at_ms, finished_at_ms \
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

pub(crate) fn record_pull_request_in(
    connection: &Connection,
    task_id: i64,
    pr: &PullRequestFact,
) -> Result<()> {
    connection.execute(
        "INSERT INTO pull_requests \
             (task_id, number, url, state, head_sha, head_ref, base_branch, base_sha, \
              mergeable_state, merged, merge_commit_sha) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
         ON CONFLICT(task_id) DO UPDATE SET \
             number = excluded.number, \
             url = excluded.url, \
             state = excluded.state, \
             head_sha = excluded.head_sha, \
             head_ref = excluded.head_ref, \
             base_branch = excluded.base_branch, \
             base_sha = excluded.base_sha, \
             mergeable_state = excluded.mergeable_state, \
             merged = excluded.merged, \
             merge_commit_sha = excluded.merge_commit_sha",
        params![
            task_id,
            pr.number,
            pr.url,
            pr.state,
            pr.head_sha,
            pr.head_ref,
            pr.base_branch,
            pr.base_sha,
            pr.mergeable_state,
            i64::from(pr.merged),
            pr.merge_commit_sha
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

/// Tasks whose open pull request still needs GitHub review and check facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryObservation {
    pub task_id: i64,
    pub status: TaskStatus,
    pub settings: DeliverySettings,
    pub pr_number: i64,
    pub published_sha: Option<String>,
}

pub fn delivery_observations(connection: &Connection) -> Result<Vec<DeliveryObservation>> {
    // A reviewed PR stays observed while it is open, because its head can return
    // to the candidate, and while a matching merge still lacks its integrated
    // commit. Closed-unmerged and mismatched merged PRs cannot satisfy delivery.
    let mut statement = connection.prepare(
        "SELECT t.id, t.repository_id, p.number, t.delivery, t.published_sha, t.status \
         FROM tasks t \
         JOIN repositories d ON d.id = t.repository_id \
         JOIN pull_requests p ON p.task_id = t.id \
         WHERE (t.status IN (?1, ?2) AND t.delivery_pending = 1) \
            OR (t.status = ?3 AND ( \
                 p.state = 'open' \
                 OR (p.merged = 1 AND p.head_sha = t.candidate_sha \
                     AND p.base_branch = json_extract(t.delivery, '$.base_branch') \
                     AND p.head_ref = t.branch) \
               )) \
         ORDER BY t.id",
    )?;
    let rows = statement
        .query_map(params![CHECKED, AWAITING_DECISION, REVIEWED_PR], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut observations = Vec::with_capacity(rows.len());
    for (task_id, repository_id, pr_number, delivery, published_sha, status) in rows {
        let Some(delivery) = delivery else {
            continue;
        };
        let settings = serde_json::from_str::<DeliverySettings>(&delivery)?;
        get_repository(connection, repository_id)?;
        observations.push(DeliveryObservation {
            task_id,
            status: TaskStatus::parse(&status)?,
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
            status: TaskStatus::ReviewedPr,
            settings,
            pr_number,
            published_sha,
        });
    }
    Ok(observations)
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
    sync_base_sha: Option<String>,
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
            sync_base_sha: self.sync_base_sha,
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
        sync_base_sha: row.get(9)?,
        created_at_ms: row.get(10)?,
        finished_at_ms: row.get(11)?,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use tempfile::TempDir;

    use crate::store::test_support::*;
    use crate::store::*;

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
            },
        )
        .expect("configuration");
        update_repository(
            &mut connection,
            repository.id,
            &RepositoryUpdate {
                author_name: Some(Some("Usine Test".to_owned())),
                author_email: Some(Some("usine@example.invalid".to_owned())),
                ..RepositoryUpdate::default()
            },
        )
        .expect("commit author");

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
                merge_method: Default::default(),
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
            snapshot.delivery_tasks.is_empty(),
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
    fn stale_merge_failure_does_not_fail_a_newer_candidate() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let task_id = checked_task(&mut connection);
        let task = get_task(&connection, task_id).expect("task");
        let old = start_delivery_job(
            &mut connection,
            task.repository_id,
            task.id,
            DeliveryJobKind::Merge,
            STALE,
            Some(11),
        )
        .expect("old merge job");
        dispatch_delivery_job(&mut connection, old.id).expect("dispatch");
        finish_delivery_job(
            &mut connection,
            old.id,
            CodeJobStatus::Failed,
            Some("older merge rejected"),
        )
        .expect("older rejection");

        settle_merge_failure(&mut connection, old.id, "older merge rejected")
            .expect("retire older job");

        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(
            task.status,
            TaskStatus::Checked,
            "an older candidate's rejection cannot fail the current candidate"
        );
        assert!(task.delivery_pending);
        assert!(
            !get_delivery_job(&connection, old.id)
                .expect("job")
                .dispatched
        );
    }

    #[test]
    fn a_sync_blocked_merge_survives_restart_without_failing_the_task() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let task_id = checked_task(&mut connection);
        let task = get_task(&connection, task_id).expect("task");
        let job = start_delivery_job(
            &mut connection,
            task.repository_id,
            task.id,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(12),
        )
        .expect("merge job");
        dispatch_delivery_job(&mut connection, job.id).expect("dispatch");
        let job =
            settle_merge_sync_request(&mut connection, job.id, "Base branch was modified", STALE)
                .expect("recoverable rejection");

        assert_eq!(job.status, CodeJobStatus::Failed);
        assert!(!job.dispatched);
        assert_eq!(job.sync_base_sha.as_deref(), Some(STALE));
        assert!(
            failed_merge_jobs_awaiting_task_settlement(&connection)
                .expect("restart candidates")
                .is_empty(),
            "a recoverable rejection must not be replayed as a definitive failure"
        );
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
        let snapshot = load_delivery_task(&connection, task).expect("snapshot");
        assert!(snapshot.sync_requested(CANDIDATE, STALE));
    }

    #[test]
    fn a_definitive_merge_rejection_still_settles_the_task_on_restart() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let task_id = checked_task(&mut connection);
        let task = get_task(&connection, task_id).expect("task");
        let job = start_delivery_job(
            &mut connection,
            task.repository_id,
            task.id,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(12),
        )
        .expect("merge job");
        dispatch_delivery_job(&mut connection, job.id).expect("dispatch");
        finish_delivery_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            Some("branch protection rejected the merge"),
        )
        .expect("definitive rejection");

        let awaiting =
            failed_merge_jobs_awaiting_task_settlement(&connection).expect("restart candidates");
        assert_eq!(awaiting.len(), 1);
        assert_eq!(awaiting[0].id, job.id);
        assert!(awaiting[0].sync_base_sha.is_none());
    }

    #[test]
    fn a_second_merge_waits_until_an_uncertain_merge_is_settled() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let first = checked_task(&mut connection);
        let repository_id = get_task(&connection, first)
            .expect("first task")
            .repository_id;
        let second = admit_task(
            &mut connection,
            repository_id,
            SHA,
            Vec::new(),
            TaskAuthorization { merge: false },
        )
        .expect("second task");
        let settings = get_delivery_settings(&connection, repository_id)
            .expect("settings")
            .expect("delivery");
        connection
            .execute(
                "UPDATE tasks SET status = 'checked', candidate_sha = ?1, published_sha = ?1, \
                     branch = 'usine/test/task-2', delivery_pending = 1, delivery = ?2 \
                 WHERE id = ?3",
                rusqlite::params![
                    CANDIDATE,
                    serde_json::to_string(&settings).expect("json"),
                    second.id
                ],
            )
            .expect("second delivery task");
        let first_job = start_delivery_job(
            &mut connection,
            repository_id,
            first,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(12),
        )
        .expect("first merge");
        dispatch_delivery_job(&mut connection, first_job.id).expect("dispatch first");
        finish_delivery_job(
            &mut connection,
            first_job.id,
            CodeJobStatus::Interrupted,
            Some("response was lost"),
        )
        .expect("uncertain first merge");

        let snapshot = reconciliation_snapshots(&connection)
            .expect("snapshots")
            .into_iter()
            .find(|snapshot| snapshot.repository_id == repository_id)
            .expect("snapshot");
        assert!(snapshot.merge_pending);
        assert_eq!(
            snapshot
                .delivery_tasks
                .iter()
                .map(|delivery| delivery.task.id)
                .collect::<Vec<_>>(),
            vec![first, second.id],
            "every same-repository delivery Task stays observable"
        );

        let error = start_delivery_job(
            &mut connection,
            repository_id,
            second.id,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(13),
        )
        .expect_err("uncertain merge keeps the repository merge queue closed");
        assert!(error.to_string().contains("awaiting an outcome"), "{error}");

        clear_delivery_job_dispatch(&mut connection, first_job.id).expect("settle old dispatch");
        start_delivery_job(
            &mut connection,
            repository_id,
            second.id,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(13),
        )
        .expect("the settled merge releases the queue");
    }

    #[test]
    fn stale_merge_failure_does_not_settle_a_newer_interrupted_dispatch() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let task_id = checked_task(&mut connection);
        let task = get_task(&connection, task_id).expect("task");
        let old = start_delivery_job(
            &mut connection,
            task.repository_id,
            task.id,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(12),
        )
        .expect("old merge job");
        dispatch_delivery_job(&mut connection, old.id).expect("dispatch old");
        finish_delivery_job(
            &mut connection,
            old.id,
            CodeJobStatus::Failed,
            Some("older merge rejected"),
        )
        .expect("older rejection");
        clear_delivery_job_dispatch(&mut connection, old.id).expect("retire old dispatch");
        let newer = start_delivery_job(
            &mut connection,
            task.repository_id,
            task.id,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(12),
        )
        .expect("newer merge job");
        dispatch_delivery_job(&mut connection, newer.id).expect("dispatch newer");

        settle_merge_failure(&mut connection, old.id, "older merge rejected")
            .expect("retire older job");

        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(
            task.status,
            TaskStatus::Checked,
            "an older job cannot settle a Task with a newer dispatched merge"
        );
        assert!(task.delivery_pending);
        assert!(
            !get_delivery_job(&connection, old.id)
                .expect("old")
                .dispatched
        );
        assert!(
            get_delivery_job(&connection, newer.id)
                .expect("newer")
                .dispatched,
            "the newer pending dispatch still owns the outcome"
        );

        settle_merge_failure(&mut connection, newer.id, "newer merge rejected")
            .expect("settle newer job");
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::Failed);
        assert!(!task.delivery_pending);
    }

    #[test]
    fn a_stale_fail_decision_cannot_override_a_merge_dispatched_after_its_snapshot() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let task_id = checked_task(&mut connection);
        let task = get_task(&connection, task_id).expect("task");
        set_repository_configuration(
            &mut connection,
            task.repository_id,
            &RepositoryConfiguration {
                image: "image".to_owned(),
                max_duration_seconds: 60,
                project_check: ProjectCheck {
                    command: "true".to_owned(),
                    timeout_ms: 1000,
                },
            },
        )
        .expect("configuration");
        record_pull_request(
            &mut connection,
            task_id,
            &PullRequestFact {
                number: 12,
                url: "https://example.invalid/pull/12".to_owned(),
                state: "open".to_owned(),
                head_sha: CANDIDATE.to_owned(),
                head_ref: task.branch.clone().expect("branch"),
                base_branch: "release".to_owned(),
                merged: false,
                merge_commit_sha: None,

                base_sha: String::new(),
                mergeable_state: None,
            },
        )
        .expect("mismatched pull request");
        let snapshot = reconciliation_snapshots(&connection)
            .expect("snapshots")
            .into_iter()
            .find(|snapshot| snapshot.repository_id == task.repository_id)
            .expect("repository snapshot");
        let crate::reconcile::Decision::FailTask { failure, .. } =
            crate::reconcile::decide(&snapshot)
        else {
            panic!("the diverged head must produce an ordinary failure decision");
        };

        let job = start_delivery_job(
            &mut connection,
            task.repository_id,
            task.id,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(12),
        )
        .expect("merge job");
        dispatch_delivery_job(&mut connection, job.id).expect("dispatch after snapshot");

        let task = fail_delivery_task(&mut connection, task_id, &failure)
            .expect("stale failure applies without revoking the merge");

        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);
        assert!(delivery_merge_dispatched(&connection, task_id).expect("dispatch"));
        assert_eq!(
            get_delivery_job(&connection, job.id)
                .expect("merge job")
                .status,
            CodeJobStatus::Running
        );
    }

    #[test]
    fn merge_failure_settlement_commits_job_dispatch_and_task_together() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let task_id = checked_task(&mut connection);
        let task = get_task(&connection, task_id).expect("task");
        let job = start_delivery_job(
            &mut connection,
            task.repository_id,
            task.id,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(12),
        )
        .expect("merge job");
        dispatch_delivery_job(&mut connection, job.id).expect("dispatch");

        connection
            .execute_batch(
                "CREATE TRIGGER reject_task_settlement \
                 BEFORE UPDATE OF status ON tasks WHEN NEW.status = 'failed' \
                 BEGIN SELECT RAISE(ABORT, 'task settlement failed'); END;",
            )
            .expect("trigger");
        settle_merge_failure(&mut connection, job.id, "merge rejected")
            .expect_err("task settlement failure must abort the transition");

        let job = get_delivery_job(&connection, job.id).expect("job");
        assert_eq!(job.status, CodeJobStatus::Running);
        assert!(job.dispatched);
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert!(task.delivery_pending);

        connection
            .execute_batch("DROP TRIGGER reject_task_settlement;")
            .expect("drop trigger");
        settle_merge_failure(&mut connection, job.id, "merge rejected").expect("settle");
        let job = get_delivery_job(&connection, job.id).expect("job");
        assert_eq!(job.status, CodeJobStatus::Failed);
        assert!(!job.dispatched);
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::Failed);
        assert!(!task.delivery_pending);
    }
}
