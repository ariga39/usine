//! Single-shot `CodeJob` records, check evidence, and restart recovery.

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::*;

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
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => RUNNING,
            Self::Succeeded => SUCCEEDED,
            Self::Failed => FAILED,
            Self::Cancelled => CANCELLED,
            Self::Interrupted => INTERRUPTED,
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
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

impl CheckEvidence {
    pub fn kind_text(&self) -> &'static str {
        match self.kind {
            CheckKind::Project => "project check",
            CheckKind::Acceptance => "acceptance check",
        }
    }
}

/// An explicit follow-up requested by a manual daemon caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ManualRun {
    Feedback { feedback: String },
    Sync,
    Verify { head_sha: String },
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
    /// The exact base commit whose synchronization this CodeJob repairs.
    pub sync_base_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual_run: Option<ManualRun>,
    pub created_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

/// Create the durable `CodeJob` record before any VM is created.
///
/// The partial unique index on running jobs keeps one CodeJob per Task,
/// including tasks admitted through linked worktrees that share one canonical
/// repository. The daemon's VM cap bounds concurrent CodeJobs across Tasks.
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
        None,
        false,
        None,
    )?;
    transaction.commit()?;
    Ok(job)
}

/// The exact fact that owns one repair `CodeJob`.
enum RepairTrigger<'a> {
    Review(&'a RepairFeedback),
    CheckFailure {
        reviewed_sha: &'a str,
        failed_run_ids: &'a [i64],
    },
}

/// Create one durable repair `CodeJob` for its exact trigger.
///
/// The insertion transaction re-evaluates the effective delivery decision over
/// the current durable facts, so an asynchronous preflight cannot start a
/// repair after the head moved, a trusted approval superseded the review, or a
/// successful CI rerun cleared its failure. Review and check-failure repairs
/// share the same decision check, at-most-once insertion, and Task release.
fn start_repair_code_job_for(
    connection: &mut Connection,
    repository_id: i64,
    task_id: i64,
    trigger: RepairTrigger<'_>,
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
    let requested = match &trigger {
        RepairTrigger::Review(feedback) => matches!(
            crate::reconcile::decide_delivery(&settings, &snapshot),
            crate::reconcile::Decision::StartRepairCodeJob {
                task_id: decision_task,
                ref reviewed_sha,
                review_id: decision_review,
            } if decision_task == task_id
                && reviewed_sha == &feedback.reviewed_sha
                && decision_review == feedback.review_id
        ),
        RepairTrigger::CheckFailure {
            reviewed_sha,
            failed_run_ids,
        } => {
            let mut failed_run_ids = failed_run_ids.to_vec();
            failed_run_ids.sort_unstable();
            failed_run_ids.dedup();
            matches!(
                crate::reconcile::decide_delivery(&settings, &snapshot),
                crate::reconcile::Decision::StartCheckFailureRepairCodeJob {
                    task_id: decision_task,
                    reviewed_sha: ref decision_sha,
                    failed_run_ids: ref decision_run_ids,
                } if decision_task == task_id
                    && decision_sha == reviewed_sha
                    && decision_run_ids == &failed_run_ids
            )
        }
    };
    if !requested {
        return Ok(None);
    }
    let feedback = match &trigger {
        RepairTrigger::Review(feedback) => {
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
            feedback
        }
        RepairTrigger::CheckFailure {
            reviewed_sha,
            failed_run_ids,
        } => {
            let mut failed_run_ids = failed_run_ids.to_vec();
            failed_run_ids.sort_unstable();
            failed_run_ids.dedup();
            let Some(feedback) =
                check_failure_repair_feedback(&snapshot, reviewed_sha, &failed_run_ids)
            else {
                return Ok(None);
            };
            feedback
        }
    };
    let job = insert_code_job(
        &transaction,
        repository_id,
        task_id,
        &feedback.reviewed_sha,
        vm_namespace,
        Some(&feedback),
        None,
        false,
        None,
    )?;
    // A superseding review or a changed failure identity cannot inherit this
    // repair, so the freshly inserted job is executable immediately.
    transaction.execute(
        "UPDATE tasks SET status = ?1, failure = NULL WHERE id = ?2 AND status = ?3",
        params![CHECKED, task_id, AWAITING_DECISION],
    )?;
    transaction.commit()?;
    Ok(Some(job))
}

/// Create the one durable sync-repair `CodeJob` for an exact candidate/base
/// pair.
///
/// The insertion transaction re-evaluates the reconciler decision over current
/// durable facts, so a stale observation cannot start a competing
/// synchronization after the candidate or base moved. The partial unique index
/// on `(task_id, source_sha, sync_base_sha)` is the authority for at-most-once
/// dispatch per pair.
pub fn start_sync_code_job(
    connection: &mut Connection,
    repository_id: i64,
    task_id: i64,
    candidate_sha: &str,
    base_sha: &str,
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
    let requested = match &decision {
        crate::reconcile::Decision::StartSyncCodeJob {
            task_id: decision_task,
            expected_sha: decision_sha,
            base_sha: decision_base,
        } => {
            *decision_task == task_id && decision_sha == candidate_sha && decision_base == base_sha
        }
        _ => false,
    };
    if !requested {
        return Ok(None);
    }
    let job = insert_code_job(
        &transaction,
        repository_id,
        task_id,
        candidate_sha,
        vm_namespace,
        None,
        Some(base_sha),
        false,
        None,
    )?;
    transaction.commit()?;
    Ok(Some(job))
}

/// Create one durable repair `CodeJob` for its exact triggering review.
pub fn start_repair_code_job(
    connection: &mut Connection,
    repository_id: i64,
    task_id: i64,
    feedback: &RepairFeedback,
    vm_namespace: &str,
) -> Result<Option<CodeJob>> {
    start_repair_code_job_for(
        connection,
        repository_id,
        task_id,
        RepairTrigger::Review(feedback),
        vm_namespace,
    )
}

/// Create one durable repair `CodeJob` for the exact terminal check failures.
pub fn start_check_failure_repair_code_job(
    connection: &mut Connection,
    repository_id: i64,
    task_id: i64,
    reviewed_sha: &str,
    failed_run_ids: &[i64],
    vm_namespace: &str,
) -> Result<Option<CodeJob>> {
    start_repair_code_job_for(
        connection,
        repository_id,
        task_id,
        RepairTrigger::CheckFailure {
            reviewed_sha,
            failed_run_ids,
        },
        vm_namespace,
    )
}

/// Create the one durable verification `CodeJob` for an adopted external head.
///
/// The insertion transaction re-evaluates the pure delivery decision so a stale
/// decision or a head that moved again cannot start a competing verification.
/// The partial unique index on running jobs keeps one CodeJob per Task.
pub fn start_adopt_code_job(
    connection: &mut Connection,
    repository_id: i64,
    task_id: i64,
    head_sha: &str,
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
    let requested = matches!(
        crate::reconcile::decide_delivery(&settings, &snapshot),
        crate::reconcile::Decision::StartAdoptCodeJob {
            task_id: decision_task,
            sha: decision_sha,
        } if decision_task == task_id && decision_sha == head_sha
    );
    if !requested {
        return Ok(None);
    }
    let job = insert_code_job(
        &transaction,
        repository_id,
        task_id,
        head_sha,
        vm_namespace,
        None,
        None,
        true,
        None,
    )?;
    transaction.execute(
        "UPDATE tasks SET status = ?1, failure = NULL WHERE id = ?2 AND status IN (?3, ?4)",
        params![CHECKED, task_id, CHECKED, AWAITING_DECISION],
    )?;
    transaction.commit()?;
    Ok(Some(job))
}

/// Return the candidate supported by a successful job on this Task.
pub(crate) fn manual_run_source(connection: &Connection, task: &Task) -> Result<String> {
    if !manual_task_can_continue(connection, task)? {
        return Err(Error::conflict(format!(
            "task {} is {} and cannot run a follow-up",
            task.id,
            task.status.as_str()
        )));
    }
    let candidate = task
        .candidate_sha
        .as_deref()
        .ok_or_else(|| Error::conflict(format!("task {} has no verified candidate", task.id)))?;
    if verified_job_id(connection, task.id, candidate)?.is_none() {
        return Err(Error::conflict(format!(
            "task {} has no verified candidate",
            task.id
        )));
    }
    Ok(candidate.to_owned())
}

fn manual_task_can_continue(connection: &Connection, task: &Task) -> Result<bool> {
    Ok(matches!(
        task.status,
        TaskStatus::Checked | TaskStatus::AwaitingDecision
    ) && !task_in_abandoned_campaign(connection, task.id)?
        && !delivery_merge_dispatched(connection, task.id)?)
}

fn verified_job_id(connection: &Connection, task_id: i64, sha: &str) -> Result<Option<i64>> {
    Ok(connection
        .query_row(
            "SELECT id FROM code_jobs WHERE task_id = ?1 AND candidate_sha = ?2 AND status = ?3
         ORDER BY id DESC LIMIT 1",
            params![task_id, sha, SUCCEEDED],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn verified_code_job(
    connection: &Connection,
    task_id: i64,
    candidate_sha: Option<&str>,
) -> Result<Option<CodeJob>> {
    let Some(candidate_sha) = candidate_sha else {
        return Ok(None);
    };
    verified_job_id(connection, task_id, candidate_sha)?
        .map(|id| get_code_job(connection, id))
        .transpose()
}

fn manual_head_is_current(connection: &Connection, task: &Task, head_sha: &str) -> Result<bool> {
    let (Some(settings), Some(branch), Some(pr_number)) =
        (&task.delivery, &task.branch, task.pr_number)
    else {
        return Ok(false);
    };
    if task.candidate_sha.as_deref() == Some(head_sha)
        || task.published_sha.as_deref() == Some(head_sha)
    {
        return Ok(false);
    }
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pull_requests
         WHERE task_id = ?1 AND number = ?2 AND state = 'open' AND merged = 0
           AND head_sha = ?3 AND head_ref = ?4 AND base_branch = ?5)",
        params![task.id, pr_number, head_sha, branch, settings.base_branch],
        |row| row.get(0),
    )?)
}

pub(crate) fn require_manual_head(
    connection: &Connection,
    task: &Task,
    head_sha: &str,
) -> Result<()> {
    if !manual_head_is_current(connection, task, head_sha)? {
        return Err(Error::conflict(format!(
            "{head_sha} is no longer the observed external head of task {}'s open pull request",
            task.id
        )));
    }
    Ok(())
}

pub(crate) fn start_manual_code_job(
    connection: &mut Connection,
    task_id: i64,
    expected_candidate: &str,
    manual_run: &ManualRun,
    sync_base_sha: Option<&str>,
    vm_namespace: &str,
) -> Result<CodeJob> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, task_id)?;
    let source = manual_run_source(&transaction, &task)?;
    if source != expected_candidate {
        return Err(Error::conflict(format!(
            "task {task_id} candidate moved from {expected_candidate} to {source}"
        )));
    }
    let adoption = if let ManualRun::Verify { head_sha } = manual_run {
        require_manual_head(&transaction, &task, head_sha)?;
        Some(head_sha.as_str())
    } else {
        None
    };
    let job = insert_code_job(
        &transaction,
        task.repository_id,
        task_id,
        adoption.unwrap_or(&source),
        vm_namespace,
        None,
        sync_base_sha,
        adoption.is_some(),
        Some(manual_run),
    )?;
    transaction.commit()?;
    Ok(job)
}

#[allow(clippy::too_many_arguments)]
fn insert_code_job(
    connection: &Connection,
    repository_id: i64,
    task_id: i64,
    source_sha: &str,
    vm_namespace: &str,
    repair: Option<&RepairFeedback>,
    sync_base_sha: Option<&str>,
    verify_only: bool,
    manual_run: Option<&ManualRun>,
) -> Result<CodeJob> {
    let created_at_ms = now_ms()?;
    let repair_review_id = repair.map(|feedback| feedback.review_id);
    let repair_feedback = repair.map(serde_json::to_string).transpose()?;
    let manual_run = manual_run.map(serde_json::to_string).transpose()?;
    if let Err(error) = connection.execute(
        "INSERT INTO code_jobs \
             (repository_id, task_id, status, source_sha, implementer_vm, verifier_vm, \
              checks, repair_review_id, repair_feedback, sync_base_sha, verify_only, \
              created_at_ms, manual_run) \
         VALUES (?1, ?2, ?3, ?4, '', '', '[]', ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            repository_id,
            task_id,
            CodeJobStatus::Running.as_str(),
            source_sha,
            repair_review_id,
            repair_feedback,
            sync_base_sha,
            i64::from(verify_only),
            created_at_ms,
            manual_run
        ],
    ) {
        return Err(map_code_job_error(
            error,
            repository_id,
            repair.is_some() || (sync_base_sha.is_some() && manual_run.is_none()),
        ));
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
                    "task in repository {repository_id} already has an active CodeJob"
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
    if job.manual_run.is_none()
        && (!abandoned || !delivery_merge_dispatched(&transaction, job.task_id)?)
    {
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
    let mut status = if cancelled && status != CodeJobStatus::Interrupted {
        CodeJobStatus::Cancelled
    } else {
        status
    };
    let mut failure = failure;
    let manual_failure;
    if let (CodeJobStatus::Succeeded, Some(run)) = (status, &job.manual_run) {
        manual_failure = match run {
            _ if !manual_task_can_continue(&transaction, &task)? => Some(format!(
                "task {} can no longer accept a follow-up candidate",
                task.id
            )),
            ManualRun::Verify { head_sha }
                if candidate_sha != Some(head_sha)
                    || !manual_head_is_current(&transaction, &task, head_sha)? =>
            {
                Some(format!(
                    "the verified result no longer matches the observed external head {head_sha} for task {}",
                    task.id
                ))
            }
            ManualRun::Feedback { .. } | ManualRun::Sync
                if task.candidate_sha.as_deref() != Some(job.source_sha.as_str()) =>
            {
                Some(format!(
                    "task {} candidate moved from {} during the follow-up",
                    task.id, job.source_sha
                ))
            }
            _ if candidate_sha.is_none() => {
                Some(format!("code job {job_id} has no verified candidate"))
            }
            _ => None,
        };
        if let Some(reason) = manual_failure.as_deref() {
            status = CodeJobStatus::Failed;
            failure = Some(reason);
        }
    }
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

    if let Some(manual_run) = &job.manual_run {
        if status == CodeJobStatus::Succeeded {
            let published_sha =
                matches!(manual_run, ManualRun::Verify { .. }).then_some(&job.source_sha);
            transaction.execute(
                "UPDATE tasks SET status = ?1, candidate_sha = ?2,
                     published_sha = COALESCE(?3, published_sha), failure = NULL WHERE id = ?4",
                params![CHECKED, candidate_sha, published_sha, job.task_id],
            )?;
        }
        let job = get_code_job(&transaction, job_id)?;
        transaction.commit()?;
        return Ok(job);
    }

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
    if job.sync_base_sha.is_some()
        && matches!(
            task.status,
            TaskStatus::Checked | TaskStatus::AwaitingDecision
        )
    {
        match status {
            CodeJobStatus::Failed => {
                transaction.execute(
                    "UPDATE tasks SET status = ?1, candidate_sha = ?2, failure = ?3, \
                         delivery_pending = 0 WHERE id = ?4 AND status IN (?5, ?6)",
                    params![
                        TaskStatus::Failed.as_str(),
                        job.source_sha,
                        failure.unwrap_or("sync CodeJob failed"),
                        job.task_id,
                        TaskStatus::Checked.as_str(),
                        TaskStatus::AwaitingDecision.as_str()
                    ],
                )?;
            }
            CodeJobStatus::Interrupted => {
                // The last verified SHA is the only safe candidate until a
                // later sync and verification succeed. Keep the Task
                // retryable in either pre-publication state.
                transaction.execute(
                    "UPDATE tasks SET candidate_sha = ?1 WHERE id = ?2 AND status IN (?3, ?4)",
                    params![
                        job.source_sha,
                        job.task_id,
                        TaskStatus::Checked.as_str(),
                        TaskStatus::AwaitingDecision.as_str()
                    ],
                )?;
            }
            CodeJobStatus::Succeeded | CodeJobStatus::Cancelled | CodeJobStatus::Running => {}
        }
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
    if is_adoption_job(&transaction, &job)?
        && matches!(
            task.status,
            TaskStatus::Checked | TaskStatus::AwaitingDecision
        )
    {
        let observed_head = transaction
            .query_row(
                "SELECT head_sha FROM pull_requests WHERE task_id = ?1",
                [job.task_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        // A head that moved again is not the commit this decision adopted.
        // Leave the old verified candidate untouched so the new head goes
        // through its own wakeup and decision instead of inheriting this one.
        if observed_head.as_deref() == Some(job.source_sha.as_str()) {
            match status {
                CodeJobStatus::Succeeded => {
                    transaction.execute(
                        "UPDATE tasks SET status = ?1, candidate_sha = ?2, published_sha = ?2, \
                             failure = NULL, delivery_pending = 1 \
                         WHERE id = ?3 AND status IN (?4, ?5)",
                        params![
                            TaskStatus::Checked.as_str(),
                            job.source_sha,
                            job.task_id,
                            TaskStatus::Checked.as_str(),
                            TaskStatus::AwaitingDecision.as_str()
                        ],
                    )?;
                }
                CodeJobStatus::Failed => {
                    let adoption_failure = format!(
                        "adopting external head {} failed verification: {}",
                        job.source_sha,
                        failure.unwrap_or("verification failed")
                    );
                    transaction.execute(
                        "UPDATE tasks SET status = ?1, failure = ?2, delivery_pending = 0 \
                         WHERE id = ?3 AND status IN (?4, ?5)",
                        params![
                            TaskStatus::Failed.as_str(),
                            adoption_failure,
                            job.task_id,
                            TaskStatus::Checked.as_str(),
                            TaskStatus::AwaitingDecision.as_str()
                        ],
                    )?;
                }
                // An interruption keeps the explicit adoption decision and the
                // last verified candidate, so reconciliation retries the same
                // exact head.
                CodeJobStatus::Interrupted | CodeJobStatus::Cancelled | CodeJobStatus::Running => {}
            }
        }
    }
    let job = get_code_job(&transaction, job_id)?;
    transaction.commit()?;
    Ok(job)
}

/// Whether this job is the verifier-only adoption attempt.
fn is_adoption_job(connection: &Connection, job: &CodeJob) -> Result<bool> {
    let verify_only: i64 = connection.query_row(
        "SELECT verify_only FROM code_jobs WHERE id = ?1",
        [job.id],
        |row| row.get(0),
    )?;
    Ok(verify_only != 0)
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
    // A synchronized merge commit that was never verified is discarded. Only
    // roll back when the current candidate is exactly the interrupted sync's
    // recorded candidate; a later successful sync or repair already produced
    // the verified result and must survive restart.
    transaction.execute(
        "UPDATE tasks SET candidate_sha = (\
             SELECT c.source_sha FROM code_jobs c \
             WHERE c.task_id = tasks.id AND c.sync_base_sha IS NOT NULL AND c.manual_run IS NULL \
               AND c.id = (SELECT MAX(latest.id) FROM code_jobs latest \
                           WHERE latest.task_id = tasks.id) \
               AND c.status = ?1 AND c.candidate_sha = tasks.candidate_sha\
         ) \
         WHERE status IN (?2, ?3) AND candidate_sha IS NOT NULL AND EXISTS (\
             SELECT 1 FROM code_jobs c \
             WHERE c.task_id = tasks.id AND c.sync_base_sha IS NOT NULL AND c.manual_run IS NULL \
               AND c.id = (SELECT MAX(latest.id) FROM code_jobs latest \
                           WHERE latest.task_id = tasks.id) \
               AND c.status = ?1 AND c.candidate_sha = tasks.candidate_sha)",
        params![INTERRUPTED, CHECKED, AWAITING_DECISION],
    )?;
    let mut statement = transaction.prepare(
        "SELECT id, repository_id, task_id, status, source_sha, candidate_sha, \
                implementer_vm, verifier_vm, checks, failure, cleanup_pending, \
                repair_review_id, repair_feedback, sync_base_sha, created_at_ms, finished_at_ms, manual_run \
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

/// Return this repository's jobs whose exact VMs still block new work.
pub fn pending_cleanup_jobs(connection: &Connection, repository_id: i64) -> Result<Vec<CodeJob>> {
    let mut statement = connection.prepare(
        "SELECT id, repository_id, task_id, status, source_sha, candidate_sha, \
                implementer_vm, verifier_vm, checks, failure, cleanup_pending, \
                repair_review_id, repair_feedback, sync_base_sha, created_at_ms, \
                finished_at_ms, manual_run \
         FROM code_jobs WHERE repository_id = ?1 AND cleanup_pending = 1 ORDER BY id",
    )?;
    let rows = statement.query_map([repository_id], stored_code_job_row)?;
    let mut jobs = Vec::new();
    for row in rows {
        jobs.push(row?.into_job()?);
    }
    Ok(jobs)
}

pub fn latest_code_job_for_task(connection: &Connection, task_id: i64) -> Result<Option<CodeJob>> {
    connection
        .query_row(
            "SELECT id, repository_id, task_id, status, source_sha, candidate_sha, \
                    implementer_vm, verifier_vm, checks, failure, cleanup_pending, \
                    repair_review_id, repair_feedback, sync_base_sha, created_at_ms, finished_at_ms, manual_run \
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
                    repair_review_id, repair_feedback, sync_base_sha, created_at_ms, finished_at_ms, manual_run \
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
                        repair_review_id, repair_feedback, sync_base_sha, created_at_ms, finished_at_ms, manual_run \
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
                        repair_review_id, repair_feedback, sync_base_sha, created_at_ms, finished_at_ms, manual_run \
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
    sync_base_sha: Option<String>,
    created_at_ms: i64,
    finished_at_ms: Option<i64>,
    manual_run: Option<String>,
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
            sync_base_sha: self.sync_base_sha,
            created_at_ms: self.created_at_ms,
            finished_at_ms: self.finished_at_ms,
            manual_run: self
                .manual_run
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?,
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
        sync_base_sha: row.get(13)?,
        created_at_ms: row.get(14)?,
        finished_at_ms: row.get(15)?,
        manual_run: row.get(16)?,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use tempfile::TempDir;

    use crate::store::test_support::*;
    use crate::store::*;

    #[test]
    fn manual_feedback_keeps_the_verified_task_and_records_each_attempt() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let repository =
            register_repository(&mut connection, "/tmp/manual-feedback").expect("repository");
        let task = admit_task(
            &mut connection,
            repository.id,
            SHA,
            vec!["keep the original behavior".to_owned()],
            TaskAuthorization::default(),
        )
        .expect("task");
        let initial = start_code_job(&mut connection, repository.id, task.id, SHA, "test")
            .expect("initial job");
        finish_code_job(
            &mut connection,
            initial.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("initial result");
        let checked = get_task(&connection, task.id).expect("checked task");
        let feedback = ManualRun::Feedback {
            feedback: "Handle empty input".to_owned(),
        };

        let follow_up =
            start_manual_code_job(&mut connection, task.id, CANDIDATE, &feedback, None, "test")
                .expect("feedback job");
        record_code_job_candidate(&mut connection, follow_up.id, REPAIRED).expect("freeze");
        assert_eq!(
            get_task(&connection, task.id).expect("running task"),
            checked
        );

        let failed = finish_code_job(
            &mut connection,
            follow_up.id,
            CodeJobStatus::Failed,
            Some(REPAIRED),
            &[],
            Some("the acceptance check failed"),
            false,
        )
        .expect("failed feedback job");
        assert_eq!(failed.source_sha, CANDIDATE);
        assert_eq!(failed.manual_run.as_ref(), Some(&feedback));
        assert_eq!(
            failed.failure.as_deref(),
            Some("the acceptance check failed")
        );
        assert_eq!(
            get_task(&connection, task.id).expect("task after failure"),
            checked
        );

        let retry =
            start_manual_code_job(&mut connection, task.id, CANDIDATE, &feedback, None, "test")
                .expect("retry feedback");
        finish_code_job(
            &mut connection,
            retry.id,
            CodeJobStatus::Succeeded,
            Some(REPAIRED),
            &[],
            None,
            false,
        )
        .expect("successful retry");
        assert_eq!(
            get_task(&connection, task.id).expect("task after retry"),
            Task {
                candidate_sha: Some(REPAIRED.to_owned()),
                ..checked
            }
        );
        let jobs = list_code_jobs(&connection, Some(task.id)).expect("history");
        assert_eq!(
            jobs.iter()
                .map(|job| (job.id, job.status))
                .collect::<Vec<_>>(),
            [
                (initial.id, CodeJobStatus::Succeeded),
                (failed.id, CodeJobStatus::Failed),
                (retry.id, CodeJobStatus::Succeeded),
            ]
        );
        assert!(
            start_manual_code_job(&mut connection, task.id, CANDIDATE, &feedback, None, "test")
                .is_err()
        );
    }

    #[test]
    fn manual_adoption_requires_an_open_exact_head_and_can_retry_after_failure() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = repair_ready(&mut connection);
        let initial = super::insert_code_job(
            &connection,
            repository_id,
            task_id,
            SHA,
            "test",
            None,
            None,
            false,
            None,
        )
        .expect("initial job");
        finish_code_job(
            &mut connection,
            initial.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("initial verification");
        let verified = get_task(&connection, task_id).expect("verified task");
        let mut pr = load_delivery_task(&connection, verified.clone())
            .expect("snapshot")
            .pr
            .expect("pull request");
        pr.head_sha = REPAIRED.to_owned();
        pr.state = "closed".to_owned();
        record_pull_request(&mut connection, task_id, &pr).expect("closed PR");
        let wrong = ManualRun::Verify {
            head_sha: STALE.to_owned(),
        };
        let verify = ManualRun::Verify {
            head_sha: REPAIRED.to_owned(),
        };
        assert!(
            start_manual_code_job(&mut connection, task_id, CANDIDATE, &verify, None, "test")
                .is_err()
        );

        pr.state = "open".to_owned();
        record_pull_request(&mut connection, task_id, &pr).expect("open PR");
        assert!(
            start_manual_code_job(&mut connection, task_id, CANDIDATE, &wrong, None, "test")
                .is_err()
        );

        let failed =
            start_manual_code_job(&mut connection, task_id, CANDIDATE, &verify, None, "test")
                .expect("explicit verification");
        let check = CheckEvidence {
            id: "frozen".to_owned(),
            kind: CheckKind::Acceptance,
            command: "test -f result".to_owned(),
            status: CheckStatus::Failed,
            exit_code: Some(1),
            output: "missing result".to_owned(),
        };
        let failed = finish_code_job(
            &mut connection,
            failed.id,
            CodeJobStatus::Failed,
            Some(REPAIRED),
            std::slice::from_ref(&check),
            Some("acceptance check frozen failed"),
            false,
        )
        .expect("failed verification");
        assert_eq!(failed.checks, std::slice::from_ref(&check));
        assert_eq!(
            get_task(&connection, task_id).expect("task after failed verification"),
            verified
        );

        let passed = CheckEvidence {
            status: CheckStatus::Passed,
            exit_code: Some(0),
            ..check
        };
        let stale =
            start_manual_code_job(&mut connection, task_id, CANDIDATE, &verify, None, "test")
                .expect("retry before head moves");
        pr.head_sha = STALE.to_owned();
        record_pull_request(&mut connection, task_id, &pr).expect("new observation");
        let stale = finish_code_job(
            &mut connection,
            stale.id,
            CodeJobStatus::Succeeded,
            Some(REPAIRED),
            std::slice::from_ref(&passed),
            None,
            false,
        )
        .expect("stale verification");
        assert_eq!(stale.status, CodeJobStatus::Failed);
        assert_eq!(stale.checks, std::slice::from_ref(&passed));
        assert_eq!(
            get_task(&connection, task_id).expect("task after stale verification"),
            verified
        );

        let adopted =
            start_manual_code_job(&mut connection, task_id, CANDIDATE, &wrong, None, "test")
                .expect("verify new head");
        let adopted = finish_code_job(
            &mut connection,
            adopted.id,
            CodeJobStatus::Succeeded,
            Some(STALE),
            std::slice::from_ref(&passed),
            None,
            false,
        )
        .expect("adopt new head");
        assert_eq!(adopted.status, CodeJobStatus::Succeeded);
        assert_eq!(adopted.checks, [passed]);
        let task = get_task(&connection, task_id).expect("adopted task");
        assert_eq!(
            task,
            Task {
                candidate_sha: Some(STALE.to_owned()),
                published_sha: Some(STALE.to_owned()),
                ..verified
            }
        );
        assert_eq!(
            verified_code_job(&connection, task.id, task.candidate_sha.as_deref())
                .expect("verified job")
                .expect("evidence")
                .id,
            adopted.id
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

    fn sync_ready(connection: &mut rusqlite::Connection, status: TaskStatus) -> (i64, i64) {
        let task_id = checked_task(connection);
        let task = get_task(connection, task_id).expect("task");
        connection
            .execute(
                "UPDATE tasks SET status = ?1, merge_authorized = 1 WHERE id = ?2",
                rusqlite::params![status.as_str(), task_id],
            )
            .expect("task status");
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
                base_sha: STALE.to_owned(),
                mergeable_state: Some("dirty".to_owned()),
                merged: false,
                merge_commit_sha: None,
            },
        )
        .expect("pull request");
        (task_id, task.repository_id)
    }

    #[test]
    fn an_interrupted_sync_keeps_the_last_verified_candidate_retryable() {
        for status in [TaskStatus::Checked, TaskStatus::AwaitingDecision] {
            let temporary = TempDir::new().expect("temp");
            let mut connection = open(temporary.path()).expect("database");
            let (task_id, repository_id) = sync_ready(&mut connection, status);
            let job = start_sync_code_job(
                &mut connection,
                repository_id,
                task_id,
                CANDIDATE,
                STALE,
                "namespace",
            )
            .expect("sync")
            .expect("sync started");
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
            .expect("interrupted sync");
            let task = get_task(&connection, task_id).expect("task");
            assert_eq!(task.status, status);
            assert_eq!(task.candidate_sha.as_deref(), Some(CANDIDATE));
            assert!(task.delivery_pending);

            let retried = start_sync_code_job(
                &mut connection,
                repository_id,
                task_id,
                CANDIDATE,
                STALE,
                "namespace",
            )
            .expect("retry sync")
            .expect("an interrupted pair may be retried");
            assert_ne!(retried.id, job.id);
        }
    }

    #[test]
    fn restart_preserves_a_successful_sync_after_an_earlier_interruption() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = sync_ready(&mut connection, TaskStatus::Checked);
        let first = start_sync_code_job(
            &mut connection,
            repository_id,
            task_id,
            CANDIDATE,
            STALE,
            "namespace",
        )
        .expect("sync")
        .expect("sync started");
        record_code_job_candidate(&mut connection, first.id, REPAIRED).expect("candidate");
        finish_code_job(
            &mut connection,
            first.id,
            CodeJobStatus::Interrupted,
            Some(REPAIRED),
            &[],
            None,
            false,
        )
        .expect("interrupted sync");
        // Simulate a crash after the unverified merge commit was recorded but
        // before the graceful interruption reset it.
        connection
            .execute(
                "UPDATE tasks SET candidate_sha = ?1 WHERE id = ?2",
                rusqlite::params![REPAIRED, task_id],
            )
            .expect("unverified candidate state");
        mark_running_jobs_interrupted(&mut connection).expect("restart rollback");
        assert_eq!(
            get_task(&connection, task_id)
                .expect("task")
                .candidate_sha
                .as_deref(),
            Some(CANDIDATE),
            "an interrupted sync rolls back to its verified source"
        );

        let retry = start_sync_code_job(
            &mut connection,
            repository_id,
            task_id,
            CANDIDATE,
            STALE,
            "namespace",
        )
        .expect("retry sync")
        .expect("retry started");
        record_code_job_candidate(&mut connection, retry.id, REPAIRED).expect("retry candidate");
        finish_code_job(
            &mut connection,
            retry.id,
            CodeJobStatus::Succeeded,
            Some(REPAIRED),
            &[],
            None,
            false,
        )
        .expect("successful retry");
        mark_running_jobs_interrupted(&mut connection).expect("later restart");
        assert_eq!(
            get_task(&connection, task_id)
                .expect("task")
                .candidate_sha
                .as_deref(),
            Some(REPAIRED),
            "restart must not overwrite the later verified sync candidate"
        );
    }

    fn adoption_decided(connection: &mut rusqlite::Connection) -> (i64, i64) {
        let (task_id, repository_id) = adoption_ready(connection);
        let wakeup = start_head_change_notify_job(connection, repository_id, task_id, STALE)
            .expect("notify")
            .expect("external head wakeup");
        finish_notify_job(connection, wakeup.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup finished");
        record_head_adoption_decision(connection, task_id, STALE, TaskDecision::Adopt)
            .expect("adoption decision");
        (task_id, repository_id)
    }

    #[test]
    fn a_verified_adoption_updates_the_published_head_exactly() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = adoption_decided(&mut connection);

        let job = start_adopt_code_job(&mut connection, repository_id, task_id, STALE, "namespace")
            .expect("adoption")
            .expect("adoption CodeJob");
        assert_eq!(job.source_sha, STALE);
        assert_eq!(job.repair_review_id, None);
        assert_eq!(job.sync_base_sha, None);
        assert!(
            start_adopt_code_job(&mut connection, repository_id, task_id, STALE, "namespace",)
                .expect("deduplicated adoption")
                .is_none()
        );

        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(STALE),
            &[],
            None,
            false,
        )
        .expect("verified adoption");
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert_eq!(task.candidate_sha.as_deref(), Some(STALE));
        assert_eq!(task.published_sha.as_deref(), Some(STALE));
        assert!(task.delivery_pending);
        assert!(task.failure.is_none());
    }

    #[test]
    fn a_failed_adoption_fails_the_task_with_verification_evidence() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = adoption_decided(&mut connection);
        let job = start_adopt_code_job(&mut connection, repository_id, task_id, STALE, "namespace")
            .expect("adoption")
            .expect("adoption CodeJob");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            Some(STALE),
            &[],
            Some("acceptance check failed"),
            false,
        )
        .expect("failed adoption");
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::Failed);
        assert_eq!(task.candidate_sha.as_deref(), Some(CANDIDATE));
        assert!(!task.delivery_pending);
        assert!(
            task.failure
                .as_deref()
                .is_some_and(|failure| failure.contains(STALE)
                    && failure.contains("acceptance check failed")),
            "the failed external head and verifier diagnostic must remain durable"
        );
    }

    #[test]
    fn an_interrupted_adoption_retries_the_same_exact_head() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = adoption_decided(&mut connection);
        let job = start_adopt_code_job(&mut connection, repository_id, task_id, STALE, "namespace")
            .expect("adoption")
            .expect("adoption CodeJob");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Interrupted,
            Some(STALE),
            &[],
            None,
            false,
        )
        .expect("interrupted adoption");
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert_eq!(task.candidate_sha.as_deref(), Some(CANDIDATE));
        assert!(task.delivery_pending);

        let retry =
            start_adopt_code_job(&mut connection, repository_id, task_id, STALE, "namespace")
                .expect("retry")
                .expect("an interrupted adoption may be retried");
        assert_ne!(retry.id, job.id);
    }

    #[test]
    fn a_successful_adoption_does_not_apply_to_a_head_that_moved_again() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = adoption_decided(&mut connection);
        let job = start_adopt_code_job(&mut connection, repository_id, task_id, STALE, "namespace")
            .expect("adoption")
            .expect("adoption CodeJob");
        connection
            .execute(
                "UPDATE pull_requests SET head_sha = ?1 WHERE task_id = ?2",
                rusqlite::params![REPAIRED, task_id],
            )
            .expect("moved head");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(STALE),
            &[],
            None,
            false,
        )
        .expect("verified older head");
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.status, TaskStatus::Checked);
        assert_eq!(task.candidate_sha.as_deref(), Some(CANDIDATE));
        assert_eq!(task.published_sha.as_deref(), Some(CANDIDATE));
        assert!(
            task.delivery_pending,
            "the later head must go through its own adoption decision"
        );
    }

    #[test]
    fn a_success_that_did_not_promote_does_not_strand_a_returning_head() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = adoption_decided(&mut connection);
        let job = start_adopt_code_job(&mut connection, repository_id, task_id, STALE, "namespace")
            .expect("adoption")
            .expect("adoption CodeJob");
        connection
            .execute(
                "UPDATE pull_requests SET head_sha = ?1 WHERE task_id = ?2",
                rusqlite::params![REPAIRED, task_id],
            )
            .expect("head moved away");
        finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(STALE),
            &[],
            None,
            false,
        )
        .expect("verified but unpromoted adoption");
        let task = get_task(&connection, task_id).expect("task");
        assert_eq!(task.candidate_sha.as_deref(), Some(CANDIDATE));
        assert_eq!(task.published_sha.as_deref(), Some(CANDIDATE));

        connection
            .execute(
                "UPDATE pull_requests SET head_sha = ?1 WHERE task_id = ?2",
                rusqlite::params![STALE, task_id],
            )
            .expect("head returned");
        let task = get_task(&connection, task_id).expect("task");
        let settings = task.delivery.clone().expect("delivery settings");
        let snapshot = load_delivery_task(&connection, task.clone()).expect("snapshot");
        assert_eq!(
            crate::reconcile::decide_delivery(&settings, &snapshot),
            crate::reconcile::Decision::StartAdoptCodeJob {
                task_id,
                sha: STALE.to_owned(),
            },
            "an unpromoted verifier success must retry when the same head returns"
        );
        let retry =
            start_adopt_code_job(&mut connection, repository_id, task_id, STALE, "namespace")
                .expect("retry adoption")
                .expect("returning head must resume verification");
        assert_ne!(retry.id, job.id);
        let verify_only: i64 = connection
            .query_row(
                "SELECT verify_only FROM code_jobs WHERE id = ?1",
                [retry.id],
                |row| row.get(0),
            )
            .expect("verifier-only marker");
        assert_eq!(verify_only, 1);
    }

    #[test]
    fn an_initial_code_job_is_not_adoption_evidence_after_a_pr_reset() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = open(temporary.path()).expect("database");
        let (task_id, repository_id) = adoption_ready(&mut connection);
        let task = get_task(&connection, task_id).expect("task");
        connection
            .execute(
                "INSERT INTO code_jobs \
                     (repository_id, task_id, status, source_sha, implementer_vm, \
                      verifier_vm, checks, created_at_ms) \
                 VALUES (?1, ?2, 'succeeded', ?3, 'implementer', 'verifier', '[]', 1)",
                rusqlite::params![repository_id, task_id, task.base_sha],
            )
            .expect("initial CodeJob");
        connection
            .execute(
                "UPDATE pull_requests SET head_sha = ?1 WHERE task_id = ?2",
                rusqlite::params![task.base_sha, task_id],
            )
            .expect("operator reset to source");

        let wakeup =
            start_head_change_notify_job(&mut connection, repository_id, task_id, &task.base_sha)
                .expect("notify")
                .expect("external head wakeup");
        finish_notify_job(&mut connection, wakeup.id, CodeJobStatus::Succeeded, None)
            .expect("wakeup finished");
        record_head_adoption_decision(
            &mut connection,
            task_id,
            &task.base_sha,
            TaskDecision::Adopt,
        )
        .expect("adoption decision");

        let task = get_task(&connection, task_id).expect("task");
        let settings = task.delivery.clone().expect("delivery settings");
        let snapshot = load_delivery_task(&connection, task).expect("snapshot");
        assert!(
            snapshot.adoptions.is_empty(),
            "the ordinary initial CodeJob is not verifier-only adoption evidence"
        );
        assert_eq!(
            crate::reconcile::decide_delivery(&settings, &snapshot),
            crate::reconcile::Decision::StartAdoptCodeJob {
                task_id,
                sha: snapshot.task.base_sha.clone(),
            }
        );
        let adoption = start_adopt_code_job(
            &mut connection,
            repository_id,
            task_id,
            &snapshot.task.base_sha,
            "namespace",
        )
        .expect("adoption")
        .expect("reset head needs a real verifier-only adoption job");
        let flags = connection
            .prepare("SELECT id, verify_only FROM code_jobs ORDER BY id")
            .expect("query")
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
            .expect("rows")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("flags");
        assert_eq!(flags, vec![(1, 0), (adoption.id, 1)]);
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
}
