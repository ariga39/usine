//! The Rust SQLite file boundary.
//!
//! R1-1 never opens the TypeScript database. The default Rust location is its
//! own `usine-v2` state directory, and the legacy file name is rejected even
//! when supplied explicitly.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use crate::error::{Error, Result};

pub const DEFAULT_DB_FILE: &str = "usine-v2.sqlite3";
pub const LEGACY_DB_FILE: &str = "usine.sqlite";
pub const DATABASE_PATH_ENV: &str = "USINE_V2_DB";
pub const SCHEMA_VERSION: i64 = 1;

const SCHEMA: &str = r#"
CREATE TABLE repositories (
    id              TEXT PRIMARY KEY,
    path            TEXT NOT NULL UNIQUE,
    owner           TEXT NOT NULL,
    name            TEXT NOT NULL,
    base_branch     TEXT NOT NULL,
    registered_at_ms INTEGER NOT NULL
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

CREATE INDEX tasks_by_repository ON tasks(repository_id);
"#;

/// Resolve `--db`, then `USINE_V2_DB`, then the XDG state directory.
pub fn resolve_database_path(
    explicit: Option<PathBuf>,
    get_env: impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf> {
    let path = if let Some(path) = explicit {
        path
    } else if let Some(path) = non_empty(get_env(DATABASE_PATH_ENV)) {
        PathBuf::from(path)
    } else if let Some(state_home) = non_empty(get_env("XDG_STATE_HOME")) {
        PathBuf::from(state_home)
            .join("usine-v2")
            .join(DEFAULT_DB_FILE)
    } else if let Some(home) = non_empty(get_env("HOME")) {
        PathBuf::from(home)
            .join(".local/state/usine-v2")
            .join(DEFAULT_DB_FILE)
    } else {
        return Err(Error::StateDirectoryUnavailable);
    };
    validate_rust_database_path(&path)?;
    Ok(path)
}

fn non_empty(value: Option<OsString>) -> Option<OsString> {
    value.filter(|candidate| !candidate.is_empty())
}

pub fn validate_rust_database_path(path: &Path) -> Result<()> {
    if path.file_name().is_some_and(|name| name == LEGACY_DB_FILE) {
        return Err(Error::LegacyDatabasePath(path.to_path_buf()));
    }
    Ok(())
}

pub fn open(path: &Path) -> Result<Connection> {
    guard_database_path(path)?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|source| Error::Io {
            action: "create database directory",
            path: parent.to_path_buf(),
            source,
        })?;
    }

    preflight_existing_database(path)?;

    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    initialize(&connection, path)?;
    Ok(connection)
}

/// Reject the TypeScript file name and symlink aliases that resolve to it
/// before SQLite sees the path.
fn guard_database_path(path: &Path) -> Result<()> {
    validate_rust_database_path(path)?;

    let mut candidate = path.to_path_buf();
    for _ in 0..16 {
        let metadata = match fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => break,
            Err(source) => {
                return Err(Error::Io {
                    action: "inspect database path",
                    path: candidate,
                    source,
                });
            }
        };
        if !metadata.file_type().is_symlink() {
            break;
        }
        let target = fs::read_link(&candidate).map_err(|source| Error::Io {
            action: "resolve database symlink",
            path: candidate.clone(),
            source,
        })?;
        let parent = candidate
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_path_buf();
        candidate = if target.is_absolute() {
            target
        } else {
            parent.join(target)
        };
        validate_rust_database_path(&candidate)?;
    }

    if let Ok(resolved) = fs::canonicalize(&candidate) {
        validate_rust_database_path(&resolved)?;
    }
    Ok(())
}

/// Inspect an existing file without write access. A foreign or newer database
/// is rejected before the read-write connection is opened, so its bytes and
/// journal mode remain untouched.
fn preflight_existing_database(path: &Path) -> Result<()> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(Error::Io {
                action: "inspect database path",
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !metadata.is_file() || metadata.len() == 0 {
        return Ok(());
    }

    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    inspect_schema(&connection, path)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SchemaState {
    Empty,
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

    if version == SCHEMA_VERSION {
        let owned_tables: i64 = connection.query_row(
            "SELECT count(*) FROM sqlite_master \
             WHERE type = 'table' AND name IN ('repositories', 'tasks', 'repository_leases')",
            [],
            |row| row.get(0),
        )?;
        let all_tables: i64 = connection.query_row(
            "SELECT count(*) FROM sqlite_master \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )?;
        if owned_tables != 3 || all_tables != 3 {
            return Err(Error::UnrecognizedDatabase(path.to_path_buf()));
        }
        return Ok(SchemaState::Current);
    }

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

fn initialize(connection: &Connection, path: &Path) -> Result<()> {
    let transaction = Transaction::new_unchecked(connection, TransactionBehavior::Immediate)?;
    match inspect_schema(&transaction, path)? {
        SchemaState::Current => {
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
    fn legacy_file_name_is_rejected_before_opening() {
        let error = resolve_database_path(Some(PathBuf::from("/tmp/usine.sqlite")), no_env)
            .expect_err("legacy path must fail");
        assert_eq!(error.code(), "legacy_database_path");
    }

    #[test]
    fn default_path_is_separate_from_the_typescript_file() {
        let path = resolve_database_path(None, |name| match name {
            "XDG_STATE_HOME" => Some(OsString::from("/state")),
            _ => None,
        })
        .expect("path resolves");
        assert_eq!(path, PathBuf::from("/state/usine-v2").join(DEFAULT_DB_FILE));
        assert_ne!(path.file_name().unwrap(), LEGACY_DB_FILE);
    }
}
