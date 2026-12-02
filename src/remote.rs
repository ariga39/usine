//! Resolution of a repository's authorized remote target commit.

use std::process::Stdio;

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::codejob::Engine;
use crate::delivery::github_token;
use crate::error::{Error, Result};
use crate::git;
use crate::store;

/// Resolve the current commit of `origin/<configured base_branch>`.
///
/// The fetch writes only a private Usine ref, never the repository's
/// `FETCH_HEAD` or branch state. The caller persists the returned exact SHA.
pub async fn resolve_target(
    engine: &Engine,
    repository_id: i64,
    label: &str,
    shutdown: &CancellationToken,
) -> Result<String> {
    let destination = format!(
        "refs/usine/{}/remotes/{repository_id}/target",
        engine.namespace()
    );
    fetch_target(engine, repository_id, label, &destination, shutdown).await
}

/// Fetch the registered target into the Task's private synchronization ref.
pub(crate) async fn resolve_sync_target(
    engine: &Engine,
    repository_id: i64,
    task_id: i64,
) -> Result<String> {
    let destination = format!("refs/usine/{}/sync/{task_id}/base", engine.namespace());
    fetch_target(
        engine,
        repository_id,
        "sync base",
        &destination,
        &CancellationToken::new(),
    )
    .await
}

async fn fetch_target(
    engine: &Engine,
    repository_id: i64,
    label: &str,
    destination: &str,
    shutdown: &CancellationToken,
) -> Result<String> {
    let repository = engine.with(|connection| store::get_repository(connection, repository_id))?;
    let branch = repository.base_branch.clone().ok_or_else(|| {
        Error::invalid(format!(
            "repository {repository_id} has no base_branch to resolve {label}"
        ))
    })?;
    let remote_url = origin_url(&repository.common_dir).await?.ok_or_else(|| {
        Error::invalid(format!(
            "repository {repository_id} has no origin remote to resolve {label}"
        ))
    })?;
    // The delivery token belongs only to the authorized GitHub destination.
    // A local or unrelated origin must never receive it.
    let token = authorized_github_origin(&repository, &remote_url)
        .then(github_token)
        .flatten();
    let cancel = CancellationToken::new();
    let fetched = git::fetch_branch(
        &repository.common_dir,
        &remote_url,
        &branch,
        destination,
        token.as_deref(),
        &cancel,
        shutdown,
    )
    .await?;
    if fetched.is_none() {
        return Err(Error::invalid(format!(
            "{label} could not be resolved because the remote fetch was interrupted"
        )));
    }
    let sha = git::rev_parse(&repository.common_dir, destination).await?;
    if !git::is_commit(&repository.common_dir, &sha).await? {
        return Err(Error::invalid(format!(
            "{label} resolved to {sha}, which is not a commit in repository {repository_id}"
        )));
    }
    Ok(sha)
}

fn authorized_github_origin(repository: &store::Repository, origin_url: &str) -> bool {
    let (Some(owner), Some(name)) = (&repository.owner, &repository.name) else {
        return false;
    };
    let authorized = format!("https://github.com/{owner}/{name}.git");
    origin_url.trim_end_matches('/').trim_end_matches(".git")
        == authorized.trim_end_matches('/').trim_end_matches(".git")
}

async fn origin_url(common_dir: &str) -> Result<Option<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(common_dir)
        .args(["remote", "get-url", "origin"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
    if !output.status.success() {
        return Ok(None);
    }
    let url = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok((!url.is_empty()).then_some(url))
}
