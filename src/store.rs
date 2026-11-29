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
    Lease, RegistrationInput, Repository, RepositoryView, Task, TaskContract, TaskStatus, TaskView,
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

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(existing) = repository_by_id(&transaction, &input.id)? {
        let same = existing.repository.path == canonical
            && existing.repository.owner == input.owner
            && existing.repository.name == input.name
            && existing.repository.base_branch == input.base_branch;
        if same {
            transaction.commit()?;
            return Ok(RegistrationOutcome {
                repository: existing,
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
        "INSERT INTO repositories (id, path, owner, name, base_branch, registered_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            input.id,
            canonical,
            input.owner,
            input.name,
            input.base_branch,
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
        "SELECT r.id, r.path, r.owner, r.name, r.base_branch, r.registered_at_ms, \
                (SELECT l.task_id FROM repository_leases l WHERE l.repository_id = r.id) \
         FROM repositories r ORDER BY r.id",
    )?;
    let rows = statement.query_map([], repository_view_from_sql)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Error::from)
}

pub fn get_repository(connection: &Connection, id: &str) -> Result<Option<RepositoryView>> {
    let mut statement = connection.prepare(
        "SELECT r.id, r.path, r.owner, r.name, r.base_branch, r.registered_at_ms, \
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
    Ok(TaskView { task, lease })
}

fn repository_view_from_sql(row: &rusqlite::Row<'_>) -> rusqlite::Result<RepositoryView> {
    Ok(RepositoryView {
        repository: Repository {
            id: row.get(0)?,
            path: row.get(1)?,
            owner: row.get(2)?,
            name: row.get(3)?,
            base_branch: row.get(4)?,
            registered_at_ms: row.get(5)?,
        },
        active_task_id: row.get(6)?,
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
