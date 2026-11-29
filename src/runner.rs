//! Per-repository serial runners and the two-phase activation lifecycle.

use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::git::{self, Identity};
use crate::sandbox::{self, Msb};
use crate::store::{
    self, Activation, CANCELLED, CHECKED, FAILED, INTERRUPTED, SandboxConfig, Task,
};

#[derive(Clone)]
pub struct Scheduler {
    inner: Arc<Inner>,
}

struct Inner {
    connection: Mutex<Connection>,
    msb: Msb,
    state_dir: PathBuf,
    state_hash: String,
    active: Mutex<HashMap<i64, CancellationToken>>,
    runners: Mutex<Runners>,
    shutdown: CancellationToken,
}

struct Runners {
    senders: HashMap<i64, mpsc::UnboundedSender<()>>,
    handles: Vec<JoinHandle<()>>,
}

impl Scheduler {
    pub fn new(connection: Connection, state_dir: PathBuf, msb: Msb) -> Result<Self> {
        let state_dir = state_dir.canonicalize().map_err(|error| {
            Error::internal(format!(
                "cannot resolve state directory {}: {error}",
                state_dir.display()
            ))
        })?;
        let mut hasher = Sha256::new();
        hasher.update(state_dir.to_string_lossy().as_bytes());
        let digest = format!("{:x}", hasher.finalize());
        Ok(Self {
            inner: Arc::new(Inner {
                connection: Mutex::new(connection),
                msb,
                state_dir,
                state_hash: digest[..12].to_owned(),
                active: Mutex::new(HashMap::new()),
                runners: Mutex::new(Runners {
                    senders: HashMap::new(),
                    handles: Vec::new(),
                }),
                shutdown: CancellationToken::new(),
            }),
        })
    }

    pub fn db<T>(&self, operation: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let connection = self
            .inner
            .connection
            .lock()
            .map_err(|_| Error::internal("database lock is poisoned"))?;
        operation(&connection)
    }

    pub fn db_mut<T>(&self, operation: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut connection = self
            .inner
            .connection
            .lock()
            .map_err(|_| Error::internal("database lock is poisoned"))?;
        operation(&mut connection)
    }

    /// Mark stale activations interrupted, remove only their recorded VMs, then
    /// resume repositories that still have admitted work.
    pub async fn recover(&self) -> Result<()> {
        self.db(store::interrupt_active)?;
        for (activation_id, vm_name) in self.db(store::recorded_vms)? {
            match self.inner.msb.remove(&vm_name).await {
                Ok(()) => {
                    self.db(|connection| store::clear_vm(connection, activation_id))?;
                }
                Err(error) => eprintln!(
                    "activation {activation_id}: {error}; VM {vm_name} remains for reconciliation"
                ),
            }
        }
        for repository_id in self.db(store::pending_repository_ids)? {
            self.wake(repository_id)?;
        }
        Ok(())
    }

    /// Stop runners, terminate their VMs, and wait for cleanup.
    pub async fn shutdown(&self) {
        self.inner.shutdown.cancel();
        let handles = {
            let mut runners = match self.inner.runners.lock() {
                Ok(runners) => runners,
                Err(_) => return,
            };
            runners.senders.clear();
            std::mem::take(&mut runners.handles)
        };
        for handle in handles {
            let _ = handle.await;
        }
    }

    pub fn wake(&self, repository_id: i64) -> Result<()> {
        let sender = {
            let mut runners = self
                .inner
                .runners
                .lock()
                .map_err(|_| Error::internal("runner lock is poisoned"))?;
            match runners.senders.get(&repository_id) {
                Some(sender) => sender.clone(),
                None => {
                    if self.inner.shutdown.is_cancelled() {
                        return Ok(());
                    }
                    let (sender, receiver) = mpsc::unbounded_channel();
                    let scheduler = self.clone();
                    let handle = tokio::spawn(async move {
                        scheduler.repository_loop(repository_id, receiver).await;
                    });
                    runners.handles.push(handle);
                    runners.senders.insert(repository_id, sender.clone());
                    sender
                }
            }
        };
        let _ = sender.send(());
        Ok(())
    }

    pub fn cancel(&self, task_id: i64, repository_id: i64) -> Result<()> {
        let activation = self.db(|connection| store::active_activation(connection, task_id))?;
        if let Some(activation) = activation {
            let token = self
                .inner
                .active
                .lock()
                .map_err(|_| Error::internal("activation lock is poisoned"))?
                .get(&activation.id)
                .cloned();
            if let Some(token) = token {
                token.cancel();
            }
        }
        self.wake(repository_id)
    }

    async fn repository_loop(&self, repository_id: i64, mut wakeups: mpsc::UnboundedReceiver<()>) {
        loop {
            tokio::select! {
                _ = self.inner.shutdown.cancelled() => break,
                wakeup = wakeups.recv() => {
                    if wakeup.is_none() {
                        break;
                    }
                }
            }
            loop {
                if self.inner.shutdown.is_cancelled() {
                    break;
                }
                match self.run_next(repository_id).await {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        eprintln!("repository {repository_id}: {error}");
                        break;
                    }
                }
            }
        }
    }

    async fn run_next(&self, repository_id: i64) -> Result<bool> {
        if let Some(vm_name) =
            self.db(|connection| store::outstanding_vm(connection, repository_id))?
        {
            eprintln!(
                "repository {repository_id} retains VM {vm_name}; reconcile it before launching another task"
            );
            return Ok(false);
        }
        let Some(task) = self.db(|connection| store::pending_task(connection, repository_id))?
        else {
            return Ok(false);
        };
        let repository = self.db(|connection| store::get_repository(connection, repository_id))?;
        let Some(config) =
            self.db(|connection| store::repository_config(connection, repository_id))?
        else {
            eprintln!(
                "repository {repository_id} has no sandbox/check configuration; task {} waits",
                task.id
            );
            return Ok(false);
        };
        let path = Path::new(&repository.common_dir);
        if !git::commit_exists(path, &task.base_sha).await? {
            let message = format!(
                "base_sha {} does not exist in {}; admit work against a commit that exists",
                task.base_sha, repository.common_dir
            );
            self.db(|connection| store::fail_task(connection, task.id, &message))?;
            eprintln!("task {}: {message}", task.id);
            return Ok(true);
        }
        let identity = match git::identity(path).await {
            Ok(identity) => identity,
            Err(error) => {
                eprintln!("task {} waits: {error}", task.id);
                return Ok(false);
            }
        };
        if let Err(error) = self.inner.msb.doctor().await {
            eprintln!("task {} waits: {error}", task.id);
            return Ok(false);
        }
        let Some(activation) =
            self.db_mut(|connection| store::start_activation(connection, task.id, &config))?
        else {
            return Ok(true);
        };
        self.execute(&task, path, &config, activation, &identity)
            .await;
        Ok(true)
    }

    async fn execute(
        &self,
        task: &Task,
        repository: &Path,
        config: &SandboxConfig,
        activation: Activation,
        identity: &Identity,
    ) {
        let token = self.inner.shutdown.child_token();
        if let Ok(mut active) = self.inner.active.lock() {
            active.insert(activation.id, token.clone());
        }
        let cancelled = self
            .db(|connection| store::get_task(connection, task.id))
            .map(|current| current.status == CANCELLED)
            .unwrap_or(true);
        if cancelled {
            token.cancel();
        }
        let outcome = self
            .activation(task, repository, config, &activation, identity, &token)
            .await;
        let (status, checks, error) = match outcome {
            Ok(completion) => (completion.status, completion.checks, completion.error),
            Err(error) => {
                let status = if token.is_cancelled() {
                    self.cancelled_status(task.id)
                } else if self.vm_retained(activation.id) {
                    INTERRUPTED
                } else {
                    FAILED
                };
                (status, Vec::new(), Some(error.to_string()))
            }
        };
        if let Err(error) = self.db_mut(|connection| {
            store::finish_activation(
                connection,
                activation.id,
                task.id,
                status,
                &checks,
                error.as_deref(),
            )
        }) {
            eprintln!(
                "activation {} could not record its result: {error}",
                activation.id
            );
        }
        if let Ok(mut active) = self.inner.active.lock() {
            active.remove(&activation.id);
        }
    }

    async fn activation(
        &self,
        task: &Task,
        repository: &Path,
        config: &SandboxConfig,
        activation: &Activation,
        identity: &Identity,
        token: &CancellationToken,
    ) -> Result<Completion> {
        let implementer = self.exchange("implementer-")?;
        write_brief(&implementer.path().join("brief.md"), task)?;
        git::bundle_commit(
            repository,
            &task.base_sha,
            &implementer.path().join("seed.bundle"),
        )
        .await?;
        let script = sandbox::implementer_script(&task.base_sha, task.id);
        let bundle = implementer.path().join("candidate.bundle");
        let copy_target = bundle.clone();
        let environment = [
            ("GIT_AUTHOR_NAME".to_owned(), identity.name.clone()),
            ("GIT_AUTHOR_EMAIL".to_owned(), identity.email.clone()),
            ("GIT_COMMITTER_NAME".to_owned(), identity.name.clone()),
            ("GIT_COMMITTER_EMAIL".to_owned(), identity.email.clone()),
        ];
        self.phase(
            PhaseRequest {
                activation_id: activation.id,
                role: "implementer",
                config,
                exchange: implementer.path(),
                isolated: false,
                environment: &environment,
                token,
            },
            |vm_name| async move {
                let output = self.inner.msb.exec(&vm_name, "/", &script, token).await?;
                if !output.status.success() {
                    return Err(Error::invalid(format!(
                        "implementer exited {}: {}",
                        output
                            .status
                            .code()
                            .map_or_else(|| "by signal".to_owned(), |code| code.to_string()),
                        sandbox::result("implementer", "opencode", &output).output
                    )));
                }
                self.inner
                    .msb
                    .copy_from(&vm_name, sandbox::CANDIDATE_BUNDLE, &copy_target, token)
                    .await
            },
        )
        .await?;

        if token.is_cancelled() {
            return Err(cancelled());
        }
        let candidate =
            git::import_candidate(repository, &bundle, &task.base_sha, activation.id).await?;
        self.db(|connection| store::mark_checking(connection, activation.id, &candidate))?;
        drop(implementer);

        let verification = self.exchange("verification-")?;
        let reference = git::activation_ref(activation.id);
        git::bundle_commit(
            repository,
            &reference,
            &verification.path().join("seed.bundle"),
        )
        .await?;
        let setup = sandbox::verifier_setup_script();
        let mut commands = vec![("project".to_owned(), config.project_check.clone())];
        commands.extend(
            config
                .acceptance_checks
                .iter()
                .enumerate()
                .map(|(index, command)| (format!("acceptance[{}]", index + 1), command.clone())),
        );
        let checks = self
            .phase(
                PhaseRequest {
                    activation_id: activation.id,
                    role: "verifier",
                    config,
                    exchange: verification.path(),
                    isolated: true,
                    environment: &[],
                    token,
                },
                |vm_name| async move {
                    let output = self.inner.msb.exec(&vm_name, "/", &setup, token).await?;
                    if !output.status.success() {
                        return Err(Error::invalid(format!(
                            "verification setup failed: {}",
                            sandbox::result("setup", &setup, &output).output
                        )));
                    }
                    let mut checks = Vec::new();
                    for (name, command) in commands {
                        if token.is_cancelled() {
                            return Err(cancelled());
                        }
                        let output = self
                            .inner
                            .msb
                            .exec(&vm_name, sandbox::WORK_REPO, &command, token)
                            .await?;
                        checks.push(sandbox::result(&name, &command, &output));
                    }
                    Ok(checks)
                },
            )
            .await?;

        if token.is_cancelled() {
            return Err(cancelled());
        }
        let status = if checks.iter().all(|check| check.passed) {
            CHECKED
        } else {
            FAILED
        };
        Ok(Completion {
            status,
            checks,
            error: None,
        })
    }

    /// Create one VM, run its body, and remove that exact VM before returning.
    /// Cleanup failure leaves `vm_name` durable so no later task can launch.
    async fn phase<T, F, Fut>(&self, request: PhaseRequest<'_>, body: F) -> Result<T>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let vm_name =
            sandbox::phase_name(&self.inner.state_hash, request.activation_id, request.role);
        self.db(|connection| store::set_vm(connection, request.activation_id, &vm_name))?;
        let result = async {
            if request.token.is_cancelled() {
                return Err(cancelled());
            }
            self.inner
                .msb
                .create(
                    &vm_name,
                    request.config,
                    request.exchange,
                    request.isolated,
                    request.environment,
                    request.token,
                )
                .await?;
            body(vm_name.clone()).await
        }
        .await;
        match self.inner.msb.remove(&vm_name).await {
            Ok(()) => {
                self.db(|connection| store::clear_vm(connection, request.activation_id))?;
                result
            }
            Err(error) => Err(Error::internal(format!(
                "cannot remove sandbox {vm_name}; it remains recorded for reconciliation: {error}"
            ))),
        }
    }

    fn exchange(&self, prefix: &str) -> Result<TempDir> {
        let root = self.inner.state_dir.join("activations");
        fs::create_dir_all(&root)?;
        tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(&root)
            .map_err(Error::from)
    }

    fn vm_retained(&self, activation_id: i64) -> bool {
        self.db(|connection| store::activation(connection, activation_id))
            .map(|activation| activation.vm_name.is_some())
            .unwrap_or(true)
    }

    fn cancelled_status(&self, task_id: i64) -> &'static str {
        match self.db(|connection| store::get_task(connection, task_id)) {
            Ok(task) if task.status == CANCELLED => CANCELLED,
            _ => INTERRUPTED,
        }
    }
}

struct PhaseRequest<'a> {
    activation_id: i64,
    role: &'a str,
    config: &'a SandboxConfig,
    exchange: &'a Path,
    isolated: bool,
    environment: &'a [(String, String)],
    token: &'a CancellationToken,
}

struct Completion {
    status: &'static str,
    checks: Vec<store::CheckResult>,
    error: Option<String>,
}

fn cancelled() -> Error {
    Error::internal("activation cancelled")
}

fn write_brief(path: &Path, task: &Task) -> Result<()> {
    let mut brief = format!(
        "# Usine task {}\n\nBase commit: `{}`\n\n## Acceptance\n\n",
        task.id, task.base_sha
    );
    if task.acceptance.is_empty() {
        brief.push_str("- No acceptance items were supplied.\n");
    } else {
        for item in &task.acceptance {
            brief.push_str(&format!("- {item}\n"));
        }
    }
    brief.push_str(
        "\nImplement the task in the current Git repository. Commit all changes with a \
         descriptive message. Do not push, and do not modify the read-only `/exchange` mount.\n",
    );
    fs::write(path, brief)?;
    Ok(())
}
