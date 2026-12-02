use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::extract::{Path as RoutePath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use fs2::FileExt;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use tokio::net::{UnixListener, UnixSocket};
use tokio::signal::unix::{SignalKind, signal};

use crate::campaign;
use crate::codejob::{Engine, RunOutcome};
use crate::coordinator::Coordinator;
use crate::delivery::TaskObservation;
use crate::error::{Error, Result};
use crate::git;
use crate::sandbox;
use crate::store::{
    self, AcceptanceCheck, Campaign, CampaignVerdict, CodeJob, DeliveryJobKind, DeliverySettings,
    NewTask, Repository, RepositoryConfiguration, RepositoryUpdate, Task, TaskAuthorization,
    TaskDecision,
};

pub const LOCK_FILE: &str = "usine.lock";
pub const SOCKET_FILE: &str = "usine.sock";

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonMode {
    /// Dispatch work and observe GitHub automatically.
    Auto,
    /// Run Tasks on request and disable background GitHub observation.
    Manual,
}

/// Run the daemon until `SIGINT` or `SIGTERM` requests a clean shutdown.
pub async fn run(
    state_dir: PathBuf,
    max_concurrent_code_jobs: usize,
    mode: DaemonMode,
) -> Result<()> {
    prepare_state_directory(&state_dir)?;
    let state_dir = fs::canonicalize(&state_dir).map_err(|error| {
        Error::internal(format!(
            "cannot resolve state directory {}: {error}",
            state_dir.display()
        ))
    })?;
    let _lock = acquire_lock(&state_dir)?;

    let connection = Arc::new(Mutex::new(store::open(&state_dir)?));
    let engine = Arc::new(Engine::new(
        state_dir.clone(),
        connection,
        sandbox::executable(),
    )?);
    let coordinator = Arc::new(Coordinator::with_max_concurrent_code_jobs(
        Arc::clone(&engine),
        max_concurrent_code_jobs,
    ));
    let automatic = mode == DaemonMode::Auto;
    coordinator.recover(automatic).await?;
    if automatic {
        coordinator.start();
    }
    let socket_path = state_dir.join(SOCKET_FILE);
    remove_stale_socket(&socket_path)?;

    let socket = UnixSocket::new_stream()
        .map_err(|error| Error::internal(format!("cannot create socket: {error}")))?;
    socket.bind(&socket_path).map_err(|error| {
        Error::internal(format!(
            "cannot bind socket {}: {error}",
            socket_path.display()
        ))
    })?;
    let socket_guard = SocketFile::remove_on_drop(&socket_path);
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)).map_err(|error| {
        Error::internal(format!(
            "cannot restrict socket {}: {error}",
            socket_path.display()
        ))
    })?;
    let listener = socket.listen(128).map_err(|error| {
        Error::internal(format!(
            "cannot listen on socket {}: {error}",
            socket_path.display()
        ))
    })?;

    let result = serve(
        listener,
        router(AppState {
            engine,
            coordinator: Arc::clone(&coordinator),
            state_dir: state_dir.clone(),
            mode,
        }),
        coordinator,
    )
    .await;
    drop(socket_guard);
    result
}

fn prepare_state_directory(state_dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_dir)
        .map_err(|error| {
            Error::internal(format!(
                "cannot create state directory {}: {error}",
                state_dir.display()
            ))
        })?;
    let metadata = fs::metadata(state_dir).map_err(|error| {
        Error::internal(format!(
            "cannot inspect state directory {}: {error}",
            state_dir.display()
        ))
    })?;
    if !metadata.is_dir() {
        return Err(Error::invalid(format!(
            "{} is not a state directory",
            state_dir.display()
        )));
    }
    Ok(())
}

/// Take the process-wide state-directory lock before touching any other file.
fn acquire_lock(state_dir: &Path) -> Result<fs::File> {
    let lock_path = state_dir.join(LOCK_FILE);
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|error| {
            Error::internal(format!("cannot open lock {}: {error}", lock_path.display()))
        })?;

    FileExt::try_lock_exclusive(&lock).map_err(|error| {
        if error.kind() == io::ErrorKind::WouldBlock {
            Error::conflict(format!(
                "another usine daemon is already running for {}",
                state_dir.display()
            ))
        } else {
            Error::internal(format!("cannot lock {}: {error}", lock_path.display()))
        }
    })?;

    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600)).map_err(|error| {
        Error::internal(format!(
            "cannot restrict lock {}: {error}",
            lock_path.display()
        ))
    })?;
    Ok(lock)
}

/// Remove a socket left behind by a dead daemon without deleting other files.
fn remove_stale_socket(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            fs::remove_file(path).map_err(|error| {
                Error::internal(format!(
                    "cannot remove stale socket {}: {error}",
                    path.display()
                ))
            })
        }
        Ok(_) => Err(Error::conflict(format!(
            "{} exists and is not a socket",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::internal(format!(
            "cannot inspect socket {}: {error}",
            path.display()
        ))),
    }
}

struct SocketFile {
    path: PathBuf,
}

impl SocketFile {
    fn remove_on_drop(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
        }
    }
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Clone)]
struct AppState {
    engine: Arc<Engine>,
    coordinator: Arc<Coordinator>,
    state_dir: PathBuf,
    mode: DaemonMode,
}

impl AppState {
    fn with<T>(&self, operation: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        self.engine.with(operation)
    }
}

fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/repositories",
            get(list_repositories).post(register_repository),
        )
        .route(
            "/repositories/{id}",
            get(get_repository)
                .post(update_repository)
                .patch(update_repository),
        )
        .route(
            "/repositories/{id}/configuration",
            post(set_repository_configuration),
        )
        .route("/repositories/{id}/cleanup", post(cleanup_repository))
        .route(
            "/repositories/{id}/delivery",
            get(get_delivery_settings).post(update_delivery_settings),
        )
        .route("/status", get(get_status))
        .route("/tasks", get(list_tasks).post(admit_task))
        .route("/tasks/{id}", get(get_task))
        .route("/tasks/{id}/cancel", post(cancel_task))
        .route("/tasks/{id}/run", post(run_task))
        .route("/tasks/{id}/decide", post(decide_task))
        .route("/tasks/{id}/publish", post(publish_task))
        .route("/tasks/{id}/observe", post(observe_task))
        .route("/tasks/{id}/merge", post(merge_task))
        .route("/tasks/{id}/job", get(get_task_code_job))
        .route("/jobs/{id}", get(get_code_job))
        .route("/campaigns", get(list_campaigns).post(publish_campaign))
        .route("/campaigns/{id}", get(get_campaign))
        .route("/campaigns/{id}/checkpoint", post(checkpoint_campaign))
        .route("/campaigns/{id}/assess", post(assess_campaign))
        .route("/campaigns/{id}/proposals", post(propose_campaign))
        .route("/campaigns/{id}/abandon", post(abandon_campaign))
        .with_state(state)
}

#[cfg(test)]
pub(crate) fn manual_test_router(
    engine: Arc<Engine>,
    coordinator: Arc<Coordinator>,
    state_dir: PathBuf,
) -> Router {
    router(AppState {
        engine,
        coordinator,
        state_dir,
        mode: DaemonMode::Manual,
    })
}

#[derive(Debug, Serialize)]
struct DaemonStatus {
    running: bool,
    version: &'static str,
    pid: u32,
    state_dir: String,
    mode: DaemonMode,
}

async fn get_status(
    State(state): State<AppState>,
) -> std::result::Result<Json<DaemonStatus>, Error> {
    Ok(Json(DaemonStatus {
        running: true,
        version: env!("CARGO_PKG_VERSION"),
        pid: std::process::id(),
        state_dir: state.state_dir.display().to_string(),
        mode: state.mode,
    }))
}

#[derive(Deserialize)]
struct RegisterRepository {
    path: String,
}

async fn register_repository(
    State(state): State<AppState>,
    Json(input): Json<RegisterRepository>,
) -> std::result::Result<Json<Repository>, Error> {
    let common_dir = git::common_dir(Path::new(&input.path)).await?;
    Ok(Json(state.with(|connection| {
        store::register_repository(connection, &common_dir)
    })?))
}

async fn list_repositories(
    State(state): State<AppState>,
) -> std::result::Result<Json<Vec<Repository>>, Error> {
    Ok(Json(
        state.with(|connection| store::list_repositories(connection))?,
    ))
}

async fn get_repository(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
) -> std::result::Result<Json<Repository>, Error> {
    Ok(Json(state.with(|connection| {
        store::get_repository(connection, id)
    })?))
}

async fn update_repository(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
    Json(update): Json<RepositoryUpdate>,
) -> std::result::Result<Json<Repository>, Error> {
    let repository = state.with(|connection| store::update_repository(connection, id, &update))?;
    state.coordinator.wake();
    Ok(Json(repository))
}

async fn set_repository_configuration(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
    Json(configuration): Json<RepositoryConfiguration>,
) -> std::result::Result<Json<RepositoryConfiguration>, Error> {
    let configuration = state
        .with(|connection| store::set_repository_configuration(connection, id, &configuration))?;
    state.coordinator.wake();
    Ok(Json(configuration))
}

async fn cleanup_repository(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
) -> std::result::Result<Json<Vec<CodeJob>>, Error> {
    let jobs = state.engine.retry_pending_cleanup(id).await?;
    state.coordinator.wake();
    Ok(Json(jobs))
}

async fn get_delivery_settings(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
) -> std::result::Result<Json<Option<DeliverySettings>>, Error> {
    Ok(Json(state.with(|connection| {
        store::get_delivery_settings(connection, id)
    })?))
}

async fn update_delivery_settings(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
    Json(update): Json<RepositoryUpdate>,
) -> std::result::Result<Json<Option<DeliverySettings>>, Error> {
    let settings = state.with(|connection| {
        store::update_repository(connection, id, &update)?;
        store::get_delivery_settings(connection, id)
    })?;
    state.coordinator.wake();
    Ok(Json(settings))
}

#[derive(Deserialize)]
struct AdmitTask {
    repository_id: i64,
    #[serde(default)]
    base_sha: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    acceptance: Vec<String>,
    #[serde(default)]
    acceptance_checks: Vec<AcceptanceCheck>,
    #[serde(default)]
    authorization: TaskAuthorization,
}

async fn admit_task(
    State(state): State<AppState>,
    Json(input): Json<AdmitTask>,
) -> std::result::Result<Json<Task>, Error> {
    let base_sha = match input.base_sha {
        Some(base_sha) => base_sha,
        None => {
            crate::remote::resolve_target(
                &state.engine,
                input.repository_id,
                "task base_sha",
                &state.coordinator.shutdown_token(),
            )
            .await?
        }
    };
    let task = state.with(|connection| {
        store::admit_task_with(
            connection,
            &NewTask {
                repository_id: input.repository_id,
                base_sha,
                title: input.title,
                instructions: input.instructions,
                acceptance: input.acceptance,
                acceptance_checks: input.acceptance_checks,
                authorization: input.authorization,
            },
        )
    })?;
    state.coordinator.wake();
    Ok(Json(task))
}

async fn list_tasks(State(state): State<AppState>) -> std::result::Result<Json<Vec<Task>>, Error> {
    Ok(Json(
        state.with(|connection| store::list_tasks(connection))?,
    ))
}

async fn get_task(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
) -> std::result::Result<Json<Task>, Error> {
    Ok(Json(
        state.with(|connection| store::get_task(connection, id))?,
    ))
}

async fn cancel_task(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
) -> std::result::Result<Json<Task>, Error> {
    Ok(Json(state.coordinator.cancel_task(id).await?))
}

#[derive(Deserialize)]
struct DecideTask {
    sha: String,
    review_id: Option<i64>,
    #[serde(default)]
    failed_run_ids: Vec<i64>,
    decision: TaskDecision,
}

async fn decide_task(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
    Json(input): Json<DecideTask>,
) -> std::result::Result<Json<Task>, Error> {
    let task = state.with(|connection| match input.review_id {
        Some(review_id) if review_id > 0 => {
            if !input.failed_run_ids.is_empty() {
                return Err(Error::invalid(
                    "a decision cannot bind both a review and failed check runs",
                ));
            }
            if input.decision == TaskDecision::Adopt {
                return Err(Error::invalid(
                    "an adopt decision belongs to an external head, not a review",
                ));
            }
            store::record_review_decision(
                connection,
                id,
                &input.sha,
                review_id,
                input.decision,
                state.mode == DaemonMode::Auto,
            )
        }
        _ if !input.failed_run_ids.is_empty() => {
            if input.decision == TaskDecision::Adopt {
                return Err(Error::invalid(
                    "an adopt decision cannot bind failed check runs",
                ));
            }
            store::record_check_failure_decision(
                connection,
                id,
                &input.sha,
                &input.failed_run_ids,
                input.decision,
            )
        }
        _ if input.decision == TaskDecision::Adopt => {
            store::record_head_adoption_decision(connection, id, &input.sha, input.decision)
        }
        _ => Err(Error::invalid(
            "a decision requires --review-id, --failed-run-id, or --decision adopt",
        )),
    })?;
    state.coordinator.wake();
    Ok(Json(task))
}

async fn run_task(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
    input: Option<Json<store::ManualRun>>,
) -> std::result::Result<Json<RunOutcome>, Error> {
    let manual_run = input.map(|Json(input)| input);
    if manual_run.is_some() && state.mode != DaemonMode::Manual {
        return Err(Error::conflict(
            "task follow-up runs require a manual daemon",
        ));
    }
    let handle = state.coordinator.spawn_run_task(id, manual_run);
    match handle.await {
        Ok(result) => Ok(Json(result?)),
        Err(error) => Err(Error::internal(format!("code job task failed: {error}"))),
    }
}

#[derive(Deserialize)]
struct DeliverTask {
    sha: Option<String>,
}

#[derive(Deserialize)]
struct ObserveTask {
    #[serde(default)]
    wait_seconds: u64,
}

async fn observe_task(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
    input: Option<Json<ObserveTask>>,
) -> Result<Json<TaskObservation>> {
    if state.mode != DaemonMode::Manual {
        return Err(Error::conflict(
            "explicit task observation requires a manual daemon",
        ));
    }
    let wait_seconds = input.map_or(0, |Json(input)| input.wait_seconds);
    Ok(Json(
        state.coordinator.observe_task(id, wait_seconds).await?,
    ))
}

async fn publish_task(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
    input: Option<Json<DeliverTask>>,
) -> Result<Json<Task>> {
    deliver_task(state, id, input, DeliveryJobKind::Publish).await
}

async fn merge_task(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
    input: Option<Json<DeliverTask>>,
) -> Result<Json<Task>> {
    deliver_task(state, id, input, DeliveryJobKind::Merge).await
}

async fn deliver_task(
    state: AppState,
    id: i64,
    input: Option<Json<DeliverTask>>,
    kind: DeliveryJobKind,
) -> Result<Json<Task>> {
    if state.mode != DaemonMode::Manual {
        return Err(Error::conflict(
            "explicit task delivery requires a manual daemon",
        ));
    }
    let sha = input.and_then(|Json(input)| input.sha);
    Ok(Json(state.coordinator.deliver_task(id, sha, kind).await?))
}

async fn get_code_job(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
) -> std::result::Result<Json<CodeJob>, Error> {
    Ok(Json(
        state.with(|connection| store::get_code_job(connection, id))?,
    ))
}

/// Return the most recent CodeJob recorded for a Task, so an operator who lost
/// the `task run` response can still reach its durable evidence.
async fn get_task_code_job(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
) -> std::result::Result<Json<CodeJob>, Error> {
    Ok(Json(state.with(|connection| {
        store::latest_code_job_for_task(connection, id)?
            .ok_or_else(|| Error::not_found(format!("task {id} has no CodeJob")))
    })?))
}

async fn publish_campaign(
    State(state): State<AppState>,
    Json(input): Json<campaign::PublicationRequest>,
) -> std::result::Result<Json<Campaign>, Error> {
    let shutdown = state.coordinator.shutdown_token();
    let campaign = campaign::publish(&state.engine, input, &shutdown).await?;
    state.coordinator.wake();
    Ok(Json(campaign))
}

async fn list_campaigns(
    State(state): State<AppState>,
) -> std::result::Result<Json<Vec<Campaign>>, Error> {
    Ok(Json(
        state.with(|connection| store::list_campaigns(connection))?,
    ))
}

async fn get_campaign(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
) -> std::result::Result<Json<Campaign>, Error> {
    Ok(Json(
        state.with(|connection| store::get_campaign(connection, id))?,
    ))
}

async fn checkpoint_campaign(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
) -> std::result::Result<Json<Campaign>, Error> {
    let campaign = campaign::checkpoint(&state.engine, id)?;
    state.coordinator.wake();
    Ok(Json(campaign))
}

#[derive(Deserialize)]
struct AssessCampaign {
    #[serde(default)]
    trigger: Option<String>,
    verdict: CampaignVerdict,
    #[serde(default)]
    summary: String,
}

async fn assess_campaign(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
    Json(input): Json<AssessCampaign>,
) -> std::result::Result<Json<Campaign>, Error> {
    if input.verdict == CampaignVerdict::Satisfied {
        state.coordinator.refresh_campaign(id).await?;
    }
    let campaign = campaign::assess(
        &state.engine,
        id,
        input.trigger.as_deref(),
        input.verdict,
        &input.summary,
    )?;
    state.coordinator.wake();
    Ok(Json(campaign))
}

async fn propose_campaign(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
    Json(input): Json<serde_json::Value>,
) -> std::result::Result<Json<Campaign>, Error> {
    let proposals = match input {
        serde_json::Value::Array(proposals) => serde_json::from_value::<
            Vec<campaign::ProposalRequest>,
        >(serde_json::Value::Array(proposals))?,
        serde_json::Value::Object(mut object) => {
            let proposals = object.remove("proposals").unwrap_or_default();
            serde_json::from_value::<Vec<campaign::ProposalRequest>>(proposals)?
        }
        _ => {
            return Err(Error::invalid(
                "corrective proposals must be a JSON array or an object with `proposals`",
            ));
        }
    };
    let shutdown = state.coordinator.shutdown_token();
    let campaign = campaign::propose(&state.engine, id, proposals, &shutdown).await?;
    state.coordinator.wake();
    Ok(Json(campaign))
}

async fn abandon_campaign(
    State(state): State<AppState>,
    RoutePath(id): RoutePath<i64>,
) -> std::result::Result<Json<Campaign>, Error> {
    Ok(Json(state.coordinator.abandon_campaign(id).await?))
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) | Self::Busy(_) => StatusCode::CONFLICT,
            Self::Ambiguous(_) | Self::Unavailable(_) | Self::Transient(_) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::Internal(_) | Self::Io(_) | Self::Database(_) | Self::Json(_) | Self::Http(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        let body = Json(serde_json::json!({
            "error": {
                "code": self.code(),
                "message": self.to_string(),
            }
        }));
        (status, body).into_response()
    }
}

async fn serve(
    listener: UnixListener,
    router: Router,
    coordinator: Arc<Coordinator>,
) -> Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())
        .map_err(|error| Error::internal(format!("cannot listen for SIGINT: {error}")))?;
    let mut terminate = signal(SignalKind::terminate())
        .map_err(|error| Error::internal(format!("cannot listen for SIGTERM: {error}")))?;
    let shutdown = async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
        coordinator.shutdown().await;
    };

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|error| Error::internal(format!("daemon server failed: {error}")))
}
