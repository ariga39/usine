use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::timeout;

use crate::error::{Error, Result};

pub const MSB_ENVIRONMENT: &str = "USINE_MSB";
const BRIEF_GUEST_DIR: &str = "/usine/brief";
const EXCHANGE_GUEST_DIR: &str = "/usine/exchange";
const WORK_GUEST_DIR: &str = "/usine/work";
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const REMOVAL_TIMEOUT: Duration = Duration::from_secs(60);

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

/// One executed sandbox phase.
#[derive(Debug)]
pub struct SandboxRun {
    pub timed_out: bool,
    pub success: bool,
    pub exit_code: Option<i32>,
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

/// Run one fresh microVM.
///
/// The host timeout matches the configured maximum duration. The exact VM name
/// is supplied by the durable job record, and no GitHub credential is passed.
pub async fn run(request: SandboxRequest<'_>) -> Result<SandboxRun> {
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

    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Err(Error::unavailable(format!(
                "cannot start microsandbox {}: {error}",
                request.name
            )));
        }
    };

    match timeout(
        Duration::from_secs(request.max_duration_seconds),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(output)) => Ok(SandboxRun {
            timed_out: false,
            success: output.status.success(),
            exit_code: output.status.code(),
            stderr: truncate(String::from_utf8_lossy(&output.stderr).trim(), 8192),
        }),
        Ok(Err(error)) => Err(Error::internal(format!(
            "microsandbox {} failed to run: {error}",
            request.name
        ))),
        Err(_) => Ok(SandboxRun {
            timed_out: true,
            success: false,
            exit_code: None,
            stderr: format!(
                "microsandbox {} exceeded its maximum duration",
                request.name
            ),
        }),
    }
}

/// Remove one exact VM. No wildcard or label sweep is used. The operation is
/// bounded so a wedged runtime cannot hold the job open indefinitely.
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
    if !output.status.success() {
        return Err(Error::internal(format!(
            "cannot remove microsandbox {name}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| Error::internal(format!("{} is not UTF-8", path.display())))
}

fn truncate(value: impl Into<String>, limit: usize) -> String {
    let value = value.into();
    if value.len() <= limit {
        return value;
    }
    let mut end = limit;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}
