//! Registration, admission, observation, and the Repository writer lease.
//!
//! A write transaction begins in `IMMEDIATE` mode, so concurrent processes
//! serialize before they inspect the lease. The unique lease row is a second,
//! durable guard against a lost or duplicated writer.

use std::fs;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::db::now_ms;
use crate::error::{Error, Result};
use crate::model::{
    AcceptanceCheck, Activation, ActivationPurpose, ActivationStatus, CheckKind, CheckResult,
    CheckStatus, DecisionSource, Delivery, DeliveryDecision, DeliveryState, InlineComment, Lease,
    ProjectCheck, RegistrationInput, Repository, RepositoryView, ReviewDecisionRecord,
    ReviewVerdict, Task, TaskContract, TaskStatus, TaskView, TrustedReviewer,
};

#[derive(Debug, Clone)]
pub struct RegistrationOutcome {
    pub repository: RepositoryView,
    pub created: bool,
}

#[derive(Debug, Clone)]
pub struct AdmissionOutcome {
    pub task: TaskView,
    pub created: bool,
}

pub fn register_repository(
    connection: &mut Connection,
    input: &RegistrationInput,
) -> Result<RegistrationOutcome> {
    input.validate()?;

    let canonical = fs::canonicalize(Path::new(&input.path)).map_err(|source| Error::Io {
        action: "canonicalize repository path",
        path: input.path.clone().into(),
        source,
    })?;
    let metadata = fs::metadata(&canonical).map_err(|source| Error::Io {
        action: "inspect repository path",
        path: canonical.clone(),
        source,
    })?;
    if !metadata.is_dir() {
        return Err(Error::InvalidRegistration(format!(
            "path {} is not a directory",
            canonical.display()
        )));
    }
    let canonical = canonical.to_str().ok_or_else(|| {
        Error::InvalidRegistration("repository path must be valid UTF-8".to_owned())
    })?;
    let canonical = canonical.to_owned();

    let project_check_json = input
        .project_check
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|source| Error::Json {
            action: "serialize project check",
            path: "<memory>".into(),
            source,
        })?;
    let acceptance_checks_json =
        serde_json::to_string(&input.acceptance_checks).map_err(|source| Error::Json {
            action: "serialize acceptance checks",
            path: "<memory>".into(),
            source,
        })?;
    let trusted_reviewers_json =
        serde_json::to_string(&input.trusted_reviewers).map_err(|source| Error::Json {
            action: "serialize trusted reviewers",
            path: "<memory>".into(),
            source,
        })?;
    let pipeline_checks_json =
        serde_json::to_string(&input.pipeline_checks).map_err(|source| Error::Json {
            action: "serialize pipeline checks",
            path: "<memory>".into(),
            source,
        })?;

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(existing) = repository_by_id(&transaction, &input.id)? {
        let same_identity = existing.repository.path == canonical
            && existing.repository.owner == input.owner
            && existing.repository.name == input.name
            && existing.repository.base_branch == input.base_branch;
        let same_checks = existing.repository.project_check == input.project_check
            && existing.repository.acceptance_checks == input.acceptance_checks;
        let same_delivery = existing.repository.trusted_reviewers == input.trusted_reviewers
            && existing.repository.pipeline_checks == input.pipeline_checks
            && existing.repository.merge_method == input.merge_method;
        if same_identity && same_checks && same_delivery {
            transaction.commit()?;
            return Ok(RegistrationOutcome {
                repository: existing,
                created: false,
            });
        }
        let checks_upgrade = existing.repository.project_check.is_none()
            && existing.repository.acceptance_checks.is_empty()
            && input.project_check.is_some();
        let delivery_upgrade = existing.repository.trusted_reviewers.is_empty()
            && existing.repository.pipeline_checks.is_empty()
            && existing.repository.merge_method == crate::model::default_merge_method();
        if same_identity && (same_checks || checks_upgrade) && (same_delivery || delivery_upgrade) {
            transaction.execute(
                "UPDATE repositories SET project_check_json = ?1, acceptance_checks_json = ?2, \
                     trusted_reviewers_json = ?3, pipeline_checks_json = ?4, merge_method = ?5 \
                 WHERE id = ?6",
                params![
                    &project_check_json,
                    &acceptance_checks_json,
                    &trusted_reviewers_json,
                    &pipeline_checks_json,
                    input.merge_method,
                    input.id
                ],
            )?;
            let repository = repository_by_id(&transaction, &input.id)?
                .ok_or_else(|| Error::RepositoryNotFound(input.id.clone()))?;
            transaction.commit()?;
            return Ok(RegistrationOutcome {
                repository,
                created: false,
            });
        }
        return Err(Error::RepositoryConflict {
            id: input.id.clone(),
            detail: "different registration facts",
        });
    }

    if let Some(existing_id) = repository_id_by_path(&transaction, &canonical)? {
        return Err(Error::RepositoryPathConflict {
            path: canonical.into(),
            existing_id,
        });
    }

    let registered_at_ms = now_ms()?;
    transaction.execute(
        "INSERT INTO repositories \
             (id, path, owner, name, base_branch, project_check_json, acceptance_checks_json, \
              trusted_reviewers_json, pipeline_checks_json, merge_method, registered_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            input.id,
            canonical,
            input.owner,
            input.name,
            input.base_branch,
            project_check_json,
            acceptance_checks_json,
            trusted_reviewers_json,
            pipeline_checks_json,
            input.merge_method,
            registered_at_ms
        ],
    )?;
    transaction.commit()?;

    let repository = get_repository(connection, &input.id)?
        .ok_or_else(|| Error::RepositoryNotFound(input.id.clone()))?;
    Ok(RegistrationOutcome {
        repository,
        created: true,
    })
}

pub fn admit_task(
    connection: &mut Connection,
    contract: &TaskContract,
) -> Result<AdmissionOutcome> {
    contract.validate()?;
    let contract_json = serde_json::to_string(contract).map_err(|source| Error::Json {
        action: "serialize task contract",
        path: "<memory>".into(),
        source,
    })?;

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

    if let Some(existing) = task_row_by_id(&transaction, &contract.id)? {
        let existing_contract: TaskContract = serde_json::from_str(&existing.contract_json)
            .map_err(|source| {
                Error::CorruptState(format!("task {} contract: {source}", existing.id))
            })?;
        if existing_contract == *contract {
            let task = task_view(&transaction, existing.into_task()?)?;
            transaction.commit()?;
            return Ok(AdmissionOutcome {
                task,
                created: false,
            });
        }
        return Err(Error::TaskConflict(contract.id.clone()));
    }

    if repository_by_id(&transaction, &contract.repository_id)?.is_none() {
        return Err(Error::RepositoryNotFound(contract.repository_id.clone()));
    }

    if let Some(holder_task_id) = lease_holder(&transaction, &contract.repository_id)? {
        return Err(Error::RepositoryBusy {
            repository_id: contract.repository_id.clone(),
            holder_task_id,
        });
    }

    let admitted_at_ms = now_ms()?;
    transaction.execute(
        "INSERT INTO tasks (id, repository_id, base_sha, contract_json, status, admitted_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            contract.id,
            contract.repository_id,
            contract.base_sha,
            contract_json,
            TaskStatus::Admitted.as_str(),
            admitted_at_ms
        ],
    )?;
    transaction.execute(
        "INSERT INTO repository_leases (repository_id, task_id, acquired_at_ms) \
         VALUES (?1, ?2, ?3)",
        params![contract.repository_id, contract.id, admitted_at_ms],
    )?;
    transaction.commit()?;

    let task = get_task(connection, &contract.id)?
        .ok_or_else(|| Error::TaskNotFound(contract.id.clone()))?;
    Ok(AdmissionOutcome {
        task,
        created: true,
    })
}

pub fn list_repositories(connection: &Connection) -> Result<Vec<RepositoryView>> {
    let mut statement = connection.prepare(
        "SELECT r.id, r.path, r.owner, r.name, r.base_branch, r.project_check_json, \
                r.acceptance_checks_json, r.trusted_reviewers_json, r.pipeline_checks_json, \
                r.merge_method, r.registered_at_ms, \
                (SELECT l.task_id FROM repository_leases l WHERE l.repository_id = r.id) \
         FROM repositories r ORDER BY r.id",
    )?;
    let rows = statement.query_map([], repository_view_from_sql)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Error::from)
}

pub fn get_repository(connection: &Connection, id: &str) -> Result<Option<RepositoryView>> {
    let mut statement = connection.prepare(
        "SELECT r.id, r.path, r.owner, r.name, r.base_branch, r.project_check_json, \
                r.acceptance_checks_json, r.trusted_reviewers_json, r.pipeline_checks_json, \
                r.merge_method, r.registered_at_ms, \
                (SELECT l.task_id FROM repository_leases l WHERE l.repository_id = r.id) \
         FROM repositories r WHERE r.id = ?1",
    )?;
    statement
        .query_row([id], repository_view_from_sql)
        .optional()
        .map_err(Error::from)
}

pub fn list_tasks(connection: &Connection) -> Result<Vec<TaskView>> {
    let mut statement = connection.prepare(
        "SELECT id, repository_id, base_sha, contract_json, status, admitted_at_ms \
         FROM tasks ORDER BY id",
    )?;
    let rows = statement.query_map([], task_row_from_sql)?;
    let mut tasks = Vec::new();
    for row in rows {
        let task = row?.into_task()?;
        tasks.push(task_view(connection, task)?);
    }
    Ok(tasks)
}

pub fn get_task(connection: &Connection, id: &str) -> Result<Option<TaskView>> {
    let Some(row) = task_row_by_id(connection, id)? else {
        return Ok(None);
    };
    task_view(connection, row.into_task()?).map(Some)
}

fn repository_by_id(connection: &Connection, id: &str) -> Result<Option<RepositoryView>> {
    get_repository(connection, id)
}

fn repository_id_by_path(connection: &Connection, path: &str) -> Result<Option<String>> {
    connection
        .query_row(
            "SELECT id FROM repositories WHERE path = ?1",
            [path],
            |row| row.get(0),
        )
        .optional()
        .map_err(Error::from)
}

fn lease_holder(connection: &Connection, repository_id: &str) -> Result<Option<String>> {
    connection
        .query_row(
            "SELECT task_id FROM repository_leases WHERE repository_id = ?1",
            [repository_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(Error::from)
}

fn lease_for_task(connection: &Connection, task_id: &str) -> Result<Option<Lease>> {
    connection
        .query_row(
            "SELECT repository_id, task_id, acquired_at_ms \
             FROM repository_leases WHERE task_id = ?1",
            [task_id],
            |row| {
                Ok(Lease {
                    repository_id: row.get(0)?,
                    task_id: row.get(1)?,
                    acquired_at_ms: row.get(2)?,
                })
            },
        )
        .optional()
        .map_err(Error::from)
}

fn task_view(connection: &Connection, task: Task) -> Result<TaskView> {
    let lease = lease_for_task(connection, &task.id)?;
    let activation = latest_activation(connection, &task.id)?;
    let checks = match &activation {
        Some(activation) => checks_for_activation(connection, &task.id, activation.number)?,
        None => Vec::new(),
    };
    let delivery = get_delivery(connection, &task.id)?;
    Ok(TaskView {
        task,
        lease,
        activation,
        checks,
        delivery,
    })
}

pub fn begin_activation<F>(
    connection: &mut Connection,
    task_id: &str,
    base_sha: &str,
    purpose: ActivationPurpose,
    review_id: Option<i64>,
    make_paths: F,
) -> Result<Activation>
where
    F: FnOnce(&Task, i64) -> (String, String),
{
    if !crate::model::is_exact_sha(base_sha) {
        return Err(Error::CorruptState(format!(
            "task {task_id} activation base is not an exact SHA: {base_sha}"
        )));
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(row) = task_row_by_id(&transaction, task_id)? else {
        return Err(Error::TaskNotFound(task_id.to_owned()));
    };
    let task = row.into_task()?;
    let holder = lease_holder(&transaction, &task.repository_id)?;
    if holder.as_deref() != Some(task_id) {
        return Err(Error::RepositoryBusy {
            repository_id: task.repository_id.clone(),
            holder_task_id: holder.unwrap_or_else(|| "unknown".to_owned()),
        });
    }
    let prior = latest_activation(&transaction, task_id)?;
    if let Some(activation) = prior.as_ref() {
        if matches!(
            activation.status,
            ActivationStatus::Preparing | ActivationStatus::Running | ActivationStatus::Checking
        ) {
            return Err(Error::ActivationRunning(task_id.to_owned()));
        }
    }
    if purpose == ActivationPurpose::Repair {
        let Some(activation) = prior.as_ref() else {
            return Err(Error::RepairRequiresCheckedCandidate(task_id.to_owned()));
        };
        if task.status != TaskStatus::Checked
            || activation.status != ActivationStatus::Checked
            || activation.candidate_sha.as_deref() != Some(base_sha)
        {
            return Err(Error::RepairRequiresCheckedCandidate(task_id.to_owned()));
        }
    }
    let next: i64 = transaction.query_row(
        "SELECT COALESCE(MAX(activation), 0) + 1 FROM task_activations WHERE task_id = ?1",
        [task_id],
        |row| row.get(0),
    )?;
    let (terminal, worktree) = make_paths(&task, next);
    let started_at_ms = now_ms()?;
    transaction.execute(
        "INSERT INTO task_activations \
             (task_id, activation, terminal, worktree, base_sha, purpose, review_id, status, started_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            task_id,
            next,
            terminal,
            worktree,
            base_sha,
            purpose.as_str(),
            review_id,
            ActivationStatus::Preparing.as_str(),
            started_at_ms
        ],
    )?;
    let task_status = match purpose {
        ActivationPurpose::Implement => TaskStatus::Admitted,
        ActivationPurpose::Repair => TaskStatus::Candidate,
    };
    transaction.execute(
        "UPDATE tasks SET status = ?1 WHERE id = ?2",
        params![task_status.as_str(), task_id],
    )?;
    transaction.commit()?;
    Ok(Activation {
        task_id: task_id.to_owned(),
        number: next,
        terminal,
        worktree,
        base_sha: base_sha.to_owned(),
        purpose,
        review_id,
        status: ActivationStatus::Preparing,
        candidate_sha: None,
        error: None,
        started_at_ms,
        finished_at_ms: None,
    })
}

pub fn mark_activation_running(connection: &Connection, task_id: &str, number: i64) -> Result<()> {
    let updated = connection.execute(
        "UPDATE task_activations SET status = ?1, error = NULL          WHERE task_id = ?2 AND activation = ?3 AND status = ?4",
        params![
            ActivationStatus::Running.as_str(),
            task_id,
            number,
            ActivationStatus::Preparing.as_str()
        ],
    )?;
    if updated != 1 {
        return Err(Error::ActivationStateChanged(task_id.to_owned()));
    }
    Ok(())
}

pub fn record_candidate(
    connection: &mut Connection,
    task_id: &str,
    number: i64,
    candidate_sha: &str,
) -> Result<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let updated = transaction.execute(
        "UPDATE task_activations SET status = ?1, candidate_sha = ?2, error = NULL          WHERE task_id = ?3 AND activation = ?4 AND status = ?5",
        params![
            ActivationStatus::Candidate.as_str(),
            candidate_sha,
            task_id,
            number,
            ActivationStatus::Running.as_str()
        ],
    )?;
    if updated != 1 {
        return Err(Error::ActivationStateChanged(task_id.to_owned()));
    }
    transaction.execute(
        "UPDATE tasks SET status = ?1 WHERE id = ?2",
        params![TaskStatus::Candidate.as_str(), task_id],
    )?;
    transaction.commit()?;
    Ok(())
}

pub fn mark_activation_checking(
    connection: &mut Connection,
    task_id: &str,
    number: i64,
) -> Result<()> {
    let updated = connection.execute(
        "UPDATE task_activations SET status = ?1, error = NULL \
         WHERE task_id = ?2 AND activation = ?3 AND status = ?4",
        params![
            ActivationStatus::Checking.as_str(),
            task_id,
            number,
            ActivationStatus::Candidate.as_str()
        ],
    )?;
    if updated != 1 {
        return Err(Error::ActivationStateChanged(task_id.to_owned()));
    }
    Ok(())
}

pub fn finish_activation(
    connection: &mut Connection,
    task_id: &str,
    number: i64,
    expected: ActivationStatus,
    status: ActivationStatus,
    error: Option<&str>,
    task_status: Option<TaskStatus>,
) -> Result<()> {
    let finished_at_ms = now_ms()?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let updated = transaction.execute(
        "UPDATE task_activations SET status = ?1, error = ?2, finished_at_ms = ?3          WHERE task_id = ?4 AND activation = ?5 AND status = ?6",
        params![
            status.as_str(),
            error,
            finished_at_ms,
            task_id,
            number,
            expected.as_str()
        ],
    )?;
    if updated != 1 {
        return Err(Error::ActivationStateChanged(task_id.to_owned()));
    }
    if let Some(task_status) = task_status {
        transaction.execute(
            "UPDATE tasks SET status = ?1 WHERE id = ?2",
            params![task_status.as_str(), task_id],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

/// Claim the current active activation for cancellation in one transaction.
/// The returned row is the terminal/worktree that this cancel owns.
pub fn cancel_activation(connection: &mut Connection, task_id: &str) -> Result<Option<Activation>> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut activation) = latest_activation(&transaction, task_id)? else {
        transaction.commit()?;
        return Ok(None);
    };
    if matches!(
        activation.status,
        ActivationStatus::Preparing
            | ActivationStatus::Running
            | ActivationStatus::Candidate
            | ActivationStatus::Checking
    ) {
        let finished_at_ms = now_ms()?;
        let updated = transaction.execute(
            "UPDATE task_activations SET status = ?1, error = ?2, finished_at_ms = ?3              WHERE task_id = ?4 AND activation = ?5 AND status = ?6",
            params![
                ActivationStatus::Cancelled.as_str(),
                "cancelled",
                finished_at_ms,
                task_id,
                activation.number,
                activation.status.as_str()
            ],
        )?;
        if updated != 1 {
            return Err(Error::ActivationStateChanged(task_id.to_owned()));
        }
        activation.status = ActivationStatus::Cancelled;
        activation.error = Some("cancelled".to_owned());
        activation.finished_at_ms = Some(finished_at_ms);
    }
    transaction.commit()?;
    Ok(Some(activation))
}

pub fn activation_by_number(
    connection: &Connection,
    task_id: &str,
    number: i64,
) -> Result<Option<Activation>> {
    connection
        .query_row(
            "SELECT task_id, activation, terminal, worktree, base_sha, purpose, review_id, status, \
                    candidate_sha, error, started_at_ms, finished_at_ms \
             FROM task_activations WHERE task_id = ?1 AND activation = ?2",
            params![task_id, number],
            activation_from_sql,
        )
        .optional()
        .map_err(Error::from)
}

pub fn insert_check_result(connection: &Connection, check: &CheckResult) -> Result<()> {
    connection.execute(
        "INSERT INTO task_checks \
             (task_id, activation, candidate_sha, kind, name, command, status, exit_code, \
              stdout, stderr, duration_ms, created_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            check.task_id,
            check.activation,
            check.candidate_sha,
            check.kind.as_str(),
            check.name,
            check.command,
            check.status.as_str(),
            check.exit_code,
            check.stdout,
            check.stderr,
            check.duration_ms,
            check.created_at_ms
        ],
    )?;
    Ok(())
}

pub fn latest_activation(connection: &Connection, task_id: &str) -> Result<Option<Activation>> {
    connection
        .query_row(
            "SELECT task_id, activation, terminal, worktree, base_sha, purpose, review_id, status, \
                    candidate_sha, error, started_at_ms, finished_at_ms \
             FROM task_activations WHERE task_id = ?1 ORDER BY activation DESC LIMIT 1",
            [task_id],
            activation_from_sql,
        )
        .optional()
        .map_err(Error::from)
}

pub fn checks_for_activation(
    connection: &Connection,
    task_id: &str,
    activation: i64,
) -> Result<Vec<CheckResult>> {
    let mut statement = connection.prepare(
        "SELECT task_id, activation, candidate_sha, kind, name, command, status, exit_code, \
                stdout, stderr, duration_ms, created_at_ms \
         FROM task_checks WHERE task_id = ?1 AND activation = ?2 ORDER BY id",
    )?;
    let rows = statement.query_map(params![task_id, activation], check_from_sql)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Error::from)
}

pub fn get_delivery(connection: &Connection, task_id: &str) -> Result<Option<Delivery>> {
    connection
        .query_row(
            "SELECT task_id, candidate_sha, branch, pr_number, pr_url, head_sha, state, \
                    checks_json, review_id, review_state, review_body, feedback_json, decision, \
                    decision_source, merged_commit_sha, updated_at_ms \
             FROM task_deliveries WHERE task_id = ?1",
            [task_id],
            delivery_from_sql,
        )
        .optional()
        .map_err(Error::from)
}

pub fn save_delivery(connection: &Connection, delivery: &Delivery) -> Result<()> {
    let checks_json = encode("delivery checks", &delivery.checks)?;
    let feedback_json = encode("delivery feedback", &delivery.feedback)?;
    connection.execute(
        "INSERT INTO task_deliveries \
             (task_id, candidate_sha, branch, pr_number, pr_url, head_sha, state, checks_json, \
              review_id, review_state, review_body, feedback_json, decision, decision_source, \
              merged_commit_sha, updated_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16) \
         ON CONFLICT(task_id) DO UPDATE SET \
             candidate_sha = excluded.candidate_sha, \
             branch = excluded.branch, \
             pr_number = excluded.pr_number, \
             pr_url = excluded.pr_url, \
             head_sha = excluded.head_sha, \
             state = excluded.state, \
             checks_json = excluded.checks_json, \
             review_id = excluded.review_id, \
             review_state = excluded.review_state, \
             review_body = excluded.review_body, \
             feedback_json = excluded.feedback_json, \
             decision = excluded.decision, \
             decision_source = excluded.decision_source, \
             merged_commit_sha = excluded.merged_commit_sha, \
             updated_at_ms = excluded.updated_at_ms",
        params![
            delivery.task_id,
            delivery.candidate_sha,
            delivery.branch,
            delivery.pr_number,
            delivery.pr_url,
            delivery.head_sha,
            delivery.state.as_str(),
            checks_json,
            delivery.review_id,
            delivery.review_state.map(ReviewVerdict::as_str),
            delivery.review_body,
            feedback_json,
            delivery.decision.map(DeliveryDecision::as_str),
            delivery.decision_source.map(DecisionSource::as_str),
            delivery.merged_commit_sha,
            delivery.updated_at_ms
        ],
    )?;
    Ok(())
}

/// Complete delivery atomically with terminal Task status and writer release.
pub fn complete_delivery(
    connection: &mut Connection,
    delivery: &Delivery,
    status: TaskStatus,
) -> Result<()> {
    let checks_json = encode("delivery checks", &delivery.checks)?;
    let feedback_json = encode("delivery feedback", &delivery.feedback)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "INSERT INTO task_deliveries \
             (task_id, candidate_sha, branch, pr_number, pr_url, head_sha, state, checks_json, \
              review_id, review_state, review_body, feedback_json, decision, decision_source, \
              merged_commit_sha, updated_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16) \
         ON CONFLICT(task_id) DO UPDATE SET \
             candidate_sha = excluded.candidate_sha, \
             branch = excluded.branch, \
             pr_number = excluded.pr_number, \
             pr_url = excluded.pr_url, \
             head_sha = excluded.head_sha, \
             state = excluded.state, \
             checks_json = excluded.checks_json, \
             review_id = excluded.review_id, \
             review_state = excluded.review_state, \
             review_body = excluded.review_body, \
             feedback_json = excluded.feedback_json, \
             decision = excluded.decision, \
             decision_source = excluded.decision_source, \
             merged_commit_sha = excluded.merged_commit_sha, \
             updated_at_ms = excluded.updated_at_ms",
        params![
            delivery.task_id,
            delivery.candidate_sha,
            delivery.branch,
            delivery.pr_number,
            delivery.pr_url,
            delivery.head_sha,
            delivery.state.as_str(),
            checks_json,
            delivery.review_id,
            delivery.review_state.map(ReviewVerdict::as_str),
            delivery.review_body,
            feedback_json,
            delivery.decision.map(DeliveryDecision::as_str),
            delivery.decision_source.map(DecisionSource::as_str),
            delivery.merged_commit_sha,
            delivery.updated_at_ms
        ],
    )?;
    transaction.execute(
        "UPDATE tasks SET status = ?1 WHERE id = ?2",
        params![status.as_str(), delivery.task_id],
    )?;
    transaction.execute(
        "DELETE FROM repository_leases WHERE task_id = ?1",
        [&delivery.task_id],
    )?;
    transaction.commit()?;
    Ok(())
}

pub fn get_review_decision(
    connection: &Connection,
    task_id: &str,
    candidate_sha: &str,
    review_id: i64,
) -> Result<Option<ReviewDecisionRecord>> {
    connection
        .query_row(
            "SELECT task_id, candidate_sha, review_id, review_state, body, feedback_json, \
                    decision, decision_source, wake_started_at_ms, repair_activation, \
                    created_at_ms, updated_at_ms \
             FROM review_decisions \
             WHERE task_id = ?1 AND candidate_sha = ?2 AND review_id = ?3",
            params![task_id, candidate_sha, review_id],
            review_decision_from_sql,
        )
        .optional()
        .map_err(Error::from)
}

pub fn insert_review_decision(
    connection: &Connection,
    record: &ReviewDecisionRecord,
) -> Result<ReviewDecisionRecord> {
    let feedback_json = encode("review feedback", &record.feedback)?;
    connection.execute(
        "INSERT INTO review_decisions \
             (task_id, candidate_sha, review_id, review_state, body, feedback_json, decision, \
              decision_source, wake_started_at_ms, repair_activation, created_at_ms, updated_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
         ON CONFLICT(task_id, candidate_sha, review_id) DO NOTHING",
        params![
            record.task_id,
            record.candidate_sha,
            record.review_id,
            record.review_state.as_str(),
            record.body,
            feedback_json,
            record.decision.map(DeliveryDecision::as_str),
            record.decision_source.map(DecisionSource::as_str),
            record.wake_started_at_ms,
            record.repair_activation,
            record.created_at_ms,
            record.updated_at_ms
        ],
    )?;
    get_review_decision(
        connection,
        &record.task_id,
        &record.candidate_sha,
        record.review_id,
    )?
    .ok_or_else(|| {
        Error::CorruptState(format!(
            "review decision {} for task {} disappeared after insert",
            record.review_id, record.task_id
        ))
    })
}

/// Return whether this call recorded the first wake attempt.
pub fn mark_review_wake(
    connection: &Connection,
    task_id: &str,
    candidate_sha: &str,
    review_id: i64,
) -> Result<bool> {
    let updated = connection.execute(
        "UPDATE review_decisions SET wake_started_at_ms = COALESCE(wake_started_at_ms, ?1), \
             updated_at_ms = ?1 \
         WHERE task_id = ?2 AND candidate_sha = ?3 AND review_id = ?4 \
           AND wake_started_at_ms IS NULL",
        params![now_ms()?, task_id, candidate_sha, review_id],
    )?;
    Ok(updated == 1)
}

/// Return the current decision after setting it if no decision exists.
pub fn set_review_decision(
    connection: &Connection,
    task_id: &str,
    candidate_sha: &str,
    review_id: i64,
    decision: DeliveryDecision,
    source: DecisionSource,
) -> Result<ReviewDecisionRecord> {
    connection.execute(
        "UPDATE review_decisions SET decision = ?1, decision_source = ?2, updated_at_ms = ?3 \
         WHERE task_id = ?4 AND candidate_sha = ?5 AND review_id = ?6 AND decision IS NULL",
        params![
            decision.as_str(),
            source.as_str(),
            now_ms()?,
            task_id,
            candidate_sha,
            review_id
        ],
    )?;
    get_review_decision(connection, task_id, candidate_sha, review_id)?.ok_or_else(|| {
        Error::ReviewDecisionNotFound {
            task_id: task_id.to_owned(),
            candidate_sha: candidate_sha.to_owned(),
            review_id,
        }
    })
}

/// Return whether this call recorded the repair activation.
pub fn set_repair_activation(
    connection: &Connection,
    task_id: &str,
    candidate_sha: &str,
    review_id: i64,
    activation: i64,
) -> Result<bool> {
    let updated = connection.execute(
        "UPDATE review_decisions SET repair_activation = COALESCE(repair_activation, ?1), \
             updated_at_ms = ?2 \
         WHERE task_id = ?3 AND candidate_sha = ?4 AND review_id = ?5 \
           AND repair_activation IS NULL",
        params![activation, now_ms()?, task_id, candidate_sha, review_id],
    )?;
    Ok(updated == 1)
}

fn encode<T: serde::Serialize>(action: &'static str, value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|source| Error::Json {
        action,
        path: "<memory>".into(),
        source,
    })
}

fn delivery_from_sql(row: &rusqlite::Row<'_>) -> rusqlite::Result<Delivery> {
    let state: String = row.get(6)?;
    let state = DeliveryState::parse(&state).ok_or_else(|| conversion("delivery state", &state))?;
    let checks_json: String = row.get(7)?;
    let checks = serde_json::from_str(&checks_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            checks_json.len(),
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })?;
    let review_state: Option<String> = row.get(9)?;
    let review_state = review_state
        .as_deref()
        .map(|value| ReviewVerdict::parse(value).ok_or_else(|| conversion("review state", value)))
        .transpose()?;
    let feedback_json: String = row.get(11)?;
    let feedback = serde_json::from_str(&feedback_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            feedback_json.len(),
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })?;
    let decision: Option<String> = row.get(12)?;
    let decision = decision
        .as_deref()
        .map(|value| {
            DeliveryDecision::parse(value).ok_or_else(|| conversion("delivery decision", value))
        })
        .transpose()?;
    let decision_source: Option<String> = row.get(13)?;
    let decision_source = decision_source
        .as_deref()
        .map(|value| {
            DecisionSource::parse(value).ok_or_else(|| conversion("decision source", value))
        })
        .transpose()?;
    Ok(Delivery {
        task_id: row.get(0)?,
        candidate_sha: row.get(1)?,
        branch: row.get(2)?,
        pr_number: row.get(3)?,
        pr_url: row.get(4)?,
        head_sha: row.get(5)?,
        state,
        checks,
        review_id: row.get(8)?,
        review_state,
        review_body: row.get(10)?,
        feedback,
        decision,
        decision_source,
        merged_commit_sha: row.get(14)?,
        updated_at_ms: row.get(15)?,
    })
}

fn review_decision_from_sql(row: &rusqlite::Row<'_>) -> rusqlite::Result<ReviewDecisionRecord> {
    let review_state: String = row.get(3)?;
    let review_state = ReviewVerdict::parse(&review_state)
        .ok_or_else(|| conversion("review state", &review_state))?;
    let feedback_json: String = row.get(5)?;
    let feedback = serde_json::from_str::<Vec<InlineComment>>(&feedback_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            feedback_json.len(),
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })?;
    let decision: Option<String> = row.get(6)?;
    let decision = decision
        .as_deref()
        .map(|value| {
            DeliveryDecision::parse(value).ok_or_else(|| conversion("delivery decision", value))
        })
        .transpose()?;
    let decision_source: Option<String> = row.get(7)?;
    let decision_source = decision_source
        .as_deref()
        .map(|value| {
            DecisionSource::parse(value).ok_or_else(|| conversion("decision source", value))
        })
        .transpose()?;
    Ok(ReviewDecisionRecord {
        task_id: row.get(0)?,
        candidate_sha: row.get(1)?,
        review_id: row.get(2)?,
        review_state,
        body: row.get(4)?,
        feedback,
        decision,
        decision_source,
        wake_started_at_ms: row.get(8)?,
        repair_activation: row.get(9)?,
        created_at_ms: row.get(10)?,
        updated_at_ms: row.get(11)?,
    })
}

fn conversion(field: &'static str, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        value.len(),
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unknown {field} {value}"),
        )),
    )
}

fn activation_from_sql(row: &rusqlite::Row<'_>) -> rusqlite::Result<Activation> {
    let purpose: String = row.get(5)?;
    let purpose = ActivationPurpose::parse(&purpose).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            purpose.len(),
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown activation purpose {purpose}"),
            )),
        )
    })?;
    let status: String = row.get(7)?;
    let status = ActivationStatus::parse(&status).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            status.len(),
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown activation status {status}"),
            )),
        )
    })?;
    Ok(Activation {
        task_id: row.get(0)?,
        number: row.get(1)?,
        terminal: row.get(2)?,
        worktree: row.get(3)?,
        base_sha: row.get(4)?,
        purpose,
        review_id: row.get(6)?,
        status,
        candidate_sha: row.get(8)?,
        error: row.get(9)?,
        started_at_ms: row.get(10)?,
        finished_at_ms: row.get(11)?,
    })
}

fn check_from_sql(row: &rusqlite::Row<'_>) -> rusqlite::Result<CheckResult> {
    let kind: String = row.get(3)?;
    let kind = CheckKind::parse(&kind).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            kind.len(),
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown check kind {kind}"),
            )),
        )
    })?;
    let status: String = row.get(6)?;
    let status = CheckStatus::parse(&status).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            status.len(),
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown check status {status}"),
            )),
        )
    })?;
    Ok(CheckResult {
        task_id: row.get(0)?,
        activation: row.get(1)?,
        candidate_sha: row.get(2)?,
        kind,
        name: row.get(4)?,
        command: row.get(5)?,
        status,
        exit_code: row.get(7)?,
        stdout: row.get(8)?,
        stderr: row.get(9)?,
        duration_ms: row.get(10)?,
        created_at_ms: row.get(11)?,
    })
}

fn repository_view_from_sql(row: &rusqlite::Row<'_>) -> rusqlite::Result<RepositoryView> {
    let project_check_json: Option<String> = row.get(5)?;
    let acceptance_checks_json: String = row.get(6)?;
    let project_check = match project_check_json {
        Some(encoded) => Some(
            serde_json::from_str::<ProjectCheck>(&encoded).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    encoded.len(),
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        ),
        None => None,
    };
    let acceptance_checks = serde_json::from_str::<Vec<AcceptanceCheck>>(&acceptance_checks_json)
        .map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            acceptance_checks_json.len(),
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })?;
    let trusted_reviewers_json: String = row.get(7)?;
    let trusted_reviewers = serde_json::from_str::<Vec<TrustedReviewer>>(&trusted_reviewers_json)
        .map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            trusted_reviewers_json.len(),
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })?;
    let pipeline_checks_json: String = row.get(8)?;
    let pipeline_checks =
        serde_json::from_str::<Vec<String>>(&pipeline_checks_json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                pipeline_checks_json.len(),
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    Ok(RepositoryView {
        repository: Repository {
            id: row.get(0)?,
            path: row.get(1)?,
            owner: row.get(2)?,
            name: row.get(3)?,
            base_branch: row.get(4)?,
            project_check,
            acceptance_checks,
            trusted_reviewers,
            pipeline_checks,
            merge_method: row.get(9)?,
            registered_at_ms: row.get(10)?,
        },
        active_task_id: row.get(11)?,
    })
}

#[derive(Debug)]
struct TaskRow {
    id: String,
    repository_id: String,
    base_sha: String,
    contract_json: String,
    status: String,
    admitted_at_ms: i64,
}

impl TaskRow {
    fn into_task(self) -> Result<Task> {
        let contract: TaskContract =
            serde_json::from_str(&self.contract_json).map_err(|source| {
                Error::CorruptState(format!("task {} contract: {source}", self.id))
            })?;
        if contract.id != self.id
            || contract.repository_id != self.repository_id
            || contract.base_sha != self.base_sha
        {
            return Err(Error::CorruptState(format!(
                "task {} contract does not match its stored identity",
                self.id
            )));
        }
        let status = TaskStatus::parse(&self.status).ok_or_else(|| {
            Error::CorruptState(format!(
                "task {} has unknown status {}",
                self.id, self.status
            ))
        })?;
        Ok(Task {
            id: contract.id,
            repository_id: contract.repository_id,
            base_sha: contract.base_sha,
            instructions: contract.instructions,
            acceptance: contract.acceptance,
            non_goals: contract.non_goals,
            merge_authorized: contract.authorization.merge,
            status,
            admitted_at_ms: self.admitted_at_ms,
        })
    }
}

fn task_row_from_sql(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRow> {
    Ok(TaskRow {
        id: row.get(0)?,
        repository_id: row.get(1)?,
        base_sha: row.get(2)?,
        contract_json: row.get(3)?,
        status: row.get(4)?,
        admitted_at_ms: row.get(5)?,
    })
}

fn task_row_by_id(connection: &Connection, id: &str) -> Result<Option<TaskRow>> {
    connection
        .query_row(
            "SELECT id, repository_id, base_sha, contract_json, status, admitted_at_ms \
             FROM tasks WHERE id = ?1",
            [id],
            task_row_from_sql,
        )
        .optional()
        .map_err(Error::from)
}
