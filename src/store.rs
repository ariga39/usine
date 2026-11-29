use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use crate::error::{Error, Result};
use crate::git;
use crate::model::{RepositoryRecord, RepositoryRegistration, TaskContract, TaskRecord};
use crate::{DATABASE_FILE_NAME, LEGACY_DATABASE_FILE_NAME};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS repositories (
    id TEXT PRIMARY KEY NOT NULL,
    path TEXT NOT NULL,
    writer_identity TEXT NOT NULL,
    owner TEXT,
    name TEXT,
    base_branch TEXT
);

CREATE TABLE IF NOT EXISTS tasks (
    id TEXT PRIMARY KEY NOT NULL,
    repository_id TEXT NOT NULL REFERENCES repositories(id),
    base_sha TEXT NOT NULL,
    instructions TEXT NOT NULL,
    acceptance TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS writer_leases (
    writer_identity TEXT PRIMARY KEY NOT NULL,
    repository_id TEXT NOT NULL REFERENCES repositories(id),
    task_id TEXT NOT NULL UNIQUE REFERENCES tasks(id)
);
"#;

pub struct Store {
    connection: Connection,
}

impl Store {
    pub fn open(state_directory: &Path) -> Result<Self> {
        fs::create_dir_all(state_directory)?;
        let database_path = state_directory.join(DATABASE_FILE_NAME);
        let legacy_path = state_directory.join(LEGACY_DATABASE_FILE_NAME);
        if aliases_legacy_database(&database_path, &legacy_path)? {
            return Err(Error::Validation(format!(
                "state database '{}' is the same file as the legacy TypeScript database '{}'; remove the alias and use a separate state directory",
                database_path.display(),
                legacy_path.display(),
            )));
        }
        let connection = Connection::open(database_path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(SCHEMA)?;
        Ok(Self { connection })
    }

    pub fn register_repository(
        &mut self,
        registration: &RepositoryRegistration,
    ) -> Result<RepositoryRecord> {
        registration.validate()?;
        let inspected = git::inspect(&registration.path)?;
        let record = RepositoryRecord {
            id: registration.id.clone(),
            path: inspected.path,
            writer_identity: inspected.writer_identity,
            owner: registration.owner.clone(),
            name: registration.name.clone(),
            base_branch: registration.base_branch.clone(),
        };
        if let Some(existing) = self.find_repository(&registration.id)? {
            if existing == record {
                return Ok(existing);
            }
            return Err(Error::Conflict(format!(
                "repository '{}' is already registered with different facts",
                registration.id
            )));
        }
        self.connection.execute(
            "INSERT INTO repositories (id, path, writer_identity, owner, name, base_branch)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                record.id,
                record.path,
                record.writer_identity,
                record.owner,
                record.name,
                record.base_branch,
            ],
        )?;
        Ok(record)
    }

    pub fn repository(&self, id: &str) -> Result<RepositoryRecord> {
        self.find_repository(id)?.ok_or_else(|| Error::NotFound {
            kind: "repository",
            id: id.to_owned(),
        })
    }

    pub fn admit_task(&mut self, contract: &TaskContract) -> Result<TaskRecord> {
        contract.validate()?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let writer_identity = transaction
            .query_row(
                "SELECT writer_identity FROM repositories WHERE id = ?1",
                [&contract.repository_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or_else(|| Error::NotFound {
                kind: "repository",
                id: contract.repository_id.clone(),
            })?;
        let duplicate = transaction
            .query_row(
                "SELECT id FROM tasks WHERE id = ?1",
                [&contract.id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if duplicate.is_some() {
            return Err(Error::Conflict(format!(
                "task '{}' already exists",
                contract.id
            )));
        }
        let lease = transaction
            .query_row(
                "SELECT task_id, repository_id FROM writer_leases WHERE writer_identity = ?1",
                [&writer_identity],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        if let Some((task_id, repository_id)) = lease {
            return Err(Error::Conflict(format!(
                "repository '{repository_id}' already has active writer task '{task_id}'"
            )));
        }
        let acceptance = serde_json::to_string(&contract.acceptance)?;
        transaction.execute(
            "INSERT INTO tasks (id, repository_id, base_sha, instructions, acceptance)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                contract.id,
                contract.repository_id,
                contract.base_sha,
                contract.instructions,
                acceptance,
            ],
        )?;
        transaction.execute(
            "INSERT INTO writer_leases (writer_identity, repository_id, task_id)
             VALUES (?1, ?2, ?3)",
            params![writer_identity, contract.repository_id, contract.id],
        )?;
        transaction.commit()?;
        Ok(TaskRecord {
            id: contract.id.clone(),
            repository_id: contract.repository_id.clone(),
            base_sha: contract.base_sha.clone(),
            instructions: contract.instructions.clone(),
            acceptance: contract.acceptance.clone(),
        })
    }

    pub fn task(&self, id: &str) -> Result<TaskRecord> {
        let stored = self
            .connection
            .query_row(
                "SELECT id, repository_id, base_sha, instructions, acceptance
                 FROM tasks WHERE id = ?1",
                [id],
                |row| {
                    Ok(StoredTask {
                        id: row.get(0)?,
                        repository_id: row.get(1)?,
                        base_sha: row.get(2)?,
                        instructions: row.get(3)?,
                        acceptance: row.get(4)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| Error::NotFound {
                kind: "task",
                id: id.to_owned(),
            })?;
        let acceptance: Vec<String> = serde_json::from_str(&stored.acceptance)?;
        Ok(TaskRecord {
            id: stored.id,
            repository_id: stored.repository_id,
            base_sha: stored.base_sha,
            instructions: stored.instructions,
            acceptance,
        })
    }

    fn find_repository(&self, id: &str) -> Result<Option<RepositoryRecord>> {
        self.connection
            .query_row(
                "SELECT id, path, writer_identity, owner, name, base_branch
                 FROM repositories WHERE id = ?1",
                [id],
                repository_from_row,
            )
            .optional()
            .map_err(Error::from)
    }
}

struct StoredTask {
    id: String,
    repository_id: String,
    base_sha: String,
    instructions: String,
    acceptance: String,
}

fn repository_from_row(row: &Row<'_>) -> rusqlite::Result<RepositoryRecord> {
    Ok(RepositoryRecord {
        id: row.get(0)?,
        path: row.get(1)?,
        writer_identity: row.get(2)?,
        owner: row.get(3)?,
        name: row.get(4)?,
        base_branch: row.get(5)?,
    })
}

fn aliases_legacy_database(database: &Path, legacy: &Path) -> Result<bool> {
    if !path_exists(database)? || !path_exists(legacy)? {
        return Ok(false);
    }
    same_file(database, legacy)
}

fn path_exists(path: &Path) -> Result<bool> {
    match fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
fn same_file(left: &Path, right: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let left = fs::metadata(left)?;
    let right = fs::metadata(right)?;
    Ok(left.dev() == right.dev() && left.ino() == right.ino())
}

#[cfg(not(unix))]
fn same_file(left: &Path, right: &Path) -> Result<bool> {
    Ok(fs::canonicalize(left)? == fs::canonicalize(right)?)
}
