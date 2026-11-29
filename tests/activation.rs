use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;
use usine::model::{ActivationPurpose, ActivationStatus, TaskStatus};

struct Harness {
    temporary: TempDir,
    state_dir: PathBuf,
    repository: PathBuf,
    base_sha: String,
    bin: PathBuf,
    host_home: PathBuf,
    hc_state: PathBuf,
    implementer: String,
}

impl Harness {
    fn new() -> Self {
        let temporary = TempDir::new().expect("temp dir");
        let repository = temporary.path().join("repository");
        let bin = temporary.path().join("bin");
        let host_home = temporary.path().join("host-home");
        let hc_state = temporary.path().join("hc");
        let state_dir = temporary.path().join("state");
        fs::create_dir_all(&repository).expect("repository");
        fs::create_dir_all(&state_dir).expect("state directory");
        fs::create_dir_all(&bin).expect("bin");
        fs::create_dir_all(&host_home).expect("host home");
        fs::create_dir_all(host_home.join(".config/gh")).expect("host gh config");
        fs::write(
            host_home.join(".config/gh/hosts.yml"),
            "github.com:\n    user: synthetic-host\n    oauth_token: synthetic-host-token\n",
        )
        .expect("synthetic host credential");
        fs::create_dir_all(&hc_state).expect("hc state");

        init_repository(&repository);
        let base_sha = git_output(&repository, &["rev-parse", "HEAD"]);
        write_program(&bin.join("hc"), FAKE_HC);
        write_program(&bin.join("fake-agent"), FAKE_AGENT);
        write_program(&bin.join("gh"), FAKE_GH);
        let implementer = serde_json::to_string(&json!({
            "program": "fake-agent",
            "args": [
                "--sandbox",
                "workspace-write",
                "--cd",
                "{worktree}",
                "{prompt}"
            ]
        }))
        .expect("implementer config");
        Self {
            state_dir,
            repository,
            base_sha,
            bin,
            host_home,
            hc_state,
            implementer,
            temporary,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temporary.path().join(name)
    }

    fn command(&self) -> Command {
        let path = format!(
            "{}:{}",
            self.bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut command = Command::new(env!("CARGO_BIN_EXE_usine"));
        command
            .arg("--state-dir")
            .arg(&self.state_dir)
            .env("USINE_IMPLEMENTER", &self.implementer)
            .env("HC_FAKE_STATE", &self.hc_state)
            .env("HOME", &self.host_home)
            .env("XDG_CONFIG_HOME", self.host_home.join(".config"))
            .env("XDG_CACHE_HOME", self.host_home.join(".cache"))
            .env("XDG_DATA_HOME", self.host_home.join(".local/share"))
            .env("XDG_STATE_HOME", self.host_home.join(".local/state"))
            .env("PATH", path)
            .env("GH_TOKEN", "forge-secret")
            .env("GITHUB_TOKEN", "forge-secret-2")
            .env("SSH_AUTH_SOCK", "/tmp/agent.sock")
            .env("GIT_ASKPASS", "/tmp/askpass")
            .env_remove("USINE_STATE_DIR")
            .env_remove("XDG_STATE_HOME");
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command().args(arguments).output().expect("run usine")
    }

    fn run_json(&self, arguments: &[&str]) -> Value {
        let output = self.run(arguments);
        assert_success(&output);
        serde_json::from_slice(&output.stdout).expect("json stdout")
    }

    fn register(&self, project_check: &str) {
        self.register_with_timeout(project_check, 10_000);
    }

    fn register_with_timeout(&self, project_check: &str, timeout_ms: u64) {
        let document = self.path("repository.json");
        fs::write(
            &document,
            serde_json::to_vec(&json!({
                "id": "alpha",
                "path": self.repository,
                "owner": "acme",
                "name": "alpha",
                "baseBranch": "main",
                "projectCheck": {
                    "command": project_check,
                    "timeoutMs": timeout_ms
                },
                "acceptanceChecks": [{
                    "id": "head",
                    "command": "git rev-parse HEAD > \"$HOME/check-head.txt\"",
                    "timeoutMs": 10000
                }]
            }))
            .expect("registration json"),
        )
        .expect("write registration");
        let output = self.run(&[
            "--json",
            "repository",
            "register",
            document.to_str().expect("registration path"),
        ]);
        assert_success(&output);
    }

    fn submit(&self, task_id: &str, instructions: &str) {
        let document = self.path(&format!("{task_id}.json"));
        fs::write(
            &document,
            serde_json::to_vec(&json!({
                "id": task_id,
                "repositoryId": "alpha",
                "baseSha": self.base_sha,
                "instructions": instructions,
                "acceptance": ["The project check passes"],
                "nonGoals": ["No deployment"]
            }))
            .expect("contract json"),
        )
        .expect("write contract");
        let output = self.run(&[
            "--json",
            "task",
            "submit",
            document.to_str().expect("contract path"),
        ]);
        assert_success(&output);
    }

    fn activation_state(&self, terminal: &str) -> PathBuf {
        self.hc_state.join(terminal)
    }

    fn terminal(&self, task_id: &str, activation: i64) -> String {
        usine::herdr::terminal_name(&self.state_dir, "alpha", task_id, activation)
    }

    fn brief_path(&self, task_id: &str, activation: i64) -> PathBuf {
        self.state_dir
            .join("briefs")
            .join(task_id)
            .join(activation.to_string())
            .join("brief.md")
    }

    fn worker_home(&self, task_id: &str, activation: i64) -> PathBuf {
        self.state_dir
            .join("runtime/worker-home")
            .join(task_id)
            .join(activation.to_string())
    }

    fn check_home(&self, task_id: &str, activation: i64) -> PathBuf {
        self.state_dir
            .join("runtime/check-home")
            .join(task_id)
            .join(activation.to_string())
    }

    fn shared_exclude(&self) -> PathBuf {
        self.repository.join(".git/info/exclude")
    }
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_failure_code(output: &Output, code: &str) {
    assert!(!output.status.success(), "command unexpectedly succeeded");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let human = format!("error[{code}]");
    let json = format!("\"code\":\"{code}\"");
    assert!(
        stderr.contains(&human) || stderr.contains(&json),
        "expected code {code} in stderr: {stderr}"
    );
}

fn init_repository(repository: &Path) {
    git_checked(repository, &["init", "-q", "-b", "main"]);
    fs::write(repository.join("README.md"), "base\n").expect("readme");
    git_checked(repository, &["add", "README.md"]);
    git_checked(repository, &["commit", "-q", "-m", "Base"]);
}

fn git_command(repository: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(repository)
        .args(arguments)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Usine Test")
        .env("GIT_AUTHOR_EMAIL", "usine@example.test")
        .env("GIT_COMMITTER_NAME", "Usine Test")
        .env("GIT_COMMITTER_EMAIL", "usine@example.test");
    command
}

fn git_output(repository: &Path, arguments: &[&str]) -> String {
    let output = git_command(repository, arguments)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn git_checked(repository: &Path, arguments: &[&str]) {
    let _ = git_output(repository, arguments);
}

fn write_program(path: &Path, body: &str) {
    fs::write(path, body).expect("write program");
    let mut permissions = fs::metadata(path).expect("program metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("program permissions");
}

fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if predicate() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("condition was not reached within {timeout:?}");
}

#[test]
fn activates_freezes_a_clean_candidate_runs_exact_checks_and_reclaims_the_terminal() {
    let harness = Harness::new();
    harness.register("test -f agent-output.txt");
    harness.submit("task-1", "Create the implementation output and commit it.");
    let exclude_before = fs::read(harness.shared_exclude()).expect("shared exclude");

    let activated = harness.run_json(&["--json", "task", "activate", "task-1"]);
    assert_eq!(activated["activation"]["status"], "running");
    assert_eq!(
        activated["activation"]["terminal"],
        harness.terminal("task-1", 1)
    );
    let terminal = activated["activation"]["terminal"].as_str().unwrap();
    let worktree = PathBuf::from(activated["activation"]["worktree"].as_str().unwrap());
    assert!(worktree.is_dir());
    let brief_path = harness.brief_path("task-1", 1);
    let brief = fs::read_to_string(&brief_path).expect("brief");
    assert!(brief.contains("Create the implementation output"));
    assert_eq!(
        fs::metadata(&brief_path)
            .expect("brief metadata")
            .permissions()
            .mode()
            & 0o777,
        0o444
    );
    assert!(!worktree.join("brief.md").exists());

    let terminal_state = harness.activation_state(terminal);
    let labels = fs::read_to_string(terminal_state.join("labels")).expect("labels");
    assert!(labels.contains("usine=implementer"));
    assert!(labels.contains("usine-task=task-1"));
    assert!(labels.contains("usine-activation=1"));
    assert!(terminal_state.join("finished").is_file());

    let environment = fs::read_to_string(harness.worker_home("task-1", 1).join("worker-env.txt"))
        .expect("worker env");
    assert!(environment.contains("HOME="));
    for forbidden in [
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "SSH_AUTH_SOCK",
        "GIT_ASKPASS",
        "USINE_IMPLEMENTER",
        "HC_FAKE_STATE",
    ] {
        assert!(
            !environment.lines().any(|line| line.starts_with(forbidden)),
            "worker environment leaked {forbidden}: {environment}"
        );
    }

    let settled = harness.run_json(&["--json", "task", "settle", "task-1"]);
    assert_eq!(settled["status"], "checked");
    assert_eq!(settled["activation"]["status"], "checked");
    let candidate = settled["activation"]["candidateSha"]
        .as_str()
        .expect("candidate");
    assert_eq!(candidate.len(), 40);
    assert_ne!(candidate, harness.base_sha);
    assert!(
        candidate
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    );
    let candidate_ref = usine::workspace::candidate_ref(candidate);
    assert_eq!(
        git_output(&harness.repository, &["rev-parse", &candidate_ref]),
        candidate
    );
    assert_eq!(
        git_output(
            &harness.repository,
            &["show", "-s", "--format=%an <%ae>", candidate]
        ),
        "Usine Implementer <usine@localhost>"
    );
    let checks = settled["checks"].as_array().expect("checks");
    assert_eq!(checks.len(), 2);
    assert!(checks.iter().all(|check| check["status"] == "passed"));
    assert_eq!(
        fs::read_to_string(harness.check_home("task-1", 1).join("check-head.txt"))
            .expect("check head")
            .trim(),
        candidate
    );

    assert!(!terminal_state.exists(), "terminal was not reclaimed");
    assert!(!worktree.exists(), "writer worktree was not reclaimed");
    assert_eq!(
        fs::read(harness.shared_exclude()).expect("shared exclude after"),
        exclude_before
    );
    let worktrees = git_output(&harness.repository, &["worktree", "list", "--porcelain"]);
    assert!(!worktrees.contains(worktree.to_str().unwrap()));
    git_checked(
        &harness.repository,
        &["cat-file", "-e", &format!("{candidate}^{{commit}}")],
    );
    git_checked(
        &harness.repository,
        &["merge-base", "--is-ancestor", &harness.base_sha, candidate],
    );
    let files = git_output(
        &harness.repository,
        &["show", "--name-only", "--format=", candidate],
    );
    assert!(!files.lines().any(|line| line == "brief.md"));
}

#[test]
fn workers_and_checks_do_not_discover_host_gh_credentials() {
    let harness = Harness::new();
    harness.register("gh && test -f agent-output.txt");
    harness.submit("task-1", "Create the implementation output and commit it.");

    harness.run_json(&["--json", "task", "activate", "task-1"]);
    let worker_home = harness.worker_home("task-1", 1);
    let environment =
        fs::read_to_string(worker_home.join("worker-env.txt")).expect("worker environment");
    assert!(environment.lines().any(|line| {
        line.starts_with("HOME=") && line.ends_with("runtime/worker-home/task-1/1")
    }));
    assert!(environment.lines().any(|line| {
        line.starts_with("XDG_CONFIG_HOME=")
            && line.ends_with("runtime/worker-home/task-1/1/.config")
    }));
    assert!(!environment.contains(&harness.host_home.display().to_string()));
    assert!(!environment.contains("synthetic-host-token"));
    assert_eq!(
        fs::read_to_string(worker_home.join("worker-gh.txt"))
            .expect("worker gh check")
            .trim(),
        "allowed"
    );

    let settled = harness.run_json(&["--json", "task", "settle", "task-1"]);
    assert_eq!(settled["status"], "checked");
    assert_eq!(settled["checks"][0]["status"], "passed");
    assert!(
        !harness
            .check_home("task-1", 1)
            .join(".config/gh/hosts.yml")
            .exists()
    );
}

#[test]
fn relative_implementer_program_resolves_from_a_relative_path_entry() {
    let harness = Harness::new();
    harness.register("test -f agent-output.txt");
    harness.submit("task-1", "Create the implementation output and commit it.");

    let host_path = std::env::var("PATH").unwrap_or_default();
    let implementer = serde_json::to_string(&json!({
        "program": "fake-agent",
        "args": ["--sandbox", "workspace-write", "--cd", "{worktree}", "{prompt}"]
    }))
    .expect("implementer config");
    let output = harness
        .command()
        .current_dir(harness.temporary.path())
        .env("PATH", format!("bin:{host_path}"))
        .env("USINE_IMPLEMENTER", implementer)
        .args(["--json", "task", "activate", "task-1"])
        .output()
        .expect("activate");
    assert_success(&output);

    let settled = harness.run_json(&["--json", "task", "settle", "task-1"]);
    assert_eq!(settled["status"], "checked");
}

#[test]
fn rejects_an_activation_that_makes_no_commit() {
    let harness = Harness::new();
    harness.register("test -f agent-output.txt");
    harness.submit("task-1", "NO_COMMIT");

    harness.run_json(&["--json", "task", "activate", "task-1"]);
    let output = harness.run(&["--json", "task", "settle", "task-1"]);
    assert_failure_code(&output, "empty_candidate");

    let task = harness.run_json(&["--json", "task", "get", "task-1"]);
    assert_eq!(task["status"], "admitted");
    assert_eq!(task["activation"]["status"], "failed");
    assert_eq!(task["activation"]["error"], "empty_candidate");
    assert!(task["activation"]["candidateSha"].is_null());
    assert!(task["checks"].as_array().unwrap().is_empty());
    assert!(
        !harness
            .activation_state(&harness.terminal("task-1", 1))
            .exists()
    );
}

#[test]
fn preserves_a_project_owned_brief_and_shared_git_exclude() {
    let mut harness = Harness::new();
    fs::write(harness.repository.join("brief.md"), "project-owned brief\n").expect("project brief");
    git_checked(&harness.repository, &["add", "brief.md"]);
    git_checked(
        &harness.repository,
        &["commit", "-q", "-m", "Project brief"],
    );
    harness.base_sha = git_output(&harness.repository, &["rev-parse", "HEAD"]);
    harness.register("test -f agent-output.txt");
    harness.submit("task-1", "Create the implementation output and commit it.");
    let exclude_before = fs::read(harness.shared_exclude()).expect("shared exclude");

    let activated = harness.run_json(&["--json", "task", "activate", "task-1"]);
    let worktree = PathBuf::from(activated["activation"]["worktree"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(worktree.join("brief.md")).expect("project brief"),
        "project-owned brief\n"
    );
    let task_brief = fs::read_to_string(harness.brief_path("task-1", 1)).expect("task brief");
    assert!(task_brief.contains("Create the implementation output"));

    let settled = harness.run_json(&["--json", "task", "settle", "task-1"]);
    let candidate = settled["activation"]["candidateSha"]
        .as_str()
        .expect("candidate");
    let files = git_output(
        &harness.repository,
        &["show", "--name-only", "--format=", candidate],
    );
    assert!(!files.lines().any(|line| line == "brief.md"));
    assert_eq!(
        fs::read(harness.shared_exclude()).expect("shared exclude after"),
        exclude_before
    );
}

#[test]
fn cancellation_fences_late_activation_and_settle_transitions() {
    let harness = Harness::new();
    harness.register("test -f agent-output.txt");
    harness.submit("task-1", "Create the implementation output and commit it.");
    let mut connection = usine::db::open(&harness.state_dir).expect("database");
    let activation = usine::store::begin_activation(
        &mut connection,
        "task-1",
        &harness.base_sha,
        ActivationPurpose::Implement,
        None,
        |task, number| (format!("terminal-fence-{number}"), task.id.clone()),
    )
    .expect("begin activation");
    assert_eq!(activation.status, ActivationStatus::Preparing);

    let cancelled = usine::store::cancel_activation(&mut connection, "task-1")
        .expect("cancel")
        .expect("activation");
    assert_eq!(cancelled.status, ActivationStatus::Cancelled);

    let error = usine::store::mark_activation_running(&connection, "task-1", activation.number)
        .expect_err("late running transition must fail");
    assert_eq!(error.code(), "activation_state_changed");
    let error = usine::store::record_candidate(
        &mut connection,
        "task-1",
        activation.number,
        &harness.base_sha,
    )
    .expect_err("late candidate transition must fail");
    assert_eq!(error.code(), "activation_state_changed");
    let error = usine::store::finish_activation(
        &mut connection,
        "task-1",
        activation.number,
        ActivationStatus::Candidate,
        ActivationStatus::Checked,
        None,
        Some(TaskStatus::Checked),
    )
    .expect_err("late checked transition must fail");
    assert_eq!(error.code(), "activation_state_changed");

    let task = usine::store::get_task(&connection, "task-1")
        .expect("task")
        .expect("task exists");
    assert_ne!(task.task.status, TaskStatus::Checked);
}

#[test]
fn repair_entry_requires_the_latest_checked_candidate() {
    let harness = Harness::new();
    harness.register("test -f agent-output.txt");
    harness.submit("task-1", "Create the implementation output and commit it.");

    let mut connection = usine::db::open(&harness.state_dir).expect("database");
    let error = usine::activation::activate_repair(
        &mut connection,
        &harness.state_dir,
        "task-1",
        &harness.base_sha,
        1,
        "Review body",
        &[],
    )
    .expect_err("repair without a checked Candidate must fail");
    assert_eq!(error.code(), "repair_requires_checked_candidate");

    harness.run_json(&["--json", "task", "activate", "task-1"]);
    let settled = harness.run_json(&["--json", "task", "settle", "task-1"]);
    let candidate = settled["activation"]["candidateSha"]
        .as_str()
        .expect("candidate")
        .to_owned();
    let mut connection = usine::db::open(&harness.state_dir).expect("database");
    let error = usine::activation::activate_repair(
        &mut connection,
        &harness.state_dir,
        "task-1",
        "1111111111111111111111111111111111111111",
        1,
        "Review body",
        &[],
    )
    .expect_err("repair from a non-latest Candidate must fail");
    assert_eq!(error.code(), "repair_requires_checked_candidate");
    assert_ne!(candidate, harness.base_sha);
}

#[test]
fn maximum_length_task_id_uses_bounded_names_and_the_exact_sha_ref() {
    let harness = Harness::new();
    let task_id = format!("t{}", "a".repeat(127));
    harness.register("test -f agent-output.txt");
    harness.submit(&task_id, "Create the implementation output and commit it.");

    let activated = harness.run_json(&["--json", "task", "activate", &task_id]);
    let terminal = activated["activation"]["terminal"]
        .as_str()
        .expect("terminal");
    assert!(terminal.len() <= 32);
    let settled = harness.run_json(&["--json", "task", "settle", &task_id]);
    let candidate = settled["activation"]["candidateSha"]
        .as_str()
        .expect("candidate");
    let reference = usine::workspace::candidate_ref(candidate);
    assert!(reference.len() < 255);
    assert_eq!(
        git_output(&harness.repository, &["rev-parse", &reference]),
        candidate
    );
}

#[test]
fn candidate_ref_failure_preserves_the_only_candidate_worktree() {
    let harness = Harness::new();
    harness.register("test -f agent-output.txt");
    harness.submit("task-1", "Create the implementation output and commit it.");
    let activated = harness.run_json(&["--json", "task", "activate", "task-1"]);
    let worktree = PathBuf::from(
        activated["activation"]["worktree"]
            .as_str()
            .expect("worktree"),
    );
    let candidate = git_output(&worktree, &["rev-parse", "HEAD"]);
    let reference = usine::workspace::candidate_ref(&candidate);
    assert!(reference.contains(&candidate));
    fs::write(
        harness.repository.join(".git/refs/usine"),
        "blocked ref parent",
    )
    .expect("blocked ref parent");

    let output = harness.run(&["--json", "task", "settle", "task-1"]);
    assert_failure_code(&output, "candidate_retain_failed");
    assert!(worktree.exists(), "the only candidate worktree was removed");
    let task = harness.run_json(&["--json", "task", "get", "task-1"]);
    assert_eq!(task["activation"]["error"], "candidate_retain_failed");
    harness.run_json(&["--json", "task", "cancel", "task-1"]);
}

#[test]
fn later_checks_do_not_see_tracked_changes_from_an_earlier_check() {
    let harness = Harness::new();
    harness.register("printf changed > README.md && test -f agent-output.txt");
    harness.submit("task-1", "Create the implementation output and commit it.");
    harness.run_json(&["--json", "task", "activate", "task-1"]);

    let output = harness.run(&["--json", "task", "settle", "task-1"]);
    assert_failure_code(&output, "check_modified_candidate");
    assert!(
        !harness
            .check_home("task-1", 1)
            .join("check-head.txt")
            .exists()
    );
    let task = harness.run_json(&["--json", "task", "get", "task-1"]);
    assert_eq!(task["status"], "candidate");
    assert_eq!(task["activation"]["status"], "failed");
    assert_eq!(task["activation"]["error"], "check_modified_candidate");
    harness.run_json(&["--json", "task", "cancel", "task-1"]);
}

#[test]
fn stale_settle_and_failed_terminal_cleanup_preserve_the_worktree() {
    let harness = Harness::new();
    harness.register("test -f agent-output.txt");
    harness.submit("task-1", "LEAVE_DIRTY");
    let activated = harness.run_json(&["--json", "task", "activate", "task-1"]);
    let worktree = PathBuf::from(
        activated["activation"]["worktree"]
            .as_str()
            .expect("worktree"),
    );
    assert!(worktree.join("agent-output.txt").exists());
    fs::write(harness.hc_state.join("wait-gate"), "wait").expect("wait gate");

    let settle = harness
        .command()
        .args(["--json", "task", "settle", "task-1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn settle");
    wait_until(Duration::from_secs(5), || {
        harness
            .activation_state(&harness.terminal("task-1", 1))
            .join("waiting")
            .is_file()
    });

    fs::write(harness.hc_state.join("fail-kill"), "fail").expect("failure marker");
    let cancel = harness.run(&["--json", "task", "cancel", "task-1"]);
    assert_failure_code(&cancel, "hc_error");
    assert!(worktree.join("agent-output.txt").exists());

    fs::write(harness.hc_state.join("wait-release"), "run").expect("release wait");
    let settled = settle.wait_with_output().expect("settle output");
    assert_failure_code(&settled, "activation_state_changed");
    let task = harness.run_json(&["--json", "task", "get", "task-1"]);
    assert_eq!(task["activation"]["status"], "cancelled");
    assert!(
        worktree.join("agent-output.txt").exists(),
        "stale settle must not remove a dirty worktree"
    );
}

#[test]
fn settle_timeout_records_timed_out_and_preserves_the_dirty_worktree() {
    let harness = Harness::new();
    harness.register("test -f agent-output.txt");
    harness.submit("task-1", "LEAVE_DIRTY");
    fs::write(harness.hc_state.join("run-hold"), "hold").expect("hold terminal");

    let activated = harness.run_json(&["--json", "task", "activate", "task-1"]);
    let worktree = PathBuf::from(
        activated["activation"]["worktree"]
            .as_str()
            .expect("worktree"),
    );
    assert!(worktree.join("agent-output.txt").exists());

    let output = harness.run(&["--json", "task", "settle", "task-1", "--timeout", "1"]);
    assert_failure_code(&output, "activation_timeout");
    let task = harness.run_json(&["--json", "task", "get", "task-1"]);
    assert_eq!(task["activation"]["status"], "timed_out");
    assert!(
        worktree.join("agent-output.txt").exists(),
        "timed-out worktree was removed before explicit cancellation"
    );
    assert!(
        !harness
            .activation_state(&harness.terminal("task-1", 1))
            .exists()
    );
    harness.run_json(&["--json", "task", "cancel", "task-1"]);
    assert!(!worktree.exists());
}

#[test]
fn normal_check_exit_reclaims_background_process_group() {
    let harness = Harness::new();
    harness.register(
        "(sleep 1; printf late > \"$HOME/normal-check-leak.txt\") & test -f agent-output.txt",
    );
    harness.submit("task-1", "Create the implementation output and commit it.");
    harness.run_json(&["--json", "task", "activate", "task-1"]);
    let settled = harness.run_json(&["--json", "task", "settle", "task-1"]);
    assert_eq!(settled["status"], "checked");

    std::thread::sleep(Duration::from_millis(1200));
    assert!(
        !harness
            .check_home("task-1", 1)
            .join("normal-check-leak.txt")
            .exists(),
        "a normally exited check left its process group running"
    );
}

#[test]
fn cleanup_leaves_an_unregistered_directory_untouched() {
    let harness = Harness::new();
    let unowned = harness.state_dir.join("unowned");
    fs::create_dir_all(&unowned).expect("unowned directory");
    fs::write(unowned.join("keep.txt"), "keep").expect("unowned content");

    usine::workspace::cleanup_worktree(&harness.repository, &unowned).expect("cleanup");
    assert_eq!(
        fs::read_to_string(unowned.join("keep.txt")).expect("unowned content after"),
        "keep"
    );
}

#[test]
fn cleanup_propagates_git_failures_without_deleting_the_directory() {
    let harness = Harness::new();
    let not_a_repository = harness.path("not-a-repository");
    fs::create_dir_all(&not_a_repository).expect("not a repository");
    let directory = harness.state_dir.join("directory");
    fs::create_dir_all(&directory).expect("directory");
    fs::write(directory.join("keep.txt"), "keep").expect("directory content");

    let error = usine::workspace::cleanup_worktree(&not_a_repository, &directory)
        .expect_err("git failure must propagate");
    assert_eq!(error.code(), "git_error");
    assert_eq!(
        fs::read_to_string(directory.join("keep.txt")).expect("directory content after"),
        "keep"
    );
}

#[test]
fn rejects_a_dirty_worktree_and_cancel_reclaims_it() {
    let harness = Harness::new();
    harness.register("test -f agent-output.txt");
    harness.submit("task-1", "LEAVE_DIRTY");

    harness.run_json(&["--json", "task", "activate", "task-1"]);
    let output = harness.run(&["--json", "task", "settle", "task-1"]);
    assert_failure_code(&output, "dirty_worktree");
    let task = harness.run_json(&["--json", "task", "get", "task-1"]);
    assert_eq!(task["activation"]["error"], "dirty_worktree");
    let worktree = PathBuf::from(task["activation"]["worktree"].as_str().unwrap());
    assert!(worktree.exists());

    let cleaned = harness.run_json(&["--json", "task", "cancel", "task-1"]);
    assert_eq!(cleaned["activation"]["status"], "failed");
    assert!(!worktree.exists());
    assert!(
        !harness
            .activation_state(&harness.terminal("task-1", 1))
            .exists()
    );
}

#[test]
fn records_a_failed_check_without_accepting_the_candidate() {
    let harness = Harness::new();
    harness.register("test -f never-created");
    harness.submit("task-1", "Create the implementation output and commit it.");

    harness.run_json(&["--json", "task", "activate", "task-1"]);
    let output = harness.run(&["--json", "task", "settle", "task-1"]);
    assert_failure_code(&output, "checks_failed");

    let task = harness.run_json(&["--json", "task", "get", "task-1"]);
    assert_eq!(task["status"], "candidate");
    assert_eq!(task["activation"]["status"], "failed");
    assert_eq!(task["activation"]["error"], "checks_failed");
    let candidate = task["activation"]["candidateSha"]
        .as_str()
        .expect("candidate");
    let checks = task["checks"].as_array().expect("checks");
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0]["name"], "project");
    assert_eq!(checks[0]["candidateSha"], candidate);
    assert_eq!(checks[0]["status"], "failed");
    assert!(
        !harness
            .activation_state(&harness.terminal("task-1", 1))
            .exists()
    );
}

#[test]
fn timeout_stops_the_check_process_group_before_checkout_cleanup() {
    let harness = Harness::new();
    harness.register_with_timeout(
        "(sleep 1; printf late > \"$HOME/check-timeout-leak.txt\") & sleep 10",
        200,
    );
    harness.submit("task-1", "Create the implementation output and commit it.");

    harness.run_json(&["--json", "task", "activate", "task-1"]);
    let output = harness.run(&["--json", "task", "settle", "task-1"]);
    assert_failure_code(&output, "checks_failed");

    std::thread::sleep(Duration::from_millis(1200));
    assert!(
        !harness
            .check_home("task-1", 1)
            .join("check-timeout-leak.txt")
            .exists(),
        "a timed-out check left a process-group child running"
    );
    let checkouts = harness.state_dir.join("checkouts");
    if checkouts.exists() {
        assert_eq!(
            fs::read_dir(&checkouts).expect("checkouts").count(),
            0,
            "the disposable checkout was not removed"
        );
    }
    harness.run_json(&["--json", "task", "cancel", "task-1"]);
}

#[test]
fn invalid_task_ids_do_not_create_lock_files_outside_the_lock_directory() {
    let harness = Harness::new();
    let cancel = harness.run(&["--json", "task", "cancel", "../escape"]);
    assert_failure_code(&cancel, "task_not_found");
    let activate = harness.run(&["--json", "task", "activate", "../../escape"]);
    assert_failure_code(&activate, "task_not_found");
    assert!(!harness.state_dir.join("escape.lock").exists());
    assert!(
        !harness
            .state_dir
            .parent()
            .expect("state parent")
            .join("escape.lock")
            .exists()
    );
}

#[test]
fn concurrent_activate_and_cancel_share_the_task_critical_section() {
    let harness = Harness::new();
    harness.register("test -f agent-output.txt");
    harness.submit("task-1", "Create the implementation output and commit it.");
    fs::write(harness.hc_state.join("run-gate"), "wait").expect("run gate");

    let activate = harness
        .command()
        .args(["--json", "task", "activate", "task-1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn activate");
    wait_until(Duration::from_secs(5), || {
        harness
            .activation_state(&harness.terminal("task-1", 1))
            .is_dir()
    });
    let mut cancel = harness
        .command()
        .args(["--json", "task", "cancel", "task-1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cancel");
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        cancel.try_wait().expect("cancel status").is_none(),
        "cancel returned while activation startup held the task lock"
    );
    fs::write(harness.hc_state.join("run-gate-release"), "run").expect("release run gate");

    let activated = activate.wait_with_output().expect("activate output");
    let cancelled = cancel.wait_with_output().expect("cancel output");
    assert_success(&activated);
    assert_success(&cancelled);
    assert!(
        !harness
            .activation_state(&harness.terminal("task-1", 1))
            .exists()
    );
    let task = harness.run_json(&["--json", "task", "get", "task-1"]);
    assert_eq!(task["activation"]["status"], "cancelled");
    let worktree = PathBuf::from(task["activation"]["worktree"].as_str().expect("worktree"));
    assert!(!worktree.exists());
}

#[test]
fn running_host_check_prevents_activation_replacement() {
    let harness = Harness::new();
    harness.register_with_timeout(
        "while [ ! -f \"$HOME/check-release\" ]; do sleep 0.05; done; test -f agent-output.txt",
        10_000,
    );
    harness.submit("task-1", "Create the implementation output and commit it.");
    harness.run_json(&["--json", "task", "activate", "task-1"]);

    let settle = harness
        .command()
        .args(["--json", "task", "settle", "task-1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn settle");
    wait_until(Duration::from_secs(5), || {
        let task = harness.run_json(&["--json", "task", "get", "task-1"]);
        task["activation"]["status"] == "checking"
    });

    let replacement = harness.run(&["--json", "task", "activate", "task-1"]);
    assert_failure_code(&replacement, "activation_running");

    let mut cancel = harness
        .command()
        .args(["--json", "task", "cancel", "task-1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cancel");
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        cancel.try_wait().expect("cancel status").is_none(),
        "cancel returned before the bounded host check finished"
    );

    let release = harness.check_home("task-1", 1).join("check-release");
    fs::write(&release, "run").expect("release check");
    let settled = settle.wait_with_output().expect("settle output");
    assert_success(&settled);
    let cancelled = cancel.wait_with_output().expect("cancel output");
    assert_success(&cancelled);
    let task = harness.run_json(&["--json", "task", "get", "task-1"]);
    assert_eq!(task["status"], "checked");
    assert_eq!(task["activation"]["status"], "checked");
}

#[test]
fn cancel_reclaims_a_running_terminal_and_worktree() {
    let harness = Harness::new();
    harness.register("test -f agent-output.txt");
    harness.submit("task-1", "Create the implementation output and commit it.");

    let activated = harness.run_json(&["--json", "task", "activate", "task-1"]);
    let worktree = PathBuf::from(activated["activation"]["worktree"].as_str().unwrap());
    assert!(worktree.exists());

    let cancelled = harness.run_json(&["--json", "task", "cancel", "task-1"]);
    assert_eq!(cancelled["activation"]["status"], "cancelled");
    assert_eq!(cancelled["status"], "admitted");
    assert!(!worktree.exists());
    assert!(
        !harness
            .activation_state(&harness.terminal("task-1", 1))
            .exists()
    );
}

#[test]
fn refuses_to_start_an_implementer_without_the_native_write_sandbox() {
    let mut harness = Harness::new();
    harness.register("test -f agent-output.txt");
    harness.submit("task-1", "Create the implementation output and commit it.");
    harness.implementer = serde_json::to_string(&json!({
        "program": "fake-agent",
        "args": ["--cd", "{worktree}", "{prompt}"]
    }))
    .expect("implementer config");

    let output = harness.run(&["--json", "task", "activate", "task-1"]);
    assert_failure_code(&output, "implementer_unavailable");
    let task = harness.run_json(&["--json", "task", "get", "task-1"]);
    assert_eq!(task["activation"]["status"], "failed");
    assert!(
        !harness
            .activation_state(&harness.terminal("task-1", 1))
            .exists()
    );
}

const FAKE_GH: &str = r#"#!/bin/sh
if [ -f "$HOME/.config/gh/hosts.yml" ]; then
  exit 42
fi
if [ -n "${XDG_CONFIG_HOME:-}" ] && [ -f "$XDG_CONFIG_HOME/gh/hosts.yml" ]; then
  exit 42
fi
exit 0
"#;

const FAKE_HC: &str = r#"#!/bin/sh
set -u
state=${HC_FAKE_STATE:?}
command=$1
shift
case "$command" in
run)
  name=
  cwd=
  : > "$state/.labels.$$"
  while [ $# -gt 0 ]; do
    case "$1" in
      --name) name=$2; shift 2 ;;
      --cwd) cwd=$2; shift 2 ;;
      --label) printf '%s\n' "$2" >> "$state/.labels.$$"; shift 2 ;;
      --bg|--json|--no-parent) shift ;;
      --) shift; break ;;
      *) shift ;;
    esac
  done
  dir="$state/$name"
  rm -rf "$dir"
  mkdir -p "$dir"
  mv "$state/.labels.$$" "$dir/labels"
  printf '%s' "$cwd" > "$dir/cwd"
  if [ -f "$state/run-gate" ]; then
    while [ ! -f "$state/run-gate-release" ]; do sleep 0.05; done
  fi
  ( cd "$cwd" && "$@" ) > "$dir/output" 2>&1
  code=$?
  printf '%s' "$code" > "$dir/exit"
  if [ ! -f "$state/run-hold" ]; then
    : > "$dir/finished"
  fi
  printf '{"address":"t1","agent":"fake","cwd":"%s","name":"%s","state":"live","turn":0}\n' "$cwd" "$name"
  ;;
get)
  name=$1
  dir="$state/$name"
  if [ ! -d "$dir" ]; then
    echo '{"error":{"kind":"not_found","message":"no terminal"}}'
    exit 3
  fi
  word=finished
  if [ ! -f "$dir/finished" ]; then word=live; fi
  code=0
  if [ -f "$dir/exit" ]; then code=$(cat "$dir/exit"); fi
  printf '{"name":"%s","state":"%s","exit_code":%s,"labels":{' "$name" "$word" "$code"
  first=1
  if [ -f "$dir/labels" ]; then
    while IFS= read -r line; do
      key=${line%%=*}
      value=${line#*=}
      if [ $first -eq 1 ]; then first=0; else printf ','; fi
      printf '"%s":"%s"' "$key" "$value"
    done < "$dir/labels"
  fi
  printf '}}\n'
  ;;
wait)
  name=$1
  dir="$state/$name"
  if [ ! -d "$dir" ]; then
    echo '{"error":{"kind":"not_found"}}'
    exit 3
  fi
  timeout=1
  previous=
  for argument in "$@"; do
    if [ "$previous" = "--timeout" ]; then timeout=$argument; fi
    previous=$argument
  done
  : > "$dir/waiting"
  if [ -f "$state/wait-gate" ]; then
    while [ ! -f "$state/wait-release" ]; do sleep 0.05; done
  fi
  if [ ! -f "$dir/finished" ]; then
    sleep "$timeout"
    echo '{"terminal":"'"$name"'","ended":false,"reason":"timeout","turn":0,"children":[]}'
    exit 0
  fi
  code=$(cat "$dir/exit")
  printf '{"terminal":"%s","ended":true,"reason":"exit","status":null,"exit_code":%s,"turn":0,"children":[]}\n' "$name" "$code"
  ;;
kill)
  name=$1
  dir="$state/$name"
  if [ ! -d "$dir" ]; then
    echo '{"error":{"kind":"not_found"}}'
    exit 3
  fi
  if [ -f "$state/fail-kill" ]; then
    echo '{"error":{"kind":"unavailable","message":"kill failed"}}'
    exit 1
  fi
  : > "$dir/finished"
  printf '{"name":"%s","state":"finished"}\n' "$name"
  ;;
rm)
  name=$1
  dir="$state/$name"
  if [ ! -d "$dir" ]; then
    echo '{"error":{"kind":"not_found"}}'
    exit 3
  fi
  rm -rf "$dir"
  printf '{"removed":"t1"}\n'
  ;;
*)
  echo '{}'
  ;;
esac
"#;

const FAKE_AGENT: &str = r#"#!/bin/sh
set -eu
sandbox=
worktree=
prompt=
while [ $# -gt 0 ]; do
  case "$1" in
    --sandbox) sandbox=$2; shift 2 ;;
    --cd) worktree=$2; shift 2 ;;
    --*) shift ;;
    *) prompt=$1; shift ;;
  esac
done
if [ "$sandbox" != "workspace-write" ]; then
  echo "missing native write sandbox" >&2
  exit 20
fi
if [ -z "$worktree" ]; then
  echo "missing worktree" >&2
  exit 21
fi
brief=$(printf '%s\n' "$prompt" | sed -n '1s/^Brief: //p')
if [ -z "$brief" ]; then
  echo "missing brief" >&2
  exit 22
fi
env | sort > "$HOME/worker-env.txt"
if gh >/dev/null 2>&1; then
  printf 'allowed\n' > "$HOME/worker-gh.txt"
else
  printf 'denied\n' > "$HOME/worker-gh.txt"
fi
if grep -q 'NO_COMMIT' "$brief"; then
  exit 0
fi
if grep -q 'LEAVE_DIRTY' "$brief"; then
  printf 'dirty\n' > agent-output.txt
  exit 0
fi
printf 'agent output\n' > agent-output.txt
git add -A
git commit -q -m 'Implement task'
"#;
