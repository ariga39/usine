use std::fs::OpenOptions;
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

/// Process-lifetime lock for one repository common directory.
///
/// Independent `CodeJob`s in the same repository hold a shared lock while they
/// use unique namespaced refs and the object database. Recovery and VM cleanup
/// take the exclusive form so they never remove a VM beside live work. The lock
/// leaves no ownership fact behind after the process exits.
pub struct RepositoryLock {
    _file: std::fs::File,
}

fn repository_lock_file(common_dir: &str) -> Result<std::fs::File> {
    let path = Path::new(common_dir).join(REPOSITORY_LOCK_FILE);
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|error| Error::internal(format!("cannot open {}: {error}", path.display())))
}

fn lock_conflict(common_dir: &str, error: std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::WouldBlock {
        Error::conflict(format!(
            "repository {common_dir} is busy with cleanup or recovery"
        ))
    } else {
        Error::internal(format!("cannot lock repository {common_dir}: {error}"))
    }
}

/// Allow concurrent local `CodeJob`s that use unique refs.
pub fn lock_repository_shared(common_dir: &str) -> Result<RepositoryLock> {
    let file = repository_lock_file(common_dir)?;
    FileExt::try_lock_shared(&file).map_err(|error| lock_conflict(common_dir, error))?;
    Ok(RepositoryLock { _file: file })
}

/// Exclude every local `CodeJob` while recovery or cleanup owns the repository.
pub fn lock_repository(common_dir: &str) -> Result<RepositoryLock> {
    let file = repository_lock_file(common_dir)?;
    FileExt::try_lock_exclusive(&file).map_err(|error| lock_conflict(common_dir, error))?;
    Ok(RepositoryLock { _file: file })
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

/// Export two commits as one bundle for a conflict-resolving guest.
///
/// Both commits become temporary private refs so the bundle advertises exactly
/// the candidate and base histories the guest must merge. The refs and
/// `FETCH_HEAD` state are restored before returning.
pub async fn export_bundle_with_base(
    common_dir: &str,
    sha: &str,
    temporary_ref: &str,
    base_sha: &str,
    bundle: &Path,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<Option<RunInterruption>> {
    if let Some(parent) = bundle.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let bundle_text = path_text(bundle)?;
    let base_ref = format!("{temporary_ref}-base");
    update_ref(common_dir, temporary_ref, Some(sha)).await?;
    update_ref(common_dir, &base_ref, Some(base_sha)).await?;
    let result = git_with_cancellation(
        common_dir,
        &["bundle", "create", bundle_text, temporary_ref, &base_ref],
        cancel,
        shutdown,
    )
    .await;
    let cleanup_first = update_ref(common_dir, temporary_ref, None).await;
    let cleanup_second = update_ref(common_dir, &base_ref, None).await;
    let result = result?;
    cleanup_first?;
    cleanup_second?;
    match result {
        ControlledGit::Finished(output) if !output.status.success() => {
            Err(Error::internal(format!(
                "cannot export synchronization bundle: {}",
                controlled_stderr(&output)
            )))
        }
        ControlledGit::Finished(_) => Ok(None),
        ControlledGit::Interrupted(interruption) => Ok(Some(interruption)),
    }
}

/// Compute the merged tree of two commits without touching worktree state.
pub enum MergeTree {
    Clean(String),
    Conflicts,
}

pub async fn merge_tree(
    common_dir: &str,
    ours: &str,
    theirs: &str,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<Option<MergeTree>> {
    let output = match git_with_cancellation(
        common_dir,
        &["merge-tree", "--write-tree", "--no-messages", ours, theirs],
        cancel,
        shutdown,
    )
    .await?
    {
        ControlledGit::Interrupted(_) => return Ok(None),
        ControlledGit::Finished(output) => output,
    };
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let tree = stdout
            .lines()
            .next()
            .map(str::trim)
            .filter(|line| is_exact_sha(line))
            .ok_or_else(|| Error::internal("git merge-tree produced no readable merged tree"))?;
        return Ok(Some(MergeTree::Clean(tree.to_owned())));
    }
    if output.status.code() == Some(1) {
        return Ok(Some(MergeTree::Conflicts));
    }
    Err(Error::internal(format!(
        "cannot compute the merged tree: {}",
        controlled_stderr(&output)
    )))
}

/// Record one merge commit with both parents without checking out a worktree.
pub async fn create_merge_commit(
    common_dir: &str,
    tree: &str,
    ours: &str,
    theirs: &str,
    message: &str,
    author_name: &str,
    author_email: &str,
) -> Result<String> {
    let name_setting = format!("user.name={author_name}");
    let email_setting = format!("user.email={author_email}");
    let output = Command::new("git")
        .arg("-C")
        .arg(common_dir)
        .args([
            "-c",
            &name_setting,
            "-c",
            &email_setting,
            "commit-tree",
            tree,
            "-p",
            ours,
            "-p",
            theirs,
            "-m",
            message,
        ])
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| Error::internal(format!("cannot run git: {error}")))?;
    if !output.status.success() {
        return Err(Error::internal(format!(
            "cannot create the synchronization merge commit: {}",
            stderr(&output)
        )));
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !is_exact_sha(&sha) {
        return Err(Error::internal(
            "git commit-tree produced an invalid merge commit",
        ));
    }
    Ok(sha)
}

/// Point one private ref at an exact commit.
pub async fn set_ref(common_dir: &str, reference: &str, sha: &str) -> Result<()> {
    update_ref(common_dir, reference, Some(sha)).await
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
    } else if transient_git_failure(&message) {
        Err(Error::transient(format!(
            "cannot push to {remote_url} branch {branch}: {message}"
        )))
    } else {
        Err(Error::internal(format!(
            "cannot push to {remote_url} branch {branch}: {message}"
        )))
    }
}

/// Recognise Git transport diagnostics that can succeed on a later attempt.
fn transient_git_failure(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "timed out",
        "timeout",
        "could not resolve host",
        "temporary failure in name resolution",
        "failed to connect",
        "connection reset",
        "connection closed",
        "connection aborted",
        "network is unreachable",
        "no route to host",
        "remote end hung up",
        "unexpected disconnect",
        "rpc failed",
        "early eof",
        "broken pipe",
        "service unavailable",
        "returned error: 5",
        "returned error: 429",
    ]
    .iter()
    .any(|diagnostic| message.contains(diagnostic))
}

/// Read the subject line of one commit without changing repository state.
pub async fn commit_subject(common_dir: &str, sha: &str) -> Result<Option<String>> {
    let output = git(common_dir, &["show", "-s", "--format=%s", sha]).await?;
    if !output.status.success() {
        return Ok(None);
    }
    let subject = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok((!subject.is_empty()).then_some(subject))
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
    let detail = format!("cannot fetch authorized branch {branch} from {remote_url}: {message}");
    if transient_git_failure(&message) {
        // A later attempt can resolve the base without changing the request.
        // Authentication and configuration refusals stay terminal.
        Err(Error::transient(detail))
    } else {
        Err(Error::unavailable(detail))
    }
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

    use super::{
        MergeTree, create_merge_commit, fetch_branch, merge_tree, push_candidate, rev_parse,
        transient_git_failure,
    };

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

    #[test]
    fn push_transport_diagnostics_are_retryable_but_local_rejections_are_not() {
        for message in [
            "fatal: unable to access 'https://github.com/o/r.git/': Could not resolve host: github.com",
            "fatal: unable to access 'https://github.com/o/r.git/': Failed to connect to github.com port 443: Connection timed out",
            "error: RPC failed; curl 56 HTTP/2 stream 5 was reset",
            "fatal: the remote end hung up unexpectedly",
            "remote: Service unavailable",
            "fatal: unable to access 'https://github.com/o/r.git/': The requested URL returned error: 503",
        ] {
            assert!(transient_git_failure(message), "{message}");
        }
        for message in [
            "fatal: Authentication failed for 'https://github.com/o/r.git/'",
            "fatal: repository 'https://github.com/o/r.git/' not found",
            "error: failed to push some refs",
        ] {
            assert!(!transient_git_failure(message), "{message}");
        }
    }

    #[tokio::test]
    async fn host_merge_tree_creates_a_two_parent_commit_without_a_worktree() {
        let temporary = TempDir::new().expect("temp");
        let repository = temporary.path().join("repository");
        let root = init_repository(&repository);
        let candidate = {
            std::fs::write(repository.join("candidate.txt"), "candidate\n").expect("file");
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
                    "candidate",
                ],
            );
            git(&repository, &["rev-parse", "HEAD"])
        };
        git(&repository, &["checkout", "-qb", "upstream", &root]);
        std::fs::write(repository.join("upstream.txt"), "upstream\n").expect("file");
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
                "upstream",
            ],
        );
        let upstream = git(&repository, &["rev-parse", "HEAD"]);

        let tree = merge_tree(
            repository.to_str().expect("path"),
            &candidate,
            &upstream,
            &CancellationToken::new(),
            &CancellationToken::new(),
        )
        .await
        .expect("merge tree")
        .expect("not interrupted");
        let MergeTree::Clean(tree) = tree else {
            panic!("independent additions must merge cleanly");
        };
        let merged = create_merge_commit(
            repository.to_str().expect("path"),
            &tree,
            &candidate,
            &upstream,
            "Merge upstream",
            "Usine Test",
            "usine@example.invalid",
        )
        .await
        .expect("merge commit");
        assert_eq!(
            git(&repository, &["rev-list", "--parents", "-n", "1", &merged])
                .split_whitespace()
                .count(),
            3,
            "the merge commit must have two parents"
        );
        assert_eq!(
            git(&repository, &["show", &format!("{merged}:upstream.txt")]),
            "upstream"
        );
        assert_eq!(
            git(&repository, &["show", &format!("{merged}:candidate.txt")]),
            "candidate"
        );
    }

    #[tokio::test]
    async fn host_merge_tree_reports_overlapping_changes_as_conflicts() {
        let temporary = TempDir::new().expect("temp");
        let repository = temporary.path().join("repository");
        let root = init_repository(&repository);
        std::fs::write(repository.join("README.md"), "candidate\n").expect("file");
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
                "candidate",
            ],
        );
        let candidate = git(&repository, &["rev-parse", "HEAD"]);
        git(&repository, &["checkout", "-qb", "upstream", &root]);
        std::fs::write(repository.join("README.md"), "upstream\n").expect("file");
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
                "upstream",
            ],
        );
        let upstream = git(&repository, &["rev-parse", "HEAD"]);

        assert!(matches!(
            merge_tree(
                repository.to_str().expect("path"),
                &candidate,
                &upstream,
                &CancellationToken::new(),
                &CancellationToken::new(),
            )
            .await
            .expect("merge tree")
            .expect("not interrupted"),
            MergeTree::Conflicts
        ));
    }

    #[tokio::test]
    async fn fetch_classification_keeps_configuration_terminal_and_transport_retryable() {
        let temporary = TempDir::new().expect("temp");
        let repository = temporary.path().join("repository");
        init_repository(&repository);
        let common_dir = repository.to_str().expect("path");
        let missing = temporary.path().join("missing.git");
        let error = fetch_branch(
            common_dir,
            missing.to_str().expect("missing path"),
            "main",
            "refs/usine/test/missing",
            None,
            &CancellationToken::new(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("a missing repository is terminal");
        assert!(!error.is_transient(), "{error}");

        let error = fetch_branch(
            common_dir,
            "http://127.0.0.1:1/repository.git",
            "main",
            "refs/usine/test/transport",
            None,
            &CancellationToken::new(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("a refused transport connection is retryable");
        assert!(error.is_transient(), "{error}");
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
