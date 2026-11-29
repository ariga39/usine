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
    TrustNotConfigured(String),
    DeliveryRequiresCheckedCandidate(String),
    RepairRequiresCheckedCandidate(String),
    GitPushRejected {
        detail: String,
    },
    Forge {
        action: &'static str,
        detail: String,
    },
    ForgeEffectUnknown {
        action: &'static str,
        detail: String,
    },
    AmbiguousPullRequest {
        branch: String,
        count: usize,
    },
    PullRequestHeadMismatch {
        expected: String,
        observed: String,
    },
    PullRequestClosed {
        number: i64,
        state: String,
    },
    MergedPullRequestMismatch {
        detail: String,
    },
    ReviewPending {
        task_id: String,
        head_sha: String,
    },
    ReviewOverflow {
        task_id: String,
    },
    ReviewFeedbackOverflow {
        task_id: String,
        review_id: i64,
    },
    DeliveryChecksPending {
        task_id: String,
    },
    DeliveryChecksFailed {
        task_id: String,
    },
    DeliveryChecksMissing {
        task_id: String,
    },
    CheckObservationOverflow {
        task_id: String,
    },
    DecisionPending {
        task_id: String,
        candidate_sha: String,
        review_id: i64,
    },
    ReviewDecisionNotFound {
        task_id: String,
        candidate_sha: String,
        review_id: i64,
    },
    ReviewDecisionNotRequired {
        task_id: String,
        candidate_sha: String,
        review_id: i64,
    },
    ReviewDecisionConflict {
        task_id: String,
        candidate_sha: String,
        review_id: i64,
        existing: &'static str,
    },
    InvalidReviewDecision(String),
    OrchestratorUnavailable(String),
    OrchestratorFailed(String),
    MergeRefused {
        detail: String,
    },
    InvalidListenAddress(String),
    Http {
        detail: String,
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
            Self::TrustNotConfigured(_) => "trust_not_configured",
            Self::DeliveryRequiresCheckedCandidate(_) => "delivery_requires_checked_candidate",
            Self::RepairRequiresCheckedCandidate(_) => "repair_requires_checked_candidate",
            Self::GitPushRejected { .. } => "git_push_rejected",
            Self::Forge { .. } => "forge_error",
            Self::ForgeEffectUnknown { .. } => "forge_effect_unknown",
            Self::AmbiguousPullRequest { .. } => "ambiguous_pull_request",
            Self::PullRequestHeadMismatch { .. } => "pull_request_head_mismatch",
            Self::PullRequestClosed { .. } => "pull_request_closed",
            Self::MergedPullRequestMismatch { .. } => "merged_pull_request_mismatch",
            Self::ReviewPending { .. } => "review_pending",
            Self::ReviewOverflow { .. } => "review_overflow",
            Self::ReviewFeedbackOverflow { .. } => "review_feedback_overflow",
            Self::DeliveryChecksPending { .. } => "delivery_checks_pending",
            Self::DeliveryChecksFailed { .. } => "delivery_checks_failed",
            Self::DeliveryChecksMissing { .. } => "delivery_checks_missing",
            Self::CheckObservationOverflow { .. } => "check_observation_overflow",
            Self::DecisionPending { .. } => "decision_pending",
            Self::ReviewDecisionNotFound { .. } => "review_decision_not_found",
            Self::ReviewDecisionNotRequired { .. } => "review_decision_not_required",
            Self::ReviewDecisionConflict { .. } => "review_decision_conflict",
            Self::InvalidReviewDecision(_) => "invalid_review_decision",
            Self::OrchestratorUnavailable(_) => "orchestrator_unavailable",
            Self::OrchestratorFailed(_) => "orchestrator_failed",
            Self::MergeRefused { .. } => "merge_refused",
            Self::InvalidListenAddress(_) => "invalid_listen_address",
            Self::Http { .. } => "http_error",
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
            Self::TrustNotConfigured(repository_id) => write!(
                formatter,
                "repository {repository_id} has no trusted native review configuration; delivery is blocked"
            ),
            Self::DeliveryRequiresCheckedCandidate(task_id) => write!(
                formatter,
                "task {task_id} has no checked Candidate; run activate and settle before delivery"
            ),
            Self::RepairRequiresCheckedCandidate(task_id) => write!(
                formatter,
                "task {task_id} can only start a repair from its latest checked Candidate"
            ),
            Self::GitPushRejected { detail } => {
                write!(formatter, "Git push was rejected: {detail}")
            }
            Self::Forge { action, detail } => {
                write!(formatter, "GitHub {action} failed: {detail}")
            }
            Self::ForgeEffectUnknown { action, detail } => write!(
                formatter,
                "GitHub {action} returned an unknown effect; re-run delivery to reconcile: {detail}"
            ),
            Self::AmbiguousPullRequest { branch, count } => write!(
                formatter,
                "branch {branch} has {count} open pull requests; exactly one is required"
            ),
            Self::PullRequestHeadMismatch { expected, observed } => write!(
                formatter,
                "pull request head {observed} does not match Candidate {expected}"
            ),
            Self::PullRequestClosed { number, state } => {
                write!(formatter, "pull request {number} is {state}, not open")
            }
            Self::MergedPullRequestMismatch { detail } => write!(
                formatter,
                "merged pull request does not match the persisted authorized Candidate: {detail}"
            ),
            Self::ReviewPending { task_id, head_sha } => write!(
                formatter,
                "no trusted native review for task {task_id} at PR head {head_sha}; checks alone cannot approve delivery"
            ),
            Self::ReviewOverflow { task_id } => write!(
                formatter,
                "native review observation for task {task_id} exceeded the bounded page; delivery fails closed"
            ),
            Self::ReviewFeedbackOverflow { task_id, review_id } => write!(
                formatter,
                "inline feedback for task {task_id} review {review_id} exceeded the bounded set; delivery fails closed"
            ),
            Self::DeliveryChecksPending { task_id } => write!(
                formatter,
                "selected CI checks for task {task_id} are still pending"
            ),
            Self::DeliveryChecksFailed { task_id } => {
                write!(formatter, "selected CI checks for task {task_id} failed")
            }
            Self::DeliveryChecksMissing { task_id } => write!(
                formatter,
                "selected CI checks for task {task_id} are missing at the PR head"
            ),
            Self::CheckObservationOverflow { task_id } => write!(
                formatter,
                "CI check observation for task {task_id} exceeded the bounded page; delivery fails closed"
            ),
            Self::DecisionPending {
                task_id,
                candidate_sha,
                review_id,
            } => write!(
                formatter,
                "review {review_id} for task {task_id} at {candidate_sha} is awaiting an orchestrator or operator decision"
            ),
            Self::ReviewDecisionNotFound {
                task_id,
                candidate_sha,
                review_id,
            } => write!(
                formatter,
                "no actionable review {review_id} for task {task_id} at {candidate_sha}"
            ),
            Self::ReviewDecisionNotRequired {
                task_id,
                candidate_sha,
                review_id,
            } => write!(
                formatter,
                "review {review_id} for task {task_id} at {candidate_sha} already has a policy decision"
            ),
            Self::ReviewDecisionConflict {
                task_id,
                candidate_sha,
                review_id,
                existing,
            } => write!(
                formatter,
                "review {review_id} for task {task_id} at {candidate_sha} already decided {existing}"
            ),
            Self::InvalidReviewDecision(message) => {
                write!(formatter, "invalid review decision: {message}")
            }
            Self::OrchestratorUnavailable(detail) => write!(
                formatter,
                "no responsible orchestrator wake is available: {detail}"
            ),
            Self::OrchestratorFailed(detail) => {
                write!(formatter, "responsible orchestrator wake failed: {detail}")
            }
            Self::MergeRefused { detail } => {
                write!(
                    formatter,
                    "GitHub refused the expected-head merge: {detail}"
                )
            }
            Self::InvalidListenAddress(detail) => {
                write!(formatter, "invalid loopback listen address: {detail}")
            }
            Self::Http { detail } => write!(formatter, "HTTP request failed: {detail}"),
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
