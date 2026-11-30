use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use reqwest::{Client, Method};
use serde_json::{Value, json};

use crate::daemon::{self, SOCKET_FILE};
use crate::error::{Error, Result};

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
    Daemon,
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
pub enum RepositoryCommand {
    /// Register one local Git repository.
    Register {
        /// Path inside the repository or one of its linked worktrees.
        path: PathBuf,
    },
    /// Show one registered repository.
    Get {
        /// Durable repository identifier.
        repository_id: i64,
    },
    /// Replace a repository's sandbox and check settings.
    Configure {
        /// Durable repository identifier.
        repository_id: i64,
        /// Microsandbox image that runs the implementer and verifier.
        #[arg(long)]
        image: String,
        /// Command that must pass before acceptance checks run.
        #[arg(long)]
        project_check: String,
        /// Timeout for the project check, in seconds.
        #[arg(long, default_value_t = 900)]
        project_check_timeout_seconds: u64,
        /// Acceptance check as `ID=COMMAND`; repeat for several checks.
        #[arg(long = "acceptance-check", value_name = "ID=COMMAND")]
        acceptance_check: Vec<String>,
        /// Timeout for each acceptance check, in seconds.
        #[arg(long, default_value_t = 900)]
        acceptance_check_timeout_seconds: u64,
        /// Maximum duration of each microVM, in seconds.
        #[arg(long, default_value_t = 3600)]
        max_duration_seconds: u64,
    },
    /// Show a repository's GitHub delivery settings.
    Delivery {
        /// Durable repository identifier.
        repository_id: i64,
    },
    /// Replace a repository's GitHub delivery settings.
    ConfigureDelivery {
        /// Durable repository identifier.
        repository_id: i64,
        /// GitHub repository owner or organization.
        #[arg(long)]
        owner: String,
        /// GitHub repository name.
        #[arg(long)]
        name: String,
        /// Registered pull request base branch.
        #[arg(long)]
        base_branch: String,
        /// Exact GitHub REST reviewer login, including any [bot] suffix;
        /// repeat for several reviewers. Matching is case-insensitive.
        #[arg(long = "trusted-reviewer", value_name = "LOGIN")]
        trusted_reviewer: Vec<String>,
        /// Selected CI check name; repeat for several checks.
        #[arg(long = "check", value_name = "NAME")]
        check: Vec<String>,
        /// Host command that wakes the responsible AI orchestrator for a
        /// COMMENTED-only review. The bounded JSON payload is written to stdin.
        #[arg(long)]
        wake_command: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum TaskCommand {
    /// Admit one Task against a registered repository.
    Admit {
        /// Durable repository identifier.
        #[arg(long)]
        repository: i64,
        /// Full lowercase Git object name.
        #[arg(long)]
        base_sha: String,
        /// Optional acceptance item; repeat for several items.
        #[arg(long = "acceptance", value_name = "ITEM")]
        acceptance: Vec<String>,
        /// Authorize an expected-SHA merge once delivery clears.
        #[arg(long)]
        merge: bool,
    },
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
    /// Run one CodeJob for an admitted Task and wait for its outcome.
    Run {
        /// Durable Task identifier.
        task_id: i64,
    },
    /// Record a COMMENTED-review decision for one exact head and review.
    Decide {
        /// Durable Task identifier.
        task_id: i64,
        /// Exact reviewed commit SHA bound to the decision.
        #[arg(long)]
        sha: String,
        /// GitHub review identifier bound to the decision.
        #[arg(long)]
        review_id: i64,
        /// What the responsible orchestrator decided.
        #[arg(long, value_enum)]
        decision: DecisionArgument,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum DecisionArgument {
    Repair,
    Merge,
}

impl From<DecisionArgument> for crate::store::TaskDecision {
    fn from(value: DecisionArgument) -> Self {
        match value {
            DecisionArgument::Repair => Self::Repair,
            DecisionArgument::Merge => Self::Merge,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum JobCommand {
    /// Show one CodeJob and its durable check evidence.
    Get {
        /// Durable CodeJob identifier.
        job_id: i64,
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
        /// Full lowercase commit in the anchoring repository.
        #[arg(long)]
        anchor: String,
        /// Immutable Goal statement.
        #[arg(long)]
        goal: String,
        /// JSON array of Task proposals.
        #[arg(long, value_name = "PATH")]
        proposals: PathBuf,
    },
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
        #[arg(long, value_enum, alias = "decision")]
        verdict: AssessmentVerdictArgument,
        /// Bounded explanation of the verdict.
        #[arg(long, default_value = "")]
        summary: String,
        /// Optional JSON array of corrective Task proposals.
        #[arg(long, value_name = "PATH")]
        proposals: Option<PathBuf>,
    },
    /// Append authorized corrective Task proposals without rewriting the Goal.
    Propose {
        /// Durable Campaign identifier.
        campaign_id: i64,
        /// JSON array of Task proposals.
        #[arg(long, value_name = "PATH")]
        proposals: PathBuf,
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
        Command::Daemon => return daemon::run(state_dir.to_path_buf()).await,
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
            RepositoryCommand::Get { repository_id } => {
                (Method::GET, format!("/repositories/{repository_id}"), None)
            }
            RepositoryCommand::Configure {
                repository_id,
                image,
                project_check,
                project_check_timeout_seconds,
                acceptance_check,
                acceptance_check_timeout_seconds,
                max_duration_seconds,
            } => {
                let acceptance_checks = acceptance_check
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
                                *acceptance_check_timeout_seconds,
                                "acceptance_check_timeout_seconds",
                            )?,
                        }))
                    })
                    .collect::<Result<Vec<_>>>()?;
                (
                    Method::POST,
                    format!("/repositories/{repository_id}/configuration"),
                    Some(json!({
                        "image": image,
                        "max_duration_seconds": max_duration_seconds,
                        "project_check": {
                            "command": project_check,
                            "timeout_ms": seconds_to_millis(
                                *project_check_timeout_seconds,
                                "project_check_timeout_seconds",
                            )?,
                        },
                        "acceptance_checks": acceptance_checks,
                    })),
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
                name,
                base_branch,
                trusted_reviewer,
                check,
                wake_command,
            } => (
                Method::POST,
                format!("/repositories/{repository_id}/delivery"),
                Some(json!({
                    "owner": owner,
                    "name": name,
                    "base_branch": base_branch,
                    "trusted_reviewers": trusted_reviewer,
                    "checks": check,
                    "wake_command": wake_command,
                })),
            ),
        },
        Command::Task { command } => match command {
            TaskCommand::Admit {
                repository,
                base_sha,
                acceptance,
                merge,
            } => (
                Method::POST,
                "/tasks".to_owned(),
                Some(json!({
                    "repository_id": repository,
                    "base_sha": base_sha,
                    "acceptance": acceptance,
                    "authorization": { "merge": merge },
                })),
            ),
            TaskCommand::Get { task_id } => (Method::GET, format!("/tasks/{task_id}"), None),
            TaskCommand::Cancel { task_id } => {
                (Method::POST, format!("/tasks/{task_id}/cancel"), None)
            }
            TaskCommand::Run { task_id } => (Method::POST, format!("/tasks/{task_id}/run"), None),
            TaskCommand::Decide {
                task_id,
                sha,
                review_id,
                decision,
            } => (
                Method::POST,
                format!("/tasks/{task_id}/decide"),
                Some(json!({
                    "sha": sha,
                    "review_id": review_id,
                    "decision": crate::store::TaskDecision::from(*decision),
                })),
            ),
        },
        Command::Job { command } => match command {
            JobCommand::Get { job_id } => (Method::GET, format!("/jobs/{job_id}"), None),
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
                proposals,
            } => {
                let proposals = match proposals {
                    Some(path) => read_proposals_array(&path)?,
                    None => Value::Array(Vec::new()),
                };
                (
                    Method::POST,
                    format!("/campaigns/{campaign_id}/assess"),
                    Some(json!({
                        "trigger": trigger,
                        "verdict": crate::store::CampaignVerdict::from(*verdict),
                        "summary": summary,
                        "proposals": proposals,
                    })),
                )
            }
            CampaignCommand::Propose {
                campaign_id,
                proposals,
            } => (
                Method::POST,
                format!("/campaigns/{campaign_id}/proposals"),
                Some(json!({
                    "proposals": read_proposals_array(&proposals)?,
                })),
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
