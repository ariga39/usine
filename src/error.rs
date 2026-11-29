//! Typed failures with stable CLI codes.
//!
//! Every failure that reaches the CLI carries one `usine` error code and a
//! bounded message. The code is part of the observable command surface.

use std::fmt;
use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    Json {
        action: &'static str,
        path: PathBuf,
        source: serde_json::Error,
    },
    Database(rusqlite::Error),
    CorruptState(String),
    Clock(std::time::SystemTimeError),
    ClockRange,
    StateDirectoryUnavailable,
    LegacyDatabasePath(PathBuf),
    UnrecognizedDatabase(PathBuf),
    DatabaseVersion {
        path: PathBuf,
        found: i64,
    },
    InvalidRegistration(String),
    InvalidTaskContract(String),
    RepositoryNotFound(String),
    RepositoryConflict {
        id: String,
        detail: &'static str,
    },
    RepositoryPathConflict {
        path: PathBuf,
        existing_id: String,
    },
    TaskNotFound(String),
    TaskConflict(String),
    RepositoryBusy {
        repository_id: String,
        holder_task_id: String,
    },
}

impl Error {
    /// Stable, machine-readable failure code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io { .. } => "io_error",
            Self::Json { .. } => "invalid_json",
            Self::Database(_) => "database_error",
            Self::CorruptState(_) => "corrupt_state",
            Self::Clock(_) | Self::ClockRange => "clock_error",
            Self::StateDirectoryUnavailable => "state_directory_unavailable",
            Self::LegacyDatabasePath(_) => "legacy_database_path",
            Self::UnrecognizedDatabase(_) => "unrecognized_database",
            Self::DatabaseVersion { .. } => "database_version",
            Self::InvalidRegistration(_) => "invalid_registration",
            Self::InvalidTaskContract(_) => "invalid_task_contract",
            Self::RepositoryNotFound(_) => "repository_not_found",
            Self::RepositoryConflict { .. } => "repository_conflict",
            Self::RepositoryPathConflict { .. } => "repository_path_conflict",
            Self::TaskNotFound(_) => "task_not_found",
            Self::TaskConflict(_) => "task_conflict",
            Self::RepositoryBusy { .. } => "repository_busy",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                action,
                path,
                source,
            } => write!(formatter, "cannot {action} {}: {source}", path.display()),
            Self::Json {
                action,
                path,
                source,
            } => write!(formatter, "cannot {action} {}: {source}", path.display()),
            Self::Database(source) => write!(formatter, "database failure: {source}"),
            Self::CorruptState(message) => {
                write!(formatter, "persisted state is invalid: {message}")
            }
            Self::Clock(source) => write!(formatter, "system clock failure: {source}"),
            Self::ClockRange => write!(
                formatter,
                "system clock value is outside the supported range"
            ),
            Self::StateDirectoryUnavailable => write!(
                formatter,
                "set HOME or XDG_STATE_HOME, or pass --db, to select the Rust state database"
            ),
            Self::LegacyDatabasePath(path) => write!(
                formatter,
                "{} is the TypeScript database name; choose a separate Rust database path",
                path.display()
            ),
            Self::UnrecognizedDatabase(path) => write!(
                formatter,
                "{} contains tables that this Rust database does not own; choose a new database path",
                path.display()
            ),
            Self::DatabaseVersion { path, found } => write!(
                formatter,
                "{} has unsupported database version {found}",
                path.display()
            ),
            Self::InvalidRegistration(message) => {
                write!(formatter, "invalid repository registration: {message}")
            }
            Self::InvalidTaskContract(message) => {
                write!(formatter, "invalid task contract: {message}")
            }
            Self::RepositoryNotFound(id) => write!(formatter, "repository {id} is not registered"),
            Self::RepositoryConflict { id, detail } => {
                write!(formatter, "repository {id} already exists with {detail}")
            }
            Self::RepositoryPathConflict { path, existing_id } => write!(
                formatter,
                "path {} is already registered as repository {existing_id}",
                path.display()
            ),
            Self::TaskNotFound(id) => write!(formatter, "task {id} is not admitted"),
            Self::TaskConflict(id) => write!(
                formatter,
                "task {id} already exists with a different contract; task contracts are immutable"
            ),
            Self::RepositoryBusy {
                repository_id,
                holder_task_id,
            } => write!(
                formatter,
                "repository {repository_id} already has writer task {holder_task_id}"
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Json { source, .. } => Some(source),
            Self::Database(source) => Some(source),
            Self::Clock(source) => Some(source),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(source: rusqlite::Error) -> Self {
        Self::Database(source)
    }
}
