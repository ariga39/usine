use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::model::CheckCommand;

const DEFAULT_TIMEOUT_SECONDS: u64 = 900;
const OUTPUT_LIMIT_BYTES: u64 = 64 * 1024;

pub struct CheckOutcome {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub stdout: String,
    pub stderr: String,
}

pub struct CheckRunner {
    groups: Vec<u32>,
}

impl Default for CheckRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl CheckRunner {
    pub fn new() -> Self {
        Self { groups: Vec::new() }
    }

    pub fn run(
        &mut self,
        check: &CheckCommand,
        working_directory: &Path,
        environment: &[(OsString, OsString)],
        logs: &Path,
        position: usize,
        cancelled: impl Fn() -> Result<bool>,
    ) -> Result<CheckOutcome> {
        let stdout_path = logs.join(format!("{position}-stdout.log"));
        let stderr_path = logs.join(format!("{position}-stderr.log"));
        let stdout = File::create(&stdout_path)?;
        let stderr = File::create(&stderr_path)?;
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(&check.command)
            .current_dir(working_directory)
            .env_clear()
            .envs(environment.iter().cloned())
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(|error| {
            Error::Validation(format!(
                "could not start check '{}': {error}",
                check.command
            ))
        })?;
        let id = child.id();
        let timeout = Duration::from_secs(check.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT_SECONDS));
        let deadline = Instant::now() + timeout;
        let (status, timed_out, cancelled) = wait_for(&mut child, deadline, cancelled)?;
        if timed_out || cancelled {
            terminate_group(id);
            let _ = child.wait();
        } else {
            self.groups.push(id);
        }
        let stdout = read_bounded(&stdout_path)?;
        let stderr = read_bounded(&stderr_path)?;
        Ok(CheckOutcome {
            exit_code: status.and_then(|status| status.code()),
            timed_out,
            cancelled,
            stdout,
            stderr,
        })
    }

    pub fn cleanup(&mut self) {
        if self.groups.is_empty() {
            return;
        }
        let groups = std::mem::take(&mut self.groups);
        for group in &groups {
            signal_group(*group, "TERM");
        }
        thread::sleep(Duration::from_millis(100));
        for group in &groups {
            signal_group(*group, "KILL");
        }
    }
}

impl Drop for CheckRunner {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn wait_for(
    child: &mut Child,
    deadline: Instant,
    cancelled: impl Fn() -> Result<bool>,
) -> Result<(Option<ExitStatus>, bool, bool)> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((Some(status), false, false));
        }
        if cancelled()? {
            return Ok((None, false, true));
        }
        if Instant::now() >= deadline {
            return Ok((None, true, false));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn terminate_group(group: u32) {
    signal_group(group, "TERM");
    thread::sleep(Duration::from_millis(100));
    signal_group(group, "KILL");
}

fn signal_group(group: u32, signal: &str) {
    let _ = Command::new("/bin/kill")
        .arg(format!("-{signal}"))
        .arg("--")
        .arg(format!("-{group}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn read_bounded(path: &Path) -> Result<String> {
    let file = fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(OUTPUT_LIMIT_BYTES).read_to_end(&mut bytes)?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if fs::metadata(path)?.len() > OUTPUT_LIMIT_BYTES {
        text.push_str("\n[output truncated]");
    }
    Ok(text)
}
