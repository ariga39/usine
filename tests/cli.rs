use std::fs::{self, File};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use assert_cmd::Command as CargoCommand;
use nix::sys::signal::{Signal, kill};
use nix::sys::stat::{Mode, umask};
use nix::unistd::Pid;
use predicates::prelude::*;
use serde_json::{Value, json};
use tempfile::TempDir;

const USINE: &str = env!("CARGO_BIN_EXE_usine");
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

struct Daemon {
    child: Child,
    state: PathBuf,
    log: PathBuf,
}

impl Daemon {
    fn start(state: &Path) -> Self {
        Self::start_with_env(state, &[])
    }

    fn start_with_env(state: &Path, environment: &[(&str, &str)]) -> Self {
        let log = state.with_extension("daemon.log");
        let file = File::create(&log).expect("daemon log");
        let mut command = Command::new(USINE);
        command
            .arg("--state-dir")
            .arg(state)
            .arg("daemon")
            .envs(environment.iter().copied())
            .stdout(Stdio::null())
            .stderr(Stdio::from(file));
        // SAFETY: the closure only changes the child's umask before exec.
        unsafe {
            command.pre_exec(|| {
                let _ = umask(Mode::empty());
                Ok(())
            });
        }
        let child = command.spawn().expect("start usine daemon");
        let mut daemon = Self {
            child,
            state: state.to_path_buf(),
            log,
        };
        daemon.wait_until_ready();
        daemon
    }

    fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().expect("inspect daemon") {
                panic!("daemon exited with {status}:\n{}", self.log_text());
            }
            let output = cli(&self.state, &["repository", "get", "1"])
                .output()
                .expect("probe daemon");
            if output.status.success()
                || String::from_utf8_lossy(&output.stderr).contains("does not exist")
            {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "daemon did not become ready:\nstdout: {}\nstderr: {}\nlog: {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                    self.log_text()
                );
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn shutdown(mut self) -> ExitStatus {
        self.signal(Signal::SIGTERM);
        self.child.wait().expect("wait for daemon shutdown")
    }

    fn kill(mut self) -> ExitStatus {
        self.child.kill().expect("kill daemon");
        self.child.wait().expect("wait for killed daemon")
    }

    fn signal(&self, signal: Signal) {
        let pid = Pid::from_raw(i32::try_from(self.child.id()).expect("daemon pid"));
        kill(pid, signal).expect("signal daemon");
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn cli(state: &Path, arguments: &[&str]) -> CargoCommand {
    cli_in(state, None, arguments)
}

fn cli_in(state: &Path, cwd: Option<&Path>, arguments: &[&str]) -> CargoCommand {
    let mut command = CargoCommand::cargo_bin("usine").expect("usine binary");
    command.arg("--state-dir").arg(state).args(arguments);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command
}

fn run_json(state: &Path, arguments: &[&str]) -> Value {
    run_json_in(state, None, arguments)
}

fn run_json_in(state: &Path, cwd: Option<&Path>, arguments: &[&str]) -> Value {
    let output = cli_in(state, cwd, arguments)
        .output()
        .expect("run usine CLI");
    assert!(
        output.status.success(),
        "CLI failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "CLI did not return JSON: {error}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn state_directory(temporary: &TempDir) -> PathBuf {
    let state = temporary.path().join("state");
    fs::create_dir_all(&state).expect("state directory");
    state
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path)
        .expect("path metadata")
        .permissions()
        .mode()
        & 0o777
}

fn git(path: &Path, arguments: &[&str]) {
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
}

fn init_repository(path: &Path) {
    fs::create_dir_all(path).expect("repository directory");
    git(path, &["init", "-q"]);
    git(path, &["config", "user.name", "Usine Test"]);
    git(path, &["config", "user.email", "usine@example.invalid"]);
    fs::write(path.join("README.md"), "usine\n").expect("repository file");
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
}

#[test]
fn daemon_owns_the_state_directory_and_recovers_stale_sockets() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let socket = state.join("usine.sock");
    let state_mode = mode(&state);

    let stale = UnixListener::bind(&socket).expect("stale socket");
    drop(stale);
    assert!(socket.exists(), "the stale socket must remain on disk");

    let daemon = Daemon::start(&state);
    let metadata = fs::symlink_metadata(&socket).expect("socket metadata");
    assert!(metadata.file_type().is_socket());
    assert_eq!(mode(&socket), 0o600);
    assert_eq!(
        mode(&state),
        state_mode,
        "the daemon must leave an existing state directory mode unchanged"
    );

    CargoCommand::cargo_bin("usine")
        .expect("usine binary")
        .arg("--state-dir")
        .arg(&state)
        .arg("daemon")
        .assert()
        .failure()
        .stderr(predicate::str::contains("already running"));

    let status = daemon.shutdown();
    assert!(
        status.success(),
        "SIGTERM must shut the daemon down cleanly"
    );
    assert!(!socket.exists(), "clean shutdown removes the socket");

    let daemon = Daemon::start(&state);
    let status = daemon.kill();
    assert!(!status.success(), "SIGKILL terminates the daemon");
    assert!(socket.exists(), "SIGKILL leaves a stale socket");

    let daemon = Daemon::start(&state);
    assert!(daemon.shutdown().success());
}

#[test]
fn daemon_creates_private_state_under_permissive_launch_mask() {
    let temporary = TempDir::new().expect("temp directory");
    let state = temporary.path().join("state");
    assert!(!state.exists());

    let daemon = Daemon::start(&state);
    assert_eq!(mode(&state), 0o700);
    assert_eq!(mode(&state.join("usine.sock")), 0o600);
    assert!(state.join("usine-v3.sqlite").is_file());

    assert!(daemon.shutdown().success());
}

#[test]
fn linked_worktrees_share_one_repository_identity() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("main");
    let worktree_path = temporary.path().join("linked");
    init_repository(&repository_path);
    let worktree = worktree_path.to_str().expect("UTF-8 worktree path");
    git(
        &repository_path,
        &["worktree", "add", "-q", "--detach", worktree, "HEAD"],
    );

    let daemon = Daemon::start(&state);
    let main = run_json_in(
        &state,
        Some(temporary.path()),
        &["repository", "register", "main"],
    );
    let linked = run_json(
        &state,
        &[
            "repository",
            "register",
            worktree_path.to_str().expect("UTF-8 worktree path"),
        ],
    );
    assert_eq!(main["id"], linked["id"]);
    assert_eq!(main["common_dir"], linked["common_dir"]);

    let id = main["id"].as_i64().expect("repository identifier");
    let id = id.to_string();
    let fetched = run_json(&state, &["repository", "get", &id]);
    assert_eq!(fetched, main);

    assert!(daemon.shutdown().success());
}

#[test]
fn tasks_admit_cancel_and_survive_daemon_restart() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state);
    let repository = run_json_in(
        &state,
        Some(temporary.path()),
        &["repository", "register", "repository"],
    );
    let repository_id = repository["id"].as_i64().expect("repository identifier");
    let repository_id = repository_id.to_string();

    let task = run_json(
        &state,
        &[
            "task",
            "admit",
            "--repository",
            &repository_id,
            "--base-sha",
            SHA,
            "--acceptance",
            "build passes",
            "--acceptance",
            "tests pass",
        ],
    );
    assert_eq!(task["status"], "admitted");
    assert_eq!(task["base_sha"], SHA);
    assert_eq!(task["acceptance"], json!(["build passes", "tests pass"]));
    let task_id = task["id"].as_i64().expect("task identifier");
    let task_id = task_id.to_string();
    assert_eq!(run_json(&state, &["task", "get", &task_id]), task);

    let without_acceptance = run_json(
        &state,
        &[
            "task",
            "admit",
            "--repository",
            &repository_id,
            "--base-sha",
            SHA,
        ],
    );
    assert_eq!(without_acceptance["acceptance"], json!([]));
    assert_eq!(without_acceptance["status"], "admitted");
    let second_id = without_acceptance["id"]
        .as_i64()
        .expect("task identifier")
        .to_string();

    let invalid_shas = [
        SHA[..39].to_owned(),
        format!("{SHA}0"),
        SHA.to_uppercase(),
        format!("g{}", &SHA[1..]),
        String::new(),
    ];
    for invalid in invalid_shas {
        cli(
            &state,
            &[
                "task",
                "admit",
                "--repository",
                &repository_id,
                "--base-sha",
                &invalid,
            ],
        )
        .assert()
        .failure()
        .stderr(predicate::str::contains("lowercase hexadecimal"));
    }

    cli(
        &state,
        &[
            "task",
            "admit",
            "--repository",
            &repository_id,
            "--base-sha",
            SHA,
            "--acceptance",
            "   ",
        ],
    )
    .assert()
    .failure()
    .stderr(predicate::str::contains(
        "acceptance items must not be empty",
    ));

    let cancelled = run_json(&state, &["task", "cancel", &task_id]);
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(
        cancelled["acceptance"],
        json!(["build passes", "tests pass"])
    );
    assert_eq!(run_json(&state, &["task", "get", &task_id]), cancelled);

    cli(&state, &["task", "cancel", &task_id])
        .assert()
        .failure()
        .stderr(predicate::str::contains("already cancelled"));

    assert!(daemon.shutdown().success());
    let daemon = Daemon::start(&state);

    let fetched = run_json(&state, &["task", "get", &task_id]);
    assert_eq!(fetched["status"], "cancelled");
    assert_eq!(fetched["acceptance"], json!(["build passes", "tests pass"]));
    assert_eq!(
        run_json(&state, &["task", "get", &second_id])["status"],
        "admitted"
    );
    assert_eq!(
        run_json(&state, &["repository", "get", &repository_id]),
        repository
    );
    assert!(state.join("usine-v3.sqlite").is_file());
    assert!(!state.join("usine.sqlite").exists());

    assert!(daemon.shutdown().success());
}

#[test]
fn cli_fails_fast_without_a_running_daemon() {
    let temporary = TempDir::new().expect("temp directory");
    let state = temporary.path().join("state");

    cli(&state, &["repository", "get", "1"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("usine daemon is not running"));
}

const FAKE_MSB: &str = r#"#!/bin/sh
set -eu
log="${USINE_FAKE_MSB_LOG:?}"
cmd="$1"
shift
case "$cmd" in
  doctor)
    printf 'doctor\n' >> "$log"
    if [ "${USINE_FAKE_MSB_DOCTOR_FAIL:-0}" = "1" ]; then
      echo "doctor failed" >&2
      exit 1
    fi
    ;;
  create)
    name=
    while [ $# -gt 0 ]; do
      if [ "$1" = "--name" ]; then name="$2"; shift 2; else shift; fi
    done
    printf 'create %s\n' "$name" >> "$log"
    ;;
  exec)
    previous=
    while [ $# -gt 0 ]; do
      if [ "$1" = "--" ]; then break; fi
      previous="$1"
      shift
    done
    printf 'exec-start %s\n' "$previous" >> "$log"
    sleep "${USINE_FAKE_MSB_EXEC_SLEEP:-0}"
    printf 'exec-end %s\n' "$previous" >> "$log"
    ;;
  copy)
    if [ "$1" = "--quiet" ]; then shift; fi
    src="$1"
    dest="$2"
    printf 'copy %s\n' "$src" >> "$log"
    if [ -n "${USINE_FAKE_MSB_CANDIDATE:-}" ]; then
      cp "$USINE_FAKE_MSB_CANDIDATE" "$dest"
    else
      exit 1
    fi
    ;;
  remove)
    name=
    for argument in "$@"; do name="$argument"; done
    printf 'remove %s\n' "$name" >> "$log"
    if [ "${USINE_FAKE_MSB_REMOVE_FAIL:-0}" = "1" ]; then
      echo "remove failed" >&2
      exit 1
    fi
    ;;
esac
"#;

fn write_fake_msb(root: &Path) -> (PathBuf, PathBuf) {
    let script = root.join("fake-msb");
    let log = root.join("fake-msb.log");
    fs::write(&script, FAKE_MSB).expect("fake msb");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("fake msb mode");
    (script, log)
}

fn start_fake_daemon(state: &Path, script: &Path, log: &Path, extra: &[(&str, &str)]) -> Daemon {
    let script = script.to_str().expect("fake script path");
    let log = log.to_str().expect("fake log path");
    let mut environment = vec![("USINE_MSB", script), ("USINE_FAKE_MSB_LOG", log)];
    environment.extend_from_slice(extra);
    Daemon::start_with_env(state, &environment)
}

fn git_stdout(path: &Path, arguments: &[&str]) -> String {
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

fn candidate_bundle(temporary: &TempDir, repository: &Path) -> (String, PathBuf) {
    let guest = temporary.path().join("candidate");
    let output = Command::new("git")
        .args(["clone", "-q"])
        .arg(repository)
        .arg(&guest)
        .output()
        .expect("clone repository");
    assert!(
        output.status.success(),
        "clone failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    git(&guest, &["config", "user.name", "Usine Test"]);
    git(&guest, &["config", "user.email", "usine@example.invalid"]);
    fs::write(guest.join("candidate.txt"), "candidate\n").expect("candidate file");
    git(&guest, &["add", "."]);
    git(&guest, &["commit", "-qm", "candidate"]);
    let sha = git_stdout(&guest, &["rev-parse", "HEAD"]);
    let bundle = temporary.path().join("candidate.bundle");
    git(
        &guest,
        &[
            "bundle",
            "create",
            bundle.to_str().expect("bundle path"),
            "HEAD",
        ],
    );
    (sha, bundle)
}

fn wait_for(mut probe: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if probe() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("condition was not met before the deadline");
}

fn wait_for_task(state: &Path, task_id: &str) -> Value {
    let mut last = Value::Null;
    wait_for(|| {
        last = run_json(state, &["task", "get", task_id]);
        !matches!(
            last["status"].as_str(),
            Some("admitted" | "running" | "checking")
        )
    });
    last
}

fn wait_for_log(log: &Path, needle: &str) {
    wait_for(|| {
        fs::read_to_string(log)
            .map(|text| text.contains(needle))
            .unwrap_or(false)
    });
}

fn durable_id(value: &Value) -> String {
    value["id"]
        .as_i64()
        .expect("durable identifier")
        .to_string()
}

fn register_repository(state: &Path, cwd: Option<&Path>, path: &str) -> Value {
    run_json_in(state, cwd, &["repository", "register", path])
}

fn configure_repository(
    state: &Path,
    repository_id: &str,
    image: &str,
    project_check: &str,
    acceptance_checks: &[&str],
    extra: &[&str],
) -> Value {
    let mut arguments = vec![
        "repository",
        "configure",
        repository_id,
        "--image",
        image,
        "--project-check",
        project_check,
    ];
    for check in acceptance_checks {
        arguments.push("--acceptance-check");
        arguments.push(check);
    }
    arguments.extend_from_slice(extra);
    run_json(state, &arguments)
}

fn admit_task(state: &Path, repository_id: &str, base_sha: &str, acceptance: &[&str]) -> Value {
    let mut arguments = vec![
        "task",
        "admit",
        "--repository",
        repository_id,
        "--base-sha",
        base_sha,
    ];
    for item in acceptance {
        arguments.push("--acceptance");
        arguments.push(item);
    }
    run_json(state, &arguments)
}

#[test]
fn repository_configuration_updates_future_activations() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state);
    let repository = register_repository(&state, Some(temporary.path()), "repository");
    let id = durable_id(&repository);

    let configured = configure_repository(
        &state,
        &id,
        "usine-v3-opencode:arm64",
        "cargo test",
        &["cargo clippy"],
        &[
            "--max-duration",
            "30m",
            "--network-config",
            "/protected/network.yaml",
            "--secret-config",
            "/protected/secrets.yaml",
        ],
    );
    assert_eq!(configured["config"]["image"], "usine-v3-opencode:arm64");
    assert_eq!(configured["config"]["project_check"], "cargo test");
    assert_eq!(
        configured["config"]["acceptance_checks"],
        json!(["cargo clippy"])
    );
    assert_eq!(
        configured["config"]["network_config"],
        "/protected/network.yaml"
    );
    assert_eq!(
        configured["config"]["secret_config"],
        "/protected/secrets.yaml"
    );

    let updated = configure_repository(&state, &id, "usine-v3-spike:arm64", "make check", &[], &[]);
    assert_eq!(updated["config"]["image"], "usine-v3-spike:arm64");
    assert_eq!(updated["config"]["acceptance_checks"], json!([]));
    assert_eq!(updated["config"]["network_config"], Value::Null);

    cli(
        &state,
        &[
            "repository",
            "configure",
            &id,
            "--image",
            "image",
            "--project-check",
            "   ",
        ],
    )
    .assert()
    .failure()
    .stderr(predicate::str::contains("project check must not be empty"));

    assert!(daemon.shutdown().success());
    let daemon = Daemon::start(&state);
    assert_eq!(run_json(&state, &["repository", "get", &id]), updated);
    assert!(daemon.shutdown().success());
}

#[test]
fn freezes_the_candidate_before_running_checks_in_a_fresh_vm() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base = git_stdout(&repository_path, &["rev-parse", "HEAD"]);
    let (candidate, bundle) = candidate_bundle(&temporary, &repository_path);
    let (script, log) = write_fake_msb(temporary.path());

    let daemon = start_fake_daemon(
        &state,
        &script,
        &log,
        &[(
            "USINE_FAKE_MSB_CANDIDATE",
            bundle.to_str().expect("candidate bundle path"),
        )],
    );
    let repository = register_repository(&state, Some(temporary.path()), "repository");
    let repository_id = durable_id(&repository);
    configure_repository(
        &state,
        &repository_id,
        "usine-v3-opencode:arm64",
        "cargo test",
        &["cargo clippy"],
        &[],
    );
    let task = admit_task(&state, &repository_id, &base, &[]);
    let task_id = durable_id(&task);
    let checked = wait_for_task(&state, &task_id);
    assert_eq!(checked["status"], "checked");
    assert_eq!(checked["activation"]["candidate_sha"], candidate);
    let checks = checked["activation"]["checks"]
        .as_array()
        .expect("check results");
    assert_eq!(checks.len(), 2);
    assert!(checks.iter().all(|check| check["passed"] == true));
    assert_eq!(checks[0]["name"], "project");
    assert_eq!(checks[1]["name"], "acceptance[1]");

    let activation_id = checked["activation"]["id"]
        .as_i64()
        .expect("activation identifier");
    assert_eq!(
        git_stdout(
            &repository_path,
            &[
                "rev-parse",
                &format!("refs/usine/activations/{activation_id}")
            ]
        ),
        candidate
    );

    let text = fs::read_to_string(&log).expect("fake log");
    let implementer_create = text.find("-implementer").expect("implementer create");
    let verifier_create = text.find("-verifier").expect("verifier create");
    let first_remove = text.find("remove ").expect("implementer removal");
    assert!(implementer_create < first_remove);
    assert!(first_remove < verifier_create);

    assert!(daemon.shutdown().success());
}

#[test]
fn missing_base_fails_without_a_vm_and_lets_the_next_task_run() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base = git_stdout(&repository_path, &["rev-parse", "HEAD"]);
    let (_, bundle) = candidate_bundle(&temporary, &repository_path);
    let (script, log) = write_fake_msb(temporary.path());
    let daemon = start_fake_daemon(
        &state,
        &script,
        &log,
        &[(
            "USINE_FAKE_MSB_CANDIDATE",
            bundle.to_str().expect("candidate bundle path"),
        )],
    );
    let repository = register_repository(&state, Some(temporary.path()), "repository");
    let repository_id = durable_id(&repository);
    configure_repository(&state, &repository_id, "image", "cargo test", &[], &[]);

    let missing = "f".repeat(40);
    let first_id = durable_id(&admit_task(&state, &repository_id, &missing, &[]));
    let second_id = durable_id(&admit_task(&state, &repository_id, &base, &[]));

    let failed = wait_for_task(&state, &first_id);
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["activation"], Value::Null);
    assert!(
        failed["error"]
            .as_str()
            .expect("actionable error")
            .contains("does not exist")
    );

    let checked = wait_for_task(&state, &second_id);
    assert_eq!(checked["status"], "checked");
    let text = fs::read_to_string(&log).expect("fake log");
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("create "))
            .count(),
        2,
        "only the valid task may launch an implementer and verifier VM:\n{text}"
    );
    assert!(daemon.shutdown().success());
}

#[test]
fn cancelling_an_active_task_removes_its_vm() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base = git_stdout(&repository_path, &["rev-parse", "HEAD"]);
    let (script, log) = write_fake_msb(temporary.path());
    let daemon = start_fake_daemon(
        &state,
        &script,
        &log,
        &[("USINE_FAKE_MSB_EXEC_SLEEP", "30")],
    );
    let repository = register_repository(&state, Some(temporary.path()), "repository");
    let repository_id = durable_id(&repository);
    configure_repository(&state, &repository_id, "image", "cargo test", &[], &[]);
    let task = admit_task(&state, &repository_id, &base, &[]);
    let task_id = durable_id(&task);
    wait_for_log(&log, "exec-start");

    let cancelled = run_json(&state, &["task", "cancel", &task_id]);
    assert_eq!(cancelled["status"], "cancelled");
    wait_for_log(&log, "remove ");
    wait_for(|| {
        let task = run_json(&state, &["task", "get", &task_id]);
        task["activation"]["status"] == "cancelled" && task["activation"]["vm_name"] == Value::Null
    });
    assert!(
        fs::read_to_string(&log)
            .expect("fake log")
            .contains("-implementer")
    );
    assert!(daemon.shutdown().success());
}

#[test]
fn restart_removes_only_the_exact_recorded_vm() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base = git_stdout(&repository_path, &["rev-parse", "HEAD"]);
    let (script, log) = write_fake_msb(temporary.path());
    let environment = [("USINE_FAKE_MSB_EXEC_SLEEP", "30")];
    let daemon = start_fake_daemon(&state, &script, &log, &environment);
    let repository = register_repository(&state, Some(temporary.path()), "repository");
    let repository_id = durable_id(&repository);
    configure_repository(&state, &repository_id, "image", "cargo test", &[], &[]);
    let task = admit_task(&state, &repository_id, &base, &[]);
    let task_id = durable_id(&task);
    wait_for_log(&log, "exec-start");
    let started = fs::read_to_string(&log).expect("fake log");
    let vm_name = started
        .lines()
        .find_map(|line| line.strip_prefix("create "))
        .expect("created VM")
        .to_owned();
    let _ = daemon.kill();

    let daemon = start_fake_daemon(&state, &script, &log, &environment);
    let text = fs::read_to_string(&log).expect("fake log");
    assert!(
        text.contains(&format!("remove {vm_name}")),
        "restart must remove the exact recorded VM {vm_name}"
    );
    let interrupted = run_json(&state, &["task", "get", &task_id]);
    assert_eq!(interrupted["status"], "interrupted");
    assert!(daemon.shutdown().success());
}

#[test]
fn cleanup_failure_preserves_the_vm_and_blocks_the_repository() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base = git_stdout(&repository_path, &["rev-parse", "HEAD"]);
    let (script, log) = write_fake_msb(temporary.path());
    let daemon = start_fake_daemon(
        &state,
        &script,
        &log,
        &[("USINE_FAKE_MSB_REMOVE_FAIL", "1")],
    );
    let repository = register_repository(&state, Some(temporary.path()), "repository");
    let repository_id = durable_id(&repository);
    configure_repository(&state, &repository_id, "image", "cargo test", &[], &[]);
    let first_id = durable_id(&admit_task(&state, &repository_id, &base, &[]));
    wait_for(|| {
        let task = run_json(&state, &["task", "get", &first_id]);
        task["activation"]["status"] == "interrupted"
            && task["activation"]["vm_name"].as_str().is_some()
    });
    let interrupted = run_json(&state, &["task", "get", &first_id]);
    let vm_name = interrupted["activation"]["vm_name"]
        .as_str()
        .expect("preserved VM name")
        .to_owned();
    assert!(vm_name.contains("-implementer"));

    let second_id = durable_id(&admit_task(&state, &repository_id, &base, &[]));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        run_json(&state, &["task", "get", &second_id])["status"],
        "admitted"
    );
    let text = fs::read_to_string(&log).expect("fake log");
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("create "))
            .count(),
        1,
        "a repository with an outstanding VM must not start another task:\n{text}"
    );
    assert!(daemon.shutdown().success());
}

#[test]
fn serializes_tasks_for_one_repository_across_linked_worktrees() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    let linked_path = temporary.path().join("linked");
    init_repository(&repository_path);
    git(
        &repository_path,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked_path.to_str().expect("UTF-8 worktree path"),
            "HEAD",
        ],
    );
    let base = git_stdout(&repository_path, &["rev-parse", "HEAD"]);
    let (script, log) = write_fake_msb(temporary.path());
    let daemon = start_fake_daemon(&state, &script, &log, &[("USINE_FAKE_MSB_EXEC_SLEEP", "1")]);
    let main = register_repository(&state, Some(temporary.path()), "repository");
    let linked = register_repository(
        &state,
        Some(temporary.path()),
        linked_path.to_str().expect("UTF-8 worktree path"),
    );
    assert_eq!(durable_id(&main), durable_id(&linked));
    let main_id = durable_id(&main);
    let linked_id = durable_id(&linked);
    configure_repository(&state, &main_id, "image", "cargo test", &[], &[]);
    let first_id = durable_id(&admit_task(&state, &main_id, &base, &[]));
    let second_id = durable_id(&admit_task(&state, &linked_id, &base, &[]));
    assert_eq!(wait_for_task(&state, &first_id)["status"], "failed");
    assert_eq!(wait_for_task(&state, &second_id)["status"], "failed");

    let text = fs::read_to_string(&log).expect("fake log");
    let lines = text.lines().collect::<Vec<_>>();
    let first_end = lines
        .iter()
        .position(|line| line.starts_with("exec-end "))
        .expect("first exec end");
    let second_start = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("exec-start "))
        .nth(1)
        .map(|(index, _)| index)
        .expect("second exec start");
    assert!(
        first_end < second_start,
        "the second task must not start before the first finishes:\n{text}"
    );
    assert!(daemon.shutdown().success());
}

#[test]
fn different_repositories_run_concurrently() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let first_path = temporary.path().join("first");
    let second_path = temporary.path().join("second");
    init_repository(&first_path);
    init_repository(&second_path);
    let first_base = git_stdout(&first_path, &["rev-parse", "HEAD"]);
    let second_base = git_stdout(&second_path, &["rev-parse", "HEAD"]);
    let (script, log) = write_fake_msb(temporary.path());
    let daemon = start_fake_daemon(&state, &script, &log, &[("USINE_FAKE_MSB_EXEC_SLEEP", "2")]);
    let first = register_repository(&state, Some(temporary.path()), "first");
    let second = register_repository(
        &state,
        Some(temporary.path()),
        second_path.to_str().expect("UTF-8 repository path"),
    );
    for (repository, base) in [(&first, &first_base), (&second, &second_base)] {
        let id = durable_id(repository);
        configure_repository(&state, &id, "image", "cargo test", &[], &[]);
        admit_task(&state, &id, base, &[]);
    }
    wait_for(|| {
        fs::read_to_string(&log)
            .map(|text| {
                text.lines()
                    .filter(|line| line.starts_with("exec-start "))
                    .count()
                    >= 2
                    && text.lines().any(|line| line.starts_with("exec-end "))
            })
            .unwrap_or(false)
    });
    let text = fs::read_to_string(&log).expect("fake log");
    let lines = text.lines().collect::<Vec<_>>();
    let starts = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("exec-start "))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let first_end = lines
        .iter()
        .position(|line| line.starts_with("exec-end "))
        .expect("first exec end");
    assert!(
        starts[1] < first_end,
        "separate repositories must run concurrently:\n{text}"
    );
    assert!(daemon.shutdown().success());
}

#[test]
fn startup_resumes_admitted_tasks() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base = git_stdout(&repository_path, &["rev-parse", "HEAD"]);
    let (script, log) = write_fake_msb(temporary.path());

    let daemon = start_fake_daemon(
        &state,
        &script,
        &log,
        &[("USINE_FAKE_MSB_DOCTOR_FAIL", "1")],
    );
    let repository = register_repository(&state, Some(temporary.path()), "repository");
    let repository_id = durable_id(&repository);
    configure_repository(&state, &repository_id, "image", "cargo test", &[], &[]);
    let task = admit_task(&state, &repository_id, &base, &[]);
    let task_id = durable_id(&task);
    wait_for_log(&log, "doctor");
    assert_eq!(
        run_json(&state, &["task", "get", &task_id])["status"],
        "admitted"
    );
    assert!(
        !fs::read_to_string(&log)
            .expect("fake log")
            .contains("create ")
    );
    assert!(daemon.shutdown().success());

    let daemon = start_fake_daemon(&state, &script, &log, &[]);
    let completed = wait_for_task(&state, &task_id);
    assert_eq!(completed["status"], "failed");
    assert!(completed["activation"].is_object());
    assert!(
        fs::read_to_string(&log)
            .expect("fake log")
            .contains("exec-start")
    );
    assert!(daemon.shutdown().success());
}
