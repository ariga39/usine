#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use serde::Serialize;
use serde::de::DeserializeOwned;
use usine::{
    Error, LauncherConfig, RepositoryChecksInput, RepositoryDeliveryInput, RepositoryRegistration,
    Result, Store, TaskContract, activation, delivery, serve, state_directory,
};

#[derive(Parser)]
#[command(
    name = "usine",
    version,
    about = "Local coordinator for isolated software-delivery Tasks"
)]
struct Cli {
    /// Directory that holds the Rust state database.
    #[arg(long, global = true, value_name = "DIR")]
    state_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: CliCommand,
}

#[derive(Subcommand)]
enum CliCommand {
    /// Register and inspect local Git repositories.
    Repository {
        #[command(subcommand)]
        command: RepositoryCommand,
    },
    /// Admit and inspect durable Tasks.
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    /// Serve the minimal local loopback HTTP surface.
    Serve {
        /// Loopback IP and port. Port 0 chooses an available port.
        #[arg(long, default_value = "127.0.0.1:0")]
        listen: String,
    },
}

#[derive(Subcommand)]
enum RepositoryCommand {
    /// Register a local Git worktree from a JSON file.
    Register {
        /// Path to the repository registration JSON file.
        registration: PathBuf,
    },
    /// Print a registered repository.
    Get { repository_id: String },
    /// Set the project and acceptance commands used for future activations.
    ConfigureChecks {
        repository_id: String,
        /// Path to the check configuration JSON file.
        checks: PathBuf,
    },
    /// Print a repository's current check configuration.
    Checks { repository_id: String },
    /// Set the native review trust and selected CI delivery configuration.
    ConfigureDelivery {
        repository_id: String,
        /// Path to the delivery configuration JSON file.
        delivery: PathBuf,
    },
    /// Print a repository's delivery configuration.
    Delivery { repository_id: String },
}

#[derive(Subcommand)]
enum TaskCommand {
    /// Admit a Task from a JSON contract file.
    Submit {
        /// Path to the Task contract JSON file.
        contract: PathBuf,
    },
    /// Print an admitted Task.
    Get { task_id: String },
    /// Start an isolated writer and verify its candidate.
    Activate {
        task_id: String,
        /// Optional launcher JSON configuration.
        #[arg(long)]
        launcher: Option<PathBuf>,
    },
    /// Print the latest activation for a Task.
    Activation { task_id: String },
    /// Deliver the checked candidate and observe trusted native review.
    Deliver {
        task_id: String,
        /// Optional launcher JSON used for bounded repair rounds.
        #[arg(long)]
        launcher: Option<PathBuf>,
        /// Keep observing until a terminal outcome or the watch budget expires.
        #[arg(long)]
        watch: bool,
        /// Observation interval in milliseconds while watching.
        #[arg(long, default_value_t = 2_000)]
        interval_ms: u64,
        /// Stop watching after this many seconds; 0 waits indefinitely.
        #[arg(long, default_value_t = 3_600)]
        watch_timeout_seconds: u64,
    },
    /// Print the current delivery record.
    Delivery { task_id: String },
    /// Record the responsible AI orchestrator's decision for a COMMENTED review.
    Decide {
        task_id: String,
        /// Exact pull request head SHA the decision applies to.
        #[arg(long)]
        sha: String,
        /// Native review id.
        #[arg(long)]
        review: i64,
        /// Merge or repair.
        #[arg(long)]
        decision: String,
        /// Why this decision follows from the bounded evidence.
        #[arg(long)]
        rationale: String,
    },
    /// Cancel the Task's active activation and reclaim its terminal.
    Cancel { task_id: String },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let stderr = io::stderr();
            let mut output = stderr.lock();
            let _ = writeln!(output, "error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let state = state_directory(cli.state_dir)?;
    let mut store = Store::open(&state)?;
    match cli.command {
        CliCommand::Repository { command } => {
            match command {
                RepositoryCommand::Register { registration } => {
                    let input: RepositoryRegistration = read_json(&registration)?;
                    write_json(&store.register_repository(&input)?)
                }
                RepositoryCommand::Get { repository_id } => {
                    write_json(&store.repository(&repository_id)?)
                }
                RepositoryCommand::ConfigureChecks {
                    repository_id,
                    checks,
                } => {
                    let input: RepositoryChecksInput = read_json(&checks)?;
                    write_json(&store.set_repository_checks(&repository_id, &input)?)
                }
                RepositoryCommand::Checks { repository_id } => {
                    let checks = store.repository_checks(&repository_id)?.ok_or_else(|| {
                        Error::NotFound {
                            kind: "check configuration for repository",
                            id: repository_id.clone(),
                        }
                    })?;
                    write_json(&checks)
                }
                RepositoryCommand::ConfigureDelivery {
                    repository_id,
                    delivery,
                } => {
                    let input: RepositoryDeliveryInput = read_json(&delivery)?;
                    write_json(&store.set_repository_delivery(&repository_id, &input)?)
                }
                RepositoryCommand::Delivery { repository_id } => {
                    let delivery = store.repository_delivery(&repository_id)?.ok_or_else(|| {
                        Error::NotFound {
                            kind: "delivery configuration for repository",
                            id: repository_id.clone(),
                        }
                    })?;
                    write_json(&delivery)
                }
            }
        }
        CliCommand::Task { command } => match command {
            TaskCommand::Submit { contract } => {
                let input: TaskContract = read_json(&contract)?;
                write_json(&store.admit_task(&input)?)
            }
            TaskCommand::Get { task_id } => write_json(&store.task(&task_id)?),
            TaskCommand::Activate { task_id, launcher } => {
                let launcher = match launcher {
                    Some(path) => read_json(&path)?,
                    None => LauncherConfig::default(),
                };
                let activation = activation::activate(&mut store, &state, &task_id, &launcher)?;
                write_json(&activation)
            }
            TaskCommand::Activation { task_id } => {
                let activation =
                    store
                        .latest_activation(&task_id)?
                        .ok_or_else(|| Error::NotFound {
                            kind: "activation",
                            id: task_id.clone(),
                        })?;
                write_json(&activation)
            }
            TaskCommand::Delivery { task_id } => {
                let delivery = store.delivery(&task_id)?.ok_or_else(|| Error::NotFound {
                    kind: "delivery",
                    id: task_id.clone(),
                })?;
                write_json(&delivery)
            }
            TaskCommand::Deliver {
                task_id,
                launcher,
                watch,
                interval_ms,
                watch_timeout_seconds,
            } => {
                let launcher = match launcher {
                    Some(path) => read_json(&path)?,
                    None => LauncherConfig::default(),
                };
                let record = if watch {
                    delivery::deliver_watch(
                        &mut store,
                        &state,
                        &task_id,
                        &launcher,
                        std::time::Duration::from_millis(interval_ms),
                        std::time::Duration::from_secs(watch_timeout_seconds),
                    )?
                } else {
                    delivery::deliver(&mut store, &state, &task_id, &launcher)?
                };
                write_json(&record)
            }
            TaskCommand::Decide {
                task_id,
                sha,
                review,
                decision,
                rationale,
            } => write_json(&delivery::record_decision(
                &mut store, &task_id, &sha, review, &decision, &rationale,
            )?),
            TaskCommand::Cancel { task_id } => {
                write_json(&activation::cancel(&mut store, &task_id)?)
            }
        },
        CliCommand::Serve { listen } => serve::serve(&state, &listen),
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let contents = fs::read_to_string(path).map_err(|error| {
        Error::Validation(format!("could not read '{}': {error}", path.display()))
    })?;
    serde_json::from_str(&contents).map_err(|error| {
        Error::Validation(format!("invalid JSON in '{}': {error}", path.display()))
    })
}

fn write_json<T: Serialize>(value: &T) -> Result<()> {
    let stdout = io::stdout();
    let mut output = stdout.lock();
    serde_json::to_writer_pretty(&mut output, value)?;
    writeln!(output)?;
    Ok(())
}
