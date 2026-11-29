use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use crate::checks::CheckRunner;
use crate::environment::{Isolation, check_environment, worker_environment};
use crate::error::{Error, Result};
use crate::git;
use crate::model::{
    ActivationRecord, CheckResult, LauncherConfig, RepositoryChecksRecord, TaskRecord,
    activation_state, launcher_timeout,
};
use crate::store::{ActivationRow, Store};
use crate::terminal::{Terminal, TerminalIdentity, TerminalOutcome};

pub fn activate(
    store: &mut Store,
    state_directory: &Path,
    task_id: &str,
    launcher: &LauncherConfig,
) -> Result<ActivationRecord> {
    let task = store.task(task_id)?;
    let repository = store.repository(&task.repository_id)?;
    let repository_path = PathBuf::from(&repository.path);
    launcher.validate()?;
    validate_native_cli(&launcher.kind)?;
    git::ensure_no_forge_credentials(&repository_path)?;
    git::ensure_commit(&repository_path, &task.base_sha)?;
    let checks = store.repository_checks(&repository.id)?.ok_or_else(|| {
        Error::Validation(format!(
            "repository '{}' has no configured project and acceptance checks",
            repository.id
        ))
    })?;

    if let Some(previous) = store.active_activation(task_id)? {
        supersede(store, &previous)?;
    }

    let owner_key =
        TerminalIdentity::for_activation(state_directory, &repository.id, task_id, 0).owner_key;
    let repository_id = repository.id.clone();
    let activation = store.create_activation(task_id, &repository_id, &owner_key, |id| {
        let identity =
            TerminalIdentity::for_activation(state_directory, &repository_id, task_id, id);
        let root = activation_root(state_directory, &repository_id, task_id, id);
        Ok((
            identity.name,
            path_text(&root.join("worktree"))?,
            path_text(&root.join("brief.md"))?,
        ))
    })?;

    let identity =
        TerminalIdentity::for_activation(state_directory, &repository.id, task_id, activation.id);
    match run_activation(
        store,
        &task,
        &repository_path,
        &checks,
        launcher,
        &activation,
        &identity,
    ) {
        Ok(record) => Ok(record),
        Err(error) => {
            cleanup_terminal_and_worktree(
                &identity,
                &repository_path,
                Path::new(&activation.worktree_path),
            );
            fail(store, &task, &activation, error.to_string())
        }
    }
}

pub fn cancel(store: &mut Store, task_id: &str) -> Result<ActivationRecord> {
    let Some(activation) = store.cancel_activation(task_id)? else {
        return Err(Error::NotFound {
            kind: "active activation",
            id: task_id.to_owned(),
        });
    };
    let identity = TerminalIdentity::stored(
        activation.terminal_name.clone(),
        activation.owner_key.clone(),
        &activation.repository_id,
        &activation.task_id,
        activation.id,
    );
    for warning in Terminal::default().cleanup(&identity) {
        eprintln!("warning: {warning}");
    }
    // The activation that owns the terminal, worktree and checks completes the
    // cancellation after its teardown. Do not release its lease here.
    let _ = wait_for_quiescence(store, task_id, Duration::from_secs(5))?;
    latest_by_id(store, task_id)
}

fn run_activation(
    store: &mut Store,
    task: &TaskRecord,
    repository_path: &Path,
    checks: &RepositoryChecksRecord,
    launcher: &LauncherConfig,
    activation: &ActivationRow,
    identity: &TerminalIdentity,
) -> Result<ActivationRecord> {
    if cancellation_requested(store, activation)? {
        return finish_cancelled(store, task, activation);
    }
    let root = PathBuf::from(&activation.worktree_path)
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            Error::Validation(format!(
                "activation worktree '{}' has no parent",
                activation.worktree_path
            ))
        })?;
    let isolation = Isolation::prepare(&root)?;
    let worktree = PathBuf::from(&activation.worktree_path);
    let brief = PathBuf::from(&activation.brief_path);
    write_brief(task, &brief)?;
    if let Some(parent) = worktree.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Err(error) = git::add_worktree(repository_path, &worktree, &task.base_sha) {
        return fail(
            store,
            task,
            activation,
            format!("could not create writer worktree: {error}"),
        );
    }
    if cancellation_requested(store, activation)? {
        remove_worktree(repository_path, &worktree);
        return finish_cancelled(store, task, activation);
    }

    let terminal = Terminal::default();
    let program = worker_program(&worktree, &brief, launcher, &isolation);
    if let Err(error) = terminal.start(identity, &worktree, &program) {
        let _ = git::remove_worktree(repository_path, &worktree);
        return fail(store, task, activation, error.to_string());
    }
    if cancellation_requested(store, activation)? {
        cleanup_terminal_and_worktree(identity, repository_path, &worktree);
        return finish_cancelled(store, task, activation);
    }

    let outcome = terminal.wait(
        identity,
        Duration::from_secs(launcher_timeout(launcher)),
        || store.activation_is_cancelled(activation.id),
    );
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            cleanup_terminal_and_worktree(identity, repository_path, &worktree);
            return fail(store, task, activation, error.to_string());
        }
    };
    if cancellation_requested(store, activation)? {
        cleanup_terminal_and_worktree(identity, repository_path, &worktree);
        return finish_cancelled(store, task, activation);
    }

    match outcome {
        TerminalOutcome::TimedOut => {
            cleanup_terminal_and_worktree(identity, repository_path, &worktree);
            return finish_and_read(
                store,
                task,
                activation,
                activation_state::TIMED_OUT,
                Some("activation timed out"),
            );
        }
        TerminalOutcome::Cancelled => {
            cleanup_terminal_and_worktree(identity, repository_path, &worktree);
            return finish_cancelled(store, task, activation);
        }
        TerminalOutcome::Lost => {
            cleanup_terminal_and_worktree(identity, repository_path, &worktree);
            return fail(
                store,
                task,
                activation,
                format!(
                    "terminal '{}' was lost before its candidate could be verified",
                    identity.name
                ),
            );
        }
        TerminalOutcome::Finished { .. } => {}
    }

    let candidate = match verify_candidate(repository_path, &worktree, &task.base_sha) {
        Ok(candidate) => candidate,
        Err(error) => {
            cleanup_terminal_and_worktree(identity, repository_path, &worktree);
            return fail(store, task, activation, error.to_string());
        }
    };
    if cancellation_requested(store, activation)? {
        cleanup_terminal_and_worktree(identity, repository_path, &worktree);
        return finish_cancelled(store, task, activation);
    }

    if !store.freeze_candidate(activation.id, &candidate)? {
        cleanup_terminal_and_worktree(identity, repository_path, &worktree);
        return finish_cancelled(store, task, activation);
    }
    if cancellation_requested(store, activation)? {
        cleanup_terminal_and_worktree(identity, repository_path, &worktree);
        return finish_cancelled(store, task, activation);
    }

    let pinned = store.with_checking_activation(activation.id, || {
        git::pin_candidate(repository_path, &task.id, &candidate)
    });
    match pinned {
        Ok(Some(())) => {}
        Ok(None) => {
            cleanup_terminal_and_worktree(identity, repository_path, &worktree);
            return finish_cancelled(store, task, activation);
        }
        Err(error) => {
            cleanup_terminal(identity);
            return fail(
                store,
                task,
                activation,
                format!(
                    "candidate {candidate} could not be pinned; its worktree remains at {}: {error}",
                    worktree.display()
                ),
            );
        }
    }

    cleanup_terminal(identity);
    remove_worktree(repository_path, &worktree);
    if cancellation_requested(store, activation)? {
        return finish_cancelled(store, task, activation);
    }

    let check_failure = match run_checks(
        store,
        repository_path,
        &root,
        &candidate,
        checks,
        activation.id,
    ) {
        Ok(failure) => failure,
        Err(error) => Some(error.to_string()),
    };
    if cancellation_requested(store, activation)? {
        return finish_cancelled(store, task, activation);
    }
    match check_failure {
        None => {
            store.finish_activation(activation.id, activation_state::ACCEPTED, None)?;
        }
        Some(failure) => {
            store.finish_activation(activation.id, activation_state::FAILED, Some(&failure))?;
        }
    }
    complete_cancellation_or_release(store, task, activation)?;
    latest(store, task)
}

fn run_checks(
    store: &mut Store,
    repository_path: &Path,
    activation_root: &Path,
    candidate: &str,
    checks: &RepositoryChecksRecord,
    activation_id: i64,
) -> Result<Option<String>> {
    let checkout = activation_root.join("checkout");
    let logs = activation_root.join("checks");
    fs::create_dir_all(&logs)?;
    if let Err(error) = git::add_worktree(repository_path, &checkout, candidate) {
        return Ok(Some(format!(
            "could not create host check checkout: {error}"
        )));
    }
    let isolation = match Isolation::prepare(&activation_root.join("check")) {
        Ok(isolation) => isolation,
        Err(error) => {
            let _ = git::remove_worktree(repository_path, &checkout);
            return Ok(Some(format!(
                "could not prepare the host check environment: {error}"
            )));
        }
    };
    let environment = check_environment(&isolation);
    let mut specs = Vec::new();
    specs.push(("project", checks.project_check.clone()));
    for check in &checks.acceptance_checks {
        specs.push(("acceptance", check.clone()));
    }
    let count = specs.len();
    let mut runner = CheckRunner::new();
    let mut failure = None;
    for (position, (kind, check)) in specs.into_iter().enumerate() {
        if store.activation_is_cancelled(activation_id)? {
            failure = Some("activation cancelled".to_owned());
            break;
        }
        let outcome = match runner.run(&check, &checkout, &environment, &logs, position) {
            Ok(outcome) => outcome,
            Err(error) => {
                failure = Some(error.to_string());
                break;
            }
        };
        let final_check = position + 1 == count;
        if final_check {
            runner.cleanup();
        }
        let head = match git::head(&checkout) {
            Ok(head) => head,
            Err(error) => {
                failure = Some(error.to_string());
                break;
            }
        };
        let tracked_changes = match git::changes(&checkout, false) {
            Ok(changes) => changes,
            Err(error) => {
                failure = Some(error.to_string());
                break;
            }
        };
        let result = CheckResult {
            kind: kind.to_owned(),
            command: check.command.clone(),
            timeout_seconds: check.timeout_seconds,
            exit_code: outcome.exit_code,
            timed_out: outcome.timed_out,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
            tracked_changes: tracked_changes.clone(),
        };
        if let Err(error) = store.record_check(activation_id, position, &result) {
            failure = Some(error.to_string());
            break;
        }
        if head != candidate {
            failure = Some(format!(
                "host check moved HEAD from candidate {candidate} to {head}"
            ));
            break;
        }
        if outcome.timed_out {
            failure = Some(format!(
                "host check timed out after {:?} seconds",
                check.timeout_seconds
            ));
            break;
        }
        if outcome.exit_code != Some(0) {
            failure = Some(format!(
                "host check '{}' exited with {:?}",
                check.command, outcome.exit_code
            ));
            break;
        }
        if !final_check && !tracked_changes.trim().is_empty() {
            failure = Some(format!(
                "host check '{}' changed tracked files before the next check",
                check.command
            ));
            break;
        }
    }
    runner.cleanup();
    if let Err(error) = git::remove_worktree(repository_path, &checkout) {
        return Ok(Some(format!(
            "host checks completed but their checkout could not be removed: {error}"
        )));
    }
    Ok(failure)
}

fn verify_candidate(repository_path: &Path, worktree: &Path, base_sha: &str) -> Result<String> {
    let changes = git::changes(worktree, true)?;
    if !changes.trim().is_empty() {
        return Err(Error::Validation(format!(
            "writer worktree is not clean at settlement:\n{}",
            changes.trim_end()
        )));
    }
    let candidate = git::head(worktree)?;
    if candidate == base_sha {
        return Err(Error::Validation(format!(
            "writer produced no new commit on top of {base_sha}"
        )));
    }
    if !git::is_ancestor(repository_path, base_sha, &candidate)? {
        return Err(Error::Validation(format!(
            "candidate {candidate} is not a descendant of {base_sha}"
        )));
    }
    Ok(candidate)
}

fn worker_program(
    worktree: &Path,
    brief: &Path,
    launcher: &LauncherConfig,
    isolation: &Isolation,
) -> Vec<OsString> {
    let mut program = vec![OsString::from("/usr/bin/env"), OsString::from("-i")];
    for (key, value) in worker_environment(isolation) {
        let mut entry = key;
        entry.push("=");
        entry.push(value);
        program.push(entry);
    }
    program.push(OsString::from(&launcher.kind));
    program.push(OsString::from("exec"));
    program.push(OsString::from("--sandbox"));
    program.push(OsString::from("workspace-write"));
    program.push(OsString::from("--cd"));
    program.push(worktree.as_os_str().to_owned());
    if let Some(model) = launcher.model.as_deref() {
        program.push(OsString::from("--model"));
        program.push(OsString::from(model));
    }
    program.push(OsString::from(format!(
        "Read the brief at {} and implement the task. Commit your work in this worktree with git.",
        brief.display()
    )));
    program
}

fn validate_native_cli(kind: &str) -> Result<()> {
    let output = Command::new(kind)
        .args(["exec", "--help"])
        .output()
        .map_err(|error| {
            Error::Validation(format!(
                "supported native CLI '{kind}' is not available: {error}"
            ))
        })?;
    let help = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if !output.status.success() || !help.contains("workspace-write") {
        return Err(Error::Validation(format!(
            "supported native CLI '{kind}' does not advertise its workspace-write sandbox; refusing to start an unsandboxed writer"
        )));
    }
    Ok(())
}

fn write_brief(task: &TaskRecord, brief: &Path) -> Result<()> {
    let mut contents = format!(
        "# Task {}\n\nRepository: {}\nBase commit: {}\n\n## Instructions\n\n{}\n",
        task.id, task.repository_id, task.base_sha, task.instructions
    );
    if !task.acceptance.is_empty() {
        contents.push_str("\n## Acceptance\n\n");
        for criterion in &task.acceptance {
            contents.push_str("- ");
            contents.push_str(criterion);
            contents.push('\n');
        }
    }
    fs::write(brief, contents)?;
    let mut permissions = fs::metadata(brief)?.permissions();
    permissions.set_mode(0o444);
    fs::set_permissions(brief, permissions)?;
    Ok(())
}

fn supersede(store: &mut Store, previous: &ActivationRow) -> Result<()> {
    if previous.state == activation_state::CHECKING {
        return Err(Error::Conflict(format!(
            "task '{}' is already running host checks",
            previous.task_id
        )));
    }
    let Some(activation) = store.cancel_activation(&previous.task_id)? else {
        return Ok(());
    };
    let identity = TerminalIdentity::stored(
        activation.terminal_name.clone(),
        activation.owner_key.clone(),
        &activation.repository_id,
        &activation.task_id,
        activation.id,
    );
    for warning in Terminal::default().cleanup(&identity) {
        eprintln!("warning: {warning}");
    }
    if !wait_for_quiescence(store, &previous.task_id, Duration::from_secs(10))? {
        return Err(Error::Conflict(format!(
            "task '{}' is still cancelling its previous activation",
            previous.task_id
        )));
    }
    Ok(())
}

fn cleanup_terminal_and_worktree(
    identity: &TerminalIdentity,
    repository_path: &Path,
    worktree: &Path,
) {
    cleanup_terminal(identity);
    remove_worktree(repository_path, worktree);
}

fn cleanup_terminal(identity: &TerminalIdentity) {
    for warning in Terminal::default().cleanup(identity) {
        eprintln!("warning: {warning}");
    }
}

fn remove_worktree(repository_path: &Path, worktree: &Path) {
    if worktree.exists() {
        if let Err(error) = git::remove_worktree(repository_path, worktree) {
            eprintln!(
                "warning: could not remove worktree '{}': {error}",
                worktree.display()
            );
        }
    }
}

fn fail(
    store: &mut Store,
    task: &TaskRecord,
    activation: &ActivationRow,
    failure: String,
) -> Result<ActivationRecord> {
    finish_and_read(
        store,
        task,
        activation,
        activation_state::FAILED,
        Some(&failure),
    )
}

fn finish_and_read(
    store: &mut Store,
    task: &TaskRecord,
    activation: &ActivationRow,
    state: &str,
    failure: Option<&str>,
) -> Result<ActivationRecord> {
    store.finish_activation(activation.id, state, failure)?;
    complete_cancellation_or_release(store, task, activation)?;
    latest(store, task)
}

fn latest(store: &Store, task: &TaskRecord) -> Result<ActivationRecord> {
    latest_by_id(store, &task.id)
}

fn latest_by_id(store: &Store, task_id: &str) -> Result<ActivationRecord> {
    store
        .latest_activation(task_id)?
        .ok_or_else(|| Error::NotFound {
            kind: "activation",
            id: task_id.to_owned(),
        })
}

fn wait_for_quiescence(store: &Store, task_id: &str, timeout: Duration) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        if store.active_activation(task_id)?.is_none() {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn complete_cancellation_or_release(
    store: &mut Store,
    task: &TaskRecord,
    activation: &ActivationRow,
) -> Result<()> {
    if !store.complete_cancellation(activation.id)? {
        store.release_task_lease(&task.id, activation.id)?;
    }
    Ok(())
}

fn cancellation_requested(store: &Store, activation: &ActivationRow) -> Result<bool> {
    store.activation_is_cancelled(activation.id)
}

fn finish_cancelled(
    store: &mut Store,
    task: &TaskRecord,
    activation: &ActivationRow,
) -> Result<ActivationRecord> {
    complete_cancellation_or_release(store, task, activation)?;
    latest(store, task)
}

fn activation_root(
    state_directory: &Path,
    repository_id: &str,
    task_id: &str,
    activation_id: i64,
) -> PathBuf {
    state_directory
        .join("activations")
        .join(repository_id)
        .join(task_id)
        .join(activation_id.to_string())
}

fn path_text(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::Validation(format!("path '{}' is not UTF-8", path.display())))
}
