use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use reqwest::{Client, Method};
use serde_json::{Value, json};

use crate::daemon::{self, DaemonMode, SOCKET_FILE};
use crate::error::{Error, Result};
use crate::store::ManualRun;

#[derive(Debug, Parser)]
#[command(name = "usine", version, about = "Usine local delivery coordinator")]
pub struct Cli {
    /// State directory holding usine.lock, usine.sock, and usine-v3.sqlite.
    #[arg(long, global = true, value_name = "PATH")]
    pub state_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the single daemon for the state directory.
    ///
    /// GitHub delivery credentials are read from USINE_GITHUB_TOKEN and stay
    /// inside this host process for REST calls and host `git push`.
    Daemon {
        #[command(subcommand)]
        command: Option<DaemonCommand>,
        /// Select automatic dispatch or on-demand Task runs.
        #[arg(long, value_enum, default_value = "auto")]
        mode: DaemonMode,
        /// Maximum local implementer/verifier CodeJobs running at once.
        #[arg(
            long,
            value_name = "N",
            default_value_t = crate::coordinator::DEFAULT_MAX_CONCURRENT_CODE_JOBS
        )]
        max_concurrent_code_jobs: usize,
    },
    /// Register, configure, and inspect local Git repositories.
    Repository {
        #[command(subcommand)]
        command: RepositoryCommand,
    },
    /// Admit, inspect, run, and cancel Tasks.
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    /// Inspect single-shot CodeJobs.
    Job {
        #[command(subcommand)]
        command: JobCommand,
    },
    /// Publish and inspect immutable Campaign Goals.
    Campaign {
        #[command(subcommand)]
        command: CampaignCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum DaemonCommand {
    /// Show the selected daemon's liveness, identity, and mode.
    Status,
}

#[derive(Debug, Subcommand)]
pub enum RepositoryCommand {
    /// Register one local Git repository.
    Register {
        /// Path inside the repository or one of its linked worktrees.
        path: PathBuf,
    },
    /// List every registered repository with its complete settings.
    List,
    /// Show one registered repository and its complete settings.
    Get {
        /// Durable repository identifier.
        repository_id: i64,
    },
    /// Retry removal of VMs recorded by this repository's pending CodeJobs.
    ///
    /// Clears the cleanup block only after every recorded VM is confirmed absent.
    Cleanup {
        /// Durable repository identifier.
        repository_id: i64,
    },
    /// Update selected repository settings, leaving omitted fields untouched.
    Update {
        /// Durable repository identifier.
        repository_id: i64,
        /// Microsandbox image that runs the implementer and verifier.
        #[arg(long)]
        image: Option<String>,
        /// Clear the configured microsandbox image.
        #[arg(long)]
        clear_image: bool,
        /// Maximum duration of each microVM, in seconds.
        #[arg(long)]
        max_duration_seconds: Option<u64>,
        /// Clear the configured maximum microVM duration.
        #[arg(long)]
        clear_max_duration_seconds: bool,
        /// Command that must pass before acceptance checks run.
        #[arg(long)]
        project_check: Option<String>,
        /// Timeout for the project check, in seconds.
        #[arg(long)]
        project_check_timeout_seconds: Option<u64>,
        /// Clear the configured project check.
        #[arg(long)]
        clear_project_check: bool,
        /// Commit author name used by automatic implementation and repair.
        #[arg(long)]
        author_name: Option<String>,
        /// Clear the configured commit author name.
        #[arg(long)]
        clear_author_name: bool,
        /// Commit author email used by automatic implementation and repair.
        #[arg(long)]
        author_email: Option<String>,
        /// Clear the configured commit author email.
        #[arg(long)]
        clear_author_email: bool,
        /// Implementer executable overriding OpenCode.
        #[arg(long)]
        implementer_command: Option<String>,
        /// One implementer argument; repeat for several arguments.
        #[arg(
            long = "implementer-arg",
            alias = "implementer-args",
            value_name = "ARG",
            allow_hyphen_values = true
        )]
        implementer_arg: Vec<String>,
        /// Clear the implementer command and argument override.
        #[arg(long)]
        clear_implementer: bool,
        /// GitHub repository owner or organization.
        #[arg(long)]
        owner: Option<String>,
        /// Clear the configured GitHub repository owner.
        #[arg(long)]
        clear_owner: bool,
        /// GitHub repository name.
        #[arg(long)]
        name: Option<String>,
        /// Clear the configured GitHub repository name.
        #[arg(long)]
        clear_name: bool,
        /// Registered pull request base branch.
        #[arg(long)]
        base_branch: Option<String>,
        /// Clear the configured pull request base branch.
        #[arg(long)]
        clear_base_branch: bool,
        /// Integration method Usine uses when it merges an approved pull request.
        #[arg(long, value_enum)]
        merge_method: Option<MergeMethodArgument>,
        /// Clear the configured merge method and use the default.
        #[arg(long)]
        clear_merge_method: bool,
        /// Exact GitHub REST reviewer login, including any [bot] suffix;
        /// repeat for several reviewers.
        #[arg(long = "trusted-reviewer", value_name = "LOGIN")]
        trusted_reviewer: Vec<String>,
        /// Clear every configured trusted reviewer.
        #[arg(long)]
        clear_trusted_reviewers: bool,
        /// Selected CI check name; repeat for several checks.
        #[arg(long = "check", value_name = "NAME")]
        check: Vec<String>,
        /// Clear every selected CI check.
        #[arg(long)]
        clear_checks: bool,
        /// Host command that wakes the responsible AI orchestrator for a
        /// COMMENTED-only review.
        #[arg(long)]
        wake_command: Option<String>,
        /// Clear the configured wake command.
        #[arg(long)]
        clear_wake_command: bool,
    },
    /// Update a repository's sandbox and project-check settings.
    Configure {
        /// Durable repository identifier.
        repository_id: i64,
        /// Microsandbox image that runs the implementer and verifier.
        #[arg(long)]
        image: Option<String>,
        /// Clear the configured microsandbox image.
        #[arg(long)]
        clear_image: bool,
        /// Command that must pass before acceptance checks run.
        #[arg(long)]
        project_check: Option<String>,
        /// Timeout for the project check, in seconds.
        #[arg(long)]
        project_check_timeout_seconds: Option<u64>,
        /// Clear the configured project check.
        #[arg(long)]
        clear_project_check: bool,
        /// Maximum duration of each microVM, in seconds.
        #[arg(long)]
        max_duration_seconds: Option<u64>,
        /// Clear the configured maximum microVM duration.
        #[arg(long)]
        clear_max_duration_seconds: bool,
        /// Commit author name used by automatic implementation and repair.
        #[arg(long)]
        author_name: Option<String>,
        /// Clear the configured commit author name.
        #[arg(long)]
        clear_author_name: bool,
        /// Commit author email used by automatic implementation and repair.
        #[arg(long)]
        author_email: Option<String>,
        /// Clear the configured commit author email.
        #[arg(long)]
        clear_author_email: bool,
        /// Implementer executable overriding OpenCode.
        #[arg(long)]
        implementer_command: Option<String>,
        /// One implementer argument; repeat for several arguments.
        #[arg(
            long = "implementer-arg",
            alias = "implementer-args",
            value_name = "ARG",
            allow_hyphen_values = true
        )]
        implementer_arg: Vec<String>,
        /// Clear the implementer command and argument override.
        #[arg(long)]
        clear_implementer: bool,
    },
    /// Show a repository's GitHub delivery settings.
    Delivery {
        /// Durable repository identifier.
        repository_id: i64,
    },
    /// Update a repository's GitHub delivery settings.
    ConfigureDelivery {
        /// Durable repository identifier.
        repository_id: i64,
        /// GitHub repository owner or organization.
        #[arg(long)]
        owner: Option<String>,
        /// Clear the configured GitHub repository owner.
        #[arg(long)]
        clear_owner: bool,
        /// GitHub repository name.
        #[arg(long)]
        name: Option<String>,
        /// Clear the configured GitHub repository name.
        #[arg(long)]
        clear_name: bool,
        /// Registered pull request base branch.
        #[arg(long)]
        base_branch: Option<String>,
        /// Clear the configured pull request base branch.
        #[arg(long)]
        clear_base_branch: bool,
        /// Integration method Usine uses when it merges an approved pull request.
        #[arg(long, value_enum)]
        merge_method: Option<MergeMethodArgument>,
        /// Clear the configured merge method and use the default.
        #[arg(long)]
        clear_merge_method: bool,
        /// Exact GitHub REST reviewer login, including any [bot] suffix;
        /// repeat for several reviewers.
        #[arg(long = "trusted-reviewer", value_name = "LOGIN")]
        trusted_reviewer: Vec<String>,
        /// Clear every configured trusted reviewer.
        #[arg(long)]
        clear_trusted_reviewers: bool,
        /// Selected CI check name; repeat for several checks.
        #[arg(long = "check", value_name = "NAME")]
        check: Vec<String>,
        /// Clear every selected CI check.
        #[arg(long)]
        clear_checks: bool,
        /// Host command that wakes the responsible AI orchestrator for a
        /// COMMENTED-only review.
        #[arg(long)]
        wake_command: Option<String>,
        /// Clear the configured wake command.
        #[arg(long)]
        clear_wake_command: bool,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum MergeMethodArgument {
    Merge,
    Squash,
    Rebase,
}

impl From<MergeMethodArgument> for crate::store::MergeMethod {
    fn from(value: MergeMethodArgument) -> Self {
        match value {
            MergeMethodArgument::Merge => Self::Merge,
            MergeMethodArgument::Squash => Self::Squash,
            MergeMethodArgument::Rebase => Self::Rebase,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum TaskCommand {
    /// Admit one Task against a registered repository.
    Admit {
        /// Durable repository identifier.
        #[arg(long)]
        repository: i64,
        /// Full lowercase Git object name; omit to resolve the remote base.
        #[arg(long)]
        base_sha: Option<String>,
        /// Human-readable Task and pull request title.
        #[arg(long)]
        title: Option<String>,
        /// Free-text implementation instructions.
        #[arg(long)]
        instructions: Option<String>,
        /// Optional acceptance item; repeat for several items.
        #[arg(long = "acceptance", value_name = "ITEM")]
        acceptance: Vec<String>,
        /// Task acceptance check as `ID=COMMAND`; repeat for several checks.
        #[arg(long = "acceptance-check", value_name = "ID=COMMAND")]
        acceptance_check: Vec<String>,
        /// Timeout for each task acceptance check, in seconds.
        #[arg(long, default_value_t = 900)]
        acceptance_check_timeout_seconds: u64,
        /// Authorize an expected-SHA merge once delivery clears.
        #[arg(long)]
        merge: bool,
    },
    /// List every admitted Task.
    List,
    /// Show one Task.
    Get {
        /// Durable Task identifier.
        task_id: i64,
    },
    /// Cancel a queued or active Task.
    Cancel {
        /// Durable Task identifier.
        task_id: i64,
    },
    /// Run one CodeJob and wait for its outcome.
    Run {
        /// Durable Task identifier.
        task_id: i64,
        /// Apply feedback to the verified candidate in manual mode.
        #[arg(long, conflicts_with = "sync_base", value_name = "TEXT")]
        feedback: Option<String>,
        /// Incorporate the registered target branch in manual mode.
        #[arg(long)]
        sync_base: bool,
    },
    /// Verify and adopt the observed external head of a Task's open pull request.
    Verify {
        /// Durable Task identifier.
        task_id: i64,
        /// Exact observed external head SHA.
        #[arg(long, value_name = "SHA")]
        sha: String,
    },
    /// Publish the task's verified candidate in manual mode.
    Publish {
        task_id: i64,
        /// Require this exact candidate commit.
        #[arg(long)]
        sha: Option<String>,
    },
    /// Refresh a task's pull request, checks, and trusted reviews in manual mode.
    Observe {
        task_id: i64,
        /// Maximum seconds to wait for actionable delivery evidence.
        #[arg(long, alias = "wait", default_value_t = 0)]
        wait_seconds: u64,
    },
    /// Merge the task's verified candidate after refreshing delivery evidence.
    Merge {
        task_id: i64,
        /// Require this exact candidate commit.
        #[arg(long)]
        sha: Option<String>,
    },
    /// Record a review, failed-check, or external-head decision for one head.
    Decide {
        /// Durable Task identifier.
        task_id: i64,
        /// Exact reviewed or externally pushed commit SHA bound to the decision.
        #[arg(long)]
        sha: String,
        /// GitHub review identifier bound to the decision; omit for terminal
        /// selected-check failures or an external head.
        #[arg(long)]
        review_id: Option<i64>,
        /// Failed check run identifier from the check-failure wakeup; repeat
        /// for every failed run. Use instead of `--review-id`.
        #[arg(
            long = "failed-run-id",
            value_name = "RUN_ID",
            alias = "failed-run-ids",
            value_delimiter = ','
        )]
        failed_run_ids: Vec<i64>,
        /// What the responsible orchestrator decided.
        #[arg(long, value_enum)]
        decision: DecisionArgument,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum DecisionArgument {
    Repair,
    Merge,
    Adopt,
}

impl From<DecisionArgument> for crate::store::TaskDecision {
    fn from(value: DecisionArgument) -> Self {
        match value {
            DecisionArgument::Repair => Self::Repair,
            DecisionArgument::Merge => Self::Merge,
            DecisionArgument::Adopt => Self::Adopt,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum JobCommand {
    /// Show one CodeJob and its durable check evidence.
    Get {
        /// Durable CodeJob identifier.
        #[arg(
            value_name = "JOB_ID",
            required_unless_present = "task",
            conflicts_with = "task"
        )]
        job_id: Option<i64>,
        /// Durable Task identifier; show that task's latest CodeJob.
        #[arg(long, value_name = "TASK_ID", conflicts_with = "job_id")]
        task: Option<i64>,
    },
}

#[derive(Debug, Subcommand)]
pub enum CampaignCommand {
    /// Publish one immutable Goal and its Task proposals.
    ///
    /// The proposals file contains a JSON array. Each entry names `key`,
    /// `repository_id`, `base_sha`, optional `acceptance` items, optional
    /// `merge` authority, and optional `depends_on` proposal keys.
    Publish {
        /// Durable repository identifier that anchors the Goal.
        #[arg(long)]
        repository: i64,
        /// Full lowercase commit in the anchoring repository; omit to resolve
        /// the current remote base.
        #[arg(long)]
        anchor: Option<String>,
        /// Immutable Goal statement.
        #[arg(long)]
        goal: String,
        /// JSON array of Task proposals.
        #[arg(long, value_name = "PATH")]
        proposals: PathBuf,
    },
    /// List every published Campaign.
    List,
    /// Show one published Campaign and its current proposal states.
    Get {
        /// Durable Campaign identifier.
        campaign_id: i64,
    },
    /// Request one fresh assessment of the current Campaign evidence frontier.
    Checkpoint {
        /// Durable Campaign identifier.
        campaign_id: i64,
    },
    /// Record the responsible orchestrator's assessment for one confirmed wakeup.
    Assess {
        /// Durable Campaign identifier.
        campaign_id: i64,
        /// Exact wakeup trigger from the assessment payload.
        #[arg(long)]
        trigger: Option<String>,
        /// What the responsible orchestrator concluded about the Goal.
        #[arg(long, value_enum)]
        verdict: AssessmentVerdictArgument,
        /// Bounded explanation of the verdict.
        #[arg(long, default_value = "")]
        summary: String,
    },
    /// Append authorized corrective Task proposals without rewriting the Goal.
    Propose {
        /// Durable Campaign identifier.
        campaign_id: i64,
        /// JSON array of Task proposals.
        #[arg(long, value_name = "PATH")]
        proposals: PathBuf,
    },
    /// Abandon one published Campaign, cancelling its active Tasks.
    Abandon {
        /// Durable Campaign identifier.
        campaign_id: i64,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum AssessmentVerdictArgument {
    Satisfied,
    Gaps,
    Inconclusive,
}

impl From<AssessmentVerdictArgument> for crate::store::CampaignVerdict {
    fn from(value: AssessmentVerdictArgument) -> Self {
        match value {
            AssessmentVerdictArgument::Satisfied => Self::Satisfied,
            AssessmentVerdictArgument::Gaps => Self::Gaps,
            AssessmentVerdictArgument::Inconclusive => Self::Inconclusive,
        }
    }
}

pub async fn run(cli: Cli) -> ExitCode {
    match execute(&cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr(), "error: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn execute(cli: &Cli) -> Result<()> {
    let state_dir = cli
        .state_dir
        .as_deref()
        .ok_or_else(|| Error::invalid("--state-dir is required"))?;
    let (method, path, body) = match &cli.command {
        Command::Daemon {
            command,
            mode,
            max_concurrent_code_jobs,
        } => match command {
            None => {
                if *max_concurrent_code_jobs == 0 {
                    return Err(Error::invalid(
                        "max_concurrent_code_jobs must be a positive integer",
                    ));
                }
                return daemon::run(state_dir.to_path_buf(), *max_concurrent_code_jobs, *mode)
                    .await;
            }
            Some(DaemonCommand::Status) => (Method::GET, "/status".to_owned(), None),
        },
        Command::Repository { command } => match command {
            RepositoryCommand::Register { path } => {
                let path = fs::canonicalize(path).map_err(|error| {
                    Error::invalid(format!(
                        "repository path {} is not accessible: {error}",
                        path.display()
                    ))
                })?;
                let path = path
                    .to_str()
                    .ok_or_else(|| Error::invalid("repository path is not UTF-8"))?;
                (
                    Method::POST,
                    "/repositories".to_owned(),
                    Some(json!({ "path": path })),
                )
            }
            RepositoryCommand::List => (Method::GET, "/repositories".to_owned(), None),
            RepositoryCommand::Get { repository_id } => {
                (Method::GET, format!("/repositories/{repository_id}"), None)
            }
            RepositoryCommand::Cleanup { repository_id } => (
                Method::POST,
                format!("/repositories/{repository_id}/cleanup"),
                None,
            ),
            RepositoryCommand::Update {
                repository_id,
                image,
                clear_image,
                max_duration_seconds,
                clear_max_duration_seconds,
                project_check,
                project_check_timeout_seconds,
                clear_project_check,
                author_name,
                clear_author_name,
                author_email,
                clear_author_email,
                implementer_command,
                implementer_arg,
                clear_implementer,
                owner,
                clear_owner,
                name,
                clear_name,
                base_branch,
                clear_base_branch,
                merge_method,
                clear_merge_method,
                trusted_reviewer,
                clear_trusted_reviewers,
                check,
                clear_checks,
                wake_command,
                clear_wake_command,
            } => {
                let mut body = serde_json::Map::new();
                put_optional(
                    &mut body,
                    "image",
                    image.clone().map(Value::String),
                    *clear_image,
                );
                put_optional(
                    &mut body,
                    "max_duration_seconds",
                    max_duration_seconds.map(|value| json!(value)),
                    *clear_max_duration_seconds,
                );
                put_project_check(
                    &mut body,
                    project_check,
                    *project_check_timeout_seconds,
                    *clear_project_check,
                )?;
                put_optional(
                    &mut body,
                    "author_name",
                    author_name.clone().map(Value::String),
                    *clear_author_name,
                );
                put_optional(
                    &mut body,
                    "author_email",
                    author_email.clone().map(Value::String),
                    *clear_author_email,
                );
                put_optional(
                    &mut body,
                    "implementer_command",
                    implementer_command.clone().map(Value::String),
                    *clear_implementer,
                );
                if *clear_implementer {
                    body.insert("implementer_args".to_owned(), Value::Null);
                } else if !implementer_arg.is_empty() {
                    body.insert(
                        "implementer_args".to_owned(),
                        Value::Array(implementer_arg.iter().cloned().map(Value::String).collect()),
                    );
                }
                put_optional(
                    &mut body,
                    "owner",
                    owner.clone().map(Value::String),
                    *clear_owner,
                );
                put_optional(
                    &mut body,
                    "name",
                    name.clone().map(Value::String),
                    *clear_name,
                );
                put_optional(
                    &mut body,
                    "base_branch",
                    base_branch.clone().map(Value::String),
                    *clear_base_branch,
                );
                put_optional(
                    &mut body,
                    "merge_method",
                    merge_method.map(|method| json!(crate::store::MergeMethod::from(method))),
                    *clear_merge_method,
                );
                put_list(
                    &mut body,
                    "trusted_reviewers",
                    trusted_reviewer,
                    *clear_trusted_reviewers,
                );
                put_list(&mut body, "checks", check, *clear_checks);
                put_optional(
                    &mut body,
                    "wake_command",
                    wake_command.clone().map(Value::String),
                    *clear_wake_command,
                );
                (
                    Method::PATCH,
                    format!("/repositories/{repository_id}"),
                    Some(Value::Object(body)),
                )
            }
            RepositoryCommand::Configure {
                repository_id,
                image,
                clear_image,
                project_check,
                project_check_timeout_seconds,
                clear_project_check,
                max_duration_seconds,
                clear_max_duration_seconds,
                author_name,
                clear_author_name,
                author_email,
                clear_author_email,
                implementer_command,
                implementer_arg,
                clear_implementer,
            } => {
                let mut body = serde_json::Map::new();
                put_optional(
                    &mut body,
                    "image",
                    image.clone().map(Value::String),
                    *clear_image,
                );
                put_optional(
                    &mut body,
                    "max_duration_seconds",
                    max_duration_seconds.map(|value| json!(value)),
                    *clear_max_duration_seconds,
                );
                put_project_check(
                    &mut body,
                    project_check,
                    *project_check_timeout_seconds,
                    *clear_project_check,
                )?;
                put_optional(
                    &mut body,
                    "author_name",
                    author_name.clone().map(Value::String),
                    *clear_author_name,
                );
                put_optional(
                    &mut body,
                    "author_email",
                    author_email.clone().map(Value::String),
                    *clear_author_email,
                );
                put_optional(
                    &mut body,
                    "implementer_command",
                    implementer_command.clone().map(Value::String),
                    *clear_implementer,
                );
                if *clear_implementer {
                    body.insert("implementer_args".to_owned(), Value::Null);
                } else if !implementer_arg.is_empty() {
                    body.insert(
                        "implementer_args".to_owned(),
                        Value::Array(implementer_arg.iter().cloned().map(Value::String).collect()),
                    );
                }
                (
                    Method::PATCH,
                    format!("/repositories/{repository_id}"),
                    Some(Value::Object(body)),
                )
            }
            RepositoryCommand::Delivery { repository_id } => (
                Method::GET,
                format!("/repositories/{repository_id}/delivery"),
                None,
            ),
            RepositoryCommand::ConfigureDelivery {
                repository_id,
                owner,
                clear_owner,
                name,
                clear_name,
                base_branch,
                clear_base_branch,
                merge_method,
                clear_merge_method,
                trusted_reviewer,
                clear_trusted_reviewers,
                check,
                clear_checks,
                wake_command,
                clear_wake_command,
            } => {
                let mut body = serde_json::Map::new();
                put_optional(
                    &mut body,
                    "owner",
                    owner.clone().map(Value::String),
                    *clear_owner,
                );
                put_optional(
                    &mut body,
                    "name",
                    name.clone().map(Value::String),
                    *clear_name,
                );
                put_optional(
                    &mut body,
                    "base_branch",
                    base_branch.clone().map(Value::String),
                    *clear_base_branch,
                );
                put_optional(
                    &mut body,
                    "merge_method",
                    merge_method.map(|method| json!(crate::store::MergeMethod::from(method))),
                    *clear_merge_method,
                );
                put_list(
                    &mut body,
                    "trusted_reviewers",
                    trusted_reviewer,
                    *clear_trusted_reviewers,
                );
                put_list(&mut body, "checks", check, *clear_checks);
                put_optional(
                    &mut body,
                    "wake_command",
                    wake_command.clone().map(Value::String),
                    *clear_wake_command,
                );
                (
                    Method::POST,
                    format!("/repositories/{repository_id}/delivery"),
                    Some(Value::Object(body)),
                )
            }
        },
        Command::Task { command } => match command {
            TaskCommand::Admit {
                repository,
                base_sha,
                title,
                instructions,
                acceptance,
                acceptance_check,
                acceptance_check_timeout_seconds,
                merge,
            } => {
                let acceptance_checks =
                    parse_acceptance_checks(acceptance_check, *acceptance_check_timeout_seconds)?;
                (
                    Method::POST,
                    "/tasks".to_owned(),
                    Some(json!({
                        "repository_id": repository,
                        "base_sha": base_sha,
                        "title": title,
                        "instructions": instructions,
                        "acceptance": acceptance,
                        "acceptance_checks": acceptance_checks,
                        "authorization": { "merge": merge },
                    })),
                )
            }
            TaskCommand::List => (Method::GET, "/tasks".to_owned(), None),
            TaskCommand::Get { task_id } => (Method::GET, format!("/tasks/{task_id}"), None),
            TaskCommand::Cancel { task_id } => {
                (Method::POST, format!("/tasks/{task_id}/cancel"), None)
            }
            TaskCommand::Run {
                task_id,
                feedback,
                sync_base,
            } => {
                let run = match (feedback, sync_base) {
                    (Some(feedback), _) => Some(ManualRun::Feedback {
                        feedback: feedback.clone(),
                    }),
                    (None, true) => Some(ManualRun::Sync),
                    (None, false) => None,
                };
                (
                    Method::POST,
                    format!("/tasks/{task_id}/run"),
                    run.map(serde_json::to_value).transpose()?,
                )
            }
            TaskCommand::Verify { task_id, sha } => (
                Method::POST,
                format!("/tasks/{task_id}/run"),
                Some(serde_json::to_value(ManualRun::Verify {
                    head_sha: sha.clone(),
                })?),
            ),
            TaskCommand::Publish { task_id, sha } => (
                Method::POST,
                format!("/tasks/{task_id}/publish"),
                sha.as_ref().map(|sha| json!({ "sha": sha })),
            ),
            TaskCommand::Observe {
                task_id,
                wait_seconds,
            } => (
                Method::POST,
                format!("/tasks/{task_id}/observe"),
                Some(json!({ "wait_seconds": wait_seconds })),
            ),
            TaskCommand::Merge { task_id, sha } => (
                Method::POST,
                format!("/tasks/{task_id}/merge"),
                sha.as_ref().map(|sha| json!({ "sha": sha })),
            ),
            TaskCommand::Decide {
                task_id,
                sha,
                review_id,
                failed_run_ids,
                decision,
            } => (
                Method::POST,
                format!("/tasks/{task_id}/decide"),
                Some(json!({
                    "sha": sha,
                    "review_id": review_id,
                    "failed_run_ids": failed_run_ids,
                    "decision": crate::store::TaskDecision::from(*decision),
                })),
            ),
        },
        Command::Job { command } => match command {
            JobCommand::Get { job_id, task } => match (job_id, task) {
                (Some(job_id), None) => (Method::GET, format!("/jobs/{job_id}"), None),
                (None, Some(task_id)) => (Method::GET, format!("/tasks/{task_id}/job"), None),
                _ => {
                    return Err(Error::invalid(
                        "job get requires either JOB_ID or --task TASK_ID",
                    ));
                }
            },
        },
        Command::Campaign { command } => match command {
            CampaignCommand::Publish {
                repository,
                anchor,
                goal,
                proposals,
            } => {
                let proposals_path = proposals;
                let text = fs::read_to_string(proposals_path.as_path()).map_err(|error| {
                    Error::invalid(format!(
                        "cannot read proposals file {}: {error}",
                        proposals_path.display()
                    ))
                })?;
                let proposals: Value = serde_json::from_str(&text).map_err(|error| {
                    Error::invalid(format!(
                        "proposals file {} must contain a JSON array: {error}",
                        proposals_path.display()
                    ))
                })?;
                if !proposals.is_array() {
                    return Err(Error::invalid(format!(
                        "proposals file {} must contain a JSON array",
                        proposals_path.display()
                    )));
                }
                (
                    Method::POST,
                    "/campaigns".to_owned(),
                    Some(json!({
                        "repository_id": repository,
                        "anchor_sha": anchor,
                        "goal": goal,
                        "proposals": proposals,
                    })),
                )
            }
            CampaignCommand::List => (Method::GET, "/campaigns".to_owned(), None),
            CampaignCommand::Get { campaign_id } => {
                (Method::GET, format!("/campaigns/{campaign_id}"), None)
            }
            CampaignCommand::Checkpoint { campaign_id } => (
                Method::POST,
                format!("/campaigns/{campaign_id}/checkpoint"),
                None,
            ),
            CampaignCommand::Assess {
                campaign_id,
                trigger,
                verdict,
                summary,
            } => (
                Method::POST,
                format!("/campaigns/{campaign_id}/assess"),
                Some(json!({
                    "trigger": trigger,
                    "verdict": crate::store::CampaignVerdict::from(*verdict),
                    "summary": summary,
                })),
            ),
            CampaignCommand::Propose {
                campaign_id,
                proposals,
            } => (
                Method::POST,
                format!("/campaigns/{campaign_id}/proposals"),
                Some(json!({
                    "proposals": read_proposals_array(proposals)?,
                })),
            ),
            CampaignCommand::Abandon { campaign_id } => (
                Method::POST,
                format!("/campaigns/{campaign_id}/abandon"),
                None,
            ),
        },
    };

    let value = request(state_dir, method, &path, body).await?;
    print_json(&value)
}

fn read_proposals_array(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path).map_err(|error| {
        Error::invalid(format!(
            "cannot read proposals file {}: {error}",
            path.display()
        ))
    })?;
    let proposals: Value = serde_json::from_str(&text).map_err(|error| {
        Error::invalid(format!(
            "proposals file {} must contain a JSON array: {error}",
            path.display()
        ))
    })?;
    if !proposals.is_array() {
        return Err(Error::invalid(format!(
            "proposals file {} must contain a JSON array",
            path.display()
        )));
    }
    Ok(proposals)
}

fn put_optional(
    body: &mut serde_json::Map<String, Value>,
    key: &str,
    value: Option<Value>,
    clear: bool,
) {
    if clear {
        body.insert(key.to_owned(), Value::Null);
    } else if let Some(value) = value {
        body.insert(key.to_owned(), value);
    }
}

fn put_list(body: &mut serde_json::Map<String, Value>, key: &str, values: &[String], clear: bool) {
    if clear {
        body.insert(key.to_owned(), Value::Null);
    } else if !values.is_empty() {
        body.insert(
            key.to_owned(),
            Value::Array(values.iter().cloned().map(Value::String).collect()),
        );
    }
}

fn put_project_check(
    body: &mut serde_json::Map<String, Value>,
    command: &Option<String>,
    timeout_seconds: Option<u64>,
    clear: bool,
) -> Result<()> {
    if clear {
        body.insert("project_check".to_owned(), Value::Null);
        return Ok(());
    }
    if command.is_none() && timeout_seconds.is_none() {
        return Ok(());
    }
    let mut check = serde_json::Map::new();
    if let Some(command) = command {
        check.insert("command".to_owned(), Value::String(command.clone()));
    }
    if let Some(seconds) = timeout_seconds {
        check.insert(
            "timeout_ms".to_owned(),
            json!(seconds_to_millis(seconds, "project_check_timeout_seconds")?),
        );
    }
    body.insert("project_check".to_owned(), Value::Object(check));
    Ok(())
}

fn parse_acceptance_checks(values: &[String], timeout_seconds: u64) -> Result<Vec<Value>> {
    values
        .iter()
        .map(|value| {
            let (id, command) = value.split_once('=').ok_or_else(|| {
                Error::invalid(format!(
                    "acceptance check {value:?} must be written as ID=COMMAND"
                ))
            })?;
            Ok(json!({
                "id": id,
                "command": command,
                "timeout_ms": seconds_to_millis(
                    timeout_seconds,
                    "acceptance_check_timeout_seconds",
                )?,
            }))
        })
        .collect()
}

fn seconds_to_millis(seconds: u64, field: &str) -> Result<u64> {
    seconds
        .checked_mul(1000)
        .ok_or_else(|| Error::invalid(format!("{field} is too large")))
}

fn print_json(value: &Value) -> Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{text}")
        .map_err(|error| Error::internal(format!("cannot write output: {error}")))
}

async fn request(
    state_dir: &Path,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value> {
    let client = Client::builder()
        .unix_socket(state_dir.join(SOCKET_FILE))
        .build()
        .map_err(|error| Error::internal(format!("cannot start HTTP client: {error}")))?;
    let mut request = client.request(method, format!("http://usine{path}"));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.map_err(|error| {
        if error.is_connect() {
            Error::unavailable(format!(
                "usine daemon is not running for {}",
                state_dir.display()
            ))
        } else {
            Error::Http(error)
        }
    })?;

    let status = response.status();
    let bytes = response.bytes().await?;
    if status.is_success() {
        return serde_json::from_slice(&bytes).map_err(Error::from);
    }

    let message = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| format!("daemon returned {status}"));
    Err(match status.as_u16() {
        400 => Error::invalid(message),
        404 => Error::not_found(message),
        409 => Error::conflict(message),
        503 => Error::unavailable(message),
        _ => Error::internal(message),
    })
}
