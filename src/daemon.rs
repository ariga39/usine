//! The single durable daemon: state-directory lock, Unix socket, and HTTP API.

use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};

use axum::extract::{Path as RoutePath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use fs2::FileExt;
use serde::Deserialize;
use tokio::net::{UnixListener, UnixSocket};
use tokio::signal::unix::{SignalKind, signal};

use crate::error::{Error, Result};
use crate::git;
use crate::runner::Scheduler;
use crate::sandbox::Msb;
use crate::store::{self, Repository, SandboxConfig, Task};

pub const LOCK_FILE: &str = "usine.lock";
pub const SOCKET_FILE: &str = "usine.sock";

/// Run the daemon until `SIGINT` or `SIGTERM` requests shutdown.
pub async fn run(state_dir: PathBuf) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&state_dir)
        .map_err(|error| {
            Error::internal(format!(
                "cannot create state directory {}: {error}",
                state_dir.display()
            ))
        })?;

    let lock_path = state_dir.join(LOCK_FILE);
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|error| {
            Error::internal(format!("cannot open lock {}: {error}", lock_path.display()))
        })?;
    lock.try_lock_exclusive().map_err(|error| {
        if error.kind() == io::ErrorKind::WouldBlock {
            Error::conflict(format!(
                "another usine daemon is already running for {}",
                state_dir.display()
            ))
        } else {
            Error::internal(format!("cannot lock {}: {error}", lock_path.display()))
        }
    })?;

    let connection = store::open(&state_dir)?;
    let scheduler = Scheduler::new(connection, state_dir.clone(), Msb::from_environment())?;
    scheduler.recover().await?;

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
    if let Err(error) = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(&socket_path);
        return Err(Error::internal(format!(
            "cannot restrict socket {}: {error}",
            socket_path.display()
        )));
    }
    let listener = socket.listen(1024).map_err(|error| {
        Error::internal(format!(
            "cannot listen on socket {}: {error}",
            socket_path.display()
        ))
    })?;

    let result = serve(listener, router(scheduler.clone())).await;
    scheduler.shutdown().await;
    let _ = fs::remove_file(&socket_path);
    drop(lock);
    result
}

fn router(scheduler: Scheduler) -> Router {
    Router::new()
        .route("/repositories", post(register_repository))
        .route("/repositories/{id}", get(get_repository))
        .route("/repositories/{id}/config", post(configure_repository))
        .route("/tasks", post(admit_task))
        .route("/tasks/{id}", get(get_task))
        .route("/tasks/{id}/cancel", post(cancel_task))
        .with_state(scheduler)
}

#[derive(Deserialize)]
struct Register {
    path: String,
}

async fn register_repository(
    State(scheduler): State<Scheduler>,
    Json(input): Json<Register>,
) -> std::result::Result<Json<Repository>, Error> {
    let common = git::common_dir(Path::new(&input.path)).await?;
    Ok(Json(scheduler.db(|connection| {
        store::register_repository(connection, &common)
    })?))
}

async fn get_repository(
    State(scheduler): State<Scheduler>,
    RoutePath(id): RoutePath<i64>,
) -> std::result::Result<Json<Repository>, Error> {
    Ok(Json(
        scheduler.db(|connection| store::get_repository(connection, id))?,
    ))
}

async fn configure_repository(
    State(scheduler): State<Scheduler>,
    RoutePath(id): RoutePath<i64>,
    Json(config): Json<SandboxConfig>,
) -> std::result::Result<Json<Repository>, Error> {
    let repository =
        scheduler.db(|connection| store::configure_repository(connection, id, config))?;
    scheduler.wake(id)?;
    Ok(Json(repository))
}

#[derive(Deserialize)]
struct Admit {
    repository_id: i64,
    base_sha: String,
    #[serde(default)]
    acceptance: Vec<String>,
}

async fn admit_task(
    State(scheduler): State<Scheduler>,
    Json(input): Json<Admit>,
) -> std::result::Result<Json<Task>, Error> {
    let task = scheduler.db(|connection| {
        store::admit_task(
            connection,
            input.repository_id,
            &input.base_sha,
            input.acceptance,
        )
    })?;
    scheduler.wake(task.repository_id)?;
    Ok(Json(task))
}

async fn get_task(
    State(scheduler): State<Scheduler>,
    RoutePath(id): RoutePath<i64>,
) -> std::result::Result<Json<Task>, Error> {
    Ok(Json(
        scheduler.db(|connection| store::get_task(connection, id))?,
    ))
}

async fn cancel_task(
    State(scheduler): State<Scheduler>,
    RoutePath(id): RoutePath<i64>,
) -> std::result::Result<Json<Task>, Error> {
    let task = scheduler.db(|connection| store::cancel_task(connection, id))?;
    scheduler.cancel(task.id, task.repository_id)?;
    Ok(Json(task))
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match &self {
            Error::Invalid(_) => StatusCode::BAD_REQUEST,
            Error::NotFound(_) => StatusCode::NOT_FOUND,
            Error::Conflict(_) => StatusCode::CONFLICT,
            Error::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Error::Internal(_)
            | Error::Io(_)
            | Error::Database(_)
            | Error::Json(_)
            | Error::Http(_) => StatusCode::INTERNAL_SERVER_ERROR,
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

fn remove_stale_socket(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Err(Error::conflict(format!(
                    "{} exists and is not a socket",
                    path.display()
                )));
            }
            fs::remove_file(path).map_err(|error| {
                Error::internal(format!(
                    "cannot remove stale socket {}: {error}",
                    path.display()
                ))
            })
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::internal(format!(
            "cannot inspect socket {}: {error}",
            path.display()
        ))),
    }
}

async fn serve(listener: UnixListener, router: Router) -> Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())
        .map_err(|error| Error::internal(format!("cannot listen for SIGINT: {error}")))?;
    let mut terminate = signal(SignalKind::terminate())
        .map_err(|error| Error::internal(format!("cannot listen for SIGTERM: {error}")))?;
    let shutdown = async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    };

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|error| Error::internal(format!("daemon server failed: {error}")))
}
