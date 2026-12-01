use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};

pub const MSB_ENVIRONMENT: &str = "USINE_MSB";
const BRIEF_GUEST_DIR: &str = "/usine/brief";
const EXCHANGE_GUEST_DIR: &str = "/usine/exchange";
const WORK_GUEST_DIR: &str = "/usine/work";
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const REMOVAL_TIMEOUT: Duration = Duration::from_secs(60);
const CAPTURE_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const MAX_DIAGNOSTIC_BYTES: usize = 8192;

/// Resolve the `msb` executable, allowing an explicit local override.
pub fn executable() -> String {
    std::env::var(MSB_ENVIRONMENT).unwrap_or_else(|_| "msb".to_owned())
}

/// Verify that the microsandbox CLI and its runtime are reachable before
/// creating any VM. `--version` alone succeeds even when runtime state cannot
/// be opened, so a read-only listing is required as well.
pub async fn probe(msb: &str) -> Result<()> {
    probe_command(msb, &["--version"]).await?;
    probe_command(msb, &["list", "--quiet"]).await
}

async fn probe_command(msb: &str, arguments: &[&str]) -> Result<()> {
    let child = Command::new(msb)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            Error::unavailable(format!(
                "microsandbox runtime {msb} is not available: {error}"
            ))
        })?;
    let output = timeout(PROBE_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| Error::unavailable(format!("microsandbox runtime {msb} did not respond")))?
        .map_err(|error| {
            Error::unavailable(format!("cannot query microsandbox runtime: {error}"))
        })?;
    if !output.status.success() {
        return Err(Error::unavailable(format!(
            "microsandbox runtime {msb} is not ready: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// Why an active VM was stopped before its script completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunInterruption {
    Cancelled,
    Shutdown,
}

/// One executed sandbox phase.
#[derive(Debug)]
pub struct SandboxRun {
    pub timed_out: bool,
    pub interruption: Option<RunInterruption>,
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// One fresh microVM request with separate brief and exchange mounts.
pub struct SandboxRequest<'a> {
    pub msb: &'a str,
    pub name: &'a str,
    pub image: &'a str,
    pub max_duration_seconds: u64,
    pub brief_dir: &'a Path,
    pub exchange_dir: &'a Path,
    pub environment: &'a [(&'a str, String)],
    pub script: &'a str,
}

/// Run one fresh microVM until it finishes, times out, or is stopped.
///
/// The host timeout matches the configured maximum duration. The exact VM name
/// is supplied by the durable job record, and no GitHub credential is passed.
/// Dropping the killed child uses `kill_on_drop`; removing the exact VM is the
/// caller's next step.
pub async fn run(
    request: SandboxRequest<'_>,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<SandboxRun> {
    if cancel.is_cancelled() {
        return Ok(interrupted(
            RunInterruption::Cancelled,
            request.name,
            "the Task was cancelled",
        ));
    }
    if shutdown.is_cancelled() {
        return Ok(interrupted(
            RunInterruption::Shutdown,
            request.name,
            "the daemon is shutting down",
        ));
    }

    let brief_mount = format!("{}:{BRIEF_GUEST_DIR}:ro", path_text(request.brief_dir)?);
    let exchange_mount = format!("{}:{EXCHANGE_GUEST_DIR}", path_text(request.exchange_dir)?);
    let duration = format!("{}s", request.max_duration_seconds);
    let script_path = format!("{BRIEF_GUEST_DIR}/{}", request.script);

    let mut command = Command::new(request.msb);
    command
        .arg("run")
        .arg("--name")
        .arg(request.name)
        .arg("--max-duration")
        .arg(&duration)
        .arg("--no-tty")
        .arg("--quiet")
        .arg("--mount-dir")
        .arg(&brief_mount)
        .arg("--mount-dir")
        .arg(&exchange_mount)
        .arg("--env")
        .arg(format!("USINE_BRIEF={BRIEF_GUEST_DIR}"))
        .arg("--env")
        .arg(format!("USINE_EXCHANGE={EXCHANGE_GUEST_DIR}"))
        .arg("--env")
        .arg(format!("USINE_WORK={WORK_GUEST_DIR}"));
    for (key, value) in request.environment {
        command.arg("--env").arg(format!("{key}={value}"));
    }
    command
        .arg(request.image)
        .arg("--")
        .arg("/bin/bash")
        .arg(script_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Err(Error::unavailable(format!(
                "cannot start microsandbox {}: {error}",
                request.name
            )));
        }
    };
    let Some(stdout) = child.stdout.take() else {
        return Err(Error::internal(format!(
            "microsandbox {} has no captured stdout",
            request.name
        )));
    };
    let Some(stderr) = child.stderr.take() else {
        return Err(Error::internal(format!(
            "microsandbox {} has no captured stderr",
            request.name
        )));
    };
    let stdout_capture = capture_handle();
    let stderr_capture = capture_handle();
    let stdout_reader = tokio::spawn(capture_progressive(
        stdout,
        MAX_DIAGNOSTIC_BYTES,
        Arc::clone(&stdout_capture),
    ));
    let stderr_reader = tokio::spawn(capture_progressive(
        stderr,
        MAX_DIAGNOSTIC_BYTES,
        Arc::clone(&stderr_capture),
    ));

    enum SandboxEnd {
        Finished(std::io::Result<std::process::ExitStatus>),
        TimedOut,
        Interrupted(RunInterruption),
    }
    let end = tokio::select! {
        biased;
        _ = cancel.cancelled() => SandboxEnd::Interrupted(RunInterruption::Cancelled),
        _ = shutdown.cancelled() => SandboxEnd::Interrupted(RunInterruption::Shutdown),
        status = child.wait() => SandboxEnd::Finished(status),
        _ = tokio::time::sleep(Duration::from_secs(request.max_duration_seconds)) => {
            SandboxEnd::TimedOut
        }
    };

    if matches!(end, SandboxEnd::TimedOut | SandboxEnd::Interrupted(_)) {
        let _ = child.start_kill();
        let _ = timeout(REMOVAL_TIMEOUT, child.wait()).await;
    }
    let (stdout, stderr) = tokio::join!(
        finish_capture(stdout_reader, &stdout_capture),
        finish_capture(stderr_reader, &stderr_capture),
    );
    let stdout = stdout.map_err(|error| {
        Error::internal(format!(
            "microsandbox {} failed to capture stdout: {error}",
            request.name
        ))
    })?;
    let stderr = stderr.map_err(|error| {
        Error::internal(format!(
            "microsandbox {} failed to capture stderr: {error}",
            request.name
        ))
    })?;

    match end {
        SandboxEnd::Finished(Ok(status)) => Ok(SandboxRun {
            timed_out: false,
            interruption: None,
            success: status.success(),
            exit_code: status.code(),
            stdout,
            stderr,
        }),
        SandboxEnd::Finished(Err(error)) => Err(Error::internal(format!(
            "microsandbox {} failed to run: {error}",
            request.name
        ))),
        SandboxEnd::TimedOut => Ok(SandboxRun {
            timed_out: true,
            interruption: None,
            success: false,
            exit_code: None,
            stdout,
            stderr,
        }),
        SandboxEnd::Interrupted(reason) => Ok(SandboxRun {
            timed_out: false,
            interruption: Some(reason),
            success: false,
            exit_code: None,
            stdout,
            stderr,
        }),
    }
}

fn interrupted(reason: RunInterruption, name: &str, message: &str) -> SandboxRun {
    SandboxRun {
        timed_out: false,
        interruption: Some(reason),
        success: false,
        exit_code: None,
        stdout: String::new(),
        stderr: format!("microsandbox {name} stopped: {message}"),
    }
}

#[derive(Debug, Default)]
struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
}

fn capture_handle() -> Arc<Mutex<Capture>> {
    Arc::new(Mutex::new(Capture::default()))
}

fn capture_text(capture: &Arc<Mutex<Capture>>) -> String {
    let capture = capture
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut text = String::from_utf8_lossy(&capture.bytes).trim().to_owned();
    if capture.truncated {
        text.push('…');
    }
    text
}

/// Keep the first bounded bytes while continuing to drain the stream.
///
/// Draining prevents a verbose VM from blocking on a full pipe after the
/// diagnostic limit is reached, including when the run is later stopped.
async fn capture_progressive<R>(
    mut reader: R,
    limit: usize,
    capture: Arc<Mutex<Capture>>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
{
    let mut chunk = [0_u8; 8192];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        let mut capture = capture
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let remaining = limit.saturating_sub(capture.bytes.len());
        let stored = read.min(remaining);
        capture.bytes.extend_from_slice(&chunk[..stored]);
        if stored < read {
            capture.truncated = true;
        }
    }
}

async fn finish_capture(
    mut reader: JoinHandle<std::io::Result<()>>,
    capture: &Arc<Mutex<Capture>>,
) -> std::io::Result<String> {
    match timeout(CAPTURE_DRAIN_TIMEOUT, &mut reader).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(error))) => return Err(error),
        Ok(Err(error)) => {
            return Err(std::io::Error::other(format!(
                "captured stream task failed: {error}"
            )));
        }
        Err(_) => reader.abort(),
    }
    Ok(capture_text(capture))
}

pub(crate) async fn capture_bounded<R>(reader: R, limit: usize) -> std::io::Result<(Vec<u8>, bool)>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let read_limit = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    let mut limited = reader.take(read_limit);
    let mut bytes = Vec::new();
    limited.read_to_end(&mut bytes).await?;
    let truncated = bytes.len() > limit;
    if truncated {
        bytes.truncate(limit);
    }
    let mut rest = limited.into_inner();
    let mut sink = tokio::io::sink();
    tokio::io::copy(&mut rest, &mut sink).await?;
    Ok((bytes, truncated))
}

/// Remove one exact VM. No wildcard or label sweep is used. The operation is
/// bounded so a wedged runtime cannot hold the job open indefinitely.
///
/// A genuine `error: sandbox not found: <name>` response confirms that this
/// exact VM is absent. Any other unsuccessful response remains a cleanup error.
pub async fn remove(msb: &str, name: &str) -> Result<()> {
    let child = Command::new(msb)
        .args(["rm", "-f", name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| Error::internal(format!("cannot run microsandbox removal: {error}")))?;
    let output = match timeout(REMOVAL_TIMEOUT, child.wait_with_output()).await {
        Ok(result) => result.map_err(|error| {
            Error::internal(format!("cannot run microsandbox removal: {error}"))
        })?,
        Err(_) => {
            return Err(Error::internal(format!(
                "microsandbox removal for {name} did not finish"
            )));
        }
    };
    if !output.status.success() && !is_missing_sandbox(&output.stderr, name) {
        return Err(Error::internal(format!(
            "cannot remove microsandbox {name}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

fn is_missing_sandbox(stderr: &[u8], name: &str) -> bool {
    std::str::from_utf8(stderr)
        .map(|stderr| stderr.trim() == format!("error: sandbox not found: {name}"))
        .unwrap_or(false)
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| Error::internal(format!("{} is not UTF-8", path.display())))
}

#[cfg(test)]
mod tests {
    use super::is_missing_sandbox;

    #[test]
    fn treats_only_the_exact_missing_name_as_absent() {
        assert!(is_missing_sandbox(
            b"error: sandbox not found: vm-1\n",
            "vm-1"
        ));
        assert!(!is_missing_sandbox(
            b"error: sandbox not found: vm-2\n",
            "vm-1"
        ));
        assert!(!is_missing_sandbox(
            b"error: sandbox not found: vm-1\nmore detail",
            "vm-1"
        ));
        assert!(!is_missing_sandbox(b"sandbox not found: vm-1", "vm-1"));
        assert!(!is_missing_sandbox(b"error: removal failed", "vm-1"));
    }
}
