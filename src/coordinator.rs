use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::codejob::{Engine, PreparedRun, RunControl, RunOutcome};
use crate::error::{Error, Result};
use crate::reconcile::{self, Decision};
use crate::store::{self, Task, TaskStatus};

const RETRY_DELAY: Duration = Duration::from_secs(1);

struct ActiveRun {
    repository_id: i64,
    cancel: CancellationToken,
    finished: CancellationToken,
}

impl Clone for ActiveRun {
    fn clone(&self) -> Self {
        Self {
            repository_id: self.repository_id,
            cancel: self.cancel.clone(),
            finished: self.finished.clone(),
        }
    }
}

enum Claim {
    Claimed(ActiveRun),
    AlreadyActive(ActiveRun),
    Busy,
}

struct CoordinatorState {
    runs: HashMap<i64, ActiveRun>,
    manual: std::collections::HashSet<i64>,
}

/// Owns automatic per-repository execution and its cancellation lifecycle.
pub struct Coordinator {
    engine: Arc<Engine>,
    state: Mutex<CoordinatorState>,
    wake: Arc<Notify>,
    shutdown: CancellationToken,
    tracker: TaskTracker,
}

impl Coordinator {
    pub fn new(engine: Arc<Engine>) -> Self {
        Self {
            engine,
            state: Mutex::new(CoordinatorState {
                runs: HashMap::new(),
                manual: std::collections::HashSet::new(),
            }),
            wake: Arc::new(Notify::new()),
            shutdown: CancellationToken::new(),
            tracker: TaskTracker::new(),
        }
    }

    /// Mark jobs from a prior daemon instance interrupted and clean their VMs.
    pub async fn recover(&self) -> Result<()> {
        self.engine.recover_interrupted_jobs().await?;
        self.wake();
        Ok(())
    }

    /// Start the event-woken reconciler loop.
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
    }

    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Cancel one Task immediately, whether queued or active.
    pub async fn cancel_task(&self, task_id: i64) -> Result<Task> {
        self.engine
            .with(|connection| store::cancel_task(connection, task_id))?;
        if let Some(run) = self.active_run(task_id) {
            run.cancel.cancel();
            run.finished.cancelled().await;
        }
        self.wake();
        self.engine
            .with(|connection| store::get_task(connection, task_id))
    }

    /// Run one Task for `usine task run`, waiting for an active automatic run
    /// or executing it immediately when the reconciler has not claimed it.
    pub async fn run_task(&self, task_id: i64) -> Result<RunOutcome> {
        let _manual = ManualRequest::new(self, task_id);
        for _ in 0..8 {
            let task = self
                .engine
                .with(|connection| store::get_task(connection, task_id))?;
            match task.status {
                TaskStatus::Admitted => match self.claim(task_id, task.repository_id, true) {
                    Claim::AlreadyActive(run) => {
                        run.finished.cancelled().await;
                    }
                    Claim::Busy => {
                        return Err(Error::conflict(format!(
                            "repository {} already has an active CodeJob",
                            task.repository_id
                        )));
                    }
                    Claim::Claimed(run) => {
                        let prepared = tokio::select! {
                            biased;
                            _ = run.cancel.cancelled() => None,
                            _ = self.shutdown.cancelled() => None,
                            result = self.engine.prepare(task_id) => Some(result),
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
                },
                TaskStatus::Cancelled => {
                    return Err(Error::conflict(format!(
                        "task {task_id} is cancelled and cannot run"
                    )));
                }
                TaskStatus::Checked | TaskStatus::Failed => {
                    let job = self
                        .engine
                        .with(|connection| store::latest_code_job_for_task(connection, task_id))?;
                    return match job {
                        Some(job) => Ok(RunOutcome { task, job }),
                        None => Err(Error::conflict(match task.failure {
                            Some(failure) => {
                                format!("task {task_id} is failed: {failure}")
                            }
                            None => format!(
                                "task {task_id} is {} and has no CodeJob",
                                task_status_text(task.status)
                            ),
                        })),
                    };
                }
            }
        }
        Err(Error::conflict(format!(
            "task {task_id} kept being claimed before this run could start"
        )))
    }

    /// Start an on-demand run inside the coordinator's tracked task set.
    pub fn spawn_run_task(
        self: &Arc<Self>,
        task_id: i64,
    ) -> tokio::task::JoinHandle<Result<RunOutcome>> {
        let coordinator = Arc::clone(self);
        self.tracker
            .spawn(async move { coordinator.run_task(task_id).await })
    }

    /// Stop every active run and wait for its exact VM cleanup to finish.
    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        self.wake.notify_waiters();
        self.tracker.close();
        self.tracker.wait().await;
    }

    async fn reconcile(self: &Arc<Self>) -> Result<()> {
        let snapshots = self
            .engine
            .with(|connection| store::reconciliation_snapshots(connection))?;
        for snapshot in snapshots {
            if self.shutdown.is_cancelled() {
                break;
            }
            if let Decision::StartCodeJob { task_id } = reconcile::decide(&snapshot) {
                self.start_automatic(snapshot.repository_id, task_id);
            }
        }
        Ok(())
    }

    fn start_automatic(self: &Arc<Self>, repository_id: i64, task_id: i64) {
        let Claim::Claimed(run) = self.claim(task_id, repository_id, false) else {
            return;
        };
        let coordinator = Arc::clone(self);
        self.tracker.spawn(async move {
            coordinator.run_automatic(task_id, run).await;
        });
    }

    async fn run_automatic(self: Arc<Self>, task_id: i64, run: ActiveRun) {
        let mut defer = false;
        let prepared = tokio::select! {
            biased;
            _ = run.cancel.cancelled() => None,
            _ = self.shutdown.cancelled() => None,
            result = self.engine.prepare(task_id) => Some(result),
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
            Some(Err(error)) if !run.cancel.is_cancelled() && !self.shutdown.is_cancelled() => {
                let failure = error.to_string();
                if let Err(error) = self
                    .engine
                    .with(|connection| store::fail_task(connection, task_id, &failure))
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

    fn claim(&self, task_id: i64, repository_id: i64, manual: bool) -> Claim {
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
        if state
            .runs
            .values()
            .any(|run| run.repository_id == repository_id)
        {
            return Claim::Busy;
        }
        let run = ActiveRun {
            repository_id,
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
            run.finished.cancel();
        }
        if wake {
            self.wake();
        }
    }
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

fn task_status_text(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Admitted => "admitted",
        TaskStatus::Cancelled => "cancelled",
        TaskStatus::Checked => "checked",
        TaskStatus::Failed => "failed",
    }
}
