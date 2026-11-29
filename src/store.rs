//! Repository identity, Task contract, and durable facts in the Rust-only database.

use std::path::{Path, PathBuf};
use std::process::Command;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

use crate::error::{Error, Result};

pub const DATABASE_FILE: &str = "usine-v3.sqlite";
const ADMITTED: &str = "admitted";
const CANCELLED: &str = "cancelled";
const BASE_SHA_LENGTH: usize = 40;
const TASK_COLUMNS: &str = "id, repository_id, base_sha, acceptance, status";

const SCHEMA: &str = r#"
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS repositories (
    id         INTEGER PRIMARY KEY,
    common_dir TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS tasks (
    id            INTEGER PRIMARY KEY,
    repository_id INTEGER NOT NULL REFERENCES repositories(id),
    base_sha      TEXT NOT NULL,
    acceptance    TEXT NOT NULL,
    status        TEXT NOT NULL CHECK (status IN ('admitted', 'cancelled'))
);
"#;

#[derive(Serialize)]
pub struct Repository {
    pub id: i64,
    pub common_dir: String,
}

#[derive(Serialize)]
pub struct Task {
    pub id: i64,
    pub repository_id: i64,
    pub base_sha: String,
    pub acceptance: Vec<String>,
    pub status: String,
}

/// Open the fixed Rust database after the daemon owns the state directory.
pub fn open(state_dir: &Path) -> Result<Connection> {
    let path = state_dir.join(DATABASE_FILE);
    let connection = Connection::open(&path)
        .map_err(|error| Error::internal(format!("cannot open {}: {error}", path.display())))?;
    connection.execute_batch(SCHEMA).map_err(|error| {
        Error::internal(format!("cannot initialize {}: {error}", path.display()))
    })?;
    Ok(connection)
}

/// Register a repository by its canonical Git common directory.
pub fn register_repository(connection: &Connection, path: &Path) -> Result<Repository> {
    let path = path.canonicalize().map_err(|error| {
        Error::invalid(format!(
            "repository path {} is not accessible: {error}",
            path.display()
        ))
    })?;
    let output = Command::new("git")
        .arg("-C")
        .arg(&path)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
    if !output.status.success() {
        return Err(Error::invalid(format!(
            "{} is not a Git repository: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let reported = String::from_utf8(output.stdout)
        .map_err(|_| Error::invalid("git returned a common directory that is not UTF-8"))?;
    let reported = PathBuf::from(reported.trim());
    let reported = if reported.is_absolute() {
        reported
    } else {
        path.join(reported)
    };
    let common = reported.canonicalize().map_err(|error| {
        Error::invalid(format!(
            "repository common directory {} is not accessible: {error}",
            reported.display()
        ))
    })?;
    let common_dir = common
        .to_str()
        .ok_or_else(|| Error::invalid("repository common directory is not UTF-8"))?;

    connection.execute(
        "INSERT INTO repositories (common_dir) VALUES (?1) \
         ON CONFLICT(common_dir) DO NOTHING",
        [common_dir],
    )?;
    Ok(connection.query_row(
        "SELECT id, common_dir FROM repositories WHERE common_dir = ?1",
        [common_dir],
        repository,
    )?)
}

pub fn get_repository(connection: &Connection, id: i64) -> Result<Repository> {
    connection
        .query_row(
            "SELECT id, common_dir FROM repositories WHERE id = ?1",
            [id],
            repository,
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("repository {id} does not exist")))
}

fn repository(row: &Row<'_>) -> rusqlite::Result<Repository> {
    Ok(Repository {
        id: row.get(0)?,
        common_dir: row.get(1)?,
    })
}

/// Validate and persist one admitted Task.
pub fn admit_task(
    connection: &Connection,
    repository_id: i64,
    base_sha: &str,
    acceptance: Vec<String>,
) -> Result<Task> {
    let valid = base_sha.len() == BASE_SHA_LENGTH
        && base_sha
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !valid {
        return Err(Error::invalid(format!(
            "base_sha must be exactly {BASE_SHA_LENGTH} lowercase hexadecimal characters"
        )));
    }
    let acceptance = acceptance
        .into_iter()
        .map(|item| item.trim().to_owned())
        .collect::<Vec<_>>();
    if acceptance.iter().any(String::is_empty) {
        return Err(Error::invalid("acceptance items must not be empty"));
    }
    get_repository(connection, repository_id)?;

    connection.execute(
        "INSERT INTO tasks (repository_id, base_sha, acceptance, status) \
         VALUES (?1, ?2, ?3, ?4)",
        params![
            repository_id,
            base_sha,
            serde_json::to_string(&acceptance)?,
            ADMITTED
        ],
    )?;
    get_task(connection, connection.last_insert_rowid())
}

pub fn get_task(connection: &Connection, id: i64) -> Result<Task> {
    let sql = format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?1");
    let stored = connection
        .query_row(&sql, [id], stored_task)
        .optional()?
        .ok_or_else(|| Error::not_found(format!("task {id} does not exist")))?;
    into_task(stored)
}

/// Cancel a queued Task and return its new durable state.
pub fn cancel_task(connection: &Connection, id: i64) -> Result<Task> {
    let task = get_task(connection, id)?;
    if task.status != ADMITTED {
        return Err(Error::conflict(format!("task {id} is already cancelled")));
    }
    connection.execute(
        "UPDATE tasks SET status = ?1 WHERE id = ?2",
        params![CANCELLED, id],
    )?;
    get_task(connection, id)
}

type StoredTask = (i64, i64, String, String, String);

fn stored_task(row: &Row<'_>) -> rusqlite::Result<StoredTask> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

fn into_task((id, repository_id, base_sha, acceptance, status): StoredTask) -> Result<Task> {
    Ok(Task {
        id,
        repository_id,
        base_sha,
        acceptance: serde_json::from_str(&acceptance)?,
        status,
    })
}
