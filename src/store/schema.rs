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
pub const SCHEMA_VERSION: i64 = 11;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS repositories (
    id                     INTEGER PRIMARY KEY,
    common_dir             TEXT NOT NULL UNIQUE,
    image                  TEXT,
    max_duration_seconds   INTEGER,
    project_check          TEXT,
    author_name            TEXT,
    author_email           TEXT,
    implementer_command    TEXT,
    implementer_args       TEXT,
    owner                  TEXT,
    name                   TEXT,
    base_branch            TEXT,
    merge_method           TEXT,
    trusted_reviewers      TEXT,
    checks                 TEXT,
    wake_command           TEXT
);

CREATE TABLE IF NOT EXISTS database_identity (
    id        INTEGER PRIMARY KEY CHECK (id = 1),
    namespace TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tasks (
    id            INTEGER PRIMARY KEY,
    repository_id INTEGER NOT NULL REFERENCES repositories(id),
    base_sha      TEXT NOT NULL,
    title         TEXT,
    instructions  TEXT,
    acceptance    TEXT NOT NULL,
    acceptance_checks TEXT NOT NULL DEFAULT '[]',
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
    sync_base_sha    TEXT,
    verify_only      INTEGER NOT NULL DEFAULT 0,
    manual_run       TEXT,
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
    sync_base_sha  TEXT,
    created_at_ms  INTEGER NOT NULL,
    finished_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS notify_jobs (
    id             INTEGER PRIMARY KEY,
    repository_id  INTEGER NOT NULL REFERENCES repositories(id),
    task_id        INTEGER NOT NULL REFERENCES tasks(id),
    sha            TEXT NOT NULL,
    review_id      INTEGER NOT NULL,
    failed_run_ids TEXT NOT NULL DEFAULT '[]',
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
    failed_run_ids TEXT NOT NULL DEFAULT '[]',
    decision      TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (task_id, sha, review_id, failed_run_ids)
);

CREATE TABLE IF NOT EXISTS pull_requests (
    task_id     INTEGER PRIMARY KEY REFERENCES tasks(id),
    number      INTEGER NOT NULL,
    url         TEXT NOT NULL,
    state       TEXT NOT NULL,
    head_sha    TEXT NOT NULL,
    head_ref    TEXT NOT NULL,
    base_branch TEXT NOT NULL,
    merged      INTEGER NOT NULL DEFAULT 0,
    merge_commit_sha TEXT,
    base_sha    TEXT NOT NULL DEFAULT '',
    mergeable_state TEXT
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
    check_suite_id INTEGER NOT NULL DEFAULT 0,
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
    title            TEXT,
    instructions     TEXT,
    acceptance       TEXT NOT NULL,
    acceptance_checks TEXT NOT NULL DEFAULT '[]',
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

CREATE UNIQUE INDEX IF NOT EXISTS notify_jobs_one_running_per_repository
    ON notify_jobs(repository_id) WHERE status = 'running';
"#;

/// Tables that an earlier version-0/version-1 v3 database may still contain.
///
/// They are created only to let the version-0 migration step inspect them, then
/// version 2 folds their rows into `repositories` and drops them.
const LEGACY_SCHEMA_V1: &str = r#"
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
        transaction
            .execute_batch(LEGACY_SCHEMA_V1)
            .map_err(|error| {
                Error::internal(format!("cannot initialize {}: {error}", path.display()))
            })?;
        migrate_to_v1(&transaction, path)?;
        version = 1;
    }
    if version < 2 {
        // Version 2 unifies repository settings on `repositories`, moves the
        // per-task contract onto `tasks` and `campaign_tasks`, and removes the
        // split repository configuration/delivery tables.
        transaction.execute_batch(SCHEMA).map_err(|error| {
            Error::internal(format!("cannot initialize {}: {error}", path.display()))
        })?;
        migrate_to_v1(&transaction, path)?;
        migrate_to_v2(&transaction, path)?;
        version = 2;
    }
    if version < 3 {
        // Version 3 records the commit GitHub actually integrated for a merge,
        // including a generated squash or rebase commit.
        transaction.execute_batch(SCHEMA).map_err(|error| {
            Error::internal(format!("cannot initialize {}: {error}", path.display()))
        })?;
        migrate_to_v3(&transaction, path)?;
        version = 3;
    }
    if version < 4 {
        // Version 4 records each selected check's GitHub check suite so an
        // attempt is ordered only against the workflow run it belongs to.
        transaction.execute_batch(SCHEMA).map_err(|error| {
            Error::internal(format!("cannot initialize {}: {error}", path.display()))
        })?;
        migrate_to_v4(&transaction, path)?;
        version = 4;
    }
    if version < 5 {
        // Version 5 permits retry attempts after a failed or interrupted
        // orchestrator wakeup while keeping one running and one successful
        // notification per reviewed commit.
        migrate_to_v5(&transaction, path)?;
        version = 5;
    }
    if version < 6 {
        // Version 6 initializes the sandbox duration default on repositories
        // registered before it became a creation-time value. Explicit
        // durations and later clears are preserved.
        migrate_to_v6(&transaction, path)?;
        version = 6;
    }
    if version < 7 {
        // Version 7 records GitHub's mergeability and base commit so a blocked
        // merge becomes a deduplicated synchronization event, and tracks the
        // CodeJobs that repair one exact candidate/base pair. The columns must
        // exist before the new deduplication index is created.
        migrate_to_v7(&transaction, path)?;
        version = 7;
    }
    if version < 8 {
        // Version 8 gives a terminal selected-check failure its own wakeup and
        // decision identity without disturbing synchronization evidence.
        migrate_to_v8(&transaction, path)?;
        version = 8;
    }
    if version < 9 {
        // Version 9 marks verifier-only adoption jobs so an ordinary initial
        // CodeJob can never be mistaken for adoption evidence.
        migrate_to_v9(&transaction, path)?;
        version = 9;
    }
    if version < 10 {
        // Version 10 lets independent Tasks in one repository run delivery
        // work concurrently while keeping local CodeJobs and MergeJobs
        // serialized by their own scopes.
        migrate_to_v10(&transaction, path)?;
        version = 10;
    }
    if version < 11 {
        ensure_column(&transaction, "code_jobs", "manual_run", "TEXT")?;
        version = 11;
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

/// Record the exact commit GitHub integrated for each merged pull request.
fn migrate_to_v3(connection: &Connection, path: &Path) -> Result<()> {
    ensure_column(connection, "pull_requests", "merge_commit_sha", "TEXT").map_err(|error| {
        Error::internal(format!(
            "cannot record integrated merge commits in {}: {error}",
            path.display()
        ))
    })
}

/// Replace single-shot wakeup deduplication with retryable at-most-once
/// running and successful attempts.
fn migrate_to_v5(connection: &Connection, path: &Path) -> Result<()> {
    connection
        .execute_batch(
            "DROP INDEX IF EXISTS notify_jobs_one_per_review;
             CREATE UNIQUE INDEX IF NOT EXISTS notify_jobs_one_running_per_review
                 ON notify_jobs(task_id, sha, review_id) WHERE status = 'running';
             CREATE UNIQUE INDEX IF NOT EXISTS notify_jobs_one_succeeded_per_review
                 ON notify_jobs(task_id, sha, review_id) WHERE status = 'succeeded';",
        )
        .map_err(|error| {
            Error::internal(format!(
                "cannot allow retryable wakeups in {}: {error}",
                path.display()
            ))
        })
}

/// Record mergeability and the exact candidate/base pair of a sync attempt.
fn migrate_to_v7(connection: &Connection, path: &Path) -> Result<()> {
    for (table, column, declaration) in [
        ("pull_requests", "base_sha", "TEXT NOT NULL DEFAULT ''"),
        ("pull_requests", "mergeable_state", "TEXT"),
        ("code_jobs", "sync_base_sha", "TEXT"),
        ("delivery_jobs", "sync_base_sha", "TEXT"),
    ] {
        if table_exists(connection, table)? {
            ensure_column(connection, table, column, declaration).map_err(|error| {
                Error::internal(format!(
                    "cannot record synchronization facts in {}: {error}",
                    path.display()
                ))
            })?;
        }
    }
    // Older partial files may still lack whole tables. Create them after the
    // additive columns so the deduplication index always sees its column.
    connection.execute_batch(SCHEMA).map_err(|error| {
        Error::internal(format!("cannot initialize {}: {error}", path.display()))
    })?;
    connection
        .execute_batch(
            "DROP TABLE IF EXISTS delivery_sync_requests; \
             DROP INDEX IF EXISTS code_jobs_one_sync_per_base; \
             CREATE UNIQUE INDEX code_jobs_one_sync_per_base \
                 ON code_jobs(task_id, source_sha, sync_base_sha) \
                 WHERE sync_base_sha IS NOT NULL AND status = 'running';",
        )
        .map_err(|error| {
            Error::internal(format!(
                "cannot initialize synchronization deduplication in {}: {error}",
                path.display()
            ))
        })?;
    Ok(())
}

/// Add the failed-run identity to retryable orchestrator wakeups and decisions.
///
/// Review-bound rows keep an empty list. A check-failure wakeup and decision
/// are identified by the exact candidate SHA and the failed run IDs observed on
/// its latest selected attempts, so a successful rerun cannot inherit an older
/// failure's decision.
fn migrate_to_v8(connection: &Connection, path: &Path) -> Result<()> {
    ensure_column(
        connection,
        "notify_jobs",
        "failed_run_ids",
        "TEXT NOT NULL DEFAULT '[]'",
    )
    .map_err(|error| {
        Error::internal(format!(
            "cannot add check-failure wakeup identity in {}: {error}",
            path.display()
        ))
    })?;
    ensure_column(
        connection,
        "task_decisions",
        "failed_run_ids",
        "TEXT NOT NULL DEFAULT '[]'",
    )
    .map_err(|error| {
        Error::internal(format!(
            "cannot add check-failure decision identity in {}: {error}",
            path.display()
        ))
    })?;
    connection
        .execute_batch(
            "DROP INDEX IF EXISTS notify_jobs_one_running_per_review;
             DROP INDEX IF EXISTS notify_jobs_one_succeeded_per_review;
             ALTER TABLE task_decisions RENAME TO task_decisions_v6;
             CREATE TABLE task_decisions (
                 task_id       INTEGER NOT NULL REFERENCES tasks(id),
                 sha           TEXT NOT NULL,
                 review_id     INTEGER NOT NULL,
                 failed_run_ids TEXT NOT NULL DEFAULT '[]',
                 decision      TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 PRIMARY KEY (task_id, sha, review_id, failed_run_ids)
             );
             INSERT INTO task_decisions
                 (task_id, sha, review_id, failed_run_ids, decision, created_at_ms)
             SELECT task_id, sha, review_id, failed_run_ids, decision, created_at_ms
             FROM task_decisions_v6;
             DROP TABLE task_decisions_v6;
             CREATE UNIQUE INDEX IF NOT EXISTS notify_jobs_one_running_per_review
                 ON notify_jobs(task_id, sha, review_id, failed_run_ids)
                 WHERE status = 'running';
             CREATE UNIQUE INDEX IF NOT EXISTS notify_jobs_one_succeeded_per_review
                 ON notify_jobs(task_id, sha, review_id, failed_run_ids)
                 WHERE status = 'succeeded';",
        )
        .map_err(|error| {
            Error::internal(format!(
                "cannot separate check-failure decisions in {}: {error}",
                path.display()
            ))
        })
}

/// Mark the one CodeJob shape that verifies an adopted external head.
///
/// Earlier rows keep the default so an initial CodeJob that happens to share
/// the operator's reset PR head cannot be treated as adoption evidence.
fn migrate_to_v9(connection: &Connection, path: &Path) -> Result<()> {
    ensure_column(
        connection,
        "code_jobs",
        "verify_only",
        "INTEGER NOT NULL DEFAULT 0",
    )
    .map_err(|error| {
        Error::internal(format!(
            "cannot add verifier-only adoption evidence in {}: {error}",
            path.display()
        ))
    })
}

/// Initialize the sandbox duration default on pre-feature repository rows.
fn migrate_to_v6(connection: &Connection, path: &Path) -> Result<()> {
    connection
        .execute(
            "UPDATE repositories SET max_duration_seconds = ?1 \
             WHERE max_duration_seconds IS NULL",
            [super::repository::DEFAULT_MAX_DURATION_SECONDS as i64],
        )
        .map_err(|error| {
            Error::internal(format!(
                "cannot initialize repository duration defaults in {}: {error}",
                path.display()
            ))
        })?;
    Ok(())
}

/// Split repository-wide job exclusion into Task delivery and per-repository
/// merge serialization.
fn migrate_to_v10(connection: &Connection, path: &Path) -> Result<()> {
    for (table, column, declaration) in [
        ("code_jobs", "task_id", "INTEGER"),
        ("delivery_jobs", "task_id", "INTEGER"),
        ("delivery_jobs", "kind", "TEXT NOT NULL DEFAULT 'merge'"),
        ("notify_jobs", "task_id", "INTEGER"),
    ] {
        if table_exists(connection, table)? {
            ensure_column(connection, table, column, declaration).map_err(|error| {
                Error::internal(format!(
                    "cannot prepare per-task job scope in {}: {error}",
                    path.display()
                ))
            })?;
        }
    }
    connection
        .execute_batch(
            "DROP INDEX IF EXISTS code_jobs_one_running_per_repository;
             DROP INDEX IF EXISTS delivery_jobs_one_running_per_repository;
             DROP INDEX IF EXISTS notify_jobs_one_running_per_repository;
             CREATE UNIQUE INDEX IF NOT EXISTS code_jobs_one_running_per_task
                 ON code_jobs(task_id) WHERE status = 'running';
             CREATE UNIQUE INDEX IF NOT EXISTS delivery_jobs_one_running_per_task
                 ON delivery_jobs(task_id) WHERE status = 'running';
             CREATE UNIQUE INDEX IF NOT EXISTS merge_jobs_one_running_per_repository
                 ON delivery_jobs(repository_id) WHERE status = 'running' AND kind = 'merge';
             CREATE UNIQUE INDEX IF NOT EXISTS notify_jobs_one_running_per_task
                 ON notify_jobs(task_id) WHERE status = 'running';",
        )
        .map_err(|error| {
            Error::internal(format!(
                "cannot split local and delivery job scopes in {}: {error}",
                path.display()
            ))
        })?;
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

/// Fold the split repository configuration and delivery tables into the one
/// repository settings row and add the per-task contract columns.
fn migrate_to_v2(connection: &Connection, path: &Path) -> Result<()> {
    for (table, column, declaration) in [
        ("repositories", "image", "TEXT"),
        ("repositories", "max_duration_seconds", "INTEGER"),
        ("repositories", "project_check", "TEXT"),
        ("repositories", "author_name", "TEXT"),
        ("repositories", "author_email", "TEXT"),
        ("repositories", "implementer_command", "TEXT"),
        ("repositories", "implementer_args", "TEXT"),
        ("repositories", "owner", "TEXT"),
        ("repositories", "name", "TEXT"),
        ("repositories", "base_branch", "TEXT"),
        ("repositories", "merge_method", "TEXT"),
        ("repositories", "trusted_reviewers", "TEXT"),
        ("repositories", "checks", "TEXT"),
        ("repositories", "wake_command", "TEXT"),
        ("tasks", "title", "TEXT"),
        ("tasks", "instructions", "TEXT"),
        ("tasks", "acceptance_checks", "TEXT NOT NULL DEFAULT '[]'"),
        ("campaign_tasks", "title", "TEXT"),
        ("campaign_tasks", "instructions", "TEXT"),
        (
            "campaign_tasks",
            "acceptance_checks",
            "TEXT NOT NULL DEFAULT '[]'",
        ),
    ] {
        ensure_column(connection, table, column, declaration)?;
    }

    if table_exists(connection, "repository_configurations")? {
        connection
            .execute_batch(
                "UPDATE repositories SET \
                     image = (SELECT c.image FROM repository_configurations c \
                              WHERE c.repository_id = repositories.id), \
                     max_duration_seconds = (SELECT c.max_duration_seconds \
                              FROM repository_configurations c \
                              WHERE c.repository_id = repositories.id), \
                     project_check = (SELECT c.project_check \
                              FROM repository_configurations c \
                              WHERE c.repository_id = repositories.id) \
                 WHERE EXISTS (SELECT 1 FROM repository_configurations c \
                               WHERE c.repository_id = repositories.id);",
            )
            .map_err(|error| {
                Error::internal(format!(
                    "cannot unify repository configuration in {}: {error}",
                    path.display()
                ))
            })?;
        // Earlier Tasks relied on the repository-wide checks. Freeze that
        // collection onto each existing Task before retiring the old table.
        connection
            .execute_batch(
                "UPDATE tasks SET acceptance_checks = (\
                     SELECT c.acceptance_checks FROM repository_configurations c \
                     WHERE c.repository_id = tasks.repository_id) \
                 WHERE acceptance_checks = '[]' \
                   AND EXISTS (SELECT 1 FROM repository_configurations c \
                               WHERE c.repository_id = tasks.repository_id);",
            )
            .map_err(|error| {
                Error::internal(format!(
                    "cannot freeze legacy acceptance checks in {}: {error}",
                    path.display()
                ))
            })?;
        // Freeze that collection onto each existing proposal too. A pending
        // proposal has no Task yet, so without this copy its effective checks
        // would disappear when the repository table is dropped.
        connection
            .execute_batch(
                "UPDATE campaign_tasks SET acceptance_checks = (\
                     SELECT c.acceptance_checks FROM repository_configurations c \
                     WHERE c.repository_id = campaign_tasks.repository_id) \
                 WHERE acceptance_checks = '[]' \
                   AND EXISTS (SELECT 1 FROM repository_configurations c \
                               WHERE c.repository_id = campaign_tasks.repository_id);",
            )
            .map_err(|error| {
                Error::internal(format!(
                    "cannot freeze legacy proposal checks in {}: {error}",
                    path.display()
                ))
            })?;
    }
    if table_exists(connection, "repository_delivery")? {
        ensure_column(connection, "repository_delivery", "wake_command", "TEXT")?;
        ensure_column(connection, "repository_delivery", "merge_method", "TEXT")?;
        connection
            .execute_batch(
                "UPDATE repositories SET \
                     owner = (SELECT d.owner FROM repository_delivery d \
                              WHERE d.repository_id = repositories.id), \
                     name = (SELECT d.name FROM repository_delivery d \
                              WHERE d.repository_id = repositories.id), \
                     base_branch = (SELECT d.base_branch FROM repository_delivery d \
                              WHERE d.repository_id = repositories.id), \
                     merge_method = COALESCE((SELECT d.merge_method \
                              FROM repository_delivery d \
                              WHERE d.repository_id = repositories.id), 'merge'), \
                     trusted_reviewers = (SELECT d.trusted_reviewers \
                              FROM repository_delivery d \
                              WHERE d.repository_id = repositories.id), \
                     checks = (SELECT d.checks FROM repository_delivery d \
                              WHERE d.repository_id = repositories.id), \
                     wake_command = (SELECT d.wake_command FROM repository_delivery d \
                              WHERE d.repository_id = repositories.id) \
                 WHERE EXISTS (SELECT 1 FROM repository_delivery d \
                               WHERE d.repository_id = repositories.id);",
            )
            .map_err(|error| {
                Error::internal(format!(
                    "cannot unify repository delivery in {}: {error}",
                    path.display()
                ))
            })?;
    }
    connection
        .execute_batch(
            "DROP TABLE IF EXISTS repository_configurations; \
             DROP TABLE IF EXISTS repository_delivery;",
        )
        .map_err(|error| {
            Error::internal(format!(
                "cannot retire split repository settings in {}: {error}",
                path.display()
            ))
        })?;
    Ok(())
}

/// Record which check suite owns each observed check run.
///
/// Earlier rows keep suite `0`; their separate check IDs remain distinct
/// sources instead of superseding one another by display name.
fn migrate_to_v4(connection: &Connection, path: &Path) -> Result<()> {
    ensure_column(
        connection,
        "github_check_runs",
        "check_suite_id",
        "INTEGER NOT NULL DEFAULT 0",
    )
    .map_err(|error| {
        Error::internal(format!(
            "cannot add check suite identity in {}: {error}",
            path.display()
        ))
    })
}

fn table_exists(connection: &Connection, table: &str) -> Result<bool> {
    let exists: i64 = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get(0),
    )?;
    Ok(exists != 0)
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

    fn has_index(connection: &Connection, index: &str) -> bool {
        connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master \
                 WHERE type = 'index' AND name = ?1)",
                [index],
                |row| row.get(0),
            )
            .expect("index")
    }

    fn index_columns(connection: &Connection, index: &str) -> Vec<String> {
        let mut statement = connection
            .prepare(&format!("PRAGMA index_info('{index}')"))
            .expect("index info");
        statement
            .query_map([], |row| row.get::<_, String>(2))
            .expect("index column names")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("index columns")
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
            ("code_jobs", "sync_base_sha"),
            ("code_jobs", "verify_only"),
            ("code_jobs", "manual_run"),
            ("delivery_jobs", "sync_base_sha"),
            ("pull_requests", "merge_commit_sha"),
            ("pull_requests", "base_sha"),
            ("pull_requests", "mergeable_state"),
            ("github_check_runs", "check_suite_id"),
            ("notify_jobs", "failed_run_ids"),
            ("task_decisions", "failed_run_ids"),
        ] {
            assert!(
                has_column(&connection, table, column),
                "{table}.{column} is missing from the current schema"
            );
        }
    }

    #[test]
    fn current_schema_splits_local_and_delivery_job_scopes() {
        let temporary = TempDir::new().expect("temp");
        let connection = open(temporary.path()).expect("database");
        for index in [
            "code_jobs_one_running_per_task",
            "delivery_jobs_one_running_per_task",
            "merge_jobs_one_running_per_repository",
            "notify_jobs_one_running_per_task",
        ] {
            let exists: i64 = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master \
                     WHERE type = 'index' AND name = ?1)",
                    [index],
                    |row| row.get(0),
                )
                .expect("index lookup");
            assert_eq!(exists, 1, "{index} must exist");
        }
        for retired in [
            "code_jobs_one_running_per_repository",
            "delivery_jobs_one_running_per_repository",
            "notify_jobs_one_running_per_repository",
        ] {
            let exists: i64 = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master \
                     WHERE type = 'index' AND name = ?1)",
                    [retired],
                    |row| row.get(0),
                )
                .expect("index lookup");
            assert_eq!(exists, 0, "{retired} must be retired");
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
    fn migrates_version_one_repository_checks_onto_tasks_and_pending_proposals() {
        let temporary = TempDir::new().expect("temp");
        let old = Connection::open(temporary.path().join(DATABASE_FILE)).expect("old database");
        old.execute_batch(
            "PRAGMA user_version = 1;
             CREATE TABLE repositories (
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
             CREATE TABLE repository_configurations (
                 repository_id          INTEGER PRIMARY KEY REFERENCES repositories(id),
                 image                  TEXT NOT NULL,
                 max_duration_seconds   INTEGER NOT NULL,
                 project_check          TEXT NOT NULL,
                 acceptance_checks      TEXT NOT NULL
             );
             CREATE TABLE repository_delivery (
                 repository_id     INTEGER PRIMARY KEY REFERENCES repositories(id),
                 owner             TEXT NOT NULL,
                 name              TEXT NOT NULL,
                 base_branch       TEXT NOT NULL,
                 trusted_reviewers TEXT NOT NULL,
                 checks            TEXT NOT NULL
             );
             CREATE TABLE campaigns (
                 id            INTEGER PRIMARY KEY,
                 repository_id INTEGER NOT NULL REFERENCES repositories(id),
                 anchor_sha    TEXT NOT NULL,
                 goal          TEXT NOT NULL,
                 status        TEXT NOT NULL DEFAULT 'published',
                 created_at_ms INTEGER NOT NULL
             );
             CREATE TABLE campaign_tasks (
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
             INSERT INTO repositories (id, common_dir) VALUES (1, '/tmp/legacy-repository');
             INSERT INTO tasks (id, repository_id, base_sha, acceptance, status)
             VALUES (1, 1, '0123456789abcdef0123456789abcdef01234567', '[\"keep\"]', 'admitted');
             INSERT INTO repository_configurations
                 (repository_id, image, max_duration_seconds, project_check, acceptance_checks)
             VALUES (1, 'image', 60, '{\"command\":\"true\",\"timeout_ms\":1000}',
                 '[{\"id\":\"legacy\",\"command\":\"true\",\"timeout_ms\":1000}]');
             INSERT INTO repository_delivery
                 (repository_id, owner, name, base_branch, trusted_reviewers, checks)
             VALUES (1, 'acme', 'widgets', 'main', '[]', '[]');
             INSERT INTO campaigns (id, repository_id, anchor_sha, goal, created_at_ms)
             VALUES (1, 1, '0123456789abcdef0123456789abcdef01234567', 'goal', 1);
             INSERT INTO campaign_tasks
                 (id, campaign_id, proposal_key, repository_id, base_sha, acceptance, dependencies)
             VALUES (1, 1, 'pending', 1, '0123456789abcdef0123456789abcdef01234567',
                 '[]', '[]');",
        )
        .expect("old schema");
        drop(old);

        let connection = open(temporary.path()).expect("migrated database");
        let repository = get_repository(&connection, 1).expect("repository");
        assert_eq!(repository.image.as_deref(), Some("image"));
        assert_eq!(repository.owner.as_deref(), Some("acme"));
        let task = get_task(&connection, 1).expect("task");
        assert_eq!(task.acceptance_checks.len(), 1);
        assert_eq!(task.acceptance_checks[0].id, "legacy");
        let campaign = get_campaign(&connection, 1).expect("campaign");
        assert!(campaign.proposals[0].task_id.is_none());
        assert_eq!(campaign.proposals[0].acceptance_checks.len(), 1);
        assert_eq!(campaign.proposals[0].acceptance_checks[0].id, "legacy");
        let old_tables: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'table' AND name IN ('repository_configurations', 'repository_delivery')",
                [],
                |row| row.get(0),
            )
            .expect("old tables");
        assert_eq!(old_tables, 0);
    }

    #[test]
    fn migrates_a_version_three_notify_table_with_its_old_unique_index() {
        let temporary = TempDir::new().expect("temp");
        let old = Connection::open(temporary.path().join(DATABASE_FILE)).expect("old database");
        old.execute_batch(
            "PRAGMA user_version = 3;
             CREATE TABLE repositories (
                 id                   INTEGER PRIMARY KEY,
                 common_dir           TEXT NOT NULL UNIQUE,
                 max_duration_seconds INTEGER
             );
             CREATE TABLE tasks (
                 id            INTEGER PRIMARY KEY,
                 repository_id INTEGER NOT NULL REFERENCES repositories(id),
                 base_sha      TEXT NOT NULL,
                 acceptance    TEXT NOT NULL,
                 status        TEXT NOT NULL
             );
             CREATE TABLE notify_jobs (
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
             CREATE UNIQUE INDEX notify_jobs_one_per_review
                 ON notify_jobs(task_id, sha, review_id);
             INSERT INTO repositories (id, common_dir) VALUES (1, '/tmp/legacy-repository');
             INSERT INTO tasks (id, repository_id, base_sha, acceptance, status)
             VALUES (1, 1, '2222222222222222222222222222222222222222', '[]', 'awaiting_decision');
             INSERT INTO notify_jobs
                 (id, repository_id, task_id, sha, review_id, status, payload,
                  created_at_ms)
             VALUES (1, 1, 1, '2222222222222222222222222222222222222222', 5,
                 'succeeded', '{}', 1);",
        )
        .expect("version three notify schema");
        drop(old);

        let connection = open(temporary.path()).expect("migrated database");
        assert!(has_column(&connection, "notify_jobs", "failed_run_ids"));
        assert!(
            !has_index(&connection, "notify_jobs_one_per_review"),
            "the legacy single-shot index is retired"
        );
        for index in [
            "notify_jobs_one_running_per_review",
            "notify_jobs_one_succeeded_per_review",
        ] {
            assert!(
                index_columns(&connection, index).contains(&"failed_run_ids".to_owned()),
                "{index} must be owned by the version eight migration"
            );
        }
        let wake: (i64, String) = connection
            .query_row(
                "SELECT review_id, failed_run_ids FROM notify_jobs",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("retained review wakeup");
        assert_eq!(wake, (5, "[]".to_owned()));
    }

    #[test]
    fn migrates_version_three_check_rows_without_losing_integrated_shas() {
        let temporary = TempDir::new().expect("temp");
        let old = Connection::open(temporary.path().join(DATABASE_FILE)).expect("old database");
        old.execute_batch(
            "PRAGMA user_version = 3;
             CREATE TABLE repositories (
                 id                   INTEGER PRIMARY KEY,
                 common_dir           TEXT NOT NULL UNIQUE,
                 max_duration_seconds INTEGER
             );
             CREATE TABLE tasks (
                 id            INTEGER PRIMARY KEY,
                 repository_id INTEGER NOT NULL REFERENCES repositories(id),
                 base_sha      TEXT NOT NULL,
                 acceptance    TEXT NOT NULL,
                 status        TEXT NOT NULL
             );
             CREATE TABLE pull_requests (
                 task_id          INTEGER PRIMARY KEY REFERENCES tasks(id),
                 number           INTEGER NOT NULL,
                 url              TEXT NOT NULL,
                 state            TEXT NOT NULL,
                 head_sha         TEXT NOT NULL,
                 head_ref         TEXT NOT NULL,
                 base_branch      TEXT NOT NULL,
                 merged           INTEGER NOT NULL DEFAULT 0,
                 merge_commit_sha TEXT
             );
             CREATE TABLE github_check_runs (
                 task_id    INTEGER NOT NULL REFERENCES tasks(id),
                 sha        TEXT NOT NULL,
                 name       TEXT NOT NULL,
                 run_id     INTEGER NOT NULL,
                 status     TEXT NOT NULL,
                 conclusion TEXT,
                 PRIMARY KEY (task_id, sha, name, run_id)
             );
             INSERT INTO repositories (id, common_dir) VALUES (1, '/tmp/legacy-repository');
             INSERT INTO tasks (id, repository_id, base_sha, acceptance, status)
             VALUES (1, 1, '0123456789abcdef0123456789abcdef01234567', '[]', 'merged');
             INSERT INTO pull_requests
                 (task_id, number, url, state, head_sha, head_ref, base_branch, merged,
                  merge_commit_sha)
             VALUES (1, 9, 'https://example.invalid/pull/9', 'closed',
                 '2222222222222222222222222222222222222222',
                 'usine/test/task-1', 'main', 1,
                 '3333333333333333333333333333333333333333');
             INSERT INTO github_check_runs
                 (task_id, sha, name, run_id, status, conclusion)
             VALUES (1, '2222222222222222222222222222222222222222',
                 'compte-rendu', 10, 'completed', 'failure');",
        )
        .expect("version three schema");
        drop(old);

        let connection = open(temporary.path()).expect("migrated database");
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("schema version");
        assert_eq!(version, SCHEMA_VERSION);
        let integrated: String = connection
            .query_row(
                "SELECT merge_commit_sha FROM pull_requests WHERE task_id = 1",
                [],
                |row| row.get(0),
            )
            .expect("integrated sha");
        assert_eq!(integrated, "3333333333333333333333333333333333333333");
        let (run_id, check_suite_id, conclusion): (i64, i64, String) = connection
            .query_row(
                "SELECT run_id, check_suite_id, conclusion FROM github_check_runs \
                 WHERE task_id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("legacy check row");
        assert_eq!(run_id, 10);
        assert_eq!(check_suite_id, 0);
        assert_eq!(conclusion, "failure");
    }

    #[test]
    fn migrates_version_five_repository_durations_and_keeps_later_clears() {
        let temporary = TempDir::new().expect("temp");
        let state = temporary.path();
        let old = Connection::open(state.join(DATABASE_FILE)).expect("old database");
        old.execute_batch(super::SCHEMA)
            .expect("version five schema");
        old.execute_batch("PRAGMA user_version = 5;")
            .expect("version five stamp");
        old.execute(
            "INSERT INTO repositories (id, common_dir) VALUES (1, '/tmp/legacy-unconfigured')",
            [],
        )
        .expect("unconfigured repository");
        old.execute(
            "INSERT INTO repositories \
                 (id, common_dir, image, max_duration_seconds, project_check) \
             VALUES (2, '/tmp/legacy-configured', 'image', 60, \
                 '{\"command\":\"true\",\"timeout_ms\":1000}')",
            [],
        )
        .expect("configured repository");
        drop(old);

        let mut connection = open(state).expect("migrated database");
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("schema version");
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(
            get_repository(&connection, 1)
                .expect("unconfigured repository")
                .max_duration_seconds,
            Some(3600)
        );
        assert_eq!(
            get_repository(&connection, 2)
                .expect("configured repository")
                .max_duration_seconds,
            Some(60)
        );

        let first_configuration = update_repository(
            &mut connection,
            1,
            &RepositoryUpdate {
                image: Some(Some("image".to_owned())),
                project_check: Some(Some(ProjectCheckUpdate {
                    command: Some("true".to_owned()),
                    timeout_ms: None,
                })),
                ..RepositoryUpdate::default()
            },
        )
        .expect("first configuration");
        assert_eq!(first_configuration.max_duration_seconds, Some(3600));

        let cleared = update_repository(
            &mut connection,
            1,
            &RepositoryUpdate {
                max_duration_seconds: Some(None),
                ..RepositoryUpdate::default()
            },
        )
        .expect("cleared duration");
        assert_eq!(cleared.max_duration_seconds, None);
        drop(connection);

        let connection = open(state).expect("reopened database");
        assert_eq!(
            get_repository(&connection, 1)
                .expect("reopened repository")
                .max_duration_seconds,
            None,
            "an explicit clear must survive restart"
        );
    }

    #[test]
    fn migrates_version_six_decisions_to_the_failed_run_identity() {
        let temporary = TempDir::new().expect("temp");
        let old = Connection::open(temporary.path().join(DATABASE_FILE)).expect("old database");
        old.execute_batch(
            "PRAGMA user_version = 6;
             CREATE TABLE tasks (
                 id            INTEGER PRIMARY KEY,
                 repository_id INTEGER NOT NULL,
                 base_sha      TEXT NOT NULL,
                 acceptance    TEXT NOT NULL,
                 status        TEXT NOT NULL
             );
             CREATE TABLE task_decisions (
                 task_id       INTEGER NOT NULL REFERENCES tasks(id),
                 sha           TEXT NOT NULL,
                 review_id     INTEGER NOT NULL,
                 decision      TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 PRIMARY KEY (task_id, sha, review_id)
             );
             INSERT INTO tasks (id, repository_id, base_sha, acceptance, status)
             VALUES (1, 1, '2222222222222222222222222222222222222222', '[]', 'awaiting_decision');
             INSERT INTO task_decisions
                 (task_id, sha, review_id, decision, created_at_ms)
             VALUES (1, '2222222222222222222222222222222222222222', 5, 'merge', 1);",
        )
        .expect("version six schema");
        drop(old);

        let connection = open(temporary.path()).expect("migrated database");
        let review: (i64, String, String) = connection
            .query_row(
                "SELECT review_id, failed_run_ids, decision FROM task_decisions",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("review decision");
        assert_eq!(review, (5, "[]".to_owned(), "merge".to_owned()));
        connection
            .execute(
                "INSERT INTO task_decisions
                     (task_id, sha, review_id, failed_run_ids, decision, created_at_ms)
                 VALUES (1, '2222222222222222222222222222222222222222', 0, '[10]', 'repair', 2),
                        (1, '2222222222222222222222222222222222222222', 0, '[11]', 'repair', 3)",
                [],
            )
            .expect("distinct failed run identities are independent decisions");
    }

    #[test]
    fn migrates_version_seven_sync_evidence_and_review_decisions_to_check_failure_identity() {
        let temporary = TempDir::new().expect("temp");
        let old = Connection::open(temporary.path().join(DATABASE_FILE)).expect("old database");
        old.execute_batch(
            "PRAGMA user_version = 7;
             CREATE TABLE tasks (
                 id            INTEGER PRIMARY KEY,
                 repository_id INTEGER NOT NULL,
                 base_sha      TEXT NOT NULL,
                 acceptance    TEXT NOT NULL,
                 status        TEXT NOT NULL
             );
             CREATE TABLE notify_jobs (
                 id             INTEGER PRIMARY KEY,
                 repository_id  INTEGER NOT NULL,
                 task_id        INTEGER NOT NULL,
                 sha            TEXT NOT NULL,
                 review_id      INTEGER NOT NULL,
                 status         TEXT NOT NULL,
                 payload        TEXT NOT NULL,
                 failure        TEXT,
                 created_at_ms  INTEGER NOT NULL,
                 finished_at_ms INTEGER
             );
             CREATE TABLE task_decisions (
                 task_id       INTEGER NOT NULL REFERENCES tasks(id),
                 sha           TEXT NOT NULL,
                 review_id     INTEGER NOT NULL,
                 decision      TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 PRIMARY KEY (task_id, sha, review_id)
             );
             CREATE TABLE pull_requests (
                 task_id         INTEGER PRIMARY KEY,
                 base_sha        TEXT NOT NULL DEFAULT '',
                 mergeable_state TEXT
             );
             CREATE TABLE code_jobs (
                 id            INTEGER PRIMARY KEY,
                 repository_id INTEGER NOT NULL,
                 task_id       INTEGER NOT NULL,
                 status        TEXT NOT NULL,
                 source_sha    TEXT NOT NULL,
                 sync_base_sha TEXT
             );
             CREATE TABLE delivery_jobs (
                 id            INTEGER PRIMARY KEY,
                 repository_id INTEGER NOT NULL,
                 task_id       INTEGER NOT NULL,
                 status        TEXT NOT NULL,
                 sync_base_sha TEXT
             );
             INSERT INTO tasks (id, repository_id, base_sha, acceptance, status)
             VALUES (1, 1, '2222222222222222222222222222222222222222', '[]', 'awaiting_decision');
             INSERT INTO notify_jobs
                 (id, repository_id, task_id, sha, review_id, status, payload,
                  created_at_ms)
             VALUES (1, 1, 1, '2222222222222222222222222222222222222222', 5,
                 'succeeded', '{}', 1);
             INSERT INTO task_decisions
                 (task_id, sha, review_id, decision, created_at_ms)
             VALUES (1, '2222222222222222222222222222222222222222', 5, 'merge', 1);
             INSERT INTO pull_requests (task_id, base_sha, mergeable_state)
             VALUES (1, '3333333333333333333333333333333333333333', 'dirty');
             INSERT INTO code_jobs
                 (id, repository_id, task_id, status, source_sha, sync_base_sha)
             VALUES (1, 1, 1, 'running',
                 '2222222222222222222222222222222222222222',
                 '3333333333333333333333333333333333333333');
             INSERT INTO delivery_jobs
                 (id, repository_id, task_id, status, sync_base_sha)
             VALUES (1, 1, 1, 'running',
                 '3333333333333333333333333333333333333333');",
        )
        .expect("version seven schema");
        drop(old);

        let connection = open(temporary.path()).expect("migrated database");
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("schema version");
        assert_eq!(version, SCHEMA_VERSION);
        let sync: (String, String, String, String) = connection
            .query_row(
                "SELECT p.base_sha, p.mergeable_state, c.sync_base_sha, d.sync_base_sha \
                 FROM pull_requests p \
                 JOIN code_jobs c ON c.task_id = p.task_id \
                 JOIN delivery_jobs d ON d.task_id = p.task_id",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("synchronization evidence");
        assert_eq!(
            sync,
            (
                "3333333333333333333333333333333333333333".to_owned(),
                "dirty".to_owned(),
                "3333333333333333333333333333333333333333".to_owned(),
                "3333333333333333333333333333333333333333".to_owned()
            )
        );
        let review: (i64, String, String) = connection
            .query_row(
                "SELECT review_id, failed_run_ids, decision FROM task_decisions",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("review decision");
        assert_eq!(review, (5, "[]".to_owned(), "merge".to_owned()));
        let wake: String = connection
            .query_row("SELECT failed_run_ids FROM notify_jobs", [], |row| {
                row.get(0)
            })
            .expect("review wakeup");
        assert_eq!(wake, "[]");
    }

    #[test]
    fn migrates_version_four_wakeups_to_retryable_attempts_without_losing_suite_identity() {
        let temporary = TempDir::new().expect("temp");
        let old = Connection::open(temporary.path().join(DATABASE_FILE)).expect("old database");
        old.execute_batch(
            "PRAGMA user_version = 4;
             CREATE TABLE repositories (
                 id                   INTEGER PRIMARY KEY,
                 common_dir           TEXT NOT NULL UNIQUE,
                 max_duration_seconds INTEGER
             );
             CREATE TABLE tasks (
                 id            INTEGER PRIMARY KEY,
                 repository_id INTEGER NOT NULL REFERENCES repositories(id),
                 base_sha      TEXT NOT NULL,
                 acceptance    TEXT NOT NULL,
                 status        TEXT NOT NULL
             );
             CREATE TABLE notify_jobs (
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
             CREATE UNIQUE INDEX notify_jobs_one_per_review
                 ON notify_jobs(task_id, sha, review_id);
             CREATE TABLE github_check_runs (
                 task_id        INTEGER NOT NULL REFERENCES tasks(id),
                 sha            TEXT NOT NULL,
                 name           TEXT NOT NULL,
                 run_id         INTEGER NOT NULL,
                 check_suite_id INTEGER NOT NULL DEFAULT 0,
                 status         TEXT NOT NULL,
                 conclusion     TEXT,
                 PRIMARY KEY (task_id, sha, name, run_id)
             );
             INSERT INTO repositories (id, common_dir) VALUES (1, '/tmp/legacy-repository');
             INSERT INTO tasks (id, repository_id, base_sha, acceptance, status)
             VALUES (1, 1, '0123456789abcdef0123456789abcdef01234567', '[]', 'awaiting_decision');
             INSERT INTO notify_jobs
                 (id, repository_id, task_id, sha, review_id, status, payload, failure,
                  created_at_ms, finished_at_ms)
             VALUES (1, 1, 1, '0123456789abcdef0123456789abcdef01234567', 5,
                 'failed', '{}', 'wake failed', 1, 2);
             INSERT INTO github_check_runs
                 (task_id, sha, name, run_id, check_suite_id, status, conclusion)
             VALUES (1, '0123456789abcdef0123456789abcdef01234567',
                 'compte-rendu', 10, 44, 'completed', 'success');",
        )
        .expect("version four schema");
        drop(old);

        let connection = open(temporary.path()).expect("migrated database");
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("schema version");
        assert_eq!(version, SCHEMA_VERSION);
        assert!(
            !has_index(&connection, "notify_jobs_one_per_review"),
            "single-shot deduplication must not block retries"
        );
        assert!(has_index(&connection, "notify_jobs_one_running_per_review"));
        assert!(has_index(
            &connection,
            "notify_jobs_one_succeeded_per_review"
        ));
        let (status, failure): (String, Option<String>) = connection
            .query_row(
                "SELECT status, failure FROM notify_jobs WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("durable failed attempt");
        assert_eq!(status, "failed");
        assert_eq!(failure.as_deref(), Some("wake failed"));
        connection
            .execute(
                "INSERT INTO notify_jobs
                     (id, repository_id, task_id, sha, review_id, status, payload, failure,
                      created_at_ms, finished_at_ms)
                 VALUES (2, 1, 1, '0123456789abcdef0123456789abcdef01234567', 5,
                     'interrupted', '{}', 'restart interrupted the wakeup', 3, 4)",
                [],
            )
            .expect("a failed attempt may be followed by a retry");
        let check_suite_id: i64 = connection
            .query_row(
                "SELECT check_suite_id FROM github_check_runs WHERE task_id = 1",
                [],
                |row| row.get(0),
            )
            .expect("check suite identity");
        assert_eq!(check_suite_id, 44);
    }

    #[test]
    fn migrates_a_populated_version_three_code_job_table_before_indexing_sync_columns() {
        let temporary = TempDir::new().expect("temp");
        let state = temporary.path();
        let old = Connection::open(state.join(DATABASE_FILE)).expect("old database");
        old.execute_batch(super::SCHEMA)
            .expect("current table shapes");
        old.execute_batch(
            "ALTER TABLE code_jobs DROP COLUMN sync_base_sha;
             INSERT INTO repositories (id, common_dir) VALUES (1, '/tmp/legacy-repository');
             INSERT INTO tasks (id, repository_id, base_sha, acceptance, status)
             VALUES (1, 1, '0123456789abcdef0123456789abcdef01234567', '[]', 'checked');
             INSERT INTO code_jobs
                 (id, repository_id, task_id, status, source_sha, implementer_vm,
                  verifier_vm, checks, created_at_ms)
             VALUES (1, 1, 1, 'succeeded',
                 '0123456789abcdef0123456789abcdef01234567', 'implementer', 'verifier',
                 '[]', 1);
             PRAGMA user_version = 3;",
        )
        .expect("version three shape with a retained CodeJob");
        drop(old);

        let connection = open(state).expect("migrated database");
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("schema version");
        assert_eq!(version, SCHEMA_VERSION);
        assert!(has_column(&connection, "code_jobs", "sync_base_sha"));
        let retained: i64 = connection
            .query_row("SELECT COUNT(*) FROM code_jobs WHERE id = 1", [], |row| {
                row.get(0)
            })
            .expect("retained CodeJob");
        assert_eq!(retained, 1);
        assert!(
            has_index(&connection, "code_jobs_one_sync_per_base"),
            "the sync index belongs after the additive column migration"
        );
    }

    #[test]
    fn migrates_version_eight_code_jobs_without_adoption_evidence() {
        let temporary = TempDir::new().expect("temp");
        let state = temporary.path();
        let old = Connection::open(state.join(DATABASE_FILE)).expect("old database");
        old.execute_batch(super::SCHEMA)
            .expect("current table shapes");
        old.execute_batch(
            "ALTER TABLE code_jobs DROP COLUMN verify_only;
             ALTER TABLE code_jobs DROP COLUMN manual_run;
             INSERT INTO repositories (id, common_dir) VALUES (1, '/tmp/legacy-repository');
             INSERT INTO tasks (id, repository_id, base_sha, acceptance, status)
             VALUES (1, 1, '0123456789abcdef0123456789abcdef01234567', '[]', 'checked');
             INSERT INTO code_jobs
                 (id, repository_id, task_id, status, source_sha, implementer_vm,
                  verifier_vm, checks, created_at_ms)
             VALUES (1, 1, 1, 'succeeded',
                 '0123456789abcdef0123456789abcdef01234567', 'implementer', 'verifier',
                 '[]', 1);
             PRAGMA user_version = 8;",
        )
        .expect("version eight shape with a retained CodeJob");
        drop(old);

        let connection = open(state).expect("migrated database");
        assert!(has_column(&connection, "code_jobs", "verify_only"));
        let verify_only: i64 = connection
            .query_row(
                "SELECT verify_only FROM code_jobs WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .expect("retained CodeJob");
        assert_eq!(
            verify_only, 0,
            "ordinary CodeJobs must never become adoption evidence"
        );
        let job = crate::store::get_code_job(&connection, 1).expect("retained CodeJob");
        assert!(job.manual_run.is_none());
    }

    #[test]
    fn migrates_version_six_synchronization_facts_before_creating_the_index() {
        let temporary = TempDir::new().expect("temp");
        let state = temporary.path();
        let old = Connection::open(state.join(DATABASE_FILE)).expect("old database");
        old.execute_batch(
            "CREATE TABLE code_jobs (
                 id INTEGER PRIMARY KEY,
                 repository_id INTEGER,
                 task_id INTEGER,
                 status TEXT,
                 source_sha TEXT
             );
             CREATE TABLE pull_requests (task_id INTEGER PRIMARY KEY);
             CREATE TABLE delivery_jobs (
                 id INTEGER PRIMARY KEY,
                 repository_id INTEGER,
                 status TEXT
             );
             PRAGMA user_version = 6;",
        )
        .expect("version six schema");
        drop(old);

        let connection = open(state).expect("migrated database");
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("schema version");
        assert_eq!(version, SCHEMA_VERSION);
        for (table, column) in [
            ("pull_requests", "base_sha"),
            ("pull_requests", "mergeable_state"),
            ("code_jobs", "sync_base_sha"),
            ("delivery_jobs", "sync_base_sha"),
        ] {
            assert!(
                has_column(&connection, table, column),
                "{table}.{column} was not added by the version seven migration"
            );
        }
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
