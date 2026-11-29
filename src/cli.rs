//! Command-line surface for the R1-3 durable, activation, and delivery slice.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::activation;
use crate::db;
use crate::delivery;
use crate::error::{Error, Result};
use crate::http;
use crate::model::{RegistrationInput, RepositoryView, TaskContract, TaskView};
use crate::store;

#[derive(Debug, Parser)]
#[command(
    name = "usine",
    version,
    about = "Usine local delivery coordinator (Rust v2, R1-3 slice)"
)]
pub struct Cli {
    /// State directory containing the fixed usine-v2.sqlite3 file.
    #[arg(long, global = true, value_name = "PATH")]
    pub state_dir: Option<PathBuf>,

    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Register and inspect Repositories.
    Repository {
        #[command(subcommand)]
        command: RepositoryCommand,
    },
    /// Admit and inspect Tasks.
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    /// Serve the minimal loopback HTTP API.
    Serve {
        /// Loopback host:port to bind. Port 0 selects an ephemeral port.
        #[arg(long, default_value = "127.0.0.1:8787", value_name = "HOST:PORT")]
        listen: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum RepositoryCommand {
    /// Register one local Repository.
    Register {
        /// Path to a repository registration JSON document.
        registration: PathBuf,
    },
    /// List registered Repositories.
    List,
    /// Show one registered Repository.
    Get {
        /// Durable Repository identifier.
        repository_id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum TaskCommand {
    /// Admit one Task and reserve its Repository writer lease.
    #[command(alias = "admit")]
    Submit {
        /// Path to a Task contract JSON document.
        contract: PathBuf,
    },
    /// Prepare an isolated worktree and start one implementer terminal.
    Activate {
        /// Durable Task identifier.
        task_id: String,
    },
    /// Wait for the implementer, freeze its Candidate, and run host checks.
    Settle {
        /// Durable Task identifier.
        task_id: String,
        /// Seconds to wait for the Implementer to stop; host checks use their registered timeoutMs.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
    },
    /// Stop and remove this Task's implementer terminal.
    Cancel {
        /// Durable Task identifier.
        task_id: String,
    },
    /// Push the checked Candidate, observe its PR, and apply the review gate.
    Deliver {
        /// Durable Task identifier.
        task_id: String,
    },
    /// Persist the responsible orchestrator's decision for one COMMENTED review.
    Decide {
        /// Durable Task identifier.
        task_id: String,
        /// Exact Candidate SHA that the reviewed PR head names.
        #[arg(long, value_name = "SHA")]
        candidate_sha: String,
        /// GitHub native review ID.
        #[arg(long, value_name = "ID")]
        review_id: i64,
        /// Decision for this exact head: repair or merge.
        #[arg(long, value_name = "DECISION")]
        decision: String,
    },
    /// List admitted Tasks.
    List,
    /// Show one admitted Task.
    Get {
        /// Durable Task identifier.
        task_id: String,
    },
}

#[derive(Serialize)]
struct ErrorReport<'a> {
    error: ErrorBody<'a>,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: String,
}

pub fn run(cli: Cli) -> ExitCode {
    match execute(&cli) {
        Ok(output) => match write_stdout(&output) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                let _ = writeln!(
                    io::stderr(),
                    "error[io_error]: cannot write output: {error}"
                );
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            let _ = write_stderr(&report_error(&error, cli.json));
            ExitCode::FAILURE
        }
    }
}

fn execute(cli: &Cli) -> Result<String> {
    let state_dir = db::resolve_state_dir(cli.state_dir.clone(), |name| std::env::var_os(name))?;
    let state_dir = db::prepare_state_dir(&state_dir)?;
    if let Command::Serve { listen } = &cli.command {
        http::serve(state_dir, listen)?;
        return Ok(String::new());
    }
    let mut connection = db::open(&state_dir)?;

    match &cli.command {
        Command::Serve { .. } => Ok(String::new()),
        Command::Repository { command } => match command {
            RepositoryCommand::Register { registration } => {
                let input: RegistrationInput =
                    read_document(registration, DocumentKind::Registration)?;
                let outcome = store::register_repository(&mut connection, &input)?;
                render_registration(&outcome.repository, outcome.created, cli.json)
            }
            RepositoryCommand::List => {
                let repositories = store::list_repositories(&connection)?;
                render_repository_list(&repositories, cli.json)
            }
            RepositoryCommand::Get { repository_id } => {
                let repository = store::get_repository(&connection, repository_id)?
                    .ok_or_else(|| Error::RepositoryNotFound(repository_id.clone()))?;
                render_repository(&repository, cli.json)
            }
        },
        Command::Task { command } => match command {
            TaskCommand::Submit { contract } => {
                let contract: TaskContract = read_document(contract, DocumentKind::TaskContract)?;
                let outcome = store::admit_task(&mut connection, &contract)?;
                render_admission(&outcome.task, outcome.created, cli.json)
            }
            TaskCommand::Activate { task_id } => {
                let task = activation::activate(&mut connection, &state_dir, task_id)?;
                render_activation(&task, cli.json)
            }
            TaskCommand::Settle { task_id, timeout } => {
                let task = activation::settle(&mut connection, &state_dir, task_id, *timeout)?;
                render_activation(&task, cli.json)
            }
            TaskCommand::Cancel { task_id } => {
                let task = activation::cancel(&mut connection, &state_dir, task_id)?;
                render_activation(&task, cli.json)
            }
            TaskCommand::Deliver { task_id } => {
                let task = delivery::deliver(&mut connection, &state_dir, task_id)?;
                render_task(&task, cli.json)
            }
            TaskCommand::Decide {
                task_id,
                candidate_sha,
                review_id,
                decision,
            } => {
                let task = delivery::decide(
                    &mut connection,
                    task_id,
                    candidate_sha,
                    *review_id,
                    decision,
                )?;
                render_task(&task, cli.json)
            }
            TaskCommand::List => {
                let tasks = store::list_tasks(&connection)?;
                render_task_list(&tasks, cli.json)
            }
            TaskCommand::Get { task_id } => {
                let task = store::get_task(&connection, task_id)?
                    .ok_or_else(|| Error::TaskNotFound(task_id.clone()))?;
                render_task(&task, cli.json)
            }
        },
    }
}

enum DocumentKind {
    Registration,
    TaskContract,
}

fn read_document<T: DeserializeOwned>(path: &Path, kind: DocumentKind) -> Result<T> {
    let text = fs::read_to_string(path).map_err(|source| Error::Io {
        action: "read document",
        path: path.to_path_buf(),
        source,
    })?;
    serde_json::from_str(&text).map_err(|source| match kind {
        DocumentKind::Registration => {
            Error::InvalidRegistration(format!("{}: {source}", path.display()))
        }
        DocumentKind::TaskContract => {
            Error::InvalidTaskContract(format!("{}: {source}", path.display()))
        }
    })
}

fn render_registration(view: &RepositoryView, created: bool, json: bool) -> Result<String> {
    if json {
        return json_line(view);
    }
    let repository = &view.repository;
    let verb = if created {
        "registered"
    } else {
        "already registered"
    };
    Ok(format!(
        "{verb} repository {} ({}/{}, base {}) at {}\n",
        repository.id, repository.owner, repository.name, repository.base_branch, repository.path
    ))
}

fn render_repository(view: &RepositoryView, json: bool) -> Result<String> {
    if json {
        return json_line(view);
    }
    let repository = &view.repository;
    let active = view.active_task_id.as_deref().unwrap_or("-");
    let reviewers = if repository.trusted_reviewers.is_empty() {
        "none".to_owned()
    } else {
        repository
            .trusted_reviewers
            .iter()
            .map(|reviewer| {
                format!(
                    "{:?}:{}{}",
                    reviewer.kind,
                    reviewer.id,
                    reviewer
                        .login
                        .as_deref()
                        .map_or_else(String::new, |login| format!(" ({login})"))
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let checks = if repository.pipeline_checks.is_empty() {
        "none".to_owned()
    } else {
        repository.pipeline_checks.join(", ")
    };
    Ok(format!(
        "id: {}\npath: {}\nowner: {}\nname: {}\nbaseBranch: {}\nmergeMethod: {}\ntrustedReviewers: {}\npipelineChecks: {}\nregisteredAtMs: {}\nactiveTask: {}\n",
        repository.id,
        repository.path,
        repository.owner,
        repository.name,
        repository.base_branch,
        repository.merge_method,
        reviewers,
        checks,
        repository.registered_at_ms,
        active
    ))
}

fn render_repository_list(views: &[RepositoryView], json: bool) -> Result<String> {
    if json {
        return json_line(&views);
    }
    if views.is_empty() {
        return Ok("no repositories registered\n".to_owned());
    }
    let mut output = String::new();
    for view in views {
        let repository = &view.repository;
        let active = view.active_task_id.as_deref().unwrap_or("-");
        output.push_str(&format!(
            "{}\t{}/{}\t{}\t{}\tactive={}\n",
            repository.id,
            repository.owner,
            repository.name,
            repository.base_branch,
            repository.path,
            active
        ));
    }
    Ok(output)
}

fn render_admission(view: &TaskView, created: bool, json: bool) -> Result<String> {
    if json {
        return json_line(view);
    }
    let verb = if created {
        "admitted"
    } else {
        "already admitted"
    };
    Ok(format!(
        "{verb} task {} on repository {} at {}\n",
        view.task.id, view.task.repository_id, view.task.base_sha
    ))
}

fn render_task(view: &TaskView, json: bool) -> Result<String> {
    if json {
        return json_line(view);
    }
    let lease = view
        .lease
        .as_ref()
        .map(|lease| lease.repository_id.as_str())
        .unwrap_or("-");
    let activation = view.activation.as_ref().map_or_else(
        || "none".to_owned(),
        |activation| {
            format!(
                "{} ({}, terminal {})",
                activation.number,
                activation.status.as_str(),
                activation.terminal
            )
        },
    );
    let candidate = view
        .activation
        .as_ref()
        .and_then(|activation| activation.candidate_sha.as_deref())
        .unwrap_or("-");
    let checks = if view.checks.is_empty() {
        "none".to_owned()
    } else {
        view.checks
            .iter()
            .map(|check| format!("{}={}", check.name, check.status.as_str()))
            .collect::<Vec<_>>()
            .join(" | ")
    };
    let delivery = view.delivery.as_ref().map_or_else(
        || "none".to_owned(),
        |delivery| {
            format!(
                "{} (branch {}, PR {}, head {}, review {} {}, decision {})",
                delivery.state.as_str(),
                delivery.branch,
                delivery
                    .pr_number
                    .map_or_else(|| "-".to_owned(), |number| number.to_string()),
                delivery.head_sha.as_deref().unwrap_or("-"),
                delivery
                    .review_id
                    .map_or_else(|| "-".to_owned(), |id| id.to_string()),
                delivery.review_state.map_or("-", |state| state.as_str()),
                delivery.decision.map_or("-", |decision| decision.as_str())
            )
        },
    );
    Ok(format!(
        "id: {}\nrepository: {}\nbaseSha: {}\nstatus: {}\nmergeAuthorized: {}\nadmittedAtMs: {}\nleaseRepository: {}\nactivation: {}\ncandidateSha: {}\nchecks: {}\ndelivery: {}\ninstructions: {}\nacceptance: {}\nnonGoals: {}\n",
        view.task.id,
        view.task.repository_id,
        view.task.base_sha,
        view.task.status.as_str(),
        view.task.merge_authorized,
        view.task.admitted_at_ms,
        lease,
        activation,
        candidate,
        checks,
        delivery,
        view.task.instructions,
        view.task.acceptance.join(" | "),
        view.task.non_goals.join(" | ")
    ))
}

fn render_activation(view: &TaskView, json: bool) -> Result<String> {
    if json {
        return json_line(view);
    }
    let Some(activation) = view.activation.as_ref() else {
        return Ok(format!("task {} has no activation\n", view.task.id));
    };
    let candidate = activation.candidate_sha.as_deref().unwrap_or("-");
    let error = activation.error.as_deref().unwrap_or("-");
    let checks = if view.checks.is_empty() {
        "none".to_owned()
    } else {
        view.checks
            .iter()
            .map(|check| format!("{}={}", check.name, check.status.as_str()))
            .collect::<Vec<_>>()
            .join(" | ")
    };
    Ok(format!(
        "task: {}\nactivation: {}\npurpose: {}\nreviewId: {}\nstatus: {}\nterminal: {}\nworktree: {}\nbaseSha: {}\ncandidateSha: {}\nchecks: {}\nerror: {}\n",
        view.task.id,
        activation.number,
        activation.purpose.as_str(),
        activation
            .review_id
            .map_or_else(|| "-".to_owned(), |id| id.to_string()),
        activation.status.as_str(),
        activation.terminal,
        activation.worktree,
        activation.base_sha,
        candidate,
        checks,
        error
    ))
}

fn render_task_list(views: &[TaskView], json: bool) -> Result<String> {
    if json {
        return json_line(&views);
    }
    if views.is_empty() {
        return Ok("no tasks admitted\n".to_owned());
    }
    let mut output = String::new();
    for view in views {
        output.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            view.task.id,
            view.task.repository_id,
            view.task.base_sha,
            view.task.status.as_str()
        ));
    }
    Ok(output)
}

fn json_line<T: Serialize + ?Sized>(value: &T) -> Result<String> {
    let mut encoded = serde_json::to_string(value).map_err(|source| Error::Json {
        action: "serialize output",
        path: "<stdout>".into(),
        source,
    })?;
    encoded.push('\n');
    Ok(encoded)
}

fn report_error(error: &Error, json: bool) -> String {
    if json {
        let report = ErrorReport {
            error: ErrorBody {
                code: error.code(),
                message: error.to_string(),
            },
        };
        if let Ok(mut encoded) = serde_json::to_string(&report) {
            encoded.push('\n');
            return encoded;
        }
    }
    format!("error[{}]: {error}\n", error.code())
}

fn write_stdout(output: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(output.as_bytes())?;
    stdout.flush()
}

fn write_stderr(output: &str) -> io::Result<()> {
    let mut stderr = io::stderr().lock();
    stderr.write_all(output.as_bytes())?;
    stderr.flush()
}
