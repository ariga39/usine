use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use serde::Serialize;
use tokio::io::AsyncReadExt;

use crate::error::{Error, Result};
use crate::git;
use crate::sandbox;
use crate::store::{
    self, CheckEvidence, CheckKind, CheckStatus, CodeJob, CodeJobStatus, Repository,
    RepositoryConfiguration, Task,
};

const MAX_STORED_OUTPUT: usize = 64 * 1024;
const MAX_FAILURE_LENGTH: usize = 8192;
const MAX_EXIT_CODE_READ: usize = 64;

/// One completed on-demand `usine task run` request.
#[derive(Debug, Serialize)]
pub struct RunOutcome {
    pub task: Task,
    pub job: CodeJob,
}

/// Owns the durable database handle and the environment needed to run `CodeJob`s.
pub struct Engine {
    database: Arc<Mutex<Connection>>,
    state_dir: PathBuf,
    namespace: String,
    msb: String,
}

impl Engine {
    pub fn new(state_dir: PathBuf, database: Arc<Mutex<Connection>>, msb: String) -> Result<Self> {
        let namespace = git::state_namespace(&state_dir)?;
        Ok(Self {
            database,
            state_dir,
            namespace,
            msb,
        })
    }

    pub fn with<T>(&self, operation: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut connection = self
            .database
            .lock()
            .map_err(|_| Error::internal("database lock is poisoned"))?;
        operation(&mut connection)
    }

    /// Run one CodeJob for an admitted Task, waiting for its durable outcome.
    pub async fn run(&self, task_id: i64) -> Result<RunOutcome> {
        let task = self.with(|connection| store::get_task(connection, task_id))?;
        let repository =
            self.with(|connection| store::get_repository(connection, task.repository_id))?;
        let configuration = self
            .with(|connection| store::get_repository_configuration(connection, repository.id))?
            .ok_or_else(|| {
                Error::invalid(format!(
                    "repository {} has no sandbox/check configuration",
                    repository.id
                ))
            })?;
        if task.base_sha.is_empty() {
            return Err(Error::invalid(format!("task {task_id} has no source_sha")));
        }
        if !git::is_commit(&repository.common_dir, &task.base_sha).await? {
            return Err(Error::invalid(format!(
                "task {task_id} source {} is not a commit in repository {}",
                task.base_sha, repository.id
            )));
        }
        sandbox::probe(&self.msb).await?;
        let _repository_lock = git::lock_repository(&repository.common_dir)?;

        let job = self.with(|connection| {
            store::start_code_job(
                connection,
                repository.id,
                task.id,
                &task.base_sha,
                &self.namespace,
            )
        })?;

        let completion = match self.execute(&task, &job, &repository, &configuration).await {
            Ok(completion) => completion,
            Err(error) => Completion::failed(format!("code job could not finish: {error}")),
        };
        let job = self.with(|connection| {
            store::finish_code_job(
                connection,
                job.id,
                completion.status,
                completion.candidate_sha.as_deref(),
                &completion.checks,
                completion.failure.as_deref(),
            )
        })?;
        let task = self.with(|connection| store::get_task(connection, task_id))?;
        Ok(RunOutcome { task, job })
    }

    async fn execute(
        &self,
        task: &Task,
        job: &CodeJob,
        repository: &Repository,
        configuration: &RepositoryConfiguration,
    ) -> Result<Completion> {
        let run_dir = git::run_directory(&self.state_dir, job.id);
        let implementer_dir = run_dir.join("implementer");
        let implementer_brief = implementer_dir.join("brief");
        let implementer_exchange = implementer_dir.join("exchange");
        create_directory(&implementer_brief).await?;
        create_directory(&implementer_exchange).await?;

        if let Err(error) = self
            .prepare_implementer(
                task,
                job,
                repository,
                configuration,
                &implementer_brief,
                &implementer_exchange,
            )
            .await
        {
            let cleanup = remove_directory(&run_dir).await;
            return Ok(Completion::failed(cleanup_failure(
                format!("cannot prepare implementer VM: {error}"),
                cleanup,
            )));
        }

        let run = match sandbox::run(sandbox::SandboxRequest {
            msb: &self.msb,
            name: &job.implementer_vm,
            image: &configuration.image,
            max_duration_seconds: configuration.max_duration_seconds,
            brief_dir: &implementer_brief,
            exchange_dir: &implementer_exchange,
            environment: &[("USINE_SOURCE_SHA", job.source_sha.clone())],
            script: "implement.sh",
        })
        .await
        {
            Ok(run) => run,
            Err(error) => {
                let mut failure = format!("implementer VM could not start: {error}");
                if let Err(error) = sandbox::remove(&self.msb, &job.implementer_vm).await {
                    failure = join_failure(Some(failure), format!("{error}"));
                }
                if let Err(error) = remove_directory(&run_dir).await {
                    failure = join_failure(Some(failure), format!("{error}"));
                }
                return Ok(Completion::failed(failure));
            }
        };

        let mut failure = None;
        let mut candidate_sha = None;
        if let Err(error) = sandbox::remove(&self.msb, &job.implementer_vm).await {
            failure = Some(format!("{error}"));
        } else if run.timed_out {
            failure = Some(format!(
                "implementer VM exceeded {} seconds",
                configuration.max_duration_seconds
            ));
        } else if !run.success {
            failure = Some(worker_failure("implementer", &run));
        } else {
            match self
                .freeze_candidate(job, repository, &implementer_exchange)
                .await
            {
                Ok(sha) => candidate_sha = Some(sha),
                Err(error) => failure = Some(format!("{error}")),
            }
        }

        if let Err(error) = remove_directory(&implementer_dir).await {
            failure = Some(join_failure(failure, format!("{error}")));
        }

        if let Some(failure) = failure {
            return Ok(Completion::failed(failure).with_candidate(candidate_sha));
        }

        let verifier_dir = run_dir.join("verifier");
        let verifier_brief = verifier_dir.join("brief");
        let verifier_exchange = verifier_dir.join("exchange");
        create_directory(&verifier_brief).await?;
        create_directory(&verifier_exchange).await?;
        let candidate_sha = candidate_sha.ok_or_else(|| {
            Error::internal(format!("code job {} has no frozen candidate", job.id))
        })?;
        if let Err(error) = self
            .prepare_verifier(
                job,
                configuration,
                repository,
                &verifier_brief,
                &verifier_exchange,
            )
            .await
        {
            let cleanup = remove_directory(&run_dir).await;
            return Ok(Completion::failed(cleanup_failure(
                format!("cannot prepare verification VM: {error}"),
                cleanup,
            ))
            .with_candidate(Some(candidate_sha)));
        }

        let run = match sandbox::run(sandbox::SandboxRequest {
            msb: &self.msb,
            name: &job.verifier_vm,
            image: &configuration.image,
            max_duration_seconds: configuration.max_duration_seconds,
            brief_dir: &verifier_brief,
            exchange_dir: &verifier_exchange,
            environment: &[("USINE_CANDIDATE_SHA", candidate_sha.clone())],
            script: "verify.sh",
        })
        .await
        {
            Ok(run) => run,
            Err(error) => {
                let mut failure = format!("verification VM could not start: {error}");
                if let Err(error) = sandbox::remove(&self.msb, &job.verifier_vm).await {
                    failure = join_failure(Some(failure), format!("{error}"));
                }
                if let Err(error) = remove_directory(&run_dir).await {
                    failure = join_failure(Some(failure), format!("{error}"));
                }
                return Ok(Completion::failed(failure).with_candidate(Some(candidate_sha)));
            }
        };

        if let Err(error) = sandbox::remove(&self.msb, &job.verifier_vm).await {
            let mut failure = format!("{error}");
            if let Err(error) = remove_directory(&run_dir).await {
                failure = join_failure(Some(failure), format!("{error}"));
            }
            return Ok(Completion::failed(failure).with_candidate(Some(candidate_sha)));
        }

        let checks = read_checks(configuration, &verifier_exchange).await;
        let directory_cleanup = remove_directory(&run_dir).await;
        let mut failure = directory_cleanup.err().map(|error| format!("{error}"));
        let checks = match checks {
            Ok(checks) => checks,
            Err(error) => {
                return Ok(
                    Completion::failed(join_failure(failure, format!("{error}")))
                        .with_candidate(Some(candidate_sha)),
                );
            }
        };
        let evidence_failure = evidence_failure(configuration, &checks);
        let worker_failed = run.timed_out || !run.success;
        if worker_failed {
            failure = Some(join_failure(failure, worker_failure("verification", &run)));
        }
        let passed = failure.is_none()
            && !worker_failed
            && evidence_failure.is_none()
            && checks
                .iter()
                .all(|check| check.status == CheckStatus::Passed);
        let status = if passed {
            CodeJobStatus::Succeeded
        } else {
            CodeJobStatus::Failed
        };
        let failure = match failure {
            Some(failure) => Some(failure),
            None => evidence_failure,
        };
        Ok(Completion {
            status,
            candidate_sha: Some(candidate_sha),
            checks,
            failure,
        })
    }

    async fn prepare_implementer(
        &self,
        task: &Task,
        job: &CodeJob,
        repository: &Repository,
        configuration: &RepositoryConfiguration,
        brief_dir: &Path,
        exchange_dir: &Path,
    ) -> Result<()> {
        write_read_only(
            &brief_dir.join("brief.md"),
            implementer_brief(task, job, configuration).as_bytes(),
        )
        .await?;
        write_read_only(
            &brief_dir.join("implement.sh"),
            IMPLEMENTER_SCRIPT.as_bytes(),
        )
        .await?;
        git::export_bundle(
            &repository.common_dir,
            &job.source_sha,
            &git::source_export_ref(&self.namespace, job.id),
            &exchange_dir.join("base.bundle"),
        )
        .await
    }

    async fn freeze_candidate(
        &self,
        job: &CodeJob,
        repository: &Repository,
        exchange_dir: &Path,
    ) -> Result<String> {
        validate_exchange_directory(exchange_dir).await?;
        let bundle = exchange_dir.join("candidate.bundle");
        let metadata = match tokio::fs::symlink_metadata(&bundle).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::invalid(
                    "implementer produced no candidate bundle (dirty or empty worktree)",
                ));
            }
            Err(error) => {
                return Err(Error::internal(format!(
                    "cannot inspect {}: {error}",
                    bundle.display()
                )));
            }
        };
        if !is_regular_single_link(&metadata) {
            return Err(Error::invalid(
                "implementer candidate bundle must be a regular file",
            ));
        }
        if metadata.len() == 0 {
            return Err(Error::invalid(
                "implementer produced an empty candidate bundle",
            ));
        }
        git::verify_bundle(&repository.common_dir, &bundle).await?;
        let candidate_sha = git::bundle_head(&bundle).await?;
        if candidate_sha == job.source_sha {
            return Err(Error::invalid(
                "implementer produced no commit beyond the source SHA",
            ));
        }
        let destination = git::candidate_ref(&self.namespace, job.id);
        git::import_bundle(
            &repository.common_dir,
            &bundle,
            &candidate_sha,
            &destination,
        )
        .await?;
        if !git::is_commit(&repository.common_dir, &candidate_sha).await? {
            git::delete_ref(&repository.common_dir, &destination).await?;
            return Err(Error::invalid(format!(
                "candidate {candidate_sha} is not a commit"
            )));
        }
        if !git::is_strict_ancestor(&repository.common_dir, &job.source_sha, &candidate_sha).await?
        {
            git::delete_ref(&repository.common_dir, &destination).await?;
            return Err(Error::invalid(format!(
                "candidate {candidate_sha} is not a descendant of source {}",
                job.source_sha
            )));
        }
        self.with(|connection| {
            store::record_code_job_candidate(connection, job.id, &candidate_sha)
        })?;
        Ok(candidate_sha)
    }

    async fn prepare_verifier(
        &self,
        job: &CodeJob,
        configuration: &RepositoryConfiguration,
        repository: &Repository,
        brief_dir: &Path,
        exchange_dir: &Path,
    ) -> Result<()> {
        write_read_only(
            &brief_dir.join("check-project.sh"),
            configuration.project_check.command.as_bytes(),
        )
        .await?;
        for (index, check) in configuration.acceptance_checks.iter().enumerate() {
            write_check(brief_dir, &acceptance_index(index), &check.command).await?;
        }
        write_read_only(
            &brief_dir.join("verify.sh"),
            verification_script(configuration).as_bytes(),
        )
        .await?;
        git::export_ref_bundle(
            &repository.common_dir,
            &git::candidate_ref(&self.namespace, job.id),
            &exchange_dir.join("verify.bundle"),
        )
        .await
    }
}

async fn write_check(dir: &Path, index: &str, command: &str) -> Result<()> {
    write_read_only(&dir.join(format!("check-{index}.sh")), command.as_bytes()).await
}

fn acceptance_index(index: usize) -> String {
    format!("acceptance-{index}")
}

async fn create_directory(path: &Path) -> Result<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true);
    builder.mode(0o700);
    builder
        .create(path)
        .await
        .map_err(|error| Error::internal(format!("cannot create {}: {error}", path.display())))
}

async fn remove_directory(path: &Path) -> Result<()> {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::internal(format!(
            "cannot remove {}: {error}",
            path.display()
        ))),
    }
}

async fn validate_exchange_directory(path: &Path) -> Result<()> {
    let metadata = tokio::fs::symlink_metadata(path).await.map_err(|error| {
        Error::internal(format!(
            "cannot inspect exchange {}: {error}",
            path.display()
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::invalid(format!(
            "exchange {} must be a regular directory",
            path.display()
        )));
    }
    Ok(())
}

fn is_regular_single_link(metadata: &std::fs::Metadata) -> bool {
    metadata.file_type().is_file() && !metadata.file_type().is_symlink() && metadata.nlink() == 1
}

async fn write_read_only(path: &Path, contents: &[u8]) -> Result<()> {
    tokio::fs::write(path, contents)
        .await
        .map_err(|error| Error::internal(format!("cannot write {}: {error}", path.display())))?;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444))
        .await
        .map_err(|error| Error::internal(format!("cannot restrict {}: {error}", path.display())))
}

fn implementer_brief(
    task: &Task,
    job: &CodeJob,
    configuration: &RepositoryConfiguration,
) -> String {
    let mut brief = String::new();
    brief.push_str("# Usine CodeJob brief\n\n");
    brief.push_str(&format!("Source commit: {}\n\n", job.source_sha));
    brief.push_str("## Acceptance items\n\n");
    if task.acceptance.is_empty() {
        brief.push_str("No acceptance items were supplied.\n");
    } else {
        for item in &task.acceptance {
            brief.push_str("- ");
            brief.push_str(item);
            brief.push('\n');
        }
    }
    brief.push_str("\n## Project check\n\n```sh\n");
    brief.push_str(&configuration.project_check.command);
    brief.push_str("\n```\n\n");
    brief.push_str(
        "Implement every acceptance item in the current repository. \
         Commit all changes with git. Do not rewrite the source commit. \
         Leave the working tree clean and do not modify this brief.\n",
    );
    brief
}

fn verification_script(configuration: &RepositoryConfiguration) -> String {
    let mut script = String::from(
        "set -u\n\
         mkdir -p \"$USINE_WORK/repo\" \"$USINE_EXCHANGE/results\"\n\
         git init -q \"$USINE_WORK/repo\" || exit 30\n\
         cd \"$USINE_WORK/repo\" || exit 31\n\
         git fetch -q \"$USINE_EXCHANGE/verify.bundle\" \"$USINE_CANDIDATE_SHA\" || exit 32\n\
         git checkout -q \"$USINE_CANDIDATE_SHA\" || exit 33\n\
         run_check() {\n\
           index=\"$1\"\n\
           limit=\"$2\"\n\
           output=\"$USINE_EXCHANGE/results/$index.output\"\n\
           timeout --signal=TERM --kill-after=5s \"${limit}s\" /bin/bash \"$USINE_BRIEF/check-$index.sh\" 2>&1 | { head -c @EVIDENCE_LIMIT@ > \"$output\"; cat >/dev/null; }\n\
           code=\"${PIPESTATUS[0]}\"\n\
           printf '%s\\n' \"$code\" > \"$USINE_EXCHANGE/results/$index.exit\"\n\
           return \"$code\"\n\
         }\n",
    );
    script.push_str(&format!(
        "if ! run_check project {}; then\n  exit 1\nfi\n",
        timeout_seconds(configuration.project_check.timeout_ms)
    ));
    if !configuration.acceptance_checks.is_empty() {
        script.push_str("failed=0\n");
        for (index, check) in configuration.acceptance_checks.iter().enumerate() {
            script.push_str(&format!(
                "run_check {} {} || failed=1\n",
                acceptance_index(index),
                timeout_seconds(check.timeout_ms)
            ));
        }
        script.push_str("exit \"$failed\"\n");
    } else {
        script.push_str("exit 0\n");
    }
    script.replace("@EVIDENCE_LIMIT@", &MAX_STORED_OUTPUT.to_string())
}

fn timeout_seconds(timeout_ms: u64) -> u64 {
    timeout_ms.div_ceil(1000).max(1)
}

async fn read_checks(
    configuration: &RepositoryConfiguration,
    exchange_dir: &Path,
) -> Result<Vec<CheckEvidence>> {
    validate_exchange_directory(exchange_dir).await?;
    let results = exchange_dir.join("results");
    match tokio::fs::symlink_metadata(&results).await {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(Error::invalid(
                    "verification results must be a regular directory",
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(Error::internal(format!(
                "cannot inspect {}: {error}",
                results.display()
            )));
        }
    }
    let mut checks = Vec::new();
    if let Some(check) = read_check(
        exchange_dir,
        "project",
        "project".to_owned(),
        CheckKind::Project,
        &configuration.project_check.command,
    )
    .await?
    {
        checks.push(check);
        if checks[0].status == CheckStatus::Failed {
            return Ok(checks);
        }
    } else {
        return Ok(checks);
    }
    for (index, check) in configuration.acceptance_checks.iter().enumerate() {
        let Some(evidence) = read_check(
            exchange_dir,
            &acceptance_index(index),
            check.id.clone(),
            CheckKind::Acceptance,
            &check.command,
        )
        .await?
        else {
            break;
        };
        checks.push(evidence);
    }
    Ok(checks)
}

async fn read_check(
    exchange_dir: &Path,
    index: &str,
    id: String,
    kind: CheckKind,
    command: &str,
) -> Result<Option<CheckEvidence>> {
    let results = exchange_dir.join("results");
    let exit_path = results.join(format!("{index}.exit"));
    let Some((exit_text, truncated)) = read_regular_file(&exit_path, MAX_EXIT_CODE_READ).await?
    else {
        return Ok(None);
    };
    if truncated {
        return Err(Error::invalid(format!(
            "verification produced an oversized exit code in {}",
            exit_path.display()
        )));
    }
    let exit_code = exit_text.trim().parse::<i32>().map_err(|_| {
        Error::internal(format!(
            "verification produced an invalid exit code in {}",
            exit_path.display()
        ))
    })?;
    let output_path = results.join(format!("{index}.output"));
    let Some((output, _)) = read_regular_file(&output_path, MAX_STORED_OUTPUT).await? else {
        return Ok(None);
    };
    Ok(Some(CheckEvidence {
        id,
        kind,
        command: command.to_owned(),
        status: if exit_code == 0 {
            CheckStatus::Passed
        } else {
            CheckStatus::Failed
        },
        exit_code: Some(exit_code),
        output,
    }))
}

async fn read_regular_file(path: &Path, limit: usize) -> Result<Option<(String, bool)>> {
    let metadata = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(Error::internal(format!(
                "cannot inspect {}: {error}",
                path.display()
            )));
        }
    };
    if !is_regular_single_link(&metadata) {
        return Err(Error::invalid(format!(
            "{} must be a regular file",
            path.display()
        )));
    }
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|error| Error::internal(format!("cannot read {}: {error}", path.display())))?;
    let read_limit = u64::try_from(limit)
        .map_err(|_| Error::internal("evidence limit is too large"))?
        .saturating_add(1);
    let mut bytes = Vec::new();
    file.take(read_limit)
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| Error::internal(format!("cannot read {}: {error}", path.display())))?;
    let truncated = bytes.len() > limit;
    if truncated {
        bytes.truncate(limit);
    }
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        text.push('…');
    }
    Ok(Some((text, truncated)))
}

fn evidence_failure(
    configuration: &RepositoryConfiguration,
    checks: &[CheckEvidence],
) -> Option<String> {
    let project = checks.iter().find(|check| check.kind == CheckKind::Project);
    let Some(project) = project else {
        return Some("verification produced no project check evidence".to_owned());
    };
    if project.status == CheckStatus::Failed {
        return None;
    }
    let expected = configuration.acceptance_checks.len();
    let actual = checks
        .iter()
        .filter(|check| check.kind == CheckKind::Acceptance)
        .count();
    if actual != expected {
        return Some(format!(
            "verification produced evidence for {actual} of {expected} acceptance checks"
        ));
    }
    None
}

fn worker_failure(phase: &str, run: &sandbox::SandboxRun) -> String {
    if run.timed_out {
        return format!("{phase} VM exceeded its maximum duration");
    }
    if run.stderr.is_empty() {
        format!(
            "{phase} VM failed with exit code {}",
            run.exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "unknown".to_owned())
        )
    } else {
        format!("{phase} VM failed: {}", run.stderr)
    }
}

fn cleanup_failure(message: String, cleanup: Result<()>) -> String {
    match cleanup {
        Ok(()) => message,
        Err(error) => format!("{message}; {error}"),
    }
}

fn join_failure(current: Option<String>, next: String) -> String {
    match current {
        Some(current) => format!("{current}; {next}"),
        None => next,
    }
}

fn truncate(value: String, limit: usize) -> String {
    if value.len() <= limit {
        return value;
    }
    let mut end = limit;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

struct Completion {
    status: CodeJobStatus,
    candidate_sha: Option<String>,
    checks: Vec<CheckEvidence>,
    failure: Option<String>,
}

impl Completion {
    fn failed(failure: String) -> Self {
        Self {
            status: CodeJobStatus::Failed,
            candidate_sha: None,
            checks: Vec::new(),
            failure: Some(truncate(failure, MAX_FAILURE_LENGTH)),
        }
    }

    fn with_candidate(mut self, candidate_sha: Option<String>) -> Self {
        self.candidate_sha = candidate_sha;
        self
    }
}

const IMPLEMENTER_SCRIPT: &str = r#"set -u
mkdir -p "$USINE_WORK/repo" || exit 10
git init -q "$USINE_WORK/repo" || exit 11
cd "$USINE_WORK/repo" || exit 12
git fetch -q "$USINE_EXCHANGE/base.bundle" "$USINE_SOURCE_SHA" || exit 13
git checkout -q "$USINE_SOURCE_SHA" || exit 14
git config user.name "Usine Implementer"
git config user.email "implementer@usine.invalid"
opencode run --auto --file "$USINE_BRIEF/brief.md" "Implement the brief. Commit all changes with git."
status=$?
if [ "$status" -ne 0 ]; then
  exit "$status"
fi
if [ -n "$(git status --porcelain)" ]; then
  echo "dirty guest working tree; commit or remove the pending changes" >&2
  exit 21
fi
head="$(git rev-parse HEAD)" || exit 22
if [ "$head" = "$USINE_SOURCE_SHA" ]; then
  echo "empty implementer run; no commit beyond the source SHA" >&2
  exit 23
fi
git bundle create "$USINE_EXCHANGE/candidate.bundle" HEAD || exit 24
"#;
