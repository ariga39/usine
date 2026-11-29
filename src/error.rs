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
    DatabaseLeafSymlink(PathBuf),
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
    ChecksNotConfigured(String),
    NotGitRepository {
        path: PathBuf,
        detail: String,
    },
    Git {
        action: &'static str,
        detail: String,
    },
    Herdr {
        action: &'static str,
        detail: String,
    },
    TerminalOwnershipMismatch {
        terminal: String,
        detail: String,
    },
    ActivationNotFound(String),
    ActivationRunning(String),
    ActivationStateChanged(String),
    NoRunningActivation(String),
    DirtyWorktree(PathBuf),
    EmptyCandidate {
        task_id: String,
        base_sha: String,
    },
    CandidateNotDescendant {
        base_sha: String,
        candidate_sha: String,
    },
    CandidateRetainFailed {
        candidate_sha: String,
        detail: String,
    },
    ChecksFailed(String),
    CheckModifiedCandidate(String),
    ActivationTimeout {
        task_id: String,
        seconds: u64,
    },
    ImplementerUnavailable(String),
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
            Self::DatabaseLeafSymlink(_) => "database_leaf_symlink",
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
            Self::ChecksNotConfigured(_) => "checks_not_configured",
            Self::NotGitRepository { .. } => "not_git_repository",
            Self::Git { .. } => "git_error",
            Self::Herdr { .. } => "hc_error",
            Self::TerminalOwnershipMismatch { .. } => "terminal_ownership_mismatch",
            Self::ActivationNotFound(_) => "activation_not_found",
            Self::ActivationRunning(_) => "activation_running",
            Self::ActivationStateChanged(_) => "activation_state_changed",
            Self::NoRunningActivation(_) => "no_running_activation",
            Self::DirtyWorktree(_) => "dirty_worktree",
            Self::EmptyCandidate { .. } => "empty_candidate",
            Self::CandidateNotDescendant { .. } => "candidate_not_descendant",
            Self::CandidateRetainFailed { .. } => "candidate_retain_failed",
            Self::ChecksFailed(_) => "checks_failed",
            Self::CheckModifiedCandidate(_) => "check_modified_candidate",
            Self::ActivationTimeout { .. } => "activation_timeout",
            Self::ImplementerUnavailable(_) => "implementer_unavailable",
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
                "set HOME or XDG_STATE_HOME, or pass --state-dir, to select the Rust state directory"
            ),
            Self::DatabaseLeafSymlink(path) => write!(
                formatter,
                "{} is a symlink; the fixed Rust v2 database leaf must not be a symlink",
                path.display()
            ),
            Self::UnrecognizedDatabase(path) => write!(
                formatter,
                "{} is not a compatible Rust v2 database; choose another state directory",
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
            Self::ChecksNotConfigured(repository_id) => write!(
                formatter,
                "repository {repository_id} has no projectCheck; register one before activating a Task"
            ),
            Self::NotGitRepository { path, detail } => write!(
                formatter,
                "{} is not a usable Git repository: {detail}",
                path.display()
            ),
            Self::Git { action, detail } => write!(formatter, "git {action} failed: {detail}"),
            Self::Herdr { action, detail } => write!(formatter, "hc {action} failed: {detail}"),
            Self::TerminalOwnershipMismatch { terminal, detail } => {
                write!(formatter, "refusing to touch terminal {terminal}: {detail}")
            }
            Self::ActivationNotFound(task_id) => {
                write!(formatter, "task {task_id} has no implementer activation")
            }
            Self::ActivationRunning(task_id) => {
                write!(
                    formatter,
                    "task {task_id} already has a running implementer activation"
                )
            }
            Self::ActivationStateChanged(task_id) => write!(
                formatter,
                "task {task_id} activation changed concurrently; retry the command"
            ),
            Self::NoRunningActivation(task_id) => {
                write!(
                    formatter,
                    "task {task_id} has no running implementer activation"
                )
            }
            Self::DirtyWorktree(path) => write!(
                formatter,
                "implementer worktree {} is not clean; commit or remove the pending changes",
                path.display()
            ),
            Self::EmptyCandidate { task_id, base_sha } => write!(
                formatter,
                "implementer for task {task_id} produced no commit on {base_sha}"
            ),
            Self::CandidateNotDescendant {
                base_sha,
                candidate_sha,
            } => write!(
                formatter,
                "candidate {candidate_sha} does not descend from base {base_sha}"
            ),
            Self::CandidateRetainFailed {
                candidate_sha,
                detail,
            } => write!(
                formatter,
                "candidate {candidate_sha} was not retained by a task ref: {detail}"
            ),
            Self::ChecksFailed(task_id) => {
                write!(
                    formatter,
                    "one or more host checks failed for task {task_id}"
                )
            }
            Self::CheckModifiedCandidate(detail) => write!(
                formatter,
                "a host check changed the frozen Candidate checkout: {detail}"
            ),
            Self::ActivationTimeout { task_id, seconds } => write!(
                formatter,
                "task {task_id} activation exceeded {seconds} seconds"
            ),
            Self::ImplementerUnavailable(detail) => {
                write!(
                    formatter,
                    "no sandboxed implementer CLI is available: {detail}"
                )
            }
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
