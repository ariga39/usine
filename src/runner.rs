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
    self, Activation, CANCELLED, CHECKED, FAILED, INTERRUPTED, Repository, SandboxConfig, Task,
};

#[derive(Clone)]
pub struct AppState {
    connection: Arc<Mutex<Connection>>,
    msb: Msb,
    state_dir: Arc<PathBuf>,
    state_hash: Arc<String>,
    runners: Arc<Mutex<HashMap<i64, mpsc::UnboundedSender<()>>>>,
    active: Arc<Mutex<HashMap<i64, CancellationToken>>>,
    shutdown: CancellationToken,
    handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl AppState {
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
        let state_hash = digest[..12].to_owned();
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            msb,
            state_dir: Arc::new(state_dir),
            state_hash: Arc::new(state_hash),
            runners: Arc::new(Mutex::new(HashMap::new())),
            active: Arc::new(Mutex::new(HashMap::new())),
            shutdown: CancellationToken::new(),
            handles: Arc::new(Mutex::new(Vec::new())),
        })
    }

    pub fn db<T>(&self, operation: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| Error::internal("database lock is poisoned"))?;
        operation(&connection)
    }

    pub fn db_mut<T>(&self, operation: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut connection = self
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
            self.msb.remove(&vm_name).await?;
            self.db(|connection| store::clear_vm(connection, activation_id))?;
        }
        for repository_id in self.db(store::pending_repository_ids)? {
            self.wake(repository_id)?;
        }
        Ok(())
    }

    /// Stop runners, terminate their VMs, and wait for cleanup.
    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        let handles = self
            .handles
            .lock()
            .map(|mut handles| std::mem::take(&mut *handles))
            .unwrap_or_default();
        for handle in handles {
            let _ = handle.await;
        }
    }

    pub fn wake(&self, repository_id: i64) -> Result<()> {
        self.ensure_runner(repository_id)?;
        if let Some(sender) = self
            .runners
            .lock()
            .map_err(|_| Error::internal("runner lock is poisoned"))?
            .get(&repository_id)
        {
            let _ = sender.send(());
        }
        Ok(())
    }

    pub fn cancel(&self, task_id: i64) -> Result<()> {
        let activation = self.db(|connection| store::active_activation(connection, task_id))?;
        if let Some(activation) = activation {
            if let Some(token) = self
                .active
                .lock()
                .map_err(|_| Error::internal("activation lock is poisoned"))?
                .get(&activation.id)
            {
                token.cancel();
            }
        }
        Ok(())
    }

    fn ensure_runner(&self, repository_id: i64) -> Result<()> {
        let mut runners = self
            .runners
            .lock()
            .map_err(|_| Error::internal("runner lock is poisoned"))?;
        if runners.contains_key(&repository_id) {
            return Ok(());
        }
        let (sender, receiver) = mpsc::unbounded_channel();
        runners.insert(repository_id, sender);
        drop(runners);

        let state = self.clone();
        let handle = tokio::spawn(async move {
            state.repository_loop(repository_id, receiver).await;
        });
        self.handles
            .lock()
            .map_err(|_| Error::internal("runner handle lock is poisoned"))?
            .push(handle);
        Ok(())
    }

    async fn repository_loop(&self, repository_id: i64, mut wakeups: mpsc::UnboundedReceiver<()>) {
        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => break,
                wakeup = wakeups.recv() => {
                    if wakeup.is_none() {
                        break;
                    }
                }
            }
            loop {
                if self.shutdown.is_cancelled() {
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
                "repository {repository_id} has recorded VM {vm_name} awaiting reconciliation"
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
        git::ensure_commit(path, &task.base_sha)?;
        let identity = git::identity(path)?;
        if let Err(error) = self.msb.doctor().await {
            eprintln!("{error}; task {} waits", task.id);
            return Ok(false);
        }
        let Some(activation) =
            self.db_mut(|connection| store::start_activation(connection, task.id, &config))?
        else {
            return Ok(true);
        };
        self.execute(&task, &repository, &config, activation, &identity)
            .await;
        Ok(true)
    }

    async fn execute(
        &self,
        task: &Task,
        repository: &Repository,
        config: &SandboxConfig,
        activation: Activation,
        identity: &Identity,
    ) {
        let token = self.shutdown.child_token();
        if let Ok(mut active) = self.active.lock() {
            active.insert(activation.id, token.clone());
        }
        let cancelled = match self.db(|connection| store::get_task(connection, task.id)) {
            Ok(current) => current.status == CANCELLED,
            Err(error) => {
                eprintln!(
                    "cannot recheck task {} after registration: {error}",
                    task.id
                );
                true
            }
        };
        if cancelled {
            token.cancel();
        }
        let completion = match self
            .activation(task, repository, config, &activation, identity, &token)
            .await
        {
            Ok(completion) => completion,
            Err(error) => self.failure(task, error),
        };
        if let Err(error) = self
            .finish(
                activation.id,
                task.id,
                completion.status,
                &completion.checks,
                completion.error.as_deref(),
            )
            .await
        {
            eprintln!(
                "activation {} could not record its result: {error}",
                activation.id
            );
        }
        if let Ok(mut active) = self.active.lock() {
            active.remove(&activation.id);
        }
    }

    async fn activation(
        &self,
        task: &Task,
        repository: &Repository,
        config: &SandboxConfig,
        activation: &Activation,
        identity: &Identity,
        token: &CancellationToken,
    ) -> Result<Completion> {
        let path = Path::new(&repository.common_dir);
        let implementer = self.exchange("implementer-")?;
        write_brief(&implementer.path().join("brief.md"), task)?;
        let seed_reference = git::seed_bundle(
            path,
            &task.base_sha,
            &implementer.path().join("seed.bundle"),
        )?;
        let script = sandbox::implementer_script(&task.base_sha, task.id, &seed_reference);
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
                let output = self.msb.exec(&vm_name, "/", &script, token).await?;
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
                self.msb
                    .copy_from(&vm_name, sandbox::CANDIDATE_BUNDLE, &copy_target, token)
                    .await
            },
        )
        .await?;

        if token.is_cancelled() {
            return Err(Error::cancelled("activation cancelled"));
        }
        let candidate_sha = git::import_candidate(path, &bundle, &task.base_sha, activation.id)?;
        self.db(|connection| store::mark_checking(connection, activation.id, &candidate_sha))?;
        drop(implementer);

        let verification = self.exchange("verification-")?;
        let reference = git::activation_ref(activation.id);
        git::ref_bundle(path, &reference, &verification.path().join("seed.bundle"))?;
        let setup = sandbox::verifier_setup_script(&reference);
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
                    let output = self.msb.exec(&vm_name, "/", &setup, token).await?;
                    if !output.status.success() {
                        return Err(Error::invalid(format!(
                            "verification setup failed: {}",
                            sandbox::result("setup", &setup, &output).output
                        )));
                    }
                    let mut checks = Vec::new();
                    for (name, command) in commands {
                        if token.is_cancelled() {
                            return Err(Error::cancelled("activation cancelled"));
                        }
                        let output = self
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
            return Err(Error::cancelled("activation cancelled"));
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
    /// Cleanup failure wins over the body result and leaves `vm_name` durable.
    async fn phase<T, F, Fut>(&self, request: PhaseRequest<'_>, body: F) -> Result<T>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let vm_name = sandbox::phase_name(&self.state_hash, request.activation_id, request.role);
        self.db(|connection| store::set_vm(connection, request.activation_id, &vm_name))?;
        let result = async {
            self.msb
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
        match self.msb.remove(&vm_name).await {
            Ok(()) => {
                self.db(|connection| store::clear_vm(connection, request.activation_id))?;
                result
            }
            Err(error) => Err(Error::Cleanup(error.to_string())),
        }
    }

    fn exchange(&self, prefix: &str) -> Result<TempDir> {
        let root = self.state_dir.join("activations");
        fs::create_dir_all(&root)?;
        tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(&root)
            .map_err(Error::from)
    }

    fn failure(&self, task: &Task, error: Error) -> Completion {
        match error {
            Error::Cancelled(_) => Completion {
                status: self.cancelled_status(task.id),
                checks: Vec::new(),
                error: None,
            },
            Error::Cleanup(message) => Completion {
                status: INTERRUPTED,
                checks: Vec::new(),
                error: Some(message),
            },
            error => Completion {
                status: FAILED,
                checks: Vec::new(),
                error: Some(error.to_string()),
            },
        }
    }

    fn cancelled_status(&self, task_id: i64) -> &'static str {
        match self.db(|connection| store::get_task(connection, task_id)) {
            Ok(task) if task.status == CANCELLED => CANCELLED,
            _ => INTERRUPTED,
        }
    }

    async fn finish(
        &self,
        activation_id: i64,
        task_id: i64,
        status: &str,
        checks: &[store::CheckResult],
        error: Option<&str>,
    ) -> Result<()> {
        self.db_mut(|connection| {
            store::finish_activation(connection, activation_id, task_id, status, checks, error)
        })?;
        Ok(())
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
