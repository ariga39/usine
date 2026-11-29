//! Command-line surface and Unix-socket client for the daemon.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use reqwest::{Client, Method};
use serde_json::{Value, json};

use crate::daemon::{self, SOCKET_FILE};
use crate::error::{Error, Result};

#[derive(Debug, Parser)]
#[command(
    name = "usine",
    version,
    about = "Usine local delivery coordinator (Rust v3 T2 slice)"
)]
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
    Daemon,
    /// Register and inspect local Git repositories.
    Repository {
        #[command(subcommand)]
        command: RepositoryCommand,
    },
    /// Admit, inspect, and cancel Tasks.
    Task {
        #[command(subcommand)]
        command: TaskCommand,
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
    /// Configure sandbox and check settings for future activations.
    Configure {
        /// Durable repository identifier.
        repository_id: i64,
        /// Sandbox image understood by microsandbox.
        #[arg(long)]
        image: String,
        /// Command that must pass inside the verification sandbox.
        #[arg(long)]
        project_check: String,
        /// Additional verification command; repeat for several checks.
        #[arg(long = "acceptance-check", value_name = "COMMAND")]
        acceptance_checks: Vec<String>,
        /// microsandbox maximum duration for each phase.
        #[arg(long, default_value = "1h")]
        max_duration: String,
        /// microsandbox network file for the implementer; deny egress by default.
        #[arg(long)]
        network_config: Option<String>,
        /// microsandbox secret-name map for the implementer.
        #[arg(long)]
        secret_config: Option<String>,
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
    },
    /// Show one Task.
    Get {
        /// Durable Task identifier.
        task_id: i64,
    },
    /// Cancel a queued Task.
    Cancel {
        /// Durable Task identifier.
        task_id: i64,
    },
}

pub async fn run(cli: Cli) -> ExitCode {
    let Some(state_dir) = cli.state_dir.clone() else {
        let _ = writeln!(io::stderr(), "error: --state-dir is required");
        return ExitCode::FAILURE;
    };
    match execute(&cli, &state_dir).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr(), "error: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn execute(cli: &Cli, state_dir: &Path) -> Result<()> {
    let (method, path, body) = match &cli.command {
        Command::Daemon => return daemon::run(state_dir.to_path_buf()).await,
        Command::Repository { command } => match command {
            RepositoryCommand::Register { path } => {
                let path = path.canonicalize().map_err(|error| {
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
                acceptance_checks,
                max_duration,
                network_config,
                secret_config,
            } => (
                Method::POST,
                format!("/repositories/{repository_id}/config"),
                Some(json!({
                    "image": image,
                    "project_check": project_check,
                    "acceptance_checks": acceptance_checks,
                    "max_duration": max_duration,
                    "network_config": network_config,
                    "secret_config": secret_config,
                })),
            ),
        },
        Command::Task { command } => match command {
            TaskCommand::Admit {
                repository,
                base_sha,
                acceptance,
            } => (
                Method::POST,
                "/tasks".to_owned(),
                Some(json!({
                    "repository_id": repository,
                    "base_sha": base_sha,
                    "acceptance": acceptance,
                })),
            ),
            TaskCommand::Get { task_id } => (Method::GET, format!("/tasks/{task_id}"), None),
            TaskCommand::Cancel { task_id } => {
                (Method::POST, format!("/tasks/{task_id}/cancel"), None)
            }
        },
    };

    let value = request(state_dir, method, &path, body).await?;
    print_json(&value)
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
    let value: Value = response.json().await?;
    if !status.is_success() {
        let message = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| status.to_string());
        return Err(match status.as_u16() {
            400 => Error::invalid(message),
            404 => Error::not_found(message),
            409 => Error::conflict(message),
            503 => Error::unavailable(message),
            _ => Error::internal(message),
        });
    }

    Ok(value)
}
