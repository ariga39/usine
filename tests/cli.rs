use std::fs::{self, File};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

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
        let log = state.join("daemon.log");
        let file = File::create(&log).expect("daemon log");
        let child = Command::new(USINE)
            .arg("--state-dir")
            .arg(state)
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::from(file))
            .spawn()
            .expect("start usine daemon");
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
            let output = cli(&self.state, &["repository", "get", "1"]);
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
        self.signal("TERM");
        self.child.wait().expect("wait for daemon shutdown")
    }

    fn kill(mut self) -> ExitStatus {
        self.child.kill().expect("kill daemon");
        self.child.wait().expect("wait for killed daemon")
    }

    fn signal(&self, signal: &str) {
        let status = Command::new("kill")
            .arg(format!("-{signal}"))
            .arg(self.child.id().to_string())
            .status()
            .expect("send signal to daemon");
        assert!(status.success(), "cannot send {signal} to daemon");
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn cli(state: &Path, arguments: &[&str]) -> Output {
    cli_in(state, None, arguments)
}

fn cli_in(state: &Path, cwd: Option<&Path>, arguments: &[&str]) -> Output {
    let mut command = Command::new(USINE);
    command.arg("--state-dir").arg(state).args(arguments);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command.output().expect("run usine CLI")
}

fn run_json(state: &Path, arguments: &[&str]) -> Value {
    run_json_in(state, None, arguments)
}

fn run_json_in(state: &Path, cwd: Option<&Path>, arguments: &[&str]) -> Value {
    let output = cli_in(state, cwd, arguments);
    assert_success(&output);
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "CLI did not return JSON: {error}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "CLI failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn state_directory(temporary: &TempDir) -> PathBuf {
    let state = temporary.path().join("state");
    fs::create_dir_all(&state).expect("state directory");
    state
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

    let stale = UnixListener::bind(&socket).expect("stale socket");
    drop(stale);
    assert!(socket.exists(), "the stale socket must remain on disk");

    let daemon = Daemon::start(&state);
    let metadata = fs::symlink_metadata(&socket).expect("socket metadata");
    assert!(metadata.file_type().is_socket());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);

    let second = Command::new(USINE)
        .arg("--state-dir")
        .arg(&state)
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("run a second daemon");
    assert!(
        !second.status.success(),
        "a second daemon must not start for the same state directory"
    );
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("already running"),
        "second daemon must report the ownership conflict: {}",
        String::from_utf8_lossy(&second.stderr)
    );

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
        let output = cli(
            &state,
            &[
                "task",
                "admit",
                "--repository",
                &repository_id,
                "--base-sha",
                &invalid,
            ],
        );
        assert!(
            !output.status.success(),
            "invalid SHA must be rejected: {invalid:?}"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("lowercase hexadecimal"),
            "invalid SHA error must name the contract: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let output = cli(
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
    );
    assert!(
        !output.status.success(),
        "empty acceptance must be rejected"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("acceptance items must not be empty"),
        "empty acceptance error: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let cancelled = run_json(&state, &["task", "cancel", &task_id]);
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(
        cancelled["acceptance"],
        json!(["build passes", "tests pass"])
    );
    assert_eq!(run_json(&state, &["task", "get", &task_id]), cancelled);

    let output = cli(&state, &["task", "cancel", &task_id]);
    assert!(
        !output.status.success(),
        "cancelling a cancelled task must be refused"
    );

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

    let output = cli(&state, &["repository", "get", "1"]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("usine daemon is not running"),
        "missing-daemon error: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
