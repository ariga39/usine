//! The Rust state directory and its fixed SQLite file.
//!
//! Usine uses `<state-dir>/usine-v2.sqlite3`. The TypeScript `usine.sqlite` in
//! the same directory is never selected. No arbitrary database path is
//! accepted, and the fixed leaf must not be a symlink. Schema version 3 adds
//! native review trust, selected CI checks, delivery facts, and deduplicated
//! review decisions on top of the R1-2 Candidate and check facts.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::error::{Error, Result};

pub const DATABASE_FILE: &str = "usine-v2.sqlite3";
pub const STATE_DIR_ENV: &str = "USINE_STATE_DIR";
pub const SCHEMA_VERSION: i64 = 3;

const SCHEMA: &str = r#"
CREATE TABLE repositories (
    id                     TEXT PRIMARY KEY,
    path                   TEXT NOT NULL UNIQUE,
    owner                  TEXT NOT NULL,
    name                   TEXT NOT NULL,
    base_branch            TEXT NOT NULL,
    project_check_json     TEXT,
    acceptance_checks_json TEXT NOT NULL DEFAULT '[]',
    trusted_reviewers_json TEXT NOT NULL DEFAULT '[]',
    pipeline_checks_json   TEXT NOT NULL DEFAULT '[]',
    merge_method           TEXT NOT NULL DEFAULT 'merge',
    registered_at_ms       INTEGER NOT NULL
);

CREATE TABLE tasks (
    id              TEXT PRIMARY KEY,
    repository_id   TEXT NOT NULL REFERENCES repositories(id),
    base_sha        TEXT NOT NULL,
    contract_json   TEXT NOT NULL,
    status          TEXT NOT NULL,
    admitted_at_ms  INTEGER NOT NULL
);

CREATE TABLE repository_leases (
    repository_id   TEXT PRIMARY KEY REFERENCES repositories(id),
    task_id         TEXT NOT NULL UNIQUE REFERENCES tasks(id),
    acquired_at_ms  INTEGER NOT NULL
);

CREATE TABLE task_activations (
    task_id         TEXT NOT NULL REFERENCES tasks(id),
    activation      INTEGER NOT NULL,
    terminal        TEXT NOT NULL UNIQUE,
    worktree        TEXT NOT NULL,
    base_sha        TEXT NOT NULL,
    purpose         TEXT NOT NULL DEFAULT 'implement',
    review_id       INTEGER,
    status          TEXT NOT NULL,
    candidate_sha   TEXT,
    error           TEXT,
    started_at_ms   INTEGER NOT NULL,
    finished_at_ms  INTEGER,
    PRIMARY KEY (task_id, activation)
);

CREATE TABLE task_checks (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id         TEXT NOT NULL REFERENCES tasks(id),
    activation      INTEGER NOT NULL,
    candidate_sha   TEXT NOT NULL,
    kind            TEXT NOT NULL,
    name            TEXT NOT NULL,
    command         TEXT NOT NULL,
    status          TEXT NOT NULL,
    exit_code       INTEGER,
    stdout          TEXT NOT NULL,
    stderr          TEXT NOT NULL,
    duration_ms     INTEGER NOT NULL,
    created_at_ms   INTEGER NOT NULL,
    UNIQUE (task_id, activation, candidate_sha, kind, name)
);

CREATE TABLE task_deliveries (
    task_id             TEXT PRIMARY KEY REFERENCES tasks(id),
    candidate_sha       TEXT NOT NULL,
    branch              TEXT NOT NULL,
    pr_number           INTEGER,
    pr_url              TEXT,
    head_sha            TEXT,
    state               TEXT NOT NULL,
    checks_json         TEXT NOT NULL DEFAULT '[]',
    review_id           INTEGER,
    review_state        TEXT,
    review_body         TEXT,
    feedback_json       TEXT NOT NULL DEFAULT '[]',
    decision            TEXT,
    decision_source     TEXT,
    merged_commit_sha   TEXT,
    updated_at_ms       INTEGER NOT NULL
);

CREATE TABLE review_decisions (
    task_id             TEXT NOT NULL REFERENCES tasks(id),
    candidate_sha       TEXT NOT NULL,
    review_id           INTEGER NOT NULL,
    review_state        TEXT NOT NULL,
    body                TEXT NOT NULL,
    feedback_json       TEXT NOT NULL,
    decision            TEXT,
    decision_source     TEXT,
    wake_started_at_ms  INTEGER,
    repair_activation   INTEGER,
    created_at_ms       INTEGER NOT NULL,
    updated_at_ms       INTEGER NOT NULL,
    PRIMARY KEY (task_id, candidate_sha, review_id)
);

CREATE INDEX tasks_by_repository ON tasks(repository_id);
CREATE INDEX checks_by_activation ON task_checks(task_id, activation);
CREATE INDEX decisions_by_task ON review_decisions(task_id, candidate_sha);
"#;

const MIGRATION_V1_TO_V2: &str = "ALTER TABLE repositories ADD COLUMN project_check_json TEXT;\
     ALTER TABLE repositories ADD COLUMN acceptance_checks_json TEXT NOT NULL DEFAULT '[]';\
     CREATE TABLE task_activations (\
         task_id TEXT NOT NULL REFERENCES tasks(id),\
         activation INTEGER NOT NULL,\
         terminal TEXT NOT NULL UNIQUE,\
         worktree TEXT NOT NULL,\
         base_sha TEXT NOT NULL,\
         status TEXT NOT NULL,\
         candidate_sha TEXT,\
         error TEXT,\
         started_at_ms INTEGER NOT NULL,\
         finished_at_ms INTEGER,\
         PRIMARY KEY (task_id, activation)\
     );\
     CREATE TABLE task_checks (\
         id INTEGER PRIMARY KEY AUTOINCREMENT,\
         task_id TEXT NOT NULL REFERENCES tasks(id),\
         activation INTEGER NOT NULL,\
         candidate_sha TEXT NOT NULL,\
         kind TEXT NOT NULL,\
         name TEXT NOT NULL,\
         command TEXT NOT NULL,\
         status TEXT NOT NULL,\
         exit_code INTEGER,\
         stdout TEXT NOT NULL,\
         stderr TEXT NOT NULL,\
         duration_ms INTEGER NOT NULL,\
         created_at_ms INTEGER NOT NULL,\
         UNIQUE (task_id, activation, candidate_sha, kind, name)\
     );\
     CREATE INDEX checks_by_activation ON task_checks(task_id, activation);";

const MIGRATION_V2_TO_V3: &str = "ALTER TABLE repositories ADD COLUMN trusted_reviewers_json TEXT NOT NULL DEFAULT '[]';\
     ALTER TABLE repositories ADD COLUMN pipeline_checks_json TEXT NOT NULL DEFAULT '[]';\
     ALTER TABLE repositories ADD COLUMN merge_method TEXT NOT NULL DEFAULT 'merge';\
     ALTER TABLE task_activations ADD COLUMN purpose TEXT NOT NULL DEFAULT 'implement';\
     ALTER TABLE task_activations ADD COLUMN review_id INTEGER;\
     CREATE TABLE task_deliveries (\
         task_id TEXT PRIMARY KEY REFERENCES tasks(id),\
         candidate_sha TEXT NOT NULL,\
         branch TEXT NOT NULL,\
         pr_number INTEGER,\
         pr_url TEXT,\
         head_sha TEXT,\
         state TEXT NOT NULL,\
         checks_json TEXT NOT NULL DEFAULT '[]',\
         review_id INTEGER,\
         review_state TEXT,\
         review_body TEXT,\
         feedback_json TEXT NOT NULL DEFAULT '[]',\
         decision TEXT,\
         decision_source TEXT,\
         merged_commit_sha TEXT,\
         updated_at_ms INTEGER NOT NULL\
     );\
     CREATE TABLE review_decisions (\
         task_id TEXT NOT NULL REFERENCES tasks(id),\
         candidate_sha TEXT NOT NULL,\
         review_id INTEGER NOT NULL,\
         review_state TEXT NOT NULL,\
         body TEXT NOT NULL,\
         feedback_json TEXT NOT NULL,\
         decision TEXT,\
         decision_source TEXT,\
         wake_started_at_ms INTEGER,\
         repair_activation INTEGER,\
         created_at_ms INTEGER NOT NULL,\
         updated_at_ms INTEGER NOT NULL,\
         PRIMARY KEY (task_id, candidate_sha, review_id)\
     );\
     CREATE INDEX decisions_by_task ON review_decisions(task_id, candidate_sha);";

/// Resolve `--state-dir`, then `USINE_STATE_DIR`, then the Usine state root.
pub fn resolve_state_dir(
    explicit: Option<PathBuf>,
    get_env: impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Some(path) = non_empty(get_env(STATE_DIR_ENV)) {
        return Ok(PathBuf::from(path));
    }
    if let Some(state_home) = non_empty(get_env("XDG_STATE_HOME")) {
        return Ok(PathBuf::from(state_home).join("usine"));
    }
    if let Some(home) = non_empty(get_env("HOME")) {
        return Ok(PathBuf::from(home).join(".local/state/usine"));
    }
    Err(Error::StateDirectoryUnavailable)
}

fn non_empty(value: Option<OsString>) -> Option<OsString> {
    value.filter(|candidate| !candidate.is_empty())
}

pub fn database_path(state_dir: &Path) -> PathBuf {
    state_dir.join(DATABASE_FILE)
}

/// Create and canonicalize the state directory before any path is derived from
/// it. A relative `--state-dir` must not reach Git or an implementer cwd.
pub fn prepare_state_dir(state_dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(state_dir).map_err(|source| Error::Io {
        action: "create state directory",
        path: state_dir.to_path_buf(),
        source,
    })?;
    fs::canonicalize(state_dir).map_err(|source| Error::Io {
        action: "canonicalize state directory",
        path: state_dir.to_path_buf(),
        source,
    })
}

pub fn open(state_dir: &Path) -> Result<Connection> {
    let state_dir = prepare_state_dir(state_dir)?;
    let path = database_path(&state_dir);
    reject_symlink_leaf(&path)?;

    let connection = Connection::open(&path)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    initialize(&connection, &path)?;
    Ok(connection)
}

/// The fixed leaf is the only database this binary opens. Refuse a symlink
/// rather than following it into some other file.
fn reject_symlink_leaf(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(Error::DatabaseLeafSymlink(path.to_path_buf()))
        }
        Ok(_) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(Error::Io {
            action: "inspect database leaf",
            path: path.to_path_buf(),
            source,
        }),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SchemaState {
    Empty,
    UpgradeFromV1,
    UpgradeFromV2,
    Current,
}

fn inspect_schema(connection: &Connection, path: &Path) -> Result<SchemaState> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(Error::DatabaseVersion {
            path: path.to_path_buf(),
            found: version,
        });
    }

    match version {
        0 => {
            let foreign_tables: i64 = connection.query_row(
                "SELECT count(*) FROM sqlite_master \
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                [],
                |row| row.get(0),
            )?;
            if foreign_tables != 0 {
                return Err(Error::UnrecognizedDatabase(path.to_path_buf()));
            }
            Ok(SchemaState::Empty)
        }
        1 => {
            expect_exact_tables(
                connection,
                path,
                &["repositories", "tasks", "repository_leases"],
            )?;
            Ok(SchemaState::UpgradeFromV1)
        }
        2 => {
            expect_exact_tables(
                connection,
                path,
                &[
                    "repositories",
                    "tasks",
                    "repository_leases",
                    "task_activations",
                    "task_checks",
                ],
            )?;
            Ok(SchemaState::UpgradeFromV2)
        }
        _ => {
            expect_exact_tables(
                connection,
                path,
                &[
                    "repositories",
                    "tasks",
                    "repository_leases",
                    "task_activations",
                    "task_checks",
                    "task_deliveries",
                    "review_decisions",
                ],
            )?;
            Ok(SchemaState::Current)
        }
    }
}

fn expect_exact_tables(connection: &Connection, path: &Path, tables: &[&str]) -> Result<()> {
    let all_tables: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master \
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        [],
        |row| row.get(0),
    )?;
    let expected = i64::try_from(tables.len()).unwrap_or(i64::MAX);
    if all_tables != expected {
        return Err(Error::UnrecognizedDatabase(path.to_path_buf()));
    }
    let encoded = serde_json::to_string(tables).map_err(|source| Error::Json {
        action: "encode owned table names",
        path: "<memory>".into(),
        source,
    })?;
    let known_tables: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master \
         WHERE type = 'table' AND name IN (SELECT value FROM json_each(?1))",
        [encoded],
        |row| row.get(0),
    )?;
    if known_tables != expected {
        return Err(Error::UnrecognizedDatabase(path.to_path_buf()));
    }
    Ok(())
}

fn initialize(connection: &Connection, path: &Path) -> Result<()> {
    let transaction = Transaction::new_unchecked(connection, TransactionBehavior::Immediate)?;
    match inspect_schema(&transaction, path)? {
        SchemaState::Current => {
            transaction.commit()?;
            Ok(())
        }
        SchemaState::UpgradeFromV1 => {
            transaction.execute_batch(MIGRATION_V1_TO_V2)?;
            transaction.execute_batch(MIGRATION_V2_TO_V3)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            transaction.commit()?;
            Ok(())
        }
        SchemaState::UpgradeFromV2 => {
            transaction.execute_batch(MIGRATION_V2_TO_V3)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            transaction.commit()?;
            Ok(())
        }
        SchemaState::Empty => {
            transaction.execute_batch(SCHEMA)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            transaction.commit()?;
            Ok(())
        }
    }
}

pub fn now_ms() -> Result<i64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(Error::Clock)?;
    i64::try_from(elapsed.as_millis()).map_err(|_| Error::ClockRange)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    #[test]
    fn default_state_dir_uses_the_usine_state_root() {
        let path = resolve_state_dir(None, |name| match name {
            "XDG_STATE_HOME" => Some(OsString::from("/state")),
            _ => None,
        })
        .expect("path resolves");
        assert_eq!(path, PathBuf::from("/state/usine"));
    }

    #[test]
    fn explicit_state_dir_wins() {
        let path = resolve_state_dir(Some(PathBuf::from("/explicit")), |name| match name {
            "USINE_STATE_DIR" => Some(OsString::from("/environment")),
            _ => None,
        })
        .expect("path resolves");
        assert_eq!(path, PathBuf::from("/explicit"));
    }

    #[test]
    fn fixed_leaf_is_separate_from_the_typescript_database() {
        assert_eq!(
            database_path(Path::new("/state")),
            PathBuf::from("/state/usine-v2.sqlite3")
        );
        assert_ne!(DATABASE_FILE, "usine.sqlite");
        assert_eq!(SCHEMA_VERSION, 3);
    }

    #[test]
    fn relative_state_directory_is_canonicalized_before_use() {
        let unique = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let relative = PathBuf::from(format!(
            "target/usine-relative-state-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&relative);
        let canonical = prepare_state_dir(&relative).expect("canonical state directory");
        assert!(canonical.is_absolute());
        assert_eq!(
            canonical,
            fs::canonicalize(&relative).expect("canonical relative path")
        );
        assert!(database_path(&canonical).is_absolute());
        fs::remove_dir_all(&relative).expect("cleanup relative state");
    }

    #[test]
    fn missing_state_locations_fail() {
        let error = resolve_state_dir(None, no_env).expect_err("state root must be required");
        assert_eq!(error.code(), "state_directory_unavailable");
    }
}
