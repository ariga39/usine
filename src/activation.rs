//! One implementer activation: worktree, `hc` terminal, exact Candidate, checks.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde::Deserialize;

use crate::environment;
use crate::error::{Error, Result};
use crate::herdr;
use crate::model::{
    ActivationPurpose, ActivationStatus, CheckStatus, InlineComment, RepositoryView, TaskStatus,
    TaskView,
};
use crate::store;
use crate::workspace;

struct TaskLock {
    file: File,
}

impl Drop for TaskLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

fn acquire_task_lock(state_dir: &Path, task_id: &str) -> Result<TaskLock> {
    crate::model::validate_identifier(task_id)
        .map_err(|_| Error::TaskNotFound(task_id.to_owned()))?;
    let directory = state_dir.join("locks");
    std::fs::create_dir_all(&directory).map_err(|source| Error::Io {
        action: "create task lock directory",
        path: directory.clone(),
        source,
    })?;
    let path = directory.join(format!("{task_id}.lock"));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|source| Error::Io {
            action: "open task lock",
            path: path.clone(),
            source,
        })?;
    fs2::FileExt::lock_exclusive(&file).map_err(|source| Error::Io {
        action: "lock task",
        path,
        source,
    })?;
    Ok(TaskLock { file })
}

fn activation_is_active(status: ActivationStatus) -> bool {
    matches!(
        status,
        ActivationStatus::Preparing | ActivationStatus::Running | ActivationStatus::Checking
    )
}

fn terminal_identity<'a>(
    terminal: &'a str,
    state_token: &'a str,
    repository_id: &'a str,
    repository_identity: &'a str,
    task_id: &'a str,
    activation: i64,
) -> herdr::TerminalIdentity<'a> {
    herdr::TerminalIdentity {
        terminal,
        state_token,
        repository_id,
        repository_identity,
        task_id,
        activation,
    }
}

fn stop_then_remove(
    identity: &herdr::TerminalIdentity<'_>,
    repository_path: &Path,
    worktree: &Path,
) -> Result<()> {
    herdr::cleanup(identity)?;
    workspace::cleanup_worktree(repository_path, worktree)
}

fn implementer_prompt(brief: &Path) -> String {
    format!(
        "Brief: {}\nRead the read-only Task brief and implement it. \
         Commit the completed change to HEAD, leaving the worktree clean. \
         Do not push or open a pull request.",
        brief.display()
    )
}

struct RepairContext<'a> {
    base_sha: &'a str,
    review_id: i64,
    review_body: &'a str,
    feedback: &'a [InlineComment],
}

pub fn activate(connection: &mut Connection, state_dir: &Path, task_id: &str) -> Result<TaskView> {
    activate_inner(connection, state_dir, task_id, None)
}

pub fn activate_repair(
    connection: &mut Connection,
    state_dir: &Path,
    task_id: &str,
    base_sha: &str,
    review_id: i64,
    review_body: &str,
    feedback: &[InlineComment],
) -> Result<TaskView> {
    activate_inner(
        connection,
        state_dir,
        task_id,
        Some(RepairContext {
            base_sha,
            review_id,
            review_body,
            feedback,
        }),
    )
}

fn activate_inner(
    connection: &mut Connection,
    state_dir: &Path,
    task_id: &str,
    repair: Option<RepairContext<'_>>,
) -> Result<TaskView> {
    if let Some(prior) = store::latest_activation(connection, task_id)? {
        if activation_is_active(prior.status) {
            return Err(Error::ActivationRunning(task_id.to_owned()));
        }
    }
    let _lock = acquire_task_lock(state_dir, task_id)?;
    let Some(view) = store::get_task(connection, task_id)? else {
        return Err(Error::TaskNotFound(task_id.to_owned()));
    };
    let Some(repository_view) = store::get_repository(connection, &view.task.repository_id)? else {
        return Err(Error::RepositoryNotFound(view.task.repository_id.clone()));
    };
    if repository_view.repository.project_check.is_none() {
        return Err(Error::ChecksNotConfigured(view.task.repository_id.clone()));
    }
    let base_sha = repair
        .as_ref()
        .map_or(view.task.base_sha.as_str(), |repair| repair.base_sha);
    let purpose = if repair.is_some() {
        ActivationPurpose::Repair
    } else {
        ActivationPurpose::Implement
    };
    let review_id = repair.as_ref().map(|repair| repair.review_id);
    let state_token = herdr::state_token(state_dir);
    let repository_identity = format!(
        "{}/{}",
        repository_view.repository.owner, repository_view.repository.name
    );
    let repository_path = Path::new(&repository_view.repository.path);
    if let Some(prior) = store::latest_activation(connection, task_id)? {
        if activation_is_active(prior.status) {
            return Err(Error::ActivationRunning(task_id.to_owned()));
        }
        if let Some(repair) = repair.as_ref() {
            // A repair may only start from the latest checked Candidate. This
            // keeps every activation entry point behind the same delivery gate.
            if view.task.status != TaskStatus::Checked
                || prior.status != ActivationStatus::Checked
                || prior.candidate_sha.as_deref() != Some(repair.base_sha)
            {
                return Err(Error::RepairRequiresCheckedCandidate(task_id.to_owned()));
            }
        }
        stop_then_remove(
            &terminal_identity(
                &prior.terminal,
                &state_token,
                &view.task.repository_id,
                &repository_identity,
                task_id,
                prior.number,
            ),
            repository_path,
            Path::new(&prior.worktree),
        )?;
    } else if repair.is_some() {
        return Err(Error::RepairRequiresCheckedCandidate(task_id.to_owned()));
    }

    let worktree_root = state_dir.join("workspaces");
    let terminal_repository = view.task.repository_id.clone();
    let activation = store::begin_activation(
        connection,
        task_id,
        base_sha,
        purpose,
        review_id,
        |task, number| {
            (
                herdr::terminal_name(state_dir, &terminal_repository, &task.id, number),
                worktree_root
                    .join(&task.id)
                    .join(number.to_string())
                    .to_string_lossy()
                    .into_owned(),
            )
        },
    )?;
    let worktree = PathBuf::from(&activation.worktree);
    let brief = state_dir
        .join("briefs")
        .join(task_id)
        .join(activation.number.to_string())
        .join("brief.md");
    let worker_home = state_dir
        .join("runtime")
        .join("worker-home")
        .join(task_id)
        .join(activation.number.to_string());
    if let Err(error) = environment::prepare_isolated_home(&worker_home) {
        let _ = store::finish_activation(
            connection,
            task_id,
            activation.number,
            ActivationStatus::Preparing,
            ActivationStatus::Failed,
            Some(error.code()),
            None,
        );
        return Err(error);
    }

    if let Err(error) = workspace::prepare_writer(
        &repository_view.repository,
        &view.task,
        activation.number,
        base_sha,
        &worktree,
        &brief,
        repair.as_ref().map_or_else(
            || (None, None, &[][..]),
            |repair| {
                (
                    Some(repair.review_id),
                    Some(repair.review_body),
                    repair.feedback,
                )
            },
        ),
    ) {
        store::finish_activation(
            connection,
            task_id,
            activation.number,
            ActivationStatus::Preparing,
            ActivationStatus::Failed,
            Some(error.code()),
            None,
        )?;
        workspace::cleanup_worktree(repository_path, &worktree)?;
        return Err(error);
    }
    let implementer = match implementer_command(&worktree, &implementer_prompt(&brief)) {
        Ok(implementer) => implementer,
        Err(error) => {
            let identity = terminal_identity(
                &activation.terminal,
                &state_token,
                &view.task.repository_id,
                &repository_identity,
                task_id,
                activation.number,
            );
            herdr::cleanup(&identity)?;
            store::finish_activation(
                connection,
                task_id,
                activation.number,
                ActivationStatus::Preparing,
                ActivationStatus::Failed,
                Some(error.code()),
                None,
            )?;
            workspace::cleanup_worktree(repository_path, &worktree)?;
            return Err(error);
        }
    };
    let run = herdr::ImplementerRun {
        terminal: &activation.terminal,
        worktree: &worktree,
        worker_home: &worker_home,
        state_token: &state_token,
        repository_id: &view.task.repository_id,
        repository_identity: &repository_identity,
        task_id,
        activation: activation.number,
    };
    if let Err(error) = herdr::run_implementer(&run, &implementer.program, &implementer.arguments) {
        let identity = terminal_identity(
            &activation.terminal,
            &state_token,
            &view.task.repository_id,
            &repository_identity,
            task_id,
            activation.number,
        );
        herdr::cleanup(&identity)?;
        store::finish_activation(
            connection,
            task_id,
            activation.number,
            ActivationStatus::Preparing,
            ActivationStatus::Failed,
            Some(error.code()),
            None,
        )?;
        workspace::cleanup_worktree(repository_path, &worktree)?;
        return Err(error);
    }
    if let Err(error) = store::mark_activation_running(connection, task_id, activation.number) {
        let identity = terminal_identity(
            &activation.terminal,
            &state_token,
            &view.task.repository_id,
            &repository_identity,
            task_id,
            activation.number,
        );
        herdr::cleanup(&identity)?;
        let current = store::activation_by_number(connection, task_id, activation.number)?;
        if current.is_some_and(|current| current.status == ActivationStatus::Preparing) {
            store::finish_activation(
                connection,
                task_id,
                activation.number,
                ActivationStatus::Preparing,
                ActivationStatus::Failed,
                Some(error.code()),
                None,
            )?;
            workspace::cleanup_worktree(repository_path, &worktree)?;
        }
        return Err(error);
    }
    store::get_task(connection, task_id)?.ok_or_else(|| Error::TaskNotFound(task_id.to_owned()))
}

pub fn settle(
    connection: &mut Connection,
    state_dir: &Path,
    task_id: &str,
    timeout_seconds: Option<u64>,
) -> Result<TaskView> {
    let Some(view) = store::get_task(connection, task_id)? else {
        return Err(Error::TaskNotFound(task_id.to_owned()));
    };
    let Some(repository_view) = store::get_repository(connection, &view.task.repository_id)? else {
        return Err(Error::RepositoryNotFound(view.task.repository_id.clone()));
    };
    let Some(activation) = store::latest_activation(connection, task_id)? else {
        return Err(Error::ActivationNotFound(task_id.to_owned()));
    };
    if activation.status != ActivationStatus::Running {
        return Err(Error::NoRunningActivation(task_id.to_owned()));
    }
    let state_token = herdr::state_token(state_dir);
    let repository_identity = format!(
        "{}/{}",
        repository_view.repository.owner, repository_view.repository.name
    );
    let repository_path = Path::new(&repository_view.repository.path);
    let deadline = timeout_seconds.map(|seconds| Instant::now() + Duration::from_secs(seconds));
    loop {
        let wait_seconds = match deadline {
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    let _lock = acquire_task_lock(state_dir, task_id)?;
                    let current =
                        store::activation_by_number(connection, task_id, activation.number)?
                            .ok_or_else(|| Error::ActivationNotFound(task_id.to_owned()))?;
                    if current.status != ActivationStatus::Running {
                        return Err(Error::ActivationStateChanged(task_id.to_owned()));
                    }
                    let identity = terminal_identity(
                        &activation.terminal,
                        &state_token,
                        &view.task.repository_id,
                        &repository_identity,
                        task_id,
                        activation.number,
                    );
                    herdr::cleanup(&identity)?;
                    store::finish_activation(
                        connection,
                        task_id,
                        activation.number,
                        ActivationStatus::Running,
                        ActivationStatus::TimedOut,
                        Some("activation_timeout"),
                        None,
                    )?;
                    return Err(Error::ActivationTimeout {
                        task_id: task_id.to_owned(),
                        seconds: timeout_seconds.unwrap_or(0),
                    });
                }
                (deadline - now).as_secs().clamp(1, 30)
            }
            None => 60,
        };
        let outcome = herdr::wait(&activation.terminal, wait_seconds)?;
        if outcome.ended {
            break;
        }
    }

    let _lock = acquire_task_lock(state_dir, task_id)?;
    let current = store::activation_by_number(connection, task_id, activation.number)?
        .ok_or_else(|| Error::ActivationNotFound(task_id.to_owned()))?;
    if current.status != ActivationStatus::Running {
        return Err(Error::ActivationStateChanged(task_id.to_owned()));
    }
    let identity = terminal_identity(
        &activation.terminal,
        &state_token,
        &view.task.repository_id,
        &repository_identity,
        task_id,
        activation.number,
    );
    herdr::cleanup(&identity)?;

    let worktree = Path::new(&activation.worktree);
    let candidate = match workspace::freeze(task_id, worktree, &activation.base_sha) {
        Ok(candidate) => candidate,
        Err(error) => {
            let remove_worktree = !matches!(
                error,
                Error::DirtyWorktree(_) | Error::CandidateRetainFailed { .. }
            );
            store::finish_activation(
                connection,
                task_id,
                activation.number,
                ActivationStatus::Running,
                ActivationStatus::Failed,
                Some(error.code()),
                None,
            )?;
            if remove_worktree {
                workspace::cleanup_worktree(repository_path, worktree)?;
            }
            return Err(error);
        }
    };
    store::record_candidate(connection, task_id, activation.number, &candidate)?;
    store::mark_activation_checking(connection, task_id, activation.number)?;

    let checks = match workspace::run_checks(
        &repository_view.repository,
        state_dir,
        &view.task,
        activation.number,
        &candidate,
    ) {
        Ok(checks) => checks,
        Err(error) => {
            store::finish_activation(
                connection,
                task_id,
                activation.number,
                ActivationStatus::Checking,
                ActivationStatus::Failed,
                Some(error.code()),
                Some(TaskStatus::Candidate),
            )?;
            workspace::cleanup_worktree(repository_path, worktree)?;
            return Err(error);
        }
    };
    for check in &checks {
        store::insert_check_result(connection, check)?;
    }
    let passed = checks
        .iter()
        .all(|check| check.status == CheckStatus::Passed);
    if passed {
        store::finish_activation(
            connection,
            task_id,
            activation.number,
            ActivationStatus::Checking,
            ActivationStatus::Checked,
            None,
            Some(TaskStatus::Checked),
        )?;
        workspace::cleanup_worktree(repository_path, worktree)?;
        store::get_task(connection, task_id)?.ok_or_else(|| Error::TaskNotFound(task_id.to_owned()))
    } else {
        store::finish_activation(
            connection,
            task_id,
            activation.number,
            ActivationStatus::Checking,
            ActivationStatus::Failed,
            Some("checks_failed"),
            Some(TaskStatus::Candidate),
        )?;
        workspace::cleanup_worktree(repository_path, worktree)?;
        Err(Error::ChecksFailed(task_id.to_owned()))
    }
}

pub fn cancel(connection: &mut Connection, state_dir: &Path, task_id: &str) -> Result<TaskView> {
    let _lock = acquire_task_lock(state_dir, task_id)?;
    let Some(activation) = store::cancel_activation(connection, task_id)? else {
        return Err(Error::ActivationNotFound(task_id.to_owned()));
    };
    let Some(repository_view) = repository_for_task(connection, task_id)? else {
        return Err(Error::TaskNotFound(task_id.to_owned()));
    };
    let state_token = herdr::state_token(state_dir);
    let repository_identity = format!(
        "{}/{}",
        repository_view.repository.owner, repository_view.repository.name
    );
    stop_then_remove(
        &terminal_identity(
            &activation.terminal,
            &state_token,
            &repository_view.repository.id,
            &repository_identity,
            task_id,
            activation.number,
        ),
        Path::new(&repository_view.repository.path),
        Path::new(&activation.worktree),
    )?;
    store::get_task(connection, task_id)?.ok_or_else(|| Error::TaskNotFound(task_id.to_owned()))
}

fn repository_for_task(connection: &Connection, task_id: &str) -> Result<Option<RepositoryView>> {
    let Some(task) = store::get_task(connection, task_id)? else {
        return Ok(None);
    };
    store::get_repository(connection, &task.task.repository_id)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImplementerConfig {
    program: String,
    #[serde(default)]
    args: Vec<String>,
}

struct ImplementerCommand {
    program: PathBuf,
    arguments: Vec<OsString>,
}

fn implementer_command(worktree: &Path, prompt: &str) -> Result<ImplementerCommand> {
    let encoded = std::env::var("USINE_IMPLEMENTER").map_err(|_| {
        Error::ImplementerUnavailable(
            "set USINE_IMPLEMENTER to a JSON program/args document with the native write sandbox"
                .to_owned(),
        )
    })?;
    let config: ImplementerConfig = serde_json::from_str(&encoded).map_err(|source| {
        Error::ImplementerUnavailable(format!("USINE_IMPLEMENTER is not valid JSON: {source}"))
    })?;
    if config.program.trim().is_empty() {
        return Err(Error::ImplementerUnavailable(
            "USINE_IMPLEMENTER.program must not be blank".to_owned(),
        ));
    }
    validate_native_sandbox(&config.args)?;
    let has_worktree = config
        .args
        .iter()
        .any(|argument| argument.contains("{worktree}"));
    let has_prompt = config
        .args
        .iter()
        .any(|argument| argument.contains("{prompt}"));
    if !has_worktree || !has_prompt {
        return Err(Error::ImplementerUnavailable(
            "USINE_IMPLEMENTER.args must contain {worktree} and {prompt}".to_owned(),
        ));
    }
    let worktree = worktree.to_str().ok_or_else(|| {
        Error::ImplementerUnavailable("worktree path is not valid UTF-8".to_owned())
    })?;
    let arguments = config
        .args
        .iter()
        .map(|argument| {
            OsString::from(
                argument
                    .replace("{worktree}", worktree)
                    .replace("{prompt}", prompt),
            )
        })
        .collect();
    let program = resolve_program(&config.program)?;
    Ok(ImplementerCommand { program, arguments })
}

/// R1-2 accepts one host-selected native CLI whose argv declares the native
/// write sandbox. It does not supply or infer a model or provider profile.
fn validate_native_sandbox(arguments: &[String]) -> Result<()> {
    let mut mode = None;
    for (index, argument) in arguments.iter().enumerate() {
        if argument == "--dangerously-bypass-approvals-and-sandbox"
            || argument.contains("danger-full-access")
        {
            return Err(Error::ImplementerUnavailable(
                "USINE_IMPLEMENTER disables its native sandbox".to_owned(),
            ));
        }
        if let Some(value) = argument.strip_prefix("--sandbox=") {
            mode = Some(value);
        } else if argument == "--sandbox" || argument == "-s" {
            mode = arguments.get(index + 1).map(String::as_str);
        }
    }
    if mode != Some("workspace-write") {
        return Err(Error::ImplementerUnavailable(
            "USINE_IMPLEMENTER.args must declare --sandbox workspace-write".to_owned(),
        ));
    }
    Ok(())
}

fn resolve_program(name: &str) -> Result<PathBuf> {
    let candidate = PathBuf::from(name);
    if candidate.components().count() > 1 {
        return absolute_program(&candidate, name);
    }
    let path = std::env::var_os("PATH").ok_or_else(|| {
        Error::ImplementerUnavailable("PATH is unavailable for implementer lookup".to_owned())
    })?;
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);
        if candidate.is_file() {
            return absolute_program(&candidate, name);
        }
    }
    Err(Error::ImplementerUnavailable(format!(
        "implementer program {name} was not found on PATH"
    )))
}

fn absolute_program(candidate: &Path, name: &str) -> Result<PathBuf> {
    let absolute = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|source| Error::Io {
                action: "resolve implementer working directory",
                path: name.into(),
                source,
            })?
            .join(candidate)
    };
    let canonical = std::fs::canonicalize(&absolute).map_err(|source| Error::Io {
        action: "resolve implementer program",
        path: absolute,
        source,
    })?;
    if canonical.is_file() {
        Ok(canonical)
    } else {
        Err(Error::ImplementerUnavailable(format!(
            "implementer program {} is not a file",
            canonical.display()
        )))
    }
}
