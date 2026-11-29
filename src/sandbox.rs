//! The `microsandbox` (`msb`) boundary: one ephemeral VM per phase.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::store::{CheckResult, SandboxConfig};

pub const EXCHANGE_MOUNT: &str = "/exchange";
pub const WORK_REPO: &str = "/work/repo";
pub const CANDIDATE_BUNDLE: &str = "/work/candidate.bundle";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
const OUTPUT_LIMIT: usize = 8_000;

#[derive(Clone)]
pub struct Msb {
    binary: PathBuf,
}

impl Msb {
    pub fn from_environment() -> Self {
        let binary = std::env::var_os("USINE_MSB")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("msb"));
        Self { binary }
    }

    pub async fn doctor(&self) -> Result<()> {
        let mut command = Command::new(&self.binary);
        command.arg("doctor");
        let output = run(command, &CancellationToken::new(), Some(COMMAND_TIMEOUT)).await?;
        if output.status.success() {
            Ok(())
        } else {
            Err(Error::unavailable(format!(
                "microsandbox is not ready: {}",
                stderr(&output)
            )))
        }
    }

    pub async fn create(
        &self,
        name: &str,
        config: &SandboxConfig,
        exchange: &Path,
        isolated: bool,
        environment: &[(String, String)],
        cancel: &CancellationToken,
    ) -> Result<()> {
        let mut command = Command::new(&self.binary);
        command
            .args(["create", "--quiet", "--name", name])
            .args(["--max-duration", &config.max_duration]);
        if isolated {
            command.arg("--no-net");
        } else {
            match &config.network_config {
                Some(network) => {
                    command.args(["--net-conf", network]);
                }
                None => {
                    command.arg("--no-net");
                }
            }
            if let Some(secret) = &config.secret_config {
                command.args(["--secret-conf", secret]);
            }
        }
        command
            .arg("-v")
            .arg(format!("{}:{}:ro", exchange.display(), EXCHANGE_MOUNT));
        for (key, value) in environment {
            command.arg("-e").arg(format!("{key}={value}"));
        }
        command.arg(&config.image);
        let output = run(command, cancel, Some(COMMAND_TIMEOUT)).await?;
        if output.status.success() {
            Ok(())
        } else {
            Err(Error::internal(format!(
                "cannot create sandbox {name}: {}",
                stderr(&output)
            )))
        }
    }

    pub async fn exec(
        &self,
        name: &str,
        workdir: &str,
        script: &str,
        cancel: &CancellationToken,
    ) -> Result<Output> {
        let mut command = Command::new(&self.binary);
        command
            .args(["exec", "--no-tty", "--no-stdin", "-w", workdir, name])
            .args(["--", "sh", "-lc", script]);
        run(command, cancel, None).await
    }

    pub async fn copy_from(
        &self,
        name: &str,
        guest: &str,
        host: &Path,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let host = host
            .to_str()
            .ok_or_else(|| Error::internal("host exchange path is not UTF-8"))?;
        let mut command = Command::new(&self.binary);
        command
            .arg("copy")
            .arg("--quiet")
            .arg(format!("{name}:{guest}"))
            .arg(host);
        let output = run(command, cancel, Some(COMMAND_TIMEOUT)).await?;
        if output.status.success() {
            Ok(())
        } else {
            Err(Error::internal(format!(
                "cannot copy {guest} from sandbox {name}: {}",
                stderr(&output)
            )))
        }
    }

    /// Force-remove exactly one named sandbox. A missing sandbox is already clean.
    pub async fn remove(&self, name: &str) -> Result<()> {
        let mut command = Command::new(&self.binary);
        command.args(["remove", "--force", name]);
        let output = run(command, &CancellationToken::new(), Some(COMMAND_TIMEOUT)).await?;
        if output.status.success() || stderr(&output).contains("sandbox not found") {
            Ok(())
        } else {
            Err(Error::internal(format!(
                "cannot remove sandbox {name}: {}",
                stderr(&output)
            )))
        }
    }
}

pub fn result(name: &str, command: &str, output: &Output) -> CheckResult {
    let mut text = String::new();
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    let text = text.trim();
    let text = if text.chars().count() > OUTPUT_LIMIT {
        format!("{}…", text.chars().take(OUTPUT_LIMIT).collect::<String>())
    } else {
        text.to_owned()
    };
    CheckResult {
        name: name.to_owned(),
        command: command.to_owned(),
        passed: output.status.success(),
        exit_code: output.status.code(),
        output: text,
    }
}

pub fn implementer_script(base_sha: &str, task_id: i64, seed_reference: &str) -> String {
    format!(
        r#"set -eu
test -f {EXCHANGE_MOUNT}/brief.md
rm -rf {WORK_REPO}
git init -q {WORK_REPO}
cd {WORK_REPO}
git fetch -q {EXCHANGE_MOUNT}/seed.bundle {seed_reference}:refs/heads/base
git checkout -q base
git config user.name "$GIT_AUTHOR_NAME"
git config user.email "$GIT_AUTHOR_EMAIL"
opencode run --auto "Read {EXCHANGE_MOUNT}/brief.md and implement task {task_id} in the current Git repository. Commit all changes with a descriptive message. Do not push and do not modify {EXCHANGE_MOUNT}."
test -z "$(git status --porcelain)"
test "$(git rev-parse HEAD)" != "{base_sha}"
git bundle create {CANDIDATE_BUNDLE} HEAD
"#
    )
}

pub fn verifier_setup_script(reference: &str) -> String {
    format!(
        r#"set -eu
rm -rf {WORK_REPO}
git init -q {WORK_REPO}
cd {WORK_REPO}
git fetch -q {EXCHANGE_MOUNT}/seed.bundle {reference}:refs/heads/candidate
git checkout -q candidate
"#
    )
}

pub fn phase_name(state_hash: &str, activation_id: i64, role: &str) -> String {
    format!("usine-{state_hash}-{activation_id}-{role}")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_owned()
}

async fn run(
    mut command: Command,
    cancel: &CancellationToken,
    timeout: Option<Duration>,
) -> Result<Output> {
    command.kill_on_drop(true);
    let output = command.output();
    let result = match timeout {
        Some(timeout) => {
            tokio::select! {
                _ = cancel.cancelled() => return Err(Error::cancelled("msb command cancelled")),
                result = tokio::time::timeout(timeout, output) => match result {
                    Ok(result) => result,
                    Err(_) => return Err(Error::internal("msb command timed out")),
                },
            }
        }
        None => {
            tokio::select! {
                _ = cancel.cancelled() => return Err(Error::cancelled("msb command cancelled")),
                result = output => result,
            }
        }
    };
    result.map_err(|error| Error::internal(format!("cannot run msb: {error}")))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn names_are_scoped_and_deterministic() {
        assert_eq!(
            phase_name("abc123", 9, "implementer"),
            "usine-abc123-9-implementer"
        );
        assert_eq!(
            phase_name("abc123", 9, "verifier"),
            "usine-abc123-9-verifier"
        );
    }

    #[test]
    fn scripts_seed_the_guest_from_the_exchange() {
        let implementer = implementer_script(
            "0123456789abcdef0123456789abcdef01234567",
            4,
            "refs/usine/seeds/seed-reference",
        );
        assert!(implementer.contains("/exchange/seed.bundle"));
        assert!(implementer.contains("refs/usine/seeds/seed-reference"));
        assert!(implementer.contains("git status --porcelain"));
        let verifier = verifier_setup_script("refs/usine/activations/4");
        assert!(verifier.contains("refs/usine/activations/4"));
    }
}
