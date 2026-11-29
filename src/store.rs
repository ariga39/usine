use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;

use crate::error::{Error, Result};

/// Usine database file. The legacy TypeScript database is never opened.
pub const DATABASE_FILE: &str = "usine-v3.sqlite";

const ADMITTED: &str = "admitted";
const CANCELLED: &str = "cancelled";
const BASE_SHA_LENGTH: usize = 40;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS repositories (
    id         INTEGER PRIMARY KEY,
    common_dir TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS tasks (
    id            INTEGER PRIMARY KEY,
    repository_id INTEGER NOT NULL REFERENCES repositories(id),
    base_sha      TEXT NOT NULL,
    acceptance    TEXT NOT NULL,
    status        TEXT NOT NULL
);
"#;

#[derive(Debug, Serialize)]
pub struct Repository {
    pub id: i64,
    pub common_dir: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Admitted,
    Cancelled,
}

impl TaskStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => ADMITTED,
            Self::Cancelled => CANCELLED,
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            ADMITTED => Ok(Self::Admitted),
            CANCELLED => Ok(Self::Cancelled),
            other => Err(Error::internal(format!(
                "unsupported task status {other} in the database"
            ))),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Task {
    pub id: i64,
    pub repository_id: i64,
    pub base_sha: String,
    pub acceptance: Vec<String>,
    pub status: TaskStatus,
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
    Ok(connection)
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

fn repository_row(row: &Row<'_>) -> rusqlite::Result<Repository> {
    Ok(Repository {
        id: row.get(0)?,
        common_dir: row.get(1)?,
    })
}

/// Validate and persist one admitted Task.
pub fn admit_task(
    connection: &mut Connection,
    repository_id: i64,
    base_sha: &str,
    acceptance: Vec<String>,
) -> Result<Task> {
    validate_base_sha(base_sha)?;
    let acceptance = normalize_acceptance(acceptance)?;
    let stored_acceptance = serde_json::to_string(&acceptance)?;

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    get_repository(&transaction, repository_id)?;
    transaction.execute(
        "INSERT INTO tasks (repository_id, base_sha, acceptance, status) \
         VALUES (?1, ?2, ?3, ?4)",
        params![
            repository_id,
            base_sha,
            stored_acceptance,
            TaskStatus::Admitted.as_str()
        ],
    )?;
    let task = get_task(&transaction, transaction.last_insert_rowid())?;
    transaction.commit()?;
    Ok(task)
}

fn validate_base_sha(base_sha: &str) -> Result<()> {
    let valid = base_sha.len() == BASE_SHA_LENGTH
        && base_sha
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if valid {
        Ok(())
    } else {
        Err(Error::invalid(format!(
            "base_sha must be exactly {BASE_SHA_LENGTH} lowercase hexadecimal characters"
        )))
    }
}

fn normalize_acceptance(acceptance: Vec<String>) -> Result<Vec<String>> {
    let acceptance = acceptance
        .into_iter()
        .map(|item| item.trim().to_owned())
        .collect::<Vec<_>>();
    if acceptance.iter().any(String::is_empty) {
        return Err(Error::invalid("acceptance items must not be empty"));
    }
    Ok(acceptance)
}

pub fn get_task(connection: &Connection, id: i64) -> Result<Task> {
    let stored = connection
        .query_row(
            "SELECT id, repository_id, base_sha, acceptance, status FROM tasks WHERE id = ?1",
            [id],
            stored_task_row,
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("task {id} does not exist")))?;
    stored.into_task()
}

/// Cancel a queued (admitted) Task and return its new durable state.
pub fn cancel_task(connection: &mut Connection, id: i64) -> Result<Task> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let task = get_task(&transaction, id)?;
    if task.status == TaskStatus::Cancelled {
        return Err(Error::conflict(format!("task {id} is already cancelled")));
    }

    transaction.execute(
        "UPDATE tasks SET status = ?1 WHERE id = ?2",
        params![TaskStatus::Cancelled.as_str(), id],
    )?;
    let task = get_task(&transaction, id)?;
    transaction.commit()?;
    Ok(task)
}

struct StoredTask {
    id: i64,
    repository_id: i64,
    base_sha: String,
    acceptance: String,
    status: String,
}

impl StoredTask {
    fn into_task(self) -> Result<Task> {
        Ok(Task {
            id: self.id,
            repository_id: self.repository_id,
            base_sha: self.base_sha,
            acceptance: serde_json::from_str(&self.acceptance)?,
            status: TaskStatus::parse(&self.status)?,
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
    })
}
