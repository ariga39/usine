use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use serde::Serialize;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::git;
use crate::sandbox::{self, RunInterruption};
use crate::store::{
    self, AcceptanceCheck, CheckEvidence, CheckKind, CheckStatus, CodeJob, CodeJobStatus,
    ManualRun, RepairFeedback, Repository, RepositoryConfiguration, Task,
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

/// A pre-flight-validated `CodeJob` that is ready to create durable state.
pub struct PreparedRun {
    task: Task,
    repository: Repository,
    configuration: RepositoryConfiguration,
    source_sha: String,
    repair: Option<RepairFeedback>,
    check_failure_run_ids: Option<Vec<i64>>,
    sync: Option<SyncSeed>,
    /// Verify the source commit exactly as observed without running an
    /// implementer or changing the commit.
    verify_only: bool,
    manual_run: Option<ManualRun>,
    _repository_lock: git::RepositoryLock,
}

/// One synchronization seeded with the candidate and its latest base commit.
struct SyncSeed {
    /// The observed base commit that deduplicates this attempt.
    base_sha: String,
    /// The fetched base head that will actually be merged.
    latest_sha: String,
}

/// Host-side result of merging a fetched base into the candidate.
enum SyncMerge {
    Clean(String),
    Conflicts,
    Interrupted(CodeJobStatus),
}

/// Result of the conflict-resolving implementer phase.
enum Implementation {
    Candidate(String),
    Done(Completion),
}

/// The kind of CodeJob the reconciler asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeJobRequest {
    Initial,
    Manual(ManualRun),
    Repair {
        reviewed_sha: String,
        review_id: i64,
    },
    CheckFailureRepair {
        reviewed_sha: String,
        failed_run_ids: Vec<i64>,
    },
    /// Merge the latest base into a verified candidate, resolving conflicts
    /// without dropping any acceptance item.
    Sync {
        candidate_sha: String,
        base_sha: String,
    },
    /// Fetch and verify one explicitly adopted external pull-request head.
    Adopt {
        head_sha: String,
    },
}

/// Validate the shared repair boundary before resolving trigger evidence.
fn repair_target(task: Task, task_id: i64, reviewed_sha: &str) -> Result<Task> {
    if !matches!(
        task.status,
        crate::store::TaskStatus::Checked | crate::store::TaskStatus::AwaitingDecision
    ) || !task.delivery_pending
    {
        return Err(Error::conflict(format!(
            "task {task_id} is {} without pending delivery and cannot be repaired",
            task.status.as_str()
        )));
    }
    if task.candidate_sha.as_deref() != Some(reviewed_sha) {
        return Err(Error::conflict(format!(
            "task {task_id} candidate no longer matches reviewed commit {reviewed_sha}"
        )));
    }
    Ok(task)
}

struct PhasePaths<'a> {
    brief: &'a Path,
    exchange: &'a Path,
}

/// Cancellation sources shared by an automatic or on-demand run.
#[derive(Clone)]
pub struct RunControl {
    pub cancel: CancellationToken,
    pub shutdown: CancellationToken,
}

impl RunControl {
    pub fn detached() -> Self {
        Self {
            cancel: CancellationToken::new(),
            shutdown: CancellationToken::new(),
        }
    }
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

    pub(crate) fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Retry exact VM removal for jobs left pending by a prior daemon instance.
    ///
    /// Running jobs are first made durably `interrupted`. Failed or cancelled
    /// jobs keep their terminal status. Only repositories with pending jobs are
    /// touched. Under the shared repository lock, this state directory retries
    /// only its own recorded VM names and clears the durable job after
    /// confirmed removal or absence.
    pub async fn recover_interrupted_jobs(&self) -> Result<()> {
        let jobs = self.with(store::mark_running_jobs_interrupted)?;
        let mut repository_ids = jobs.iter().map(|job| job.repository_id).collect::<Vec<_>>();
        repository_ids.sort_unstable();
        repository_ids.dedup();
        for repository_id in repository_ids {
            let repository =
                self.with(|connection| store::get_repository(connection, repository_id))?;
            let pending = jobs
                .iter()
                .filter(|job| job.repository_id == repository_id)
                .collect::<Vec<_>>();
            let _repository_lock = match git::lock_repository(&repository.common_dir) {
                Ok(lock) => lock,
                Err(Error::Conflict(_)) => continue,
                Err(error) => {
                    eprintln!(
                        "usine: cannot recover repository {}: {error}",
                        repository.id
                    );
                    continue;
                }
            };
            let failures = self.remove_recorded_vms(&pending).await;
            if failures.is_empty() {
                for job in pending {
                    self.with(|connection| store::clear_cleanup_pending(connection, job.id))?;
                }
            } else {
                for failure in failures {
                    eprintln!("usine: {failure}");
                }
            }
        }
        Ok(())
    }

    /// Retry exact VM removal for a repository blocked by local pending cleanup.
    ///
    /// The repository lock keeps this retry from racing a live CodeJob. Pending
    /// records are cleared only after every recorded VM is confirmed absent.
    pub async fn retry_pending_cleanup(&self, repository_id: i64) -> Result<Vec<CodeJob>> {
        let repository =
            self.with(|connection| store::get_repository(connection, repository_id))?;
        let pending =
            self.with(|connection| store::pending_cleanup_jobs(connection, repository_id))?;
        if pending.is_empty() {
            return Ok(pending);
        }
        let _repository_lock = git::lock_repository(&repository.common_dir)?;
        let pending =
            self.with(|connection| store::pending_cleanup_jobs(connection, repository_id))?;
        let pending_refs = pending.iter().collect::<Vec<_>>();
        let failures = self.remove_recorded_vms(&pending_refs).await;
        if !failures.is_empty() {
            return Err(Error::internal(failures.join("; ")));
        }
        for job in &pending {
            self.with(|connection| store::clear_cleanup_pending(connection, job.id))?;
        }
        let mut recovered = Vec::with_capacity(pending.len());
        for job in &pending {
            recovered.push(self.with(|connection| store::get_code_job(connection, job.id))?);
        }
        Ok(recovered)
    }

    async fn remove_recorded_vms(&self, jobs: &[&CodeJob]) -> Vec<String> {
        let mut failures = Vec::new();
        for job in jobs {
            for name in [&job.implementer_vm, &job.verifier_vm] {
                if name.is_empty() {
                    continue;
                }
                if let Err(error) = sandbox::remove(&self.msb, name).await {
                    failures.push(format!(
                        "cannot remove pending CodeJob {} VM {name}: {error}",
                        job.id
                    ));
                }
            }
        }
        failures
    }

    /// Validate every pre-flight fact without creating a VM or CodeJob.
    pub async fn prepare(&self, task_id: i64) -> Result<PreparedRun> {
        self.prepare_request(task_id, &CodeJobRequest::Initial)
            .await
    }

    /// Validate one reconciler-requested `CodeJob` before creating state.
    pub async fn prepare_request(
        &self,
        task_id: i64,
        request: &CodeJobRequest,
    ) -> Result<PreparedRun> {
        let task = self.with(|connection| store::get_task(connection, task_id))?;
        match request {
            CodeJobRequest::Initial => {
                if task.status != crate::store::TaskStatus::Admitted {
                    return Err(Error::conflict(format!(
                        "task {task_id} is {} and cannot start an initial CodeJob",
                        task.status.as_str()
                    )));
                }
                let source_sha = task.base_sha.clone();
                self.prepare_for(task, source_sha, None, None, None, false)
                    .await
            }
            CodeJobRequest::Manual(manual_run) => {
                let candidate =
                    self.with(|connection| store::manual_run_source(connection, &task))?;
                let mut sync = None;
                let mut verify_only = false;
                let source_sha = match manual_run {
                    ManualRun::Feedback { feedback } => {
                        if feedback.trim().is_empty() {
                            return Err(Error::invalid("feedback must contain instructions"));
                        }
                        if feedback.len() > store::MAX_REPAIR_FEEDBACK_LENGTH {
                            return Err(Error::invalid(format!(
                                "feedback must be at most {} bytes",
                                store::MAX_REPAIR_FEEDBACK_LENGTH
                            )));
                        }
                        candidate
                    }
                    ManualRun::Sync => {
                        if let Some(failure) = task.merge_commit_sync_conflict() {
                            return Err(Error::conflict(failure));
                        }
                        let latest_sha = match &task.delivery {
                            Some(settings) => self.fetch_latest_base(&task, settings, None).await?,
                            None => {
                                crate::remote::resolve_sync_target(
                                    self,
                                    task.repository_id,
                                    task.id,
                                )
                                .await?
                            }
                        };
                        sync = Some(SyncSeed {
                            base_sha: latest_sha.clone(),
                            latest_sha,
                        });
                        candidate
                    }
                    ManualRun::Verify { head_sha } => {
                        self.with(|connection| {
                            store::require_manual_head(connection, &task, head_sha)
                        })?;
                        self.fetch_pull_request_head(&task, head_sha, &RunControl::detached())
                            .await?;
                        verify_only = true;
                        head_sha.clone()
                    }
                };
                let mut prepared = self
                    .prepare_for(task, source_sha, None, None, sync, verify_only)
                    .await?;
                prepared.manual_run = Some(manual_run.clone());
                Ok(prepared)
            }
            CodeJobRequest::Repair {
                reviewed_sha,
                review_id,
            } => {
                let task = repair_target(task, task_id, reviewed_sha)?;
                let settings = task.delivery.clone().ok_or_else(|| {
                    Error::invalid(format!(
                        "task {task_id} has no bound GitHub delivery settings"
                    ))
                })?;
                let feedback = self
                    .with(|connection| {
                        let allow_commented = store::repair_decision_exists(
                            connection,
                            task_id,
                            reviewed_sha,
                            *review_id,
                        )?;
                        store::repair_feedback(
                            connection,
                            task_id,
                            reviewed_sha,
                            *review_id,
                            &settings.trusted_reviewers,
                            allow_commented,
                        )
                    })?
                    .ok_or_else(|| {
                        Error::conflict(format!(
                            "review {review_id} is no longer a trusted repair trigger \
                             on {reviewed_sha}"
                        ))
                    })?;
                self.prepare_for(
                    task,
                    reviewed_sha.clone(),
                    Some(feedback),
                    None,
                    None,
                    false,
                )
                .await
            }
            CodeJobRequest::CheckFailureRepair {
                reviewed_sha,
                failed_run_ids,
            } => {
                let task = repair_target(task, task_id, reviewed_sha)?;
                let feedback = self
                    .with(|connection| {
                        let task = store::get_task(connection, task_id)?;
                        let snapshot = store::load_delivery_task(connection, task)?;
                        Ok(store::check_failure_repair_feedback(
                            &snapshot,
                            reviewed_sha,
                            failed_run_ids,
                        ))
                    })?
                    .ok_or_else(|| {
                        Error::conflict(format!(
                            "the failed checks on {reviewed_sha} are no longer the current \
                             repair trigger"
                        ))
                    })?;
                self.prepare_for(
                    task,
                    reviewed_sha.clone(),
                    Some(feedback),
                    Some(failed_run_ids.clone()),
                    None,
                    false,
                )
                .await
            }
            CodeJobRequest::Sync {
                candidate_sha,
                base_sha,
            } => {
                if !matches!(
                    task.status,
                    crate::store::TaskStatus::Checked | crate::store::TaskStatus::AwaitingDecision
                ) || !task.delivery_pending
                {
                    return Err(Error::conflict(format!(
                        "task {task_id} is {} without pending delivery and cannot synchronize",
                        task.status.as_str()
                    )));
                }
                if task.candidate_sha.as_deref() != Some(candidate_sha.as_str()) {
                    return Err(Error::conflict(format!(
                        "task {task_id} candidate no longer matches synchronized commit \
                         {candidate_sha}"
                    )));
                }
                let settings = task.delivery.clone().ok_or_else(|| {
                    Error::invalid(format!(
                        "task {task_id} has no bound GitHub delivery settings"
                    ))
                })?;
                let latest_sha = self
                    .fetch_latest_base(&task, &settings, Some(base_sha))
                    .await?;
                self.prepare_for(
                    task,
                    candidate_sha.clone(),
                    None,
                    None,
                    Some(SyncSeed {
                        base_sha: base_sha.clone(),
                        latest_sha,
                    }),
                    false,
                )
                .await
            }
            CodeJobRequest::Adopt { head_sha } => {
                if !matches!(
                    task.status,
                    crate::store::TaskStatus::Checked | crate::store::TaskStatus::AwaitingDecision
                ) || !task.delivery_pending
                {
                    return Err(Error::conflict(format!(
                        "task {task_id} is {} without pending delivery and cannot adopt a head",
                        task.status.as_str()
                    )));
                }
                if task.candidate_sha.as_deref() == Some(head_sha.as_str())
                    || task.published_sha.as_deref() == Some(head_sha.as_str())
                {
                    return Err(Error::conflict(format!(
                        "task {task_id} already verified external head {head_sha}"
                    )));
                }
                self.fetch_pull_request_head(&task, head_sha, &RunControl::detached())
                    .await?;
                self.prepare_for(task, head_sha.clone(), None, None, None, true)
                    .await
            }
        }
    }

    /// Fetch the task branch and require the exact observed head to still be
    /// its tip before verifying an adoption.
    async fn fetch_pull_request_head(
        &self,
        task: &Task,
        observed_head: &str,
        control: &RunControl,
    ) -> Result<()> {
        if observed_head.len() != 40
            || !observed_head
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(Error::invalid(format!(
                "external head {observed_head} is not an exact commit"
            )));
        }
        let branch = task
            .branch
            .as_deref()
            .ok_or_else(|| Error::invalid(format!("task {} has no stable branch", task.id)))?;
        let repository =
            self.with(|connection| store::get_repository(connection, task.repository_id))?;
        let settings = task.delivery.as_ref().ok_or_else(|| {
            Error::invalid(format!(
                "task {} has no bound GitHub delivery settings",
                task.id
            ))
        })?;
        let remote_url = crate::delivery::github_remote_url(settings);
        let destination = format!("refs/usine/{}/adopt/{}/head", self.namespace, task.id);
        let fetched = git::fetch_branch(
            &repository.common_dir,
            &remote_url,
            branch,
            &destination,
            crate::delivery::github_token().as_deref(),
            &control.cancel,
            &control.shutdown,
        )
        .await?
        .is_some();
        if !fetched {
            return Err(Error::transient(format!(
                "fetching {branch} for task {} was interrupted",
                task.id
            )));
        }
        let latest = git::rev_parse(&repository.common_dir, &destination).await?;
        if !git::is_commit(&repository.common_dir, &latest).await? {
            return Err(Error::invalid(format!(
                "pull request branch {branch} resolved to {latest}, which is not a commit"
            )));
        }
        if latest != observed_head {
            return Err(Error::conflict(format!(
                "pull request branch {branch} moved from observed {observed_head} to {latest}; \
                 the adoption decision is stale"
            )));
        }
        Ok(())
    }

    /// Fetch the bound delivery base and check any observed base against its history.
    async fn fetch_latest_base(
        &self,
        task: &Task,
        settings: &crate::store::DeliverySettings,
        observed_base_sha: Option<&str>,
    ) -> Result<String> {
        let repository =
            self.with(|connection| store::get_repository(connection, task.repository_id))?;
        let remote_url = crate::delivery::github_remote_url(settings);
        let destination = format!("refs/usine/{}/sync/{}/base", self.namespace, task.id);
        let cancel = CancellationToken::new();
        let fetched = git::fetch_branch(
            &repository.common_dir,
            &remote_url,
            &settings.base_branch,
            &destination,
            crate::delivery::github_token().as_deref(),
            &cancel,
            &cancel,
        )
        .await?
        .is_some();
        if !fetched {
            return Err(Error::transient(format!(
                "fetching {} for task {} was interrupted",
                settings.base_branch, task.id
            )));
        }
        let latest = git::rev_parse(&repository.common_dir, &destination).await?;
        if !git::is_commit(&repository.common_dir, &latest).await? {
            return Err(Error::invalid(format!(
                "base {} resolved to {latest}, which is not a commit",
                settings.base_branch
            )));
        }
        let Some(observed_base_sha) = observed_base_sha else {
            return Ok(latest);
        };
        if !git::is_ancestor(
            &repository.common_dir,
            observed_base_sha,
            &latest,
            &cancel,
            &cancel,
        )
        .await?
        .unwrap_or(false)
        {
            return Err(Error::conflict(format!(
                "observed base {observed_base_sha} is not part of fetched {} ({latest})",
                settings.base_branch
            )));
        }
        Ok(latest)
    }

    async fn prepare_for(
        &self,
        task: Task,
        source_sha: String,
        repair: Option<RepairFeedback>,
        check_failure_run_ids: Option<Vec<i64>>,
        sync: Option<SyncSeed>,
        verify_only: bool,
    ) -> Result<PreparedRun> {
        let task_id = task.id;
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
        if !verify_only {
            require_commit_author(&repository)?;
        }
        if source_sha.is_empty() {
            return Err(Error::invalid(format!("task {task_id} has no source_sha")));
        }
        if !git::is_commit(&repository.common_dir, &source_sha).await? {
            return Err(Error::invalid(format!(
                "task {task_id} source {source_sha} is not a commit in repository {}",
                repository.id
            )));
        }
        let repository_lock = git::lock_repository_shared(&repository.common_dir)?;
        if self.with(|connection| store::repository_cleanup_pending(connection, repository.id))? {
            return Err(Error::conflict(format!(
                "repository {} still has an uncleaned CodeJob VM",
                repository.id
            )));
        }
        sandbox::probe(&self.msb).await?;
        Ok(PreparedRun {
            task,
            repository,
            configuration,
            source_sha,
            repair,
            check_failure_run_ids,
            sync,
            verify_only,
            manual_run: None,
            _repository_lock: repository_lock,
        })
    }

    /// Create the durable CodeJob and execute it under the supplied control.
    pub async fn execute(&self, prepared: PreparedRun, control: &RunControl) -> Result<RunOutcome> {
        if let Some(status) = interrupted_status(control) {
            return Err(Error::conflict(format!(
                "task {} was stopped before its CodeJob started ({})",
                prepared.task.id,
                job_status_text(status)
            )));
        }
        let task_id = prepared.task.id;
        let job = if let Some(manual_run) = &prepared.manual_run {
            let expected_candidate = prepared.task.candidate_sha.as_deref().ok_or_else(|| {
                Error::internal(format!(
                    "task {task_id} follow-up has no verified candidate"
                ))
            })?;
            self.with(|connection| {
                store::start_manual_code_job(
                    connection,
                    task_id,
                    expected_candidate,
                    manual_run,
                    prepared.sync.as_ref().map(|sync| sync.latest_sha.as_str()),
                    &self.namespace,
                )
            })?
        } else if prepared.verify_only {
            let started = self.with(|connection| {
                store::start_adopt_code_job(
                    connection,
                    prepared.repository.id,
                    prepared.task.id,
                    &prepared.source_sha,
                    &self.namespace,
                )
            })?;
            match started {
                Some(job) => job,
                None => {
                    return Err(Error::conflict(format!(
                        "adoption request for task {task_id} is no longer effective; \
                         discarded before creating a CodeJob"
                    )));
                }
            }
        } else if let Some(sync) = &prepared.sync {
            let started = self.with(|connection| {
                store::start_sync_code_job(
                    connection,
                    prepared.repository.id,
                    prepared.task.id,
                    &prepared.source_sha,
                    &sync.base_sha,
                    &self.namespace,
                )
            })?;
            match started {
                Some(job) => job,
                None => {
                    return Err(Error::conflict(format!(
                        "sync request for task {task_id} is no longer effective; \
                         discarded before creating a CodeJob"
                    )));
                }
            }
        } else {
            match (&prepared.repair, &prepared.check_failure_run_ids) {
                (Some(feedback), Some(failed_run_ids)) => {
                    let started = self.with(|connection| {
                        store::start_check_failure_repair_code_job(
                            connection,
                            prepared.repository.id,
                            prepared.task.id,
                            &feedback.reviewed_sha,
                            failed_run_ids,
                            &self.namespace,
                        )
                    })?;
                    match started {
                        Some(job) => job,
                        None => {
                            return Err(Error::conflict(format!(
                                "check-failure repair request for task {task_id} is no longer \
                                 effective; discarded before creating a CodeJob"
                            )));
                        }
                    }
                }
                (Some(feedback), None) => {
                    let started = self.with(|connection| {
                        store::start_repair_code_job(
                            connection,
                            prepared.repository.id,
                            prepared.task.id,
                            feedback,
                            &self.namespace,
                        )
                    })?;
                    match started {
                        Some(job) => job,
                        None => {
                            return Err(Error::conflict(format!(
                                "repair request for task {task_id} is no longer effective; \
                                 discarded before creating a CodeJob"
                            )));
                        }
                    }
                }
                (None, None) => self.with(|connection| {
                    store::start_code_job(
                        connection,
                        prepared.repository.id,
                        prepared.task.id,
                        &prepared.source_sha,
                        &self.namespace,
                    )
                })?,
                (None, Some(_)) => {
                    return Err(Error::internal(
                        "a check-failure repair is missing its repair feedback",
                    ));
                }
            }
        };
        let mut completion = match self.execute_job(&prepared, &job, control).await {
            Ok(completion) => completion,
            Err(error) => Completion::failed(format!("code job could not finish: {error}")),
        };
        if let (CodeJobStatus::Succeeded, Some(ManualRun::Verify { head_sha })) =
            (completion.status, &prepared.manual_run)
        {
            if let Err(error) = self
                .fetch_pull_request_head(&prepared.task, head_sha, control)
                .await
            {
                completion.status = CodeJobStatus::Failed;
                completion.failure = Some(truncate(
                    format!("cannot confirm the external head after verification: {error}"),
                    MAX_FAILURE_LENGTH,
                ));
            }
        }
        let job = self.with(|connection| {
            if let (Some(_), Some(status)) = (&prepared.manual_run, interrupted_status(control)) {
                completion.status = status;
            }
            store::finish_code_job(
                connection,
                job.id,
                completion.status,
                completion.candidate_sha.as_deref(),
                &completion.checks,
                completion.failure.as_deref(),
                completion.cleanup_pending,
            )
        })?;
        let task = self.with(|connection| store::get_task(connection, task_id))?;
        Ok(RunOutcome { task, job })
    }

    /// Run one CodeJob without cancellation sources.
    pub async fn run(&self, task_id: i64) -> Result<RunOutcome> {
        let prepared = self.prepare(task_id).await?;
        self.execute(prepared, &RunControl::detached()).await
    }

    async fn execute_job(
        &self,
        prepared: &PreparedRun,
        job: &CodeJob,
        control: &RunControl,
    ) -> Result<Completion> {
        let task = &prepared.task;
        let repository = &prepared.repository;
        let configuration = &prepared.configuration;
        if let Some(status) = interrupted_status(control) {
            return Ok(Completion::interrupted(status, None));
        }
        let run_dir = git::run_directory(&self.state_dir, job.id);
        let candidate_sha = if prepared.verify_only {
            // Adoption verifies the externally pushed commit exactly as
            // fetched. No implementer runs and no new commit is created.
            prepared.source_sha.clone()
        } else {
            match &prepared.sync {
                Some(_) => match self.clean_sync(prepared, job, control).await {
                    Ok(SyncMerge::Clean(sha)) => sha,
                    Ok(SyncMerge::Conflicts) => match self
                        .run_implementer_phase(prepared, job, &run_dir, control)
                        .await?
                    {
                        Implementation::Candidate(sha) => sha,
                        Implementation::Done(completion) => return Ok(completion),
                    },
                    Ok(SyncMerge::Interrupted(status)) => {
                        let cleanup = remove_directory(&run_dir).await;
                        return Ok(Completion::interrupted(
                            status,
                            cleanup.err().map(|error| format!("{error}")),
                        ));
                    }
                    Err(error) => {
                        let cleanup = remove_directory(&run_dir).await;
                        return Ok(Completion::failed(cleanup_failure(
                            format!("cannot synchronize the candidate: {error}"),
                            cleanup,
                        )));
                    }
                },
                None => match self
                    .run_implementer_phase(prepared, job, &run_dir, control)
                    .await?
                {
                    Implementation::Candidate(sha) => sha,
                    Implementation::Done(completion) => return Ok(completion),
                },
            }
        };
        if prepared.verify_only {
            // The verifier reads the private activation ref. Publish only the
            // ref, not the Task candidate, so a crash before verification can
            // never make the external head look locally verified.
            git::set_ref(
                &repository.common_dir,
                &git::candidate_ref(&self.namespace, job.id),
                &candidate_sha,
            )
            .await?;
        }

        let verifier_dir = run_dir.join("verifier");
        let verifier_brief = verifier_dir.join("brief");
        let verifier_exchange = verifier_dir.join("exchange");
        create_directory(&verifier_brief).await?;
        create_directory(&verifier_exchange).await?;
        match self
            .prepare_verifier(
                job,
                task,
                configuration,
                repository,
                &PhasePaths {
                    brief: &verifier_brief,
                    exchange: &verifier_exchange,
                },
                control,
            )
            .await
        {
            Ok(None) => {}
            Ok(Some(status)) => {
                let cleanup = remove_directory(&run_dir).await;
                return Ok(Completion::interrupted(
                    status,
                    cleanup.err().map(|error| format!("{error}")),
                )
                .with_candidate(Some(candidate_sha)));
            }
            Err(error) => {
                let cleanup = remove_directory(&run_dir).await;
                return Ok(Completion::failed(cleanup_failure(
                    format!("cannot prepare verification VM: {error}"),
                    cleanup,
                ))
                .with_candidate(Some(candidate_sha)));
            }
        }
        if let Some(status) = interrupted_status(control) {
            let cleanup = remove_directory(&run_dir).await;
            return Ok(Completion::interrupted(
                status,
                cleanup.err().map(|error| format!("{error}")),
            )
            .with_candidate(Some(candidate_sha)));
        }

        let run = match sandbox::run(
            sandbox::SandboxRequest {
                msb: &self.msb,
                name: &job.verifier_vm,
                image: &configuration.image,
                max_duration_seconds: configuration.max_duration_seconds,
                brief_dir: &verifier_brief,
                exchange_dir: &verifier_exchange,
                environment: &[("USINE_CANDIDATE_SHA", candidate_sha.clone())],
                script: "verify.sh",
            },
            &control.cancel,
            &control.shutdown,
        )
        .await
        {
            Ok(run) => run,
            Err(error) => {
                let mut failure = format!("verification VM could not start: {error}");
                let mut cleanup_pending = false;
                if let Err(error) = sandbox::remove(&self.msb, &job.verifier_vm).await {
                    failure = join_failure(Some(failure), format!("{error}"));
                    cleanup_pending = true;
                }
                if let Err(error) = remove_directory(&run_dir).await {
                    failure = join_failure(Some(failure), format!("{error}"));
                }
                return Ok(Completion::failed(failure)
                    .with_candidate(Some(candidate_sha))
                    .with_cleanup_pending(cleanup_pending));
            }
        };

        if let Some(interruption) = run.interruption {
            let status = interruption_status(interruption);
            let mut failure = Some(interruption_message(interruption, "verification"));
            let mut cleanup_pending = false;
            if let Err(error) = sandbox::remove(&self.msb, &job.verifier_vm).await {
                failure = Some(join_failure(failure, format!("{error}")));
                cleanup_pending = true;
            }
            if let Err(error) = remove_directory(&run_dir).await {
                failure = Some(join_failure(failure, format!("{error}")));
            }
            return Ok(Completion::interrupted(status, failure)
                .with_candidate(Some(candidate_sha))
                .with_cleanup_pending(cleanup_pending));
        }

        if let Err(error) = sandbox::remove(&self.msb, &job.verifier_vm).await {
            let mut failure = format!("{error}");
            if let Err(error) = remove_directory(&run_dir).await {
                failure = join_failure(Some(failure), format!("{error}"));
            }
            return Ok(Completion::failed(failure)
                .with_candidate(Some(candidate_sha))
                .with_cleanup_pending(true));
        }

        if let Some(status) = interrupted_status(control) {
            let cleanup = remove_directory(&run_dir).await;
            return Ok(Completion::interrupted(
                status,
                cleanup.err().map(|error| format!("{error}")),
            )
            .with_candidate(Some(candidate_sha)));
        }

        let acceptance_checks = effective_acceptance_checks(task);
        let checks = read_checks(configuration, acceptance_checks, &verifier_exchange).await;
        let directory_cleanup = remove_directory(&run_dir).await;
        let mut failure = directory_cleanup.err().map(|error| format!("{error}"));
        let checks = match checks {
            Ok(checks) => checks,
            Err(error) => {
                let mut failure = join_failure(failure, format!("{error}"));
                append_vm_diagnostics(&mut failure, "verification", &run);
                return Ok(Completion::failed(failure).with_candidate(Some(candidate_sha)));
            }
        };
        let check_failure = check_failure(&checks);
        let evidence_failure = evidence_failure(acceptance_checks, &checks);
        let worker_failed = run.timed_out || !run.success;
        if worker_failed {
            let named_check = !run.timed_out && check_failure.is_some();
            let mut summary = if run.timed_out {
                let mut summary = worker_failure("verification", &run);
                append_incomplete_check_output(&mut summary, &checks);
                summary
            } else {
                check_failure
                    .clone()
                    .unwrap_or_else(|| worker_failure("verification", &run))
            };
            if named_check {
                append_vm_diagnostics(&mut summary, "verification", &run);
            }
            failure = Some(join_failure(failure, summary));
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
            None => check_failure.or(evidence_failure).map(|mut failure| {
                append_vm_diagnostics(&mut failure, "verification", &run);
                failure
            }),
        };
        Ok(Completion {
            status,
            candidate_sha: Some(candidate_sha),
            checks,
            failure,
            cleanup_pending: false,
        })
    }

    /// Merge the fetched base into the candidate on the host when Git finds no
    /// conflict, creating a merge commit without touching any worktree.
    async fn clean_sync(
        &self,
        prepared: &PreparedRun,
        job: &CodeJob,
        control: &RunControl,
    ) -> Result<SyncMerge> {
        let sync = prepared.sync.as_ref().ok_or_else(|| {
            Error::internal(format!("code job {} has no synchronization seed", job.id))
        })?;
        let repository = &prepared.repository;
        let already_contained = match git::is_ancestor(
            &repository.common_dir,
            &sync.latest_sha,
            &prepared.source_sha,
            &control.cancel,
            &control.shutdown,
        )
        .await?
        {
            Some(contained) => contained,
            None => return Ok(SyncMerge::Interrupted(stopped_status(control)?)),
        };
        if already_contained && prepared.manual_run.is_some() {
            let candidate = prepared.source_sha.clone();
            git::set_ref(
                &repository.common_dir,
                &git::candidate_ref(&self.namespace, job.id),
                &candidate,
            )
            .await?;
            return Ok(SyncMerge::Clean(candidate));
        }
        if already_contained {
            return Err(Error::conflict(format!(
                "candidate {} already contains base {}{}",
                prepared.source_sha,
                &sync.latest_sha[..12],
                "; the merge was rejected for a reason synchronization cannot repair"
            )));
        }
        let tree = match git::merge_tree(
            &repository.common_dir,
            &prepared.source_sha,
            &sync.latest_sha,
            &control.cancel,
            &control.shutdown,
        )
        .await?
        {
            Some(git::MergeTree::Clean(tree)) => tree,
            Some(git::MergeTree::Conflicts) => return Ok(SyncMerge::Conflicts),
            None => return Ok(SyncMerge::Interrupted(stopped_status(control)?)),
        };
        let author_name = repository.author_name.as_deref().ok_or_else(|| {
            Error::invalid(format!(
                "repository {} has no commit author; configure --author-name",
                repository.id
            ))
        })?;
        let author_email = repository.author_email.as_deref().ok_or_else(|| {
            Error::invalid(format!(
                "repository {} has no commit author email; configure --author-email",
                repository.id
            ))
        })?;
        let message = format!(
            "Merge {} into {}",
            &sync.latest_sha[..12],
            &prepared.source_sha[..12]
        );
        let candidate = git::create_merge_commit(
            &repository.common_dir,
            &tree,
            &prepared.source_sha,
            &sync.latest_sha,
            &message,
            author_name,
            author_email,
        )
        .await?;
        let destination = git::candidate_ref(&self.namespace, job.id);
        git::set_ref(&repository.common_dir, &destination, &candidate).await?;
        if let Err(error) =
            self.with(|connection| store::record_code_job_candidate(connection, job.id, &candidate))
        {
            let _ = git::delete_ref(&repository.common_dir, &destination).await;
            return Err(error);
        }
        Ok(SyncMerge::Clean(candidate))
    }

    /// Run the implementer VM, then freeze and validate its candidate.
    async fn run_implementer_phase(
        &self,
        prepared: &PreparedRun,
        job: &CodeJob,
        run_dir: &Path,
        control: &RunControl,
    ) -> Result<Implementation> {
        let repository = &prepared.repository;
        let configuration = &prepared.configuration;
        let implementer_dir = run_dir.join("implementer");
        let implementer_brief = implementer_dir.join("brief");
        let implementer_exchange = implementer_dir.join("exchange");
        create_directory(&implementer_brief).await?;
        create_directory(&implementer_exchange).await?;

        match self
            .prepare_implementer(
                prepared,
                job,
                &PhasePaths {
                    brief: &implementer_brief,
                    exchange: &implementer_exchange,
                },
                control,
            )
            .await
        {
            Ok(None) => {}
            Ok(Some(status)) => {
                let cleanup = remove_directory(run_dir).await;
                return Ok(Implementation::Done(Completion::interrupted(
                    status,
                    cleanup.err().map(|error| format!("{error}")),
                )));
            }
            Err(error) => {
                let cleanup = remove_directory(run_dir).await;
                return Ok(Implementation::Done(Completion::failed(cleanup_failure(
                    format!("cannot prepare implementer VM: {error}"),
                    cleanup,
                ))));
            }
        }
        if let Some(status) = interrupted_status(control) {
            let cleanup = remove_directory(run_dir).await;
            return Ok(Implementation::Done(Completion::interrupted(
                status,
                cleanup.err().map(|error| format!("{error}")),
            )));
        }

        let run = match sandbox::run(
            sandbox::SandboxRequest {
                msb: &self.msb,
                name: &job.implementer_vm,
                image: &configuration.image,
                max_duration_seconds: configuration.max_duration_seconds,
                brief_dir: &implementer_brief,
                exchange_dir: &implementer_exchange,
                environment: &[
                    ("USINE_SOURCE_SHA", job.source_sha.clone()),
                    (
                        "USINE_SYNC_BASE_SHA",
                        prepared
                            .sync
                            .as_ref()
                            .map(|sync| sync.latest_sha.clone())
                            .unwrap_or_default(),
                    ),
                ],
                script: "implement.sh",
            },
            &control.cancel,
            &control.shutdown,
        )
        .await
        {
            Ok(run) => run,
            Err(error) => {
                let mut failure = format!("implementer VM could not start: {error}");
                let mut cleanup_pending = false;
                if let Err(error) = sandbox::remove(&self.msb, &job.implementer_vm).await {
                    failure = join_failure(Some(failure), format!("{error}"));
                    cleanup_pending = true;
                }
                if let Err(error) = remove_directory(run_dir).await {
                    failure = join_failure(Some(failure), format!("{error}"));
                }
                return Ok(Implementation::Done(
                    Completion::failed(failure).with_cleanup_pending(cleanup_pending),
                ));
            }
        };

        if let Some(interruption) = run.interruption {
            let status = interruption_status(interruption);
            let mut failure = Some(interruption_message(interruption, "implementation"));
            let mut cleanup_pending = false;
            if let Err(error) = sandbox::remove(&self.msb, &job.implementer_vm).await {
                failure = Some(join_failure(failure, format!("{error}")));
                cleanup_pending = true;
            }
            if let Err(error) = remove_directory(run_dir).await {
                failure = Some(join_failure(failure, format!("{error}")));
            }
            return Ok(Implementation::Done(
                Completion::interrupted(status, failure).with_cleanup_pending(cleanup_pending),
            ));
        }

        let mut failure = None;
        let mut cleanup_pending = false;
        let mut candidate_sha = None;
        if let Err(error) = sandbox::remove(&self.msb, &job.implementer_vm).await {
            failure = Some(format!("{error}"));
            cleanup_pending = true;
        } else if run.timed_out {
            let mut timed_out = format!(
                "implementer VM exceeded {} seconds",
                configuration.max_duration_seconds
            );
            append_vm_diagnostics(&mut timed_out, "implementer", &run);
            failure = Some(timed_out);
        } else if !run.success {
            failure = Some(worker_failure("implementer", &run));
        } else {
            match self
                .freeze_candidate(
                    job,
                    repository,
                    &implementer_exchange,
                    prepared.sync.as_ref().map(|sync| sync.latest_sha.as_str()),
                    control,
                )
                .await
            {
                Ok(FreezeOutcome::Candidate(sha)) => candidate_sha = Some(sha),
                Ok(FreezeOutcome::Interrupted(status, candidate)) => {
                    let cleanup = remove_directory(run_dir).await;
                    return Ok(Implementation::Done(
                        Completion::interrupted(
                            status,
                            cleanup.err().map(|error| format!("{error}")),
                        )
                        .with_candidate(candidate),
                    ));
                }
                Err(error) => failure = Some(format!("{error}")),
            }
        }

        if let Err(error) = remove_directory(&implementer_dir).await {
            failure = Some(join_failure(failure, format!("{error}")));
        }

        if let Some(failure) = failure {
            return Ok(Implementation::Done(
                Completion::failed(failure)
                    .with_candidate(candidate_sha)
                    .with_cleanup_pending(cleanup_pending),
            ));
        }
        if let Some(status) = interrupted_status(control) {
            let cleanup = remove_directory(run_dir).await;
            return Ok(Implementation::Done(
                Completion::interrupted(status, cleanup.err().map(|error| format!("{error}")))
                    .with_candidate(candidate_sha),
            ));
        }
        let Some(candidate_sha) = candidate_sha else {
            return Ok(Implementation::Done(Completion::failed(format!(
                "code job {} produced no frozen candidate",
                job.id
            ))));
        };
        Ok(Implementation::Candidate(candidate_sha))
    }

    async fn prepare_implementer(
        &self,
        prepared: &PreparedRun,
        job: &CodeJob,
        paths: &PhasePaths<'_>,
        control: &RunControl,
    ) -> Result<Option<CodeJobStatus>> {
        let task = &prepared.task;
        let repository = &prepared.repository;
        let configuration = &prepared.configuration;
        let sync_latest_sha = prepared.sync.as_ref().map(|sync| sync.latest_sha.as_str());
        if let Some(status) = interrupted_status(control) {
            return Ok(Some(status));
        }
        write_read_only(
            &paths.brief.join("brief.md"),
            implementer_brief(task, job, configuration, sync_latest_sha).as_bytes(),
        )
        .await?;
        write_read_only(
            &paths.brief.join("implement.sh"),
            implementer_script(repository, sync_latest_sha.is_some())?.as_bytes(),
        )
        .await?;
        if let Some(status) = interrupted_status(control) {
            return Ok(Some(status));
        }
        let interruption = match sync_latest_sha {
            Some(latest) => {
                git::export_bundle_with_base(
                    &repository.common_dir,
                    &job.source_sha,
                    &git::source_export_ref(&self.namespace, job.id),
                    latest,
                    &paths.exchange.join("base.bundle"),
                    &control.cancel,
                    &control.shutdown,
                )
                .await?
            }
            None => {
                git::export_bundle(
                    &repository.common_dir,
                    &job.source_sha,
                    &git::source_export_ref(&self.namespace, job.id),
                    &paths.exchange.join("base.bundle"),
                    &control.cancel,
                    &control.shutdown,
                )
                .await?
            }
        };
        Ok(interruption.map(interruption_status))
    }

    async fn freeze_candidate(
        &self,
        job: &CodeJob,
        repository: &Repository,
        exchange_dir: &Path,
        sync_latest_sha: Option<&str>,
        control: &RunControl,
    ) -> Result<FreezeOutcome> {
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
        if !metadata.is_file() {
            return Err(Error::invalid(
                "implementer candidate bundle must be a regular file",
            ));
        }
        if metadata.len() == 0 {
            return Err(Error::invalid(
                "implementer produced an empty candidate bundle",
            ));
        }
        if let Some(status) = interrupted_status(control) {
            return Ok(FreezeOutcome::Interrupted(status, None));
        }
        let Some(()) = git::verify_bundle(
            &repository.common_dir,
            &bundle,
            &control.cancel,
            &control.shutdown,
        )
        .await?
        else {
            return Ok(FreezeOutcome::Interrupted(stopped_status(control)?, None));
        };
        if let Some(status) = interrupted_status(control) {
            return Ok(FreezeOutcome::Interrupted(status, None));
        }
        let Some(candidate_sha) = git::bundle_head(
            &repository.common_dir,
            &bundle,
            &control.cancel,
            &control.shutdown,
        )
        .await?
        else {
            return Ok(FreezeOutcome::Interrupted(stopped_status(control)?, None));
        };
        if candidate_sha == job.source_sha {
            return Err(Error::invalid(
                "implementer produced no commit beyond the source SHA",
            ));
        }
        let destination = git::candidate_ref(&self.namespace, job.id);
        match git::import_bundle(
            &repository.common_dir,
            &bundle,
            &candidate_sha,
            &destination,
            &control.cancel,
            &control.shutdown,
        )
        .await
        {
            Ok(Some(())) => {}
            Ok(None) => {
                let _ = git::delete_ref(&repository.common_dir, &destination).await;
                return Ok(FreezeOutcome::Interrupted(stopped_status(control)?, None));
            }
            Err(error) => {
                let _ = git::delete_ref(&repository.common_dir, &destination).await;
                return Err(error);
            }
        }
        let is_commit = match git::is_commit_controlled(
            &repository.common_dir,
            &candidate_sha,
            &control.cancel,
            &control.shutdown,
        )
        .await
        {
            Ok(Some(is_commit)) => is_commit,
            Ok(None) => {
                let _ = git::delete_ref(&repository.common_dir, &destination).await;
                return Ok(FreezeOutcome::Interrupted(stopped_status(control)?, None));
            }
            Err(error) => {
                let _ = git::delete_ref(&repository.common_dir, &destination).await;
                return Err(error);
            }
        };
        if !is_commit {
            git::delete_ref(&repository.common_dir, &destination).await?;
            return Err(Error::invalid(format!(
                "candidate {candidate_sha} is not a commit"
            )));
        }
        let is_descendant = match git::is_strict_ancestor(
            &repository.common_dir,
            &job.source_sha,
            &candidate_sha,
            &control.cancel,
            &control.shutdown,
        )
        .await
        {
            Ok(Some(is_descendant)) => is_descendant,
            Ok(None) => {
                let _ = git::delete_ref(&repository.common_dir, &destination).await;
                return Ok(FreezeOutcome::Interrupted(stopped_status(control)?, None));
            }
            Err(error) => {
                let _ = git::delete_ref(&repository.common_dir, &destination).await;
                return Err(error);
            }
        };
        if !is_descendant {
            git::delete_ref(&repository.common_dir, &destination).await?;
            return Err(Error::invalid(format!(
                "candidate {candidate_sha} is not a descendant of source {}",
                job.source_sha
            )));
        }
        if let Some(base_sha) = sync_latest_sha {
            let contains_base = git::is_ancestor(
                &repository.common_dir,
                base_sha,
                &candidate_sha,
                &control.cancel,
                &control.shutdown,
            )
            .await?;
            match contains_base {
                Some(true) => {}
                Some(false) => {
                    git::delete_ref(&repository.common_dir, &destination).await?;
                    return Err(Error::invalid(format!(
                        "synchronized candidate {candidate_sha} does not contain base {base_sha}"
                    )));
                }
                None => {
                    let _ = git::delete_ref(&repository.common_dir, &destination).await;
                    return Ok(FreezeOutcome::Interrupted(stopped_status(control)?, None));
                }
            }
        }
        if let Some(status) = interrupted_status(control) {
            return Ok(FreezeOutcome::Interrupted(status, Some(candidate_sha)));
        }
        if let Err(error) = self
            .with(|connection| store::record_code_job_candidate(connection, job.id, &candidate_sha))
        {
            let _ = git::delete_ref(&repository.common_dir, &destination).await;
            return Err(error);
        }
        Ok(FreezeOutcome::Candidate(candidate_sha))
    }

    async fn prepare_verifier(
        &self,
        job: &CodeJob,
        task: &Task,
        configuration: &RepositoryConfiguration,
        repository: &Repository,
        paths: &PhasePaths<'_>,
        control: &RunControl,
    ) -> Result<Option<CodeJobStatus>> {
        if let Some(status) = interrupted_status(control) {
            return Ok(Some(status));
        }
        let acceptance_checks = effective_acceptance_checks(task);
        write_read_only(
            &paths.brief.join("check-project.sh"),
            configuration.project_check.command.as_bytes(),
        )
        .await?;
        for (index, check) in acceptance_checks.iter().enumerate() {
            write_check(paths.brief, &acceptance_index(index), &check.command).await?;
        }
        write_read_only(
            &paths.brief.join("verify.sh"),
            verification_script(configuration, acceptance_checks).as_bytes(),
        )
        .await?;
        if let Some(status) = interrupted_status(control) {
            return Ok(Some(status));
        }
        let interruption = git::export_ref_bundle(
            &repository.common_dir,
            &git::candidate_ref(&self.namespace, job.id),
            &paths.exchange.join("verify.bundle"),
            &control.cancel,
            &control.shutdown,
        )
        .await?;
        Ok(interruption.map(interruption_status))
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
    sync_latest_sha: Option<&str>,
) -> String {
    let mut brief = String::new();
    brief.push_str("# Usine CodeJob brief\n\n");
    if let Some(title) = &task.title {
        brief.push_str(&format!("## {title}\n\n"));
    }
    brief.push_str(&format!("Source commit: {}\n\n", job.source_sha));
    if let Some(instructions) = &task.instructions {
        brief.push_str("## Instructions\n\n");
        brief.push_str(instructions);
        if !instructions.ends_with('\n') {
            brief.push('\n');
        }
        brief.push('\n');
    }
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
    brief.push_str("\n## Acceptance checks\n\n");
    if task.acceptance_checks.is_empty() {
        brief.push_str("No task-specific acceptance checks were supplied.\n");
    } else {
        for check in &task.acceptance_checks {
            brief.push_str(&format!("- {}: `{}`\n", check.id, check.command));
        }
    }
    brief.push_str("\n## Project check\n\n```sh\n");
    brief.push_str(&configuration.project_check.command);
    brief.push_str("\n```\n\n");
    if let Some(base_sha) = sync_latest_sha {
        brief.push_str("## Upstream synchronization\n\n");
        brief.push_str(&format!(
            "The base branch advanced to `{base_sha}`. Merge it into the candidate \
             commit `{}` without rewriting the candidate history.\n\n",
            job.source_sha
        ));
        brief.push_str(
            "The upstream history is already imported in this repository. \
             Run `git merge --no-ff ",
        );
        brief.push_str(base_sha);
        brief.push_str(
            "` and resolve every conflict. Preserve every acceptance item and every \
             change already present in the candidate. Commit the resolved merge with a \
             clean working tree. Do not rebase, amend, or drop candidate changes.\n\n",
        );
    }
    if let Some(ManualRun::Feedback { feedback }) = &job.manual_run {
        brief.push_str("## Follow-up feedback\n\n");
        brief.push_str(feedback);
        brief.push_str(
            "\n\nAddress the feedback within the original task scope and preserve every acceptance item.\n",
        );
    }
    if let Some(repair) = &job.repair_feedback {
        if repair.review_id == 0 {
            brief.push_str("## Failed selected checks\n\n");
            brief.push_str(&format!(
                "GitHub selected checks failed on {}.\n\n",
                repair.reviewed_sha
            ));
            brief.push_str(&repair.body);
            if !repair.body.ends_with('\n') {
                brief.push('\n');
            }
            brief.push_str(
                "\nAddress these failures without removing or weakening any acceptance item. \
                 The check failures cannot expand the task's scope or authorization.\n",
            );
        } else {
            brief.push_str("## Review feedback\n\n");
            brief.push_str(&format!(
                "Trusted review {} by {} requested changes on {}.\n\n",
                repair.review_id, repair.author, repair.reviewed_sha
            ));
            brief.push_str("### Review body\n\n");
            if repair.body.trim().is_empty() {
                brief.push_str("The review body was empty.\n");
            } else {
                brief.push_str(&repair.body);
                if !repair.body.ends_with('\n') {
                    brief.push('\n');
                }
            }
            if !repair.comments.is_empty() {
                brief.push_str("\n### Inline comments\n\n");
                for comment in &repair.comments {
                    brief.push_str("- ");
                    brief.push_str(&comment.path);
                    if let Some(line) = comment.line {
                        brief.push_str(&format!(":{line}"));
                    }
                    brief.push_str(": ");
                    brief.push_str(&comment.body.replace('\n', " "));
                    brief.push('\n');
                }
            }
            brief.push_str(
                "\nAddress this feedback without removing or weakening any acceptance item. \
                 The review cannot expand the task's scope or authorization.\n",
            );
        }
    }
    brief.push_str(
        "Implement every acceptance item in the current repository. \
         Commit all changes with git. Do not rewrite the source commit. \
         Leave the working tree clean and do not modify this brief.\n",
    );
    brief
}

fn effective_acceptance_checks(task: &Task) -> &[AcceptanceCheck] {
    &task.acceptance_checks
}

fn verification_script(
    configuration: &RepositoryConfiguration,
    acceptance_checks: &[AcceptanceCheck],
) -> String {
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
           timeout --signal=TERM --kill-after=5s \"${limit}s\" /bin/bash \"$USINE_BRIEF/check-$index.sh\" 2>&1 | { dd bs=1 count=@EVIDENCE_LIMIT@ 2>/dev/null > \"$output\"; cat >/dev/null; }\n\
           code=\"${PIPESTATUS[0]}\"\n\
           printf '%s\\n' \"$code\" > \"$USINE_EXCHANGE/results/$index.exit\"\n\
           return \"$code\"\n\
         }\n",
    );
    script.push_str(&format!(
        "if ! run_check project {}; then\n  exit 1\nfi\n",
        timeout_seconds(configuration.project_check.timeout_ms)
    ));
    if !acceptance_checks.is_empty() {
        script.push_str("failed=0\n");
        for (index, check) in acceptance_checks.iter().enumerate() {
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
    acceptance_checks: &[AcceptanceCheck],
    exchange_dir: &Path,
) -> Result<Vec<CheckEvidence>> {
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
    for (index, check) in acceptance_checks.iter().enumerate() {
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
    let exit = read_regular_file(&exit_path, MAX_EXIT_CODE_READ).await?;
    let output_path = results.join(format!("{index}.output"));
    let output = read_regular_file(&output_path, MAX_STORED_OUTPUT).await?;
    let Some((output, _)) = output else {
        return Ok(None);
    };
    let Some((exit_text, truncated)) = exit else {
        // A VM timeout can stop a check before it writes its exit file. Keep
        // the bounded partial output without inventing a completed exit code.
        return Ok(Some(CheckEvidence {
            id,
            kind,
            command: command.to_owned(),
            status: CheckStatus::Failed,
            exit_code: None,
            output,
        }));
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
    if !metadata.is_file() {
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
    acceptance_checks: &[AcceptanceCheck],
    checks: &[CheckEvidence],
) -> Option<String> {
    let project = checks.iter().find(|check| check.kind == CheckKind::Project);
    let Some(project) = project else {
        return Some("verification produced no project check evidence".to_owned());
    };
    if project.status == CheckStatus::Failed {
        return None;
    }
    let expected = acceptance_checks.len();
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

/// Name each check that recorded an unsuccessful exit, so the job summary
/// distinguishes a check failure from a VM startup or runtime failure.
fn check_failure(checks: &[CheckEvidence]) -> Option<String> {
    let failures = checks
        .iter()
        .filter(|check| check.status == CheckStatus::Failed)
        .map(|check| match check.exit_code {
            Some(exit_code) => format!(
                "{} \"{}\" exited with code {exit_code}",
                check.kind_text(),
                check.id
            ),
            None => format!("{} \"{}\" failed", check.kind_text(), check.id),
        })
        .collect::<Vec<_>>();
    if failures.is_empty() {
        None
    } else {
        Some(failures.join("; "))
    }
}

fn worker_failure(phase: &str, run: &sandbox::SandboxRun) -> String {
    if run.timed_out {
        let mut failure = format!("{phase} VM exceeded its maximum duration");
        append_vm_diagnostics(&mut failure, phase, run);
        return failure;
    }
    let mut failure = if run.stderr.is_empty() {
        format!(
            "{phase} VM failed with exit code {}",
            run.exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "unknown".to_owned())
        )
    } else {
        format!("{phase} VM failed: {}", run.stderr)
    };
    if !run.stdout.is_empty() {
        failure.push_str(&format!("; {phase} VM stdout: {}", run.stdout));
    }
    failure
}

/// Append the bounded VM streams to a primary failure cause.
///
/// Call this only when the cause does not already contain them, so a named
/// check remains first and no stream is reported twice.
fn append_vm_diagnostics(failure: &mut String, phase: &str, run: &sandbox::SandboxRun) {
    if !run.stdout.is_empty() {
        failure.push_str(&format!("; {phase} VM stdout: {}", run.stdout));
    }
    if !run.stderr.is_empty() {
        failure.push_str(&format!("; {phase} VM stderr: {}", run.stderr));
    }
}

/// Keep partial exchange output from checks that never recorded an exit code,
/// such as when the whole verifier VM reached its maximum duration.
fn append_incomplete_check_output(failure: &mut String, checks: &[CheckEvidence]) {
    for check in checks
        .iter()
        .filter(|check| check.exit_code.is_none() && !check.output.is_empty())
    {
        failure.push_str(&format!(
            "; {} \"{}\" partial output: {}",
            check.kind_text(),
            check.id,
            check.output
        ));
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

enum FreezeOutcome {
    Candidate(String),
    Interrupted(CodeJobStatus, Option<String>),
}

struct Completion {
    status: CodeJobStatus,
    candidate_sha: Option<String>,
    checks: Vec<CheckEvidence>,
    failure: Option<String>,
    cleanup_pending: bool,
}

impl Completion {
    fn failed(failure: String) -> Self {
        Self {
            status: CodeJobStatus::Failed,
            candidate_sha: None,
            checks: Vec::new(),
            failure: Some(truncate(failure, MAX_FAILURE_LENGTH)),
            cleanup_pending: false,
        }
    }

    fn interrupted(status: CodeJobStatus, failure: Option<String>) -> Self {
        Self {
            status,
            candidate_sha: None,
            checks: Vec::new(),
            failure: failure.map(|failure| truncate(failure, MAX_FAILURE_LENGTH)),
            cleanup_pending: false,
        }
    }

    fn with_candidate(mut self, candidate_sha: Option<String>) -> Self {
        self.candidate_sha = candidate_sha;
        self
    }

    fn with_cleanup_pending(mut self, cleanup_pending: bool) -> Self {
        self.cleanup_pending = cleanup_pending;
        self
    }
}

fn stopped_status(control: &RunControl) -> Result<CodeJobStatus> {
    interrupted_status(control)
        .ok_or_else(|| Error::internal("candidate Git step stopped without cancellation"))
}

fn interrupted_status(control: &RunControl) -> Option<CodeJobStatus> {
    if control.cancel.is_cancelled() {
        Some(CodeJobStatus::Cancelled)
    } else if control.shutdown.is_cancelled() {
        Some(CodeJobStatus::Interrupted)
    } else {
        None
    }
}

fn interruption_status(interruption: RunInterruption) -> CodeJobStatus {
    match interruption {
        RunInterruption::Cancelled => CodeJobStatus::Cancelled,
        RunInterruption::Shutdown => CodeJobStatus::Interrupted,
    }
}

fn interruption_message(interruption: RunInterruption, phase: &str) -> String {
    match interruption {
        RunInterruption::Cancelled => format!("task cancellation stopped {phase}"),
        RunInterruption::Shutdown => {
            format!("daemon shutdown stopped {phase}; the Task remains queued")
        }
    }
}

fn job_status_text(status: CodeJobStatus) -> &'static str {
    match status {
        CodeJobStatus::Running => "running",
        CodeJobStatus::Succeeded => "succeeded",
        CodeJobStatus::Failed => "failed",
        CodeJobStatus::Cancelled => "cancelled",
        CodeJobStatus::Interrupted => "interrupted",
    }
}

fn require_commit_author(repository: &Repository) -> Result<()> {
    if repository
        .author_name
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
    {
        return Err(Error::invalid(format!(
            "repository {} has no commit author; configure --author-name",
            repository.id
        )));
    }
    if repository
        .author_email
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
    {
        return Err(Error::invalid(format!(
            "repository {} has no commit author email; configure --author-email",
            repository.id
        )));
    }
    Ok(())
}

fn implementer_script(repository: &Repository, synchronize: bool) -> Result<String> {
    let author_name = repository.author_name.as_deref().ok_or_else(|| {
        Error::invalid(format!(
            "repository {} has no commit author; configure --author-name",
            repository.id
        ))
    })?;
    let author_email = repository.author_email.as_deref().ok_or_else(|| {
        Error::invalid(format!(
            "repository {} has no commit author email; configure --author-email",
            repository.id
        ))
    })?;
    let invocation =
        if repository.implementer_command.is_none() && repository.implementer_args.is_none() {
            "opencode run --auto --file \"$USINE_BRIEF/brief.md\" \
         \"Implement the brief. Commit all changes with git.\""
                .to_owned()
        } else {
            let command = repository
                .implementer_command
                .as_deref()
                .unwrap_or("opencode");
            let mut invocation = shell_quote(command);
            for argument in repository.implementer_args.as_deref().unwrap_or_default() {
                invocation.push(' ');
                invocation.push_str(&shell_quote(argument));
            }
            invocation
        };
    Ok(format!(
        r#"set -u
mkdir -p "$USINE_WORK/repo" || exit 10
git init -q "$USINE_WORK/repo" || exit 11
cd "$USINE_WORK/repo" || exit 12
git fetch -q "$USINE_EXCHANGE/base.bundle" "$USINE_SOURCE_SHA" || exit 13
git checkout -q "$USINE_SOURCE_SHA" || exit 14
git config user.name {author_name}
git config user.email {author_email}
{sync}
{invocation}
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
"#,
        author_name = shell_quote(author_name),
        author_email = shell_quote(author_email),
        sync = if synchronize {
            "if [ -n \"${USINE_SYNC_BASE_SHA:-}\" ]; then\n  \
             git fetch -q \"$USINE_EXCHANGE/base.bundle\" \"$USINE_SYNC_BASE_SHA\" || exit 15\n  \
             git merge --no-ff --no-edit \"$USINE_SYNC_BASE_SHA\" || true\n\
             fi\n"
        } else {
            ""
        },
        invocation = invocation,
    ))
}

fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    let mut quoted = String::from("'");
    for character in value.chars() {
        if character == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(character);
        }
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Arc, Mutex};

    use tempfile::TempDir;

    use super::{
        CodeJobRequest, Engine, FreezeOutcome, PreparedRun, RunControl, SyncMerge, SyncSeed,
        implementer_brief,
    };
    use crate::store::{
        self, CodeJob, CodeJobStatus, RepairComment, RepairFeedback, Repository,
        RepositoryConfiguration, Task, TaskAuthorization, TaskStatus,
    };

    const BASE: &str = "base";

    fn git(path: &Path, arguments: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(arguments)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {arguments:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn commit(path: &Path, message: &str) -> String {
        std::fs::write(path.join("README.md"), format!("{message}\n")).expect("file");
        git(path, &["add", "."]);
        git(
            path,
            &[
                "-c",
                "user.name=Usine Test",
                "-c",
                "user.email=usine@example.invalid",
                "commit",
                "-qm",
                message,
            ],
        );
        git(path, &["rev-parse", "HEAD"])
    }

    fn bundle(path: &Path, sha: &str, destination: &Path) {
        git(path, &["update-ref", "refs/heads/repair-candidate", sha]);
        git(
            path,
            &[
                "bundle",
                "create",
                destination.to_str().expect("bundle path"),
                "refs/heads/repair-candidate",
            ],
        );
        git(path, &["update-ref", "-d", "refs/heads/repair-candidate"]);
    }

    fn configuration() -> RepositoryConfiguration {
        RepositoryConfiguration {
            image: "image".to_owned(),
            max_duration_seconds: 60,
            project_check: store::ProjectCheck {
                command: "true".to_owned(),
                timeout_ms: 1000,
            },
        }
    }

    fn task() -> Task {
        Task {
            id: 1,
            repository_id: 1,
            base_sha: "1111111111111111111111111111111111111111".to_owned(),
            acceptance: vec![
                "Preserve the original acceptance item".to_owned(),
                "Keep existing behavior".to_owned(),
            ],
            status: TaskStatus::Checked,
            candidate_sha: Some("2222222222222222222222222222222222222222".to_owned()),
            published_sha: Some("2222222222222222222222222222222222222222".to_owned()),
            pr_number: Some(1),
            pr_url: None,
            branch: Some("usine/test/task-1".to_owned()),
            delivery: None,
            delivery_pending: true,
            authorization: TaskAuthorization { merge: false },
            failure: None,
            title: None,
            instructions: None,
            acceptance_checks: Vec::new(),
        }
    }

    fn repair_job() -> CodeJob {
        CodeJob {
            id: 1,
            repository_id: 1,
            task_id: 1,
            status: CodeJobStatus::Running,
            source_sha: "2222222222222222222222222222222222222222".to_owned(),
            candidate_sha: None,
            implementer_vm: "implementer".to_owned(),
            verifier_vm: "verifier".to_owned(),
            checks: Vec::new(),
            failure: None,
            cleanup_pending: false,
            repair_review_id: Some(5),
            repair_feedback: Some(RepairFeedback {
                review_id: 5,
                reviewed_sha: "2222222222222222222222222222222222222222".to_owned(),
                author: "compte-rendu".to_owned(),
                body: "Please cover the boundary case.".to_owned(),
                comments: vec![RepairComment {
                    path: "src/lib.rs".to_owned(),
                    line: Some(12),
                    body: "This branch is untested.".to_owned(),
                }],
            }),
            sync_base_sha: None,
            manual_run: None,
            created_at_ms: 0,
            finished_at_ms: None,
        }
    }

    #[test]
    fn repair_briefs_keep_acceptance_items_and_add_only_review_feedback() {
        let task = task();
        let job = repair_job();
        let brief = implementer_brief(&task, &job, &configuration(), None);
        assert!(brief.contains("- Preserve the original acceptance item"));
        assert!(brief.contains("- Keep existing behavior"));
        assert!(brief.contains("Please cover the boundary case."));
        assert!(brief.contains("src/lib.rs:12: This branch is untested."));
        assert!(brief.contains("without removing or weakening any acceptance item"));
        assert!(
            brief.find("Acceptance items").expect("acceptance heading")
                < brief.find("Review feedback").expect("feedback heading"),
            "acceptance items must own the brief before untrusted feedback"
        );
    }

    fn repair_engine(state: &Path) -> (Engine, Repository, CodeJob, PathBuf) {
        let repository_path = state.join("repository");
        std::fs::create_dir_all(&repository_path).expect("repository");
        git(&repository_path, &["init", "-q", "-b", "main"]);
        commit(&repository_path, BASE);
        let reviewed = commit(&repository_path, "reviewed");
        let common_dir = std::fs::canonicalize(repository_path.join(".git"))
            .expect("common dir")
            .to_str()
            .expect("utf8")
            .to_owned();
        let state_dir = state.join("state");
        std::fs::create_dir_all(&state_dir).expect("state");
        let mut connection = store::open(&state_dir).expect("database");
        let repository = store::register_repository(&mut connection, &common_dir).expect("repo");
        store::set_repository_configuration(&mut connection, repository.id, &configuration())
            .expect("configuration");
        store::set_delivery_settings(
            &mut connection,
            repository.id,
            &store::DeliverySettings {
                owner: "owner".to_owned(),
                name: "repository".to_owned(),
                base_branch: "main".to_owned(),
                trusted_reviewers: vec!["compte-rendu".to_owned()],
                checks: Vec::new(),
                wake_command: None,
                merge_method: Default::default(),
            },
        )
        .expect("delivery settings");
        let task = store::admit_task(
            &mut connection,
            repository.id,
            &reviewed,
            Vec::new(),
            TaskAuthorization { merge: false },
        )
        .expect("task");
        let delivery = store::get_delivery_settings(&connection, repository.id)
            .expect("delivery settings")
            .expect("bound delivery");
        let delivery = serde_json::to_string(&delivery).expect("delivery json");
        connection
            .execute(
                "UPDATE tasks SET status = 'checked', candidate_sha = ?1, published_sha = ?1, \
                 branch = 'usine/test/task-1', delivery_pending = 1, delivery = ?2 WHERE id = ?3",
                rusqlite::params![reviewed, delivery, task.id],
            )
            .expect("checked task");
        store::record_pull_request(
            &mut connection,
            task.id,
            &store::PullRequestFact {
                number: 12,
                url: "https://example.invalid/pull/12".to_owned(),
                state: "open".to_owned(),
                head_sha: reviewed.clone(),
                head_ref: "usine/test/task-1".to_owned(),
                base_branch: "main".to_owned(),
                merged: false,
                merge_commit_sha: None,

                base_sha: String::new(),
                mergeable_state: None,
            },
        )
        .expect("pull request");
        store::upsert_review(
            &mut connection,
            task.id,
            &store::ReviewFact {
                review_id: 5,
                sha: reviewed.clone(),
                state: "CHANGES_REQUESTED".to_owned(),
                author: "compte-rendu".to_owned(),
                body: "fix".to_owned(),
                submitted_at: Some("2026-01-01T00:00:01Z".to_owned()),
            },
        )
        .expect("triggering review");
        let feedback = RepairFeedback {
            review_id: 5,
            reviewed_sha: reviewed.clone(),
            author: "compte-rendu".to_owned(),
            body: "fix".to_owned(),
            comments: Vec::new(),
        };
        let job = store::start_repair_code_job(
            &mut connection,
            repository.id,
            task.id,
            &feedback,
            "namespace",
        )
        .expect("repair job")
        .expect("repair started");
        let engine = Engine::new(
            state_dir,
            Arc::new(Mutex::new(connection)),
            "msb".to_owned(),
        )
        .expect("engine");
        let exchange = state.join("exchange");
        std::fs::create_dir_all(&exchange).expect("exchange");
        (engine, repository, job, exchange)
    }

    #[tokio::test]
    async fn a_cancelled_sync_ancestry_probe_is_an_interruption_not_an_internal_error() {
        let temporary = TempDir::new().expect("temp");
        let (engine, repository, job, _exchange) = repair_engine(temporary.path());
        let task = engine
            .with(|connection| store::get_task(connection, job.task_id))
            .expect("task");
        let configuration = engine
            .with(|connection| store::get_repository_configuration(connection, repository.id))
            .expect("configuration")
            .expect("bound configuration");
        let prepared = PreparedRun {
            task,
            source_sha: job.source_sha.clone(),
            repository: repository.clone(),
            configuration,
            repair: None,
            check_failure_run_ids: None,
            sync: Some(SyncSeed {
                base_sha: job.source_sha.clone(),
                latest_sha: job.source_sha.clone(),
            }),
            verify_only: false,
            manual_run: None,
            _repository_lock: crate::git::lock_repository_shared(&repository.common_dir)
                .expect("repository lock"),
        };
        let control = RunControl::detached();
        control.cancel.cancel();
        assert!(matches!(
            engine
                .clean_sync(&prepared, &job, &control)
                .await
                .expect("cancelled ancestry probe"),
            SyncMerge::Interrupted(CodeJobStatus::Cancelled)
        ));
    }

    #[tokio::test]
    async fn repair_candidates_must_descend_from_the_reviewed_sha() {
        let temporary = TempDir::new().expect("temp");
        let (engine, repository, job, exchange) = repair_engine(temporary.path());
        let repository_path = temporary.path().join("repository");
        let reviewed = job.source_sha.clone();
        let base = git(&repository_path, &["rev-list", "--max-parents=0", "HEAD"]);

        bundle(&repository_path, &base, &exchange.join("candidate.bundle"));
        let error = match engine
            .freeze_candidate(&job, &repository, &exchange, None, &RunControl::detached())
            .await
        {
            Ok(_) => panic!("a candidate outside the reviewed history must be rejected"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("not a descendant of source"),
            "{error}"
        );

        let repaired = commit(&repository_path, "repaired");
        bundle(
            &repository_path,
            &repaired,
            &exchange.join("candidate.bundle"),
        );
        let outcome = engine
            .freeze_candidate(&job, &repository, &exchange, None, &RunControl::detached())
            .await
            .expect("descendant candidate");
        match outcome {
            FreezeOutcome::Candidate(candidate) => {
                assert_eq!(candidate, repaired);
                assert_ne!(candidate, reviewed);
            }
            FreezeOutcome::Interrupted(_, _) => panic!("unexpected interruption"),
        }
    }

    #[tokio::test]
    async fn repair_preparation_requires_the_reviewed_head() {
        let temporary = TempDir::new().expect("temp");
        let (engine, _repository, job, _exchange) = repair_engine(temporary.path());
        assert_eq!(job.repair_review_id, Some(5));
        let error = match engine
            .prepare_request(
                job.task_id,
                &CodeJobRequest::Repair {
                    reviewed_sha: "9999999999999999999999999999999999999999".to_owned(),
                    review_id: 5,
                },
            )
            .await
        {
            Ok(_) => panic!("a stale reviewed head must not start a repair"),
            Err(error) => error,
        };
        assert!(matches!(error, crate::error::Error::Conflict(_)));
        assert!(
            engine
                .with(|connection| store::get_task(connection, job.task_id))
                .expect("task")
                .status
                == TaskStatus::Checked
        );
    }
}
