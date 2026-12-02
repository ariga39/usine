use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};
use tempfile::TempDir;
use usine::store::{
    self, CheckFact, CodeJobStatus, DATABASE_FILE, DeliverySettings, PullRequestFact, TaskStatus,
};

const USINE: &str = env!("CARGO_BIN_EXE_usine");
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

struct Daemon {
    child: Child,
    state: PathBuf,
    log: PathBuf,
}

impl Daemon {
    fn start(state: &Path) -> Self {
        Self::start_with_args(state, &[])
    }

    fn start_with_args(state: &Path, args: &[&str]) -> Self {
        let log = state.with_extension("daemon.log");
        if let Some(parent) = log.parent() {
            fs::create_dir_all(parent).expect("daemon log parent");
        }
        let log_file = File::create(&log).expect("daemon log");
        let child = spawn_daemon(state, &log_file, args);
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
            let output = usine(&self.state, &["repository", "get", "1"])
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
        self.stop_with(Signal::SIGTERM)
    }

    fn interrupt(mut self) -> ExitStatus {
        self.stop_with(Signal::SIGINT)
    }

    fn stop_with(&mut self, signal: Signal) -> ExitStatus {
        let pid = Pid::from_raw(i32::try_from(self.child.id()).expect("daemon pid"));
        kill(pid, signal).expect("signal daemon");
        match wait_for_exit(&mut self.child, Duration::from_secs(10)) {
            Some(status) => status,
            None => {
                let _ = self.child.kill();
                panic!("daemon did not stop:\n{}", self.log_text());
            }
        }
    }

    fn kill(mut self) -> ExitStatus {
        self.child.kill().expect("kill daemon");
        self.child.wait().expect("wait for killed daemon")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_daemon(state: &Path, stderr: &File, args: &[&str]) -> Child {
    Command::new(USINE)
        .arg("--state-dir")
        .arg(state)
        .arg("daemon")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr.try_clone().expect("clone daemon log")))
        .spawn()
        .expect("start usine daemon")
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("inspect process") {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn usine(state: &Path, arguments: &[&str]) -> Command {
    usine_in(state, None, arguments)
}

fn usine_in(state: &Path, cwd: Option<&Path>, arguments: &[&str]) -> Command {
    let mut command = Command::new(USINE);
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
    success(usine_in(state, cwd, arguments).output().expect("run usine"))
}

fn request_json(state: &Path, method: &str, path: &str, body: Option<Value>) -> Value {
    let body = body.map(|value| value.to_string()).unwrap_or_default();
    let mut stream =
        UnixStream::connect(state.join("usine.sock")).expect("connect to the daemon socket");
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: usine\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .expect("write request");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read response");
    let (head, body) = response.split_once("\r\n\r\n").expect("response body");
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "unexpected response: {head}"
    );
    serde_json::from_str(body).expect("JSON response")
}

fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "usine failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "usine did not return JSON: {error}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn failure(output: Output) -> String {
    assert!(
        !output.status.success(),
        "usine unexpectedly succeeded\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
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

fn git_succeeds(path: &Path, arguments: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(path)
        .args(arguments)
        .output()
        .expect("run git")
        .status
        .success()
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

fn revision(path: &Path) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git rev-parse failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn write_proposals(directory: &Path, name: &str, proposals: Value) -> PathBuf {
    let path = directory.join(name);
    fs::write(
        &path,
        serde_json::to_vec_pretty(&proposals).expect("proposal JSON"),
    )
    .expect("proposals file");
    path
}

fn wait_for_campaign(state: &Path, campaign_id: &str, predicate: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let campaign = run_json(state, &["campaign", "get", campaign_id]);
        if predicate(&campaign) {
            return campaign;
        }
        if Instant::now() >= deadline {
            panic!(
                "campaign {campaign_id} did not reach the expected state:\n{}",
                serde_json::to_string_pretty(&campaign).expect("campaign JSON")
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_log(daemon: &Daemon, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let log = daemon.log_text();
        if log.contains(needle) {
            return;
        }
        if Instant::now() >= deadline {
            panic!("daemon log did not contain {needle:?}:\n{log}");
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn enforces_single_daemon_and_recovers_stale_sockets() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let socket = state.join("usine.sock");

    let stale = UnixListener::bind(&socket).expect("stale socket");
    drop(stale);
    assert!(socket.exists(), "the stale socket must remain on disk");

    let daemon = Daemon::start(&state);
    let metadata = fs::symlink_metadata(&socket).expect("socket metadata");
    assert!(metadata.file_type().is_socket());
    assert_eq!(mode(&socket), 0o600);

    let second_log = temporary.path().join("second-daemon.log");
    let second_file = File::create(&second_log).expect("second daemon log");
    let mut second = spawn_daemon(&state, &second_file, &[]);
    let status = match wait_for_exit(&mut second, Duration::from_secs(10)) {
        Some(status) => status,
        None => {
            let _ = second.kill();
            panic!("a second daemon kept running");
        }
    };
    assert!(!status.success(), "a second daemon must be refused");
    assert!(
        fs::read_to_string(&second_log)
            .expect("second daemon log")
            .contains("already running"),
        "{}",
        fs::read_to_string(&second_log).expect("second daemon log")
    );

    let probe = failure(
        usine(&state, &["task", "get", "1"])
            .output()
            .expect("probe"),
    );
    assert!(probe.contains("task 1 does not exist"), "{probe}");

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
    let probe = failure(
        usine(&state, &["task", "get", "1"])
            .output()
            .expect("probe"),
    );
    assert!(probe.contains("task 1 does not exist"), "{probe}");
    assert!(
        daemon.interrupt().success(),
        "SIGINT must shut the daemon down cleanly"
    );
    assert!(!socket.exists(), "clean shutdown removes the socket");
}

#[test]
fn manual_delivery_cli_accepts_only_the_approved_options() {
    let command = |arguments: &[&str]| {
        Command::new(USINE)
            .arg("task")
            .args(arguments)
            .output()
            .expect("run usine task")
    };
    let help = command(&["observe", "--help"]);
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("--wait"));
    assert!(help.contains("--timeout <SECONDS>"));
    assert!(!help.contains("--wait-seconds"));
    for action in ["publish", "merge"] {
        let help = command(&[action, "--help"]);
        assert!(help.status.success());
        assert!(!String::from_utf8(help.stdout).unwrap().contains("--sha"));
        assert!(failure(command(&[action, "1", "--sha", SHA])).contains("unexpected argument"));
    }
    assert!(
        failure(command(&["observe", "1", "--wait-seconds", "1"])).contains("unexpected argument")
    );
    assert!(failure(command(&["observe", "1", "--timeout", "1"])).contains("--wait"));
}

#[test]
fn manual_delivery_cli_observes_and_shuts_down_with_a_wait_pending() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let daemon = Daemon::start_with_args(&state, &["--mode", "manual"]);
    let repository = run_json(
        &state,
        &["repository", "register", repository_path.to_str().unwrap()],
    );
    let repository_id = repository["id"].as_i64().unwrap().to_string();
    let task = run_json(
        &state,
        &[
            "task",
            "admit",
            "--repository",
            &repository_id,
            "--base-sha",
            &revision(&repository_path),
        ],
    );
    let task_id = task["id"].as_i64().unwrap().to_string();
    let observation = run_json(&state, &["task", "observe", &task_id]);
    assert_eq!(observation["task"]["status"], "admitted");
    assert_eq!(observation["verdict"]["kind"], "idle");
    assert_eq!(observation["timed_out"], false);
    for action in ["publish", "merge"] {
        let refused = failure(usine(&state, &["task", action, &task_id]).output().unwrap());
        assert!(refused.contains("has no verified candidate"), "{refused}");
    }
    let observation = run_json(
        &state,
        &["task", "observe", &task_id, "--wait", "--timeout", "1"],
    );
    assert_eq!(observation["timed_out"], true);

    let mut stream = UnixStream::connect(state.join("usine.sock")).expect("daemon socket");
    let body = r#"{"wait":true}"#;
    write!(stream,
        "POST /tasks/{task_id}/observe HTTP/1.1\r\nHost: usine\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len(),
    ).expect("send bounded observe request");
    stream
        .set_read_timeout(Some(Duration::from_millis(150)))
        .unwrap();
    let error = stream
        .read(&mut [0])
        .expect_err("observation must still be waiting");
    assert!(matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ));
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    assert!(daemon.shutdown().success());
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("shutdown response");
    assert!(response.starts_with("HTTP/1.1 503"), "{response}");
    assert!(response.contains("daemon is shutting down"), "{response}");
}

#[test]
fn creates_private_state_and_preserves_an_existing_directory_mode() {
    let temporary = TempDir::new().expect("temp directory");
    let created = temporary.path().join("nested").join("state");
    let daemon = Daemon::start(&created);
    assert_eq!(mode(&created), 0o700);
    assert_eq!(mode(&created.join("usine.sock")), 0o600);
    assert_eq!(mode(&created.join(DATABASE_FILE)), 0o600);
    assert!(daemon.shutdown().success());

    let existing = temporary.path().join("existing");
    fs::create_dir_all(&existing).expect("existing state directory");
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o755))
        .expect("permissive state directory");
    let daemon = Daemon::start(&existing);
    assert_eq!(
        mode(&existing),
        0o755,
        "the daemon must not take over the supplied directory"
    );
    assert_eq!(mode(&existing.join("usine.sock")), 0o600);
    let database = existing.join(DATABASE_FILE);
    assert_eq!(mode(&database), 0o600);
    assert!(daemon.shutdown().success());

    fs::set_permissions(&database, fs::Permissions::from_mode(0o644))
        .expect("widen database permissions");
    let daemon = Daemon::start(&existing);
    assert_eq!(
        mode(&database),
        0o600,
        "restart must restore private database permissions"
    );
    assert!(daemon.shutdown().success());
}

#[test]
fn linked_worktrees_share_one_repository_identity() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let main = temporary.path().join("main");
    let linked = temporary.path().join("linked");
    let other = temporary.path().join("other");
    init_repository(&main);
    init_repository(&other);
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().expect("UTF-8 worktree path"),
            "HEAD",
        ],
    );

    let daemon = Daemon::start(&state);
    let main_repository = run_json_in(
        &state,
        Some(temporary.path()),
        &["repository", "register", "main"],
    );
    let linked_repository = run_json(
        &state,
        &[
            "repository",
            "register",
            linked.to_str().expect("UTF-8 worktree path"),
        ],
    );
    assert_eq!(main_repository["id"], linked_repository["id"]);
    assert_eq!(
        main_repository["common_dir"],
        linked_repository["common_dir"]
    );

    let other_repository = run_json(
        &state,
        &[
            "repository",
            "register",
            other.to_str().expect("UTF-8 other path"),
        ],
    );
    assert_ne!(main_repository["id"], other_repository["id"]);

    let id = main_repository["id"]
        .as_i64()
        .expect("repository identifier")
        .to_string();
    assert_eq!(
        run_json(&state, &["repository", "get", &id]),
        main_repository
    );
    assert!(daemon.shutdown().success());
}

#[test]
fn admits_cancels_and_persists_tasks_across_restart() {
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
    let repository_id = repository["id"]
        .as_i64()
        .expect("repository identifier")
        .to_string();

    let formatted_acceptance = "    if enabled {\n        run();\n    }   ";
    let expected_acceptance = json!(["build passes", "tests pass", formatted_acceptance]);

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
            "--acceptance",
            formatted_acceptance,
        ],
    );
    assert_eq!(task["status"], "admitted");
    assert_eq!(task["base_sha"], SHA);
    assert_eq!(task["acceptance"], expected_acceptance);
    let task_id = task["id"].as_i64().expect("task identifier").to_string();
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

    let listed = run_json(&state, &["task", "list"]);
    assert_eq!(listed, json!([task.clone(), without_acceptance.clone()]));

    let invalid_shas = [
        SHA[..39].to_owned(),
        format!("{SHA}0"),
        SHA.to_uppercase(),
        format!("g{}", &SHA[1..]),
        format!(" {SHA} "),
        String::new(),
    ];
    for invalid in invalid_shas {
        let stderr = failure(
            usine(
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
            .output()
            .expect("run usine"),
        );
        assert!(
            stderr.contains("lowercase hexadecimal"),
            "{invalid:?}: {stderr}"
        );
    }

    for blank in ["", "   "] {
        let stderr = failure(
            usine(
                &state,
                &[
                    "task",
                    "admit",
                    "--repository",
                    &repository_id,
                    "--base-sha",
                    SHA,
                    "--acceptance",
                    blank,
                ],
            )
            .output()
            .expect("run usine"),
        );
        assert!(
            stderr.contains("acceptance items must not be empty"),
            "{blank:?}: {stderr}"
        );
    }

    let cancelled = run_json(&state, &["task", "cancel", &task_id]);
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["acceptance"], expected_acceptance);
    assert_eq!(run_json(&state, &["task", "get", &task_id]), cancelled);

    let stderr = failure(
        usine(&state, &["task", "cancel", &task_id])
            .output()
            .expect("run usine"),
    );
    assert!(stderr.contains("already cancelled"), "{stderr}");

    assert!(daemon.shutdown().success());
    let daemon = Daemon::start(&state);

    let restored = run_json(&state, &["task", "get", &task_id]);
    assert_eq!(restored["acceptance"], expected_acceptance);
    assert_eq!(restored, cancelled);
    assert_eq!(
        run_json(&state, &["task", "get", &second_id])["status"],
        "admitted"
    );
    assert_eq!(
        run_json(&state, &["task", "list"]),
        json!([restored, run_json(&state, &["task", "get", &second_id])])
    );
    assert_eq!(
        run_json(&state, &["repository", "get", &repository_id]),
        repository
    );
    assert!(state.join(DATABASE_FILE).is_file());
    assert!(!state.join("usine.sqlite").exists());
    assert!(daemon.shutdown().success());
}

#[test]
fn never_touches_the_legacy_typescript_database() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let legacy = state.join("usine.sqlite");
    fs::write(&legacy, b"legacy-typescript-database").expect("legacy database");

    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let daemon = Daemon::start(&state);
    let repository = run_json(
        &state,
        &[
            "repository",
            "register",
            repository_path.to_str().expect("UTF-8 repository path"),
        ],
    );
    let repository_id = repository["id"]
        .as_i64()
        .expect("repository identifier")
        .to_string();
    run_json(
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

    assert_eq!(
        fs::read(&legacy).expect("legacy database remains"),
        b"legacy-typescript-database"
    );
    assert!(state.join(DATABASE_FILE).is_file());
    assert!(daemon.shutdown().success());
}

#[test]
fn parses_every_normal_cli_invocation() {
    let temporary = TempDir::new().expect("temp directory");
    let state = temporary.path().join("state");
    let repository_path = temporary.path().to_str().expect("UTF-8 path");

    for arguments in [
        &["--help"][..],
        &["--version"][..],
        &["daemon", "--help"][..],
        &["daemon", "status", "--help"][..],
        &["repository", "--help"][..],
        &["repository", "register", "--help"][..],
        &["repository", "get", "--help"][..],
        &["repository", "configure", "--help"][..],
        &["repository", "delivery", "--help"][..],
        &["repository", "configure-delivery", "--help"][..],
        &["task", "--help"][..],
        &["task", "admit", "--help"][..],
        &["task", "list", "--help"][..],
        &["task", "get", "--help"][..],
        &["task", "cancel", "--help"][..],
        &["task", "run", "--help"][..],
        &["task", "verify", "--help"][..],
        &["task", "decide", "--help"][..],
        &["job", "--help"][..],
        &["job", "get", "--help"][..],
        &["campaign", "--help"][..],
        &["campaign", "publish", "--help"][..],
        &["campaign", "list", "--help"][..],
        &["campaign", "get", "--help"][..],
        &["campaign", "abandon", "--help"][..],
    ] {
        let output = usine(&state, arguments).output().expect("run usine");
        assert!(
            output.status.success(),
            "{arguments:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    for arguments in [
        &["repository", "register", repository_path][..],
        &["repository", "get", "1"][..],
        &["repository", "delivery", "1"][..],
        &[
            "repository",
            "configure-delivery",
            "1",
            "--owner",
            "acme",
            "--name",
            "widgets",
            "--base-branch",
            "main",
        ][..],
        &[
            "task",
            "admit",
            "--repository",
            "1",
            "--base-sha",
            SHA,
            "--acceptance",
            "build passes",
        ][..],
        &["task", "admit", "--repository", "1", "--base-sha", SHA][..],
        &["task", "list"][..],
        &["task", "get", "1"][..],
        &["task", "cancel", "1"][..],
        &["task", "run", "1"][..],
        &["task", "run", "1", "--feedback", "address feedback"][..],
        &["task", "run", "1", "--sync-base"][..],
        &["task", "verify", "1", "--sha", SHA][..],
        &[
            "task",
            "decide",
            "1",
            "--sha",
            SHA,
            "--review-id",
            "5",
            "--decision",
            "merge",
        ][..],
        &[
            "repository",
            "configure",
            "1",
            "--image",
            "usine-test:latest",
            "--project-check",
            "true",
        ][..],
        &["job", "get", "1"][..],
        &["job", "get", "--task", "1"][..],
        &["campaign", "list"][..],
        &["campaign", "get", "1"][..],
        &["campaign", "abandon", "1"][..],
        &["daemon", "status"][..],
    ] {
        let stderr = failure(usine(&state, arguments).output().expect("run usine"));
        assert!(
            stderr.contains("usine daemon is not running"),
            "{arguments:?}: {stderr}"
        );
    }

    for arguments in [
        &["task", "run", "1", "--sync"][..],
        &["task", "run", "1", "--verify", SHA][..],
    ] {
        let stderr = failure(usine(&state, arguments).output().expect("run usine"));
        assert!(
            stderr.contains("unexpected argument"),
            "{arguments:?}: {stderr}"
        );
    }
    let stderr = failure(
        usine(&state, &["task", "verify", "1"])
            .output()
            .expect("run usine"),
    );
    assert!(stderr.contains("--sha <SHA>"), "{stderr}");
    let stderr = failure(
        usine(
            &state,
            &["task", "run", "1", "--sync-base", "--feedback", "fix"],
        )
        .output()
        .expect("run usine"),
    );
    assert!(stderr.contains("cannot be used with"), "{stderr}");

    let stderr = failure(
        Command::new(USINE)
            .args(["repository", "get", "1", "--state-dir"])
            .arg(&state)
            .output()
            .expect("run usine"),
    );
    assert!(
        stderr.contains("usine daemon is not running"),
        "the state directory may follow the subcommand: {stderr}"
    );

    let stderr = failure(
        Command::new(USINE)
            .args(["repository", "get", "1"])
            .output()
            .expect("run usine"),
    );
    assert!(stderr.contains("--state-dir is required"), "{stderr}");

    let output = Command::new(USINE)
        .arg("--help")
        .output()
        .expect("run usine");
    assert!(
        output.status.success(),
        "--help must not require a state directory: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn cli_fails_fast_without_a_running_daemon() {
    let temporary = TempDir::new().expect("temp directory");
    let state = temporary.path().join("state");

    let stderr = failure(
        usine(&state, &["repository", "get", "1"])
            .output()
            .expect("run usine"),
    );
    assert!(stderr.contains("usine daemon is not running"), "{stderr}");
    assert!(!state.exists(), "the client must not create state");
}

#[test]
fn restart_ignores_lockfiles_for_idle_registered_repositories() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state);
    let repository = run_json(
        &state,
        &[
            "repository",
            "register",
            repository_path.to_str().expect("UTF-8 repository path"),
        ],
    );
    assert!(daemon.shutdown().success());

    fs::remove_dir_all(&repository_path).expect("remove idle repository");
    let daemon = Daemon::start(&state);
    assert_eq!(run_json(&state, &["repository", "get", "1"]), repository);
    assert!(daemon.shutdown().success());
}

#[test]
fn configures_and_updates_delivery_settings() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state);
    let repository = run_json(
        &state,
        &[
            "repository",
            "register",
            repository_path.to_str().expect("UTF-8 repository path"),
        ],
    );
    let id = repository["id"]
        .as_i64()
        .expect("repository id")
        .to_string();

    let settings = run_json(
        &state,
        &[
            "repository",
            "configure-delivery",
            &id,
            "--owner",
            "acme",
            "--name",
            "widgets",
            "--base-branch",
            "main",
            "--trusted-reviewer",
            "compte-rendu",
            "--check",
            "project",
            "--wake-command",
            "herdr send orchestrator",
        ],
    );
    assert_eq!(settings["owner"], "acme");
    assert_eq!(settings["name"], "widgets");
    assert_eq!(settings["base_branch"], "main");
    assert_eq!(settings["trusted_reviewers"], json!(["compte-rendu"]));
    assert_eq!(settings["checks"], json!(["project"]));
    assert_eq!(settings["wake_command"], "herdr send orchestrator");
    assert_eq!(run_json(&state, &["repository", "delivery", &id]), settings);

    let updated = run_json(
        &state,
        &[
            "repository",
            "configure-delivery",
            &id,
            "--owner",
            "acme",
            "--name",
            "widgets",
            "--base-branch",
            "release",
            "--trusted-reviewer",
            "reviewer-one",
            "--trusted-reviewer",
            "reviewer-two",
            "--check",
            "ci",
        ],
    );
    assert_eq!(updated["base_branch"], "release");
    assert_eq!(
        updated["trusted_reviewers"],
        json!(["reviewer-one", "reviewer-two"])
    );
    assert_eq!(updated["checks"], json!(["ci"]));

    let base_sha = {
        let output = Command::new("git")
            .arg("-C")
            .arg(&repository_path)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("run git");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    let task = run_json(
        &state,
        &[
            "task",
            "admit",
            "--repository",
            &id,
            "--base-sha",
            &base_sha,
            "--merge",
        ],
    );
    assert_eq!(task["authorization"]["merge"], true);
    assert_eq!(task["status"], "admitted");
    assert!(daemon.shutdown().success());
}

#[test]
fn exposes_repository_settings_and_resolves_omitted_remote_bases() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    let remote_path = temporary.path().join("remote.git");
    init_repository(&repository_path);
    fs::create_dir_all(&remote_path).expect("remote directory");
    git(&remote_path, &["init", "-q", "--bare"]);
    git(
        &repository_path,
        &[
            "remote",
            "add",
            "origin",
            remote_path.to_str().expect("UTF-8 remote path"),
        ],
    );
    git(
        &repository_path,
        &["push", "-q", "origin", "HEAD:refs/heads/main"],
    );
    let remote_head = revision(&repository_path);

    let daemon = Daemon::start(&state);
    let repository = run_json(
        &state,
        &[
            "repository",
            "register",
            repository_path.to_str().expect("UTF-8 repository path"),
        ],
    );
    let id = repository["id"]
        .as_i64()
        .expect("repository id")
        .to_string();
    let updated = run_json(
        &state,
        &[
            "repository",
            "update",
            &id,
            "--image",
            "usine-test:latest",
            "--project-check",
            "true",
            "--author-name",
            "Usine Test",
            "--author-email",
            "usine@example.invalid",
            "--owner",
            "acme",
            "--name",
            "widgets",
            "--base-branch",
            "main",
            "--merge-method",
            "squash",
            "--trusted-reviewer",
            "compte-rendu",
            "--check",
            "ci",
            "--wake-command",
            "wake",
        ],
    );
    assert_eq!(updated["image"], "usine-test:latest");
    assert_eq!(updated["max_duration_seconds"], 3600);
    assert_eq!(updated["merge_method"], "squash");
    assert_eq!(updated["author_name"], "Usine Test");
    assert_eq!(updated["delivery"]["merge_method"], "squash");

    let partial = run_json(
        &state,
        &["repository", "update", &id, "--max-duration-seconds", "90"],
    );
    assert_eq!(partial["max_duration_seconds"], 90);
    assert_eq!(partial["image"], "usine-test:latest");
    assert_eq!(partial["checks"], json!(["ci"]));
    assert_eq!(partial["wake_command"], "wake");

    let preserved = run_json(
        &state,
        &["repository", "update", &id, "--image", "usine-next:latest"],
    );
    assert_eq!(preserved["image"], "usine-next:latest");
    assert_eq!(preserved["max_duration_seconds"], 90);

    let cleared = run_json(
        &state,
        &["repository", "update", &id, "--clear-wake-command"],
    );
    assert!(cleared["wake_command"].is_null());
    assert_eq!(cleared["author_name"], "Usine Test");

    let listed = run_json(&state, &["repository", "list"]);
    assert_eq!(listed.as_array().expect("repositories").len(), 1);
    assert_eq!(listed[0]["id"], repository["id"]);

    let task = run_json(
        &state,
        &[
            "task",
            "admit",
            "--repository",
            &id,
            "--title",
            "A human title",
            "--instructions",
            "Implement the requested behavior.",
            "--acceptance",
            "the behavior exists",
            "--acceptance-check",
            "behavior=true",
        ],
    );
    assert_eq!(task["base_sha"], remote_head);
    assert_eq!(task["title"], "A human title");
    assert_eq!(task["instructions"], "Implement the requested behavior.");
    assert_eq!(task["acceptance_checks"][0]["id"], "behavior");

    let proposals = write_proposals(
        temporary.path(),
        "remote-proposals.json",
        json!([{
            "key": "root",
            "repository_id": repository["id"],
            "title": "Proposal title",
            "instructions": "Proposal instructions",
            "acceptance": ["done"],
            "acceptance_checks": [{
                "id": "proposal-check",
                "command": "true",
            }],
        }]),
    );
    let campaign = run_json(
        &state,
        &[
            "campaign",
            "publish",
            "--repository",
            &id,
            "--goal",
            "resolve the remote target",
            "--proposals",
            proposals.to_str().expect("UTF-8 proposals path"),
        ],
    );
    assert_eq!(campaign["anchor_sha"], remote_head);
    assert_eq!(campaign["proposals"][0]["base_sha"], remote_head);
    assert_eq!(campaign["proposals"][0]["title"], "Proposal title");
    assert_eq!(
        campaign["proposals"][0]["instructions"],
        "Proposal instructions"
    );
    assert_eq!(
        campaign["proposals"][0]["acceptance_checks"][0]["id"],
        "proposal-check"
    );

    assert!(daemon.shutdown().success());
}

#[test]
fn explicit_nulls_clear_optional_settings_through_cli_and_api() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state);
    let repository = run_json(
        &state,
        &[
            "repository",
            "register",
            repository_path.to_str().expect("UTF-8 repository path"),
        ],
    );
    let id = repository["id"]
        .as_i64()
        .expect("repository id")
        .to_string();
    let configured = run_json(
        &state,
        &[
            "repository",
            "update",
            &id,
            "--image",
            "usine-test:latest",
            "--max-duration-seconds",
            "120",
            "--project-check",
            "true",
            "--author-name",
            "Usine Test",
            "--author-email",
            "usine@example.invalid",
            "--owner",
            "acme",
            "--name",
            "widgets",
            "--base-branch",
            "main",
            "--merge-method",
            "squash",
            "--trusted-reviewer",
            "compte-rendu",
            "--check",
            "ci",
            "--wake-command",
            "wake",
        ],
    );
    assert_eq!(configured["merge_method"], "squash");
    assert_eq!(configured["project_check"]["command"], "true");

    let cleared_check = request_json(
        &state,
        "PATCH",
        &format!("/repositories/{id}"),
        Some(json!({ "project_check": null })),
    );
    assert!(cleared_check["project_check"].is_null());
    assert_eq!(cleared_check["merge_method"], "squash");
    assert_eq!(cleared_check["image"], "usine-test:latest");
    assert_eq!(cleared_check["max_duration_seconds"], 120);
    assert_eq!(cleared_check["author_name"], "Usine Test");
    assert_eq!(cleared_check["owner"], "acme");
    assert_eq!(cleared_check["checks"], json!(["ci"]));
    assert_eq!(cleared_check["wake_command"], "wake");

    let cleared_default = request_json(
        &state,
        "PATCH",
        &format!("/repositories/{id}"),
        Some(json!({ "merge_method": null })),
    );
    assert!(cleared_default["merge_method"].is_null());
    assert_eq!(cleared_default["delivery"]["merge_method"], "merge");
    assert!(cleared_default["project_check"].is_null());
    assert_eq!(cleared_default["author_name"], "Usine Test");

    let omitted = request_json(
        &state,
        "PATCH",
        &format!("/repositories/{id}"),
        Some(json!({ "author_name": "Next Author" })),
    );
    assert_eq!(omitted["author_name"], "Next Author");
    assert!(omitted["merge_method"].is_null());
    assert_eq!(omitted["image"], "usine-test:latest");
    assert_eq!(omitted["checks"], json!(["ci"]));

    let restored = run_json(
        &state,
        &[
            "repository",
            "update",
            &id,
            "--project-check",
            "true",
            "--merge-method",
            "rebase",
        ],
    );
    assert_eq!(restored["project_check"]["command"], "true");
    assert_eq!(restored["merge_method"], "rebase");

    let cli_cleared = run_json(
        &state,
        &[
            "repository",
            "update",
            &id,
            "--clear-project-check",
            "--clear-merge-method",
        ],
    );
    assert!(cli_cleared["project_check"].is_null());
    assert!(cli_cleared["merge_method"].is_null());
    assert_eq!(cli_cleared["delivery"]["merge_method"], "merge");
    assert_eq!(cli_cleared["image"], "usine-test:latest");
    assert_eq!(cli_cleared["max_duration_seconds"], 120);
    assert_eq!(cli_cleared["author_name"], "Next Author");
    assert_eq!(cli_cleared["owner"], "acme");
    assert_eq!(cli_cleared["trusted_reviewers"], json!(["compte-rendu"]));

    let cli_omitted = run_json(
        &state,
        &["repository", "update", &id, "--base-branch", "release"],
    );
    assert_eq!(cli_omitted["base_branch"], "release");
    assert!(cli_omitted["project_check"].is_null());
    assert!(cli_omitted["merge_method"].is_null());
    assert_eq!(cli_omitted["image"], "usine-test:latest");
    assert_eq!(cli_omitted["checks"], json!(["ci"]));

    assert!(daemon.shutdown().success());
}

#[test]
fn cleared_duration_survives_later_sandbox_updates() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state);
    let repository = run_json(
        &state,
        &[
            "repository",
            "register",
            repository_path.to_str().expect("UTF-8 repository path"),
        ],
    );
    let id = repository["id"]
        .as_i64()
        .expect("repository id")
        .to_string();
    let initial = run_json(
        &state,
        &[
            "repository",
            "update",
            &id,
            "--image",
            "usine-test:latest",
            "--project-check",
            "true",
            "--author-name",
            "Usine Test",
        ],
    );
    assert_eq!(initial["max_duration_seconds"], 3600);

    let cleared = run_json(
        &state,
        &["repository", "update", &id, "--clear-max-duration-seconds"],
    );
    assert!(cleared["max_duration_seconds"].is_null());
    assert_eq!(cleared["image"], "usine-test:latest");
    assert_eq!(cleared["project_check"]["command"], "true");

    let changed_image = run_json(
        &state,
        &["repository", "update", &id, "--image", "usine-next:latest"],
    );
    assert!(changed_image["max_duration_seconds"].is_null());
    assert_eq!(changed_image["image"], "usine-next:latest");
    assert_eq!(changed_image["project_check"]["command"], "true");
    assert_eq!(changed_image["author_name"], "Usine Test");

    let changed_check = run_json(
        &state,
        &["repository", "update", &id, "--project-check", "false"],
    );
    assert!(changed_check["max_duration_seconds"].is_null());
    assert_eq!(changed_check["project_check"]["command"], "false");
    assert_eq!(changed_check["image"], "usine-next:latest");
    assert_eq!(changed_check["author_name"], "Usine Test");

    let cleared_all = run_json(
        &state,
        &[
            "repository",
            "update",
            &id,
            "--clear-image",
            "--clear-project-check",
            "--clear-max-duration-seconds",
        ],
    );
    assert!(cleared_all["image"].is_null());
    assert!(cleared_all["project_check"].is_null());
    assert!(cleared_all["max_duration_seconds"].is_null());

    let restored = run_json(
        &state,
        &[
            "repository",
            "update",
            &id,
            "--image",
            "usine-restored:latest",
            "--project-check",
            "true",
        ],
    );
    assert!(restored["max_duration_seconds"].is_null());
    assert_eq!(restored["image"], "usine-restored:latest");
    assert_eq!(restored["project_check"]["command"], "true");
    assert_eq!(restored["author_name"], "Usine Test");

    assert!(daemon.shutdown().success());
}

#[test]
fn rejects_a_decision_before_the_task_awaits_one() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state);
    let repository = run_json(
        &state,
        &[
            "repository",
            "register",
            repository_path.to_str().expect("UTF-8 repository path"),
        ],
    );
    let repository_id = repository["id"]
        .as_i64()
        .expect("repository id")
        .to_string();
    let base_sha = {
        let output = Command::new("git")
            .arg("-C")
            .arg(&repository_path)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("run git");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    let task = run_json(
        &state,
        &[
            "task",
            "admit",
            "--repository",
            &repository_id,
            "--base-sha",
            &base_sha,
        ],
    );
    let task_id = task["id"].as_i64().expect("task id").to_string();

    let stderr = failure(
        usine(
            &state,
            &[
                "task",
                "decide",
                &task_id,
                "--sha",
                &base_sha,
                "--review-id",
                "5",
                "--decision",
                "repair",
            ],
        )
        .output()
        .expect("run usine"),
    );
    assert!(
        stderr.contains("not awaiting a decision"),
        "decisions must be bound to an awaiting COMMENTED review: {stderr}"
    );
    assert!(daemon.shutdown().success());
}

#[test]
fn check_failure_decisions_bind_to_the_delivered_failed_run_ids() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let mut daemon = Daemon::start(&state);
    let repository = run_json(
        &state,
        &[
            "repository",
            "register",
            repository_path.to_str().expect("UTF-8 repository path"),
        ],
    );
    let repository_id = repository["id"].as_i64().expect("repository id");
    let repository_id_text = repository_id.to_string();
    run_json(
        &state,
        &[
            "repository",
            "configure-delivery",
            &repository_id_text,
            "--owner",
            "acme",
            "--name",
            "widgets",
            "--base-branch",
            "main",
            "--trusted-reviewer",
            "compte-rendu",
            "--check",
            "compte-rendu",
        ],
    );
    let base_sha = {
        let output = Command::new("git")
            .arg("-C")
            .arg(&repository_path)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("run git");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    let task = run_json(
        &state,
        &[
            "task",
            "admit",
            "--repository",
            &repository_id_text,
            "--base-sha",
            &base_sha,
            "--acceptance",
            "preserve the delivered behavior",
        ],
    );
    let task_id = task["id"].as_i64().expect("task id");
    let task_id_text = task_id.to_string();
    assert!(daemon.shutdown().success());

    {
        let mut connection = store::open(&state).expect("database");
        let job = store::start_code_job(&mut connection, repository_id, task_id, &base_sha, "test")
            .expect("code job");
        store::record_code_job_candidate(&mut connection, job.id, &base_sha).expect("candidate");
        store::finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(&base_sha),
            &[],
            None,
            false,
        )
        .expect("finish code job");
        let branch = store::get_task(&connection, task_id)
            .expect("task")
            .branch
            .expect("task branch");
        store::record_published_pull_request(
            &mut connection,
            task_id,
            &base_sha,
            &PullRequestFact {
                number: 7,
                url: "https://github.com/acme/widgets/pull/7".to_owned(),
                state: "open".to_owned(),
                head_sha: base_sha.clone(),
                head_ref: branch,
                base_branch: "main".to_owned(),
                base_sha: base_sha.clone(),
                mergeable_state: Some("clean".to_owned()),
                merged: false,
                merge_commit_sha: None,
            },
        )
        .expect("published pull request");
        for run_id in [10, 11] {
            store::replace_observations(
                &mut connection,
                task_id,
                &base_sha,
                &[],
                &[],
                &[CheckFact {
                    sha: base_sha.clone(),
                    name: "compte-rendu".to_owned(),
                    run_id,
                    check_suite_id: 100,
                    status: "completed".to_owned(),
                    conclusion: Some("failure".to_owned()),
                }],
            )
            .expect("failed selected check");
            let wake = store::start_check_failure_notify_job(
                &mut connection,
                repository_id,
                task_id,
                &base_sha,
                &[run_id],
            )
            .expect("notify")
            .expect("check failure wakeup");
            store::finish_notify_job(&mut connection, wake.id, CodeJobStatus::Succeeded, None)
                .expect("delivered wakeup");
        }
        store::upsert_review(
            &mut connection,
            task_id,
            &store::ReviewFact {
                review_id: 5,
                sha: base_sha.clone(),
                state: "COMMENTED".to_owned(),
                author: "compte-rendu".to_owned(),
                body: "consider the boundary".to_owned(),
                submitted_at: Some("2026-01-01T00:00:01Z".to_owned()),
            },
        )
        .expect("commented review");
        let review_wake =
            store::start_notify_job(&mut connection, repository_id, task_id, &base_sha, 5)
                .expect("review notify")
                .expect("review wakeup");
        store::finish_notify_job(
            &mut connection,
            review_wake.id,
            CodeJobStatus::Succeeded,
            None,
        )
        .expect("delivered review wakeup");
    }

    daemon = Daemon::start(&state);
    let stale = failure(
        usine(
            &state,
            &[
                "task",
                "decide",
                &task_id_text,
                "--sha",
                &base_sha,
                "--failed-run-id",
                "10",
                "--decision",
                "repair",
            ],
        )
        .output()
        .expect("run stale decision"),
    );
    assert!(stale.contains("stale"), "{stale}");

    let review = run_json(
        &state,
        &[
            "task",
            "decide",
            &task_id_text,
            "--sha",
            &base_sha,
            "--review-id",
            "5",
            "--decision",
            "merge",
        ],
    );
    assert_eq!(review["id"], json!(task_id));
    assert_eq!(review["status"], json!("checked"));
    assert!(
        store::get_task(&store::open(&state).expect("database"), task_id)
            .expect("task")
            .delivery_pending,
        "the reviewed Task is still actively delivering"
    );

    let decided = run_json(
        &state,
        &[
            "task",
            "decide",
            &task_id_text,
            "--sha",
            &base_sha,
            "--failed-run-id",
            "11",
            "--decision",
            "repair",
        ],
    );
    assert_eq!(decided["id"], json!(task_id));
    assert!(daemon.shutdown().success());

    let connection = store::open(&state).expect("database");
    let (decisions, _) = store::delivery_control_facts(&connection, task_id).expect("decisions");
    assert_eq!(decisions.len(), 2);
    let review = decisions
        .iter()
        .find(|decision| decision.review_id == 5)
        .expect("review decision");
    assert_eq!(review.failed_run_ids, Vec::<i64>::new());
    let check_failure = decisions
        .iter()
        .find(|decision| decision.review_id == 0)
        .expect("check failure decision");
    assert_eq!(check_failure.failed_run_ids, vec![11]);
}

#[test]
fn publishes_campaign_goals_and_verifies_the_host_anchor() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);

    let daemon = Daemon::start(&state);
    let repository = run_json(
        &state,
        &[
            "repository",
            "register",
            repository_path.to_str().expect("UTF-8 repository path"),
        ],
    );
    let repository_id = repository["id"]
        .as_i64()
        .expect("repository id")
        .to_string();
    let anchor = revision(&repository_path);
    let proposals = write_proposals(
        temporary.path(),
        "proposals.json",
        json!([{
            "key": "root",
            "repository_id": repository["id"],
            "base_sha": anchor,
            "acceptance": ["the root task is accepted"],
            "merge": true,
            "depends_on": [],
        }]),
    );

    let campaign = run_json(
        &state,
        &[
            "campaign",
            "publish",
            "--repository",
            &repository_id,
            "--anchor",
            &anchor,
            "--goal",
            "ship the published goal",
            "--proposals",
            proposals.to_str().expect("UTF-8 proposals path"),
        ],
    );
    assert_eq!(campaign["repository_id"], repository["id"]);
    assert_eq!(campaign["anchor_sha"], anchor);
    assert_eq!(campaign["goal"], "ship the published goal");
    assert_eq!(campaign["proposals"][0]["key"], "root");
    assert_eq!(
        campaign["proposals"][0]["acceptance"],
        json!(["the root task is accepted"])
    );
    assert_eq!(campaign["proposals"][0]["authorization"]["merge"], true);
    let campaign_id = campaign["id"].as_i64().expect("campaign id").to_string();

    let released = wait_for_campaign(&state, &campaign_id, |campaign| {
        campaign["proposals"][0]["task_id"].is_number()
    });
    assert_eq!(released["proposals"][0]["task_status"], "admitted");
    assert_eq!(released["goal"], "ship the published goal");
    let released_task_id = released["proposals"][0]["task_id"]
        .as_i64()
        .expect("released task id")
        .to_string();
    let listed = run_json(&state, &["campaign", "list"]);
    assert_eq!(listed, json!([released.clone()]));
    let status = run_json(&state, &["daemon", "status"]);
    assert_eq!(status["running"], true);
    assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
    assert!(status["pid"].as_u64().is_some_and(|pid| pid > 0));
    assert_eq!(
        status["state_dir"],
        fs::canonicalize(&state)
            .expect("canonical state directory")
            .to_str()
            .expect("UTF-8 state directory")
    );
    let task = run_json(&state, &["task", "get", &released_task_id]);
    assert_eq!(
        task["authorization"]["merge"], true,
        "the released Task keeps the proposal's merge authority"
    );

    let invalid_anchor = failure(
        usine(
            &state,
            &[
                "campaign",
                "publish",
                "--repository",
                &repository_id,
                "--anchor",
                SHA,
                "--goal",
                "must fail",
                "--proposals",
                proposals.to_str().expect("UTF-8 proposals path"),
            ],
        )
        .output()
        .expect("run usine"),
    );
    assert!(
        invalid_anchor.contains("anchor_sha") && invalid_anchor.contains("does not name a commit"),
        "{invalid_anchor}"
    );

    let invalid_base = write_proposals(
        temporary.path(),
        "invalid-base.json",
        json!([{
            "key": "root",
            "repository_id": repository["id"],
            "base_sha": SHA,
        }]),
    );
    let invalid_base = failure(
        usine(
            &state,
            &[
                "campaign",
                "publish",
                "--repository",
                &repository_id,
                "--anchor",
                &anchor,
                "--goal",
                "must fail",
                "--proposals",
                invalid_base.to_str().expect("UTF-8 proposals path"),
            ],
        )
        .output()
        .expect("run usine"),
    );
    assert!(
        invalid_base.contains("base_sha") && invalid_base.contains("does not name a commit"),
        "{invalid_base}"
    );

    assert!(daemon.shutdown().success());
}

#[test]
fn releases_campaign_dependents_from_exact_predecessor_states() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let first_path = temporary.path().join("first");
    let second_path = temporary.path().join("second");
    let first_remote = temporary.path().join("first.git");
    init_repository(&first_path);
    init_repository(&second_path);
    let first_base = revision(&first_path);
    let second_sha = revision(&second_path);
    fs::create_dir_all(&first_remote).expect("remote directory");
    git(&first_remote, &["init", "-q", "--bare"]);
    let first_remote_text = first_remote.to_str().expect("UTF-8 remote path");
    git(&first_path, &["remote", "add", "origin", first_remote_text]);
    git(
        &first_path,
        &["push", "-q", "origin", "HEAD:refs/heads/main"],
    );
    git(&first_path, &["checkout", "-q", "-b", "predecessor"]);
    fs::write(first_path.join("predecessor.txt"), "predecessor work\n").expect("predecessor file");
    git(&first_path, &["add", "."]);
    git(
        &first_path,
        &[
            "-c",
            "user.name=Usine Test",
            "-c",
            "user.email=usine@example.invalid",
            "commit",
            "-qm",
            "predecessor work",
        ],
    );
    let candidate = revision(&first_path);
    git(&first_path, &["checkout", "-q", "-"]);
    git(&first_path, &["merge", "--squash", "predecessor"]);
    git(
        &first_path,
        &[
            "-c",
            "user.name=Usine Test",
            "-c",
            "user.email=usine@example.invalid",
            "commit",
            "-qm",
            "squash predecessor",
        ],
    );
    let integrated = revision(&first_path);
    assert!(
        !git_succeeds(
            &first_path,
            &["merge-base", "--is-ancestor", &candidate, &integrated]
        ),
        "a squash merge must not contain the predecessor candidate"
    );
    git(
        &first_path,
        &["push", "-q", "origin", "HEAD:refs/heads/main"],
    );
    git(
        &first_path,
        &[
            "config",
            &format!("url.{first_remote_text}.insteadOf"),
            "https://github.com/acme/widgets.git",
        ],
    );
    assert!(
        !git_succeeds(
            &first_path,
            &["cat-file", "-e", &format!("{first_base}:predecessor.txt")]
        ),
        "the publication base must not contain the predecessor file"
    );

    let daemon = Daemon::start(&state);
    let first = run_json(
        &state,
        &[
            "repository",
            "register",
            first_path.to_str().expect("UTF-8 repository path"),
        ],
    );
    let second = run_json(
        &state,
        &[
            "repository",
            "register",
            second_path.to_str().expect("UTF-8 repository path"),
        ],
    );
    let first_id = first["id"].as_i64().expect("first repository id");
    let second_id = second["id"].as_i64().expect("second repository id");
    run_json(
        &state,
        &[
            "repository",
            "configure-delivery",
            &first_id.to_string(),
            "--owner",
            "acme",
            "--name",
            "widgets",
            "--base-branch",
            "main",
            "--trusted-reviewer",
            "compte-rendu",
            "--check",
            "compte-rendu",
        ],
    );

    let proposals = write_proposals(
        temporary.path(),
        "dag.json",
        json!([
            {
                "key": "same_root",
                "repository_id": first_id,
                "base_sha": first_base,
                "merge": true,
            },
            {
                "key": "same_child",
                "repository_id": first_id,
                "base_sha": first_base,
                "merge": true,
                "depends_on": ["same_root"],
            },
            {
                "key": "cross_root",
                "repository_id": first_id,
                "base_sha": first_base,
            },
            {
                "key": "cross_child",
                "repository_id": second_id,
                "base_sha": second_sha,
                "depends_on": ["cross_root"],
            },
        ]),
    );
    let campaign = run_json(
        &state,
        &[
            "campaign",
            "publish",
            "--repository",
            &first_id.to_string(),
            "--anchor",
            &first_base,
            "--goal",
            "release the campaign DAG",
            "--proposals",
            proposals.to_str().expect("UTF-8 proposals path"),
        ],
    );
    let campaign_id_value = campaign["id"].as_i64().expect("campaign id");
    let campaign_id = campaign_id_value.to_string();
    let roots = wait_for_campaign(&state, &campaign_id, |campaign| {
        campaign["proposals"].as_array().is_some_and(|proposals| {
            proposals
                .iter()
                .filter(|proposal| {
                    matches!(proposal["key"].as_str(), Some("same_root" | "cross_root"))
                })
                .all(|proposal| proposal["task_id"].is_number())
        })
    });
    assert!(roots["proposals"][1]["task_id"].is_null());
    assert!(roots["proposals"][3]["task_id"].is_null());
    assert!(daemon.shutdown().success());

    let mut connection = store::open(&state).expect("database");
    let campaign = store::get_campaign(&connection, campaign_id_value).expect("campaign");
    let root_task = |key: &str| {
        campaign
            .proposals
            .iter()
            .find(|proposal| proposal.key == key)
            .and_then(|proposal| proposal.task_id)
            .unwrap_or_else(|| panic!("{key} must be released"))
    };
    let same_root = root_task("same_root");
    let cross_root = root_task("cross_root");
    for (task_id, merged) in [(same_root, true), (cross_root, false)] {
        let job = store::start_code_job(&mut connection, first_id, task_id, &first_base, "test")
            .expect("code job");
        store::record_code_job_candidate(&mut connection, job.id, &candidate).expect("candidate");
        store::finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(&candidate),
            &[],
            None,
            false,
        )
        .expect("finish code job");
        if merged {
            store::mark_task_merged(&mut connection, task_id, None).expect("merged");
        } else {
            store::mark_task_reviewed_pr(&mut connection, task_id).expect("reviewed PR");
        }
    }
    store::record_pull_request(
        &mut connection,
        same_root,
        &PullRequestFact {
            number: 1,
            url: "https://github.com/acme/widgets/pull/1".to_owned(),
            state: "closed".to_owned(),
            head_sha: candidate.clone(),
            head_ref: format!("usine/test/task-{same_root}"),
            base_branch: "main".to_owned(),
            merged: true,
            merge_commit_sha: Some(integrated.clone()),

            base_sha: String::new(),
            mergeable_state: None,
        },
    )
    .expect("squash merge commit");
    assert_eq!(
        store::get_task(&connection, same_root)
            .expect("same root")
            .status,
        TaskStatus::Merged
    );
    assert_eq!(
        store::get_task(&connection, cross_root)
            .expect("cross root")
            .status,
        TaskStatus::ReviewedPr
    );
    drop(connection);

    let daemon = Daemon::start(&state);
    let released = wait_for_campaign(&state, &campaign_id, |campaign| {
        campaign["proposals"].as_array().is_some_and(|proposals| {
            proposals
                .iter()
                .filter(|proposal| {
                    matches!(proposal["key"].as_str(), Some("same_child" | "cross_child"))
                })
                .all(|proposal| proposal["task_id"].is_number())
        })
    });
    let proposal = |key: &str| {
        released["proposals"]
            .as_array()
            .expect("proposals")
            .iter()
            .find(|proposal| proposal["key"] == key)
            .unwrap_or_else(|| panic!("{key} must exist"))
            .clone()
    };
    assert_eq!(proposal("same_root")["task_status"], "merged");
    assert_eq!(proposal("cross_root")["task_status"], "reviewed_pr");
    assert_eq!(proposal("same_child")["task_status"], "admitted");
    assert_eq!(proposal("cross_child")["task_status"], "admitted");
    assert_eq!(proposal("cross_child")["repository_id"], json!(second_id));
    assert_eq!(
        proposal("same_child")["base_sha"],
        first_base,
        "the immutable proposal keeps its publication base"
    );
    let same_child_id = proposal("same_child")["task_id"]
        .as_i64()
        .expect("same child task id")
        .to_string();
    let same_child = run_json(&state, &["task", "get", &same_child_id]);
    assert_eq!(
        same_child["base_sha"], integrated,
        "the admitted Task starts from the integrated authorized base"
    );
    assert_eq!(
        same_child["authorization"]["merge"], true,
        "the released Task keeps the proposal's merge authority"
    );
    assert!(
        git_succeeds(
            &first_path,
            &["cat-file", "-e", &format!("{integrated}:predecessor.txt")]
        ),
        "the integrated base must contain the predecessor file"
    );
    let cross_child_id = proposal("cross_child")["task_id"]
        .as_i64()
        .expect("cross child task id")
        .to_string();
    let cross_child = run_json(&state, &["task", "get", &cross_child_id]);
    assert_eq!(
        cross_child["base_sha"], second_sha,
        "cross-repository predecessors do not change the dependent base"
    );
    assert!(daemon.shutdown().success());
}

#[test]
fn refuses_campaign_release_without_a_verified_authorized_base() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    let remote_path = temporary.path().join("remote.git");
    init_repository(&repository_path);
    let base = revision(&repository_path);
    fs::create_dir_all(&remote_path).expect("remote directory");
    git(&remote_path, &["init", "-q", "--bare"]);
    let remote_text = remote_path.to_str().expect("UTF-8 remote path");
    git(&repository_path, &["remote", "add", "origin", remote_text]);
    git(
        &repository_path,
        &["push", "-q", "origin", "HEAD:refs/heads/main"],
    );
    git(
        &repository_path,
        &[
            "config",
            &format!("url.{remote_text}.insteadOf"),
            "https://github.com/acme/widgets.git",
        ],
    );

    let daemon = Daemon::start(&state);
    let repository = run_json(
        &state,
        &[
            "repository",
            "register",
            repository_path.to_str().expect("UTF-8 repository path"),
        ],
    );
    let repository_id = repository["id"].as_i64().expect("repository id");
    let settings = DeliverySettings {
        owner: "acme".to_owned(),
        name: "widgets".to_owned(),
        base_branch: "main".to_owned(),
        trusted_reviewers: vec!["compte-rendu".to_owned()],
        checks: vec!["compte-rendu".to_owned()],
        wake_command: None,
        merge_method: Default::default(),
    };
    {
        let mut connection = store::open(&state).expect("database");
        store::set_delivery_settings(&mut connection, repository_id, &settings)
            .expect("delivery settings");
    }
    let proposals = write_proposals(
        temporary.path(),
        "unverified.json",
        json!([
            {
                "key": "root",
                "repository_id": repository_id,
                "base_sha": base,
                "merge": true,
            },
            {
                "key": "child",
                "repository_id": repository_id,
                "base_sha": base,
                "depends_on": ["root"],
            },
        ]),
    );
    let campaign = run_json(
        &state,
        &[
            "campaign",
            "publish",
            "--repository",
            &repository_id.to_string(),
            "--anchor",
            &base,
            "--goal",
            "refuse an unverified integrated base",
            "--proposals",
            proposals.to_str().expect("UTF-8 proposals path"),
        ],
    );
    let campaign_id_value = campaign["id"].as_i64().expect("campaign id");
    let campaign_id = campaign_id_value.to_string();
    let roots = wait_for_campaign(&state, &campaign_id, |campaign| {
        campaign["proposals"][0]["task_id"].is_number()
    });
    let root_task = roots["proposals"][0]["task_id"]
        .as_i64()
        .expect("root task id");
    assert!(daemon.shutdown().success());

    git(&repository_path, &["checkout", "-q", "-b", "unverified"]);
    fs::write(
        repository_path.join("unverified.txt"),
        "not merged on the authorized branch\n",
    )
    .expect("unverified file");
    git(&repository_path, &["add", "."]);
    git(
        &repository_path,
        &[
            "-c",
            "user.name=Usine Test",
            "-c",
            "user.email=usine@example.invalid",
            "commit",
            "-qm",
            "unverified candidate",
        ],
    );
    let unverified = revision(&repository_path);
    assert!(!git_succeeds(
        &repository_path,
        &["cat-file", "-e", &format!("{base}:unverified.txt")]
    ));
    {
        let mut connection = store::open(&state).expect("database");
        let job = store::start_code_job(&mut connection, repository_id, root_task, &base, "test")
            .expect("code job");
        store::record_code_job_candidate(&mut connection, job.id, &unverified).expect("candidate");
        store::finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(&unverified),
            &[],
            None,
            false,
        )
        .expect("finish code job");
        store::mark_task_merged(&mut connection, root_task, None).expect("merged");
    }

    let daemon = Daemon::start(&state);
    wait_for_log(&daemon, "does not contain integrated predecessor");
    let campaign = run_json(&state, &["campaign", "get", &campaign_id]);
    assert!(
        campaign["proposals"][1]["task_id"].is_null(),
        "an unverified authorized base must not admit the dependent"
    );
    assert!(
        campaign["proposals"][1]["base_sha"] == base,
        "the immutable proposal base is preserved"
    );
    assert!(daemon.shutdown().success());

    let mut connection = store::open(&state).expect("database");
    store::set_delivery_settings(
        &mut connection,
        repository_id,
        &DeliverySettings {
            base_branch: "missing".to_owned(),
            ..settings
        },
    )
    .expect("missing delivery branch");
    drop(connection);

    let daemon = Daemon::start(&state);
    wait_for_log(&daemon, "cannot fetch authorized branch missing");
    let campaign = run_json(&state, &["campaign", "get", &campaign_id]);
    assert!(
        campaign["proposals"][1]["task_id"].is_null(),
        "a missing authorized branch must not admit the dependent"
    );
    assert!(daemon.shutdown().success());
}

#[test]
fn wakes_campaign_assessment_once_and_accepts_matching_exact_sha_evidence() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base = revision(&repository_path);
    git(&repository_path, &["checkout", "-q", "-b", "candidate"]);
    fs::write(repository_path.join("candidate.txt"), "verified work\n").expect("candidate file");
    git(&repository_path, &["add", "."]);
    git(
        &repository_path,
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
    let candidate = revision(&repository_path);
    git(&repository_path, &["checkout", "-q", "-"]);
    let payload_path = temporary.path().join("assessment-payload.json");
    let wake_command = format!("cat > {}", payload_path.display());

    let daemon = Daemon::start(&state);
    let repository = run_json(
        &state,
        &[
            "repository",
            "register",
            repository_path.to_str().expect("UTF-8 repository path"),
        ],
    );
    let repository_id = repository["id"].as_i64().expect("repository id");
    run_json(
        &state,
        &[
            "repository",
            "configure-delivery",
            &repository_id.to_string(),
            "--owner",
            "acme",
            "--name",
            "widgets",
            "--base-branch",
            "main",
            "--trusted-reviewer",
            "compte-rendu",
            "--check",
            "compte-rendu",
            "--wake-command",
            &wake_command,
        ],
    );
    let proposals = write_proposals(
        temporary.path(),
        "assessment.json",
        json!([{
            "key": "only",
            "repository_id": repository_id,
            "base_sha": base,
            "merge": true,
        }]),
    );
    let campaign = run_json(
        &state,
        &[
            "campaign",
            "publish",
            "--repository",
            &repository_id.to_string(),
            "--anchor",
            &base,
            "--goal",
            "accept exact evidence",
            "--proposals",
            proposals.to_str().expect("UTF-8 proposals path"),
        ],
    );
    let campaign_id_value = campaign["id"].as_i64().expect("campaign id");
    let campaign_id = campaign_id_value.to_string();
    let released = wait_for_campaign(&state, &campaign_id, |campaign| {
        campaign["proposals"][0]["task_id"].is_number()
    });
    let task_id = released["proposals"][0]["task_id"]
        .as_i64()
        .expect("task id");
    assert!(daemon.shutdown().success());

    {
        let mut connection = store::open(&state).expect("database");
        let job = store::start_code_job(&mut connection, repository_id, task_id, &base, "test")
            .expect("code job");
        store::record_code_job_candidate(&mut connection, job.id, &candidate).expect("candidate");
        let checks = vec![store::CheckEvidence {
            id: "project".to_owned(),
            kind: store::CheckKind::Project,
            command: "cargo test".to_owned(),
            status: store::CheckStatus::Passed,
            exit_code: Some(0),
            output: "ok".to_owned(),
        }];
        store::finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(&candidate),
            &checks,
            None,
            false,
        )
        .expect("finish code job");
        store::replace_observations(
            &mut connection,
            task_id,
            &candidate,
            &[],
            &[],
            &[CheckFact {
                sha: candidate.clone(),
                name: "compte-rendu".to_owned(),
                run_id: 9,
                check_suite_id: 0,
                status: "completed".to_owned(),
                conclusion: Some("success".to_owned()),
            }],
        )
        .expect("selected check evidence");
        let task = store::get_task(&connection, task_id).expect("task");
        let branch = task.branch.expect("task branch");
        store::record_published_pull_request(
            &mut connection,
            task_id,
            &candidate,
            &PullRequestFact {
                number: 7,
                url: "https://github.com/acme/widgets/pull/7".to_owned(),
                state: "closed".to_owned(),
                head_sha: candidate.clone(),
                head_ref: branch,
                base_branch: "main".to_owned(),
                merged: true,
                merge_commit_sha: None,

                base_sha: String::new(),
                mergeable_state: None,
            },
        )
        .expect("published pull request");
        store::mark_task_merged(&mut connection, task_id, None).expect("merged");
    }

    let daemon = Daemon::start(&state);
    let assessed = wait_for_campaign(&state, &campaign_id, |campaign| {
        campaign["notifications"]
            .as_array()
            .is_some_and(|notifications| {
                notifications
                    .iter()
                    .any(|notification| notification["status"] == "succeeded")
            })
    });
    let trigger = assessed["notifications"][0]["trigger"]
        .as_str()
        .expect("assessment trigger")
        .to_owned();
    let payload: Value = serde_json::from_str(
        &fs::read_to_string(&payload_path).expect("assessment payload written"),
    )
    .expect("assessment payload JSON");
    assert_eq!(payload["campaign_id"], json!(campaign_id_value));
    assert_eq!(payload["trigger"], json!(trigger));
    assert_eq!(
        payload["proposals"][0]["task_candidate_sha"],
        json!(candidate)
    );
    assert_eq!(
        payload["proposals"][0]["delivery"]["published_sha"],
        json!(candidate)
    );
    assert_eq!(
        payload["proposals"][0]["checks"][0]["status"],
        json!("passed")
    );

    let accepted = run_json(
        &state,
        &[
            "campaign",
            "assess",
            &campaign_id,
            "--trigger",
            &trigger,
            "--verdict",
            "satisfied",
            "--summary",
            "the exact delivered candidate satisfies the Goal",
        ],
    );
    assert_eq!(accepted["status"], json!("accepted"));
    assert_eq!(accepted["assessment"]["accepted"], json!(true));
    assert!(daemon.shutdown().success());
}

#[test]
fn verified_corrective_work_resolves_the_assessed_failed_proposal() {
    let temporary = TempDir::new().expect("temp directory");
    let state = state_directory(&temporary);
    let repository_path = temporary.path().join("repository");
    init_repository(&repository_path);
    let base = revision(&repository_path);
    git(&repository_path, &["checkout", "-q", "-b", "correction"]);
    fs::write(repository_path.join("correction.txt"), "corrective work\n")
        .expect("correction file");
    git(&repository_path, &["add", "."]);
    git(
        &repository_path,
        &[
            "-c",
            "user.name=Usine Test",
            "-c",
            "user.email=usine@example.invalid",
            "commit",
            "-qm",
            "corrective work",
        ],
    );
    let candidate = revision(&repository_path);
    git(&repository_path, &["checkout", "-q", "-"]);
    let payload_path = temporary.path().join("gaps-payload.json");
    let wake_command = format!("cat > {}", payload_path.display());

    let daemon = Daemon::start(&state);
    let repository = run_json(
        &state,
        &[
            "repository",
            "register",
            repository_path.to_str().expect("UTF-8 repository path"),
        ],
    );
    let repository_id = repository["id"].as_i64().expect("repository id");
    run_json(
        &state,
        &[
            "repository",
            "configure-delivery",
            &repository_id.to_string(),
            "--owner",
            "acme",
            "--name",
            "widgets",
            "--base-branch",
            "main",
            "--trusted-reviewer",
            "compte-rendu",
            "--wake-command",
            &wake_command,
        ],
    );
    let proposals = write_proposals(
        temporary.path(),
        "gaps.json",
        json!([{
            "key": "root",
            "repository_id": repository_id,
            "base_sha": base,
            "merge": true,
        }]),
    );
    let campaign = run_json(
        &state,
        &[
            "campaign",
            "publish",
            "--repository",
            &repository_id.to_string(),
            "--anchor",
            &base,
            "--goal",
            "repair an incomplete Goal",
            "--proposals",
            proposals.to_str().expect("UTF-8 proposals path"),
        ],
    );
    let campaign_id_value = campaign["id"].as_i64().expect("campaign id");
    let campaign_id = campaign_id_value.to_string();
    let released = wait_for_campaign(&state, &campaign_id, |campaign| {
        campaign["proposals"][0]["task_id"].is_number()
    });
    let task_id = released["proposals"][0]["task_id"]
        .as_i64()
        .expect("task id");
    assert!(daemon.shutdown().success());

    {
        let mut connection = store::open(&state).expect("database");
        let job = store::start_code_job(&mut connection, repository_id, task_id, &base, "test")
            .expect("code job");
        store::finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Failed,
            None,
            &[],
            Some("implementer failed"),
            false,
        )
        .expect("failed code job");
    }

    let daemon = Daemon::start(&state);
    let assessed = wait_for_campaign(&state, &campaign_id, |campaign| {
        campaign["notifications"]
            .as_array()
            .is_some_and(|notifications| {
                notifications
                    .iter()
                    .any(|notification| notification["status"] == "succeeded")
            })
    });
    let trigger = assessed["notifications"][0]["trigger"]
        .as_str()
        .expect("assessment trigger");
    let gaps = run_json(
        &state,
        &[
            "campaign",
            "assess",
            &campaign_id,
            "--trigger",
            trigger,
            "--verdict",
            "gaps",
            "--summary",
            "the failed Task leaves a correctable gap",
        ],
    );
    assert_eq!(gaps["status"], json!("published"));
    assert_eq!(gaps["assessment"]["verdict"], json!("gaps"));
    assert_eq!(gaps["assessment"]["accepted"], json!(false));

    let corrective = write_proposals(
        temporary.path(),
        "corrective.json",
        json!([{
            "key": "corrective",
            "repository_id": repository_id,
            "base_sha": base,
            "acceptance": ["the corrective Task repairs the failed root"],
            "merge": true,
            "resolves": "root",
        }]),
    );
    let proposed = run_json(
        &state,
        &[
            "campaign",
            "propose",
            &campaign_id,
            "--proposals",
            corrective.to_str().expect("UTF-8 proposals path"),
        ],
    );
    assert_eq!(proposed["proposals"][1]["key"], json!("corrective"));
    assert_eq!(proposed["proposals"][1]["corrective"], json!(true));
    assert_eq!(proposed["proposals"][1]["resolves"], json!("root"));
    assert_eq!(
        proposed["proposals"][1]["assessment_trigger"],
        json!(trigger)
    );
    let admitted = wait_for_campaign(&state, &campaign_id, |campaign| {
        campaign["proposals"][1]["task_id"].is_number()
    });
    let corrective_task_id = admitted["proposals"][1]["task_id"]
        .as_i64()
        .expect("corrective task id");
    let task = run_json(&state, &["task", "get", &corrective_task_id.to_string()]);
    assert_eq!(task["status"], json!("admitted"));
    assert_eq!(task["base_sha"], json!(base));
    assert_eq!(
        task["acceptance"],
        json!(["the corrective Task repairs the failed root"])
    );
    assert_initially_preserved(&admitted);
    assert!(daemon.shutdown().success());

    {
        let mut connection = store::open(&state).expect("database");
        let job = store::start_code_job(
            &mut connection,
            repository_id,
            corrective_task_id,
            &base,
            "test",
        )
        .expect("corrective code job");
        store::record_code_job_candidate(&mut connection, job.id, &candidate).expect("candidate");
        store::finish_code_job(
            &mut connection,
            job.id,
            CodeJobStatus::Succeeded,
            Some(&candidate),
            &[],
            None,
            false,
        )
        .expect("corrective verification");
        let task = store::get_task(&connection, corrective_task_id).expect("corrective task");
        let branch = task.branch.expect("corrective branch");
        store::record_published_pull_request(
            &mut connection,
            corrective_task_id,
            &candidate,
            &PullRequestFact {
                number: 8,
                url: "https://github.com/acme/widgets/pull/8".to_owned(),
                state: "closed".to_owned(),
                head_sha: candidate.clone(),
                head_ref: branch,
                base_branch: "main".to_owned(),
                merged: true,
                merge_commit_sha: None,

                base_sha: String::new(),
                mergeable_state: None,
            },
        )
        .expect("corrective publication");
        store::mark_task_merged(&mut connection, corrective_task_id, None)
            .expect("corrective merged");
    }

    let daemon = Daemon::start(&state);
    run_json(&state, &["campaign", "checkpoint", &campaign_id]);
    let checkpointed = wait_for_campaign(&state, &campaign_id, |campaign| {
        campaign["notifications"]
            .as_array()
            .is_some_and(|notifications| {
                notifications.iter().any(|notification| {
                    notification["status"] == "succeeded"
                        && notification["trigger"]
                            .as_str()
                            .is_some_and(|trigger| trigger.starts_with("checkpoint:"))
                })
            })
    });
    let trigger = checkpointed["notifications"]
        .as_array()
        .expect("notifications")
        .iter()
        .rev()
        .find(|notification| {
            notification["status"] == "succeeded"
                && notification["trigger"]
                    .as_str()
                    .is_some_and(|trigger| trigger.starts_with("checkpoint:"))
        })
        .and_then(|notification| notification["trigger"].as_str())
        .expect("checkpoint assessment trigger");
    let accepted = run_json(
        &state,
        &[
            "campaign",
            "assess",
            &campaign_id,
            "--trigger",
            trigger,
            "--verdict",
            "satisfied",
            "--summary",
            "the verified correction resolves the assessed gap",
        ],
    );
    assert_eq!(accepted["status"], json!("accepted"));
    assert_eq!(accepted["assessment"]["accepted"], json!(true));
    assert_eq!(accepted["proposals"][0]["task_status"], json!("failed"));
    assert_eq!(accepted["proposals"][1]["task_status"], json!("merged"));
    assert_eq!(accepted["proposals"][1]["resolves"], json!("root"));
    assert!(daemon.shutdown().success());
}

fn assert_initially_preserved(campaign: &Value) {
    assert_eq!(campaign["proposals"][0]["key"], json!("root"));
    assert_eq!(campaign["proposals"][0]["base_sha"], campaign["anchor_sha"]);
    assert_eq!(campaign["proposals"][0]["corrective"], json!(false));
}
