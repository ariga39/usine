//! Database file, complete current schema, and the versioned migration gate.
//!
//! New databases are created in the current shape and stamped with
//! [`SCHEMA_VERSION`]. Databases from an earlier supported Usine v3 release
//! carry `PRAGMA user_version = 0`: their tables are created-if-missing with
//! the current shape, the additive columns from that era are filled in once,
//! and the file is stamped. Reopening a stamped database performs no column
//! patches. A database from a newer Usine fails closed instead of being
//! rewritten by an older binary.

use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use rusqlite::Connection;

use super::*;

/// Usine database file. The legacy TypeScript database is never opened.
pub const DATABASE_FILE: &str = "usine-v3.sqlite";

/// Current durable schema version stored in `PRAGMA user_version`.
///
/// Bump this only together with the matching step in the migration ladder.
pub const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS repositories (
    id         INTEGER PRIMARY KEY,
    common_dir TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS database_identity (
    id        INTEGER PRIMARY KEY CHECK (id = 1),
    namespace TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tasks (
    id            INTEGER PRIMARY KEY,
    repository_id INTEGER NOT NULL REFERENCES repositories(id),
    base_sha      TEXT NOT NULL,
    acceptance    TEXT NOT NULL,
    status        TEXT NOT NULL,
    candidate_sha TEXT,
    failure       TEXT,
    published_sha TEXT,
    pr_number     INTEGER,
    pr_url        TEXT,
    branch        TEXT,
    delivery      TEXT,
    delivery_pending INTEGER NOT NULL DEFAULT 0,
    merge_authorized INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS repository_configurations (
    repository_id          INTEGER PRIMARY KEY REFERENCES repositories(id),
    image                  TEXT NOT NULL,
    max_duration_seconds   INTEGER NOT NULL,
    project_check          TEXT NOT NULL,
    acceptance_checks      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS repository_delivery (
    repository_id     INTEGER PRIMARY KEY REFERENCES repositories(id),
    owner             TEXT NOT NULL,
    name              TEXT NOT NULL,
    base_branch       TEXT NOT NULL,
    trusted_reviewers TEXT NOT NULL,
    checks            TEXT NOT NULL,
    wake_command      TEXT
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
    cleanup_pending INTEGER NOT NULL DEFAULT 0,
    repair_review_id INTEGER,
    repair_feedback  TEXT,
    created_at_ms  INTEGER NOT NULL,
    finished_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS delivery_jobs (
    id             INTEGER PRIMARY KEY,
    repository_id  INTEGER NOT NULL REFERENCES repositories(id),
    task_id        INTEGER NOT NULL REFERENCES tasks(id),
    kind           TEXT NOT NULL,
    status         TEXT NOT NULL,
    expected_sha   TEXT NOT NULL,
    pr_number      INTEGER,
    failure        TEXT,
    dispatched     INTEGER NOT NULL DEFAULT 0,
    created_at_ms  INTEGER NOT NULL,
    finished_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS notify_jobs (
    id             INTEGER PRIMARY KEY,
    repository_id  INTEGER NOT NULL REFERENCES repositories(id),
    task_id        INTEGER NOT NULL REFERENCES tasks(id),
    sha            TEXT NOT NULL,
    review_id      INTEGER NOT NULL,
    status         TEXT NOT NULL,
    payload        TEXT NOT NULL,
    failure        TEXT,
    created_at_ms  INTEGER NOT NULL,
    finished_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS task_decisions (
    task_id       INTEGER NOT NULL REFERENCES tasks(id),
    sha           TEXT NOT NULL,
    review_id     INTEGER NOT NULL,
    decision      TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (task_id, sha, review_id)
);

CREATE TABLE IF NOT EXISTS pull_requests (
    task_id     INTEGER PRIMARY KEY REFERENCES tasks(id),
    number      INTEGER NOT NULL,
    url         TEXT NOT NULL,
    state       TEXT NOT NULL,
    head_sha    TEXT NOT NULL,
    head_ref    TEXT NOT NULL,
    base_branch TEXT NOT NULL,
    merged      INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS github_reviews (
    task_id      INTEGER NOT NULL REFERENCES tasks(id),
    review_id    INTEGER NOT NULL,
    sha          TEXT NOT NULL,
    state        TEXT NOT NULL,
    author       TEXT NOT NULL,
    body         TEXT NOT NULL,
    submitted_at TEXT,
    PRIMARY KEY (task_id, review_id)
);

CREATE TABLE IF NOT EXISTS github_review_comments (
    task_id    INTEGER NOT NULL REFERENCES tasks(id),
    comment_id INTEGER NOT NULL,
    review_id  INTEGER NOT NULL,
    sha        TEXT NOT NULL,
    author     TEXT NOT NULL,
    path       TEXT NOT NULL,
    line       INTEGER,
    body       TEXT NOT NULL,
    PRIMARY KEY (task_id, comment_id)
);

CREATE TABLE IF NOT EXISTS github_check_runs (
    task_id    INTEGER NOT NULL REFERENCES tasks(id),
    sha        TEXT NOT NULL,
    name       TEXT NOT NULL,
    run_id     INTEGER NOT NULL,
    status     TEXT NOT NULL,
    conclusion TEXT,
    PRIMARY KEY (task_id, sha, name, run_id)
);

CREATE TABLE IF NOT EXISTS campaigns (
    id            INTEGER PRIMARY KEY,
    repository_id INTEGER NOT NULL REFERENCES repositories(id),
    anchor_sha    TEXT NOT NULL,
    goal          TEXT NOT NULL,
    status        TEXT NOT NULL DEFAULT 'published',
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS campaign_tasks (
    id               INTEGER PRIMARY KEY,
    campaign_id      INTEGER NOT NULL REFERENCES campaigns(id),
    proposal_key     TEXT NOT NULL,
    repository_id    INTEGER NOT NULL REFERENCES repositories(id),
    base_sha         TEXT NOT NULL,
    acceptance       TEXT NOT NULL,
    merge_authorized INTEGER NOT NULL DEFAULT 0,
    dependencies     TEXT NOT NULL,
    task_id          INTEGER REFERENCES tasks(id),
    corrective       INTEGER NOT NULL DEFAULT 0,
    resolves         TEXT,
    assessment_trigger TEXT,
    UNIQUE (campaign_id, proposal_key)
);

CREATE TABLE IF NOT EXISTS campaign_checkpoints (
    id            INTEGER PRIMARY KEY,
    campaign_id   INTEGER NOT NULL REFERENCES campaigns(id),
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS campaign_notify_jobs (
    id            INTEGER PRIMARY KEY,
    campaign_id   INTEGER NOT NULL REFERENCES campaigns(id),
    trigger       TEXT NOT NULL,
    evidence_hash TEXT NOT NULL,
    status        TEXT NOT NULL,
    payload       TEXT NOT NULL,
    failure       TEXT,
    created_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    UNIQUE (campaign_id, trigger)
);

CREATE TABLE IF NOT EXISTS campaign_assessments (
    campaign_id   INTEGER NOT NULL REFERENCES campaigns(id),
    trigger       TEXT NOT NULL,
    evidence_hash TEXT NOT NULL,
    verdict       TEXT NOT NULL,
    summary       TEXT NOT NULL,
    accepted      INTEGER NOT NULL DEFAULT 0,
    confirmed     INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (campaign_id, trigger)
);

CREATE UNIQUE INDEX IF NOT EXISTS campaign_tasks_one_task
    ON campaign_tasks(task_id) WHERE task_id IS NOT NULL;

CREATE UNIQUE INDEX IF NOT EXISTS campaign_notify_jobs_one_running
    ON campaign_notify_jobs(campaign_id) WHERE status = 'running';

CREATE UNIQUE INDEX IF NOT EXISTS code_jobs_one_running_per_repository
    ON code_jobs(repository_id) WHERE status = 'running';

CREATE UNIQUE INDEX IF NOT EXISTS delivery_jobs_one_running_per_repository
    ON delivery_jobs(repository_id) WHERE status = 'running';

CREATE UNIQUE INDEX IF NOT EXISTS notify_jobs_one_per_review
    ON notify_jobs(task_id, sha, review_id);

CREATE UNIQUE INDEX IF NOT EXISTS notify_jobs_one_running_per_repository
    ON notify_jobs(repository_id) WHERE status = 'running';
"#;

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
    initialize(&connection, &path)?;
    Ok(connection)
}

/// Bring the opened database up to [`SCHEMA_VERSION`] or fail closed.
fn initialize(connection: &Connection, path: &Path) -> Result<()> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(Error::internal(format!(
            "database {} uses schema version {version}, but this Usine supports at most {SCHEMA_VERSION}",
            path.display()
        )));
    }
    if version == SCHEMA_VERSION {
        return Ok(());
    }
    migrate(connection, version, path)
}

/// Apply every migration step above `version` in one durable transaction.
fn migrate(connection: &Connection, version: i64, path: &Path) -> Result<()> {
    let transaction = connection.unchecked_transaction()?;
    let mut version = version;
    if version < 1 {
        // Version 0 covers both a brand-new empty file and every earlier Usine
        // v3 release. `CREATE TABLE IF NOT EXISTS` supplies missing tables and
        // leaves existing rows untouched; the additive columns below fill in the
        // shape those releases did not have yet.
        transaction.execute_batch(SCHEMA).map_err(|error| {
            Error::internal(format!("cannot initialize {}: {error}", path.display()))
        })?;
        migrate_to_v1(&transaction, path)?;
        version = 1;
    }
    if version != SCHEMA_VERSION {
        return Err(Error::internal(format!(
            "no migration step from schema version {version} to {SCHEMA_VERSION}"
        )));
    }
    transaction
        .execute_batch(&format!("PRAGMA user_version = {version};"))
        .map_err(|error| {
            Error::internal(format!(
                "cannot stamp schema version {version} in {}: {error}",
                path.display()
            ))
        })?;
    transaction.commit()?;
    Ok(())
}

/// Fill in the columns that earlier version-0 Usine v3 files may lack.
fn migrate_to_v1(connection: &Connection, path: &Path) -> Result<()> {
    for (table, column, declaration) in [
        ("tasks", "candidate_sha", "TEXT"),
        ("tasks", "failure", "TEXT"),
        ("tasks", "published_sha", "TEXT"),
        ("tasks", "pr_number", "INTEGER"),
        ("tasks", "pr_url", "TEXT"),
        ("tasks", "branch", "TEXT"),
        ("tasks", "delivery", "TEXT"),
        ("tasks", "delivery_pending", "INTEGER NOT NULL DEFAULT 0"),
        ("tasks", "merge_authorized", "INTEGER NOT NULL DEFAULT 0"),
        ("code_jobs", "cleanup_pending", "INTEGER NOT NULL DEFAULT 0"),
        ("code_jobs", "repair_review_id", "INTEGER"),
        ("code_jobs", "repair_feedback", "TEXT"),
        ("pull_requests", "merged", "INTEGER NOT NULL DEFAULT 0"),
        ("delivery_jobs", "dispatched", "INTEGER NOT NULL DEFAULT 0"),
        ("github_reviews", "submitted_at", "TEXT"),
        ("repository_delivery", "wake_command", "TEXT"),
        ("campaigns", "status", "TEXT NOT NULL DEFAULT 'published'"),
        ("campaign_tasks", "corrective", "INTEGER NOT NULL DEFAULT 0"),
        ("campaign_tasks", "resolves", "TEXT"),
        ("campaign_tasks", "assessment_trigger", "TEXT"),
        (
            "campaign_assessments",
            "confirmed",
            "INTEGER NOT NULL DEFAULT 0",
        ),
    ] {
        ensure_column(connection, table, column, declaration)?;
    }
    connection
        .execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS code_jobs_one_repair_per_review \
                ON code_jobs(task_id, source_sha, repair_review_id) \
                WHERE repair_review_id IS NOT NULL;",
        )
        .map_err(|error| {
            Error::internal(format!(
                "cannot initialize repair deduplication in {}: {error}",
                path.display()
            ))
        })?;
    connection
        .execute(
            "INSERT OR IGNORE INTO database_identity (id, namespace) \
             VALUES (1, lower(hex(randomblob(16))))",
            [],
        )
        .map_err(|error| {
            Error::internal(format!(
                "cannot initialize database identity in {}: {error}",
                path.display()
            ))
        })?;
    Ok(())
}

/// Durable identity of this SQLite database, stable across restarts.
pub fn database_namespace(connection: &Connection) -> Result<String> {
    connection
        .query_row(
            "SELECT namespace FROM database_identity WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .map_err(|error| Error::internal(format!("cannot read database identity: {error}")))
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use rusqlite::Connection;
    use tempfile::TempDir;

    use crate::store::test_support::*;
    use crate::store::*;

    fn has_column(connection: &Connection, table: &str, column: &str) -> bool {
        let mut statement = connection
            .prepare(&format!("PRAGMA table_info({table})"))
            .expect("table info");
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))
            .expect("column names")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("columns");
        columns.iter().any(|name| name == column)
    }

    #[test]
    fn fresh_databases_reusing_a_path_get_distinct_task_branches() {
        let temporary = TempDir::new().expect("temp");
        let state = temporary.path();
        let first_branch = {
            let mut connection = open(state).expect("database");
            let repository = register_repository(&mut connection, "/tmp/usine-test-repository")
                .expect("repository");
            let task = admit_task(
                &mut connection,
                repository.id,
                SHA,
                Vec::new(),
                TaskAuthorization { merge: false },
            )
            .expect("task");
            let job = start_code_job(&mut connection, repository.id, task.id, SHA, "namespace")
                .expect("job");
            assert_eq!(job.task_id, task.id);
            get_task(&connection, task.id)
                .expect("task")
                .branch
                .expect("branch")
        };
        let reopened_branch = {
            let connection = open(state).expect("database");
            get_task(&connection, 1)
                .expect("task")
                .branch
                .expect("branch")
        };
        assert_eq!(
            reopened_branch, first_branch,
            "existing tasks keep their branch"
        );
        std::fs::remove_file(state.join(DATABASE_FILE)).expect("remove database");
        let second_branch = {
            let mut connection = open(state).expect("database");
            let repository = register_repository(&mut connection, "/tmp/usine-test-repository")
                .expect("repository");
            let task = admit_task(
                &mut connection,
                repository.id,
                SHA,
                Vec::new(),
                TaskAuthorization { merge: false },
            )
            .expect("task");
            start_code_job(&mut connection, repository.id, task.id, SHA, "namespace").expect("job");
            get_task(&connection, task.id)
                .expect("task")
                .branch
                .expect("branch")
        };
        assert_ne!(first_branch, second_branch);
    }

    #[test]
    fn new_database_has_the_effective_columns_at_the_current_version() {
        let temporary = TempDir::new().expect("temp");
        let connection = open(temporary.path()).expect("database");
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("schema version");
        assert_eq!(version, SCHEMA_VERSION);
        for (table, column) in [
            ("tasks", "published_sha"),
            ("tasks", "pr_number"),
            ("tasks", "pr_url"),
            ("tasks", "branch"),
            ("tasks", "delivery"),
            ("tasks", "delivery_pending"),
            ("tasks", "merge_authorized"),
            ("code_jobs", "repair_review_id"),
            ("code_jobs", "repair_feedback"),
        ] {
            assert!(
                has_column(&connection, table, column),
                "{table}.{column} is missing from the current schema"
            );
        }
    }

    #[test]
    fn opens_an_unversioned_database_without_losing_durable_facts() {
        let temporary = TempDir::new().expect("temp");
        let old = Connection::open(temporary.path().join(DATABASE_FILE)).expect("old database");
        old.execute_batch(
            "CREATE TABLE repositories (
                 id         INTEGER PRIMARY KEY,
                 common_dir TEXT NOT NULL UNIQUE
             );
             CREATE TABLE tasks (
                 id            INTEGER PRIMARY KEY,
                 repository_id INTEGER NOT NULL REFERENCES repositories(id),
                 base_sha      TEXT NOT NULL,
                 acceptance    TEXT NOT NULL,
                 status        TEXT NOT NULL
             );
             INSERT INTO repositories (id, common_dir) VALUES (1, '/tmp/legacy-repository');
             INSERT INTO tasks (id, repository_id, base_sha, acceptance, status)
             VALUES (1, 1, '0123456789abcdef0123456789abcdef01234567', '[\"keep this fact\"]', 'checked');",
        )
        .expect("old schema");
        drop(old);

        let connection = open(temporary.path()).expect("migrated database");
        let task = get_task(&connection, 1).expect("durable task");
        assert_eq!(task.acceptance, vec!["keep this fact".to_owned()]);
        assert_eq!(task.status, TaskStatus::Checked);
        assert_eq!(task.repository_id, 1);
        assert!(has_column(&connection, "tasks", "published_sha"));
        assert!(has_column(&connection, "tasks", "merge_authorized"));
        assert!(has_column(&connection, "code_jobs", "repair_review_id"));

        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("schema version");
        assert_eq!(version, SCHEMA_VERSION);
        let namespace = database_namespace(&connection).expect("database identity");
        drop(connection);

        let reopened = open(temporary.path()).expect("reopened database");
        assert_eq!(
            database_namespace(&reopened).expect("stable identity"),
            namespace
        );
        assert_eq!(get_task(&reopened, 1).expect("task after reopen").id, 1);
    }

    #[test]
    fn refuses_a_database_from_a_newer_schema_version() {
        let temporary = TempDir::new().expect("temp");
        let future = Connection::open(temporary.path().join(DATABASE_FILE)).expect("database");
        future
            .execute_batch(&format!("PRAGMA user_version = {};", SCHEMA_VERSION + 1))
            .expect("newer version");
        drop(future);

        let error = open(temporary.path()).expect_err("newer schema must fail closed");
        assert!(
            error.to_string().contains("supports at most"),
            "unexpected error: {error}"
        );
    }
}
