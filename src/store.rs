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
    AcceptanceCheck, Activation, ActivationStatus, CheckKind, CheckResult, CheckStatus, Lease,
    ProjectCheck, RegistrationInput, Repository, RepositoryView, Task, TaskContract, TaskStatus,
    TaskView,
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

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(existing) = repository_by_id(&transaction, &input.id)? {
        let same_identity = existing.repository.path == canonical
            && existing.repository.owner == input.owner
            && existing.repository.name == input.name
            && existing.repository.base_branch == input.base_branch;
        let same_checks = existing.repository.project_check == input.project_check
            && existing.repository.acceptance_checks == input.acceptance_checks;
        if same_identity && same_checks {
            transaction.commit()?;
            return Ok(RegistrationOutcome {
                repository: existing,
                created: false,
            });
        }
        let previously_unconfigured = existing.repository.project_check.is_none()
            && existing.repository.acceptance_checks.is_empty();
        if same_identity && previously_unconfigured && input.project_check.is_some() {
            transaction.execute(
                "UPDATE repositories SET project_check_json = ?1, acceptance_checks_json = ?2 \
                 WHERE id = ?3",
                params![&project_check_json, &acceptance_checks_json, input.id],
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
             (id, path, owner, name, base_branch, project_check_json, acceptance_checks_json, registered_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            input.id,
            canonical,
            input.owner,
            input.name,
            input.base_branch,
            &project_check_json,
            &acceptance_checks_json,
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
        if existing.contract_json == contract_json {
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
                r.acceptance_checks_json, r.registered_at_ms, \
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
                r.acceptance_checks_json, r.registered_at_ms, \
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
    Ok(TaskView {
        task,
        lease,
        activation,
        checks,
    })
}

pub fn begin_activation<F>(
    connection: &mut Connection,
    task_id: &str,
    make_paths: F,
) -> Result<Activation>
where
    F: FnOnce(&Task, i64) -> (String, String),
{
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
    if let Some(activation) = latest_activation(&transaction, task_id)? {
        if matches!(
            activation.status,
            ActivationStatus::Preparing | ActivationStatus::Running | ActivationStatus::Checking
        ) {
            return Err(Error::ActivationRunning(task_id.to_owned()));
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
             (task_id, activation, terminal, worktree, base_sha, status, started_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            task_id,
            next,
            terminal,
            worktree,
            task.base_sha,
            ActivationStatus::Preparing.as_str(),
            started_at_ms
        ],
    )?;
    transaction.execute(
        "UPDATE tasks SET status = ?1 WHERE id = ?2",
        params![TaskStatus::Admitted.as_str(), task_id],
    )?;
    transaction.commit()?;
    Ok(Activation {
        task_id: task_id.to_owned(),
        number: next,
        terminal,
        worktree,
        base_sha: task.base_sha,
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
            "SELECT task_id, activation, terminal, worktree, base_sha, status, candidate_sha, \
                    error, started_at_ms, finished_at_ms \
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
            "SELECT task_id, activation, terminal, worktree, base_sha, status, candidate_sha, \
                    error, started_at_ms, finished_at_ms \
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

fn activation_from_sql(row: &rusqlite::Row<'_>) -> rusqlite::Result<Activation> {
    let status: String = row.get(5)?;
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
        status,
        candidate_sha: row.get(6)?,
        error: row.get(7)?,
        started_at_ms: row.get(8)?,
        finished_at_ms: row.get(9)?,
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
    Ok(RepositoryView {
        repository: Repository {
            id: row.get(0)?,
            path: row.get(1)?,
            owner: row.get(2)?,
            name: row.get(3)?,
            base_branch: row.get(4)?,
            project_check,
            acceptance_checks,
            registered_at_ms: row.get(7)?,
        },
        active_task_id: row.get(8)?,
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
