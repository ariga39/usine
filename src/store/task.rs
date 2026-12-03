//! Task lifecycle facts and the repository reconciliation snapshot.

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::*;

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

    pub(crate) fn parse(value: &str) -> Result<Self> {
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
    pub title: Option<String>,
    pub instructions: Option<String>,
    pub acceptance: Vec<String>,
    pub acceptance_checks: Vec<AcceptanceCheck>,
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

impl Task {
    pub(crate) fn merge_commit_sync_conflict(&self) -> Option<&'static str> {
        (self.delivery.as_ref()?.merge_method == MergeMethod::Rebase).then_some(
            "Usine's merge-commit synchronization is not supported for a Task bound to \
             merge_method: rebase. Start a fresh Task from the updated target branch. \
             Configure squash or merge for future Tasks if you want in-PR synchronization.",
        )
    }
}

/// A complete Task contract before durable admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask {
    pub repository_id: i64,
    pub base_sha: String,
    pub title: Option<String>,
    pub instructions: Option<String>,
    pub acceptance: Vec<String>,
    pub acceptance_checks: Vec<AcceptanceCheck>,
    pub authorization: TaskAuthorization,
}

/// Stable task branch namespaced by state directory and Task identifier.
pub fn task_branch(namespace: &str, task_id: i64) -> String {
    format!("{TASK_BRANCH_PREFIX}/{namespace}/task-{task_id}")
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
    pub author_configured: bool,
    pub cleanup_pending: bool,
    pub queued: Vec<QueuedTask>,
    pub delivery: Option<DeliverySettings>,
    /// Every Task in delivery or review, ordered by Task identifier.
    pub delivery_tasks: Vec<DeliveryTaskSnapshot>,
    /// A merge is running or dispatched without a final outcome in this
    /// repository. Only one merge may be in flight per repository.
    pub merge_pending: bool,
}

impl RepositorySnapshot {
    pub fn delivery_task(&self) -> Option<&DeliveryTaskSnapshot> {
        self.delivery_tasks.first()
    }

    pub fn delivery_task_mut(&mut self) -> Option<&mut DeliveryTaskSnapshot> {
        self.delivery_tasks.first_mut()
    }

    pub fn delivery_task_for(&self, task_id: i64) -> Option<&DeliveryTaskSnapshot> {
        self.delivery_tasks
            .iter()
            .find(|delivery| delivery.task.id == task_id)
    }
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
            "SELECT EXISTS(SELECT 1 FROM repositories \
             WHERE id = ?1 AND image IS NOT NULL \
               AND max_duration_seconds IS NOT NULL AND project_check IS NOT NULL)",
            [repository_id],
            |row| row.get(0),
        )?;
        let author_configured: i64 = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM repositories \
             WHERE id = ?1 \
               AND author_name IS NOT NULL AND trim(author_name) <> '' \
               AND author_email IS NOT NULL AND trim(author_email) <> '')",
            [repository_id],
            |row| row.get(0),
        )?;
        let merge_pending: i64 = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM delivery_jobs \
             WHERE repository_id = ?1 AND kind = ?2 \
               AND (status = ?3 OR dispatched = 1))",
            params![repository_id, MERGE, RUNNING],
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
        let delivery_tasks = get_checked_tasks(connection, repository_id)?
            .into_iter()
            .map(|task| load_delivery_task(connection, task))
            .collect::<Result<Vec<_>>>()?;
        snapshots.push(RepositorySnapshot {
            repository_id,
            configured: configured != 0,
            author_configured: author_configured != 0,
            cleanup_pending: cleanup_pending != 0,
            queued,
            delivery,
            delivery_tasks,
            merge_pending: merge_pending != 0,
        });
    }
    transaction.commit()?;
    Ok(snapshots)
}

/// Every Task in delivery or review whose bound delivery facts still decide
/// repository work, ordered by Task identifier.
pub(crate) fn get_checked_tasks(connection: &Connection, repository_id: i64) -> Result<Vec<Task>> {
    let mut statement = connection.prepare(
        "SELECT id, repository_id, base_sha, title, instructions, acceptance, \
                acceptance_checks, status, candidate_sha, failure, \
                published_sha, pr_number, pr_url, branch, delivery, delivery_pending, merge_authorized \
         FROM tasks WHERE repository_id = ?1 AND status IN (?2, ?3) AND delivery_pending = 1 \
         ORDER BY id",
    )?;
    let tasks = statement
        .query_map(
            params![repository_id, CHECKED, AWAITING_DECISION],
            stored_task_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    tasks
        .into_iter()
        .map(StoredTask::into_task)
        .collect::<Result<Vec<_>>>()
}

pub fn admit_task(
    connection: &mut Connection,
    repository_id: i64,
    base_sha: &str,
    acceptance: Vec<String>,
    authorization: TaskAuthorization,
) -> Result<Task> {
    admit_task_with(
        connection,
        &NewTask {
            repository_id,
            base_sha: base_sha.to_owned(),
            title: None,
            instructions: None,
            acceptance,
            acceptance_checks: Vec::new(),
            authorization,
        },
    )
}

/// Admit one Task with its complete contract.
pub fn admit_task_with(connection: &mut Connection, task: &NewTask) -> Result<Task> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = admit_task_contract_in(&transaction, task)?;
    transaction.commit()?;
    Ok(task)
}

/// Admit one Task contract inside an existing transaction.
pub(crate) fn admit_task_contract_in(connection: &Connection, task: &NewTask) -> Result<Task> {
    validate_base_sha(&task.base_sha)?;
    let acceptance = normalize_acceptance(task.acceptance.clone())?;
    let acceptance_checks = normalize_acceptance_checks(task.acceptance_checks.clone())?;
    if let Some(title) = &task.title {
        validate_text("title", title)?;
    }
    if let Some(instructions) = &task.instructions {
        validate_text("instructions", instructions)?;
    }
    let stored_acceptance = serde_json::to_string(&acceptance)?;
    let stored_acceptance_checks = serde_json::to_string(&acceptance_checks)?;
    get_repository(connection, task.repository_id)?;
    connection.execute(
        "INSERT INTO tasks \
             (repository_id, base_sha, title, instructions, acceptance, acceptance_checks, \
              status, merge_authorized) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            task.repository_id,
            task.base_sha,
            task.title,
            task.instructions,
            stored_acceptance,
            stored_acceptance_checks,
            TaskStatus::Admitted.as_str(),
            i64::from(task.authorization.merge)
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

pub(crate) fn normalize_acceptance(acceptance: Vec<String>) -> Result<Vec<String>> {
    if acceptance.iter().any(|item| item.trim().is_empty()) {
        return Err(Error::invalid("acceptance items must not be empty"));
    }
    Ok(acceptance)
}

pub(crate) fn normalize_acceptance_checks(
    checks: Vec<AcceptanceCheck>,
) -> Result<Vec<AcceptanceCheck>> {
    let mut ids = std::collections::HashSet::new();
    for check in &checks {
        check.validate()?;
        if !ids.insert(check.id.as_str()) {
            return Err(Error::invalid(format!(
                "acceptance check id {} is duplicated",
                check.id
            )));
        }
    }
    Ok(checks)
}

pub fn get_task(connection: &Connection, id: i64) -> Result<Task> {
    let stored = connection
        .query_row(
            "SELECT id, repository_id, base_sha, title, instructions, acceptance, \
                    acceptance_checks, status, candidate_sha, failure, \
                    published_sha, pr_number, pr_url, branch, delivery, delivery_pending, merge_authorized \
             FROM tasks WHERE id = ?1",
            [id],
            stored_task_row,
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("task {id} does not exist")))?;
    stored.into_task()
}

/// List every admitted Task in durable identifier order.
pub fn list_tasks(connection: &Connection) -> Result<Vec<Task>> {
    let mut statement = connection.prepare(
        "SELECT id, repository_id, base_sha, title, instructions, acceptance, \
                acceptance_checks, status, candidate_sha, failure, \
                published_sha, pr_number, pr_url, branch, delivery, delivery_pending, merge_authorized \
         FROM tasks ORDER BY id",
    )?;
    let stored = statement
        .query_map([], stored_task_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    stored.into_iter().map(StoredTask::into_task).collect()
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
           AND status IN (?3, ?4, ?5))",
        params![
            id,
            DeliveryJobKind::Merge.as_str(),
            CodeJobStatus::Running.as_str(),
            INTERRUPTED,
            CodeJobStatus::Succeeded.as_str()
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
    if task.status.is_terminal() || delivery_merge_dispatched(&transaction, id)? {
        // A failure decision may have been computed before this merge was
        // dispatched. The dispatched merge owns the Task until its definitive
        // outcome settles it, so this write cannot revoke that ownership.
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
///
/// `merge_commit_sha` is the exact commit GitHub placed on the base branch when
/// the merge response carried it. The PR facts and Task status commit together.
pub fn mark_task_merged(
    connection: &mut Connection,
    id: i64,
    merge_commit_sha: Option<&str>,
) -> Result<Task> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, id)?;
    if !matches!(
        task.status,
        TaskStatus::Checked
            | TaskStatus::AwaitingDecision
            | TaskStatus::ReviewedPr
            | TaskStatus::Cancelled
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
        "UPDATE pull_requests SET state = 'closed', merged = 1, \
             merge_commit_sha = COALESCE(?2, merge_commit_sha) WHERE task_id = ?1",
        params![id, merge_commit_sha],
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
        "UPDATE tasks SET status = ?1, delivery_pending = 0, failure = NULL WHERE id = ?2",
        params![status.as_str(), id],
    )?;
    let task = get_task(&transaction, id)?;
    transaction.commit()?;
    Ok(task)
}

struct StoredTask {
    id: i64,
    repository_id: i64,
    base_sha: String,
    title: Option<String>,
    instructions: Option<String>,
    acceptance: String,
    acceptance_checks: String,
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
            title: self.title,
            instructions: self.instructions,
            acceptance: serde_json::from_str(&self.acceptance)?,
            acceptance_checks: serde_json::from_str(&self.acceptance_checks)?,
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
        title: row.get(3)?,
        instructions: row.get(4)?,
        acceptance: row.get(5)?,
        acceptance_checks: row.get(6)?,
        status: row.get(7)?,
        candidate_sha: row.get(8)?,
        failure: row.get(9)?,
        published_sha: row.get(10)?,
        pr_number: row.get(11)?,
        pr_url: row.get(12)?,
        branch: row.get(13)?,
        delivery: row.get(14)?,
        delivery_pending: row.get(15)?,
        merge_authorized: row.get(16)?,
    })
}
