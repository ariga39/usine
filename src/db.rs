//! The Rust SQLite file boundary.
//!
//! R1-1 never opens the TypeScript database. The default Rust location is its
//! own `usine-v2` state directory, and the legacy file name is rejected even
//! when supplied explicitly.

use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::error::{Error, Result};

pub const DEFAULT_DB_FILE: &str = "usine-v2.sqlite3";
pub const LEGACY_DB_FILE: &str = "usine.sqlite";
pub const DATABASE_PATH_ENV: &str = "USINE_V2_DB";
pub const SCHEMA_VERSION: i64 = 1;
/// SQLite's persistent application marker for a Rust v2 database ("USNE").
pub const APPLICATION_ID: i32 = 0x5553_4E45;
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
const SQLITE_HEADER_LEN: usize = 100;
const APPLICATION_ID_OFFSET: usize = 68;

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
    ensure_owned_or_new(path)?;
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

    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    initialize(&connection, path)?;
    Ok(connection)
}

/// Reject the TypeScript file name and symlink aliases before SQLite sees the
/// path. A symlink with a missing target is rejected rather than followed, so
/// opening a database cannot create that target.
fn guard_database_path(path: &Path) -> Result<()> {
    validate_rust_database_path(path)?;

    match fs::canonicalize(path) {
        Ok(resolved) => validate_rust_database_path(&resolved),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_symlink() => Err(Error::Io {
                    action: "resolve database symlink",
                    path: path.to_path_buf(),
                    source,
                }),
                Ok(_) => Ok(()),
                Err(metadata_source) if metadata_source.kind() == std::io::ErrorKind::NotFound => {
                    Ok(())
                }
                Err(metadata_source) => Err(Error::Io {
                    action: "inspect database path",
                    path: path.to_path_buf(),
                    source: metadata_source,
                }),
            }
        }
        Err(source) => Err(Error::Io {
            action: "resolve database path",
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Read only SQLite's file header. A foreign or WIP database is rejected
/// without opening SQLite, so a hot journal is never rolled back on its behalf.
/// An owned database proceeds to the read-write open, where SQLite performs its
/// normal recovery.
fn ensure_owned_or_new(path: &Path) -> Result<()> {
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
    if metadata.len() < SQLITE_HEADER_LEN as u64 {
        return Err(Error::UnrecognizedDatabase(path.to_path_buf()));
    }

    let mut file = fs::File::open(path).map_err(|source| Error::Io {
        action: "open database for ownership check",
        path: path.to_path_buf(),
        source,
    })?;
    let mut header = [0_u8; SQLITE_HEADER_LEN];
    file.read_exact(&mut header).map_err(|source| Error::Io {
        action: "read database header",
        path: path.to_path_buf(),
        source,
    })?;

    if header.get(..SQLITE_HEADER.len()) != Some(SQLITE_HEADER.as_slice()) {
        return Err(Error::UnrecognizedDatabase(path.to_path_buf()));
    }
    let application_id = i32::from_be_bytes([
        header[APPLICATION_ID_OFFSET],
        header[APPLICATION_ID_OFFSET + 1],
        header[APPLICATION_ID_OFFSET + 2],
        header[APPLICATION_ID_OFFSET + 3],
    ]);
    if application_id != APPLICATION_ID {
        return Err(Error::UnrecognizedDatabase(path.to_path_buf()));
    }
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
            transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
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
