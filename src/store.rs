use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Usine database file. The legacy TypeScript database is never opened.
pub const DATABASE_FILE: &str = "usine-v3.sqlite";

const ADMITTED: &str = "admitted";
const CANCELLED: &str = "cancelled";
const CHECKED: &str = "checked";
const FAILED: &str = "failed";
const RUNNING: &str = "running";
const SUCCEEDED: &str = "succeeded";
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
    status        TEXT NOT NULL,
    candidate_sha TEXT
);

CREATE TABLE IF NOT EXISTS repository_configurations (
    repository_id          INTEGER PRIMARY KEY REFERENCES repositories(id),
    image                  TEXT NOT NULL,
    max_duration_seconds   INTEGER NOT NULL,
    project_check          TEXT NOT NULL,
    acceptance_checks      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS code_jobs (
    id             INTEGER PRIMARY KEY,
    repository_id  INTEGER NOT NULL REFERENCES repositories(id),
    task_id        INTEGER NOT NULL REFERENCES tasks(id),
    status         TEXT NOT NULL,
    source_sha     TEXT NOT NULL,
    candidate_sha  TEXT,
    implementer_vm TEXT NOT NULL,
    verifier_vm    TEXT NOT NULL,
    checks         TEXT NOT NULL,
    failure        TEXT,
    created_at_ms  INTEGER NOT NULL,
    finished_at_ms INTEGER
);

CREATE UNIQUE INDEX IF NOT EXISTS code_jobs_one_running_per_repository
    ON code_jobs(repository_id) WHERE status = 'running';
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
    Checked,
    Failed,
}

impl TaskStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => ADMITTED,
            Self::Cancelled => CANCELLED,
            Self::Checked => CHECKED,
            Self::Failed => FAILED,
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            ADMITTED => Ok(Self::Admitted),
            CANCELLED => Ok(Self::Cancelled),
            CHECKED => Ok(Self::Checked),
            FAILED => Ok(Self::Failed),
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
    pub candidate_sha: Option<String>,
}

/// One repository-owned command that must pass before acceptance checks run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectCheck {
    pub command: String,
    pub timeout_ms: u64,
}

/// One additional repository-owned command run against the frozen candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceCheck {
    pub id: String,
    pub command: String,
    pub timeout_ms: u64,
}

/// Sandbox and check settings used by future `CodeJob`s.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryConfiguration {
    pub image: String,
    pub max_duration_seconds: u64,
    pub project_check: ProjectCheck,
    pub acceptance_checks: Vec<AcceptanceCheck>,
}

impl RepositoryConfiguration {
    pub fn validate(&self) -> Result<()> {
        validate_text("image", &self.image)?;
        if self.max_duration_seconds == 0 {
            return Err(Error::invalid("max_duration_seconds must be positive"));
        }
        validate_check(
            "project_check",
            &self.project_check.command,
            self.project_check.timeout_ms,
        )?;
        for check in &self.acceptance_checks {
            validate_text("acceptance_checks id", &check.id)?;
            validate_check(
                "acceptance_checks command",
                &check.command,
                check.timeout_ms,
            )?;
        }
        Ok(())
    }
}

/// Reject an empty value without restricting the operator's command text.
fn validate_text(field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(Error::invalid(format!("{field} must not be blank")));
    }
    Ok(())
}

fn validate_check(field: &str, command: &str, timeout_ms: u64) -> Result<()> {
    validate_text(field, command)?;
    if timeout_ms == 0 {
        return Err(Error::invalid(format!(
            "{field} timeout_ms must be positive"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodeJobStatus {
    Running,
    Succeeded,
    Failed,
}

impl CodeJobStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => RUNNING,
            Self::Succeeded => SUCCEEDED,
            Self::Failed => FAILED,
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            RUNNING => Ok(Self::Running),
            SUCCEEDED => Ok(Self::Succeeded),
            FAILED => Ok(Self::Failed),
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
    pub created_at_ms: i64,
    pub finished_at_ms: Option<i64>,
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
    ensure_column(&connection, "tasks", "candidate_sha", "TEXT")?;
    Ok(connection)
}

/// Add a column to a database created by an earlier slice.
fn ensure_column(
    connection: &Connection,
    table: &str,
    column: &str,
    declaration: &str,
) -> Result<()> {
    let mut statement = connection
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|error| Error::internal(format!("cannot inspect {table}: {error}")))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|error| Error::internal(format!("cannot inspect {table}: {error}")))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| Error::internal(format!("cannot inspect {table}: {error}")))?;
    drop(statement);
    if columns.iter().any(|name| name == column) {
        return Ok(());
    }
    connection
        .execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {declaration}"
        ))
        .map_err(|error| Error::internal(format!("cannot add {table}.{column}: {error}")))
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

/// Read the sandbox and check settings for one repository, if configured.
pub fn get_repository_configuration(
    connection: &Connection,
    repository_id: i64,
) -> Result<Option<RepositoryConfiguration>> {
    get_repository(connection, repository_id)?;
    let stored = connection
        .query_row(
            "SELECT image, max_duration_seconds, project_check, acceptance_checks \
             FROM repository_configurations WHERE repository_id = ?1",
            [repository_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((image, max_duration_seconds, project_check, acceptance_checks)) = stored else {
        return Ok(None);
    };
    Ok(Some(RepositoryConfiguration {
        image,
        max_duration_seconds: u64::try_from(max_duration_seconds).map_err(|_| {
            Error::internal("stored max_duration_seconds is not a positive integer")
        })?,
        project_check: serde_json::from_str(&project_check)?,
        acceptance_checks: serde_json::from_str(&acceptance_checks)?,
    }))
}

/// Replace the sandbox and check settings used by future jobs.
pub fn set_repository_configuration(
    connection: &mut Connection,
    repository_id: i64,
    configuration: &RepositoryConfiguration,
) -> Result<RepositoryConfiguration> {
    configuration.validate()?;
    let project_check = serde_json::to_string(&configuration.project_check)?;
    let acceptance_checks = serde_json::to_string(&configuration.acceptance_checks)?;
    let max_duration_seconds = i64::try_from(configuration.max_duration_seconds)
        .map_err(|_| Error::invalid("max_duration_seconds is too large"))?;

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    get_repository(&transaction, repository_id)?;
    transaction.execute(
        "INSERT INTO repository_configurations \
             (repository_id, image, max_duration_seconds, project_check, acceptance_checks) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(repository_id) DO UPDATE SET \
             image = excluded.image, \
             max_duration_seconds = excluded.max_duration_seconds, \
             project_check = excluded.project_check, \
             acceptance_checks = excluded.acceptance_checks",
        params![
            repository_id,
            configuration.image,
            max_duration_seconds,
            project_check,
            acceptance_checks
        ],
    )?;
    transaction.commit()?;
    Ok(configuration.clone())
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
    if acceptance.iter().any(|item| item.trim().is_empty()) {
        return Err(Error::invalid("acceptance items must not be empty"));
    }
    Ok(acceptance)
}

pub fn get_task(connection: &Connection, id: i64) -> Result<Task> {
    let stored = connection
        .query_row(
            "SELECT id, repository_id, base_sha, acceptance, status, candidate_sha \
             FROM tasks WHERE id = ?1",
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
    if task.status != TaskStatus::Admitted {
        return Err(Error::conflict(format!(
            "task {id} is {} and cannot be cancelled",
            task.status.as_str()
        )));
    }
    let active: i64 = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM code_jobs WHERE task_id = ?1 AND status = ?2)",
        params![id, RUNNING],
        |row| row.get(0),
    )?;
    if active != 0 {
        return Err(Error::conflict(format!(
            "task {id} has an active CodeJob and cannot be cancelled as queued"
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

/// Create the durable `CodeJob` record before any VM is created.
///
/// The partial unique index on running jobs is the authority for
/// per-repository exclusivity, including tasks admitted through linked
/// worktrees that share one canonical repository.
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

    let created_at_ms = now_ms()?;
    if let Err(error) = transaction.execute(
        "INSERT INTO code_jobs \
             (repository_id, task_id, status, source_sha, implementer_vm, verifier_vm, \
              checks, created_at_ms) \
         VALUES (?1, ?2, ?3, ?4, '', '', '[]', ?5)",
        params![
            repository_id,
            task_id,
            CodeJobStatus::Running.as_str(),
            source_sha,
            created_at_ms
        ],
    ) {
        return Err(map_active_job_error(error, repository_id));
    }
    let job_id = transaction.last_insert_rowid();
    let implementer_vm = format!("{vm_namespace}-{job_id}-implementer");
    let verifier_vm = format!("{vm_namespace}-{job_id}-verifier");
    transaction.execute(
        "UPDATE code_jobs SET implementer_vm = ?1, verifier_vm = ?2 WHERE id = ?3",
        params![implementer_vm, verifier_vm, job_id],
    )?;
    let job = get_code_job(&transaction, job_id)?;
    transaction.commit()?;
    Ok(job)
}

fn map_active_job_error(error: rusqlite::Error, repository_id: i64) -> Error {
    match &error {
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Error::conflict(format!(
                "repository {repository_id} already has an active CodeJob"
            ))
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
    transaction.execute(
        "UPDATE tasks SET candidate_sha = ?1 WHERE id = ?2",
        params![candidate_sha, job.task_id],
    )?;
    transaction.commit()?;
    Ok(())
}

/// Finish one `CodeJob` and its Task in a single transaction.
pub fn finish_code_job(
    connection: &mut Connection,
    job_id: i64,
    status: CodeJobStatus,
    candidate_sha: Option<&str>,
    checks: &[CheckEvidence],
    failure: Option<&str>,
) -> Result<CodeJob> {
    if status == CodeJobStatus::Running {
        return Err(Error::internal("cannot finish a job as running"));
    }
    let checks = serde_json::to_string(checks)?;
    let finished_at_ms = now_ms()?;
    let task_status = if status == CodeJobStatus::Succeeded {
        TaskStatus::Checked
    } else {
        TaskStatus::Failed
    };

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let job = get_code_job(&transaction, job_id)?;
    if job.status != CodeJobStatus::Running {
        return Err(Error::conflict(format!(
            "code job {job_id} is already terminal"
        )));
    }
    transaction.execute(
        "UPDATE code_jobs SET status = ?1, candidate_sha = COALESCE(?2, candidate_sha), \
             checks = ?3, failure = ?4, finished_at_ms = ?5 WHERE id = ?6",
        params![
            status.as_str(),
            candidate_sha,
            checks,
            failure,
            finished_at_ms,
            job_id
        ],
    )?;
    transaction.execute(
        "UPDATE tasks SET status = ?1, candidate_sha = COALESCE(?2, candidate_sha) WHERE id = ?3",
        params![task_status.as_str(), candidate_sha, job.task_id],
    )?;
    let job = get_code_job(&transaction, job_id)?;
    transaction.commit()?;
    Ok(job)
}

pub fn get_code_job(connection: &Connection, id: i64) -> Result<CodeJob> {
    let stored = connection
        .query_row(
            "SELECT id, repository_id, task_id, status, source_sha, candidate_sha, \
                    implementer_vm, verifier_vm, checks, failure, created_at_ms, finished_at_ms \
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
                        implementer_vm, verifier_vm, checks, failure, created_at_ms, finished_at_ms \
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
                        implementer_vm, verifier_vm, checks, failure, created_at_ms, finished_at_ms \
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

fn now_ms() -> Result<i64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| Error::internal(format!("system clock is before the epoch: {error}")))?;
    i64::try_from(elapsed.as_millis())
        .map_err(|_| Error::internal("system clock is too far in the future"))
}

struct StoredTask {
    id: i64,
    repository_id: i64,
    base_sha: String,
    acceptance: String,
    status: String,
    candidate_sha: Option<String>,
}

impl StoredTask {
    fn into_task(self) -> Result<Task> {
        Ok(Task {
            id: self.id,
            repository_id: self.repository_id,
            base_sha: self.base_sha,
            acceptance: serde_json::from_str(&self.acceptance)?,
            status: TaskStatus::parse(&self.status)?,
            candidate_sha: self.candidate_sha,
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
        candidate_sha: row.get(5)?,
    })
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
    created_at_ms: i64,
    finished_at_ms: Option<i64>,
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
            created_at_ms: self.created_at_ms,
            finished_at_ms: self.finished_at_ms,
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
        created_at_ms: row.get(10)?,
        finished_at_ms: row.get(11)?,
    })
}
