use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use fs2::FileExt;
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::sandbox::{MAX_DIAGNOSTIC_BYTES, RunInterruption, capture_bounded};

const EXACT_SHA_LENGTH: usize = 40;
const REPOSITORY_LOCK_FILE: &str = "usine-codejob.lock";

/// Exclusive per-repository lock shared by every state directory and worktree.
pub struct RepositoryLock {
    _file: std::fs::File,
}

pub fn lock_repository(common_dir: &str) -> Result<RepositoryLock> {
    let path = Path::new(common_dir).join(REPOSITORY_LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|error| Error::internal(format!("cannot open {}: {error}", path.display())))?;
    FileExt::try_lock_exclusive(&file).map_err(|error| {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            Error::conflict(format!(
                "repository {common_dir} already has an active CodeJob"
            ))
        } else {
            Error::internal(format!("cannot lock {}: {error}", path.display()))
        }
    })?;
    Ok(RepositoryLock { _file: file })
}

fn repository_lock_path(common_dir: &str) -> PathBuf {
    Path::new(common_dir).join(REPOSITORY_LOCK_FILE)
}

/// Read the state-directory owner recorded for an uncleaned VM, if any.
///
/// Callers hold the repository lock so the marker cannot change concurrently.
pub fn cleanup_pending_owner(common_dir: &str) -> Result<Option<String>> {
    let path = repository_lock_path(common_dir);
    match fs::read_to_string(&path) {
        Ok(contents) => {
            let contents = contents.trim();
            if contents.is_empty() {
                Ok(None)
            } else {
                Ok(Some(contents.to_owned()))
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::internal(format!(
            "cannot read {}: {error}",
            path.display()
        ))),
    }
}

/// Record that this state directory still owns an uncleaned VM.
///
/// An existing marker for the same owner is preserved unchanged.
pub fn mark_cleanup_pending(common_dir: &str, owner: &str) -> Result<()> {
    if let Some(existing) = cleanup_pending_owner(common_dir)? {
        if existing == owner {
            return Ok(());
        }
        return Err(Error::conflict(format!(
            "repository {common_dir} already records an uncleaned CodeJob VM"
        )));
    }
    let path = repository_lock_path(common_dir);
    fs::write(&path, format!("{owner}\n"))
        .map_err(|error| Error::internal(format!("cannot write {}: {error}", path.display())))
}

/// Clear the marker only when this state directory recorded it.
pub fn clear_cleanup_pending(common_dir: &str, owner: &str) -> Result<()> {
    if cleanup_pending_owner(common_dir)?.as_deref() == Some(owner) {
        let path = repository_lock_path(common_dir);
        fs::write(&path, b"").map_err(|error| {
            Error::internal(format!("cannot write {}: {error}", path.display()))
        })?;
    }
    Ok(())
}

const DELIVERY_OWNER_FILE: &str = "usine-delivery.owner";

/// Stable owner identity for one state directory's delivery Task.
pub fn delivery_owner_id(namespace: &str, task_id: i64) -> String {
    format!("{namespace}:{task_id}")
}

/// Return the state-directory namespace recorded by a delivery owner marker.
pub fn delivery_owner_namespace(owner: &str) -> Option<&str> {
    owner.split_once(':').map(|(namespace, _)| namespace)
}

fn delivery_owner_path(common_dir: &str) -> PathBuf {
    Path::new(common_dir).join(DELIVERY_OWNER_FILE)
}

/// Read the durable repository delivery owner, if any.
pub fn delivery_owner(common_dir: &str) -> Result<Option<String>> {
    let path = delivery_owner_path(common_dir);
    match fs::read_to_string(&path) {
        Ok(contents) => {
            let contents = contents.trim();
            if contents.is_empty() {
                Ok(None)
            } else {
                Ok(Some(contents.to_owned()))
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::internal(format!(
            "cannot read {}: {error}",
            path.display()
        ))),
    }
}

/// Claim the repository for one delivery Task until it reaches terminal state.
///
/// Callers hold the repository lock so competing state directories serialize.
pub fn claim_delivery_owner(common_dir: &str, owner: &str) -> Result<()> {
    let path = delivery_owner_path(common_dir);
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(mut file) => {
            file.write_all(owner.as_bytes()).map_err(|error| {
                Error::internal(format!("cannot write {}: {error}", path.display()))
            })?;
            file.sync_all().map_err(|error| {
                Error::internal(format!("cannot sync {}: {error}", path.display()))
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            match delivery_owner(common_dir)? {
                Some(existing) if existing == owner => Ok(()),
                None => {
                    // A crash may leave an empty marker; finish claiming it.
                    fs::write(&path, owner).map_err(|error| {
                        Error::internal(format!("cannot write {}: {error}", path.display()))
                    })
                }
                Some(_) => Err(Error::conflict(format!(
                    "repository {common_dir} already has an active delivery Task"
                ))),
            }
        }
        Err(error) => Err(Error::internal(format!(
            "cannot open {}: {error}",
            path.display()
        ))),
    }
}

/// Release only the exact delivery owner recorded by this state directory.
pub fn release_delivery_owner(common_dir: &str, owner: &str) -> Result<()> {
    if delivery_owner(common_dir)?.as_deref() == Some(owner) {
        let path = delivery_owner_path(common_dir);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(Error::internal(format!(
                    "cannot remove {}: {error}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

/// Resolve the canonical common Git directory for a path inside a worktree.
///
/// Linked worktrees report the same common directory, so they share one
/// repository identity. Git is executed asynchronously and never alongside a
/// blocking database critical section.
pub async fn common_dir(path: &Path) -> Result<String> {
    let path = tokio::fs::canonicalize(path).await.map_err(|error| {
        Error::invalid(format!(
            "repository path {} is not accessible: {error}",
            path.display()
        ))
    })?;

    let output = Command::new("git")
        .arg("-C")
        .arg(&path)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .await
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;

    if !output.status.success() {
        return Err(Error::invalid(format!(
            "{} is not a Git repository: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    let reported = String::from_utf8(output.stdout)
        .map_err(|_| Error::invalid("git returned a common directory that is not UTF-8"))?;
    let reported = reported.strip_suffix('\n').unwrap_or(&reported);
    if reported.is_empty() {
        return Err(Error::invalid("git returned an empty common directory"));
    }

    let reported = Path::new(reported);
    let common = if reported.is_absolute() {
        reported.to_path_buf()
    } else {
        path.join(reported)
    };
    let common = tokio::fs::canonicalize(&common).await.map_err(|error| {
        Error::invalid(format!(
            "repository common directory {} is not accessible: {error}",
            common.display()
        ))
    })?;

    common
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::invalid("repository common directory is not UTF-8"))
}

/// Namespace pinned candidates by the state directory that produced them.
pub fn state_namespace(state_dir: &Path) -> Result<String> {
    let bytes = state_dir
        .to_str()
        .ok_or_else(|| Error::invalid("state directory is not UTF-8"))?;
    let digest = Sha256::digest(bytes.as_bytes());
    Ok(format!("{digest:x}"))
}

pub fn source_export_ref(namespace: &str, job_id: i64) -> String {
    format!("refs/usine/{namespace}/exports/{job_id}")
}

pub fn candidate_ref(namespace: &str, job_id: i64) -> String {
    format!("refs/usine/{namespace}/activations/{job_id}")
}

/// Return whether the raw object named by `sha` is a commit.
///
/// `cat-file -t` does not peel annotated tags or other objects, so a supplied
/// tag object cannot silently resolve to a different commit.
pub async fn is_commit(common_dir: &str, sha: &str) -> Result<bool> {
    let output = git(common_dir, &["cat-file", "-t", sha]).await?;
    if !output.status.success() {
        return Ok(false);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim() == "commit")
}

struct ControlledOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated: bool,
    stderr_truncated: bool,
}

/// One controlled Git result.
enum ControlledGit {
    Finished(ControlledOutput),
    Interrupted(RunInterruption),
}

/// Run one Git command that owns a subprocess and can be stopped promptly.
///
/// Output is bounded like other host-observed process output. Dropping the
/// wait future on cancellation kills the owned process via `kill_on_drop`.
async fn git_with_cancellation(
    common_dir: &str,
    arguments: &[&str],
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<ControlledGit> {
    if cancel.is_cancelled() {
        return Ok(ControlledGit::Interrupted(RunInterruption::Cancelled));
    }
    if shutdown.is_cancelled() {
        return Ok(ControlledGit::Interrupted(RunInterruption::Shutdown));
    }
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(common_dir)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::internal("git has no captured stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::internal("git has no captured stderr"))?;
    let captured = async move {
        let (stdout, stderr, status) = tokio::join!(
            capture_bounded(stdout, MAX_DIAGNOSTIC_BYTES),
            capture_bounded(stderr, MAX_DIAGNOSTIC_BYTES),
            child.wait(),
        );
        let (stdout, stdout_truncated) =
            stdout.map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
        let (stderr, stderr_truncated) =
            stderr.map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
        let status = status.map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
        Ok::<ControlledOutput, Error>(ControlledOutput {
            status,
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
        })
    };
    tokio::pin!(captured);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Ok(ControlledGit::Interrupted(RunInterruption::Cancelled)),
        _ = shutdown.cancelled() => Ok(ControlledGit::Interrupted(RunInterruption::Shutdown)),
        result = &mut captured => Ok(ControlledGit::Finished(result?)),
    }
}

fn controlled_stderr(output: &ControlledOutput) -> String {
    let mut text = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if output.stderr_truncated {
        text.push('…');
    }
    text
}

/// Export one commit as a bundle using a private, temporary ref.
///
/// A raw object name alone is not enough for `git bundle create`; the private
/// ref names the exact exported commit and is removed before returning. The
/// shared `FETCH_HEAD` is never touched. Cancellation stops the Git subprocess
/// and removes the temporary ref.
pub async fn export_bundle(
    common_dir: &str,
    sha: &str,
    temporary_ref: &str,
    bundle: &Path,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<Option<RunInterruption>> {
    if let Some(parent) = bundle.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let bundle_text = path_text(bundle)?;
    update_ref(common_dir, temporary_ref, Some(sha)).await?;
    let result = git_with_cancellation(
        common_dir,
        &["bundle", "create", bundle_text, temporary_ref],
        cancel,
        shutdown,
    )
    .await;
    let cleanup = update_ref(common_dir, temporary_ref, None).await;
    let result = result?;
    cleanup?;
    match result {
        ControlledGit::Finished(output) if !output.status.success() => {
            Err(Error::internal(format!(
                "cannot export source bundle: {}",
                controlled_stderr(&output)
            )))
        }
        ControlledGit::Finished(_) => Ok(None),
        ControlledGit::Interrupted(interruption) => Ok(Some(interruption)),
    }
}

/// Export an existing private ref as a bundle for a fresh verification VM.
pub async fn export_ref_bundle(
    common_dir: &str,
    reference: &str,
    bundle: &Path,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<Option<RunInterruption>> {
    if let Some(parent) = bundle.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let bundle_text = path_text(bundle)?;
    match git_with_cancellation(
        common_dir,
        &["bundle", "create", bundle_text, reference],
        cancel,
        shutdown,
    )
    .await?
    {
        ControlledGit::Finished(output) if output.status.success() => Ok(None),
        ControlledGit::Finished(output) => Err(Error::internal(format!(
            "cannot export verification bundle: {}",
            controlled_stderr(&output)
        ))),
        ControlledGit::Interrupted(interruption) => Ok(Some(interruption)),
    }
}

/// Verify the bundle itself before any object or ref is imported.
pub async fn verify_bundle(
    common_dir: &str,
    bundle: &Path,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<Option<()>> {
    let bundle_text = path_text(bundle)?;
    match git_with_cancellation(
        common_dir,
        &["bundle", "verify", bundle_text],
        cancel,
        shutdown,
    )
    .await?
    {
        ControlledGit::Interrupted(_) => Ok(None),
        ControlledGit::Finished(output) if output.status.success() => Ok(Some(())),
        ControlledGit::Finished(output) => Err(Error::invalid(format!(
            "candidate bundle failed verification: {}",
            controlled_stderr(&output)
        ))),
    }
}

/// Read the single advertised head of a candidate bundle.
pub async fn bundle_head(
    common_dir: &str,
    bundle: &Path,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<Option<String>> {
    let bundle_text = path_text(bundle)?;
    let output = match git_with_cancellation(
        common_dir,
        &["bundle", "list-heads", bundle_text],
        cancel,
        shutdown,
    )
    .await?
    {
        ControlledGit::Interrupted(_) => return Ok(None),
        ControlledGit::Finished(output) => output,
    };
    if !output.status.success() {
        return Err(Error::invalid("candidate bundle is not readable"));
    }
    if output.stdout_truncated {
        return Err(Error::invalid(
            "candidate bundle must advertise exactly one commit",
        ));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| Error::invalid("candidate bundle advertised a non-UTF-8 head"))?;
    let heads = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    if heads.len() != 1 {
        return Err(Error::invalid(format!(
            "candidate bundle must advertise exactly one commit, found {}",
            heads.len()
        )));
    }
    let sha = heads[0]
        .split_whitespace()
        .next()
        .ok_or_else(|| Error::invalid("candidate bundle advertised no commit"))?;
    if !is_exact_sha(sha) {
        return Err(Error::invalid(
            "candidate bundle advertised an invalid commit name",
        ));
    }
    Ok(Some(sha.to_owned()))
}

/// Fetch a bundle directly into a private ref without writing `FETCH_HEAD`.
pub async fn import_bundle(
    common_dir: &str,
    bundle: &Path,
    sha: &str,
    destination: &str,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<Option<()>> {
    let bundle_text = path_text(bundle)?;
    let refspec = format!("+{sha}:{destination}");
    let output = match git_with_cancellation(
        common_dir,
        &[
            "fetch",
            "--no-write-fetch-head",
            "--no-tags",
            "--no-recurse-submodules",
            bundle_text,
            &refspec,
        ],
        cancel,
        shutdown,
    )
    .await?
    {
        ControlledGit::Interrupted(_) => return Ok(None),
        ControlledGit::Finished(output) => output,
    };
    if !output.status.success() {
        return Err(Error::invalid(format!(
            "candidate bundle cannot be imported: {}",
            controlled_stderr(&output)
        )));
    }
    let imported = rev_parse(common_dir, destination).await?;
    if imported != sha {
        return Err(Error::invalid(
            "candidate bundle imported a different commit than it advertised",
        ));
    }
    Ok(Some(()))
}

/// Delete one private ref after a rejected candidate.
pub async fn delete_ref(common_dir: &str, reference: &str) -> Result<()> {
    update_ref(common_dir, reference, None).await
}

/// Return whether `ancestor` is an ancestor of `descendant`, including equality.
pub async fn is_ancestor(
    common_dir: &str,
    ancestor: &str,
    descendant: &str,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<Option<bool>> {
    let output = match git_with_cancellation(
        common_dir,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        cancel,
        shutdown,
    )
    .await?
    {
        ControlledGit::Interrupted(_) => return Ok(None),
        ControlledGit::Finished(output) => output,
    };
    match output.status.code() {
        Some(0) => Ok(Some(true)),
        Some(1) => Ok(Some(false)),
        _ => Err(Error::internal(format!(
            "cannot inspect candidate ancestry: {}",
            controlled_stderr(&output)
        ))),
    }
}

/// Return whether `ancestor` is a strict ancestor of `descendant`.
pub async fn is_strict_ancestor(
    common_dir: &str,
    ancestor: &str,
    descendant: &str,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<Option<bool>> {
    match is_ancestor(common_dir, ancestor, descendant, cancel, shutdown).await? {
        Some(true) => Ok(Some(ancestor != descendant)),
        result => Ok(result),
    }
}

/// Return whether the raw object named by `sha` is a commit, with cancellation.
pub async fn is_commit_controlled(
    common_dir: &str,
    sha: &str,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<Option<bool>> {
    let output = match git_with_cancellation(common_dir, &["cat-file", "-t", sha], cancel, shutdown)
        .await?
    {
        ControlledGit::Interrupted(_) => return Ok(None),
        ControlledGit::Finished(output) => output,
    };
    if !output.status.success() {
        return Ok(Some(false));
    }
    Ok(Some(
        String::from_utf8_lossy(&output.stdout).trim() == "commit",
    ))
}

pub async fn rev_parse(common_dir: &str, reference: &str) -> Result<String> {
    let output = git(common_dir, &["rev-parse", "--verify", reference]).await?;
    if !output.status.success() {
        return Err(Error::internal(format!(
            "cannot resolve {reference}: {}",
            stderr(&output)
        )));
    }
    let sha = String::from_utf8(output.stdout)
        .map_err(|_| Error::internal("git returned a non-UTF-8 object name"))?
        .trim()
        .to_owned();
    if !is_exact_sha(&sha) {
        return Err(Error::internal("git returned an invalid object name"));
    }
    Ok(sha)
}

async fn update_ref(common_dir: &str, reference: &str, value: Option<&str>) -> Result<()> {
    let mut arguments = vec!["update-ref"];
    match value {
        Some(value) => {
            arguments.push(reference);
            arguments.push(value);
        }
        None => {
            arguments.push("-d");
            arguments.push(reference);
        }
    }
    let output = git(common_dir, &arguments).await?;
    if !output.status.success() {
        return Err(Error::internal(format!(
            "cannot update private ref {reference}: {}",
            stderr(&output)
        )));
    }
    Ok(())
}

/// Push one commit to a registered GitHub repository without force.
///
/// The token reaches Git only through a process environment configuration
/// header, never through argv or the repository's Git configuration. A
/// non-fast-forward rejection is reported as a conflict and fails closed.
pub async fn push_candidate(
    common_dir: &str,
    remote_url: &str,
    sha: &str,
    branch: &str,
    token: Option<&str>,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<Option<()>> {
    if cancel.is_cancelled() || shutdown.is_cancelled() {
        return Ok(None);
    }
    let refspec = format!("{sha}:refs/heads/{branch}");
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(common_dir)
        .args(["push", "--porcelain", remote_url, &refspec])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(token) = token.filter(|token| !token.is_empty()) {
        use base64::Engine;
        let credentials =
            base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"));
        let header_key = format!("http.{remote_url}.extraHeader");
        command
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", header_key)
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("Authorization: Basic {credentials}"),
            );
    }
    let mut child = command
        .spawn()
        .map_err(|error| Error::internal(format!("cannot run git push: {error}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::internal("git push has no captured stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::internal("git push has no captured stderr"))?;
    let captured = async move {
        let (stdout, stderr, status) = tokio::join!(
            capture_bounded(stdout, MAX_DIAGNOSTIC_BYTES),
            capture_bounded(stderr, MAX_DIAGNOSTIC_BYTES),
            child.wait(),
        );
        let (_stdout, _) =
            stdout.map_err(|error| Error::internal(format!("cannot run git push: {error}")))?;
        let (stderr, _) =
            stderr.map_err(|error| Error::internal(format!("cannot run git push: {error}")))?;
        let status =
            status.map_err(|error| Error::internal(format!("cannot run git push: {error}")))?;
        Ok::<_, Error>((status, stderr))
    };
    tokio::pin!(captured);
    let (status, stderr) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(None),
        _ = shutdown.cancelled() => return Ok(None),
        result = &mut captured => result?,
    };
    if status.success() {
        return Ok(Some(()));
    }
    let message = String::from_utf8_lossy(&stderr).trim().to_owned();
    let message = if message.is_empty() {
        "git push was rejected".to_owned()
    } else {
        message
    };
    if message.contains("non-fast-forward")
        || message.contains("fetch first")
        || message.contains("rejected")
    {
        Err(Error::conflict(format!(
            "non-fast-forward push to {remote_url} branch {branch} was rejected: {message}"
        )))
    } else {
        Err(Error::internal(format!(
            "cannot push to {remote_url} branch {branch}: {message}"
        )))
    }
}

/// Fetch one remote branch into a private local ref without writing `FETCH_HEAD`.
///
/// The token reaches Git only through a process environment configuration
/// header, never through argv or the repository's Git configuration. The
/// private destination ref is namespaced by the caller.
pub async fn fetch_branch(
    common_dir: &str,
    remote_url: &str,
    branch: &str,
    destination: &str,
    token: Option<&str>,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<Option<()>> {
    if cancel.is_cancelled() || shutdown.is_cancelled() {
        return Ok(None);
    }
    let refspec = format!("+refs/heads/{branch}:{destination}");
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(common_dir)
        .args([
            "fetch",
            "--no-write-fetch-head",
            "--no-tags",
            "--no-recurse-submodules",
            remote_url,
            &refspec,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(token) = token.filter(|token| !token.is_empty()) {
        use base64::Engine;
        let credentials =
            base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"));
        let header_key = format!("http.{remote_url}.extraHeader");
        command
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", header_key)
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("Authorization: Basic {credentials}"),
            );
    }
    let mut child = command
        .spawn()
        .map_err(|error| Error::internal(format!("cannot run git fetch: {error}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::internal("git fetch has no captured stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::internal("git fetch has no captured stderr"))?;
    let captured = async move {
        let (stdout, stderr, status) = tokio::join!(
            capture_bounded(stdout, MAX_DIAGNOSTIC_BYTES),
            capture_bounded(stderr, MAX_DIAGNOSTIC_BYTES),
            child.wait(),
        );
        let (_stdout, _) =
            stdout.map_err(|error| Error::internal(format!("cannot run git fetch: {error}")))?;
        let (stderr, _) =
            stderr.map_err(|error| Error::internal(format!("cannot run git fetch: {error}")))?;
        let status =
            status.map_err(|error| Error::internal(format!("cannot run git fetch: {error}")))?;
        Ok::<_, Error>((status, stderr))
    };
    tokio::pin!(captured);
    let (status, stderr) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(None),
        _ = shutdown.cancelled() => return Ok(None),
        result = &mut captured => result?,
    };
    if status.success() {
        return Ok(Some(()));
    }
    let message = String::from_utf8_lossy(&stderr).trim().to_owned();
    Err(Error::unavailable(format!(
        "cannot fetch authorized branch {branch} from {remote_url}: {message}"
    )))
}

async fn git(common_dir: &str, arguments: &[&str]) -> Result<Output> {
    Command::new("git")
        .arg("-C")
        .arg(common_dir)
        .args(arguments)
        .output()
        .await
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| Error::internal(format!("{} is not UTF-8", path.display())))
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_owned()
}

fn is_exact_sha(value: &str) -> bool {
    value.len() == EXACT_SHA_LENGTH
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Resolve the directory that holds one job's exchange data.
pub fn run_directory(state_dir: &Path, job_id: i64) -> PathBuf {
    state_dir.join("runs").join(job_id.to_string())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use std::path::Path;
    use std::process::Command;

    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::{fetch_branch, push_candidate, rev_parse};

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

    fn init_repository(path: &Path) -> String {
        std::fs::create_dir_all(path).expect("repository directory");
        git(path, &["init", "-q", "-b", "main"]);
        std::fs::write(path.join("README.md"), "usine\n").expect("file");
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
                "initial",
            ],
        );
        git(path, &["rev-parse", "HEAD"])
    }

    #[tokio::test]
    async fn non_force_push_fails_closed_on_non_fast_forward() {
        let temporary = TempDir::new().expect("temp");
        let remote = temporary.path().join("remote.git");
        std::fs::create_dir_all(&remote).expect("remote directory");
        git(&remote, &["init", "-q", "--bare"]);
        let repository = temporary.path().join("repository");
        let first = init_repository(&repository);

        push_candidate(
            repository.to_str().expect("path"),
            remote.to_str().expect("path"),
            &first,
            "usine/task-1",
            None,
            &CancellationToken::new(),
            &CancellationToken::new(),
        )
        .await
        .expect("first push")
        .expect("first push completed");

        git(&repository, &["checkout", "-q", "--orphan", "diverged"]);
        std::fs::write(repository.join("README.md"), "diverged\n").expect("file");
        git(&repository, &["add", "."]);
        git(
            &repository,
            &[
                "-c",
                "user.name=Usine Test",
                "-c",
                "user.email=usine@example.invalid",
                "commit",
                "-qm",
                "diverged",
            ],
        );
        let diverged = git(&repository, &["rev-parse", "HEAD"]);
        let error = push_candidate(
            repository.to_str().expect("path"),
            remote.to_str().expect("path"),
            &diverged,
            "usine/task-1",
            None,
            &CancellationToken::new(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("non-fast-forward push must fail");
        assert!(matches!(error, crate::error::Error::Conflict(_)));
    }

    #[tokio::test]
    async fn idempotent_push_of_the_same_sha_succeeds() {
        let temporary = TempDir::new().expect("temp");
        let remote = temporary.path().join("remote.git");
        std::fs::create_dir_all(&remote).expect("remote directory");
        git(&remote, &["init", "-q", "--bare"]);
        let repository = temporary.path().join("repository");
        let first = init_repository(&repository);

        for _ in 0..2 {
            push_candidate(
                repository.to_str().expect("path"),
                remote.to_str().expect("path"),
                &first,
                "usine/task-1",
                None,
                &CancellationToken::new(),
                &CancellationToken::new(),
            )
            .await
            .expect("push")
            .expect("push completed");
        }
    }

    #[tokio::test]
    async fn fetches_an_authorized_branch_without_writing_fetch_head() {
        let temporary = TempDir::new().expect("temp");
        let remote = temporary.path().join("remote.git");
        std::fs::create_dir_all(&remote).expect("remote directory");
        git(&remote, &["init", "-q", "--bare"]);
        let repository = temporary.path().join("repository");
        let first = init_repository(&repository);
        push_candidate(
            repository.to_str().expect("path"),
            remote.to_str().expect("path"),
            &first,
            "main",
            None,
            &CancellationToken::new(),
            &CancellationToken::new(),
        )
        .await
        .expect("push")
        .expect("push completed");

        let fetch_head = repository.join(".git").join("FETCH_HEAD");
        std::fs::write(&fetch_head, b"preserve me\n").expect("fetch head");
        fetch_branch(
            repository.to_str().expect("path"),
            remote.to_str().expect("path"),
            "main",
            "refs/usine/test/fetched",
            None,
            &CancellationToken::new(),
            &CancellationToken::new(),
        )
        .await
        .expect("fetch")
        .expect("fetch completed");
        assert_eq!(
            std::fs::read(&fetch_head).expect("fetch head remains"),
            b"preserve me\n"
        );
        assert_eq!(
            rev_parse(
                repository.to_str().expect("path"),
                "refs/usine/test/fetched"
            )
            .await
            .expect("fetched ref"),
            first
        );
    }
}
