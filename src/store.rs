//! Repository configuration, Task admission, and durable activation evidence.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

pub const DATABASE_FILE: &str = "usine-v3.sqlite";
pub const ADMITTED: &str = "admitted";
pub const CANCELLED: &str = "cancelled";
pub const RUNNING: &str = "running";
pub const CHECKING: &str = "checking";
pub const CHECKED: &str = "checked";
pub const FAILED: &str = "failed";
pub const INTERRUPTED: &str = "interrupted";
const BASE_SHA_LENGTH: usize = 40;

const SCHEMA: &str = r#"
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS repositories (
    id         INTEGER PRIMARY KEY,
    common_dir TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS repository_configs (
    repository_id INTEGER PRIMARY KEY REFERENCES repositories(id),
    config        TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tasks (
    id            INTEGER PRIMARY KEY,
    repository_id INTEGER NOT NULL REFERENCES repositories(id),
    base_sha      TEXT NOT NULL,
    acceptance    TEXT NOT NULL,
    status        TEXT NOT NULL CHECK (status IN ('admitted', 'cancelled')),
    error         TEXT
);

CREATE TABLE IF NOT EXISTS activations (
    id            INTEGER PRIMARY KEY,
    task_id       INTEGER NOT NULL REFERENCES tasks(id),
    status        TEXT NOT NULL,
    vm_name       TEXT,
    candidate_sha TEXT,
    config        TEXT NOT NULL,
    checks        TEXT NOT NULL DEFAULT '[]',
    error         TEXT
);
"#;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct SandboxConfig {
    pub image: String,
    pub max_duration: String,
    pub project_check: String,
    #[serde(default)]
    pub acceptance_checks: Vec<String>,
    /// Optional microsandbox network configuration file for the implementer.
    /// Without it the implementer has no network.
    #[serde(default)]
    pub network_config: Option<String>,
    /// Optional microsandbox secret-name map for the implementer.
    #[serde(default)]
    pub secret_config: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Repository {
    pub id: i64,
    pub common_dir: String,
    pub config: Option<SandboxConfig>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct CheckResult {
    pub name: String,
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub output: String,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Activation {
    pub id: i64,
    pub status: String,
    pub vm_name: Option<String>,
    pub candidate_sha: Option<String>,
    pub checks: Vec<CheckResult>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Task {
    pub id: i64,
    pub repository_id: i64,
    pub base_sha: String,
    pub acceptance: Vec<String>,
    pub status: String,
    pub error: Option<String>,
    pub activation: Option<Activation>,
}

/// Open the fixed Rust database after the daemon owns the state directory.
pub fn open(state_dir: &Path) -> Result<Connection> {
    let path = state_dir.join(DATABASE_FILE);
    let connection = Connection::open(&path)
        .map_err(|error| Error::internal(format!("cannot open {}: {error}", path.display())))?;
    connection.execute_batch(SCHEMA).map_err(|error| {
        Error::internal(format!("cannot initialize {}: {error}", path.display()))
    })?;
    ensure_error_column(&connection)?;
    Ok(connection)
}

/// Add the task-level pre-flight outcome column to a T1 database.
fn ensure_error_column(connection: &Connection) -> Result<()> {
    let mut statement = connection.prepare("PRAGMA table_info(tasks)")?;
    let mut present = false;
    for column in statement.query_map([], |row| row.get::<_, String>(1))? {
        if column? == "error" {
            present = true;
        }
    }
    drop(statement);
    if !present {
        connection.execute("ALTER TABLE tasks ADD COLUMN error TEXT", [])?;
    }
    Ok(())
}

/// Register a repository by its canonical Git common directory.
pub fn register_repository(connection: &Connection, common: &Path) -> Result<Repository> {
    let common_dir = common
        .to_str()
        .ok_or_else(|| Error::invalid("repository common directory is not UTF-8"))?;
    connection.execute(
        "INSERT INTO repositories (common_dir) VALUES (?1) \
         ON CONFLICT(common_dir) DO NOTHING",
        [common_dir],
    )?;
    let id: i64 = connection.query_row(
        "SELECT id FROM repositories WHERE common_dir = ?1",
        [common_dir],
        |row| row.get(0),
    )?;
    get_repository(connection, id)
}

pub fn get_repository(connection: &Connection, id: i64) -> Result<Repository> {
    connection
        .query_row(
            "SELECT r.id, r.common_dir, c.config \
             FROM repositories r \
             LEFT JOIN repository_configs c ON c.repository_id = r.id \
             WHERE r.id = ?1",
            [id],
            |row| {
                let config = row
                    .get::<_, Option<String>>(2)?
                    .map(|text| serde_json::from_str(&text))
                    .transpose()
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
                Ok(Repository {
                    id: row.get(0)?,
                    common_dir: row.get(1)?,
                    config,
                })
            },
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("repository {id} does not exist")))
}

/// Replace the sandbox and check settings used by future activations.
pub fn configure_repository(
    connection: &Connection,
    id: i64,
    mut config: SandboxConfig,
) -> Result<Repository> {
    get_repository(connection, id)?;
    config.image = config.image.trim().to_owned();
    config.max_duration = config.max_duration.trim().to_owned();
    config.project_check = config.project_check.trim().to_owned();
    config.acceptance_checks = config
        .acceptance_checks
        .into_iter()
        .map(|item| item.trim().to_owned())
        .collect();
    config.network_config = optional_path(config.network_config, "network config")?;
    config.secret_config = optional_path(config.secret_config, "secret config")?;
    if config.image.is_empty() {
        return Err(Error::invalid("sandbox image must not be empty"));
    }
    if config.max_duration.is_empty() {
        return Err(Error::invalid("max duration must not be empty"));
    }
    if config.project_check.is_empty() {
        return Err(Error::invalid("project check must not be empty"));
    }
    if config.acceptance_checks.iter().any(String::is_empty) {
        return Err(Error::invalid("acceptance checks must not be empty"));
    }
    connection.execute(
        "INSERT INTO repository_configs (repository_id, config) VALUES (?1, ?2) \
         ON CONFLICT(repository_id) DO UPDATE SET config = excluded.config",
        params![id, serde_json::to_string(&config)?],
    )?;
    get_repository(connection, id)
}

fn optional_path(value: Option<String>, name: &str) -> Result<Option<String>> {
    match value {
        Some(value) => {
            let value = value.trim().to_owned();
            if value.is_empty() {
                Err(Error::invalid(format!("{name} must not be empty")))
            } else {
                Ok(Some(value))
            }
        }
        None => Ok(None),
    }
}

pub fn repository_config(connection: &Connection, id: i64) -> Result<Option<SandboxConfig>> {
    connection
        .query_row(
            "SELECT config FROM repository_configs WHERE repository_id = ?1",
            [id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|text| serde_json::from_str(&text).map_err(Error::from))
        .transpose()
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
    connection
        .query_row(
            "SELECT t.id, t.repository_id, t.base_sha, t.acceptance, t.status, t.error, \
                    a.id, a.status, a.vm_name, a.candidate_sha, a.checks, a.error \
             FROM tasks t \
             LEFT JOIN activations a ON a.id = \
                 (SELECT MAX(id) FROM activations WHERE task_id = t.id) \
             WHERE t.id = ?1",
            [id],
            task,
        )
        .optional()?
        .ok_or_else(|| Error::not_found(format!("task {id} does not exist")))
}

fn task(row: &Row<'_>) -> rusqlite::Result<Task> {
    let stored_status: String = row.get(4)?;
    let error: Option<String> = row.get(5)?;
    let activation = match row.get::<_, Option<i64>>(6)? {
        Some(id) => Some(Activation {
            id,
            status: row.get(7)?,
            vm_name: row.get(8)?,
            candidate_sha: row.get(9)?,
            checks: serde_json::from_str(&row.get::<_, String>(10)?).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    10,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
            error: row.get(11)?,
        }),
        None => None,
    };
    let status = if stored_status == CANCELLED {
        CANCELLED.to_owned()
    } else if let Some(activation) = &activation {
        activation.status.clone()
    } else if error.is_some() {
        FAILED.to_owned()
    } else {
        stored_status
    };
    Ok(Task {
        id: row.get(0)?,
        repository_id: row.get(1)?,
        base_sha: row.get(2)?,
        acceptance: serde_json::from_str(&row.get::<_, String>(3)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                3,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        status,
        error,
        activation,
    })
}

/// The next admitted Task for a repository that has never had an activation.
pub fn pending_task(connection: &Connection, repository_id: i64) -> Result<Option<Task>> {
    let id = connection
        .query_row(
            "SELECT t.id FROM tasks t \
             WHERE t.repository_id = ?1 AND t.status = ?2 AND t.error IS NULL \
               AND NOT EXISTS (SELECT 1 FROM activations a WHERE a.task_id = t.id) \
             ORDER BY t.id LIMIT 1",
            params![repository_id, ADMITTED],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    id.map(|id| get_task(connection, id)).transpose()
}

/// Insert the one durable activation record for an admitted Task.
pub fn start_activation(
    connection: &mut Connection,
    task_id: i64,
    config: &SandboxConfig,
) -> Result<Option<Activation>> {
    let transaction = connection.transaction()?;
    let eligible: Option<i64> = transaction
        .query_row(
            "SELECT id FROM tasks \
             WHERE id = ?1 AND status = ?2 AND error IS NULL \
               AND NOT EXISTS (SELECT 1 FROM activations WHERE task_id = ?1)",
            params![task_id, ADMITTED],
            |row| row.get(0),
        )
        .optional()?;
    let Some(_) = eligible else {
        transaction.commit()?;
        return Ok(None);
    };
    transaction.execute(
        "INSERT INTO activations (task_id, status, config) VALUES (?1, ?2, ?3)",
        params![task_id, RUNNING, serde_json::to_string(config)?],
    )?;
    let id = transaction.last_insert_rowid();
    transaction.commit()?;
    activation(connection, id).map(Some)
}

/// Persist a pre-flight failure without creating an activation or VM.
pub fn fail_task(connection: &Connection, task_id: i64, message: &str) -> Result<()> {
    connection.execute(
        "UPDATE tasks SET error = ?1 WHERE id = ?2 AND status = ?3",
        params![message, task_id, ADMITTED],
    )?;
    Ok(())
}

pub fn set_vm(connection: &Connection, activation_id: i64, vm_name: &str) -> Result<()> {
    connection.execute(
        "UPDATE activations SET vm_name = ?1 WHERE id = ?2",
        params![vm_name, activation_id],
    )?;
    Ok(())
}

pub fn clear_vm(connection: &Connection, activation_id: i64) -> Result<()> {
    connection.execute(
        "UPDATE activations SET vm_name = NULL WHERE id = ?1",
        [activation_id],
    )?;
    Ok(())
}

pub fn mark_checking(
    connection: &Connection,
    activation_id: i64,
    candidate_sha: &str,
) -> Result<()> {
    connection.execute(
        "UPDATE activations SET status = ?1, candidate_sha = ?2 WHERE id = ?3",
        params![CHECKING, candidate_sha, activation_id],
    )?;
    Ok(())
}

pub fn finish_activation(
    connection: &mut Connection,
    activation_id: i64,
    task_id: i64,
    status: &str,
    checks: &[CheckResult],
    error: Option<&str>,
) -> Result<Activation> {
    let transaction = connection.transaction()?;
    let stored_status: String =
        transaction.query_row("SELECT status FROM tasks WHERE id = ?1", [task_id], |row| {
            row.get(0)
        })?;
    let status = if stored_status == CANCELLED {
        CANCELLED
    } else {
        status
    };
    transaction.execute(
        "UPDATE activations SET status = ?1, checks = ?2, error = ?3 WHERE id = ?4",
        params![status, serde_json::to_string(checks)?, error, activation_id],
    )?;
    transaction.commit()?;
    activation(connection, activation_id)
}

pub fn cancel_task(connection: &Connection, id: i64) -> Result<Task> {
    let task = get_task(connection, id)?;
    match task.status.as_str() {
        CANCELLED => Err(Error::conflict(format!("task {id} is already cancelled"))),
        ADMITTED | RUNNING | CHECKING => {
            connection.execute(
                "UPDATE tasks SET status = ?1 WHERE id = ?2",
                params![CANCELLED, id],
            )?;
            get_task(connection, id)
        }
        other => Err(Error::conflict(format!(
            "task {id} is {other} and is no longer active"
        ))),
    }
}

pub fn active_activation(connection: &Connection, task_id: i64) -> Result<Option<Activation>> {
    let id = connection
        .query_row(
            "SELECT id FROM activations WHERE task_id = ?1 AND status IN (?2, ?3) \
             ORDER BY id DESC LIMIT 1",
            params![task_id, RUNNING, CHECKING],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    id.map(|id| activation(connection, id)).transpose()
}

pub fn activation(connection: &Connection, id: i64) -> Result<Activation> {
    connection
        .query_row(
            "SELECT id, status, vm_name, candidate_sha, checks, error \
             FROM activations WHERE id = ?1",
            [id],
            |row| {
                Ok(Activation {
                    id: row.get(0)?,
                    status: row.get(1)?,
                    vm_name: row.get(2)?,
                    candidate_sha: row.get(3)?,
                    checks: serde_json::from_str(&row.get::<_, String>(4)?).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            4,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    error: row.get(5)?,
                })
            },
        )
        .map_err(Error::from)
}

/// Mark every activation that was still executing as interrupted on restart.
pub fn interrupt_active(connection: &Connection) -> Result<()> {
    connection.execute(
        "UPDATE activations SET status = ?1 WHERE status IN (?2, ?3)",
        params![INTERRUPTED, RUNNING, CHECKING],
    )?;
    Ok(())
}

/// Exact VM names still recorded on durable activations.
pub fn recorded_vms(connection: &Connection) -> Result<Vec<(i64, String)>> {
    let mut statement =
        connection.prepare("SELECT id, vm_name FROM activations WHERE vm_name IS NOT NULL")?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// A recorded VM that must be reconciled before this repository runs again.
pub fn outstanding_vm(connection: &Connection, repository_id: i64) -> Result<Option<String>> {
    connection
        .query_row(
            "SELECT a.vm_name FROM activations a \
             JOIN tasks t ON t.id = a.task_id \
             WHERE t.repository_id = ?1 AND a.vm_name IS NOT NULL \
             ORDER BY a.id LIMIT 1",
            [repository_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(Error::from)
}

pub fn pending_repository_ids(connection: &Connection) -> Result<Vec<i64>> {
    let mut statement = connection.prepare(
        "SELECT DISTINCT t.repository_id FROM tasks t \
         WHERE t.status = ?1 AND t.error IS NULL \
           AND NOT EXISTS (SELECT 1 FROM activations a WHERE a.task_id = t.id) \
         ORDER BY t.repository_id",
    )?;
    let rows = statement.query_map([ADMITTED], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn connection() -> Connection {
        let connection = Connection::open_in_memory().expect("in-memory database");
        connection.execute_batch(SCHEMA).expect("schema");
        connection
    }

    fn repository(connection: &Connection) {
        connection
            .execute(
                "INSERT INTO repositories (id, common_dir) VALUES (1, '/repo')",
                [],
            )
            .expect("repository");
    }

    fn task(connection: &Connection, id: i64, base: &str) {
        connection
            .execute(
                "INSERT INTO tasks (id, repository_id, base_sha, acceptance, status) \
                 VALUES (?1, 1, ?2, '[]', ?3)",
                params![id, base, ADMITTED],
            )
            .expect("task");
    }

    #[test]
    fn activation_keeps_the_configuration_used_at_start() {
        let mut connection = connection();
        repository(&connection);
        task(&connection, 1, &"0".repeat(40));
        let config = SandboxConfig {
            image: "image:one".to_owned(),
            max_duration: "1h".to_owned(),
            project_check: "cargo test".to_owned(),
            acceptance_checks: vec![],
            network_config: None,
            secret_config: None,
        };
        let activation = start_activation(&mut connection, 1, &config).expect("start activation");
        assert!(activation.is_some());
        let duplicate = start_activation(&mut connection, 1, &config).expect("duplicate");
        assert!(duplicate.is_none(), "a task is activated only once");
        let snapshot: String = connection
            .query_row(
                "SELECT config FROM activations WHERE task_id = 1",
                [],
                |row| row.get(0),
            )
            .expect("config snapshot");
        assert_eq!(
            serde_json::from_str::<SandboxConfig>(&snapshot).expect("snapshot"),
            config
        );
    }

    #[test]
    fn preflight_failure_has_no_activation_and_is_not_pending() {
        let connection = connection();
        repository(&connection);
        task(&connection, 1, &"0".repeat(40));
        fail_task(&connection, 1, "base is missing").expect("fail task");
        let stored = get_task(&connection, 1).expect("task");
        assert_eq!(stored.status, FAILED);
        assert_eq!(stored.error.as_deref(), Some("base is missing"));
        assert!(stored.activation.is_none());
        assert!(
            pending_task(&connection, 1)
                .expect("pending task")
                .is_none()
        );
    }

    #[test]
    fn keeps_t1_rows_when_t2_tables_are_added() {
        let connection = Connection::open_in_memory().expect("in-memory database");
        connection
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE repositories (id INTEGER PRIMARY KEY, common_dir TEXT NOT NULL UNIQUE);
                 CREATE TABLE tasks (
                     id INTEGER PRIMARY KEY,
                     repository_id INTEGER NOT NULL REFERENCES repositories(id),
                     base_sha TEXT NOT NULL,
                     acceptance TEXT NOT NULL,
                     status TEXT NOT NULL CHECK (status IN ('admitted', 'cancelled'))
                 );",
            )
            .expect("T1 schema");
        repository(&connection);
        task(&connection, 1, &"1".repeat(40));
        connection.execute_batch(SCHEMA).expect("T2 schema");
        ensure_error_column(&connection).expect("T2 task migration");

        let stored = get_task(&connection, 1).expect("preserved task");
        assert_eq!(stored.status, ADMITTED);
        assert_eq!(stored.acceptance, Vec::<String>::new());
        assert_eq!(
            get_repository(&connection, 1)
                .expect("preserved repository")
                .id,
            1
        );
    }

    #[test]
    fn task_status_follows_its_latest_activation() {
        let connection = connection();
        repository(&connection);
        task(&connection, 1, &"0".repeat(40));
        connection
            .execute(
                "INSERT INTO activations (task_id, status, config) \
                 VALUES (1, 'checked', '{}')",
                [],
            )
            .expect("activation");
        assert_eq!(get_task(&connection, 1).expect("task").status, CHECKED);
    }
}
