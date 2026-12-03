use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::campaign;
use crate::codejob::{CodeJobRequest, Engine, PreparedRun, RunControl, RunOutcome};
use crate::delivery::{DeliveryRuntime, MergeOutcome, NotifyOutcome, TaskObservation};
use crate::error::{Error, Result};
use crate::reconcile::{self, Decision};
use crate::store::{self, CodeJobStatus, DeliveryJobKind, Task, TaskStatus};

const RETRY_DELAY: Duration = Duration::from_secs(1);
const DEFAULT_POLL_SECONDS: u64 = 10;

/// Default local VM concurrency for one daemon.
pub const DEFAULT_MAX_CONCURRENT_CODE_JOBS: usize = 2;

/// What one claimed run consumes besides its Task slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunKind {
    /// A local implementer/verifier `CodeJob` that occupies a VM slot.
    CodeJob,
    /// An explicit follow-up job for a verified Task.
    ManualCodeJob,
    /// Delivery work that needs no local VM.
    Delivery,
    /// A GitHub merge; at most one runs per repository.
    Merge,
    /// A bounded orchestrator wakeup.
    Notify,
}

#[derive(Clone)]
struct ActiveRun {
    repository_id: i64,
    kind: RunKind,
    cancel: CancellationToken,
    finished: CancellationToken,
}

enum Claim {
    Claimed(ActiveRun),
    AlreadyActive(ActiveRun),
    Busy,
}

struct CoordinatorState {
    runs: HashMap<i64, ActiveRun>,
    merging: std::collections::HashSet<i64>,
    manual: std::collections::HashSet<i64>,
    campaign_releases: std::collections::HashSet<i64>,
    campaign_notifications: std::collections::HashSet<i64>,
}

/// Coordinates automatic and on-demand execution, capacity, and cancellation.
pub struct Coordinator {
    engine: Arc<Engine>,
    delivery: Arc<DeliveryRuntime>,
    state: Mutex<CoordinatorState>,
    max_concurrent_code_jobs: usize,
    wake: Arc<Notify>,
    task_changes: watch::Sender<()>,
    shutdown: CancellationToken,
    tracker: TaskTracker,
}

impl Coordinator {
    pub fn new(engine: Arc<Engine>) -> Self {
        Self::with_max_concurrent_code_jobs(engine, DEFAULT_MAX_CONCURRENT_CODE_JOBS)
    }

    pub fn with_max_concurrent_code_jobs(engine: Arc<Engine>, limit: usize) -> Self {
        let delivery = Arc::new(
            DeliveryRuntime::new(Arc::clone(&engine))
                .unwrap_or_else(|_| DeliveryRuntime::with_disabled(Arc::clone(&engine))),
        );
        Self::with_delivery(engine, limit, delivery)
    }

    pub(crate) fn with_delivery(
        engine: Arc<Engine>,
        limit: usize,
        delivery: Arc<DeliveryRuntime>,
    ) -> Self {
        assert!(limit > 0, "max_concurrent_code_jobs must be positive");
        Self {
            engine,
            delivery,
            state: Mutex::new(CoordinatorState {
                runs: HashMap::new(),
                merging: std::collections::HashSet::new(),
                manual: std::collections::HashSet::new(),
                campaign_releases: std::collections::HashSet::new(),
                campaign_notifications: std::collections::HashSet::new(),
            }),
            max_concurrent_code_jobs: limit,
            wake: Arc::new(Notify::new()),
            task_changes: watch::Sender::new(()),
            shutdown: CancellationToken::new(),
            tracker: TaskTracker::new(),
        }
    }

    /// Mark jobs from a prior daemon instance interrupted and clean their VMs.
    pub async fn recover(&self, observe_merges: bool) -> Result<()> {
        self.engine.recover_interrupted_jobs().await?;
        self.delivery
            .recover_interrupted_jobs(observe_merges)
            .await?;
        self.engine
            .with(store::mark_running_campaign_notify_jobs_interrupted)?;
        self.wake();
        Ok(())
    }

    /// Start the event-woken reconciler and GitHub observation loops.
    pub fn start(self: &Arc<Self>) {
        let coordinator = Arc::clone(self);
        tokio::spawn(async move {
            coordinator.wake.notify_one();
            loop {
                tokio::select! {
                    _ = coordinator.shutdown.cancelled() => break,
                    _ = coordinator.wake.notified() => {
                        if let Err(error) = coordinator.reconcile().await {
                            eprintln!("usine: reconciliation failed: {error}");
                        }
                    }
                }
            }
        });

        let poller = Arc::clone(self);
        tokio::spawn(async move {
            let interval = poll_seconds();
            let mut ticker = tokio::time::interval(Duration::from_secs(interval));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = poller.shutdown.cancelled() => break,
                    _ = ticker.tick() => {
                        if let Err(error) = poller.delivery.observe_all().await {
                            eprintln!("usine: GitHub observation failed: {error}");
                        }
                        poller.wake();
                    }
                }
            }
        });
    }

    pub(crate) fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    pub fn wake(&self) {
        self.task_changes.send_replace(());
        self.wake.notify_one();
    }

    /// Refresh still-open `reviewed_pr` delivery facts before Campaign acceptance.
    pub async fn refresh_campaign(&self, campaign_id: i64) -> Result<()> {
        self.delivery.refresh_campaign(campaign_id).await
    }

    /// Cancel one Task immediately, whether queued or awaiting delivery.
    pub async fn cancel_task(&self, task_id: i64) -> Result<Task> {
        if let Some(run) = self
            .active_run(task_id)
            .filter(|run| run.kind == RunKind::ManualCodeJob)
        {
            run.cancel.cancel();
            run.finished.cancelled().await;
            return self
                .engine
                .with(|connection| store::get_task(connection, task_id));
        }
        let cancelled = self
            .engine
            .with(|connection| store::cancel_task(connection, task_id));
        match cancelled {
            Ok(_) => {
                if let Some(run) = self.active_run(task_id) {
                    run.cancel.cancel();
                    run.finished.cancelled().await;
                }
            }
            Err(Error::Conflict(_))
                if self
                    .engine
                    .with(|connection| store::delivery_merge_dispatched(connection, task_id))? =>
            {
                if let Some(run) = self.active_run(task_id) {
                    run.finished.cancelled().await;
                }
                let task = self
                    .engine
                    .with(|connection| store::get_task(connection, task_id))?;
                if task.status.is_terminal() {
                    return Ok(task);
                }
                return Err(Error::conflict(format!(
                    "task {task_id} has a dispatched merge still awaiting observation"
                )));
            }
            Err(error) => return Err(error),
        }
        self.wake();
        self.engine
            .with(|connection| store::get_task(connection, task_id))
    }

    /// Abandon one Campaign and stop every active member Task before returning.
    ///
    /// Abandonment is committed before any VM cleanup starts, so a waiting CLI
    /// call observes the terminal status immediately and no new work can begin.
    /// The call then cancels each active run and waits for its exact VM removal.
    pub async fn abandon_campaign(&self, campaign_id: i64) -> Result<crate::store::Campaign> {
        let campaign = self
            .engine
            .with(|connection| store::abandon_campaign(connection, campaign_id))?;
        let members = campaign
            .proposals
            .iter()
            .filter_map(|proposal| proposal.task_id)
            .collect::<Vec<_>>();
        let runs = members
            .iter()
            .filter_map(|task_id| self.active_run(*task_id))
            .collect::<Vec<_>>();
        for run in &runs {
            run.cancel.cancel();
        }
        for run in &runs {
            run.finished.cancelled().await;
        }
        self.wake();
        Ok(campaign)
    }

    /// Run one Task for `usine task run`, waiting for an active automatic run
    /// or executing it immediately when the reconciler has not claimed it.
    pub async fn run_task(&self, task_id: i64) -> Result<RunOutcome> {
        self.run_requested_task(task_id, CodeJobRequest::Initial)
            .await
    }

    async fn run_requested_task(
        &self,
        task_id: i64,
        request: CodeJobRequest,
    ) -> Result<RunOutcome> {
        let follow_up = matches!(request, CodeJobRequest::Manual(_));
        let kind = if follow_up {
            RunKind::ManualCodeJob
        } else {
            RunKind::CodeJob
        };
        let _manual = (!follow_up).then(|| ManualRequest::new(self, task_id));
        loop {
            let task = self
                .engine
                .with(|connection| store::get_task(connection, task_id))?;
            match task.status {
                status if status == TaskStatus::Admitted || follow_up => {
                    match self.claim(task_id, task.repository_id, kind, true) {
                        Claim::AlreadyActive(_) if follow_up => {
                            return Err(Error::conflict(format!(
                                "task {task_id} already has active work"
                            )));
                        }
                        Claim::AlreadyActive(run) => {
                            run.finished.cancelled().await;
                        }
                        Claim::Busy => {
                            return Err(Error::conflict(format!(
                                "task {task_id} cannot start: the local CodeJob limit is reached \
                             or repository {} work is already active",
                                task.repository_id
                            )));
                        }
                        Claim::Claimed(run) => {
                            let prepared = tokio::select! {
                                biased;
                                _ = run.cancel.cancelled() => None,
                                _ = self.shutdown.cancelled() => None,
                                result = self.engine.prepare_request(task_id, &request) => Some(result),
                            };
                            let result = match prepared {
                                None => Err(Error::conflict(format!(
                                    "task {task_id} was stopped before its CodeJob started"
                                ))),
                                Some(Err(error)) => Err(error),
                                Some(Ok(prepared)) => self.execute_prepared(prepared, &run).await,
                            };
                            self.finish_run(task_id, true);
                            return result;
                        }
                    }
                }
                TaskStatus::Cancelled => {
                    return Err(Error::conflict(format!(
                        "task {task_id} is cancelled and cannot run"
                    )));
                }
                TaskStatus::Checked => {
                    let job = self.engine.with(|connection| {
                        store::verified_code_job(connection, task_id, task.candidate_sha.as_deref())
                    })?;
                    return match job {
                        Some(job) => Ok(RunOutcome { task, job }),
                        _ => Err(Error::conflict(format!(
                            "task {task_id} is checked without a succeeded CodeJob"
                        ))),
                    };
                }
                TaskStatus::Failed => {
                    let job = self
                        .engine
                        .with(|connection| store::latest_code_job_for_task(connection, task_id))?;
                    let detail = match &task.failure {
                        Some(failure) => format!("task {task_id} is failed: {failure}"),
                        None => format!("task {task_id} is failed and has no failed CodeJob"),
                    };
                    return match job {
                        Some(job) if job.status == CodeJobStatus::Failed => {
                            Ok(RunOutcome { task, job })
                        }
                        _ => Err(Error::conflict(detail)),
                    };
                }
                TaskStatus::AwaitingDecision => {
                    return Err(Error::conflict(format!(
                        "task {task_id} is awaiting a COMMENTED-review decision"
                    )));
                }
                TaskStatus::Admitted | TaskStatus::ReviewedPr | TaskStatus::Merged => {
                    return Err(Error::conflict(format!(
                        "task {task_id} is {} and has no runnable CodeJob",
                        task.status.as_str()
                    )));
                }
            }
        }
    }

    /// Start an on-demand run inside the coordinator's tracked task set.
    pub fn spawn_run_task(
        self: &Arc<Self>,
        task_id: i64,
        manual_run: Option<store::ManualRun>,
    ) -> tokio::task::JoinHandle<Result<RunOutcome>> {
        let coordinator = Arc::clone(self);
        self.tracker.spawn(async move {
            match manual_run {
                Some(run) => {
                    coordinator
                        .run_requested_task(task_id, CodeJobRequest::Manual(run))
                        .await
                }
                None => coordinator.run_task(task_id).await,
            }
        })
    }

    /// Run one explicit delivery action using the same claims as auto mode.
    pub(crate) async fn deliver_task(
        self: &Arc<Self>,
        task_id: i64,
        kind: DeliveryJobKind,
    ) -> Result<Task> {
        let coordinator = Arc::clone(self);
        self.tracker
            .spawn(async move {
                let task = coordinator
                    .engine
                    .with(|connection| store::get_task(connection, task_id))?;
                let expected_sha = task.candidate_sha.as_deref()
                    .ok_or_else(|| Error::conflict(format!("task {task_id} has no verified candidate")))?;
                let run_kind = match kind {
                    DeliveryJobKind::Publish => RunKind::Delivery,
                    DeliveryJobKind::Merge => RunKind::Merge,
                };
                let Claim::Claimed(run) =
                    coordinator.claim(task_id, task.repository_id, run_kind, true)
                else {
                    return Err(Error::busy(format!(
                        "task {task_id} cannot start {kind}; work is already active or the daemon is shutting down",
                        kind = kind.as_str()
                    )));
                };
                let control = RunControl {
                    cancel: run.cancel,
                    shutdown: coordinator.shutdown.clone(),
                };
                let result = match kind {
                    DeliveryJobKind::Publish => {
                        coordinator.delivery.publish(task_id, expected_sha, &control).await
                    }
                    DeliveryJobKind::Merge => {
                        coordinator.merge_task(&task, expected_sha, &control).await
                    }
                };
                coordinator.finish_run(task_id, true);
                result?;
                coordinator.engine.with(|connection| store::get_task(connection, task_id))
            })
            .await
            .map_err(|error| Error::internal(format!("task delivery failed: {error}")))?
    }

    async fn merge_task(
        &self,
        task: &Task,
        expected_sha: &str,
        control: &RunControl,
    ) -> Result<()> {
        if !task.authorization.merge {
            return Err(Error::conflict(format!(
                "task {} is not authorized to merge",
                task.id
            )));
        }
        let pr_number = task
            .pr_number
            .ok_or_else(|| Error::conflict(format!("publish task {} before merging", task.id)))?;
        match self
            .delivery
            .merge_manual(task.id, expected_sha, pr_number, control)
            .await?
        {
            MergeOutcome::Merged => Ok(()),
            MergeOutcome::SyncRequired(failure) => Err(Error::conflict(format!(
                "pull request #{pr_number} requires synchronization before merge: {failure}"
            ))),
        }
    }

    /// Poll one Task until its facts are actionable or the request ends.
    pub(crate) async fn observe_task(
        &self,
        task_id: i64,
        wait: bool,
        timeout: Option<u64>,
    ) -> Result<TaskObservation> {
        let deadline = timeout
            .map(|seconds| {
                tokio::time::Instant::now()
                    .checked_add(Duration::from_secs(seconds))
                    .ok_or_else(|| Error::invalid("observe wait is too long"))
            })
            .transpose()?;
        let observe = async {
            if !wait {
                self.refresh_task(task_id).await?;
                return self.delivery.task_observation(task_id, false);
            }
            let mut changes = self.task_changes.subscribe();
            let mut ticker = tokio::time::interval(Duration::from_secs(poll_seconds()));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        match self.refresh_task(task_id).await {
                            Ok(()) => {}
                            Err(Error::Busy(_) | Error::Transient(_)) => continue,
                            Err(error) => return Err(error),
                        }
                    }
                    _ = changes.changed() => {}
                }
                let observation = self.delivery.task_observation(task_id, false)?;
                if observation.actionable() {
                    return Ok(observation);
                }
            }
        };
        tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => Err(Error::unavailable("daemon is shutting down")),
            _ = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => self.delivery.task_observation(task_id, true),
            result = observe => result,
        }
    }

    async fn refresh_task(&self, task_id: i64) -> Result<()> {
        let task = self
            .engine
            .with(|connection| store::get_task(connection, task_id))?;
        if task.pr_number.is_none()
            || (!task.delivery_pending && task.status != TaskStatus::ReviewedPr)
        {
            return Ok(());
        }
        let Claim::Claimed(run) = self.claim(task_id, task.repository_id, RunKind::Delivery, true)
        else {
            return Err(Error::busy(format!(
                "task {task_id} already has active work"
            )));
        };
        // Dropping the request stops the in-flight refresh and releases its Task claim.
        let _claim = ObservationClaim {
            coordinator: self,
            task_id,
        };
        tokio::select! {
            biased;
            _ = run.cancel.cancelled() => Ok(()),
            result = self.delivery.refresh_task(&task) => result,
        }
    }

    /// Stop every active run and wait for its exact VM cleanup to finish.
    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        self.wake.notify_waiters();
        self.tracker.close();
        self.tracker.wait().await;
    }

    async fn reconcile(self: &Arc<Self>) -> Result<()> {
        let campaigns = self
            .engine
            .with(|connection| store::campaign_snapshots(connection))?;
        for campaign in campaigns {
            if self.shutdown.is_cancelled() {
                return Ok(());
            }
            let ready = campaign
                .proposals
                .iter()
                .filter(|proposal| reconcile::campaign_task_ready(&campaign, proposal.id))
                .map(|proposal| proposal.id)
                .collect::<Vec<_>>();
            for campaign_task_id in ready {
                self.start_campaign_release(campaign_task_id);
            }
            if let reconcile::CampaignDecision::StartAssessment {
                campaign_id,
                trigger,
            } = reconcile::decide_campaign(&campaign)
            {
                self.start_campaign_notify(campaign_id, trigger);
            }
        }
        let snapshots = self
            .engine
            .with(|connection| store::reconciliation_snapshots(connection))?;
        for snapshot in snapshots {
            if self.shutdown.is_cancelled() {
                break;
            }
            for decision in reconcile::decide_all(&snapshot) {
                self.dispatch(snapshot.repository_id, decision)?;
            }
        }
        Ok(())
    }

    fn dispatch(self: &Arc<Self>, repository_id: i64, decision: Decision) -> Result<()> {
        match decision {
            Decision::Idle => {}
            Decision::StartCodeJob { task_id } => {
                self.start_automatic(repository_id, task_id, CodeJobRequest::Initial);
            }
            Decision::StartRepairCodeJob {
                task_id,
                reviewed_sha,
                review_id,
            } => {
                self.start_automatic(
                    repository_id,
                    task_id,
                    CodeJobRequest::Repair {
                        reviewed_sha,
                        review_id,
                    },
                );
            }
            Decision::StartSyncCodeJob {
                task_id,
                expected_sha,
                base_sha,
            } => {
                self.start_automatic(
                    repository_id,
                    task_id,
                    CodeJobRequest::Sync {
                        candidate_sha: expected_sha,
                        base_sha,
                    },
                );
            }
            Decision::RefuseSyncCodeJob {
                task_id,
                expected_sha,
                base_sha,
            } => self.settle_sync_refusal(repository_id, task_id, expected_sha, base_sha)?,
            Decision::StartNotifyJob {
                task_id,
                sha,
                review_id,
            } => {
                self.start_notify(repository_id, task_id, sha, review_id);
            }
            Decision::StartAdoptNotifyJob { task_id, sha } => {
                self.start_adopt_notify(repository_id, task_id, sha);
            }
            Decision::StartAdoptCodeJob { task_id, sha } => {
                self.start_automatic(
                    repository_id,
                    task_id,
                    CodeJobRequest::Adopt { head_sha: sha },
                );
            }
            Decision::StartCheckFailureNotifyJob {
                task_id,
                sha,
                failed_run_ids,
            } => {
                self.start_check_failure_notify(repository_id, task_id, sha, failed_run_ids);
            }
            Decision::StartCheckFailureRepairCodeJob {
                task_id,
                reviewed_sha,
                failed_run_ids,
            } => {
                self.start_automatic(
                    repository_id,
                    task_id,
                    CodeJobRequest::CheckFailureRepair {
                        reviewed_sha,
                        failed_run_ids,
                    },
                );
            }
            Decision::StartPublishJob {
                task_id,
                expected_sha,
            } => {
                self.start_delivery(
                    repository_id,
                    task_id,
                    DeliveryAction::Publish { expected_sha },
                );
            }
            Decision::FinishReviewedPr {
                task_id,
                expected_sha,
            } => {
                self.start_delivery(
                    repository_id,
                    task_id,
                    DeliveryAction::FinishReviewed { expected_sha },
                );
            }
            Decision::ConfirmMerged { task_id } => {
                let Some(expected_sha) = self
                    .engine
                    .with(|connection| store::get_task(connection, task_id))?
                    .candidate_sha
                else {
                    return Ok(());
                };
                self.start_delivery(
                    repository_id,
                    task_id,
                    DeliveryAction::ConfirmMerged { expected_sha },
                );
            }
            Decision::StartMergeJob {
                task_id,
                expected_sha,
                pr_number,
            } => {
                self.start_delivery(
                    repository_id,
                    task_id,
                    DeliveryAction::Merge {
                        expected_sha,
                        pr_number,
                    },
                );
            }
            Decision::FailTask { task_id, failure } => {
                self.engine
                    .with(|connection| store::fail_delivery_task(connection, task_id, &failure))?;
                self.wake();
            }
        }
        Ok(())
    }

    fn settle_sync_refusal(
        &self,
        repository_id: i64,
        task_id: i64,
        expected_sha: String,
        base_sha: String,
    ) -> Result<()> {
        let Claim::Claimed(_) = self.claim(task_id, repository_id, RunKind::Delivery, false) else {
            return Ok(());
        };
        let requested = Decision::StartSyncCodeJob {
            task_id,
            expected_sha,
            base_sha,
        };
        let result = self.engine.with(|connection| {
            let task = store::get_task(connection, task_id)?;
            let snapshot = store::load_delivery_task(connection, task)?;
            let (Some(settings), Some(failure)) = (
                snapshot.task.delivery.as_ref(),
                snapshot.task.merge_commit_sync_conflict(),
            ) else {
                return Ok(());
            };
            if reconcile::decide_delivery(settings, &snapshot) == requested {
                store::fail_delivery_task(connection, task_id, failure)?;
            }
            Ok(())
        });
        self.finish_run(task_id, result.is_ok());
        result
    }

    fn start_notify(
        self: &Arc<Self>,
        repository_id: i64,
        task_id: i64,
        sha: String,
        review_id: i64,
    ) {
        let Claim::Claimed(run) = self.claim(task_id, repository_id, RunKind::Notify, false) else {
            return;
        };
        let coordinator = Arc::clone(self);
        self.tracker.spawn(async move {
            let control = RunControl {
                cancel: run.cancel.clone(),
                shutdown: coordinator.shutdown.clone(),
            };
            let (delivered, retry) = match coordinator
                .delivery
                .notify_with_outcome(task_id, &sha, review_id, &control)
                .await
            {
                Ok(NotifyOutcome::Delivered) => (true, false),
                Ok(NotifyOutcome::Skipped) => (false, false),
                Err(error) => {
                    eprintln!(
                        "usine: orchestrator wakeup for task {task_id} review {review_id} \
                         failed: {error}"
                    );
                    (false, true)
                }
            };
            coordinator.finish_run(task_id, delivered);
            if retry && !coordinator.shutdown.is_cancelled() {
                coordinator.retry_later();
            }
        });
    }

    fn start_adopt_notify(self: &Arc<Self>, repository_id: i64, task_id: i64, sha: String) {
        let Claim::Claimed(run) = self.claim(task_id, repository_id, RunKind::Notify, false) else {
            return;
        };
        let coordinator = Arc::clone(self);
        self.tracker.spawn(async move {
            let control = RunControl {
                cancel: run.cancel.clone(),
                shutdown: coordinator.shutdown.clone(),
            };
            let (delivered, retry) = match coordinator
                .delivery
                .notify_adoption_with_outcome(task_id, &sha, &control)
                .await
            {
                Ok(NotifyOutcome::Delivered) => (true, false),
                Ok(NotifyOutcome::Skipped) => (false, false),
                Err(error) => {
                    eprintln!(
                        "usine: orchestrator adoption wakeup for task {task_id} head {sha} \
                         failed: {error}"
                    );
                    (false, true)
                }
            };
            coordinator.finish_run(task_id, delivered);
            if retry && !coordinator.shutdown.is_cancelled() {
                coordinator.retry_later();
            }
        });
    }

    fn start_check_failure_notify(
        self: &Arc<Self>,
        repository_id: i64,
        task_id: i64,
        sha: String,
        failed_run_ids: Vec<i64>,
    ) {
        let Claim::Claimed(run) = self.claim(task_id, repository_id, RunKind::Notify, false) else {
            return;
        };
        let coordinator = Arc::clone(self);
        self.tracker.spawn(async move {
            let control = RunControl {
                cancel: run.cancel.clone(),
                shutdown: coordinator.shutdown.clone(),
            };
            let (delivered, retry) = match coordinator
                .delivery
                .notify_check_failure_with_outcome(task_id, &sha, &failed_run_ids, &control)
                .await
            {
                Ok(NotifyOutcome::Delivered) => (true, false),
                Ok(NotifyOutcome::Skipped) => (false, false),
                Err(error) => {
                    eprintln!(
                        "usine: orchestrator wakeup for task {task_id} failed checks \
                         {failed_run_ids:?} failed: {error}"
                    );
                    (false, true)
                }
            };
            coordinator.finish_run(task_id, delivered);
            if retry && !coordinator.shutdown.is_cancelled() {
                coordinator.retry_later();
            }
        });
    }

    fn start_campaign_notify(self: &Arc<Self>, campaign_id: i64, trigger: String) {
        if !self.claim_campaign_notification(campaign_id) {
            return;
        }
        let coordinator = Arc::clone(self);
        self.tracker.spawn(async move {
            let control = RunControl {
                cancel: CancellationToken::new(),
                shutdown: coordinator.shutdown.clone(),
            };
            if let Err(error) = coordinator
                .delivery
                .notify_campaign(campaign_id, &trigger, &control)
                .await
            {
                eprintln!("usine: campaign {campaign_id} assessment wakeup failed: {error}");
            }
            coordinator.finish_campaign_notification(campaign_id);
        });
    }

    fn claim_campaign_notification(&self, campaign_id: i64) -> bool {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return false,
        };
        if self.shutdown.is_cancelled() {
            return false;
        }
        state.campaign_notifications.insert(campaign_id)
    }

    fn finish_campaign_notification(&self, campaign_id: i64) {
        if let Ok(mut state) = self.state.lock() {
            state.campaign_notifications.remove(&campaign_id);
        }
    }

    fn start_campaign_release(self: &Arc<Self>, campaign_task_id: i64) {
        if !self.claim_campaign_release(campaign_task_id) {
            return;
        }
        let coordinator = Arc::clone(self);
        self.tracker.spawn(async move {
            let result =
                campaign::release(&coordinator.engine, campaign_task_id, &coordinator.shutdown)
                    .await;
            let released = match result {
                Ok(released) => released.is_some(),
                Err(error) => {
                    eprintln!("usine: cannot release campaign task {campaign_task_id}: {error}");
                    false
                }
            };
            coordinator.finish_campaign_release(campaign_task_id);
            if released {
                coordinator.wake();
            }
        });
    }

    fn claim_campaign_release(&self, campaign_task_id: i64) -> bool {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return false,
        };
        if self.shutdown.is_cancelled() {
            return false;
        }
        state.campaign_releases.insert(campaign_task_id)
    }

    fn finish_campaign_release(&self, campaign_task_id: i64) {
        if let Ok(mut state) = self.state.lock() {
            state.campaign_releases.remove(&campaign_task_id);
        }
    }

    fn start_delivery(self: &Arc<Self>, repository_id: i64, task_id: i64, action: DeliveryAction) {
        let kind = if matches!(action, DeliveryAction::Merge { .. }) {
            RunKind::Merge
        } else {
            RunKind::Delivery
        };
        let Claim::Claimed(run) = self.claim(task_id, repository_id, kind, false) else {
            return;
        };
        let coordinator = Arc::clone(self);
        self.tracker.spawn(async move {
            let control = RunControl {
                cancel: run.cancel.clone(),
                shutdown: coordinator.shutdown.clone(),
            };
            let result = match &action {
                DeliveryAction::Publish { expected_sha } => {
                    coordinator
                        .delivery
                        .publish(task_id, expected_sha, &control)
                        .await
                }
                DeliveryAction::FinishReviewed { expected_sha } => {
                    coordinator
                        .delivery
                        .finish_reviewed(task_id, expected_sha, &control)
                        .await
                }
                DeliveryAction::ConfirmMerged { expected_sha } => {
                    coordinator
                        .delivery
                        .confirm_merged(task_id, expected_sha, &control)
                        .await
                }
                DeliveryAction::Merge {
                    expected_sha,
                    pr_number,
                } => coordinator
                    .delivery
                    .merge(task_id, expected_sha, *pr_number, &control)
                    .await
                    .map(|_| ()),
            };
            let mut wake = true;
            if let Err(error) = result {
                if matches!(&error, Error::Busy(_)) {
                    wake = false;
                } else if retries_publication(&action, &error)
                    && !run.cancel.is_cancelled()
                    && !coordinator.shutdown.is_cancelled()
                {
                    eprintln!("usine: delivery for task {task_id} will retry: {error}");
                    coordinator.retry_later();
                    wake = false;
                } else if !run.cancel.is_cancelled() && !coordinator.shutdown.is_cancelled() {
                    let failure = error.to_string();
                    if let Err(error) = coordinator
                        .engine
                        .with(|connection| store::fail_delivery_task(connection, task_id, &failure))
                    {
                        eprintln!(
                            "usine: cannot record delivery failure for task {task_id}: {error}"
                        );
                    }
                    eprintln!("usine: delivery for task {task_id} failed: {error}");
                }
            }
            coordinator.finish_run(task_id, wake);
        });
    }

    fn start_automatic(
        self: &Arc<Self>,
        repository_id: i64,
        task_id: i64,
        request: CodeJobRequest,
    ) {
        let Claim::Claimed(run) = self.claim(task_id, repository_id, RunKind::CodeJob, false)
        else {
            return;
        };
        let coordinator = Arc::clone(self);
        self.tracker.spawn(async move {
            coordinator.run_automatic(task_id, request, run).await;
        });
    }

    async fn run_automatic(self: Arc<Self>, task_id: i64, request: CodeJobRequest, run: ActiveRun) {
        let mut defer = false;
        let prepared = tokio::select! {
            biased;
            _ = run.cancel.cancelled() => None,
            _ = self.shutdown.cancelled() => None,
            result = self.engine.prepare_request(task_id, &request) => Some(result),
        };
        match prepared {
            None => {}
            Some(Ok(prepared)) => {
                if let Err(error) = self.execute_prepared(prepared, &run).await {
                    if matches!(error, Error::Conflict(_)) {
                        defer = true;
                    } else {
                        eprintln!("usine: automatic CodeJob for task {task_id} failed: {error}");
                    }
                }
            }
            Some(Err(Error::Conflict(_))) => defer = true,
            // A transport failure while resolving the base does not disprove
            // the verified candidate. Keep the Task retryable.
            Some(Err(error)) if error.is_transient() => defer = true,
            Some(Err(error)) if !run.cancel.is_cancelled() && !self.shutdown.is_cancelled() => {
                let failure = error.to_string();
                if let Err(error) = self
                    .engine
                    .with(|connection| store::fail_delivery_task(connection, task_id, &failure))
                {
                    eprintln!(
                        "usine: cannot record pre-flight failure for task {task_id}: {error}"
                    );
                }
            }
            Some(Err(_)) => {}
        }
        self.finish_run(task_id, !defer);
        if defer {
            self.retry_later();
        }
    }

    async fn execute_prepared(&self, prepared: PreparedRun, run: &ActiveRun) -> Result<RunOutcome> {
        let control = RunControl {
            cancel: run.cancel.clone(),
            shutdown: self.shutdown.clone(),
        };
        self.engine.execute(prepared, &control).await
    }

    fn retry_later(&self) {
        let wake = Arc::clone(&self.wake);
        tokio::spawn(async move {
            tokio::time::sleep(RETRY_DELAY).await;
            wake.notify_one();
        });
    }

    fn claim(&self, task_id: i64, repository_id: i64, kind: RunKind, manual: bool) -> Claim {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return Claim::Busy,
        };
        if self.shutdown.is_cancelled() {
            return Claim::Busy;
        }
        if state.manual.contains(&task_id) && !manual {
            return Claim::Busy;
        }
        if let Some(run) = state.runs.get(&task_id) {
            return Claim::AlreadyActive(run.clone());
        }
        if matches!(kind, RunKind::CodeJob | RunKind::ManualCodeJob) {
            // No more than the configured number of local CodeJobs across the
            // daemon, regardless of which repositories own them.
            let running = state
                .runs
                .values()
                .filter(|run| matches!(run.kind, RunKind::CodeJob | RunKind::ManualCodeJob))
                .count();
            if running >= self.max_concurrent_code_jobs {
                return Claim::Busy;
            }
        }
        if kind == RunKind::Merge && !state.merging.insert(repository_id) {
            return Claim::Busy;
        }
        let run = ActiveRun {
            repository_id,
            kind,
            cancel: CancellationToken::new(),
            finished: CancellationToken::new(),
        };
        state.runs.insert(task_id, run.clone());
        Claim::Claimed(run)
    }

    fn active_run(&self, task_id: i64) -> Option<ActiveRun> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.runs.get(&task_id).cloned())
    }

    fn finish_run(&self, task_id: i64, wake: bool) {
        let run = self
            .state
            .lock()
            .ok()
            .and_then(|mut state| state.runs.remove(&task_id));
        if let Some(run) = run {
            if run.kind == RunKind::Merge {
                if let Ok(mut state) = self.state.lock() {
                    state.merging.remove(&run.repository_id);
                }
            }
            run.finished.cancel();
        }
        if wake {
            self.wake();
        }
    }
}

struct ObservationClaim<'a> {
    coordinator: &'a Coordinator,
    task_id: i64,
}

impl Drop for ObservationClaim<'_> {
    fn drop(&mut self) {
        self.coordinator.finish_run(self.task_id, false);
    }
}

enum DeliveryAction {
    Publish {
        expected_sha: String,
    },
    FinishReviewed {
        expected_sha: String,
    },
    ConfirmMerged {
        expected_sha: String,
    },
    Merge {
        expected_sha: String,
        pr_number: i64,
    },
}

/// Only publication authorizes retrying a transient delivery failure.
fn retries_publication(action: &DeliveryAction, error: &Error) -> bool {
    matches!(action, DeliveryAction::Publish { .. }) && error.is_transient()
}

fn poll_seconds() -> u64 {
    std::env::var("USINE_GITHUB_POLL_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_POLL_SECONDS)
}

struct ManualRequest<'a> {
    coordinator: &'a Coordinator,
    task_id: i64,
}

impl<'a> ManualRequest<'a> {
    fn new(coordinator: &'a Coordinator, task_id: i64) -> Self {
        if let Ok(mut state) = coordinator.state.lock() {
            state.manual.insert(task_id);
        }
        Self {
            coordinator,
            task_id,
        }
    }
}

impl Drop for ManualRequest<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.coordinator.state.lock() {
            state.manual.remove(&self.task_id);
        }
        self.coordinator.wake();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::{ActiveRun, Claim, Coordinator, DeliveryAction, RunKind, retries_publication};
    use crate::codejob::Engine;
    use crate::error::Error;
    use crate::store::{
        self, CodeJobStatus, DeliveryJobKind, DeliverySettings, TaskAuthorization, TaskStatus,
    };

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const CANDIDATE: &str = "2222222222222222222222222222222222222222";

    fn claim_coordinator(limit: usize) -> (TempDir, Arc<Coordinator>) {
        let temporary = TempDir::new().expect("temp");
        let connection = store::open(temporary.path()).expect("database");
        let engine = Arc::new(
            Engine::new(
                temporary.path().to_path_buf(),
                Arc::new(Mutex::new(connection)),
                "msb".to_owned(),
            )
            .expect("engine"),
        );
        (
            temporary,
            Arc::new(Coordinator::with_max_concurrent_code_jobs(engine, limit)),
        )
    }

    #[test]
    fn same_repository_code_jobs_share_the_daemon_cap() {
        let (_temporary, coordinator) = claim_coordinator(2);
        assert!(matches!(
            coordinator.claim(1, 10, RunKind::CodeJob, false),
            Claim::Claimed(_)
        ));
        assert!(matches!(
            coordinator.claim(2, 10, RunKind::ManualCodeJob, true),
            Claim::Claimed(_)
        ));
        assert!(
            matches!(
                coordinator.claim(3, 10, RunKind::CodeJob, false),
                Claim::Busy
            ),
            "a third same-repository CodeJob must wait at the daemon cap"
        );
        coordinator.finish_run(1, false);
        assert!(matches!(
            coordinator.claim(3, 10, RunKind::CodeJob, false),
            Claim::Claimed(_)
        ));
    }

    #[test]
    fn one_merge_runs_per_repository() {
        let (_temporary, coordinator) = claim_coordinator(2);
        assert!(matches!(
            coordinator.claim(1, 10, RunKind::Merge, false),
            Claim::Claimed(_)
        ));
        assert!(
            matches!(coordinator.claim(2, 10, RunKind::Merge, false), Claim::Busy),
            "a same-repository MergeJob must wait for the first outcome"
        );
        assert!(matches!(
            coordinator.claim(3, 11, RunKind::Merge, false),
            Claim::Claimed(_)
        ));
    }

    #[test]
    fn only_publication_uses_the_transient_retry_policy() {
        let transient = Error::transient("GitHub is unavailable");
        for action in [
            DeliveryAction::FinishReviewed {
                expected_sha: CANDIDATE.to_owned(),
            },
            DeliveryAction::ConfirmMerged {
                expected_sha: CANDIDATE.to_owned(),
            },
            DeliveryAction::Merge {
                expected_sha: CANDIDATE.to_owned(),
                pr_number: 1,
            },
        ] {
            assert!(
                !retries_publication(&action, &transient),
                "only publication may retry a transient delivery error"
            );
        }
        assert!(retries_publication(
            &DeliveryAction::Publish {
                expected_sha: CANDIDATE.to_owned(),
            },
            &transient
        ));
        assert!(!retries_publication(
            &DeliveryAction::Publish {
                expected_sha: CANDIDATE.to_owned(),
            },
            &Error::internal("malformed GitHub response")
        ));
    }

    #[tokio::test]
    async fn rebase_sync_refusal_waits_for_the_active_check_failure_repair() {
        use store::test_support::{REPAIRED, STALE, check_failure_ready};

        let (_temporary, coordinator) = claim_coordinator(2);
        let engine = &coordinator.engine;
        let (task_id, repository_id) = engine
            .with(|connection| {
                let (task_id, repository_id) = check_failure_ready(connection);
                store::set_repository_configuration(
                    connection,
                    repository_id,
                    &store::RepositoryConfiguration {
                        image: "image".to_owned(),
                        max_duration_seconds: 60,
                        project_check: store::ProjectCheck {
                            command: "true".to_owned(),
                            timeout_ms: 1000,
                        },
                    },
                )?;
                connection.execute(
                    "UPDATE tasks SET merge_authorized = 1, \
                     delivery = json_set(delivery, '$.merge_method', 'rebase') WHERE id = ?1",
                    [task_id],
                )?;
                let wake = store::start_check_failure_notify_job(
                    connection,
                    repository_id,
                    task_id,
                    CANDIDATE,
                    &[10],
                )?
                .expect("CI failure wakeup");
                store::finish_notify_job(connection, wake.id, CodeJobStatus::Succeeded, None)?;
                store::record_check_failure_decision(
                    connection,
                    task_id,
                    CANDIDATE,
                    &[10],
                    store::TaskDecision::Repair,
                )?;
                Ok((task_id, repository_id))
            })
            .unwrap();

        let Claim::Claimed(repair_run) =
            coordinator.claim(task_id, repository_id, RunKind::CodeJob, false)
        else {
            panic!("repair must claim the Task");
        };
        let repair = engine.with(|connection| {
            let repair = store::start_check_failure_repair_code_job(
                connection, repository_id, task_id, CANDIDATE, &[10], "test",
            )?.expect("CI failure repair");
            connection.execute(
                "UPDATE pull_requests SET base_sha = ?1, mergeable_state = 'dirty' WHERE task_id = ?2",
                rusqlite::params![STALE, task_id],
            )?;
            Ok(repair)
        }).unwrap();

        let refusal = engine
            .with(|connection| {
                let snapshots = store::reconciliation_snapshots(connection)?;
                Ok(crate::reconcile::decide(&snapshots[0]))
            })
            .unwrap();
        coordinator.reconcile().await.unwrap();
        let task = engine
            .with(|connection| store::get_task(connection, task_id))
            .unwrap();
        assert_eq!(task.status, TaskStatus::Checked, "{:?}", task.failure);
        assert!(task.delivery_pending);
        assert!(!repair_run.finished.is_cancelled());

        engine
            .with(|connection| {
                store::record_code_job_candidate(connection, repair.id, REPAIRED)?;
                store::finish_code_job(
                    connection,
                    repair.id,
                    CodeJobStatus::Succeeded,
                    Some(REPAIRED),
                    &[],
                    None,
                    false,
                )?;
                Ok(())
            })
            .unwrap();
        coordinator.finish_run(task_id, true);
        coordinator.dispatch(repository_id, refusal).unwrap();
        coordinator.reconcile().await.unwrap();

        engine
            .with(|connection| {
                let task = store::get_task(connection, task_id)?;
                assert_eq!(task.status, TaskStatus::Checked, "{:?}", task.failure);
                assert!(task.delivery_pending);
                assert_eq!(task.candidate_sha.as_deref(), Some(REPAIRED));
                assert_eq!(task.published_sha.as_deref(), Some(CANDIDATE));
                let jobs = store::list_code_jobs(connection, Some(task_id))?;
                assert_eq!(jobs.len(), 1);
                assert_eq!(jobs[0].status, CodeJobStatus::Succeeded);
                assert!(jobs[0].sync_base_sha.is_none());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            coordinator.active_run(task_id).unwrap().kind,
            RunKind::Delivery
        );
        coordinator.shutdown().await;
    }

    #[tokio::test]
    async fn abandonment_signals_active_runs_for_tasks_that_cannot_be_cancelled() {
        let temporary = TempDir::new().expect("temp");
        let mut connection = store::open(temporary.path()).expect("database");
        let repository =
            store::register_repository(&mut connection, "/tmp/usine-abandon-active-run")
                .expect("repository");
        store::set_delivery_settings(
            &mut connection,
            repository.id,
            &DeliverySettings {
                owner: "acme".to_owned(),
                name: "widgets".to_owned(),
                base_branch: "main".to_owned(),
                trusted_reviewers: vec!["compte-rendu".to_owned()],
                checks: Vec::new(),
                wake_command: None,
                merge_method: Default::default(),
            },
        )
        .expect("delivery settings");
        let campaign = store::publish_campaign(
            &mut connection,
            &store::NewCampaign {
                repository_id: repository.id,
                anchor_sha: SHA.to_owned(),
                goal: "abandon an active dispatched merge".to_owned(),
                proposals: vec![store::NewCampaignTask {
                    key: "only".to_owned(),
                    repository_id: repository.id,
                    base_sha: SHA.to_owned(),
                    acceptance: Vec::new(),
                    authorization: TaskAuthorization { merge: true },
                    dependencies: Vec::new(),
                    resolves: None,
                    title: None,
                    instructions: None,
                    acceptance_checks: Vec::new(),
                }],
            },
        )
        .expect("campaign");
        let task = store::release_campaign_task(&mut connection, campaign.proposals[0].id)
            .expect("release")
            .expect("task");
        let job = store::start_code_job(&mut connection, repository.id, task.id, SHA, "namespace")
            .expect("code job");
        store::finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(CANDIDATE),
            &[],
            None,
            false,
        )
        .expect("verification");
        let job = store::start_delivery_job(
            &mut connection,
            repository.id,
            task.id,
            DeliveryJobKind::Merge,
            CANDIDATE,
            Some(1),
        )
        .expect("merge job");
        store::dispatch_delivery_job(&mut connection, job.id).expect("merge dispatched");

        let engine = Arc::new(
            Engine::new(
                temporary.path().to_path_buf(),
                Arc::new(Mutex::new(connection)),
                "msb".to_owned(),
            )
            .expect("engine"),
        );
        let coordinator = Arc::new(Coordinator::new(engine));
        let run = ActiveRun {
            repository_id: repository.id,
            kind: super::RunKind::Merge,
            cancel: CancellationToken::new(),
            finished: CancellationToken::new(),
        };
        coordinator
            .state
            .lock()
            .expect("state")
            .runs
            .insert(task.id, run.clone());

        let cleanup_gate = CancellationToken::new();
        let cleanup = {
            let cancel = run.cancel.clone();
            let finished = run.finished.clone();
            let gate = cleanup_gate.clone();
            tokio::spawn(async move {
                cancel.cancelled().await;
                gate.cancelled().await;
                finished.cancel();
            })
        };
        let abandon = tokio::spawn({
            let coordinator = Arc::clone(&coordinator);
            async move { coordinator.abandon_campaign(campaign.id).await }
        });

        tokio::time::timeout(Duration::from_secs(5), run.cancel.cancelled())
            .await
            .expect("abandonment must signal a member run that cannot be cancelled");
        assert!(
            !abandon.is_finished(),
            "abandonment must wait for cleanup after signalling"
        );
        cleanup_gate.cancel();
        let campaign = abandon.await.expect("join").expect("abandon");
        cleanup.await.expect("cleanup");
        assert_eq!(
            campaign.proposals[0].task_status,
            Some(TaskStatus::Checked),
            "the dispatched merge task remains observable"
        );
    }
}
